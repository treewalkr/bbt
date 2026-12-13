//! Loading older uploads back to a chosen date, started from the sync page. It reads
//! one older page per turn of the background loop, at the background pace, from the
//! same daily budget as scroll-to-load. When the budget runs out it waits for the next
//! day and carries on; a stop or a pause of the loop holds it where it is.

use crate::older::{self, Loaded};
use crate::store::Store;
use crate::sync::PageSource;
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

const KEY: &str = "backfill";
/// How far back a job may go.
pub const MAX_DAYS_BACK: i64 = 365;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Backfill {
    /// Load until bbt has every upload from this time on.
    pub target: i64,
    pub started_at: i64,
    /// Where the gap-free range began when the job started.
    pub from: i64,
    pub pages: u32,
    pub added: u32,
    /// `running`, `waiting` (for tomorrow's budget), `done` or `stopped`.
    pub status: String,
    pub finished_at: Option<i64>,
}

impl Backfill {
    pub fn active(&self) -> bool {
        matches!(self.status.as_str(), "running" | "waiting")
    }
}

pub fn load(store: &Store) -> Result<Option<Backfill>> {
    Ok(store.get(KEY)?.and_then(|v| serde_json::from_str(&v).ok()))
}

fn save(store: &Store, b: &Backfill) -> Result<()> {
    store.set(KEY, &serde_json::to_string(b)?)
}

/// Start loading back to `target`, replacing any earlier job.
pub fn start(store: &Store, target: i64, now: i64) -> Result<Backfill> {
    let Some(from) = older::coverage_from(store)? else {
        bail!("sync once before loading older uploads");
    };
    if target >= from {
        bail!("bbt already has every upload from then");
    }
    if target < now - MAX_DAYS_BACK * 86_400 {
        bail!("at most {MAX_DAYS_BACK} days back");
    }
    let b = Backfill {
        target,
        started_at: now,
        from,
        pages: 0,
        added: 0,
        status: "running".into(),
        finished_at: None,
    };
    save(store, &b)?;
    Ok(b)
}

/// Stop the job. Returns it, finished, if one was running.
pub fn stop(store: &Store, now: i64) -> Result<Option<Backfill>> {
    let Some(mut b) = load(store)?.filter(Backfill::active) else {
        return Ok(None);
    };
    b.status = "stopped".into();
    b.finished_at = Some(now);
    save(store, &b)?;
    Ok(Some(b))
}

/// True when the job has a page to read now.
pub fn due(store: &Store, now: i64) -> Result<bool> {
    Ok(load(store)?.is_some_and(|b| b.active()) && older::pages_left(store, now)? > 0)
}

/// Read one page for the job. Returns the job when this turn ended it.
pub async fn step(
    store: &mut Store,
    source: &mut impl PageSource,
    now: i64,
) -> Result<Option<Backfill>> {
    let Some(mut b) = load(store)?.filter(Backfill::active) else {
        return Ok(None);
    };
    b.status = "running".into();
    let reached = |frontier: Option<i64>| frontier.is_some_and(|f| f <= b.target);
    if !reached(older::coverage_from(store)?) {
        match older::load_one(store, source, now).await? {
            Loaded::NoBudget => b.status = "waiting".into(),
            Loaded::Page { added, .. } => {
                b.pages += 1;
                b.added += added;
            }
        }
    }
    let ended = reached(older::coverage_from(store)?);
    if ended {
        b.status = "done".into();
        b.finished_at = Some(now);
    }
    save(store, &b)?;
    Ok(ended.then_some(b))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::evaluate::tests::{DAY, NOW, t};
    use crate::tracker;
    use bbt_domain::ListPage;

    /// Pages of 2 torrents, one per hour going back from NOW.
    struct Hours;
    impl PageSource for Hours {
        async fn fetch_page(&mut self, n: u32) -> tracker::Result<ListPage> {
            let at = |i: u32| NOW - (i as i64 + 1) * 3600;
            Ok(ListPage {
                torrents: vec![
                    t(1000 + 2 * n as u64, at(2 * n), 1, "a"),
                    t(1001 + 2 * n as u64, at(2 * n + 1), 1, "a"),
                ],
                skipped: 0,
            })
        }
    }

    #[tokio::test]
    async fn loads_back_to_the_target() {
        let mut s = Store::open_in_memory().unwrap();
        assert!(start(&s, NOW - DAY, NOW).is_err(), "never synced");
        // bbt has the first 4 hours (pages 0 and 1).
        s.upsert_torrents(
            &[t(1000, NOW - 3600, 1, "a"), t(1003, NOW - 4 * 3600, 1, "a")],
            NOW,
        )
        .unwrap();
        s.set("older_frontier", &(NOW - 4 * 3600).to_string())
            .unwrap();
        s.set("older_cursor", "2").unwrap();
        s.set("older_linked", "1").unwrap();
        assert!(start(&s, NOW, NOW).is_err(), "already have it");
        assert!(start(&s, NOW - 400 * DAY, NOW).is_err(), "too far");
        start(&s, NOW - 9 * 3600, NOW).unwrap();
        assert!(due(&s, NOW).unwrap());
        let mut ended = None;
        for _ in 0..10 {
            ended = step(&mut s, &mut Hours, NOW).await.unwrap();
            if ended.is_some() {
                break;
            }
        }
        let b = ended.expect("finished");
        assert_eq!((b.status.as_str(), b.pages), ("done", 3));
        assert!(older::coverage_from(&s).unwrap().unwrap() <= NOW - 9 * 3600);
        assert!(!due(&s, NOW).unwrap());
    }

    #[tokio::test]
    async fn waits_for_budget_and_stops() {
        let mut s = Store::open_in_memory().unwrap();
        s.upsert_torrents(&[t(1000, NOW - 3600, 1, "a")], NOW)
            .unwrap();
        s.set("older_frontier", &(NOW - 3600).to_string()).unwrap();
        start(&s, NOW - 30 * DAY, NOW).unwrap();
        s.set(
            "older_budget",
            &format!("{}:{}", older::today(NOW), older::DAILY_PAGE_BUDGET),
        )
        .unwrap();
        assert!(!due(&s, NOW).unwrap(), "no budget left today");
        assert!(due(&s, NOW + DAY).unwrap(), "tomorrow");
        assert_eq!(stop(&s, NOW).unwrap().unwrap().status, "stopped");
        assert!(!due(&s, NOW + DAY).unwrap());
        assert_eq!(stop(&s, NOW).unwrap(), None);
    }
}
