//! Loading older uploads one tracker page at a time, driven by the user scrolling.
//!
//! tracker lists newest first and page numbers drift as new uploads arrive: an upload
//! pushes every older row one place further back. Drift therefore only ever makes the
//! next page repeat rows already read; it never skips any. Rows can only be skipped
//! when the loader jumps more than one page, so the state remembers whether the page
//! about to be read directly follows a page that reached the gap-free boundary.

use crate::store::Store;
use crate::sync::PageSource;
use anyhow::{Result, bail};
use bbt_domain::ListPage;

/// Older tracker pages allowed per day, by scrolling and by the sync page together
/// (~6,000 uploads, ~20 days).
pub const DAILY_PAGE_BUDGET: u32 = 120;
/// The budget's day is local time (UTC+7).
const LOCAL_OFFSET_SECS: i64 = 7 * 3600;
pub const PER_PAGE: u64 = 50;

/// Where the loader stands between requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cursor {
    /// Next tracker page to read (0 = newest).
    pub page: u32,
    /// True when `page` directly follows a page that reached the boundary, so
    /// nothing can lie between them.
    pub linked: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The page joined the gap-free range; the boundary moved back.
    Extended,
    /// Every row was newer than the boundary (pages drifted): move forward.
    TooNew,
    /// Every row was older than the boundary after a jump: there may be rows in
    /// between, so step back.
    Overshot,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Outcome::Extended => "extended",
            Outcome::TooNew => "too_new",
            Outcome::Overshot => "overshot",
        }
    }
}

/// Result of reading one page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Step {
    pub outcome: Outcome,
    /// Oldest upload time reached without gaps.
    pub frontier: i64,
    pub next: Cursor,
}

/// `(oldest, newest)` upload times of the non-sticky rows on a page.
fn span(page: &ListPage) -> Option<(i64, i64)> {
    let mut times = page
        .torrents
        .iter()
        .filter(|t| !t.sticky)
        .map(|t| t.uploaded_at.timestamp());
    let first = times.next()?;
    Some(times.fold((first, first), |(lo, hi), t| (lo.min(t), hi.max(t))))
}

/// Pages that `gap_secs` of uploads fill, at the rate seen on this page.
fn pages_for(gap_secs: i64, oldest: i64, newest: i64) -> u32 {
    let per_sec = PER_PAGE as f64 / (newest - oldest).max(60) as f64;
    ((gap_secs.max(0) as f64 * per_sec) / PER_PAGE as f64).floor() as u32
}

/// Decide what reading `page` at `at` means for a gap-free range ending at `frontier`.
/// Returns `None` for a page with no rows.
pub fn step(at: Cursor, page: &ListPage, frontier: i64) -> Option<Step> {
    let (oldest, newest) = span(page)?;
    Some(if oldest >= frontier {
        // Whole page is at or above the boundary. One page forward is adjacent;
        // a bigger jump (estimated from drift) is not.
        let jump = pages_for(oldest - frontier, oldest, newest).max(1);
        Step {
            outcome: Outcome::TooNew,
            frontier,
            next: Cursor {
                page: at.page + jump,
                linked: jump == 1,
            },
        }
    } else if newest >= frontier || at.linked {
        // Reaches across the boundary, or directly follows a page that did.
        Step {
            outcome: Outcome::Extended,
            frontier: oldest,
            next: Cursor {
                page: at.page + 1,
                linked: true,
            },
        }
    } else {
        let back = pages_for(frontier - newest, oldest, newest).max(1);
        Step {
            outcome: Outcome::Overshot,
            frontier,
            next: Cursor {
                page: at.page.saturating_sub(back),
                linked: false,
            },
        }
    })
}

/// First guess at the page holding the frontier: torrents we know are newer, plus
/// uploads since the last sync at the recent rate. Rounded down so we start early.
pub fn initial_page(known_newer: u64, uploads_per_sec: f64, secs_since_sync: i64) -> u32 {
    let since = (uploads_per_sec * secs_since_sync.max(0) as f64) as u64;
    ((known_newer + since) / PER_PAGE) as u32
}

/// The budget's day for `now`, as `YYYY-MM-DD`.
pub fn today(now: i64) -> String {
    chrono::DateTime::from_timestamp(now + LOCAL_OFFSET_SECS, 0)
        .unwrap_or_default()
        .format("%Y-%m-%d")
        .to_string()
}

/// Oldest upload time reached without gaps: the stored older-page boundary, or the
/// oldest synced upload before any older page was loaded.
pub fn coverage_from(store: &Store) -> Result<Option<i64>> {
    match store.get("older_frontier")?.and_then(|v| v.parse().ok()) {
        Some(t) => Ok(Some(t)),
        None => Ok(store.summary(None)?.oldest_uploaded_at),
    }
}

/// Pages left in today's budget.
pub fn pages_left(store: &Store, now: i64) -> Result<u32> {
    Ok(budget_left(
        store.get("older_budget")?.as_deref(),
        &today(now),
    ))
}

/// What reading one older page did.
#[derive(Debug, Clone, PartialEq)]
pub enum Loaded {
    /// Today's budget is used up; nothing was read.
    NoBudget,
    Page {
        page: u32,
        added: u32,
        outcome: Outcome,
        frontier: i64,
        budget_left: u32,
    },
}

/// Read the next older page, extend the gap-free range and spend one page of budget.
pub async fn load_one(store: &mut Store, source: &mut impl PageSource, now: i64) -> Result<Loaded> {
    let today = today(now);
    if budget_left(store.get("older_budget")?.as_deref(), &today) == 0 {
        return Ok(Loaded::NoBudget);
    }
    let Some(frontier) = coverage_from(store)? else {
        bail!("sync once before loading older uploads");
    };
    let cursor = match store.get("older_cursor")?.and_then(|c| c.parse().ok()) {
        Some(page) => Cursor {
            page,
            linked: store.get("older_linked")?.as_deref() == Some("1"),
        },
        None => {
            let known = store.count_uploaded_since(frontier)?;
            let last = store.last_sync()?.map_or(now, |r| r.started_at);
            let rate = known as f64 / (last - frontier).max(3600) as f64;
            Cursor {
                page: initial_page(known, rate, now - last),
                linked: false,
            }
        }
    };
    let result = source.fetch_page(cursor.page).await;
    let budget = budget_after_use(store.get("older_budget")?.as_deref(), &today);
    store.set("older_budget", &budget)?;
    let page = result?;
    if page.skipped > page.torrents.len() {
        bail!("tracker page layout not recognised");
    }
    let Some(step) = step(cursor, &page, frontier) else {
        bail!("tracker page {} was empty", cursor.page);
    };
    let added = store.upsert_torrents(&page.torrents, now)?;
    store.set("older_frontier", &step.frontier.to_string())?;
    store.set("older_cursor", &step.next.page.to_string())?;
    store.set("older_linked", if step.next.linked { "1" } else { "0" })?;
    Ok(Loaded::Page {
        page: cursor.page,
        added,
        outcome: step.outcome,
        frontier: step.frontier,
        budget_left: budget_left(Some(&budget), &today),
    })
}

/// Pages still allowed today given `used` stored as `"YYYY-MM-DD:count"`.
pub fn budget_left(stored: Option<&str>, today: &str) -> u32 {
    let used = stored
        .and_then(|s| s.split_once(':'))
        .filter(|(day, _)| *day == today)
        .and_then(|(_, n)| n.parse::<u32>().ok())
        .unwrap_or(0);
    DAILY_PAGE_BUDGET.saturating_sub(used)
}

pub fn budget_after_use(stored: Option<&str>, today: &str) -> String {
    let used = DAILY_PAGE_BUDGET - budget_left(stored, today);
    format!("{today}:{}", used + 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bbt_domain::ListedTorrent;
    use chrono::{TimeZone, Utc};
    use std::collections::BTreeSet;

    fn row(id: u64, at: i64) -> ListedTorrent {
        ListedTorrent {
            id,
            hash_id: id,
            category: 3,
            title: "t".into(),
            poster_url: None,
            preview_url: None,
            uploaded_at: Utc.timestamp_opt(at, 0).unwrap(),
            size_bytes: 1,
            files: 1,
            snatched: 0,
            seeders: 0,
            leechers: 0,
            free: None,
            multiplier: None,
            uploader_id: None,
            uploader: None,
            sticky: false,
        }
    }

    /// Fake tracker list: newest first, one upload a minute, id = upload minute.
    struct Site {
        newest_minute: i64,
    }

    impl Site {
        fn page(&self, n: u32) -> ListPage {
            let start = self.newest_minute - i64::from(n) * PER_PAGE as i64;
            ListPage {
                torrents: (0..PER_PAGE as i64)
                    .map(|i| start - i)
                    .filter(|m| *m >= 0)
                    .map(|m| row(m as u64, m * 60))
                    .collect(),
                skipped: 0,
            }
        }
    }

    /// Read pages until the boundary passes `target` (a minute). `gap` uploads arrive
    /// before the first read (time away), then `drift` before each later one.
    /// Everything from `known_from` up is already known.
    /// Returns every id known at the end and the number of requests.
    fn walk(
        start: Cursor,
        known_from: i64,
        target: i64,
        gap: i64,
        drift: i64,
    ) -> (BTreeSet<u64>, u32) {
        let mut site = Site {
            newest_minute: 10_000,
        };
        let mut seen: BTreeSet<u64> = (known_from as u64..=10_000).collect();
        let mut at = start;
        let mut frontier = known_from * 60;
        let mut requests = 0;
        while frontier > target * 60 {
            assert!(requests < 100, "did not converge");
            site.newest_minute += if requests == 0 { gap } else { drift };
            let page = site.page(at.page);
            requests += 1;
            seen.extend(page.torrents.iter().map(|t| t.id));
            let s = step(at, &page, frontier).unwrap();
            frontier = s.frontier;
            at = s.next;
        }
        (seen, requests)
    }

    fn assert_no_gap(seen: &BTreeSet<u64>, from: i64) {
        let missing: Vec<i64> = (from..=10_000)
            .filter(|id| !seen.contains(&(*id as u64)))
            .collect();
        assert!(missing.is_empty(), "skipped ids {missing:?}");
    }

    #[test]
    fn walks_back_page_by_page() {
        // Known down to minute 9_801 (bottom of page 3); page 4 directly follows.
        let (seen, requests) = walk(
            Cursor {
                page: 4,
                linked: true,
            },
            9_801,
            9_500,
            0,
            0,
        );
        assert_no_gap(&seen, 9_500);
        assert_eq!(requests, 7);
    }

    #[test]
    fn boundary_exactly_between_pages_does_not_bounce() {
        // Unlinked start on page 3 (all at/above the boundary), page 4 all older.
        let (seen, requests) = walk(
            Cursor {
                page: 3,
                linked: false,
            },
            9_801,
            9_700,
            0,
            0,
        );
        assert_no_gap(&seen, 9_700);
        // Page 3 (all newer) → 4, 5, 6: no back-and-forth.
        assert_eq!(requests, 4);
    }

    #[test]
    fn overshoot_steps_back_and_fills_the_gap() {
        let (seen, _) = walk(
            Cursor {
                page: 9,
                linked: false,
            },
            9_801,
            9_500,
            0,
            0,
        );
        assert_no_gap(&seen, 9_500);
    }

    #[test]
    fn drift_between_reads_never_skips() {
        // Time away (any number of uploads), then a few uploads between scrolls.
        for gap in [0, 1, 7, 30, 49, 50, 51, 120, 777] {
            for drift in [0, 1, 2] {
                for linked in [true, false] {
                    let at = Cursor { page: 4, linked };
                    let (seen, _) = walk(at, 9_801, 9_000, gap, drift);
                    assert_no_gap(&seen, 9_000);
                }
            }
        }
    }

    #[test]
    fn empty_page_is_none() {
        let at = Cursor {
            page: 0,
            linked: true,
        };
        assert_eq!(step(at, &ListPage::default(), 0), None);
    }

    #[test]
    fn initial_guess_rounds_down() {
        assert_eq!(initial_page(58, 21.0 / 3600.0, 3600), 1);
        assert_eq!(initial_page(10, 0.0, 0), 0);
    }

    #[test]
    fn daily_budget_resets_each_day() {
        let full = DAILY_PAGE_BUDGET;
        assert_eq!(budget_left(None, "2026-11-14"), full);
        let one_left = format!("2026-11-14:{}", full - 1);
        assert_eq!(budget_left(Some(&one_left), "2026-11-14"), 1);
        let over = format!("2026-11-14:{}", full + 5);
        assert_eq!(budget_left(Some(&over), "2026-11-14"), 0);
        assert_eq!(budget_left(Some("2026-11-13:40"), "2026-11-14"), full);
        assert_eq!(
            today(1_797_181_200),
            "2026-12-14",
            "local day starts at 17:00 UTC"
        );
        assert_eq!(today(1_797_181_199), "2026-12-13");
        assert_eq!(
            budget_after_use(Some("2026-11-14:3"), "2026-11-14"),
            "2026-11-14:4"
        );
        assert_eq!(
            budget_after_use(Some("2026-11-13:9"), "2026-11-14"),
            "2026-11-14:1"
        );
    }
}
