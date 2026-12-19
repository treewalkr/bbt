//! Keeping list counts fresh in the background, a list page (50 torrents) at a time and
//! never one torrent at a time. These jobs share one paced loop, in this order:
//!
//! - every 2 minutes, the newest page, and every 10 minutes the one after it (`watch`):
//!   the Ratio list's counts, which matter most in an upload's first hours;
//! - every 15 minutes, the normal sync (newest pages, back to the previous sync);
//! - every 4 hours, the most seeded list (3 pages);
//! - loading older uploads back to a date, when started from the sync page (`backfill`);
//! - every 4 hours, a pass over the last 14 days back to the oldest unmarked torrent,
//!   spread over about 3 hours;
//! - once a day, a pass over the older unmarked torrents, spread over about 12 hours.
//!
//! Limits: one request at most every `60 / per_min` seconds, nothing during quiet
//! hours, and a pass never reads further back than the range bbt has already loaded
//! without gaps (no crawling the archive). Anything odd from the tracker pauses the
//! loop until the user resumes it; network errors only back off.

use crate::api::{AppState, SharedTracker};
use crate::config::{self, Config};
use crate::queue::Kind;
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
/// Watch: how often each of the newest pages is read (page 1, page 2).
pub const WATCH_EVERY_SECS: [i64; 2] = [2 * 60, 10 * 60];
const WATCH_KEY: &str = "watch_at";
/// Most seeded list.
pub const TOP_EVERY_SECS: i64 = 4 * 3600;
/// A recent pass starts this long after the previous one started.
pub const PASS_EVERY_SECS: i64 = 4 * 3600;
/// A recent pass's pages are spread over this long, so it doesn't arrive as one burst.
pub const PASS_SPREAD_SECS: i64 = 3 * 3600;
/// The recent pass covers this many days; the older ones are refreshed daily.
pub const RECENT_DAYS: i64 = 14;
pub const OLD_PASS_EVERY_SECS: i64 = 24 * 3600;
pub const OLD_PASS_SPREAD_SECS: i64 = 12 * 3600;
/// Ceiling on pages per pass, whatever the database holds.
pub const PASS_HARD_MAX_PAGES: u32 = 400;
/// Extra pages allowed beyond what the known torrents fill (uploads arriving mid-pass).
const PASS_SLACK_PAGES: u32 = 5;
/// Quiet hours are local time, the same zone as the daily older-page budget.
pub const LOCAL_OFFSET_SECS: i64 = 7 * 3600;

/// The two count passes: the last `RECENT_DAYS` often, everything older daily.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lane {
    Recent,
    Old,
}

impl Lane {
    fn key(self) -> &'static str {
        match self {
            Lane::Recent => "refresh_pass",
            Lane::Old => "refresh_pass_old",
        }
    }

    /// Name in the activity list.
    pub fn kind(self) -> &'static str {
        self.reads().name()
    }

    /// What its page reads are, in the tracker queue and the timing log.
    fn reads(self) -> Kind {
        match self {
            Lane::Recent => Kind::Pass,
            Lane::Old => Kind::PassOld,
        }
    }

    pub fn every(self) -> i64 {
        match self {
            Lane::Recent => PASS_EVERY_SECS,
            Lane::Old => OLD_PASS_EVERY_SECS,
        }
    }

    fn spread(self) -> i64 {
        match self {
            Lane::Recent => PASS_SPREAD_SECS,
            Lane::Old => OLD_PASS_SPREAD_SECS,
        }
    }
}
const PAUSED_KEY: &str = "refresh_paused";

/// `BBT_REFRESH` (`off` disables), `BBT_REFRESH_PER_MIN` (1–5, default 2),
/// `BBT_QUIET_HOURS` (`2-8` by default, local time; `off` runs all night) and
/// `BBT_WATCH` (`off` stops the fast reads of the newest pages).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settings {
    pub enabled: bool,
    /// Read the newest pages every few minutes, for the Ratio list.
    pub watch: bool,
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
        .with_watch(var("BBT_WATCH").as_deref())
    }

    fn with_watch(mut self, watch: Option<&str>) -> Self {
        self.watch = !watch.is_some_and(|v| matches!(v.trim(), "off" | "0" | "false" | "no"));
        self
    }

    pub fn off() -> Self {
        Self {
            enabled: false,
            watch: false,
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
            watch: true,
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
    /// Where the pass began reading: 0, or near the start of the older days.
    #[serde(default)]
    pub start_page: u32,
    /// Page number to stop before, whatever the pages show.
    pub max_pages: u32,
    pub refreshed: u32,
    pub finished_at: Option<i64>,
    /// Why it finished.
    pub end: Option<String>,
}

impl Pass {
    pub fn due(pass: Option<&Pass>, now: i64, every: i64) -> bool {
        match pass {
            None => true,
            Some(p) if p.finished_at.is_none() => true,
            Some(p) => now >= p.started_at + every,
        }
    }

    /// Wait between pages: the pass spread over `spread`, never faster than the
    /// allowed rate and never slower than one page every 10 minutes.
    pub fn gap_secs(&self, rate_gap: i64, spread: i64) -> i64 {
        let pages = self.max_pages.saturating_sub(self.start_page).max(1);
        (spread / pages as i64).clamp(rate_gap, 600)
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

/// A new pass for `lane` back to the oldest unmarked torrent in the gap-free range,
/// or `None` when there is nothing unmarked in that lane's days.
pub fn plan_pass(store: &Store, now: i64, lane: Lane) -> Result<Option<Pass>> {
    let Some(floor) = gap_free_from(store)? else {
        return Ok(None);
    };
    let Some(oldest_new) = store.oldest_new_since(floor)? else {
        return Ok(None);
    };
    let edge = now - RECENT_DAYS * 86_400;
    let (horizon, start_page) = match lane {
        Lane::Recent => (oldest_new.max(edge), 0),
        Lane::Old if oldest_new < edge => {
            // Start a little before where the older days begin: uploads arriving since
            // only push pages further back, so starting early skips nothing.
            let newer = store.count_uploaded_since(edge)?;
            (oldest_new, ((newer / 50) as u32).saturating_sub(2))
        }
        Lane::Old => return Ok(None),
    };
    let known = store.count_uploaded_since(horizon)?;
    let pages = known.div_ceil(50) as u32 + PASS_SLACK_PAGES;
    Ok(Some(Pass {
        started_at: now,
        horizon,
        next_page: start_page,
        start_page,
        max_pages: pages.min(start_page + PASS_HARD_MAX_PAGES),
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

pub fn load_pass(store: &Store, lane: Lane) -> Result<Option<Pass>> {
    Ok(store
        .get(lane.key())?
        .and_then(|v| serde_json::from_str(&v).ok()))
}

fn save_pass(store: &Store, pass: &Pass, lane: Lane) -> Result<()> {
    store.set(lane.key(), &serde_json::to_string(pass)?)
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

/// Stop background work until Resume, by request.
pub fn pause_by_user(store: &Store, now: i64) -> Result<()> {
    pause(store, now, "paused by you")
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
    let pass = load_pass(store, Lane::Recent)?;
    let pass_old = load_pass(store, Lane::Old)?;
    let next = |p: &Option<Pass>, lane: Lane| match p {
        Some(p) if p.finished_at.is_some() => Some(p.started_at + lane.every()),
        _ => None,
    };
    Ok(json!({
        "enabled": set.enabled,
        "per_min": set.per_min,
        "quiet": set.quiet.map(|(a, b)| json!({ "from": a, "to": b })),
        "quiet_until": if set.enabled { quiet_until(set.quiet, now) } else { None },
        "paused": paused(store)?,
        "watch": set.enabled && set.watch,
        "watch_at": store.get(WATCH_KEY)?.and_then(|v| v.parse::<i64>().ok()),
        "next_pass_at": next(&pass, Lane::Recent),
        "next_pass_old_at": next(&pass_old, Lane::Old),
        "pass": pass,
        "pass_old": pass_old,
        "gap_secs": set.gap_secs(),
        "requests_today": crate::activity::requests_today(store, now)?,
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
        /// When a pass ran: its lane and the wait before its next page.
        pass_gap: Option<(Lane, i64)>,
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
    let mut pass_next_at = [0, 0];
    let mut watch_at = [0, 0];
    let mut counted = 0;
    tokio::time::sleep(Duration::from_secs(20)).await; // let start-up settle
    loop {
        let now = chrono::Utc::now().timestamp();
        count_requests(&s, now, &mut counted).await;
        let wait = match tick(&s, cfg, &set, now, pass_next_at, &mut watch_at).await {
            Ok(Tick::Ran { requests, pass_gap }) => {
                if let Some((lane, g)) = pass_gap {
                    pass_next_at[lane as usize] = now + g;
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

/// Add every tracker request made since the last call (by any part of bbt: they all
/// share one client) to today's count.
async fn count_requests(s: &AppState, now: i64, counted: &mut u32) {
    let Some(total) = s.tracker.peek().await.as_ref().map(|c| c.requests()) else {
        return;
    };
    let new = total.saturating_sub(*counted);
    if new > 0 && crate::activity::count_requests(&*s.store.lock().await, now, new).is_ok() {
        *counted = total;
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
    pass_next_at: [i64; 2],
    watch_at: &mut [i64; 2],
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
        let watch = (0..2).find(|&p| set.watch && now - watch_at[p] >= WATCH_EVERY_SECS[p]);
        if let Some(p) = watch {
            // Counted as read even if it fails, so an error doesn't repeat at once.
            watch_at[p] = now;
            Job::Watch(p as u32)
        } else if since(store.last_sync_attempt()?) >= SYNC_EVERY_SECS {
            Job::Sync
        } else if since(store.get(top::ATTEMPT_KEY)?.and_then(|v| v.parse().ok())) >= TOP_EVERY_SECS
        {
            Job::Top
        } else if crate::backfill::due(&store, now)? {
            Job::Backfill
        } else if let Some(lane) = [Lane::Recent, Lane::Old].into_iter().find(|&l| {
            now >= pass_next_at[l as usize]
                && load_pass(&store, l).is_ok_and(|p| Pass::due(p.as_ref(), now, l.every()))
        }) {
            Job::Pass(lane)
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
        let mut client = s.tracker.peek().await;
        if client.is_none() {
            *client = Some(config::client(&store, cfg)?);
        }
        client.as_ref().expect("client was just set").requests()
    };
    let gap = Duration::from_secs(set.gap_secs() as u64);
    // Every page takes its own turn with the client, and waits while a download is
    // in progress (see `queue`).
    let shared = |kind: Kind, page: fn(&Site, u32) -> String| Paced {
        inner: SharedTracker::new(&s.tracker, cfg, kind, page),
        gap,
        started: false,
    };
    use crate::activity::record;
    let result = match job {
        Job::Watch(page) => watch_page(
            &mut store,
            &mut shared(Kind::Watch, Site::list_page),
            now,
            page,
        )
        .await
        .map(|_| None),
        Job::Sync => {
            let out = sync::run(
                &mut store,
                &mut shared(Kind::Sync, Site::list_page),
                HARD_MAX_PAGES,
                now,
            )
            .await;
            match out {
                Ok(Outcome::Done(r)) if matches!(r.stop, Stop::LayoutChanged | Stop::EmptyPage) => {
                    Err(anyhow::anyhow!("sync {}", r.stop.describe()))
                }
                Ok(Outcome::Done(r)) => {
                    let end = chrono::Utc::now().timestamp();
                    record(
                        &store,
                        now,
                        end,
                        "sync",
                        r.pages,
                        r.new_count,
                        r.stop.describe(),
                    )
                    .map(|_| None)
                }
                Ok(Outcome::CoolingDown { .. }) => Ok(None),
                Err(e) => Err(e),
            }
        }
        Job::Top => match top::refresh(
            &mut store,
            &mut shared(Kind::Top, Site::top_seeded_page),
            now,
        )
        .await
        {
            Ok(top::Outcome::Done { pages, count }) => {
                let end = chrono::Utc::now().timestamp();
                record(
                    &store,
                    now,
                    end,
                    "top",
                    pages,
                    0,
                    &format!("{count} torrents"),
                )
                .map(|_| None)
            }
            Ok(_) => Ok(None),
            Err(e) => Err(e),
        },
        Job::Backfill => {
            match crate::backfill::step(
                &mut store,
                &mut shared(Kind::Backfill, Site::list_page),
                now,
            )
            .await
            {
                Ok(Some(b)) => record(
                    &store,
                    b.started_at,
                    now,
                    "backfill",
                    b.pages,
                    b.added,
                    "done",
                )
                .map(|_| None),
                Ok(None) => Ok(None),
                Err(e) => Err(e),
            }
        }
        Job::Pass(lane) => {
            match pass_page(
                &mut store,
                &mut shared(lane.reads(), Site::list_page),
                now,
                lane,
            )
            .await
            {
                Ok(Some(p)) => {
                    if p.finished_at.is_some() {
                        let pages = p.next_page - p.start_page;
                        let end = p.end.clone().unwrap_or_default();
                        record(&store, p.started_at, now, lane.kind(), pages, 0, &end)?;
                    }
                    Ok(Some((lane, p)))
                }
                Ok(None) => Ok(None),
                Err(e) => Err(e),
            }
        }
    };
    if let Err(e) = &result {
        let kind = match job {
            Job::Watch(_) => "watch",
            Job::Sync => "sync",
            Job::Top => "top",
            Job::Backfill => "backfill",
            Job::Pass(lane) => lane.kind(),
        };
        record(&store, now, now, kind, 0, 0, &format!("stopped: {e:#}"))?;
    }
    let requests = {
        let client = s.tracker.peek().await;
        let client = client.as_ref().expect("client was just set");
        store.set("cookies", &client.cookie_header())?;
        client.requests() - before
    };
    let pass = result?;
    Ok(Tick::Ran {
        requests,
        pass_gap: pass.map(|(lane, p)| (lane, p.gap_secs(set.gap_secs(), lane.spread()))),
    })
}

#[derive(Clone, Copy)]
enum Job {
    /// One of the newest pages, by number from 0.
    Watch(u32),
    Sync,
    Top,
    Backfill,
    Pass(Lane),
}

/// Read one of the newest pages and save it: new uploads and fresh counts. Not in
/// the activity list, which would fill up with these; the status shows the last one.
async fn watch_page(
    store: &mut Store,
    source: &mut impl PageSource,
    now: i64,
    page: u32,
) -> Result<u32> {
    let list = source.fetch_page(page).await?;
    if list.skipped > list.torrents.len() {
        bail!("tracker page layout not recognised");
    }
    if list.torrents.iter().all(|t| t.sticky) {
        bail!("tracker page was empty");
    }
    let new = store.upsert_torrents(&list.torrents, now)?;
    store.set(WATCH_KEY, &now.to_string())?;
    Ok(new)
}

/// Read the pass's next page (starting a new pass when one is due) and save its counts.
async fn pass_page(
    store: &mut Store,
    source: &mut impl PageSource,
    now: i64,
    lane: Lane,
) -> Result<Option<Pass>> {
    let mut pass = match load_pass(store, lane)? {
        Some(p) if p.finished_at.is_none() => p,
        _ => match plan_pass(store, now, lane)? {
            Some(p) => {
                save_pass(store, &p, lane)?;
                p
            }
            None => {
                // Nothing to refresh in this lane: count it as done so it waits a turn.
                let idle = Pass {
                    started_at: now,
                    horizon: now,
                    next_page: 0,
                    start_page: 0,
                    max_pages: 0,
                    refreshed: 0,
                    finished_at: Some(now),
                    end: Some("nothing unmarked".into()),
                };
                save_pass(store, &idle, lane)?;
                return Ok(None);
            }
        },
    };
    let page = source.fetch_page(pass.next_page).await?;
    pass.step(&page, now)?;
    store.upsert_torrents(&page.torrents, now)?;
    save_pass(store, &pass, lane)?;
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
                watch: true,
                per_min: 2,
                quiet: Some((2, 8))
            }
        );
        assert!(!s.with_watch(Some("off")).watch);
        assert!(s.with_watch(None).watch);
        assert_eq!(s.gap_secs(), 30);
        let s = Settings::parse(Some("off"), Some("9"), Some("off"));
        assert_eq!(
            s,
            Settings {
                enabled: false,
                watch: true,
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
        assert_eq!(
            plan_pass(&s, 10_000, Lane::Recent).unwrap(),
            None,
            "never synced"
        );
        let all: Vec<_> = (1..=120).map(|i| t(i, 1_000 + i as i64)).collect();
        s.upsert_torrents(&all, 1).unwrap();
        s.upsert_torrents(&[t(999, 10)], 1).unwrap(); // from Top, long before
        s.set("older_frontier", "1000").unwrap();
        s.set_marks(&[1, 2, 3], Some(Mark::Viewed), 1).unwrap();
        let p = plan_pass(&s, 10_000, Lane::Recent).unwrap().unwrap();
        assert_eq!(p.horizon, 1_004);
        assert_eq!(p.max_pages, 117u32.div_ceil(50) + PASS_SLACK_PAGES);
        let ids: Vec<u64> = (1..=120).collect();
        s.set_marks(&ids, Some(Mark::Viewed), 1).unwrap();
        assert_eq!(
            plan_pass(&s, 10_000, Lane::Recent).unwrap(),
            None,
            "nothing unmarked"
        );
    }

    #[test]
    fn splits_recent_and_older_days() {
        let mut s = Store::open_in_memory().unwrap();
        let day = 86_400;
        let now = 100 * day;
        // 200 uploads over the last 40 days, 5 a day, newest first.
        let all: Vec<_> = (0..200)
            .map(|i| t(i + 1, now - i as i64 * day / 5 - 1))
            .collect();
        s.upsert_torrents(&all, now).unwrap();
        s.set("older_frontier", &(now - 41 * day).to_string())
            .unwrap();
        let recent = plan_pass(&s, now, Lane::Recent).unwrap().unwrap();
        assert_eq!(
            (recent.horizon, recent.start_page),
            (now - RECENT_DAYS * day, 0)
        );
        let old = plan_pass(&s, now, Lane::Old).unwrap().unwrap();
        assert_eq!(old.horizon, now - 199 * day / 5 - 1);
        // 70 uploads in the last 14 days: page 1, started 2 pages early.
        assert_eq!(old.start_page, 0);
        assert_eq!(old.max_pages, 4 + PASS_SLACK_PAGES);
        // Mark everything older than 14 days: no older pass.
        let older: Vec<u64> = (71..=200).collect();
        s.set_marks(&older, Some(Mark::Viewed), now).unwrap();
        assert_eq!(plan_pass(&s, now, Lane::Old).unwrap(), None);
    }

    #[test]
    fn steps_until_the_horizon() {
        let mut p = Pass {
            started_at: 0,
            horizon: 100,
            next_page: 0,
            start_page: 0,
            max_pages: 10,
            refreshed: 0,
            finished_at: None,
            end: None,
        };
        p.step(&page(vec![t(1, 300), t(2, 200)]), 5).unwrap();
        assert_eq!((p.next_page, p.refreshed, p.finished_at), (1, 2, None));
        p.step(&page(vec![t(3, 150), t(4, 90)]), 6).unwrap();
        assert_eq!(p.finished_at, Some(6));
        assert!(Pass::due(Some(&p), PASS_EVERY_SECS, PASS_EVERY_SECS));
        assert!(!Pass::due(Some(&p), PASS_EVERY_SECS - 1, PASS_EVERY_SECS));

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
            start_page: 0,
            max_pages,
            refreshed: 0,
            finished_at: None,
            end: None,
        };
        assert_eq!(
            p(190).gap_secs(30, PASS_SPREAD_SECS),
            PASS_SPREAD_SECS / 190
        );
        assert_eq!(p(400).gap_secs(30, PASS_SPREAD_SECS), 30);
        assert_eq!(p(3).gap_secs(30, PASS_SPREAD_SECS), 600);
        assert_eq!(
            p(190).gap_secs(30, OLD_PASS_SPREAD_SECS),
            OLD_PASS_SPREAD_SECS / 190
        );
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
        let p = pass_page(&mut s, &mut src, 500, Lane::Recent)
            .await
            .unwrap()
            .unwrap();
        assert_eq!((p.next_page, p.finished_at), (1, None));
        let p = pass_page(&mut s, &mut src, 600, Lane::Recent)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(p.finished_at, Some(600));
        assert_eq!(load_pass(&s, Lane::Recent).unwrap(), Some(p));
        let rows = s.list_torrents(&Default::default()).unwrap();
        assert!(
            rows.iter()
                .filter(|r| r.id <= 2)
                .all(|r| r.seeders == 77 && r.stats_at == 500)
        );
    }

    #[tokio::test]
    async fn watch_saves_the_newest_page_and_stops_on_odd_ones() {
        let mut s = Store::open_in_memory().unwrap();
        let mut src = Pages(vec![page(vec![t(1, 300), t(2, 200)])]);
        assert_eq!(watch_page(&mut s, &mut src, 500, 0).await.unwrap(), 2);
        assert_eq!(s.get(WATCH_KEY).unwrap().as_deref(), Some("500"));
        assert_eq!(s.list_torrents(&Default::default()).unwrap().len(), 2);
        // Read again: the page is gone (empty), which pauses instead of passing.
        let err = watch_page(&mut s, &mut src, 600, 0).await.unwrap_err();
        assert!(err.to_string().contains("empty"));
        assert_eq!(s.get(WATCH_KEY).unwrap().as_deref(), Some("500"));
    }
}
