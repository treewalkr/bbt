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
use crate::store::{Snapshot, Store};
use anyhow::Result;
use rusqlite::params;
use serde::Serialize;
use std::collections::HashMap;

/// More marks than this in one go is a bulk mark.
pub const BULK: usize = 20;
/// Live ranking is among unmarked torrents uploaded in the last this many days.
pub const POOL_DAYS: i64 = 14;
/// "Top" means the first tenth of a ranking.
pub const TOP_SHARE: f64 = 0.10;
/// Upload days are counted in local time (UTC+7), like the rest of bbt.
const LOCAL_OFFSET_SECS: i64 = 7 * 3600;

pub(crate) const ITEM_COLUMNS: &str = "t.id, t.uploaded_at, t.seeders, t.leechers, t.snatched,
    t.size_bytes, t.free, t.category, t.uploader";

pub(crate) fn item(r: &rusqlite::Row) -> rusqlite::Result<Item> {
    Ok(Item {
        id: r.get(0)?,
        uploaded_at: r.get(1)?,
        seeders: r.get(2)?,
        leechers: r.get(3)?,
        snatched: r.get(4)?,
        size_bytes: r.get(5)?,
        free: crate::rank::free_share(r.get::<_, Option<String>>(6)?.as_deref()),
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
         FROM marks m CROSS JOIN torrents t ON t.id = m.torrent_id
         LEFT JOIN batch b ON b.at = m.updated_at
         WHERE t.sticky = 0 AND m.updated_at >= ?1
           AND NOT (m.state = 'viewed' AND COALESCE(b.n, 1) > ?2)
         ORDER BY m.updated_at, t.id"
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
            for &i in &targets {
                put.execute(params![
                    now,
                    pool[i].id,
                    grade,
                    m.name,
                    rank::position(&keys, i),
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

/// One model's results in one section.
#[derive(Debug, Serialize)]
pub struct Row {
    pub model: &'static str,
    pub label: &'static str,
    pub about: &'static str,
    pub baseline: bool,
    /// Share of your grades that landed in the model's top tenth (random: about 0.10).
    pub top: Option<f64>,
    /// How often a keener mark was ranked above a less keen one (random: 0.5).
    pub pairwise: Option<f64>,
    /// Share of torrents the model could score at all.
    pub coverage: Option<f64>,
}

#[derive(Debug, Serialize)]
pub struct Section {
    pub key: &'static str,
    pub title: &'static str,
    pub note: &'static str,
    /// Marked torrents counted.
    pub marks: usize,
    /// Upload days (backtests) or mark events (live) they came in.
    pub groups: usize,
    pub rows: Vec<Row>,
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub generated_at: i64,
    /// Only marks from the last this many days, when set.
    pub days: Option<i64>,
    pub top_share: f64,
    pub sections: Vec<Section>,
}

#[derive(Default, Clone, Copy)]
struct Tally {
    top: (f64, f64),
    pairs: (f64, f64),
    scored: usize,
    items: usize,
}

impl Tally {
    fn add(&mut self, items: &[(f64, u8)], scored: usize) {
        let (got, total) = rank::top_share(items, TOP_SHARE);
        let (wins, pairs) = rank::pairwise(items);
        self.top.0 += got;
        self.top.1 += total;
        self.pairs.0 += wins;
        self.pairs.1 += pairs;
        self.scored += scored;
        self.items += items.len();
    }

    fn row(&self, m: &'static rank::Model) -> Row {
        let ratio = |(a, b): (f64, f64)| (b > 0.0).then(|| a / b);
        Row {
            model: m.name,
            label: m.label,
            about: m.about,
            baseline: m.baseline,
            top: ratio(self.top),
            pairwise: ratio(self.pairs),
            coverage: ratio((self.scored as f64, self.items as f64)),
        }
    }
}

/// Compare every model against your marks.
pub fn report(store: &Store, now: i64, days: Option<i64>) -> Result<Report> {
    let since = days.map(|d| now - d * 86_400);
    let marks = marked(store, since)?;
    // Taste learns from every earlier mark, also those before the window.
    let all = if since.is_some() {
        marked(store, None)?
    } else {
        marks.clone()
    };
    let history = store.snapshots_for_uploads(i64::MIN, now)?;
    Ok(Report {
        generated_at: now,
        days,
        top_share: TOP_SHARE,
        sections: vec![
            live(store, since)?,
            backtest(&marks, &all, &history, false),
            backtest(&marks, &all, &history, true),
        ],
    })
}

fn live(store: &Store, since: Option<i64>) -> Result<Section> {
    let mut stmt = store.conn.prepare_cached(
        "SELECT model, grade, rank, pool, scored, at FROM rank_log WHERE at >= ?1",
    )?;
    // (score, grade, scored, in the model's top tenth)
    let mut by_model: HashMap<String, Vec<(f64, u8, bool, bool)>> = HashMap::new();
    let mut events = std::collections::HashSet::new();
    let rows = stmt.query_map([since.unwrap_or(i64::MIN)], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, u8>(1)?,
            r.get::<_, f64>(2)?,
            r.get::<_, f64>(3)?,
            r.get::<_, bool>(4)?,
            r.get::<_, i64>(5)?,
        ))
    })?;
    for row in rows {
        let (model, grade, rank, pool, scored, at) = row?;
        events.insert(at);
        // Higher is better: the share of the pool below it, counting itself as half,
        // so a model that ties everything sits at 0.5 whatever the pool size.
        let score = 1.0 - (rank - 0.5) / pool.max(1.0);
        let top = rank <= (pool * TOP_SHARE).ceil();
        by_model
            .entry(model)
            .or_default()
            .push((score, grade, scored, top));
    }
    let rows = MODELS
        .iter()
        .map(|m| {
            let logged = by_model.get(m.name).map(Vec::as_slice).unwrap_or_default();
            let ratio = |(a, b): (f64, f64)| (b > 0.0).then(|| a / b);
            let items: Vec<(f64, u8)> = logged.iter().map(|&(s, g, ..)| (s, g)).collect();
            let top = logged
                .iter()
                .fold((0.0, 0.0), |(got, total), &(_, g, _, top)| {
                    let g = g as f64;
                    (got + if top { g } else { 0.0 }, total + g)
                });
            Row {
                model: m.name,
                label: m.label,
                about: m.about,
                baseline: m.baseline,
                top: ratio(top),
                pairwise: ratio(rank::pairwise(&items)),
                coverage: ratio((
                    logged.iter().filter(|x| x.2).count() as f64,
                    logged.len() as f64,
                )),
            }
        })
        .collect();
    let marks = by_model.values().map(Vec::len).max().unwrap_or(0);
    Ok(Section {
        key: "live",
        title: "Live",
        note: "Where each model had a torrent among the last 14 days' unmarked ones, at the moment you marked it. No hindsight; grows as you mark.",
        marks,
        groups: events.len(),
        rows,
    })
}

/// The latest snapshot at or before `at`.
fn as_of(history: &HashMap<u64, Vec<Snapshot>>, id: u64, at: i64) -> Option<Snapshot> {
    let snaps = history.get(&id)?;
    snaps[..snaps.partition_point(|s| s.at <= at)]
        .last()
        .copied()
}

fn backtest(
    marks: &[Marked],
    all: &[Marked],
    history: &HashMap<u64, Vec<Snapshot>>,
    honest: bool,
) -> Section {
    let mut days: HashMap<i64, Vec<&Marked>> = HashMap::new();
    for m in marks {
        let day = (m.item.uploaded_at + LOCAL_OFFSET_SECS).div_euclid(86_400);
        days.entry(day).or_default().push(m);
    }
    let mut tallies = vec![Tally::default(); MODELS.len()];
    let (mut counted, mut groups) = (0, 0);
    for group in days.values() {
        // Ranked as of when you started on that day's uploads.
        let start = group.iter().map(|m| m.at).min().unwrap_or_default();
        let items: Vec<(Item, u8)> = group
            .iter()
            .filter_map(|m| {
                if !honest {
                    return Some((m.item.clone(), m.grade));
                }
                let s = as_of(history, m.item.id, start)?;
                Some((
                    Item {
                        seeders: s.seeders,
                        leechers: s.leechers,
                        snatched: s.snatched,
                        ..m.item.clone()
                    },
                    m.grade,
                ))
            })
            .collect();
        let first = items.first().map(|x| x.1);
        if items.iter().all(|x| Some(x.1) == first) {
            continue; // nothing to tell apart
        }
        let taste = taste_before(all, start);
        let ctx = Ctx {
            now: start,
            history,
            taste: &taste,
        };
        for (m, tally) in MODELS.iter().zip(&mut tallies) {
            let scores: Vec<Option<f64>> =
                items.iter().map(|(it, _)| (m.score)(it, &ctx)).collect();
            let keyed: Vec<(f64, u8)> = scores
                .iter()
                .zip(&items)
                .map(|(&s, (_, g))| (rank::key(s), *g))
                .collect();
            tally.add(&keyed, scores.iter().filter(|s| s.is_some()).count());
        }
        counted += items.len();
        groups += 1;
    }
    let (key, title, note) = if honest {
        (
            "honest",
            "Backtest, honest",
            "Each upload day's marked torrents, ranked with only the counts bbt had saved before you started marking them. Fills in as history builds up.",
        )
    } else {
        (
            "hindsight",
            "Backtest, hindsight",
            "Each upload day's marked torrents, ranked with today's counts. Flatters the crowd models: today's counts already show what became popular.",
        )
    };
    Section {
        key,
        title,
        note,
        marks: counted,
        groups,
        rows: MODELS.iter().zip(&tallies).map(|(m, t)| t.row(m)).collect(),
    }
}

/// The report as a plain-text table.
pub fn render(r: &Report) -> String {
    let pct = |v: Option<f64>| v.map_or("    -".into(), |v| format!("{:>4.0}%", v * 100.0));
    let num = |v: Option<f64>| v.map_or("    -".into(), |v| format!("{v:>5.2}"));
    let mut out = String::new();
    for s in &r.sections {
        out += &format!(
            "\n{}  ({} marks, {} {})\n{}\n\n",
            s.title,
            s.marks,
            s.groups,
            if s.key == "live" {
                "mark events"
            } else {
                "upload days"
            },
            s.note
        );
        out += &format!(
            "  {:<20} {:>8} {:>9} {:>9}\n",
            "model",
            format!("top {:.0}%", r.top_share * 100.0),
            "pairwise",
            "coverage"
        );
        let mut rows: Vec<&Row> = s.rows.iter().collect();
        rows.sort_by(|a, b| rank::key(b.pairwise).total_cmp(&rank::key(a.pairwise)));
        for row in rows {
            out += &format!(
                "  {:<20} {:>8} {:>9} {:>9}{}\n",
                row.model,
                pct(row.top),
                num(row.pairwise),
                pct(row.coverage),
                if row.baseline { "  (baseline)" } else { "" }
            );
        }
    }
    out += &format!(
        "\nRandom ranking: top {:.0}% about {:.0}%, pairwise 0.50.\n",
        r.top_share * 100.0,
        r.top_share * 100.0
    );
    out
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
    fn report_scores_models_against_marks() {
        let mut s = Store::open_in_memory().unwrap();
        // One upload day: the more seeders, the keener you were.
        let day = NOW - 3 * DAY;
        let ts: Vec<_> = (1..=8)
            .map(|i| t(i, day + i as i64, i as u32 * 10, "a"))
            .collect();
        s.upsert_torrents(&ts, day + 100).unwrap();
        for (id, mark) in [
            (1, Mark::Viewed),
            (2, Mark::Viewed),
            (3, Mark::Viewed),
            (4, Mark::ViewLater),
            (5, Mark::ViewLater),
            (6, Mark::DownloadLater),
            (7, Mark::DownloadLater),
            (8, Mark::Downloaded),
        ] {
            log_marks(&s, &[id], Some(mark), NOW).unwrap();
            s.set_marks(&[id], Some(mark), NOW).unwrap();
        }
        let r = report(&s, NOW + 10, None).unwrap();
        let get = |sec: &str, model: &str| {
            let sec = r.sections.iter().find(|x| x.key == sec).unwrap();
            let row = sec.rows.iter().find(|x| x.model == model).unwrap();
            (sec.marks, row.pairwise, row.top)
        };
        let (marks, pairwise, _) = get("hindsight", "seeders");
        assert_eq!((marks, pairwise), (8, Some(1.0)));
        // Snapshots exist from before the marks, so the honest backtest counts them too.
        assert_eq!(get("honest", "seeders").1, Some(1.0));
        // Live: the pool shrinks as you mark, so places differ, but the order holds.
        let (marks, pairwise, top) = get("live", "seeders");
        assert_eq!(marks, 8);
        assert!(pairwise.unwrap() > 0.9, "{pairwise:?}");
        assert!(top.unwrap() > 0.0);
        assert_eq!(
            get("live", "taste").1,
            Some(0.5),
            "too few marks: all unscored"
        );
        let text = render(&r);
        assert!(text.contains("Backtest, honest") && text.contains("seeders"));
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
