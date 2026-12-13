//! Keeping list counts fresh in the background, a list page (50 torrents) at a time and
//! never one torrent at a time. Three jobs share one paced loop:
//!
//! - every 15 minutes, the normal sync (newest pages, back to the previous sync);
//! - every 4 hours, the most seeded list (3 pages);
//! - every 4 hours, a pass over the newest pages back to the oldest unmarked torrent,
//!   spread over about 3 hours.
//!
//! Limits: one request at most every `60 / per_min` seconds, nothing during quiet
//! hours, and a pass never reads further back than the range bbt has already loaded
//! without gaps (no crawling the archive). Anything odd from the tracker pauses the
//! loop until the user resumes it; network errors only back off.

use crate::api::{AppState, SharedTracker};
use crate::config::{self, Config};
use crate::store::Store;
use crate::sync::{self, HARD_MAX_PAGES, Outcome, PageSource, Stop};
use crate::top;
use crate::tracker::{self, Site};
use anyhow::{Result, bail};
use bbt_domain::ListPage;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;

/// Background sync of the newest pages.
pub const SYNC_EVERY_SECS: i64 = 15 * 60;
/// Most seeded list.
pub const TOP_EVERY_SECS: i64 = 4 * 3600;
/// A pass starts this long after the previous one started.
pub const PASS_EVERY_SECS: i64 = 4 * 3600;
/// A pass's pages are spread over this long, so it doesn't arrive as one burst.
pub const PASS_SPREAD_SECS: i64 = 3 * 3600;
/// Ceiling on pages per pass, whatever the database holds.
pub const PASS_HARD_MAX_PAGES: u32 = 400;
/// Extra pages allowed beyond what the known torrents fill (uploads arriving mid-pass).
const PASS_SLACK_PAGES: u32 = 5;
/// Quiet hours are local time, the same zone as the daily older-page budget.
pub const LOCAL_OFFSET_SECS: i64 = 7 * 3600;

const PASS_KEY: &str = "refresh_pass";
const PAUSED_KEY: &str = "refresh_paused";

/// `BBT_REFRESH` (`off` disables), `BBT_REFRESH_PER_MIN` (1–5, default 2) and
/// `BBT_QUIET_HOURS` (`2-8` by default, local time; `off` runs all night).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settings {
    pub enabled: bool,
    pub per_min: u32,
    /// Start and end hour, local time. The end hour is not quiet.
    pub quiet: Option<(u32, u32)>,
}

impl Settings {
    pub fn from_env() -> Self {
        let var = |k: &str| std::env::var(k).ok();
        Self::parse(
            var("BBT_REFRESH").as_deref(),
            var("BBT_REFRESH_PER_MIN").as_deref(),
            var("BBT_QUIET_HOURS").as_deref(),
        )
    }

    pub fn off() -> Self {
        Self {
            enabled: false,
            per_min: 2,
            quiet: None,
        }
    }

    fn parse(enabled: Option<&str>, per_min: Option<&str>, quiet: Option<&str>) -> Self {
        let off = |v: &str| matches!(v.trim(), "off" | "0" | "false" | "no");
        let quiet = match quiet.map(str::trim).filter(|v| !v.is_empty()) {
            None => Some((2, 8)),
            Some(v) if off(v) => None,
            Some(v) => v.split_once('-').and_then(|(a, b)| {
                let (a, b) = (a.trim().parse().ok()?, b.trim().parse().ok()?);
                (a < 24 && b < 24 && a != b).then_some((a, b))
            }),
        };
        Self {
            enabled: !enabled.is_some_and(off),
            per_min: per_min
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or(2)
                .clamp(1, 5),
            quiet,
        }
    }

    /// Seconds between two requests at the allowed rate.
    pub fn gap_secs(&self) -> i64 {
        (60 + self.per_min as i64 - 1) / self.per_min as i64
    }
}

/// When the quiet hours `now` falls in end, if it falls in any.
pub fn quiet_until(quiet: Option<(u32, u32)>, now: i64) -> Option<i64> {
    let (from, to) = quiet?;
    let (from, to) = (from as i64 * 3600, to as i64 * 3600);
    let t = (now + LOCAL_OFFSET_SECS).rem_euclid(86_400);
    let day = now - t;
    let inside = if from < to {
        (from..to).contains(&t)
    } else {
        t >= from || t < to
    };
    inside.then(|| if t < to { day + to } else { day + 86_400 + to })
}

/// One pass over the newest pages, saved between requests so a restart carries on.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Pass {
    pub started_at: i64,
    /// Stop once a page reaches torrents uploaded before this.
    pub horizon: i64,
    pub next_page: u32,
    pub max_pages: u32,
    pub refreshed: u32,
    pub finished_at: Option<i64>,
    /// Why it finished.
    pub end: Option<String>,
}

impl Pass {
    pub fn due(pass: Option<&Pass>, now: i64) -> bool {
        match pass {
            None => true,
            Some(p) if p.finished_at.is_none() => true,
            Some(p) => now >= p.started_at + PASS_EVERY_SECS,
        }
    }

    /// Wait between pages: the pass spread over `PASS_SPREAD_SECS`, never faster than
    /// the allowed rate and never slower than one page every 10 minutes.
    pub fn gap_secs(&self, rate_gap: i64) -> i64 {
        (PASS_SPREAD_SECS / self.max_pages.max(1) as i64).clamp(rate_gap, 600)
    }

    /// Count page `page` towards the pass. Errors when the layout isn't recognised.
    pub fn step(&mut self, page: &ListPage, now: i64) -> Result<()> {
        if page.skipped > page.torrents.len() {
            bail!("tracker page layout not recognised");
        }
        self.next_page += 1;
        self.refreshed += page.torrents.len() as u32;
        let oldest = page
            .torrents
            .iter()
            .filter(|t| !t.sticky)
            .map(|t| t.uploaded_at.timestamp())
            .min();
        let end = match oldest {
            // Never past what bbt has already seen, so an empty page is something else.
            None => bail!("tracker page was empty"),
            Some(t) if t < self.horizon => Some("reached the oldest unmarked torrent"),
            Some(_) if self.next_page >= self.max_pages => Some("page limit"),
            Some(_) => None,
        };
        if let Some(end) = end {
            self.finished_at = Some(now);
            self.end = Some(end.into());
        }
        Ok(())
    }
}

/// A new pass back to the oldest unmarked torrent in the gap-free range, or `None`
/// when there is nothing unmarked there.
pub fn plan_pass(store: &Store, now: i64) -> Result<Option<Pass>> {
    let Some(floor) = gap_free_from(store)? else {
        return Ok(None);
    };
    let Some(horizon) = store.oldest_new_since(floor)? else {
        return Ok(None);
    };
    let known = store.count_uploaded_since(horizon)?;
    let pages = known.div_ceil(50) as u32 + PASS_SLACK_PAGES;
    Ok(Some(Pass {
        started_at: now,
        horizon,
        next_page: 0,
        max_pages: pages.min(PASS_HARD_MAX_PAGES),
        refreshed: 0,
        finished_at: None,
        end: None,
    }))
}

/// Oldest upload time bbt has every torrent from: where scroll-to-load reached, else
/// where the first sync started. Torrents older than that (from Top, say) are scattered,
/// so reading back to them would mean reading pages bbt never had.
fn gap_free_from(store: &Store) -> Result<Option<i64>> {
    match store.get("older_frontier")?.and_then(|v| v.parse().ok()) {
        Some(t) => Ok(Some(t)),
        None => store.first_sync_cutoff(),
    }
}

pub fn load_pass(store: &Store) -> Result<Option<Pass>> {
    Ok(store
        .get(PASS_KEY)?
        .and_then(|v| serde_json::from_str(&v).ok()))
}

fn save_pass(store: &Store, pass: &Pass) -> Result<()> {
    store.set(PASS_KEY, &serde_json::to_string(pass)?)
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Paused {
    pub at: i64,
    pub reason: String,
}

pub fn paused(store: &Store) -> Result<Option<Paused>> {
    Ok(store
        .get(PAUSED_KEY)?
        .and_then(|v| serde_json::from_str(&v).ok()))
}

pub fn resume(store: &Store) -> Result<()> {
    store.set(PAUSED_KEY, "")
}

fn pause(store: &Store, now: i64, reason: &str) -> Result<()> {
    let p = Paused {
        at: now,
        reason: reason.into(),
    };
    store.set(PAUSED_KEY, &serde_json::to_string(&p)?)
}

/// What the UI shows about background refreshing.
pub fn status(store: &Store, set: &Settings, now: i64) -> Result<Value> {
    let pass = load_pass(store)?;
    let next_pass_at = match &pass {
        Some(p) if p.finished_at.is_some() => Some(p.started_at + PASS_EVERY_SECS),
        _ => None,
    };
    Ok(json!({
        "enabled": set.enabled,
        "per_min": set.per_min,
        "quiet": set.quiet.map(|(a, b)| json!({ "from": a, "to": b })),
        "quiet_until": if set.enabled { quiet_until(set.quiet, now) } else { None },
        "paused": paused(store)?,
        "pass": pass,
        "next_pass_at": next_pass_at,
    }))
}

/// Waits `gap` before every page after the first, so a job never bursts.
struct Paced<S> {
    inner: S,
    gap: Duration,
    started: bool,
}

impl<S: PageSource> PageSource for Paced<S> {
    async fn fetch_page(&mut self, n: u32) -> tracker::Result<ListPage> {
        if self.started {
            tokio::time::sleep(self.gap).await;
        }
        self.started = true;
        self.inner.fetch_page(n).await
    }
}

enum Tick {
    Ran {
        requests: u32,
        pass_gap: Option<i64>,
    },
    Idle,
    Busy,
    Paused,
    Quiet(i64),
}

/// Run until the server stops. Returns at once when refreshing is off.
pub async fn run(s: Arc<AppState>) {
    let Some(cfg) = s.config.as_ref() else { return };
    let set = cfg.refresh;
    if !set.enabled {
        return;
    }
    println!(
        "background refresh on: up to {} requests a minute{}",
        set.per_min,
        set.quiet.map_or(String::new(), |(a, b)| format!(
            ", quiet {a:02}:00-{b:02}:00"
        ))
    );
    let gap = set.gap_secs();
    let mut pass_next_at = 0;
    tokio::time::sleep(Duration::from_secs(20)).await; // let start-up settle
    loop {
        let now = chrono::Utc::now().timestamp();
        let wait = match tick(&s, cfg, &set, now, pass_next_at).await {
            Ok(Tick::Ran { requests, pass_gap }) => {
                if let Some(g) = pass_gap {
                    pass_next_at = now + g;
                }
                gap * requests.max(1) as i64
            }
            Ok(Tick::Idle | Tick::Busy) => 30,
            Ok(Tick::Paused) => 60,
            Ok(Tick::Quiet(until)) => (until - now).clamp(30, 600),
            Err(e) if is_network(&e) => {
                eprintln!("background refresh: {e:#}; trying again in 5 minutes");
                300
            }
            Err(e) => {
                let reason = format!("{e:#}");
                eprintln!("background refresh paused: {reason}");
                if let Ok(store) = Store::open(&s.db_path) {
                    let _ = pause(&store, now, &reason);
                }
                60
            }
        };
        tokio::time::sleep(Duration::from_secs(wait as u64)).await;
    }
}

fn is_network(e: &anyhow::Error) -> bool {
    matches!(
        e.downcast_ref::<tracker::Error>(),
        Some(tracker::Error::Http(_))
    )
}

async fn tick(
    s: &AppState,
    cfg: &Config,
    set: &Settings,
    now: i64,
    pass_next_at: i64,
) -> Result<Tick> {
    let job = {
        let store = s.store.lock().await;
        if paused(&store)?.is_some() {
            return Ok(Tick::Paused);
        }
        if let Some(until) = quiet_until(set.quiet, now) {
            return Ok(Tick::Quiet(until));
        }
        let since = |t: Option<i64>| t.map_or(i64::MAX, |t| now - t);
        if since(store.last_sync_attempt()?) >= SYNC_EVERY_SECS {
            Job::Sync
        } else if since(store.get(top::ATTEMPT_KEY)?.and_then(|v| v.parse().ok())) >= TOP_EVERY_SECS
        {
            Job::Top
        } else if now >= pass_next_at && Pass::due(load_pass(&store)?.as_ref(), now) {
            Job::Pass
        } else {
            return Ok(Tick::Idle);
        }
    };
    // Same lock as the Sync button, top and older pages: never two at once.
    let Ok(_guard) = s.sync_lock.try_lock() else {
        return Ok(Tick::Busy);
    };
    // Its own connection, so the UI isn't held up while a job waits between pages.
    let mut store = Store::open(&s.db_path)?;
    let before = {
        let mut client = s.client.lock().await;
        if client.is_none() {
            *client = Some(config::client(&store, cfg)?);
        }
        client.as_ref().expect("client was just set").requests()
    };
    let gap = Duration::from_secs(set.gap_secs() as u64);
    let shared = |page: fn(&Site, u32) -> String| Paced {
        inner: SharedTracker::new(&s.client, cfg, page),
        gap,
        started: false,
    };
    let result = match job {
        Job::Sync => {
            let out = sync::run(
                &mut store,
                &mut shared(Site::list_page),
                HARD_MAX_PAGES,
                now,
            )
            .await;
            match out {
                Ok(Outcome::Done(r)) if matches!(r.stop, Stop::LayoutChanged | Stop::EmptyPage) => {
                    Err(anyhow::anyhow!("sync {}", r.stop.describe()))
                }
                other => other.map(|_| None),
            }
        }
        Job::Top => top::refresh(&mut store, &mut shared(Site::top_seeded_page), now)
            .await
            .map(|_| None),
        Job::Pass => pass_page(&mut store, &mut shared(Site::list_page), now).await,
    };
    let requests = {
        let client = s.client.lock().await;
        let client = client.as_ref().expect("client was just set");
        store.set("cookies", &client.cookie_header())?;
        client.requests() - before
    };
    let pass = result?;
    Ok(Tick::Ran {
        requests,
        pass_gap: pass.map(|p| p.gap_secs(set.gap_secs())),
    })
}

enum Job {
    Sync,
    Top,
    Pass,
}

/// Read the pass's next page (starting a new pass when one is due) and save its counts.
async fn pass_page(
    store: &mut Store,
    source: &mut impl PageSource,
    now: i64,
) -> Result<Option<Pass>> {
    let mut pass = match load_pass(store)? {
        Some(p) if p.finished_at.is_none() => p,
        _ => match plan_pass(store, now)? {
            Some(p) => {
                save_pass(store, &p)?;
                p
            }
            None => return Ok(None),
        },
    };
    let page = source.fetch_page(pass.next_page).await?;
    pass.step(&page, now)?;
    store.upsert_torrents(&page.torrents, now)?;
    save_pass(store, &pass)?;
    if pass.finished_at.is_some() {
        store.thin_snapshots(now)?;
    }
    Ok(Some(pass))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queries::Mark;
    use bbt_domain::ListedTorrent;
    use chrono::{TimeZone, Utc};

    const H: i64 = 3600;
    /// `h` hours after local midnight of some day.
    fn local(h: i64) -> i64 {
        20_000 * 86_400 - LOCAL_OFFSET_SECS + h * H
    }

    #[test]
    fn parses_settings() {
        let s = Settings::parse(None, None, None);
        assert_eq!(
            s,
            Settings {
                enabled: true,
                per_min: 2,
                quiet: Some((2, 8))
            }
        );
        assert_eq!(s.gap_secs(), 30);
        let s = Settings::parse(Some("off"), Some("9"), Some("off"));
        assert_eq!(
            s,
            Settings {
                enabled: false,
                per_min: 5,
                quiet: None
            }
        );
        assert_eq!(s.gap_secs(), 12);
        assert_eq!(
            Settings::parse(None, Some("0"), Some("23-6")).quiet,
            Some((23, 6))
        );
        assert_eq!(Settings::parse(None, Some("0"), Some("23-6")).per_min, 1);
        assert_eq!(Settings::parse(None, None, Some("x")).quiet, None);
    }

    #[test]
    fn quiet_hours_in_local_time() {
        let q = Some((2, 8));
        assert_eq!(quiet_until(q, local(1)), None);
        assert_eq!(quiet_until(q, local(2)), Some(local(8)));
        assert_eq!(quiet_until(q, local(7) + 3599), Some(local(8)));
        assert_eq!(quiet_until(q, local(8)), None);
        assert_eq!(quiet_until(None, local(3)), None);
        // Across midnight.
        let q = Some((23, 6));
        assert_eq!(quiet_until(q, local(23)), Some(local(24 + 6)));
        assert_eq!(quiet_until(q, local(1)), Some(local(6)));
        assert_eq!(quiet_until(q, local(12)), None);
    }

    fn t(id: u64, at: i64) -> ListedTorrent {
        ListedTorrent {
            id,
            hash_id: id,
            category: 1,
            title: format!("t{id}"),
            poster_url: None,
            preview_url: None,
            uploaded_at: Utc.timestamp_opt(at, 0).unwrap(),
            size_bytes: 1,
            files: 1,
            snatched: 0,
            seeders: id as u32,
            leechers: 0,
            free: None,
            multiplier: None,
            uploader: None,
            uploader_id: None,
            sticky: false,
        }
    }

    fn page(torrents: Vec<ListedTorrent>) -> ListPage {
        ListPage {
            torrents,
            skipped: 0,
        }
    }

    #[test]
    fn plans_back_to_the_oldest_unmarked_in_the_gap_free_range() {
        let mut s = Store::open_in_memory().unwrap();
        assert_eq!(plan_pass(&s, 10_000).unwrap(), None, "never synced");
        let all: Vec<_> = (1..=120).map(|i| t(i, 1_000 + i as i64)).collect();
        s.upsert_torrents(&all, 1).unwrap();
        s.upsert_torrents(&[t(999, 10)], 1).unwrap(); // from Top, long before
        s.set("older_frontier", "1000").unwrap();
        s.set_marks(&[1, 2, 3], Some(Mark::Viewed), 1).unwrap();
        let p = plan_pass(&s, 10_000).unwrap().unwrap();
        assert_eq!(p.horizon, 1_004);
        assert_eq!(p.max_pages, 117u32.div_ceil(50) + PASS_SLACK_PAGES);
        let ids: Vec<u64> = (1..=120).collect();
        s.set_marks(&ids, Some(Mark::Viewed), 1).unwrap();
        assert_eq!(plan_pass(&s, 10_000).unwrap(), None, "nothing unmarked");
    }

    #[test]
    fn steps_until_the_horizon() {
        let mut p = Pass {
            started_at: 0,
            horizon: 100,
            next_page: 0,
            max_pages: 10,
            refreshed: 0,
            finished_at: None,
            end: None,
        };
        p.step(&page(vec![t(1, 300), t(2, 200)]), 5).unwrap();
        assert_eq!((p.next_page, p.refreshed, p.finished_at), (1, 2, None));
        p.step(&page(vec![t(3, 150), t(4, 90)]), 6).unwrap();
        assert_eq!(p.finished_at, Some(6));
        assert!(Pass::due(Some(&p), PASS_EVERY_SECS));
        assert!(!Pass::due(Some(&p), PASS_EVERY_SECS - 1));

        let mut p = Pass {
            finished_at: None,
            max_pages: 1,
            next_page: 0,
            ..p
        };
        p.step(&page(vec![t(5, 500)]), 7).unwrap();
        assert_eq!(p.end.as_deref(), Some("page limit"));
        let mut bad = page(vec![t(6, 500)]);
        bad.skipped = 5;
        assert!(
            Pass {
                finished_at: None,
                ..p
            }
            .step(&bad, 8)
            .is_err()
        );
    }

    #[test]
    fn spreads_a_pass_within_the_rate() {
        let p = |max_pages| Pass {
            started_at: 0,
            horizon: 0,
            next_page: 0,
            max_pages,
            refreshed: 0,
            finished_at: None,
            end: None,
        };
        assert_eq!(p(190).gap_secs(30), PASS_SPREAD_SECS / 190);
        assert_eq!(p(400).gap_secs(30), 30);
        assert_eq!(p(3).gap_secs(30), 600);
    }

    struct Pages(Vec<ListPage>);
    impl PageSource for Pages {
        async fn fetch_page(&mut self, n: u32) -> tracker::Result<ListPage> {
            Ok(self
                .0
                .get_mut(n as usize)
                .map(std::mem::take)
                .unwrap_or_default())
        }
    }

    #[tokio::test]
    async fn a_pass_refreshes_counts_page_by_page() {
        let mut s = Store::open_in_memory().unwrap();
        s.upsert_torrents(&[t(1, 300), t(2, 200), t(3, 100)], 1)
            .unwrap();
        s.set("older_frontier", "100").unwrap();
        let mut fresh = vec![t(1, 300), t(2, 200)];
        fresh.iter_mut().for_each(|t| t.seeders = 77);
        let mut src = Pages(vec![page(fresh), page(vec![t(3, 100), t(9, 50)])]);
        let p = pass_page(&mut s, &mut src, 500).await.unwrap().unwrap();
        assert_eq!((p.next_page, p.finished_at), (1, None));
        let p = pass_page(&mut s, &mut src, 600).await.unwrap().unwrap();
        assert_eq!(p.finished_at, Some(600));
        assert_eq!(load_pass(&s).unwrap(), Some(p));
        let rows = s.list_torrents(&Default::default()).unwrap();
        assert!(
            rows.iter()
                .filter(|r| r.id <= 2)
                .all(|r| r.seeders == 77 && r.stats_at == 500)
        );
    }
}
