//! What bbt asked the tracker for, for the sync page: one row per sync, list refresh,
//! count pass or older-page load, and a running count of requests per day.

use crate::store::Store;
use anyhow::Result;
use rusqlite::params;
use serde::Serialize;

/// Rows kept; older ones are dropped as new ones arrive.
const KEEP: i64 = 500;
const REQUESTS_KEY: &str = "requests_day";

#[derive(Debug, Serialize, PartialEq)]
pub struct Entry {
    pub started_at: i64,
    pub finished_at: i64,
    /// `sync`, `top`, `pass`, `pass_old`, `older` or `backfill`.
    pub kind: String,
    pub pages: u32,
    pub new_count: u32,
    /// How it ended, in a few words.
    pub detail: String,
}

pub fn record(
    store: &Store,
    started_at: i64,
    finished_at: i64,
    kind: &str,
    pages: u32,
    new_count: u32,
    detail: &str,
) -> Result<()> {
    store.conn.execute(
        "INSERT INTO activity (started_at, finished_at, kind, pages, new_count, detail)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![started_at, finished_at, kind, pages, new_count, detail],
    )?;
    store.conn.execute(
        "DELETE FROM activity WHERE id <= (SELECT MAX(id) FROM activity) - ?1",
        [KEEP],
    )?;
    Ok(())
}

/// The latest `limit` entries, newest first.
pub fn recent(store: &Store, limit: u32) -> Result<Vec<Entry>> {
    let mut stmt = store.conn.prepare_cached(
        "SELECT started_at, finished_at, kind, pages, new_count, detail
         FROM activity ORDER BY id DESC LIMIT ?1",
    )?;
    let rows = stmt
        .query_map([limit], |r| {
            Ok(Entry {
                started_at: r.get(0)?,
                finished_at: r.get(1)?,
                kind: r.get(2)?,
                pages: r.get(3)?,
                new_count: r.get(4)?,
                detail: r.get(5)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Add `n` tracker requests to today's count (local day).
pub fn count_requests(store: &Store, now: i64, n: u32) -> Result<()> {
    if n == 0 {
        return Ok(());
    }
    let today = crate::older::today(now);
    let total = requests_today(store, now)? + n;
    store.set(REQUESTS_KEY, &format!("{today}:{total}"))
}

pub fn requests_today(store: &Store, now: i64) -> Result<u32> {
    let today = crate::older::today(now);
    Ok(store
        .get(REQUESTS_KEY)?
        .and_then(|v| {
            let (day, n) = v.split_once(':')?;
            (day == today).then(|| n.parse().ok()).flatten()
        })
        .unwrap_or(0))
}

/// One day of uploads in the gap-free range.
#[derive(Debug, Serialize, PartialEq)]
pub struct Day {
    /// Local midnight starting the day.
    pub day: i64,
    pub uploads: u32,
    /// Average age of that day's counts, in hours.
    pub age_h: f64,
}

/// Uploads per local day from `from` to `now`, with how old their counts are.
pub fn coverage_days(store: &Store, from: i64, now: i64) -> Result<Vec<Day>> {
    const OFFSET: i64 = 7 * 3600;
    let mut stmt = store.conn.prepare_cached(
        "SELECT (uploaded_at + ?3) / 86400, COUNT(*), AVG(?2 - stats_at) / 3600.0
         FROM torrents WHERE sticky = 0 AND uploaded_at >= ?1
         GROUP BY 1 ORDER BY 1",
    )?;
    let rows = stmt
        .query_map(params![from, now, OFFSET], |r| {
            Ok(Day {
                day: r.get::<_, i64>(0)? * 86_400 - OFFSET,
                uploads: r.get(1)?,
                age_h: r.get(2)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_and_counts() {
        let s = Store::open_in_memory().unwrap();
        record(&s, 1, 2, "sync", 1, 9, "caught up").unwrap();
        record(&s, 3, 4, "top", 3, 0, "done").unwrap();
        let r = recent(&s, 10).unwrap();
        assert_eq!(
            r.iter().map(|e| e.kind.as_str()).collect::<Vec<_>>(),
            ["top", "sync"]
        );
        let now = 1_800_000_000;
        count_requests(&s, now, 3).unwrap();
        count_requests(&s, now + 60, 2).unwrap();
        assert_eq!(requests_today(&s, now).unwrap(), 5);
        assert_eq!(requests_today(&s, now + 86_400).unwrap(), 0, "a new day");
    }
}
