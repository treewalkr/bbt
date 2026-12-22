//! Moving a torrent to another drive: the disk work.
//!
//! This runs in the helper, on the machine that has the disks, in steps the server
//! asks for one by one:
//!
//! 1. [`copy`]: every file of the torrent is copied to a folder of its own beside
//!    where it will go, then read back from the drive and compared byte for byte.
//! 2. [`put_in`]: the copy takes its place. Nothing that is there is ever replaced.
//!    The server then tells the torrent client; if that fails, [`take_back`].
//! 3. [`clear`]: the original goes, once the client's own record on disk names the new
//!    place. The client writes that down only every six minutes. Killed before that,
//!    it would come back looking for the original.
//!
//! The files are found through the client's records, never from paths it is sent; the
//! server only says which torrent, and into which folder of which drive.

use crate::copies::{Seen, to_trash};
use crate::scan::{self, ClientTorrent};
use anyhow::{Context, Result, bail};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// One file on its way.
struct Item {
    /// Its path under the folder the client saves in.
    rel: PathBuf,
    original: Seen,
    /// The copy, once it is in its place.
    copy: Option<Seen>,
}

/// A torrent on its way from one folder to another.
pub struct Load {
    hash: String,
    from: PathBuf,
    to: PathBuf,
    items: Vec<Item>,
    /// The two folders are on one drive: there is nothing to copy.
    pub same_drive: bool,
}

/// The copies this run of the helper made and checked, by number.
#[derive(Default)]
pub struct Loads {
    last: u64,
    all: HashMap<u64, Load>,
}

impl Loads {
    fn keep(&mut self, load: Load) -> u64 {
        // From the clock, so a number from an earlier run fits no load of this one.
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
        self.last = (self.last + 1).max(now.map_or(0, |d| d.as_micros() as u64));
        self.all.insert(self.last, load);
        self.last
    }
}

fn take(loads: &Mutex<Loads>, ticket: u64) -> Result<Load> {
    let load = loads.lock().expect("loads lock").all.remove(&ticket);
    load.context("the helper was restarted since it made this copy")
}

/// The name the client keeps a file it has not finished under.
fn part(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".part");
    PathBuf::from(name)
}

/// The same file as when it was last looked at. Not by its number on the drive:
/// exFAT has none that last.
fn unchanged(seen: &Seen) -> Result<()> {
    let now = Seen::look(seen.path.clone(), seen.root.clone())?;
    if (now.len, now.modified) != (seen.len, seen.modified) {
        bail!("{} has changed since bbt copied it", seen.path.display());
    }
    Ok(())
}

/// The deepest folder of `path` that exists.
fn existing(path: &Path) -> &Path {
    let there = |p: &&Path| p.is_dir();
    path.ancestors().find(there).unwrap_or(Path::new("/"))
}

/// Bytes free on the drive `path` is on.
fn room(path: &Path) -> Result<u64> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(existing(path).as_os_str().as_bytes())?;
    // SAFETY: `path` is NUL-terminated and `stat` is a plain struct the call fills in.
    let stat = unsafe {
        let mut stat: libc::statvfs = std::mem::zeroed();
        if libc::statvfs(path.as_ptr(), &mut stat) != 0 {
            return Err(std::io::Error::last_os_error()).context("asking how much room is left");
        }
        stat
    };
    #[allow(clippy::unnecessary_cast)] // The two are of other sizes on a Mac.
    Ok(stat.f_bavail as u64 * stat.f_frsize as u64)
}

/// Another torrent the client saves in the same place: removing a file would take it
/// from that one too.
fn nobody_else(torrents: &[ClientTorrent], hash: &str, items: &[Item]) -> Result<()> {
    let low = |p: &Path| p.to_string_lossy().to_lowercase();
    let ours: HashSet<String> = items.iter().map(|i| low(&i.original.path)).collect();
    if let Some(name) = scan::also_uses(torrents, hash, |path| ours.contains(&low(path))) {
        bail!("{name} uses the same files, and would lose them");
    }
    Ok(())
}

/// Look up a torrent and see that it can go to the folder `to` on the drive at `mount`.
/// `from` is where the server believes the client has it. Changes nothing.
pub fn look(client_dir: &Path, hash: &str, from: &str, mount: &str, to: &str) -> Result<Load> {
    let (torrents, _) =
        scan::read_client(client_dir).context("Transmission's records can't be read")?;
    let kept = scan::kept_files(&torrents, hash)?;
    if kept.folder != scan::tidy(Path::new(from)) {
        bail!(
            "Transmission has not written down yet where it saves this torrent. Try again in a \
             few minutes"
        );
    }
    let to = PathBuf::from(to);
    if !to.is_absolute() || scan::tidy(&to) != to {
        bail!("{} is not a folder bbt can move to", to.display());
    }
    // A drive that is away can leave its folder behind, on the startup disk.
    if !scan::on_drive(&to, Path::new(mount)) {
        bail!("{mount} is not connected");
    }
    let mut items = Vec::new();
    for file in &kept.files {
        let at = kept.folder.join(&file.rel);
        if to.starts_with(kept.folder.join(file.rel.iter().next().unwrap_or_default())) {
            bail!("{} is inside the torrent itself", to.display());
        }
        for taken in [to.join(&file.rel), part(&to.join(&file.rel))] {
            if taken.symlink_metadata().is_ok() {
                bail!("there is already a file at {}", taken.display());
            }
        }
        let whole = at.symlink_metadata().is_ok_and(|m| m.len() == file.length);
        if file.needed && !whole {
            bail!("it is not whole at {}", at.display());
        }
        // What is left of a file you deselected goes along: it can hold the end of a
        // piece the file beside it needs.
        for (path, rel) in [(at.clone(), file.rel.clone()), (part(&at), part(&file.rel))] {
            if path.symlink_metadata().is_ok() {
                items.push(Item {
                    rel,
                    original: Seen::look(path, kept.folder.clone())?,
                    copy: None,
                });
            }
        }
    }
    if items.is_empty() {
        bail!("none of its files are at {}", kept.folder.display());
    }
    nobody_else(&torrents, hash, &items)?;
    let drive = |p: &Path| std::fs::metadata(p).map(|m| m.dev());
    let same_drive = drive(&kept.folder)? == drive(existing(&to))?;
    Ok(Load {
        hash: hash.to_string(),
        from: kept.folder,
        to,
        items,
        same_drive,
    })
}

const STAGE: &str = ".bbt-move-";

impl Load {
    fn stage(&self) -> PathBuf {
        self.to.join(format!("{STAGE}{}", self.hash))
    }
}

/// Have the drive itself asked for what is read and written, not the memory that
/// stands in for it: a copy is only proved by what the drive gives back.
fn uncached(file: &File) {
    #[cfg(target_os = "macos")]
    // SAFETY: the descriptor is open for as long as `file` is.
    unsafe {
        use std::os::fd::AsRawFd;
        libc::fcntl(file.as_raw_fd(), libc::F_NOCACHE, 1);
    }
    #[cfg(not(target_os = "macos"))]
    let _ = file;
}

const CHUNK: usize = 4 << 20;

/// How far a copy is, and whether it is to be given up.
pub struct Watch<'a> {
    /// Bytes copied, then bytes copied and bytes read back.
    pub done: &'a AtomicU64,
    pub stop: &'a AtomicBool,
}

impl Watch<'_> {
    fn on(&self, bytes: usize) -> Result<()> {
        if self.stop.load(Ordering::Relaxed) {
            bail!("you stopped it");
        }
        self.done.fetch_add(bytes as u64, Ordering::Relaxed);
        Ok(())
    }
}

fn copy_file(from: &Seen, to: &Path, watch: &Watch) -> Result<()> {
    let reading = || format!("{} can't be read", from.path.display());
    let writing = || format!("{} can't be written", to.display());
    let mut source = File::open(&from.path).with_context(reading)?;
    let mut made = File::create_new(to).with_context(writing)?;
    uncached(&made);
    let mut buf = vec![0u8; CHUNK];
    loop {
        let n = source.read(&mut buf).with_context(reading)?;
        if n == 0 {
            break;
        }
        made.write_all(&buf[..n]).with_context(writing)?;
        watch.on(n)?;
    }
    // The client knows a file it has checked by its date.
    made.set_modified(from.modified).with_context(writing)?;
    made.sync_all().with_context(writing)
}

fn compare_file(a: &Path, b: &Path, len: u64, watch: &Watch) -> Result<()> {
    let open = |path: &Path| -> Result<File> {
        let file = File::open(path).with_context(|| format!("{} can't be read", path.display()))?;
        uncached(&file);
        Ok(file)
    };
    let (mut file_a, mut file_b) = (open(a)?, open(b)?);
    if file_b.metadata()?.len() != len {
        bail!("the copy did not read back the same, so the drive may be failing");
    }
    let (mut buf_a, mut buf_b) = (vec![0u8; CHUNK], vec![0u8; CHUNK]);
    let mut left = len;
    while left > 0 {
        let n = left.min(CHUNK as u64) as usize;
        let read = |file: &mut File, buf: &mut [u8], path: &Path| {
            file.read_exact(buf)
                .with_context(|| format!("{} can't be read", path.display()))
        };
        read(&mut file_a, &mut buf_a[..n], a)?;
        read(&mut file_b, &mut buf_b[..n], b)?;
        if buf_a[..n] != buf_b[..n] {
            bail!("the copy did not read back the same, so the drive may be failing");
        }
        left -= n as u64;
        watch.on(n)?;
    }
    Ok(())
}

/// Copy a torrent's files beside where they will go, and read the copy back. On any
/// failure the half-made copy is removed. Returns a number to go on with.
pub fn copy(load: Load, loads: &Mutex<Loads>, watch: &Watch) -> Result<u64> {
    let need: u64 = load.items.iter().map(|i| i.original.len).sum();
    let free = room(&load.to)?;
    if free < need {
        bail!(
            "there is not enough room: it needs {} MB and {} MB are free",
            need >> 20,
            free >> 20
        );
    }
    let made_folder = !load.to.exists();
    std::fs::create_dir_all(&load.to)
        .with_context(|| format!("making the folder {}", load.to.display()))?;
    // Copies cut short by a drive unplugged or a helper killed: nobody's but bbt's.
    for left in std::fs::read_dir(&load.to)?.flatten() {
        let name = left.file_name();
        let hash = name.to_str().and_then(|n| n.strip_prefix(STAGE));
        let ours = hash.is_some_and(|h| h.len() == 40 && h.bytes().all(|b| b.is_ascii_hexdigit()));
        if ours && left.file_type().is_ok_and(|t| t.is_dir()) {
            std::fs::remove_dir_all(left.path())?;
        }
    }
    let stage = load.stage();
    let work = || -> Result<()> {
        for item in &load.items {
            let at = stage.join(&item.rel);
            let folder = at.parent().unwrap_or(&stage);
            std::fs::create_dir_all(folder)
                .with_context(|| format!("making the folder {}", folder.display()))?;
            copy_file(&item.original, &at, watch)?;
        }
        for item in &load.items {
            let at = stage.join(&item.rel);
            compare_file(&item.original.path, &at, item.original.len, watch)?;
            unchanged(&item.original)?;
        }
        Ok(())
    };
    if let Err(e) = work() {
        std::fs::remove_dir_all(&stage).ok();
        if made_folder {
            std::fs::remove_dir(&load.to).ok();
        }
        return Err(e);
    }
    Ok(loads.lock().expect("loads lock").keep(load))
}

/// Remove `dir` and the folders above it that are empty, up to `root`.
fn remove_empty(dir: Option<&Path>, root: &Path) {
    let mut folder = dir;
    while let Some(dir) = folder {
        if dir == root || !dir.starts_with(root) {
            break;
        }
        // The Finder's own notes on a folder don't make it hold something.
        let mut inside = std::fs::read_dir(dir).into_iter().flatten().flatten();
        if inside.all(|e| e.file_name() == ".DS_Store") {
            std::fs::remove_file(dir.join(".DS_Store")).ok();
        }
        if std::fs::remove_dir(dir).is_err() {
            break;
        }
        folder = dir.parent();
    }
}

fn drop_copies(load: &Load) {
    for item in &load.items {
        if let Some(copy) = item.copy.as_ref().filter(|c| unchanged(c).is_ok()) {
            std::fs::remove_file(&copy.path).ok();
            remove_empty(copy.path.parent(), &load.to);
        }
    }
    std::fs::remove_dir_all(load.stage()).ok();
}

/// Put a checked copy in its place. If any file can't go there, none does, and the
/// copy is removed.
pub fn put_in(loads: &Mutex<Loads>, ticket: u64) -> Result<()> {
    let mut load = take(loads, ticket)?;
    let (stage, to) = (load.stage(), load.to.clone());
    let mut place = |item: &mut Item| -> Result<()> {
        let at = to.join(&item.rel);
        if at.symlink_metadata().is_ok() {
            bail!("there is already a file at {}", at.display());
        }
        let folder = at.parent().unwrap_or(&to);
        std::fs::create_dir_all(folder)
            .with_context(|| format!("making the folder {}", folder.display()))?;
        std::fs::rename(stage.join(&item.rel), &at)
            .with_context(|| format!("putting it at {}", at.display()))?;
        item.copy = Some(Seen::look(at, to.clone())?);
        Ok(())
    };
    let placed = load.items.iter_mut().try_for_each(&mut place);
    if let Err(e) = placed {
        drop_copies(&load);
        return Err(e);
    }
    std::fs::remove_dir_all(&stage).ok();
    let mut loads = loads.lock().expect("loads lock");
    loads.all.insert(ticket, load);
    Ok(())
}

/// The client would not take the new place: remove the copy again.
pub fn take_back(loads: &Mutex<Loads>, ticket: u64) -> Result<()> {
    drop_copies(&take(loads, ticket)?);
    Ok(())
}

/// Every file under `dir` is one of `ours`, or a note of macOS's own.
fn only_ours(dir: &Path, ours: &HashSet<&Path>) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    entries.into_iter().all(|entry| {
        let Ok(entry) = entry else { return false };
        let (path, name) = (entry.path(), entry.file_name());
        match entry.file_type() {
            Ok(t) if t.is_dir() => only_ours(&path, ours),
            Ok(_) => {
                let name = name.to_string_lossy();
                ours.contains(path.as_path()) || name == ".DS_Store" || name.starts_with("._")
            }
            Err(_) => false,
        }
    })
}

/// Remove the original of a torrent whose copy is in use, to the Trash or for good.
/// False when the client has not written down the new place yet: ask again later.
pub fn clear(client_dir: &Path, loads: &Mutex<Loads>, ticket: u64, trash: bool) -> Result<bool> {
    let load = take(loads, ticket)?;
    let (torrents, _) =
        scan::read_client(client_dir).context("Transmission's records can't be read")?;
    // A record being written this instant reads as none.
    let noted = scan::saved_in(&torrents, &load.hash).map(|folder| scan::tidy(&folder));
    if noted.is_none_or(|folder| folder == load.from) {
        if !scan::has(&torrents, &load.hash) {
            bail!("Transmission no longer has this torrent");
        }
        loads.lock().expect("loads lock").all.insert(ticket, load);
        return Ok(false);
    }
    if scan::saved_in(&torrents, &load.hash).map(|f| scan::tidy(&f)) != Some(load.to.clone()) {
        bail!("Transmission has moved this torrent somewhere else since");
    }
    nobody_else(&torrents, &load.hash, &load.items)?;
    for item in &load.items {
        unchanged(item.copy.as_ref().context("the copy is not in place")?)?;
        unchanged(&item.original)?;
    }
    let ours: HashSet<&Path> = load
        .items
        .iter()
        .map(|i| i.original.path.as_path())
        .collect();
    if trash {
        // A folder that holds nothing else goes as one, so it can be put back as one.
        let tops: BTreeSet<PathBuf> = (load.items.iter())
            .filter_map(|i| Some(load.from.join(i.rel.iter().next()?)))
            .collect();
        for top in tops {
            if top.is_dir() && !only_ours(&top, &ours) {
                for path in ours.iter().filter(|p| p.starts_with(&top)) {
                    to_trash(path)?;
                }
            } else {
                to_trash(&top)?;
            }
        }
    } else {
        for path in &ours {
            std::fs::remove_file(path).with_context(|| format!("deleting {}", path.display()))?;
        }
    }
    if let Some(left) = ours.iter().find(|p| p.symlink_metadata().is_ok()) {
        bail!("{} is still there", left.display());
    }
    for path in &ours {
        remove_empty(path.parent(), &load.from);
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metainfo::{self, testing::torrent};

    struct Fixture {
        tmp: tempfile::TempDir,
        hash: String,
        loads: Mutex<Loads>,
    }

    const FILES: [(&[&str], u64); 3] = [
        (&["film.mkv"], 5_000_000),
        (&["Subs", "en.srt"], 700),
        (&["sample.mkv"], 9_000),
    ];

    fn content(len: u64) -> Vec<u8> {
        (0..len).map(|i| (i % 251) as u8).collect()
    }

    impl Fixture {
        /// A finished torrent "Show" in `old`, whose third file is deselected and left
        /// as a stub.
        fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let f = Self {
                hash: String::new(),
                loads: Mutex::default(),
                tmp,
            };
            for dir in ["client/Torrents", "client/Resume", "old/Show/Subs"] {
                std::fs::create_dir_all(f.at(dir)).unwrap();
            }
            std::fs::write(f.at("old/Show/film.mkv"), content(5_000_000)).unwrap();
            std::fs::write(f.at("old/Show/Subs/en.srt"), content(700)).unwrap();
            std::fs::write(f.at("old/Show/sample.mkv.part"), b"stub").unwrap();
            let hash = f.held("Show", "old");
            Self { hash, ..f }
        }

        fn at(&self, path: &str) -> PathBuf {
            // As the disk names it: a Mac's temporary folder is behind a link.
            self.tmp.path().canonicalize().unwrap().join(path)
        }

        fn held(&self, name: &str, folder: &str) -> String {
            let bytes = torrent(name, &FILES, 0);
            let hash = metainfo::parse(&bytes).unwrap().info_hash;
            std::fs::write(self.at(&format!("client/Torrents/{hash}.torrent")), bytes).unwrap();
            self.note(&hash, folder);
            hash
        }

        /// The client writes down where it saves a torrent.
        fn note(&self, hash: &str, folder: &str) {
            let folder = self.at(folder);
            let folder = folder.to_str().unwrap();
            let record = format!(
                "d11:destination{}:{folder}3:dndli0ei0ei1ee8:progressd6:blocks3:allee",
                folder.len()
            );
            std::fs::write(self.at(&format!("client/Resume/{hash}.resume")), record).unwrap();
        }

        fn look_to(&self, to: &str) -> Result<Load> {
            let to = self.at(to);
            let mount = scan::mount_of(&to);
            let (from, client) = (self.at("old"), self.at("client"));
            let s = |p: &Path| p.to_str().unwrap().to_string();
            look(&client, &self.hash, &s(&from), &s(&mount), &s(&to))
        }

        fn copy(&self) -> Result<u64> {
            let (done, stop) = (AtomicU64::new(0), AtomicBool::new(false));
            let watch = Watch {
                done: &done,
                stop: &stop,
            };
            let ticket = copy(self.look_to("new")?, &self.loads, &watch)?;
            assert_eq!(done.into_inner(), 2 * (5_000_000 + 700 + 4));
            Ok(ticket)
        }

        fn clear(&self, ticket: u64) -> Result<bool> {
            clear(&self.at("client"), &self.loads, ticket, false)
        }

        fn original_whole(&self) -> bool {
            std::fs::read(self.at("old/Show/film.mkv")).is_ok_and(|b| b == content(5_000_000))
                && self.at("old/Show/Subs/en.srt").exists()
                && self.at("old/Show/sample.mkv.part").exists()
        }
    }

    #[test]
    fn moves_a_torrent_and_clears_the_original_only_once_the_client_has_noted_it() {
        let f = Fixture::new();
        assert!(f.look_to("new").unwrap().same_drive);
        let ticket = f.copy().unwrap();
        // Checked, and not in place yet.
        assert!(!f.at("new/Show").exists() && f.original_whole());
        put_in(&f.loads, ticket).unwrap();
        let film = f.at("new/Show/film.mkv");
        assert_eq!(std::fs::read(&film).unwrap(), content(5_000_000));
        assert_eq!(
            std::fs::read(f.at("new/Show/sample.mkv.part")).unwrap(),
            b"stub"
        );
        let date = |p: &Path| std::fs::metadata(p).unwrap().modified().unwrap();
        assert_eq!(date(&film), date(&f.at("old/Show/film.mkv")));
        assert_eq!(std::fs::read_dir(f.at("new")).unwrap().count(), 1);
        // The client's record still names the old place: the original stays.
        assert!(!f.clear(ticket).unwrap() && f.original_whole());
        f.note(&f.hash, "new");
        std::fs::write(f.at("old/Show/.DS_Store"), b"x").unwrap();
        assert!(f.clear(ticket).unwrap());
        assert!(!f.at("old/Show").exists() && f.at("old").is_dir());
        assert!(film.exists());
        assert!(f.clear(ticket).is_err());
    }

    #[test]
    fn keeps_what_else_is_in_the_folder() {
        let f = Fixture::new();
        std::fs::write(f.at("old/Show/mine.txt"), b"x").unwrap();
        let ticket = f.copy().unwrap();
        put_in(&f.loads, ticket).unwrap();
        f.note(&f.hash, "new");
        assert!(f.clear(ticket).unwrap());
        assert!(f.at("old/Show/mine.txt").exists() && !f.at("old/Show/film.mkv").exists());
    }

    #[test]
    fn never_replaces_a_file() {
        let f = Fixture::new();
        std::fs::create_dir_all(f.at("new/Show")).unwrap();
        // Even in the place of a file you deselected.
        std::fs::write(f.at("new/Show/sample.mkv"), b"mine").unwrap();
        let why = f.look_to("new").err().unwrap().to_string();
        assert!(why.contains("already a file"), "{why}");
        // One that turns up while the copy is made: nothing goes in, the copy goes.
        std::fs::remove_file(f.at("new/Show/sample.mkv")).unwrap();
        let ticket = f.copy().unwrap();
        std::fs::create_dir_all(f.at("new/Show/Subs")).unwrap();
        std::fs::write(f.at("new/Show/Subs/en.srt"), b"mine").unwrap();
        assert!(put_in(&f.loads, ticket).is_err());
        assert_eq!(
            std::fs::read(f.at("new/Show/Subs/en.srt")).unwrap(),
            b"mine"
        );
        assert!(!f.at("new/Show/film.mkv").exists() && f.original_whole());
        assert_eq!(std::fs::read_dir(f.at("new")).unwrap().count(), 1);
    }

    #[test]
    fn leaves_the_original_when_either_side_changed() {
        for changed in ["old", "new"] {
            let f = Fixture::new();
            let ticket = f.copy().unwrap();
            put_in(&f.loads, ticket).unwrap();
            f.note(&f.hash, "new");
            std::fs::write(f.at(&format!("{changed}/Show/Subs/en.srt")), b"other").unwrap();
            let why = f.clear(ticket).unwrap_err().to_string();
            assert!(why.contains("has changed"), "{why}");
            assert!(f.original_whole());
        }
    }

    #[test]
    fn leaves_files_another_torrent_uses() {
        let f = Fixture::new();
        // The same files, in another torrent: only the tracker's own entry differs.
        let bytes = metainfo::testing::torrent_of("Show", &FILES, 0, 7);
        let other = metainfo::parse(&bytes).unwrap().info_hash;
        std::fs::write(f.at(&format!("client/Torrents/{other}.torrent")), bytes).unwrap();
        f.note(&other, "old");
        let why = f.look_to("new").err().unwrap().to_string();
        assert!(why.contains("uses the same files"), "{why}");
    }

    #[test]
    fn gives_up_when_stopped_and_leaves_nothing() {
        let f = Fixture::new();
        let (done, stop) = (AtomicU64::new(0), AtomicBool::new(true));
        let watch = Watch {
            done: &done,
            stop: &stop,
        };
        let why = copy(f.look_to("new").unwrap(), &f.loads, &watch).unwrap_err();
        assert_eq!(why.to_string(), "you stopped it");
        assert!(!f.at("new").exists() && f.original_whole());
    }

    #[test]
    fn takes_a_copy_back() {
        let f = Fixture::new();
        let ticket = f.copy().unwrap();
        put_in(&f.loads, ticket).unwrap();
        take_back(&f.loads, ticket).unwrap();
        assert!(!f.at("new/Show").exists() && f.original_whole());
    }

    #[test]
    fn refuses_what_it_cannot_be_sure_of() {
        let f = Fixture::new();
        let why = |r: Result<Load>| r.err().unwrap().to_string();
        assert!(why(f.look_to("old/Show/in")).contains("inside the torrent"));
        let (client, from, to) = (f.at("client"), f.at("old"), f.at("new"));
        let s = |p: &Path| p.to_str().unwrap().to_string();
        // A drive that isn't there, whatever folder it left behind.
        let away = look(&client, &f.hash, &s(&from), "/Volumes/Gone-7", &s(&to));
        assert!(why(away).contains("not connected"));
        // The client and its record disagree about where the torrent is.
        let moved = look(&client, &f.hash, "/elsewhere", "/", &s(&to));
        assert!(why(moved).contains("not written down yet"));
        std::fs::write(f.at("old/Show/film.mkv"), b"short").unwrap();
        assert!(why(f.look_to("new")).contains("not whole"));
    }
}
