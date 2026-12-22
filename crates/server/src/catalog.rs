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
    /// How much of it shares its room with another torrent's file on the same drive.
    pub shared_bytes: u64,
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
    /// Its place in the torrent.
    pub idx: u32,
    pub torrent: String,
    /// Its path inside the torrent.
    pub path: String,
    /// Where it is on disk, going by where the torrent was last seen.
    pub at: Option<String>,
    pub volume_id: Option<i64>,
    pub in_client: bool,
    /// The torrent's other files that you chose: what it still holds without this one.
    pub others: u32,
    /// A second name for another file of the group, put there by "Use my copy": the
    /// two take one file's room.
    pub shared: bool,
}

/// A file of a torrent the client has, or had.
pub type FileKey<'a> = (&'a str, u32);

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

/// Two files of one size whose fingerprints prove them different: both have one, cut
/// into pieces of the same length, and the two disagree. Fingerprints from pieces of
/// different lengths say nothing about each other.
fn sigs_differ(a: Option<&str>, b: Option<&str>) -> bool {
    let (Some(a), Some(b)) = (a, b) else {
        return false;
    };
    a != b && a.split_once(':').map(|x| x.0) == b.split_once(':').map(|x| x.0)
}

/// The tracker lists sizes rounded to two decimals of their unit, so a listed size
/// stands for the real one within about half a percent.
fn size_matches(listed: u64, real: u64) -> bool {
    listed.abs_diff(real) <= (listed / 166).max(1 << 20)
}

/// The client writes its records every six minutes: a torrent moved longer ago than
/// this is where its record says.
const MOVE_NOTED_AFTER: i64 = 15 * 60;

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
        // A drive the scan did not see is not there now.
        tx.execute(
            "UPDATE volumes SET connected = 0
             WHERE mount NOT IN (SELECT value FROM json_each(?1))",
            [serde_json::to_string(
                &(report.volumes.iter().map(|v| &v.mount)).collect::<Vec<_>>(),
            )?],
        )?;
        // Torrents bbt moved a moment ago, which the client's record may still have at
        // the old place.
        let mut moved: HashMap<String, (String, i64, String)> = HashMap::new();
        {
            tx.execute(
                "DELETE FROM moved_torrents WHERE moved_at <= ?1",
                [now - MOVE_NOTED_AFTER],
            )?;
            let mut stmt =
                tx.prepare("SELECT hash, old_path, volume_id, path FROM moved_torrents")?;
            let mut rows = stmt.query([])?;
            while let Some(r) = rows.next()? {
                moved.insert(r.get(0)?, (r.get(1)?, r.get(2)?, r.get(3)?));
            }
        }
        // Files bbt removed itself. The client is told to stop wanting each, and writes
        // that down in its own time: until then its record still says "wanted".
        let mut removed: HashMap<String, Vec<u32>> = HashMap::new();
        {
            let mut stmt = tx.prepare("SELECT hash, idx FROM removed_files")?;
            let mut rows = stmt.query([])?;
            while let Some(r) = rows.next()? {
                removed.entry(r.get(0)?).or_default().push(r.get(1)?);
            }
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
                for idx in removed.get(&t.hash).into_iter().flatten() {
                    // The client has written "not wanted" down by now, or the file is
                    // wanted again and found on disk (downloaded anew since). Either
                    // way its own record says how things are from here on.
                    let noted = t.unwanted.contains(idx);
                    let back = !noted && t.missing.as_ref().is_some_and(|gone| !gone.contains(idx));
                    if noted || back {
                        tx.execute(
                            "DELETE FROM removed_files WHERE hash = ?1 AND idx = ?2",
                            params![t.hash, idx],
                        )?;
                    } else {
                        unwanted.execute(params![t.hash, idx])?;
                    }
                }
                let stale = moved.get(&t.hash).filter(|(old, ..)| *old == t.path);
                let (volume, path) = match stale {
                    Some((_, volume, path)) => (Some(volume), path),
                    None => (volumes.get(t.mount.as_str()), &t.path),
                };
                let known = seen.execute(params![
                    t.hash, volume, path, t.added_at, t.done_at, t.complete, now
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
                // It looked in the old place: that says nothing of the new one.
                if let Some(gone) = t.missing.as_ref().filter(|_| stale.is_none()) {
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
        // A torrent the client no longer has needs no watching: should it be added
        // again one day, which files it asks for is yours to say.
        tx.execute(
            "DELETE FROM removed_files WHERE hash IN (SELECT hash FROM held WHERE NOT in_client)",
            [],
        )?;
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

    /// Note that two files of one size were read and found to differ: they are never
    /// again listed as one file held twice.
    pub fn note_unlike(&self, a: FileKey, b: FileKey, now: i64) -> Result<()> {
        let (first, second) = if a <= b { (a, b) } else { (b, a) };
        self.conn.execute(
            "INSERT OR IGNORE INTO unlike_files (hash, idx, other_hash, other_idx, found_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![first.0, first.1, second.0, second.1, now],
        )?;
        Ok(())
    }

    /// Note that the client saves a torrent in `folder`, on another drive or not, from
    /// now on.
    pub fn note_moved(&mut self, hash: &str, volume_id: i64, folder: &str, now: i64) -> Result<()> {
        let tx = self.conn.transaction()?;
        let (old, from): (String, Option<i64>) = tx.query_row(
            "SELECT path, volume_id FROM held WHERE hash = ?1 AND path IS NOT NULL",
            [hash],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let top = std::path::Path::new(&old).file_name().unwrap_or_default();
        let path = std::path::Path::new(folder).join(top);
        let path = path.to_string_lossy();
        tx.execute(
            "INSERT OR REPLACE INTO moved_torrents (hash, old_path, volume_id, path, moved_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![hash, old, volume_id, path, now],
        )?;
        tx.execute(
            "UPDATE held SET volume_id = ?2, path = ?3 WHERE hash = ?1",
            params![hash, volume_id, path],
        )?;
        if from != Some(volume_id) {
            // A copy on another drive shares its room with nothing.
            tx.execute(
                "DELETE FROM shared_files WHERE hash = ?1 OR of_hash = ?1",
                [hash],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Note that bbt removed a file from disk, and told the client to stop wanting it.
    /// `gone`: it was the last file the torrent held, and the client was told to
    /// forget the torrent. It stays in the catalog, without a place.
    pub fn note_removed(&mut self, file: FileKey, gone: bool, now: i64) -> Result<()> {
        let tx = self.conn.transaction()?;
        if gone {
            tx.execute("DELETE FROM removed_files WHERE hash = ?1", [file.0])?;
        } else {
            tx.execute(
                "INSERT OR REPLACE INTO removed_files (hash, idx, removed_at) VALUES (?1, ?2, ?3)",
                params![file.0, file.1, now],
            )?;
        }
        tx.execute(
            "UPDATE held_files SET wanted = 0, on_disk = 0 WHERE hash = ?1 AND idx = ?2",
            params![file.0, file.1],
        )?;
        // No longer a file two names share, whichever of the two it was.
        tx.execute(
            "DELETE FROM shared_files
             WHERE (hash = ?1 AND idx = ?2) OR (of_hash = ?1 AND of_idx = ?2)",
            params![file.0, file.1],
        )?;
        tx.execute(
            "UPDATE held SET
                wanted_files = (SELECT COUNT(*) FROM held_files WHERE hash = ?1 AND wanted AND NOT pad),
                wanted_bytes = (SELECT COALESCE(SUM(size_bytes), 0) FROM held_files
                                WHERE hash = ?1 AND wanted AND NOT pad)
             WHERE hash = ?1",
            [file.0],
        )?;
        tx.execute(
            "UPDATE held SET
                found_files = (SELECT COUNT(*) FROM held_files f
                               WHERE f.hash = ?1 AND f.wanted AND NOT f.pad AND f.on_disk
                                 AND COALESCE(f.done, held.complete)),
                found_bytes = (SELECT COALESCE(SUM(f.size_bytes), 0) FROM held_files f
                               WHERE f.hash = ?1 AND f.wanted AND NOT f.pad AND f.on_disk
                                 AND COALESCE(f.done, held.complete))
             WHERE hash = ?1 AND checked_at IS NOT NULL",
            [file.0],
        )?;
        if gone {
            tx.execute(
                "UPDATE held SET in_client = 0, volume_id = NULL, path = NULL WHERE hash = ?1",
                [file.0],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Forget what scans found: the drives, where torrents are, and every torrent known
    /// only from a scan. A torrent downloaded through bbt stays, without a place. What
    /// bbt learned or did itself stays too, for the next scan to go with: files that
    /// share their space, files that differ, and files it removed. Returns how many
    /// torrents were forgotten.
    pub fn forget_scans(&mut self) -> Result<u32> {
        let tx = self.conn.transaction()?;
        const SCANNED: &str = "linked_by IS NOT 'download'";
        tx.execute(
            &format!(
                "DELETE FROM held_files WHERE hash IN (SELECT hash FROM held WHERE {SCANNED})"
            ),
            [],
        )?;
        let gone = tx.execute(&format!("DELETE FROM held WHERE {SCANNED}"), [])?;
        tx.execute_batch(
            "UPDATE held SET in_client = 0, volume_id = NULL, path = NULL, added_at = NULL,
                done_at = NULL, complete = 0, wanted_files = NULL, wanted_bytes = NULL,
                found_files = NULL, found_bytes = NULL, checked_at = NULL, scanned_at = NULL;
             UPDATE held_files SET wanted = 1, on_disk = NULL, done = NULL;
             DELETE FROM moved_torrents;
             DELETE FROM volumes;
             DELETE FROM kv WHERE key = 'catalog_scanned_at';",
        )?;
        tx.commit()?;
        Ok(gone as u32)
    }

    /// Files bbt removed from torrents the client still has, which no scan has yet found
    /// the client's own record to say "not wanted" of.
    pub fn removed_unnoted(&self) -> Result<Vec<(String, u32)>> {
        Ok(self
            .conn
            .prepare(
                // Whether or not the catalog still knows the torrent: a scan drops those
                // the client no longer has.
                "SELECT hash, idx FROM removed_files ORDER BY hash, idx",
            )?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// The client's record says "not wanted" of a file bbt removed, or is sure to by
    /// now: there is nothing left to watch over.
    pub fn removed_noted(&self, file: FileKey) -> Result<()> {
        self.conn.execute(
            "DELETE FROM removed_files WHERE hash = ?1 AND idx = ?2",
            params![file.0, file.1],
        )?;
        Ok(())
    }

    /// The padding files of a torrent, by their place in it.
    pub fn pads(&self, hash: &str) -> Result<HashSet<u32>> {
        Ok(self
            .conn
            .prepare("SELECT idx FROM held_files WHERE hash = ?1 AND pad")?
            .query_map([hash], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?)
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
                        added_at, checked_at,
                        (SELECT COALESCE(SUM(f.size_bytes), 0) FROM held_files f
                         WHERE f.hash = held.hash AND EXISTS (
                            SELECT 1 FROM shared_files s JOIN held o
                              ON o.hash = CASE s.hash WHEN f.hash THEN s.of_hash ELSE s.hash END
                            WHERE ((s.hash = f.hash AND s.idx = f.idx)
                                OR (s.of_hash = f.hash AND s.of_idx = f.idx))
                              AND o.in_client AND o.volume_id = held.volume_id))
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
                    shared_bytes: r.get(13)?,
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
            "SELECT f.size_bytes, f.hash, h.name, f.path, h.volume_id, f.sig, f.idx,
                    (SELECT s.of_hash || ':' || s.of_idx FROM shared_files s
                     WHERE s.hash = f.hash AND s.idx = f.idx),
                    h.path, h.in_client, COALESCE(h.wanted_files, h.files)
             FROM held_files f JOIN held h ON h.hash = f.hash
             WHERE {CHOSEN} AND f.size_bytes IN (
                 SELECT f.size_bytes FROM held_files f JOIN held h ON h.hash = f.hash WHERE {CHOSEN}
                 GROUP BY f.size_bytes HAVING COUNT(DISTINCT f.hash) > 1 AND COUNT(*) = COUNT(DISTINCT f.hash))
             ORDER BY f.size_bytes DESC, h.added_at, f.hash"
        );
        // Pairs read and found to differ, both ways round.
        let mut unlike: HashSet<(String, String)> = HashSet::new();
        {
            let mut stmt = self.conn.prepare(
                "SELECT hash || ':' || idx, other_hash || ':' || other_idx FROM unlike_files",
            )?;
            let mut rows = stmt.query([])?;
            while let Some(r) = rows.next()? {
                let (a, b): (String, String) = (r.get(0)?, r.get(1)?);
                unlike.insert((b.clone(), a.clone()));
                unlike.insert((a, b));
            }
        }
        /// A file of a group: its fingerprint, its own key, and the key of the file
        /// it was made a second name of.
        struct Member {
            size: u64,
            file: DupFile,
            sig: Option<String>,
            key: String,
            of: Option<String>,
        }
        // Files of one size that may be one file: a file joins the first set it is
        // not known to differ from any member of.
        let mut sets: Vec<Vec<Member>> = Vec::new();
        let mut first_of_size = 0;
        let mut stmt = self.conn.prepare(&sql)?;
        let mut rows = stmt.query([BIG_FILE])?;
        while let Some(r) = rows.next()? {
            let size: u64 = r.get(0)?;
            let (hash, idx): (String, u32) = (r.get(1)?, r.get(6)?);
            let (path, top): (String, Option<String>) = (r.get(3)?, r.get(8)?);
            // The torrent's top file or folder is the first part of each file's path.
            let at = top.as_deref().and_then(|top| {
                let folder = std::path::Path::new(top).parent()?;
                Some(folder.join(&path).to_string_lossy().into_owned())
            });
            let wanted: u32 = r.get(10)?;
            let member = Member {
                size,
                key: format!("{hash}:{idx}"),
                file: DupFile {
                    hash,
                    idx,
                    torrent: r.get(2)?,
                    path,
                    at,
                    volume_id: r.get(4)?,
                    in_client: r.get(9)?,
                    others: wanted.saturating_sub(1),
                    shared: false,
                },
                sig: r.get(5)?,
                of: r.get(7)?,
            };
            if sets.last().is_none_or(|set| set[0].size != size) {
                first_of_size = sets.len();
            }
            let fits = |set: &Vec<Member>| {
                let differs = |m: &Member| {
                    unlike.contains(&(m.key.clone(), member.key.clone()))
                        || sigs_differ(m.sig.as_deref(), member.sig.as_deref())
                };
                !set.iter().any(differs)
            };
            match sets[first_of_size..].iter().position(fits) {
                Some(at) => sets[first_of_size + at].push(member),
                None => sets.push(vec![member]),
            }
        }
        let mut groups: Vec<DupGroup> = sets
            .into_iter()
            .map(|set| {
                let size_bytes = set[0].size;
                let proved = set[0].sig.is_some() && set.iter().all(|m| m.sig == set[0].sig);
                let here: HashSet<&str> = set.iter().map(|m| m.key.as_str()).collect();
                let shared: Vec<bool> = (set.iter())
                    .map(|m| m.of.as_deref().is_some_and(|of| here.contains(of)))
                    .collect();
                let mut files: Vec<DupFile> = set.into_iter().map(|m| m.file).collect();
                for (file, shared) in files.iter_mut().zip(shared) {
                    file.shared = shared;
                }
                DupGroup {
                    size_bytes,
                    proved,
                    files,
                }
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
        // Same size, both at the start of a piece, other content: the hashes disagree,
        // so these are two files.
        let other =
            metainfo::parse(&metainfo::testing::torrent_of("four.mkv", &[], big + 77, 1)).unwrap();
        s.keep_torrent(&other, None, 10).unwrap();
        keep(&mut s, "five.mkv", &[], big + 77);
        // One more that is the same file twice.
        let e = keep(&mut s, "six.mkv", &[], big + 99);
        keep(&mut s, "seven.mkv", &[], big + 99);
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
            (3, 3 * big + 104, 2 * big + 99)
        );
        let hashes = |g: &DupGroup| {
            g.files
                .iter()
                .map(|f| f.hash.clone())
                .collect::<HashSet<_>>()
        };
        let proved = dups.groups.iter().find(|g| g.size_bytes == big).unwrap();
        assert!(proved.proved);
        assert_eq!(hashes(proved), HashSet::from([a.clone(), b.clone()]));
        let sized = dups
            .groups
            .iter()
            .find(|g| g.size_bytes == big + 5)
            .unwrap();
        assert!(!sized.proved);
        assert_eq!(hashes(sized), HashSet::from([c.clone(), d.clone()]));
        assert!(dups.groups.iter().all(|g| g.size_bytes != big + 77));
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
                ..seen(&e, "/Volumes/Archive", "/Volumes/Archive/six.mkv")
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

    /// Every torrent in the catalog, finished and found, on one connected drive.
    fn all_found(s: &mut Store, now: i64) {
        let report = Report {
            unread: vec![],
            volumes: vec![drive("/Volumes/Archive", "Archive", true)],
            torrents: (s.held_hashes().unwrap().iter())
                .map(|hash| TorrentSeen {
                    unfinished: Some(vec![]),
                    ..seen(
                        hash,
                        "/Volumes/Archive",
                        &format!("/Volumes/Archive/dl/{hash}"),
                    )
                })
                .collect(),
        };
        s.apply_report(&report, now).unwrap();
    }

    #[test]
    fn files_found_to_differ_are_not_one_file_held_twice() {
        let mut s = Store::open_in_memory().unwrap();
        let big = 40 << 20;
        let a = keep(&mut s, "one.mkv", &[], big);
        let b = keep(&mut s, "two.mkv", &[], big);
        let c = keep(&mut s, "three.mkv", &[], big);
        all_found(&mut s, 400);
        let held = |s: &Store| -> Vec<HashSet<String>> {
            let groups = s.duplicates().unwrap().groups;
            let hashes = |g: &DupGroup| g.files.iter().map(|f| f.hash.clone()).collect();
            groups.iter().map(hashes).collect()
        };
        let set = |hashes: &[&String]| hashes.iter().map(|h| (*h).clone()).collect::<HashSet<_>>();
        assert_eq!(held(&s), [set(&[&a, &b, &c])]);
        let group = &s.duplicates().unwrap().groups[0];
        let file = group.files.iter().find(|f| f.hash == a).unwrap();
        assert_eq!((file.idx, file.others, file.in_client), (0, 0, true));
        assert_eq!(file.at.as_deref(), Some("/Volumes/Archive/dl/one.mkv"));
        // `a` and `b` were read and differ, whichever way round it is noted: each
        // may still be the same as `c`, and the first to fit keeps it.
        s.note_unlike((&b, 0), (&a, 0), 500).unwrap();
        s.note_unlike((&a, 0), (&b, 0), 500).unwrap();
        let now = held(&s);
        assert_eq!(now.len(), 1);
        assert!(now[0].contains(&c) && now[0].len() == 2);
        let (with_c, apart) = if now[0].contains(&a) {
            (&a, &b)
        } else {
            (&b, &a)
        };
        // That one differs from `c` too: the other two are left to be compared.
        s.note_unlike((with_c, 0), (&c, 0), 600).unwrap();
        assert_eq!(held(&s), [set(&[apart, &c])]);
        s.note_unlike((apart, 0), (&c, 0), 700).unwrap();
        assert_eq!(s.duplicates().unwrap().group_count, 0);
    }

    #[test]
    fn a_file_bbt_removed_is_no_longer_held() {
        let mut s = Store::open_in_memory().unwrap();
        let big = 40 << 20;
        let single = keep(&mut s, "one.mkv", &[], big);
        let pack = keep(
            &mut s,
            "Pack",
            &[(&["cover.jpg"], 7), (&["two.mkv"], big)],
            0,
        );
        let other = keep(&mut s, "three.mkv", &[], big);
        all_found(&mut s, 400);
        assert_eq!(s.duplicates().unwrap().groups[0].files.len(), 3);
        let held = |s: &Store, hash: &str| {
            let c = s.catalog().unwrap();
            c.held.into_iter().find(|h| h.hash == hash).unwrap()
        };
        // Out of a torrent that holds more: the torrent stays, with one file less.
        s.note_removed((&pack, 1), false, 500).unwrap();
        let p = held(&s, &pack);
        assert_eq!((p.files, p.size_bytes, p.state), (1, 7, State::Found));
        assert!(p.in_client && p.path.is_some());
        assert_eq!(s.duplicates().unwrap().groups[0].files.len(), 2);
        // The last file of a torrent: the client forgot it, and it has no place.
        s.note_shared(&other, 0, (&single, 0), 500).unwrap();
        s.note_removed((&single, 0), true, 500).unwrap();
        let gone = held(&s, &single);
        assert!(!gone.in_client && gone.path.is_none() && gone.volume_id.is_none());
        assert_eq!(gone.files, 0);
        assert_eq!(s.duplicates().unwrap().group_count, 0);
        let shared: u32 = (s.conn)
            .query_row("SELECT COUNT(*) FROM shared_files", [], |r| r.get(0))
            .unwrap();
        assert_eq!(shared, 0);
        // The client's record still says it wants the file, and the scan can't find
        // it: it stays out, and nothing is said to be missing.
        let scan = |s: &mut Store, now: i64, missing: Vec<u32>| {
            let report = Report {
                unread: vec![],
                volumes: vec![drive("/Volumes/Archive", "Archive", true)],
                torrents: vec![TorrentSeen {
                    unfinished: Some(vec![]),
                    missing: Some(missing),
                    ..seen(&pack, "/Volumes/Archive", "/Volumes/Archive/dl/Pack")
                }],
            };
            s.apply_report(&report, now).unwrap();
        };
        scan(&mut s, 600, vec![1]);
        let p = held(&s, &pack);
        assert_eq!((p.files, p.state), (1, State::Found));
        // Asked for again and downloaded anew: it is held again.
        scan(&mut s, 700, vec![]);
        assert_eq!(held(&s, &pack).files, 2);
        scan(&mut s, 800, vec![1]);
        assert_eq!(held(&s, &pack).state, State::Partial);
        // Only a file of a torrent the client keeps is watched over: not the one whose
        // torrent went with it, and none of a torrent the client has dropped since.
        s.note_removed((&pack, 1), false, 900).unwrap();
        assert_eq!(s.removed_unnoted().unwrap(), [(pack.clone(), 1)]);
        let nothing = Report {
            unread: vec![],
            volumes: vec![drive("/Volumes/Archive", "Archive", true)],
            torrents: vec![],
        };
        s.apply_report(&nothing, 1000).unwrap();
        assert!(s.removed_unnoted().unwrap().is_empty());
        // Added to the client again one day, it is held as the client has it.
        scan(&mut s, 1100, vec![]);
        assert_eq!(held(&s, &pack).files, 2);
        let rows: u32 = (s.conn)
            .query_row("SELECT COUNT(*) FROM removed_files", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 0);
    }

    #[test]
    fn listed_sizes_fit_within_rounding() {
        assert!(size_matches(5 * GB, 5 * GB + 20_000_000));
        assert!(!size_matches(5 * GB, 5 * GB + 40_000_000));
        assert!(size_matches(700 << 20, (700 << 20) + 900_000));
        assert!(!size_matches(700 << 20, 720 << 20));
    }
}
