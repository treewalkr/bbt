//! The catalog: the torrents bbt holds the .torrent file of, the drives they are on,
//! and where their files were last found.
//!
//! Nothing here touches a disk. `bbt-server scan` (see `scan`) looks at the disks on
//! the machine that has them and reports what it found; the server keeps it. A torrent
//! stays in the catalog, with its last known place, after the torrent client forgets it.

use crate::metainfo::Metainfo;
use crate::queries::TorrentRow;
use crate::store::Store;
use anyhow::Result;
use bbt_domain::release_code;
use rusqlite::params;
use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};
use std::collections::{HashMap, HashSet};

/// Smaller files are left out of the duplicate search and of the release-code guess.
pub const BIG_FILE: u64 = 32 << 20;
/// The most duplicate groups sent to the page, biggest saving first.
const MAX_GROUPS: usize = 200;

/// A drive as the scan saw it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct VolumeSeen {
    /// Where it is mounted, like `/Volumes/Archive`. This is how a drive is told apart.
    pub mount: String,
    pub name: String,
    /// False when the drive is unplugged: the rest is then unknown.
    pub connected: bool,
    #[serde(default)]
    pub uuid: Option<String>,
    #[serde(default)]
    pub fs: Option<String>,
    #[serde(default)]
    pub writable: Option<bool>,
    #[serde(default)]
    pub total_bytes: Option<u64>,
    #[serde(default)]
    pub free_bytes: Option<u64>,
}

/// One torrent as the torrent client has it, and what the scan found on disk.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TorrentSeen {
    pub hash: String,
    /// The mount of the drive the torrent is saved on (see [`VolumeSeen::mount`]).
    pub mount: String,
    /// The torrent's file or top folder, as a full path.
    pub path: String,
    #[serde(default)]
    pub added_at: Option<i64>,
    #[serde(default)]
    pub done_at: Option<i64>,
    /// The client has every file it was asked for.
    pub complete: bool,
    /// Files the client was told not to download, by their place in the torrent.
    #[serde(default)]
    pub unwanted: Vec<u32>,
    /// Files, wanted or not, the client has not finished. `None` when its record
    /// doesn't say, or the scan was too old to ask.
    #[serde(default)]
    pub unfinished: Option<Vec<u32>>,
    /// Wanted files not found at their full size. `None` when the drive is unplugged,
    /// so nothing could be looked for.
    #[serde(default)]
    pub missing: Option<Vec<u32>>,
}

/// Everything one scan found.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Report {
    pub volumes: Vec<VolumeSeen>,
    pub torrents: Vec<TorrentSeen>,
    /// Torrents the client has whose records could not be read this time: they are
    /// still in the client, and nothing else about them changes.
    #[serde(default)]
    pub unread: Vec<String>,
}

/// What a report changed.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Applied {
    pub torrents: u32,
    /// Torrents in the report that bbt has no .torrent file for; they are skipped.
    pub unknown: u32,
    /// Torrents the client no longer has. They stay, with their last known place.
    pub gone: u32,
    /// Torrents newly tied to a torrent in bbt's lists.
    pub linked: u32,
}

/// Whether a held torrent's files are where the catalog says.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// Every wanted file was there, and finished, at the last look.
    Found,
    /// Some were.
    Partial,
    /// None were.
    Missing,
    /// Never looked for: the drive has not been connected during a scan.
    Unchecked,
}

impl State {
    pub(crate) fn of(wanted: Option<u32>, found: Option<u32>) -> Self {
        match (wanted, found) {
            (Some(w), Some(f)) if f >= w => State::Found,
            (_, Some(0)) => State::Missing,
            (_, Some(_)) => State::Partial,
            _ => State::Unchecked,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Volume {
    pub id: i64,
    pub mount: String,
    pub name: String,
    pub fs: Option<String>,
    pub writable: Option<bool>,
    pub total_bytes: Option<u64>,
    pub free_bytes: Option<u64>,
    pub connected: bool,
    pub seen_at: Option<i64>,
    /// Torrents last seen on this drive, and the bytes they were asked to hold.
    pub torrents: u32,
    pub bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Held {
    pub hash: String,
    pub name: String,
    /// The files you chose: unwanted files are not counted.
    pub size_bytes: u64,
    pub files: u32,
    /// The torrent in bbt's lists this is, when bbt could tell.
    pub torrent_id: Option<u64>,
    pub in_client: bool,
    pub complete: bool,
    pub volume_id: Option<i64>,
    pub path: Option<String>,
    pub state: State,
    pub added_at: Option<i64>,
    pub checked_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Catalog {
    pub scanned_at: Option<i64>,
    pub volumes: Vec<Volume>,
    pub held: Vec<Held>,
}

/// A copy on disk of a torrent in bbt's lists, or of another upload of its release.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DiskCopy {
    pub hash: String,
    pub name: String,
    pub size_bytes: u64,
    /// True for this very torrent, false for another upload of the same release.
    pub exact: bool,
    pub drive: Option<String>,
    pub connected: bool,
    pub path: Option<String>,
    pub state: State,
    pub in_client: bool,
    /// The client had every file it was asked for.
    pub complete: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DupFile {
    pub hash: String,
    pub torrent: String,
    pub path: String,
    pub volume_id: Option<i64>,
    /// A second name for another file of the group, put there by "Use my copy": the
    /// two take one file's room.
    pub shared: bool,
}

/// Files of one size held more than once.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DupGroup {
    pub size_bytes: u64,
    /// The torrents' own piece hashes agree, so the files are the same, byte for byte
    /// (bar a tail shorter than one piece). False means only the size is known to match.
    pub proved: bool,
    pub files: Vec<DupFile>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Duplicates {
    pub min_size: u64,
    pub group_count: u32,
    /// What keeping one copy of each would free.
    pub extra_bytes: u64,
    pub proved_bytes: u64,
    pub groups: Vec<DupGroup>,
}

/// The release code in the torrent's name, or else the one code its big files share.
fn held_release(m: &Metainfo) -> Option<String> {
    release_code(&m.name).or_else(|| {
        let mut codes: Vec<String> = m
            .files
            .iter()
            .filter(|f| !f.pad && f.length >= BIG_FILE)
            .filter_map(|f| release_code(&f.path))
            .collect();
        codes.sort();
        codes.dedup();
        (codes.len() == 1).then(|| codes.remove(0))
    })
}

/// A fingerprint of each file's content, from the torrent's piece hashes: two files
/// with the same one are the same file. Only for a file that starts on a piece and
/// holds at least one whole piece; the tail past its last whole piece is not covered.
fn signatures(m: &Metainfo) -> Vec<Option<String>> {
    let mut offset = 0u64;
    m.files
        .iter()
        .map(|f| {
            let start = offset;
            offset += f.length;
            let whole = f.length / m.piece_length;
            if f.pad || whole == 0 || !start.is_multiple_of(m.piece_length) {
                return None;
            }
            let from = usize::try_from(start / m.piece_length * 20).ok()?;
            let to = from.checked_add(usize::try_from(whole * 20).ok()?)?;
            let hashes = m.pieces.get(from..to)?;
            let digest: String = Sha1::digest(hashes)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            Some(format!("{}:{digest}", m.piece_length))
        })
        .collect()
}

/// The tracker lists sizes rounded to two decimals of their unit, so a listed size
/// stands for the real one within about half a percent.
fn size_matches(listed: u64, real: u64) -> bool {
    listed.abs_diff(real) <= (listed / 166).max(1 << 20)
}

impl Store {
    /// The info-hash of every torrent bbt holds the .torrent file of.
    pub fn held_hashes(&self) -> Result<Vec<String>> {
        Ok(self
            .conn
            .prepare("SELECT hash FROM held ORDER BY hash")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// Add a torrent to the catalog. `torrent_id` says which torrent in bbt's lists it
    /// is, when that is known for sure (it was downloaded through bbt). Returns whether
    /// the torrent is new to the catalog.
    pub fn keep_torrent(
        &mut self,
        m: &Metainfo,
        torrent_id: Option<u64>,
        now: i64,
    ) -> Result<bool> {
        let tx = self.conn.transaction()?;
        let new = tx.execute(
            "INSERT OR IGNORE INTO held (hash, name, size_bytes, files, piece_length, release, saved_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                m.info_hash,
                m.name,
                m.size(),
                m.files.len(),
                m.piece_length,
                held_release(m),
                now
            ],
        )? == 1;
        if new {
            let mut insert = tx.prepare(
                "INSERT INTO held_files (hash, idx, path, size_bytes, pad, sig)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )?;
            for (idx, (f, sig)) in m.files.iter().zip(signatures(m)).enumerate() {
                insert.execute(params![m.info_hash, idx, f.path, f.length, f.pad, sig])?;
            }
        }
        if let Some(id) = torrent_id {
            tx.execute(
                "UPDATE held SET torrent_id = ?2, linked_by = 'download'
                 WHERE hash = ?1 AND EXISTS (SELECT 1 FROM torrents WHERE id = ?2)",
                params![m.info_hash, id],
            )?;
        }
        tx.commit()?;
        Ok(new)
    }

    /// Take in what a scan found. Torrents the report leaves out are no longer in the
    /// torrent client: they stay in the catalog with their last known place.
    pub fn apply_report(&mut self, report: &Report, now: i64) -> Result<Applied> {
        let mut applied = Applied::default();
        let tx = self.conn.transaction()?;
        let mut volumes: HashMap<&str, i64> = HashMap::new();
        for v in &report.volumes {
            tx.execute(
                "INSERT INTO volumes (mount, name) VALUES (?1, ?2) ON CONFLICT (mount) DO NOTHING",
                params![v.mount, v.name],
            )?;
            if v.connected {
                tx.execute(
                    "UPDATE volumes SET name = ?2, uuid = ?3, fs = ?4, writable = ?5, total_bytes = ?6,
                        free_bytes = ?7, connected = 1, seen_at = ?8 WHERE mount = ?1",
                    params![
                        v.mount,
                        v.name,
                        v.uuid,
                        v.fs,
                        v.writable,
                        v.total_bytes,
                        v.free_bytes,
                        now
                    ],
                )?;
            } else {
                tx.execute(
                    "UPDATE volumes SET connected = 0 WHERE mount = ?1",
                    [&v.mount],
                )?;
            }
            let id = tx.query_row("SELECT id FROM volumes WHERE mount = ?1", [&v.mount], |r| {
                r.get(0)
            })?;
            volumes.insert(&v.mount, id);
        }
        // Scans a second apart must still tell this report's torrents from the rest.
        tx.execute(
            "UPDATE held SET scanned_at = NULL WHERE scanned_at = ?1",
            [now],
        )?;
        {
            let mut all_wanted =
                tx.prepare("UPDATE held_files SET wanted = 1 WHERE hash = ?1 AND wanted = 0")?;
            let mut unwanted =
                tx.prepare("UPDATE held_files SET wanted = 0 WHERE hash = ?1 AND idx = ?2")?;
            let mut all_found =
                tx.prepare("UPDATE held_files SET on_disk = wanted WHERE hash = ?1")?;
            let mut missing =
                tx.prepare("UPDATE held_files SET on_disk = 0 WHERE hash = ?1 AND idx = ?2")?;
            let mut seen = tx.prepare(
                "UPDATE held SET in_client = 1, volume_id = ?2, path = ?3, added_at = ?4, done_at = ?5,
                    complete = ?6, scanned_at = ?7,
                    wanted_files = (SELECT COUNT(*) FROM held_files WHERE hash = ?1 AND wanted AND NOT pad),
                    wanted_bytes = (SELECT COALESCE(SUM(size_bytes), 0) FROM held_files
                                    WHERE hash = ?1 AND wanted AND NOT pad)
                 WHERE hash = ?1",
            )?;
            let mut all_done = tx.prepare("UPDATE held_files SET done = ?2 WHERE hash = ?1")?;
            let mut unfinished =
                tx.prepare("UPDATE held_files SET done = 0 WHERE hash = ?1 AND idx = ?2")?;
            let mut checked = tx.prepare("UPDATE held SET checked_at = ?2 WHERE hash = ?1")?;
            // What the client has finished can change while a drive is away, so the
            // counts of a torrent that was once looked for follow every scan.
            let mut count = tx.prepare(&format!(
                "UPDATE held SET
                    found_files = (SELECT COUNT(*) FROM held_files f
                                   WHERE f.hash = ?1 AND f.wanted AND NOT f.pad AND f.on_disk AND {FINISHED}),
                    found_bytes = (SELECT COALESCE(SUM(f.size_bytes), 0) FROM held_files f
                                   WHERE f.hash = ?1 AND f.wanted AND NOT f.pad AND f.on_disk AND {FINISHED})
                 WHERE hash = ?1 AND checked_at IS NOT NULL",
                FINISHED = "COALESCE(f.done, held.complete)"
            ))?;
            for t in &report.torrents {
                all_wanted.execute([&t.hash])?;
                for idx in &t.unwanted {
                    unwanted.execute(params![t.hash, idx])?;
                }
                let known = seen.execute(params![
                    t.hash,
                    volumes.get(t.mount.as_str()),
                    t.path,
                    t.added_at,
                    t.done_at,
                    t.complete,
                    now
                ])?;
                if known == 0 {
                    applied.unknown += 1;
                    continue;
                }
                applied.torrents += 1;
                all_done.execute(params![t.hash, t.unfinished.as_ref().map(|_| true)])?;
                for idx in t.unfinished.iter().flatten() {
                    unfinished.execute(params![t.hash, idx])?;
                }
                if let Some(gone) = &t.missing {
                    all_found.execute([&t.hash])?;
                    for idx in gone {
                        missing.execute(params![t.hash, idx])?;
                    }
                    checked.execute(params![t.hash, now])?;
                }
                count.execute([&t.hash])?;
            }
        }
        for hash in &report.unread {
            tx.execute(
                "UPDATE held SET in_client = 1, scanned_at = ?2 WHERE hash = ?1",
                params![hash, now],
            )?;
        }
        applied.gone = tx.execute(
            "UPDATE held SET in_client = 0 WHERE in_client = 1 AND scanned_at IS NOT ?1",
            [now],
        )? as u32;
        tx.execute(
            "INSERT INTO kv (key, value) VALUES ('catalog_scanned_at', ?1)
             ON CONFLICT (key) DO UPDATE SET value = excluded.value",
            [now.to_string()],
        )?;
        tx.commit()?;
        applied.linked = self.link_held()?;
        Ok(applied)
    }

    /// Tie held torrents to the torrents in bbt's lists, where there is exactly one
    /// that fits and it is not tied to another. In order: the same name as the title;
    /// marked Downloaded just before the client added it; the same release code and
    /// file count. The listed size must fit each time. Returns how many were tied.
    pub fn link_held(&mut self) -> Result<u32> {
        type Unlinked = (String, String, u64, u32, Option<String>, Option<i64>);
        let unlinked: Vec<Unlinked> = self
            .conn
            .prepare(
                "SELECT hash, name, size_bytes, files, release, added_at FROM held
                 WHERE torrent_id IS NULL ORDER BY hash",
            )?
            .query_map([], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            })?
            .collect::<rusqlite::Result<_>>()?;
        if unlinked.is_empty() {
            return Ok(0);
        }
        let mut taken: HashSet<u64> = self
            .conn
            .prepare("SELECT torrent_id FROM held WHERE torrent_id IS NOT NULL")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let mut listed: HashMap<u64, (u64, u32)> = HashMap::new();
        let mut by_title: HashMap<String, Vec<u64>> = HashMap::new();
        let mut by_release: HashMap<String, Vec<u64>> = HashMap::new();
        {
            let mut stmt = self
                .conn
                .prepare("SELECT id, title, size_bytes, files, release FROM torrents")?;
            let mut rows = stmt.query([])?;
            while let Some(r) = rows.next()? {
                let id: u64 = r.get(0)?;
                let title: String = r.get(1)?;
                listed.insert(id, (r.get(2)?, r.get(3)?));
                by_title
                    .entry(title.trim().to_lowercase())
                    .or_default()
                    .push(id);
                if let Some(code) = r.get::<_, Option<String>>(4)? {
                    by_release.entry(code).or_default().push(id);
                }
            }
        }
        // (when, torrent) for every time a torrent was marked Downloaded, oldest first.
        let downloads: Vec<(i64, u64)> = self
            .conn
            .prepare("SELECT at, torrent_id FROM mark_log WHERE state = 'downloaded' ORDER BY at")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let tx = self.conn.transaction()?;
        let mut linked = 0;
        {
            let mut set =
                tx.prepare("UPDATE held SET torrent_id = ?2, linked_by = ?3 WHERE hash = ?1")?;
            for (hash, name, size, files, release, added_at) in unlinked {
                let only =
                    |ids: &mut dyn Iterator<Item = u64>, taken: &HashSet<u64>, same_files: bool| {
                        let mut fits: Vec<u64> = ids
                            .filter(|id| !taken.contains(id))
                            .filter(|id| {
                                listed.get(id).is_some_and(|&(listed_size, listed_files)| {
                                    size_matches(listed_size, size)
                                        && (!same_files || listed_files == files)
                                })
                            })
                            .collect();
                        fits.sort_unstable();
                        fits.dedup();
                        (fits.len() == 1).then(|| fits[0])
                    };
                let title = by_title.get(&name.trim().to_lowercase());
                let found = only(&mut title.into_iter().flatten().copied(), &taken, false)
                    .map(|id| (id, "title"))
                    .or_else(|| {
                        // Marked up to 15 minutes before the client added it (the click, the
                        // countdown, the watch folder), or within half a minute after.
                        let added = added_at?;
                        let from = downloads.partition_point(|&(at, _)| at < added - 900);
                        let to = downloads.partition_point(|&(at, _)| at <= added + 30);
                        only(
                            &mut downloads[from..to].iter().map(|&(_, id)| id),
                            &taken,
                            false,
                        )
                        .map(|id| (id, "time"))
                    })
                    .or_else(|| {
                        let same = by_release.get(release.as_ref()?)?;
                        only(&mut same.iter().copied(), &taken, true).map(|id| (id, "release"))
                    });
                if let Some((id, how)) = found {
                    set.execute(params![hash, id, how])?;
                    taken.insert(id);
                    linked += 1;
                }
            }
        }
        tx.commit()?;
        Ok(linked)
    }

    /// Note that file `idx` of torrent `hash` was put in place as a second name for a
    /// file you had, and that the torrent client found it good.
    pub fn note_shared(&self, hash: &str, idx: u32, of: (&str, u32), now: i64) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO shared_files (hash, idx, of_hash, of_idx, made_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![hash, idx, of.0, of.1, now],
        )?;
        Ok(())
    }

    /// When the last scan reported, if one ever has.
    pub fn scanned_at(&self) -> Result<Option<i64>> {
        Ok(self.get("catalog_scanned_at")?.and_then(|v| v.parse().ok()))
    }

    /// Every drive and every held torrent, for the Disks page.
    pub fn catalog(&self) -> Result<Catalog> {
        let volumes = self
            .conn
            .prepare(
                "SELECT v.id, v.mount, v.name, v.fs, v.writable, v.total_bytes, v.free_bytes, v.connected,
                        v.seen_at, COUNT(h.hash), COALESCE(SUM(COALESCE(h.wanted_bytes, h.size_bytes)), 0)
                 FROM volumes v LEFT JOIN held h ON h.volume_id = v.id
                 GROUP BY v.id ORDER BY v.connected DESC, v.name",
            )?
            .query_map([], |r| {
                Ok(Volume {
                    id: r.get(0)?,
                    mount: r.get(1)?,
                    name: r.get(2)?,
                    fs: r.get(3)?,
                    writable: r.get(4)?,
                    total_bytes: r.get(5)?,
                    free_bytes: r.get(6)?,
                    connected: r.get(7)?,
                    seen_at: r.get(8)?,
                    torrents: r.get(9)?,
                    bytes: r.get(10)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        let held = self
            .conn
            .prepare(
                "SELECT hash, name, COALESCE(wanted_bytes, size_bytes), COALESCE(wanted_files, files),
                        torrent_id, in_client, complete, volume_id, path, wanted_files, found_files,
                        added_at, checked_at
                 FROM held ORDER BY COALESCE(added_at, saved_at) DESC, hash",
            )?
            .query_map([], |r| {
                Ok(Held {
                    hash: r.get(0)?,
                    name: r.get(1)?,
                    size_bytes: r.get(2)?,
                    files: r.get(3)?,
                    torrent_id: r.get(4)?,
                    in_client: r.get(5)?,
                    complete: r.get(6)?,
                    volume_id: r.get(7)?,
                    path: r.get(8)?,
                    state: State::of(r.get(9)?, r.get(10)?),
                    added_at: r.get(11)?,
                    checked_at: r.get(12)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(Catalog {
            scanned_at: self.scanned_at()?,
            volumes,
            held,
        })
    }

    /// Big files of the same size held by more than one torrent, biggest saving first.
    /// Only files you chose and the torrent client has finished, and not ones a scan
    /// found missing: a file still downloading is not a copy you have. Where the
    /// client's record doesn't say file by file, its word on the whole torrent stands.
    /// A size that repeats inside one torrent is left out: those are the equal parts
    /// of a split archive. A file that shares its room with another of its group
    /// (see `agent`) frees nothing, and a group with nothing to free is left out.
    pub fn duplicates(&self) -> Result<Duplicates> {
        const CHOSEN: &str = "f.wanted AND NOT f.pad AND f.size_bytes >= ?1
             AND COALESCE(f.on_disk, 1) AND COALESCE(f.done, h.complete)";
        let sql = format!(
            "SELECT f.size_bytes, f.hash, h.name, f.path, h.volume_id, f.sig, f.hash || ':' || f.idx,
                    (SELECT s.of_hash || ':' || s.of_idx FROM shared_files s
                     WHERE s.hash = f.hash AND s.idx = f.idx)
             FROM held_files f JOIN held h ON h.hash = f.hash
             WHERE {CHOSEN} AND f.size_bytes IN (
                 SELECT f.size_bytes FROM held_files f JOIN held h ON h.hash = f.hash WHERE {CHOSEN}
                 GROUP BY f.size_bytes HAVING COUNT(DISTINCT f.hash) > 1 AND COUNT(*) = COUNT(DISTINCT f.hash))
             ORDER BY f.size_bytes DESC, h.added_at, f.hash"
        );
        // With each group: its files' fingerprints, and each file's own key beside
        // the key of the file it was made a second name of.
        type Keys = Vec<(String, Option<String>)>;
        let mut groups: Vec<(DupGroup, Vec<Option<String>>, Keys)> = Vec::new();
        let mut stmt = self.conn.prepare(&sql)?;
        let mut rows = stmt.query([BIG_FILE])?;
        while let Some(r) = rows.next()? {
            let size: u64 = r.get(0)?;
            if groups.last().is_none_or(|(g, ..)| g.size_bytes != size) {
                groups.push((
                    DupGroup {
                        size_bytes: size,
                        proved: false,
                        files: Vec::new(),
                    },
                    Vec::new(),
                    Vec::new(),
                ));
            }
            let (group, sigs, keys) = groups.last_mut().expect("pushed above");
            group.files.push(DupFile {
                hash: r.get(1)?,
                torrent: r.get(2)?,
                path: r.get(3)?,
                volume_id: r.get(4)?,
                shared: false,
            });
            sigs.push(r.get(5)?);
            keys.push((r.get(6)?, r.get(7)?));
        }
        let mut groups: Vec<DupGroup> = groups
            .into_iter()
            .map(|(mut g, sigs, keys)| {
                g.proved = sigs[0].is_some() && sigs.iter().all(|s| *s == sigs[0]);
                let here: HashSet<&str> = keys.iter().map(|(own, _)| own.as_str()).collect();
                for (file, (_, of)) in g.files.iter_mut().zip(&keys) {
                    file.shared = of.as_deref().is_some_and(|of| here.contains(of));
                }
                g
            })
            .collect();
        let own = |g: &DupGroup| g.files.iter().filter(|f| !f.shared).count() as u64;
        groups.retain(|g| own(g) > 1);
        let extra = |g: &DupGroup| g.size_bytes * (own(g) - 1);
        groups.sort_by_key(|g| std::cmp::Reverse(extra(g)));
        Ok(Duplicates {
            min_size: BIG_FILE,
            group_count: groups.len() as u32,
            extra_bytes: groups.iter().map(extra).sum(),
            proved_bytes: groups.iter().filter(|g| g.proved).map(extra).sum(),
            groups: groups.into_iter().take(MAX_GROUPS).collect(),
        })
    }

    /// Fill `disk` on each row: copies of that torrent in the catalog, then copies of
    /// other uploads of its release. Only torrents a scan has seen: a .torrent file
    /// kept by a download is no copy until the torrent client has it.
    pub(crate) fn attach_disk(&self, rows: &mut [TorrentRow]) -> Result<()> {
        let mut by_torrent: HashMap<u64, Vec<DiskCopy>> = HashMap::new();
        let mut by_release: HashMap<String, Vec<(Option<u64>, DiskCopy)>> = HashMap::new();
        let mut stmt = self.conn.prepare(
            "SELECT h.hash, h.name, COALESCE(h.wanted_bytes, h.size_bytes), v.name, COALESCE(v.connected, 0),
                    h.path, h.wanted_files, h.found_files, h.in_client, h.torrent_id, h.release, h.complete
             FROM held h LEFT JOIN volumes v ON v.id = h.volume_id
             WHERE (h.torrent_id IS NOT NULL OR h.release IS NOT NULL)
               AND (h.in_client OR h.volume_id IS NOT NULL)
             ORDER BY h.added_at, h.hash",
        )?;
        let mut held = stmt.query([])?;
        while let Some(r) = held.next()? {
            let copy = DiskCopy {
                hash: r.get(0)?,
                name: r.get(1)?,
                size_bytes: r.get(2)?,
                exact: true,
                drive: r.get(3)?,
                connected: r.get(4)?,
                path: r.get(5)?,
                state: State::of(r.get(6)?, r.get(7)?),
                in_client: r.get(8)?,
                complete: r.get(11)?,
            };
            let torrent_id: Option<u64> = r.get(9)?;
            if let Some(code) = r.get::<_, Option<String>>(10)? {
                let other = DiskCopy {
                    exact: false,
                    ..copy.clone()
                };
                by_release
                    .entry(code)
                    .or_default()
                    .push((torrent_id, other));
            }
            if let Some(id) = torrent_id {
                by_torrent.entry(id).or_default().push(copy);
            }
        }
        for row in rows {
            row.disk = by_torrent.remove(&row.id).unwrap_or_default();
            if let Some(same) = row.release.as_ref().and_then(|code| by_release.get(code)) {
                let others = same.iter().filter(|(id, _)| *id != Some(row.id));
                row.disk.extend(others.map(|(_, copy)| copy.clone()));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metainfo::{self, testing::torrent};
    use bbt_domain::ListedTorrent;
    use chrono::{TimeZone, Utc};

    fn listed(id: u64, title: &str, size_bytes: u64, files: u32) -> ListedTorrent {
        ListedTorrent {
            id,
            hash_id: id,
            category: 1,
            title: title.into(),
            poster_url: None,
            preview_url: None,
            uploaded_at: Utc.timestamp_opt(1000, 0).unwrap(),
            size_bytes,
            files,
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

    const GB: u64 = 1 << 30;

    fn keep(s: &mut Store, name: &str, files: &[(&[&str], u64)], single: u64) -> String {
        let m = metainfo::parse(&torrent(name, files, single)).unwrap();
        assert!(s.keep_torrent(&m, None, 10).unwrap());
        m.info_hash
    }

    fn seen(hash: &str, mount: &str, path: &str) -> TorrentSeen {
        TorrentSeen {
            hash: hash.into(),
            mount: mount.into(),
            path: path.into(),
            complete: true,
            missing: Some(vec![]),
            ..Default::default()
        }
    }

    fn drive(mount: &str, name: &str, connected: bool) -> VolumeSeen {
        VolumeSeen {
            mount: mount.into(),
            name: name.into(),
            connected,
            fs: connected.then(|| "ExFAT".into()),
            total_bytes: connected.then_some(100 * GB),
            free_bytes: connected.then_some(40 * GB),
            ..Default::default()
        }
    }

    #[test]
    fn keeps_a_torrent_once() {
        let mut s = Store::open_in_memory().unwrap();
        let m =
            metainfo::parse(&torrent("Show", &[(&["a.mkv"], 5), (&[".pad", "3"], 3)], 0)).unwrap();
        assert!(s.keep_torrent(&m, None, 10).unwrap());
        assert!(!s.keep_torrent(&m, None, 20).unwrap());
        assert_eq!(s.held_hashes().unwrap(), std::slice::from_ref(&m.info_hash));
        let c = s.catalog().unwrap();
        assert_eq!(c.held.len(), 1);
        assert_eq!((c.held[0].size_bytes, c.held[0].files), (8, 2));
        assert_eq!(c.held[0].state, State::Unchecked);
        assert!(!c.held[0].in_client && c.scanned_at.is_none());
    }

    #[test]
    fn a_report_places_torrents_and_counts_what_was_found() {
        let mut s = Store::open_in_memory().unwrap();
        let a = keep(
            &mut s,
            "A",
            &[
                (&["1.mkv"], 100),
                (&["2.mkv"], 50),
                (&[".pad", "9"], 9),
                (&["x.nfo"], 1),
            ],
            0,
        );
        let b = keep(&mut s, "B.mkv", &[], 70);
        let report = Report {
            unread: vec![],
            volumes: vec![
                drive("/Volumes/Archive", "Archive", true),
                drive("/Volumes/Away", "Away", false),
            ],
            torrents: vec![
                TorrentSeen {
                    unwanted: vec![3],
                    missing: Some(vec![1, 2]),
                    ..seen(&a, "/Volumes/Archive", "/Volumes/Archive/dl/A")
                },
                TorrentSeen {
                    missing: None,
                    ..seen(&b, "/Volumes/Away", "/Volumes/Away/B.mkv")
                },
                seen(
                    "0000000000000000000000000000000000000000",
                    "/Volumes/Archive",
                    "/x",
                ),
            ],
        };
        let applied = s.apply_report(&report, 500).unwrap();
        assert_eq!((applied.torrents, applied.unknown, applied.gone), (2, 1, 0));
        let c = s.catalog().unwrap();
        assert_eq!(c.scanned_at, Some(500));
        let vol = |name: &str| c.volumes.iter().find(|v| v.name == name).unwrap();
        assert!(vol("Archive").connected && !vol("Away").connected);
        assert_eq!((vol("Archive").torrents, vol("Archive").bytes), (1, 150));
        assert_eq!(vol("Archive").free_bytes, Some(40 * GB));
        assert_eq!(
            (vol("Away").fs.as_deref(), vol("Away").seen_at),
            (None, None)
        );
        let held = |hash: &str| c.held.iter().find(|h| h.hash == hash).unwrap();
        // The unwanted file and the padding file are not counted; one of two is missing.
        assert_eq!(
            (held(&a).files, held(&a).size_bytes, held(&a).state),
            (2, 150, State::Partial)
        );
        assert_eq!(held(&a).path.as_deref(), Some("/Volumes/Archive/dl/A"));
        assert_eq!(held(&a).checked_at, Some(500));
        // The drive was away: nothing is known about the files.
        assert_eq!(
            (held(&b).state, held(&b).checked_at),
            (State::Unchecked, None)
        );
        assert!(held(&a).in_client && held(&b).in_client);
    }

    #[test]
    fn a_file_the_client_has_not_finished_is_not_found() {
        let mut s = Store::open_in_memory().unwrap();
        let a = keep(&mut s, "A", &[(&["1.mkv"], 100), (&["2.mkv"], 50)], 0);
        let state = |s: &Store| s.catalog().unwrap().held[0].state;
        let scan = |s: &mut Store, now: i64, connected: bool, t: TorrentSeen| {
            let report = Report {
                unread: vec![],
                volumes: vec![drive("/Volumes/Archive", "Archive", connected)],
                torrents: vec![t],
            };
            s.apply_report(&report, now).unwrap();
        };
        let at = |t: TorrentSeen| TorrentSeen {
            hash: a.clone(),
            mount: "/Volumes/Archive".into(),
            path: "/Volumes/Archive/A".into(),
            ..t
        };
        // Both files are there at full size, but the client is still filling one.
        let filling = TorrentSeen {
            unfinished: Some(vec![1]),
            missing: Some(vec![]),
            ..Default::default()
        };
        scan(&mut s, 500, true, at(filling));
        assert_eq!(state(&s), State::Partial);
        // It finishes while the drive is away: the count follows, the last look stays.
        let finished = TorrentSeen {
            unfinished: Some(vec![]),
            complete: true,
            ..Default::default()
        };
        scan(&mut s, 600, false, at(finished));
        assert_eq!(state(&s), State::Found);
        assert_eq!(s.catalog().unwrap().held[0].checked_at, Some(500));
        // A record that says nothing file by file: its word on the whole torrent stands.
        let silent = |complete| TorrentSeen {
            complete,
            missing: Some(vec![]),
            ..Default::default()
        };
        scan(&mut s, 700, true, at(silent(false)));
        assert_eq!(state(&s), State::Missing);
        scan(&mut s, 800, true, at(silent(true)));
        assert_eq!(state(&s), State::Found);
    }

    #[test]
    fn a_torrent_the_client_dropped_keeps_its_last_place() {
        let mut s = Store::open_in_memory().unwrap();
        let a = keep(&mut s, "A.mkv", &[], 70);
        let b = keep(&mut s, "B.mkv", &[], 80);
        let vols = vec![drive("/Volumes/Archive", "Archive", true)];
        let both = Report {
            unread: vec![],
            volumes: vols.clone(),
            torrents: vec![
                seen(&a, "/Volumes/Archive", "/Volumes/Archive/A.mkv"),
                seen(&b, "/Volumes/Archive", "/Volumes/Archive/B.mkv"),
            ],
        };
        s.apply_report(&both, 500).unwrap();
        // The drive is unplugged and the client has dropped A.
        let later = Report {
            unread: vec![],
            volumes: vec![drive("/Volumes/Archive", "Archive", false)],
            torrents: vec![TorrentSeen {
                missing: None,
                ..seen(&b, "/Volumes/Archive", "/Volumes/Archive/B.mkv")
            }],
        };
        let applied = s.apply_report(&later, 500).unwrap();
        assert_eq!((applied.torrents, applied.gone), (1, 1));
        let c = s.catalog().unwrap();
        let held = |hash: &str| c.held.iter().find(|h| h.hash == hash).unwrap();
        assert!(!held(&a).in_client && held(&b).in_client);
        assert_eq!(held(&a).path.as_deref(), Some("/Volumes/Archive/A.mkv"));
        // What the last look found still stands, and so does what the drive was.
        assert_eq!(
            (held(&a).state, held(&b).state),
            (State::Found, State::Found)
        );
        assert_eq!(held(&b).checked_at, Some(500));
        assert!(!c.volumes[0].connected);
        assert_eq!(
            (c.volumes[0].fs.as_deref(), c.volumes[0].seen_at),
            (Some("ExFAT"), Some(500))
        );
        // Seen again: it is back.
        s.apply_report(&both, 900).unwrap();
        assert!(s.catalog().unwrap().held.iter().all(|h| h.in_client));
    }

    #[test]
    fn ties_held_torrents_to_the_lists() {
        let mut s = Store::open_in_memory().unwrap();
        s.upsert_torrents(
            &[
                listed(1, "Same Name", 5 * GB, 1),
                listed(2, "[1080p] ABC-123 uncut", 3 * GB, 2),
                listed(3, "[720p] ABC-123", GB, 2),
                listed(4, "Clicked", 2 * GB, 1),
                listed(5, "Clicked too, another size", 9 * GB, 1),
                listed(6, "Twin", 4 * GB, 1),
                listed(7, "Twin", 4 * GB, 1),
            ],
            100,
        )
        .unwrap();
        s.set_marks(&[4, 5], Some(crate::queries::Mark::Downloaded), 5000)
            .unwrap();
        let by_title = keep(&mut s, "same name", &[], 5 * GB + 1000);
        let by_release = keep(
            &mut s,
            "abc-123",
            &[(&["a.mkv"], 3 * GB - 5000), (&["b.nfo"], 10)],
            0,
        );
        let by_time = keep(&mut s, "what the uploader called it", &[], 2 * GB);
        let wrong_size = keep(&mut s, "Same Name", &[], 6 * GB);
        let two_fit = keep(&mut s, "Twin", &[], 4 * GB);
        let report = Report {
            unread: vec![],
            volumes: vec![drive("/Volumes/Archive", "Archive", true)],
            torrents: [&by_title, &by_release, &by_time, &wrong_size, &two_fit]
                .iter()
                .map(|h| TorrentSeen {
                    added_at: Some(5060),
                    ..seen(h, "/Volumes/Archive", "/Volumes/Archive/x")
                })
                .collect(),
        };
        assert_eq!(s.apply_report(&report, 6000).unwrap().linked, 3);
        let c = s.catalog().unwrap();
        let tied = |hash: &str| c.held.iter().find(|h| h.hash == hash).unwrap().torrent_id;
        assert_eq!(tied(&by_title), Some(1));
        assert_eq!(tied(&by_release), Some(2));
        assert_eq!(tied(&by_time), Some(4));
        assert_eq!((tied(&wrong_size), tied(&two_fit)), (None, None));
        // Nothing new to tie the second time.
        assert_eq!(s.link_held().unwrap(), 0);
        // Downloading through bbt says for sure which torrent it is, and wins.
        let m = metainfo::parse(&torrent("Twin", &[], 4 * GB)).unwrap();
        assert!(!s.keep_torrent(&m, Some(7), 7000).unwrap());
        assert_eq!(
            s.catalog()
                .unwrap()
                .held
                .iter()
                .find(|h| h.hash == two_fit)
                .unwrap()
                .torrent_id,
            Some(7)
        );
    }

    #[test]
    fn rows_say_where_their_copies_are() {
        let mut s = Store::open_in_memory().unwrap();
        s.upsert_torrents(
            &[
                listed(1, "[1080p] ABC-123", 3 * GB, 1),
                listed(2, "[4K] ABC-123", 9 * GB, 1),
                listed(3, "Other", GB, 1),
            ],
            100,
        )
        .unwrap();
        let hash = keep(&mut s, "ABC-123.mkv", &[], 3 * GB);
        let all = crate::queries::Filter {
            view: crate::queries::View::All,
            limit: 50,
            ..Default::default()
        };
        // The .torrent file alone, kept by a download, is no copy on any disk.
        let rows = s.list_torrents(&all).unwrap();
        assert!(rows.iter().all(|r| r.disk.is_empty()));
        let report = Report {
            unread: vec![],
            volumes: vec![drive("/Volumes/Archive", "Archive", true)],
            torrents: vec![seen(
                &hash,
                "/Volumes/Archive",
                "/Volumes/Archive/ABC-123.mkv",
            )],
        };
        s.apply_report(&report, 500).unwrap();
        let rows = s.list_torrents(&all).unwrap();
        let disk = |id: u64| &rows.iter().find(|r| r.id == id).unwrap().disk;
        assert_eq!(disk(1).len(), 1);
        let copy = &disk(1)[0];
        assert!(copy.exact && copy.connected && copy.in_client && copy.complete);
        assert_eq!(
            (copy.drive.as_deref(), copy.state),
            (Some("Archive"), State::Found)
        );
        assert_eq!(copy.path.as_deref(), Some("/Volumes/Archive/ABC-123.mkv"));
        // The other upload of the release has it too, as another upload's copy.
        assert_eq!(disk(2).len(), 1);
        assert!(!disk(2)[0].exact);
        assert!(disk(3).is_empty());
    }

    #[test]
    fn a_file_that_shares_its_room_is_not_held_twice() {
        let mut s = Store::open_in_memory().unwrap();
        let big = 40 << 20;
        let a = keep(&mut s, "one.mkv", &[], big);
        let b = keep(&mut s, "renamed.mkv", &[], big);
        let c = keep(&mut s, "third.mkv", &[], big);
        let everything = Report {
            unread: vec![],
            volumes: vec![drive("/", "Macintosh HD", true)],
            torrents: (s.held_hashes().unwrap().iter())
                .map(|hash| TorrentSeen {
                    unfinished: Some(vec![]),
                    missing: Some(vec![]),
                    ..seen(hash, "/", "/dl/x")
                })
                .collect(),
        };
        s.apply_report(&everything, 400).unwrap();
        let dups = s.duplicates().unwrap();
        assert_eq!((dups.group_count, dups.extra_bytes), (1, 2 * big));
        // `b` was put in place as a second name for `a`: one copy less to free.
        s.note_shared(&b, 0, (&a, 0), 500).unwrap();
        let dups = s.duplicates().unwrap();
        assert_eq!((dups.group_count, dups.extra_bytes), (1, big));
        let shared: Vec<bool> = (dups.groups[0].files.iter()).map(|f| f.shared).collect();
        let at = dups.groups[0].files.iter().position(|f| f.hash == b);
        assert_eq!(shared.iter().filter(|s| **s).count(), 1);
        assert!(shared[at.unwrap()]);
        // And `c` for `b`: all three take one file's room, and nothing is held twice.
        s.note_shared(&c, 0, (&b, 0), 500).unwrap();
        let dups = s.duplicates().unwrap();
        assert_eq!((dups.group_count, dups.extra_bytes), (0, 0));
        // A second name for a file that is not among them shares nothing with them.
        s.note_shared(&c, 0, ("ff", 0), 600).unwrap();
        let dups = s.duplicates().unwrap();
        assert_eq!((dups.group_count, dups.extra_bytes), (1, big));
    }

    #[test]
    fn finds_files_held_twice() {
        let mut s = Store::open_in_memory().unwrap();
        let big = 40 << 20;
        // The same single file under two names: the piece hashes agree.
        let a = keep(&mut s, "one.mkv", &[], big);
        let b = keep(&mut s, "renamed.mkv", &[], big);
        // Same size again, but not at the start of a piece: size is all that is known.
        let c = keep(
            &mut s,
            "Pack",
            &[(&["intro.txt"], 7), (&["two.mkv"], big + 5)],
            0,
        );
        let d = keep(&mut s, "three.mkv", &[], big + 5);
        // Same size, both at the start of a piece, other content: the hashes disagree.
        let other =
            metainfo::parse(&metainfo::testing::torrent_of("four.mkv", &[], big + 77, 1)).unwrap();
        s.keep_torrent(&other, None, 10).unwrap();
        let e = keep(&mut s, "five.mkv", &[], big + 77);
        // Equal parts of a split archive, and a small file: neither counts.
        keep(
            &mut s,
            "Split",
            &[(&["x.r00"], big + 9), (&["x.r01"], big + 9)],
            0,
        );
        keep(&mut s, "Split2", &[(&["y.r00"], big + 9)], 0);
        keep(&mut s, "small1", &[], 500);
        keep(&mut s, "small2", &[], 500);
        // A .torrent file alone is no copy: nothing counts until a scan has seen it.
        assert_eq!(s.duplicates().unwrap().group_count, 0);
        let everything = Report {
            unread: vec![],
            volumes: vec![drive("/Volumes/Archive", "Archive", false)],
            torrents: (s.held_hashes().unwrap().iter())
                .map(|hash| TorrentSeen {
                    unfinished: Some(vec![]),
                    missing: None,
                    ..seen(hash, "/Volumes/Archive", "/Volumes/Archive/x")
                })
                .collect(),
        };
        s.apply_report(&everything, 400).unwrap();
        let dups = s.duplicates().unwrap();
        assert_eq!(
            (dups.group_count, dups.extra_bytes, dups.proved_bytes),
            (3, 3 * big + 82, big)
        );
        let hashes = |g: &DupGroup| {
            g.files
                .iter()
                .map(|f| f.hash.clone())
                .collect::<HashSet<_>>()
        };
        let proved = dups.groups.iter().find(|g| g.proved).unwrap();
        assert_eq!(hashes(proved), HashSet::from([a.clone(), b.clone()]));
        let sized = dups
            .groups
            .iter()
            .find(|g| g.size_bytes == big + 5)
            .unwrap();
        assert!(!sized.proved);
        assert_eq!(hashes(sized), HashSet::from([c.clone(), d.clone()]));
        let differ = dups
            .groups
            .iter()
            .find(|g| g.size_bytes == big + 77)
            .unwrap();
        assert!(!differ.proved && hashes(differ).contains(&e));
        assert_eq!(
            sized.files.iter().find(|f| f.hash == c).unwrap().path,
            "Pack/two.mkv"
        );
        // A file you chose not to download, or that a scan found gone, is not a copy.
        let report = Report {
            unread: vec![],
            volumes: vec![drive("/Volumes/Archive", "Archive", true)],
            torrents: vec![
                TorrentSeen {
                    unwanted: vec![1],
                    ..seen(&c, "/Volumes/Archive", "/Volumes/Archive/Pack")
                },
                TorrentSeen {
                    missing: Some(vec![0]),
                    ..seen(&b, "/Volumes/Archive", "/Volumes/Archive/renamed.mkv")
                },
            ],
        };
        s.apply_report(&report, 500).unwrap();
        assert_eq!(s.duplicates().unwrap().group_count, 1);
        // Nor is a file the client has not finished, even on a drive that is away.
        let unfinished = |left: Option<Vec<u32>>, complete: bool| Report {
            unread: vec![],
            volumes: vec![drive("/Volumes/Archive", "Archive", false)],
            torrents: vec![TorrentSeen {
                unfinished: left,
                complete,
                missing: None,
                ..seen(&e, "/Volumes/Archive", "/Volumes/Archive/five.mkv")
            }],
        };
        s.apply_report(&unfinished(Some(vec![0]), false), 600)
            .unwrap();
        assert_eq!(s.duplicates().unwrap().group_count, 0);
        // The record doesn't say file by file: the whole torrent's state decides.
        s.apply_report(&unfinished(None, false), 700).unwrap();
        assert_eq!(s.duplicates().unwrap().group_count, 0);
        s.apply_report(&unfinished(None, true), 800).unwrap();
        assert_eq!(s.duplicates().unwrap().group_count, 1);
    }

    #[test]
    fn listed_sizes_fit_within_rounding() {
        assert!(size_matches(5 * GB, 5 * GB + 20_000_000));
        assert!(!size_matches(5 * GB, 5 * GB + 40_000_000));
        assert!(size_matches(700 << 20, (700 << 20) + 900_000));
        assert!(!size_matches(700 << 20, 720 << 20));
    }
}
