//! The download check: what a torrent about to be downloaded has in common with the
//! torrents in the catalog, so the files you have need not be downloaded again.
//!
//! It works from the catalog alone (see `catalog`): the .torrent file must have been
//! kept first, and a copy counts only as far as the last scan knew it.

use crate::catalog::{BIG_FILE, DiskCopy, State};
use crate::store::Store;
use anyhow::Result;
use rusqlite::{OptionalExtension, params};
use serde::Serialize;
use std::collections::{HashMap, HashSet};

/// A copy you have of a file in the torrent being checked.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FileCopy {
    /// The two torrents' own piece hashes agree, so it is the same file, byte for byte
    /// (bar a tail shorter than one piece). False: only the size is known to match.
    pub proved: bool,
    /// The torrent the copy belongs to.
    pub hash: String,
    pub torrent: String,
    /// Where the copy is: a full path once a scan has placed its torrent.
    pub path: String,
    pub drive: Option<String>,
    pub connected: bool,
    /// False when the torrent client no longer has the copy's torrent: the copy was
    /// there when it did, and nothing has looked since.
    pub in_client: bool,
    /// How many more copies there are.
    pub more: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CheckFile {
    /// Its place in the torrent.
    pub idx: u32,
    pub path: String,
    pub size_bytes: u64,
    /// Far smaller than the torrent's main files: a cover, notes, a sample.
    pub small: bool,
    pub copy: Option<FileCopy>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Check {
    pub hash: String,
    pub name: String,
    /// Every file but padding, in the torrent's order.
    pub files: Vec<CheckFile>,
    /// This very torrent, where a scan saw it.
    pub same: Option<DiskCopy>,
    /// Other uploads of its release that you have and that share no file with it:
    /// the same thing in other bytes.
    pub release: Vec<DiskCopy>,
}

/// Where a torrent's file is on disk: the torrent's own place, with the file's path
/// inside the torrent after it. The torrent's top folder may have been renamed.
fn on_disk(top: Option<&str>, inside: &str) -> String {
    match (top, inside.split_once('/')) {
        (Some(top), Some((_, rest))) => format!("{top}/{rest}"),
        (Some(top), None) => top.to_string(),
        (None, _) => inside.to_string(),
    }
}

const COPY_COLUMNS: &str = "h.hash, h.name, COALESCE(h.wanted_bytes, h.size_bytes), v.name,
    COALESCE(v.connected, 0), h.path, h.wanted_files, h.found_files, h.in_client, h.complete";

fn disk_copy(r: &rusqlite::Row, exact: bool) -> rusqlite::Result<DiskCopy> {
    Ok(DiskCopy {
        hash: r.get(0)?,
        name: r.get(1)?,
        size_bytes: r.get(2)?,
        exact,
        drive: r.get(3)?,
        connected: r.get(4)?,
        path: r.get(5)?,
        state: State::of(r.get(6)?, r.get(7)?),
        in_client: r.get(8)?,
        complete: r.get(9)?,
    })
}

impl Store {
    /// The .torrent file bbt kept when torrent `id` was last downloaded through it:
    /// its info-hash.
    pub fn kept_download(&self, id: u64) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT hash FROM held WHERE torrent_id = ?1 AND linked_by = 'download'
                 ORDER BY saved_at DESC, hash LIMIT 1",
                [id],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Compare a kept torrent with everything else in the catalog. `torrent_id` is
    /// the torrent in bbt's lists it was downloaded as. `None` when the torrent is
    /// not in the catalog.
    ///
    /// A copy is a big file of the same size that you chose, that the torrent client
    /// has finished and that no scan found missing. A size that repeats inside either
    /// torrent proves nothing (the equal parts of a split archive), unless the piece
    /// hashes agree as well.
    pub fn check(&self, hash: &str, torrent_id: u64) -> Result<Option<Check>> {
        let own = self
            .conn
            .query_row(
                "SELECT name, release, in_client OR volume_id IS NOT NULL FROM held WHERE hash = ?1",
                [hash],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, bool>(2)?,
                    ))
                },
            )
            .optional()?;
        let Some((name, release, placed)) = own else {
            return Ok(None);
        };
        type Own = (u32, String, u64, Option<String>);
        let mine: Vec<Own> = self
            .conn
            .prepare(
                "SELECT idx, path, size_bytes, sig FROM held_files
                 WHERE hash = ?1 AND NOT pad ORDER BY idx",
            )?
            .query_map([hash], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let mut repeats: HashMap<u64, u32> = HashMap::new();
        for (_, _, size, _) in &mine {
            *repeats.entry(*size).or_default() += 1;
        }
        let largest = mine.iter().map(|f| f.2).max().unwrap_or(0);
        let mut copies = self.conn.prepare(
            "SELECT f.hash, h.name, f.path, f.sig, h.path, v.name, COALESCE(v.connected, 0), h.in_client,
                    (SELECT COUNT(*) FROM held_files g
                     WHERE g.hash = f.hash AND g.size_bytes = f.size_bytes AND NOT g.pad)
             FROM held_files f JOIN held h ON h.hash = f.hash
                  LEFT JOIN volumes v ON v.id = h.volume_id
             WHERE f.size_bytes = ?1 AND f.hash <> ?2 AND f.wanted AND NOT f.pad
               AND COALESCE(f.on_disk, 1) AND COALESCE(f.done, h.complete)
             ORDER BY h.in_client DESC, COALESCE(v.connected, 0) DESC, h.added_at, f.hash, f.idx",
        )?;
        let mut shared: HashSet<String> = HashSet::new();
        let mut files = Vec::with_capacity(mine.len());
        for (idx, path, size, sig) in mine {
            let mut found: Vec<FileCopy> = Vec::new();
            if size >= BIG_FILE {
                let mut rows = copies.query(params![size, hash])?;
                while let Some(r) = rows.next()? {
                    let theirs: Option<String> = r.get(3)?;
                    let proved = sig.is_some() && sig == theirs;
                    let alone = repeats[&size] == 1 && r.get::<_, u32>(8)? == 1;
                    if !proved && !alone {
                        continue;
                    }
                    let top: Option<String> = r.get(4)?;
                    let inside: String = r.get(2)?;
                    found.push(FileCopy {
                        proved,
                        hash: r.get(0)?,
                        torrent: r.get(1)?,
                        path: on_disk(top.as_deref(), &inside),
                        drive: r.get(5)?,
                        connected: r.get(6)?,
                        in_client: r.get(7)?,
                        more: 0,
                    });
                }
            }
            // The best to show: proved before only the same size, in the order asked for.
            let best = found.iter().position(|c| c.proved).unwrap_or(0);
            let more = found.len().saturating_sub(1) as u32;
            let copy = (!found.is_empty()).then(|| FileCopy {
                more,
                ..found.swap_remove(best)
            });
            if let Some(c) = &copy {
                shared.insert(c.hash.clone());
            }
            files.push(CheckFile {
                idx,
                path,
                size_bytes: size,
                small: copy.is_none() && size < BIG_FILE && size.saturating_mul(10) < largest,
                copy,
            });
        }
        let same = if placed {
            let sql = format!(
                "SELECT {COPY_COLUMNS} FROM held h LEFT JOIN volumes v ON v.id = h.volume_id
                 WHERE h.hash = ?1"
            );
            Some(self.conn.query_row(&sql, [hash], |r| disk_copy(r, true))?)
        } else {
            None
        };
        // The code in the .torrent's own names, else the one in the listed title.
        let listed = || -> Result<Option<String>> {
            let code = self.conn.query_row(
                "SELECT release FROM torrents WHERE id = ?1",
                [torrent_id],
                |r| r.get(0),
            );
            Ok(code.optional()?.flatten())
        };
        let code = match release {
            Some(code) => Some(code),
            None => listed()?,
        };
        let mut others = Vec::new();
        if let Some(code) = code {
            let sql = format!(
                "SELECT {COPY_COLUMNS} FROM held h LEFT JOIN volumes v ON v.id = h.volume_id
                 WHERE h.release = ?1 AND h.hash <> ?2 AND (h.in_client OR h.volume_id IS NOT NULL)
                 ORDER BY h.in_client DESC, h.added_at, h.hash"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let mut rows = stmt.query(params![code, hash])?;
            while let Some(r) = rows.next()? {
                let copy = disk_copy(r, false)?;
                if !shared.contains(&copy.hash) {
                    others.push(copy);
                }
            }
        }
        Ok(Some(Check {
            hash: hash.to_string(),
            name,
            files,
            same,
            release: others,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{Report, TorrentSeen, VolumeSeen};
    use crate::metainfo::{self, testing::torrent, testing::torrent_of};

    const BIG: u64 = 40 << 20;

    fn keep(s: &mut Store, file: &[u8]) -> String {
        let m = metainfo::parse(file).unwrap();
        s.keep_torrent(&m, None, 10).unwrap();
        m.info_hash
    }

    /// A scan that saw these torrents, whole, on a drive.
    fn place(s: &mut Store, now: i64, connected: bool, hashes: &[&str]) {
        let report = Report {
            unread: vec![],
            volumes: vec![VolumeSeen {
                mount: "/Volumes/Archive".into(),
                name: "Archive".into(),
                connected,
                ..Default::default()
            }],
            torrents: (hashes.iter())
                .map(|hash| TorrentSeen {
                    hash: hash.to_string(),
                    mount: "/Volumes/Archive".into(),
                    path: format!("/Volumes/Archive/{}", &hash[..6]),
                    complete: true,
                    unfinished: Some(vec![]),
                    ..Default::default()
                })
                .collect(),
        };
        s.apply_report(&report, now).unwrap();
    }

    #[test]
    fn says_where_a_file_is_on_disk() {
        // The torrent's folder was renamed: the file is under the new name.
        assert_eq!(
            on_disk(Some("/dl/Renamed"), "Pack/sub/a.mkv"),
            "/dl/Renamed/sub/a.mkv"
        );
        assert_eq!(on_disk(Some("/dl/one.mkv"), "one.mkv"), "/dl/one.mkv");
        assert_eq!(on_disk(None, "Pack/a.mkv"), "Pack/a.mkv");
    }

    #[test]
    fn equal_parts_of_a_split_archive_are_not_copies() {
        let mut s = Store::open_in_memory().unwrap();
        // The second part starts off a piece, so its piece hashes can't be compared.
        let parts: [(&[&str], u64); 3] = [(&["x.r00"], BIG), (&["n.txt"], 7), (&["x.r01"], BIG)];
        let new = keep(&mut s, &torrent("New", &parts, 0));
        // Another archive cut to the same size, with other content.
        let cut: [(&[&str], u64); 3] = [(&["n.txt"], 7), (&["y.r00"], BIG), (&["y.r01"], BIG)];
        let other = keep(&mut s, &torrent_of("Other", &cut, 0, 1));
        // A lone file of that size proves nothing either, against parts.
        let lone = keep(&mut s, &torrent_of("lone.bin", &[], BIG, 2));
        place(&mut s, 100, true, &[&other, &lone]);
        let check = s.check(&new, 1).unwrap().unwrap();
        assert!(check.files.iter().all(|f| f.copy.is_none()), "{check:?}");
        // The very same first part, by its piece hashes, is one all the same.
        let same = keep(&mut s, &torrent("same.r00", &[], BIG));
        place(&mut s, 200, true, &[&other, &lone, &same]);
        let check = s.check(&new, 1).unwrap().unwrap();
        let copy = check.files[0].copy.as_ref().unwrap();
        assert!(copy.proved && copy.hash == same && copy.more == 0);
        assert!(check.files[2].copy.is_none());
        assert_eq!(s.check("ffff", 1).unwrap(), None);
    }

    #[test]
    fn shows_the_proved_copy_first_and_counts_the_rest() {
        let mut s = Store::open_in_memory().unwrap();
        let new = keep(&mut s, &torrent("new.mkv", &[], BIG));
        let sized = keep(&mut s, &torrent_of("sized.mkv", &[], BIG, 1));
        let proved = keep(&mut s, &torrent("proved.mkv", &[], BIG));
        place(&mut s, 100, false, &[&sized, &proved]);
        let check = s.check(&new, 1).unwrap().unwrap();
        let copy = check.files[0].copy.as_ref().unwrap();
        assert_eq!(
            (copy.hash.as_str(), copy.proved, copy.more),
            (proved.as_str(), true, 1)
        );
        assert_eq!(copy.torrent, "proved.mkv");
        assert_eq!(copy.path, format!("/Volumes/Archive/{}", &proved[..6]));
        assert_eq!(
            (copy.drive.as_deref(), copy.connected),
            (Some("Archive"), false)
        );
        // Not seen by any scan: it is not in the client, as far as bbt knows.
        assert_eq!(check.same, None);
    }

    #[test]
    fn names_other_uploads_of_the_release() {
        let mut s = Store::open_in_memory().unwrap();
        let new = keep(&mut s, &torrent("ABCD-123 new.mkv", &[], BIG));
        let encode = keep(&mut s, &torrent("ABCD-123 smaller.mkv", &[], BIG - 9));
        let unseen = keep(
            &mut s,
            &torrent("ABCD-123 never downloaded.mkv", &[], BIG - 7),
        );
        let unrelated = keep(&mut s, &torrent("WXYZ-555.mkv", &[], BIG - 5));
        place(&mut s, 100, true, &[&encode, &unrelated]);
        let check = s.check(&new, 1).unwrap().unwrap();
        assert!(check.files[0].copy.is_none());
        let others: Vec<&str> = check.release.iter().map(|c| c.hash.as_str()).collect();
        assert_eq!(others, [encode.as_str()]);
        assert!(!check.release[0].exact && check.release[0].drive.as_deref() == Some("Archive"));
        assert!(!others.contains(&unseen.as_str()));
        // An upload that shares a file is named at the file, not here.
        let twin = keep(&mut s, &torrent("ABCD-123 twin.mkv", &[], BIG));
        place(&mut s, 200, true, &[&encode, &unrelated, &twin]);
        let check = s.check(&new, 1).unwrap().unwrap();
        assert_eq!(check.files[0].copy.as_ref().unwrap().hash, twin);
        assert_eq!(check.release.len(), 1);
    }
}
