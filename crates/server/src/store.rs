//! SQLite storage: torrents, the user's marks, sync history and small settings.

use anyhow::Result;
use bbt_domain::{Counts, ListedTorrent, release_code};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::BTreeMap;
use std::path::Path;

const SCHEMA: &str = "
CREATE TABLE torrents (
    id            INTEGER PRIMARY KEY,
    hash_id      INTEGER NOT NULL,
    category      INTEGER NOT NULL,
    title         TEXT    NOT NULL,
    poster_url    TEXT,
    preview_url   TEXT,
    uploaded_at   INTEGER NOT NULL,
    size_bytes    INTEGER NOT NULL,
    files         INTEGER NOT NULL,
    snatched      INTEGER NOT NULL,
    seeders       INTEGER NOT NULL,
    leechers      INTEGER NOT NULL,
    free          TEXT,
    multiplier    TEXT,
    uploader_id   INTEGER,
    uploader      TEXT,
    sticky        INTEGER NOT NULL,
    first_seen_at INTEGER NOT NULL,
    stats_at      INTEGER NOT NULL
);
CREATE INDEX torrents_uploaded_at ON torrents(uploaded_at);

-- No row means the torrent is new (not sorted yet).
CREATE TABLE marks (
    torrent_id INTEGER PRIMARY KEY REFERENCES torrents(id),
    state      TEXT NOT NULL CHECK (state IN ('viewed','view_later','download_later','downloaded')),
    updated_at INTEGER NOT NULL
);

CREATE TABLE sync_runs (
    id          INTEGER PRIMARY KEY,
    started_at  INTEGER NOT NULL,
    finished_at INTEGER,
    cutoff      INTEGER NOT NULL,
    pages       INTEGER NOT NULL DEFAULT 0,
    new_count   INTEGER NOT NULL DEFAULT 0,
    stop_reason TEXT
);

CREATE TABLE kv (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
";

/// Cached parts of each torrent's details page (images never change; the
/// download link expires, so it is not stored).
const SCHEMA_V2: &str = "
CREATE TABLE details (
    torrent_id INTEGER PRIMARY KEY REFERENCES torrents(id),
    images     TEXT    NOT NULL,
    fetched_at INTEGER NOT NULL
);
";

/// The user's 1–5 star rating, separate from marks. No row means unrated.
const SCHEMA_V3: &str = "
CREATE TABLE ratings (
    torrent_id INTEGER PRIMARY KEY REFERENCES torrents(id),
    stars      INTEGER NOT NULL CHECK (stars BETWEEN 1 AND 5),
    updated_at INTEGER NOT NULL
);
";

/// Details saved before screenshot links were followed are missing those
/// screenshots; forget them so each is fetched again the next time it is opened.
const SCHEMA_V4: &str = "DELETE FROM details;";

/// Same again for details saved before description links were followed.
const SCHEMA_V5: &str = "DELETE FROM details;";

/// Every mark change, so "did I already sort this?" can be answered later.
/// `state` is NULL when the torrent went back to New. Starts with today's marks.
const SCHEMA_V6: &str = "
CREATE TABLE mark_log (
    id         INTEGER PRIMARY KEY,
    torrent_id INTEGER NOT NULL REFERENCES torrents(id),
    state      TEXT,
    at         INTEGER NOT NULL
);
CREATE INDEX mark_log_torrent ON mark_log (torrent_id, at);
INSERT INTO mark_log (torrent_id, state, at) SELECT torrent_id, state, updated_at FROM marks;
";

/// The release code read from each title (see `bbt_domain::release_code`), so
/// other uploads of the same release can be found. Filled for old rows on upgrade.
const SCHEMA_V7: &str = "
ALTER TABLE torrents ADD COLUMN release TEXT;
CREATE INDEX torrents_release ON torrents (release);
";

/// The tracker's most seeded torrents, in its order (see `top`). Replaced on each read.
const SCHEMA_V8: &str = "
CREATE TABLE top_seeded (
    rank       INTEGER PRIMARY KEY,
    torrent_id INTEGER NOT NULL REFERENCES torrents(id)
);
";

/// Counts over time, for trends and for judging ranking models with only what was
/// known at the time. A row is written when a torrent's counts change; upgrading
/// starts the history with the counts each torrent has now.
const SCHEMA_V9: &str = "
CREATE TABLE snapshots (
    torrent_id INTEGER NOT NULL,
    at         INTEGER NOT NULL,
    seeders    INTEGER NOT NULL,
    leechers   INTEGER NOT NULL,
    snatched   INTEGER NOT NULL,
    PRIMARY KEY (torrent_id, at)
) WITHOUT ROWID;
INSERT INTO snapshots (torrent_id, at, seeders, leechers, snatched)
    SELECT id, stats_at, seeders, leechers, snatched FROM torrents WHERE stats_at IS NOT NULL;
";

/// Where each ranking model placed a torrent at the moment you marked it, among the
/// unmarked torrents of the last two weeks (see `evaluate`). `rank` is 1-based; tied
/// torrents share the average place. `scored` is 0 when the model had nothing to go on.
const SCHEMA_V10: &str = "
CREATE TABLE rank_log (
    at         INTEGER NOT NULL,
    torrent_id INTEGER NOT NULL,
    grade      INTEGER NOT NULL,
    model      TEXT    NOT NULL,
    rank       REAL    NOT NULL,
    pool       INTEGER NOT NULL,
    scored     INTEGER NOT NULL
);
CREATE INDEX rank_log_model ON rank_log (model, at);
CREATE INDEX rank_log_torrent ON rank_log (torrent_id);
";

/// What was asked of the tracker, for the sync page (see `activity`).
const SCHEMA_V11: &str = "
CREATE TABLE activity (
    id          INTEGER PRIMARY KEY,
    started_at  INTEGER NOT NULL,
    finished_at INTEGER NOT NULL,
    kind        TEXT    NOT NULL,
    pages       INTEGER NOT NULL,
    new_count   INTEGER NOT NULL,
    detail      TEXT    NOT NULL
);
";

/// The catalog (see `catalog`): drives, the torrents bbt holds the .torrent file of,
/// and each of their files. `held` keeps a torrent's last known place after the
/// torrent client forgets it.
const SCHEMA_V12: &str = "
CREATE TABLE volumes (
    id          INTEGER PRIMARY KEY,
    mount       TEXT    NOT NULL UNIQUE,
    name        TEXT    NOT NULL,
    uuid        TEXT,
    fs          TEXT,
    writable    INTEGER,
    total_bytes INTEGER,
    free_bytes  INTEGER,
    connected   INTEGER NOT NULL DEFAULT 0,
    seen_at     INTEGER
);
CREATE TABLE held (
    hash         TEXT    PRIMARY KEY,
    name         TEXT    NOT NULL,
    size_bytes   INTEGER NOT NULL,
    files        INTEGER NOT NULL,
    piece_length INTEGER NOT NULL,
    release      TEXT,
    torrent_id   INTEGER REFERENCES torrents(id),
    linked_by    TEXT,
    saved_at     INTEGER NOT NULL,
    in_client    INTEGER NOT NULL DEFAULT 0,
    volume_id    INTEGER REFERENCES volumes(id),
    path         TEXT,
    added_at     INTEGER,
    done_at      INTEGER,
    complete     INTEGER NOT NULL DEFAULT 0,
    wanted_files INTEGER,
    wanted_bytes INTEGER,
    found_files  INTEGER,
    found_bytes  INTEGER,
    checked_at   INTEGER,
    scanned_at   INTEGER
) WITHOUT ROWID;
CREATE INDEX held_torrent ON held (torrent_id);
CREATE INDEX held_release ON held (release);
CREATE TABLE held_files (
    hash       TEXT    NOT NULL REFERENCES held(hash),
    idx        INTEGER NOT NULL,
    path       TEXT    NOT NULL,
    size_bytes INTEGER NOT NULL,
    pad        INTEGER NOT NULL,
    wanted     INTEGER NOT NULL DEFAULT 1,
    on_disk    INTEGER,
    sig        TEXT,
    PRIMARY KEY (hash, idx)
) WITHOUT ROWID;
CREATE INDEX held_files_size ON held_files (size_bytes);
";

/// Whether the torrent client has finished each file, by its own record: NULL when
/// the record doesn't say.
const SCHEMA_V13: &str = "ALTER TABLE held_files ADD COLUMN done INTEGER;";
/// Files put in place as a second name for a file you had ("Use my copy"), once the
/// torrent client checked them and found them good: the two take one file's room.
const SCHEMA_V14: &str = "
CREATE TABLE shared_files (
    hash    TEXT    NOT NULL,
    idx     INTEGER NOT NULL,
    of_hash TEXT    NOT NULL,
    of_idx  INTEGER NOT NULL,
    made_at INTEGER NOT NULL,
    PRIMARY KEY (hash, idx)
) WITHOUT ROWID;
";
/// What freeing the room of files held twice left behind (see `dedup`): pairs of
/// files of one size that were read and found to differ, and files bbt removed
/// itself, which no torrent holds any more whatever the client's record still says.
const SCHEMA_V15: &str = "
CREATE TABLE unlike_files (
    hash       TEXT    NOT NULL,
    idx        INTEGER NOT NULL,
    other_hash TEXT    NOT NULL,
    other_idx  INTEGER NOT NULL,
    found_at   INTEGER NOT NULL,
    PRIMARY KEY (hash, idx, other_hash, other_idx)
) WITHOUT ROWID;
CREATE TABLE removed_files (
    hash       TEXT    NOT NULL,
    idx        INTEGER NOT NULL,
    removed_at INTEGER NOT NULL,
    PRIMARY KEY (hash, idx)
) WITHOUT ROWID;
";

/// Torrents bbt moved (see `moves`): the client's record names the old place for some
/// minutes after, and a scan in between must not put them back there.
const SCHEMA_V16: &str = "
CREATE TABLE moved_torrents (
    hash      TEXT    PRIMARY KEY,
    old_path  TEXT    NOT NULL,
    volume_id INTEGER NOT NULL,
    path      TEXT    NOT NULL,
    moved_at  INTEGER NOT NULL
) WITHOUT ROWID;
";

/// Snapshots older than this are thinned to the last one of each day.
pub const SNAPSHOT_FULL_DAYS: i64 = 45;

/// Record a torrent's counts at `at`, unless they are the same as its last snapshot.
const SNAPSHOT_SQL: &str = "
INSERT INTO snapshots (torrent_id, at, seeders, leechers, snatched)
SELECT ?1, ?2, ?3, ?4, ?5
WHERE NOT EXISTS (
    SELECT 1 FROM (SELECT seeders, leechers, snatched FROM snapshots
                   WHERE torrent_id = ?1 ORDER BY at DESC LIMIT 1) last
    WHERE last.seeders = ?3 AND last.leechers = ?4 AND last.snatched = ?5)
ON CONFLICT (torrent_id, at) DO UPDATE SET seeders = excluded.seeders,
    leechers = excluded.leechers, snatched = excluded.snatched";

pub struct Store {
    pub(crate) conn: Connection,
}

/// A torrent's counts as read at one moment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Snapshot {
    pub at: i64,
    pub seeders: u32,
    pub leechers: u32,
    pub snatched: u32,
}

/// Summary of a finished sync run.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct SyncRun {
    pub started_at: i64,
    pub finished_at: Option<i64>,
    pub pages: u32,
    pub new_count: u32,
    pub stop_reason: Option<String>,
}

/// Read the release code from every stored title.
fn fill_release_codes(conn: &Connection) -> Result<()> {
    let titles: Vec<(u64, String)> = conn
        .prepare("SELECT id, title FROM torrents")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut set = conn.prepare("UPDATE torrents SET release = ?2 WHERE id = ?1")?;
    for (id, title) in titles {
        set.execute(params![id, release_code(&title)])?;
    }
    Ok(())
}

impl Store {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::init(Connection::open(path)?)
    }

    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if version < 1 {
            conn.execute_batch(SCHEMA)?;
            conn.pragma_update(None, "user_version", 1)?;
        }
        if version < 2 {
            conn.execute_batch(SCHEMA_V2)?;
            conn.pragma_update(None, "user_version", 2)?;
        }
        if version < 3 {
            conn.execute_batch(SCHEMA_V3)?;
            conn.pragma_update(None, "user_version", 3)?;
        }
        if version < 4 {
            conn.execute_batch(SCHEMA_V4)?;
            conn.pragma_update(None, "user_version", 4)?;
        }
        if version < 5 {
            conn.execute_batch(SCHEMA_V5)?;
            conn.pragma_update(None, "user_version", 5)?;
        }
        if version < 6 {
            conn.execute_batch(SCHEMA_V6)?;
            conn.pragma_update(None, "user_version", 6)?;
        }
        if version < 7 {
            let tx = conn.unchecked_transaction()?; // the column and its values land together
            tx.execute_batch(SCHEMA_V7)?;
            fill_release_codes(&tx)?;
            tx.pragma_update(None, "user_version", 7)?;
            tx.commit()?;
        }
        if version < 8 {
            conn.execute_batch(SCHEMA_V8)?;
            conn.pragma_update(None, "user_version", 8)?;
        }
        if version < 9 {
            let tx = conn.unchecked_transaction()?;
            tx.execute_batch(SCHEMA_V9)?;
            tx.pragma_update(None, "user_version", 9)?;
            tx.commit()?;
        }
        if version < 10 {
            conn.execute_batch(SCHEMA_V10)?;
            conn.pragma_update(None, "user_version", 10)?;
        }
        if version < 11 {
            conn.execute_batch(SCHEMA_V11)?;
            conn.pragma_update(None, "user_version", 11)?;
        }
        if version < 12 {
            let tx = conn.unchecked_transaction()?;
            tx.execute_batch(SCHEMA_V12)?;
            tx.pragma_update(None, "user_version", 12)?;
            tx.commit()?;
        }
        if version < 13 {
            let tx = conn.unchecked_transaction()?;
            tx.execute_batch(SCHEMA_V13)?;
            tx.pragma_update(None, "user_version", 13)?;
            tx.commit()?;
        }
        if version < 14 {
            let tx = conn.unchecked_transaction()?;
            tx.execute_batch(SCHEMA_V14)?;
            tx.pragma_update(None, "user_version", 14)?;
            tx.commit()?;
        }
        if version < 15 {
            let tx = conn.unchecked_transaction()?;
            tx.execute_batch(SCHEMA_V15)?;
            tx.pragma_update(None, "user_version", 15)?;
            tx.commit()?;
        }
        if version < 16 {
            let tx = conn.unchecked_transaction()?;
            tx.execute_batch(SCHEMA_V16)?;
            tx.pragma_update(None, "user_version", 16)?;
            tx.commit()?;
        }
        Ok(Self { conn })
    }

    /// Insert new torrents and refresh counts on known ones. Marks are never touched.
    /// Returns how many torrents were new.
    pub fn upsert_torrents(&mut self, torrents: &[ListedTorrent], now: i64) -> Result<u32> {
        let tx = self.conn.transaction()?;
        let mut new = 0;
        {
            let mut insert = tx.prepare_cached(
                "INSERT OR IGNORE INTO torrents (id, hash_id, category, title, poster_url, preview_url,
                    uploaded_at, size_bytes, files, snatched, seeders, leechers, free, multiplier,
                    uploader_id, uploader, sticky, first_seen_at, stats_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?18)",
            )?;
            let mut update = tx.prepare_cached(
                "UPDATE torrents SET title=?2, poster_url=?3, preview_url=?4, snatched=?5, seeders=?6,
                    leechers=?7, free=?8, multiplier=?9, sticky=?10, stats_at=?11
                 WHERE id=?1",
            )?;
            let mut release = tx.prepare_cached("UPDATE torrents SET release=?2 WHERE id=?1")?;
            let mut snapshot = tx.prepare_cached(SNAPSHOT_SQL)?;
            for t in torrents {
                let inserted = insert.execute(params![
                    t.id,
                    t.hash_id,
                    t.category,
                    t.title,
                    t.poster_url,
                    t.preview_url,
                    t.uploaded_at.timestamp(),
                    t.size_bytes,
                    t.files,
                    t.snatched,
                    t.seeders,
                    t.leechers,
                    t.free,
                    t.multiplier,
                    t.uploader_id,
                    t.uploader,
                    t.sticky,
                    now,
                ])?;
                if inserted == 1 {
                    new += 1;
                } else {
                    update.execute(params![
                        t.id,
                        t.title,
                        t.poster_url,
                        t.preview_url,
                        t.snatched,
                        t.seeders,
                        t.leechers,
                        t.free,
                        t.multiplier,
                        t.sticky,
                        now,
                    ])?;
                }
                release.execute(params![t.id, release_code(&t.title)])?;
                snapshot.execute(params![t.id, now, t.seeders, t.leechers, t.snatched])?;
            }
        }
        tx.commit()?;
        Ok(new)
    }

    /// `(hash_id, title)` of a stored torrent.
    pub fn torrent_ref(&self, id: u64) -> Result<Option<(u64, String)>> {
        Ok(self
            .conn
            .query_row(
                "SELECT hash_id, title FROM torrents WHERE id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
    }

    /// Live counts read from the torrent's details page.
    pub fn save_counts(&self, id: u64, c: &Counts, now: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE torrents SET seeders=?2, leechers=?3, snatched=?4, stats_at=?5 WHERE id=?1",
            params![id, c.seeders, c.leechers, c.snatched, now],
        )?;
        self.conn.execute(
            SNAPSHOT_SQL,
            params![id, now, c.seeders, c.leechers, c.snatched],
        )?;
        Ok(())
    }

    /// Keep only the last snapshot of each day for snapshots older than
    /// `SNAPSHOT_FULL_DAYS`. Returns how many were removed.
    pub fn thin_snapshots(&self, now: i64) -> Result<usize> {
        Ok(self.conn.execute(
            "DELETE FROM snapshots AS s
             WHERE s.at < ?1 AND EXISTS (
                 SELECT 1 FROM snapshots n WHERE n.torrent_id = s.torrent_id
                     AND n.at > s.at AND n.at / 86400 = s.at / 86400)",
            [now - SNAPSHOT_FULL_DAYS * 86_400],
        )?)
    }

    /// Snapshots at or before `until` of every torrent uploaded at or after
    /// `uploaded_from`, oldest first. The torrents lead (CROSS JOIN), so only their own
    /// snapshots are read, each torrent's in the order they are stored in: by time.
    pub fn snapshots_for_uploads(
        &self,
        uploaded_from: i64,
        until: i64,
    ) -> Result<std::collections::HashMap<u64, Vec<Snapshot>>> {
        let mut out: std::collections::HashMap<u64, Vec<Snapshot>> = Default::default();
        let mut stmt = self.conn.prepare_cached(
            "SELECT s.torrent_id, s.at, s.seeders, s.leechers, s.snatched
             FROM torrents t CROSS JOIN snapshots s ON s.torrent_id = t.id
             WHERE t.uploaded_at >= ?1 AND s.at <= ?2",
        )?;
        let rows = stmt.query_map(params![uploaded_from, until], |r| {
            Ok((
                r.get::<_, u64>(0)?,
                Snapshot {
                    at: r.get(1)?,
                    seeders: r.get(2)?,
                    leechers: r.get(3)?,
                    snatched: r.get(4)?,
                },
            ))
        })?;
        for row in rows {
            let (id, snap) = row?;
            out.entry(id).or_default().push(snap);
        }
        Ok(out)
    }

    /// Every snapshot of these torrents at or before `until`, oldest first.
    pub fn snapshots(
        &self,
        ids: &[u64],
        until: i64,
    ) -> Result<std::collections::HashMap<u64, Vec<Snapshot>>> {
        let mut out: std::collections::HashMap<u64, Vec<Snapshot>> = Default::default();
        let mut stmt = self.conn.prepare_cached(
            "SELECT at, seeders, leechers, snatched FROM snapshots
             WHERE torrent_id = ?1 AND at <= ?2 ORDER BY at",
        )?;
        for &id in ids {
            let rows = stmt
                .query_map(params![id, until], |r| {
                    Ok(Snapshot {
                        at: r.get(0)?,
                        seeders: r.get(1)?,
                        leechers: r.get(2)?,
                        snatched: r.get(3)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            if !rows.is_empty() {
                out.insert(id, rows);
            }
        }
        Ok(out)
    }

    /// When the torrent's counts were last read, if it is known.
    pub fn stats_at(&self, id: u64) -> Result<Option<i64>> {
        Ok(self
            .conn
            .query_row("SELECT stats_at FROM torrents WHERE id = ?1", [id], |r| {
                r.get(0)
            })
            .optional()?)
    }

    pub fn cached_images(&self, id: u64) -> Result<Option<Vec<String>>> {
        let json: Option<String> = self
            .conn
            .prepare_cached("SELECT images FROM details WHERE torrent_id = ?1")?
            .query_row([id], |r| r.get(0))
            .optional()?;
        Ok(json.map(|j| serde_json::from_str(&j)).transpose()?)
    }

    /// `cached_images` of each of these torrents that has them.
    pub fn cached_images_of(&self, ids: &[u64]) -> Result<BTreeMap<u64, Vec<String>>> {
        let mut out = BTreeMap::new();
        for &id in ids {
            if let Some(images) = self.cached_images(id)? {
                out.insert(id, images);
            }
        }
        Ok(out)
    }

    pub fn save_images(&self, id: u64, images: &[String], now: i64) -> Result<()> {
        self.conn.execute(
            "INSERT INTO details (torrent_id, images, fetched_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(torrent_id) DO UPDATE SET images = excluded.images,
                 fetched_at = excluded.fetched_at",
            params![id, serde_json::to_string(images)?, now],
        )?;
        Ok(())
    }

    /// Non-sticky torrents uploaded at or after `t`.
    pub fn count_uploaded_since(&self, t: i64) -> Result<u64> {
        Ok(self.conn.query_row(
            "SELECT COUNT(*) FROM torrents WHERE sticky = 0 AND uploaded_at >= ?1",
            [t],
            |r| r.get(0),
        )?)
    }

    /// Upload time of the oldest non-sticky torrent, if there is one.
    pub fn oldest_upload(&self) -> Result<Option<i64>> {
        Ok(self.conn.query_row(
            "SELECT MIN(uploaded_at) FROM torrents WHERE sticky = 0",
            [],
            |r| r.get(0),
        )?)
    }

    pub fn torrent_count(&self) -> Result<u64> {
        Ok(self
            .conn
            .query_row("SELECT COUNT(*) FROM torrents", [], |r| r.get(0))?)
    }

    pub fn start_sync(&self, now: i64, cutoff: i64) -> Result<i64> {
        self.conn.execute(
            "INSERT INTO sync_runs (started_at, cutoff) VALUES (?1, ?2)",
            params![now, cutoff],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn finish_sync(
        &self,
        run_id: i64,
        now: i64,
        pages: u32,
        new_count: u32,
        stop_reason: &str,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE sync_runs SET finished_at=?2, pages=?3, new_count=?4, stop_reason=?5 WHERE id=?1",
            params![run_id, now, pages, new_count, stop_reason],
        )?;
        Ok(())
    }

    /// Most recent run that finished, whatever its outcome.
    pub fn last_sync(&self) -> Result<Option<SyncRun>> {
        Ok(self
            .conn
            .query_row(
                "SELECT started_at, finished_at, pages, new_count, stop_reason FROM sync_runs
                 WHERE finished_at IS NOT NULL ORDER BY id DESC LIMIT 1",
                [],
                |r| {
                    Ok(SyncRun {
                        started_at: r.get(0)?,
                        finished_at: r.get(1)?,
                        pages: r.get(2)?,
                        new_count: r.get(3)?,
                        stop_reason: r.get(4)?,
                    })
                },
            )
            .optional()?)
    }

    /// Start time of the most recent sync attempt, finished or not (for the cooldown).
    pub fn last_sync_attempt(&self) -> Result<Option<i64>> {
        Ok(self
            .conn
            .query_row("SELECT MAX(started_at) FROM sync_runs", [], |r| r.get(0))?)
    }

    /// Store the most seeded list, best first. Every id must already be a torrent.
    pub fn replace_top_seeded(&mut self, ids: &[u64]) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM top_seeded", [])?;
        {
            let mut insert =
                tx.prepare("INSERT INTO top_seeded (rank, torrent_id) VALUES (?1, ?2)")?;
            for (rank, id) in ids.iter().enumerate() {
                insert.execute(params![rank, id])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Non-sticky torrents in the most seeded list, like the other list counts.
    pub fn count_top_seeded(&self) -> Result<u64> {
        Ok(self.conn.query_row(
            "SELECT COUNT(*) FROM top_seeded p JOIN torrents t ON t.id = p.torrent_id
                 LEFT JOIN marks m ON m.torrent_id = t.id
             WHERE t.sticky = 0 AND m.state IS NULL",
            [],
            |r| r.get(0),
        )?)
    }

    pub fn get(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT value FROM kv WHERE key=?1", [key], |r| r.get(0))
            .optional()?)
    }

    pub fn set(&self, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO kv (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![key, value],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Utc};

    fn torrent(id: u64, seeders: u32) -> ListedTorrent {
        ListedTorrent {
            id,
            hash_id: id + 1,
            category: 3,
            title: format!("Sample {id}"),
            poster_url: None,
            preview_url: None,
            uploaded_at: Utc.with_ymd_and_hms(2026, 11, 14, 10, 0, 0).unwrap(),
            size_bytes: 1024,
            files: 1,
            snatched: 0,
            seeders,
            leechers: 0,
            free: None,
            multiplier: None,
            uploader_id: Some(1),
            uploader: Some("up".into()),
            sticky: false,
        }
    }

    #[test]
    fn counts_only_new_torrents_and_refreshes_stats() {
        let mut s = Store::open_in_memory().unwrap();
        assert_eq!(
            s.upsert_torrents(&[torrent(1, 5), torrent(2, 5)], 100)
                .unwrap(),
            2
        );
        assert_eq!(
            s.upsert_torrents(&[torrent(2, 9), torrent(3, 1)], 200)
                .unwrap(),
            1
        );
        assert_eq!(s.torrent_count().unwrap(), 3);
        let (seeders, first_seen, stats_at): (u32, i64, i64) = s
            .conn
            .query_row(
                "SELECT seeders, first_seen_at, stats_at FROM torrents WHERE id=2",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!((seeders, first_seen, stats_at), (9, 100, 200));
    }

    #[test]
    fn keeps_marks_when_torrent_is_seen_again() {
        let mut s = Store::open_in_memory().unwrap();
        s.upsert_torrents(&[torrent(1, 5)], 100).unwrap();
        s.conn
            .execute(
                "INSERT INTO marks (torrent_id, state, updated_at) VALUES (1, 'viewed', 150)",
                [],
            )
            .unwrap();
        s.upsert_torrents(&[torrent(1, 7)], 200).unwrap();
        let state: String = s
            .conn
            .query_row("SELECT state FROM marks WHERE torrent_id=1", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(state, "viewed");
    }

    #[test]
    fn snapshots_record_only_changed_counts() {
        let mut s = Store::open_in_memory().unwrap();
        s.upsert_torrents(&[torrent(1, 5), torrent(2, 1)], 100)
            .unwrap();
        s.upsert_torrents(&[torrent(1, 5), torrent(2, 2)], 200)
            .unwrap();
        s.save_counts(
            1,
            &Counts {
                seeders: 8,
                leechers: 1,
                snatched: 3,
            },
            300,
        )
        .unwrap();
        let snaps = s.snapshots(&[1, 2, 3], 1_000).unwrap();
        let at = |id| {
            snaps[&id]
                .iter()
                .map(|x| (x.at, x.seeders))
                .collect::<Vec<_>>()
        };
        assert_eq!(at(1), [(100, 5), (300, 8)], "unchanged at 200: no row");
        assert_eq!(at(2), [(100, 1), (200, 2)]);
        assert!(!snaps.contains_key(&3));
        let uploaded = torrent(1, 5).uploaded_at.timestamp();
        assert_eq!(s.snapshots_for_uploads(uploaded, 1_000).unwrap(), snaps);
        assert!(
            s.snapshots_for_uploads(uploaded + 1, 1_000)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            s.snapshots(&[1], 250).unwrap()[&1].len(),
            1,
            "only up to `until`"
        );
    }

    #[test]
    fn thins_old_snapshots_to_one_a_day() {
        let mut s = Store::open_in_memory().unwrap();
        let day = 86_400;
        for (i, at) in [day + 10, day + 20, day + 30, 2 * day + 5]
            .into_iter()
            .enumerate()
        {
            s.upsert_torrents(&[torrent(1, i as u32)], at).unwrap();
        }
        let now = 2 * day + SNAPSHOT_FULL_DAYS * day + 1;
        assert_eq!(s.thin_snapshots(now).unwrap(), 2);
        let left: Vec<i64> = s.snapshots(&[1], now).unwrap()[&1]
            .iter()
            .map(|x| x.at)
            .collect();
        assert_eq!(left, [day + 30, 2 * day + 5]);
    }

    #[test]
    fn records_sync_runs() {
        let s = Store::open_in_memory().unwrap();
        assert_eq!(s.last_sync().unwrap(), None);
        let id = s.start_sync(1000, 500).unwrap();
        assert_eq!(s.last_sync().unwrap(), None);
        assert_eq!(s.last_sync_attempt().unwrap(), Some(1000));
        s.finish_sync(id, 1010, 2, 40, "reached cutoff").unwrap();
        let run = s.last_sync().unwrap().unwrap();
        assert_eq!((run.pages, run.new_count), (2, 40));
        assert_eq!(run.stop_reason.as_deref(), Some("reached cutoff"));
    }

    #[test]
    fn caches_images() {
        let mut s = Store::open_in_memory().unwrap();
        s.upsert_torrents(&[torrent(1, 5)], 100).unwrap();
        assert_eq!(s.torrent_ref(1).unwrap(), Some((2, "Sample 1".into())));
        assert_eq!(s.torrent_ref(9).unwrap(), None);
        assert_eq!(s.cached_images(1).unwrap(), None);
        s.save_images(1, &["https://a/1.jpg".into()], 200).unwrap();
        assert_eq!(
            s.cached_images(1).unwrap(),
            Some(vec!["https://a/1.jpg".into()])
        );
    }

    #[test]
    fn stores_settings() {
        let s = Store::open_in_memory().unwrap();
        assert_eq!(s.get("k").unwrap(), None);
        s.set("k", "a").unwrap();
        s.set("k", "b").unwrap();
        assert_eq!(s.get("k").unwrap().as_deref(), Some("b"));
    }
}
