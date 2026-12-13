//! Judging ranking models against how you marked torrents.
//!
//! Your marks are the answers: Viewed 0, View later 1, Download later 2, Downloaded 3.
//! A good model puts higher grades higher. Torrents marked Viewed with a bulk button
//! (more than `BULK` at once) are left out: nobody looked at each one.
//!
//! - Live: when you mark a torrent, every model's place for it among the unmarked
//!   torrents of the last `POOL_DAYS` days is logged (`rank_log`). No hindsight.
//! - Backtest: each upload day's marked torrents, ranked as of when you started
//!   marking them. "Hindsight" uses today's counts; "honest" uses only counts saved
//!   before then (`snapshots`), so it fills in as history builds up.

use crate::queries::Mark;
use crate::rank::{self, Ctx, Item, MODELS, Taste};
use crate::store::Store;
use anyhow::Result;
use rusqlite::params;

/// More marks than this in one go is a bulk mark.
pub const BULK: usize = 20;
/// Live ranking is among unmarked torrents uploaded in the last this many days.
pub const POOL_DAYS: i64 = 14;
/// "Top" means the first tenth of a ranking.
pub const TOP_SHARE: f64 = 0.10;

const ITEM_COLUMNS: &str = "t.id, t.uploaded_at, t.seeders, t.leechers, t.snatched,
    t.size_bytes, t.free IS NOT NULL, t.category, t.uploader";

fn item(r: &rusqlite::Row) -> rusqlite::Result<Item> {
    Ok(Item {
        id: r.get(0)?,
        uploaded_at: r.get(1)?,
        seeders: r.get(2)?,
        leechers: r.get(3)?,
        snatched: r.get(4)?,
        size_bytes: r.get(5)?,
        free: r.get(6)?,
        category: r.get(7)?,
        uploader: r.get(8)?,
    })
}

/// A torrent you marked, with today's counts.
#[derive(Debug, Clone)]
pub struct Marked {
    pub item: Item,
    pub grade: u8,
    /// When you marked it (its latest mark).
    pub at: i64,
}

/// Your marked torrents (latest mark of each), bulk Viewed ones left out.
pub fn marked(store: &Store, since: Option<i64>) -> Result<Vec<Marked>> {
    let sql = format!(
        "WITH batch AS (SELECT at, COUNT(*) AS n FROM mark_log GROUP BY at)
         SELECT {ITEM_COLUMNS}, m.state, m.updated_at
         FROM torrents t JOIN marks m ON m.torrent_id = t.id
         LEFT JOIN batch b ON b.at = m.updated_at
         WHERE t.sticky = 0 AND m.updated_at >= ?1
           AND NOT (m.state = 'viewed' AND COALESCE(b.n, 1) > ?2)
         ORDER BY m.updated_at"
    );
    let mut stmt = store.conn.prepare_cached(&sql)?;
    let rows = stmt.query_map(params![since.unwrap_or(i64::MIN), BULK as i64], |r| {
        let state: String = r.get(9)?;
        Ok((item(r)?, state, r.get::<_, i64>(10)?))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (item, state, at) = row?;
        if let Some(mark) = Mark::parse(&state) {
            out.push(Marked {
                item,
                grade: rank::grade(mark),
                at,
            });
        }
    }
    Ok(out)
}

/// What you had to choose from at `now`: unmarked torrents of the last `POOL_DAYS`.
fn pool(store: &Store, now: i64) -> Result<Vec<Item>> {
    let sql = format!(
        "SELECT {ITEM_COLUMNS} FROM torrents t LEFT JOIN marks m ON m.torrent_id = t.id
         WHERE m.state IS NULL AND t.sticky = 0 AND t.uploaded_at >= ?1"
    );
    let mut stmt = store.conn.prepare_cached(&sql)?;
    let rows = stmt
        .query_map([now - POOL_DAYS * 86_400], item)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Taste learned from the marks made before `before`.
pub fn taste_before(marks: &[Marked], before: i64) -> Taste {
    Taste::train(
        marks
            .iter()
            .filter(|m| m.at < before)
            .map(|m| (&m.item, m.grade)),
    )
}

/// Log every model's place for the torrents about to be marked. Call before the marks
/// are saved, while they are still in the pool. Moving torrents back to New forgets
/// their rows; changing a mark updates their grade.
pub fn log_marks(store: &Store, ids: &[u64], mark: Option<Mark>, now: i64) -> Result<usize> {
    let tx = store.conn.unchecked_transaction()?;
    let Some(mark) = mark else {
        let mut forget = tx.prepare_cached("DELETE FROM rank_log WHERE torrent_id = ?1")?;
        for &id in ids {
            forget.execute([id])?;
        }
        drop(forget);
        tx.commit()?;
        return Ok(0);
    };
    let grade = rank::grade(mark);
    {
        let mut regrade =
            tx.prepare_cached("UPDATE rank_log SET grade = ?2 WHERE torrent_id = ?1")?;
        for &id in ids {
            regrade.execute(params![id, grade])?;
        }
    }
    let bulk_viewed = mark == Mark::Viewed && ids.len() > BULK;
    let pool = pool(store, now)?;
    let targets: Vec<usize> = (0..pool.len())
        .filter(|&i| ids.contains(&pool[i].id))
        .collect();
    if bulk_viewed || targets.is_empty() {
        tx.commit()?;
        return Ok(0);
    }
    let history = store.snapshots_for_uploads(now - POOL_DAYS * 86_400, now)?;
    let taste = taste_before(&marked(store, None)?, now + 1);
    let ctx = Ctx {
        now,
        history: &history,
        taste: &taste,
    };
    let mut logged = 0;
    {
        let mut put = tx.prepare_cached(
            "INSERT INTO rank_log (at, torrent_id, grade, model, rank, pool, scored)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )?;
        for m in MODELS {
            let scores: Vec<Option<f64>> = pool.iter().map(|it| (m.score)(it, &ctx)).collect();
            let keys: Vec<f64> = scores.iter().map(|&s| rank::key(s)).collect();
            let pos = rank::positions(&keys);
            for &i in &targets {
                put.execute(params![
                    now,
                    pool[i].id,
                    grade,
                    m.name,
                    pos[i],
                    pool.len() as i64,
                    scores[i].is_some()
                ])?;
                logged += 1;
            }
        }
    }
    tx.commit()?;
    Ok(logged)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use bbt_domain::ListedTorrent;
    use chrono::{TimeZone, Utc};

    pub const DAY: i64 = 86_400;
    pub const NOW: i64 = 1_800_000_000;

    pub fn t(id: u64, at: i64, seeders: u32, uploader: &str) -> ListedTorrent {
        ListedTorrent {
            id,
            hash_id: id,
            category: 1,
            title: format!("t{id}"),
            poster_url: None,
            preview_url: None,
            uploaded_at: Utc.timestamp_opt(at, 0).unwrap(),
            size_bytes: 1 << 30,
            files: 1,
            snatched: seeders,
            seeders,
            leechers: 0,
            free: None,
            multiplier: None,
            uploader: Some(uploader.into()),
            uploader_id: None,
            sticky: false,
        }
    }

    fn rows(s: &Store) -> Vec<(u64, u8, String, f64, i64)> {
        s.conn
            .prepare("SELECT torrent_id, grade, model, rank, pool FROM rank_log ORDER BY model, torrent_id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    #[test]
    fn logs_each_models_place_at_mark_time() {
        let mut s = Store::open_in_memory().unwrap();
        // 3 in the pool, 1 too old for it.
        s.upsert_torrents(
            &[
                t(1, NOW - DAY, 50, "a"),
                t(2, NOW - 2 * DAY, 5, "a"),
                t(3, NOW - 3 * DAY, 500, "a"),
                t(4, NOW - 20 * DAY, 9, "a"),
            ],
            NOW - 10,
        )
        .unwrap();
        assert_eq!(
            log_marks(&s, &[2, 4], Some(Mark::Downloaded), NOW).unwrap(),
            MODELS.len()
        );
        let r = rows(&s);
        let seeders = r.iter().find(|x| x.2 == "seeders").unwrap();
        assert_eq!(
            *seeders,
            (2, 3, "seeders".into(), 3.0, 3),
            "fewest seeders of 3"
        );
        let newest = r.iter().find(|x| x.2 == "newest").unwrap();
        assert_eq!(newest.3, 2.0);

        log_marks(&s, &[2], Some(Mark::ViewLater), NOW + 5).unwrap();
        assert!(rows(&s).iter().all(|x| x.1 == 1), "regraded");
        log_marks(&s, &[2], None, NOW + 6).unwrap();
        assert!(rows(&s).is_empty(), "back to New forgets");

        let many: Vec<u64> = (1..=21).collect();
        assert_eq!(
            log_marks(&s, &many, Some(Mark::Viewed), NOW).unwrap(),
            0,
            "bulk Viewed"
        );
    }

    #[test]
    fn bulk_viewed_marks_are_left_out() {
        let mut s = Store::open_in_memory().unwrap();
        let all: Vec<_> = (1..=30).map(|i| t(i, NOW - DAY, 1, "a")).collect();
        s.upsert_torrents(&all, NOW).unwrap();
        let bulk: Vec<u64> = (1..=25).collect();
        s.set_marks(&bulk, Some(Mark::Viewed), NOW).unwrap();
        s.set_marks(&[26], Some(Mark::Viewed), NOW + 1).unwrap();
        s.set_marks(&[27, 28], Some(Mark::Downloaded), NOW + 2)
            .unwrap();
        let ids: Vec<(u64, u8)> = marked(&s, None)
            .unwrap()
            .iter()
            .map(|m| (m.item.id, m.grade))
            .collect();
        assert_eq!(ids, [(26, 0), (27, 3), (28, 3)]);
    }
}
