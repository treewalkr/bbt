//! Files held twice: the disk work that frees the room of a second copy.
//!
//! Two finished files are read start to end. Only if every byte is the same may one
//! of them be touched: made a second name for the other, where the drive can share
//! one file's space between two (see `agent`), or removed.
//!
//! This runs in the helper, on the machine that has the disks. It acts only on a
//! pair it read itself, in this run, and only while both files are still as they
//! were when it read them. It takes no path from the server: both files are looked
//! up in the torrent client's own records.

use crate::agent::{self, Side, Source};
use crate::scan;
use anyhow::{Context, Result, anyhow, bail};
use std::collections::VecDeque;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

/// A file as it was when the helper read it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Seen {
    pub(crate) path: PathBuf,
    /// The folder the client saves its torrent in.
    pub(crate) root: PathBuf,
    pub(crate) len: u64,
    pub(crate) modified: SystemTime,
    dev: u64,
    ino: u64,
}

impl Seen {
    pub(crate) fn look(path: PathBuf, root: PathBuf) -> Result<Self> {
        // Not through a link: what would be removed is the link, and its room is nothing.
        let Ok(meta) = path.symlink_metadata() else {
            bail!("it is not at {}", path.display());
        };
        if !meta.is_file() {
            bail!("{} is not a plain file", path.display());
        }
        Ok(Self {
            len: meta.len(),
            modified: meta.modified()?,
            dev: meta.dev(),
            ino: meta.ino(),
            path,
            root,
        })
    }

    fn unchanged(&self) -> Result<()> {
        match Self::look(self.path.clone(), self.root.clone()) {
            Ok(now) if now == *self => Ok(()),
            _ => bail!("{} has changed since bbt read it", self.path.display()),
        }
    }
}

struct Pair {
    a: Seen,
    b: Seen,
}

impl Pair {
    /// The file on `side`, and the other one.
    fn split(self, side: Side) -> (Seen, Seen) {
        match side {
            Side::A => (self.a, self.b),
            Side::B => (self.b, self.a),
        }
    }
}

/// The pairs this run of the helper read and found the same, each good for one use.
pub struct Tickets {
    last: u64,
    pairs: VecDeque<(u64, Pair)>,
}

/// A pair is acted on right after it is read: few are ever kept.
const KEPT: usize = 16;

impl Default for Tickets {
    fn default() -> Self {
        // Numbered from the clock, so a ticket from an earlier run fits no pair of this one.
        let since = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
        Self {
            last: since.map_or(0, |d| d.as_micros() as u64),
            pairs: VecDeque::new(),
        }
    }
}

impl Tickets {
    fn give(&mut self, pair: Pair) -> u64 {
        self.last += 1;
        if self.pairs.len() == KEPT {
            self.pairs.pop_front();
        }
        self.pairs.push_back((self.last, pair));
        self.last
    }

    fn take(&mut self, ticket: u64) -> Result<Pair> {
        let Some(at) = self.pairs.iter().position(|(id, _)| *id == ticket) else {
            bail!("the helper has not read these two files, or has acted on them already");
        };
        Ok(self.pairs.remove(at).expect("found above").1)
    }
}

fn take(tickets: &Mutex<Tickets>, ticket: u64) -> Result<Pair> {
    tickets.lock().expect("tickets lock").take(ticket)
}

#[derive(Debug, PartialEq)]
pub enum Compared {
    /// The same, byte for byte: a ticket to act on the two.
    Same(u64),
    /// The first byte, counted from 0, at which they differ.
    Differ(u64),
}

/// Why two files could not be compared, and which of them it is about.
#[derive(Debug)]
pub struct Fault {
    pub why: anyhow::Error,
    pub side: Option<Side>,
}

/// Read this much of each file in turn: long runs, so a spinning disk that holds
/// both is not sent back and forth for every block.
const CHUNK: usize = 4 << 20;

/// Where two files of `len` bytes first differ, if they do.
fn first_difference(
    a: &Path,
    b: &Path,
    len: u64,
    read: &AtomicU64,
) -> Result<Option<u64>, (Side, std::io::Error)> {
    let open = |path: &Path, side| std::fs::File::open(path).map_err(|e| (side, e));
    let (mut file_a, mut file_b) = (open(a, Side::A)?, open(b, Side::B)?);
    let (mut buf_a, mut buf_b) = (vec![0u8; CHUNK], vec![0u8; CHUNK]);
    let mut at = 0u64;
    while at < len {
        let n = (len - at).min(CHUNK as u64) as usize;
        file_a
            .read_exact(&mut buf_a[..n])
            .map_err(|e| (Side::A, e))?;
        file_b
            .read_exact(&mut buf_b[..n])
            .map_err(|e| (Side::B, e))?;
        if buf_a[..n] != buf_b[..n] {
            let off = buf_a[..n].iter().zip(&buf_b[..n]).position(|(x, y)| x != y);
            return Ok(Some(at + off.unwrap_or(0) as u64));
        }
        at += n as u64;
        read.store(at, Ordering::Relaxed);
    }
    Ok(None)
}

/// Read two finished files of torrents the client has, start to end, keeping in
/// `read` how far it is.
pub fn compare(
    client_dir: &Path,
    a: &Source,
    b: &Source,
    tickets: &Mutex<Tickets>,
    read: &AtomicU64,
) -> Result<Compared, Fault> {
    let about = |side: Side| {
        move |why: anyhow::Error| Fault {
            why,
            side: Some(side),
        }
    };
    let both = |why: anyhow::Error| Fault { why, side: None };
    let torrents = match scan::read_client(client_dir) {
        Ok((torrents, _)) => torrents,
        Err(e) => return Err(both(e.context("Transmission's records can't be read"))),
    };
    let find = |file: &Source| -> Result<Seen> {
        let (path, len) = scan::finished_file(&torrents, &file.hash, file.idx)?;
        let root = scan::saved_in(&torrents, &file.hash)
            .context("Transmission's record of the torrent it belongs to can't be read")?;
        let seen = Seen::look(path, root)?;
        if seen.len != len {
            bail!("it is not whole at {}", seen.path.display());
        }
        Ok(seen)
    };
    let a = find(a).map_err(about(Side::A))?;
    let b = find(b).map_err(about(Side::B))?;
    if a.len != b.len {
        return Err(both(anyhow!("the two files are not the same size")));
    }
    if (a.dev, a.ino) == (b.dev, b.ino) {
        return Err(both(anyhow!("the two names are one file already")));
    }
    match first_difference(&a.path, &b.path, a.len, read) {
        Ok(Some(at)) => return Ok(Compared::Differ(at)),
        Ok(None) => {}
        Err((side, e)) => {
            let path = if side == Side::A { &a.path } else { &b.path };
            let why = anyhow!(e).context(format!("{} can't be read", path.display()));
            return Err(about(side)(why));
        }
    }
    // Written to while it was read: what was compared is not what is there now.
    a.unchanged().map_err(about(Side::A))?;
    b.unchanged().map_err(about(Side::B))?;
    let ticket = tickets.lock().expect("tickets lock").give(Pair { a, b });
    Ok(Compared::Same(ticket))
}

/// A name beside `path` for the file while it is being made.
fn beside(path: &Path) -> PathBuf {
    let mut name = std::ffi::OsString::from(".bbt-");
    name.push(path.file_name().unwrap_or_default());
    path.with_file_name(name)
}

/// Make the file on `give` a second name for the other of a pair found the same: the
/// two then take one file's room. Returns the kept file's path and the given one's.
///
/// The new name is made beside the old and takes its place in one step, so there is
/// no moment without a whole file there. It keeps the old file's date, by which the
/// client knows a file it has checked.
pub fn share(tickets: &Mutex<Tickets>, ticket: u64, give: Side) -> Result<(PathBuf, PathBuf)> {
    use std::os::unix::fs::PermissionsExt;
    let (given, kept) = take(tickets, ticket)?.split(give);
    kept.unchanged()?;
    given.unchanged()?;
    let making = beside(&given.path);
    if making.symlink_metadata().is_ok() {
        bail!("there is already a file at {}", making.display());
    }
    agent::share(&kept.path, &making)?;
    let finish = || -> Result<()> {
        let mode = std::fs::metadata(&given.path)?.permissions().mode();
        std::fs::File::open(&making)?.set_modified(given.modified)?;
        std::fs::set_permissions(&making, std::fs::Permissions::from_mode(mode))?;
        // Changed in the last instant: leave it be.
        given.unchanged()?;
        std::fs::rename(&making, &given.path)?;
        Ok(())
    };
    if let Err(e) = finish() {
        std::fs::remove_file(&making).ok();
        return Err(e.context(format!("putting it at {}", given.path.display())));
    }
    Ok((kept.path, given.path))
}

/// Move a file to the Trash of the drive it is on. macOS does the moving, so the
/// file lands where the Finder shows it and can be put back by hand.
#[cfg(target_os = "macos")]
pub(crate) fn to_trash(path: &Path) -> Result<()> {
    const SCRIPT: &str = r#"ObjC.import("Foundation");
function run(argv) {
  var err = $();
  var url = $.NSURL.fileURLWithPath(argv[0]);
  if (!$.NSFileManager.defaultManager.trashItemAtURLResultingItemURLError(url, null, err))
    throw new Error(ObjC.unwrap(err.localizedDescription));
}"#;
    if !path.is_absolute() {
        bail!("{} is not a full path", path.display());
    }
    let ran = std::process::Command::new("/usr/bin/osascript")
        .args(["-l", "JavaScript", "-e", SCRIPT])
        .arg(path)
        .output()
        .context("asking macOS to move it to the Trash")?;
    if !ran.status.success() {
        // "execution error: Error: Error: <what macOS says> (-2700)"
        let said = String::from_utf8_lossy(&ran.stderr);
        let mut said = said.trim().trim_start_matches("execution error: ");
        while let Some(rest) = said.strip_prefix("Error: ") {
            said = rest;
        }
        let numbered = |(_, code): &(&str, &str)| {
            code.strip_suffix(')')
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        };
        let said = said
            .rsplit_once(" (-")
            .filter(numbered)
            .map_or(said, |x| x.0);
        bail!("the Trash would not take it: {said}");
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn to_trash(_path: &Path) -> Result<()> {
    bail!("moving a file to the Trash is only built for a Mac")
}

/// Remove the file on `which` of a pair found the same: to the Trash, or for good.
/// The other must still be there, as it was read. Folders the file leaves empty go
/// too, up to the folder the client saves in. Returns the kept file's path and the
/// removed one's.
pub fn remove(
    tickets: &Mutex<Tickets>,
    ticket: u64,
    which: Side,
    trash: bool,
) -> Result<(PathBuf, PathBuf)> {
    let (gone, kept) = take(tickets, ticket)?.split(which);
    kept.unchanged()?;
    gone.unchanged()?;
    let moved = if trash {
        to_trash(&gone.path)
    } else {
        std::fs::remove_file(&gone.path)
            .with_context(|| format!("deleting {}", gone.path.display()))
    };
    // What is on disk decides, not what the mover said: a file that is gone is gone,
    // and bbt must not have the client ask for it again.
    if gone.path.symlink_metadata().is_ok() {
        moved?;
        bail!("{} is still there", gone.path.display());
    }
    let mut folder = gone.path.parent();
    while let Some(dir) = folder {
        // Only inside the client's folder, and only what is empty: this fails otherwise.
        if dir == gone.root || !dir.starts_with(&gone.root) || std::fs::remove_dir(dir).is_err() {
            break;
        }
        folder = dir.parent();
    }
    Ok((kept.path, gone.path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metainfo::{self, testing::torrent};

    /// Add a one-file torrent to a client's folder, saved under `dl`, that the client
    /// says it has all (or none) of. Returns the file's place in the client's records.
    fn held(client: &Path, dl: &Path, name: &str, len: u64, have: &str) -> Source {
        let bytes = torrent(name, &[(&["film.mkv"], len)], 0);
        let hash = metainfo::parse(&bytes).unwrap().info_hash;
        std::fs::create_dir_all(client.join("Torrents")).unwrap();
        std::fs::create_dir_all(client.join("Resume")).unwrap();
        std::fs::write(client.join(format!("Torrents/{hash}.torrent")), bytes).unwrap();
        let dl = dl.to_str().unwrap();
        let record = format!(
            "d11:destination{}:{dl}8:progressd6:blocks{}:{have}ee",
            dl.len(),
            have.len()
        );
        std::fs::write(client.join(format!("Resume/{hash}.resume")), record).unwrap();
        Source { hash, idx: 0 }
    }

    fn content(len: usize) -> Vec<u8> {
        (0..len as u32).map(|i| (i % 251) as u8).collect()
    }

    fn write(path: &Path, data: &[u8]) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, data).unwrap();
    }

    struct Fixture {
        _tmp: tempfile::TempDir,
        client: PathBuf,
        dl: PathBuf,
        one: Source,
        two: Source,
        tickets: Mutex<Tickets>,
    }

    /// Two torrents, "One" and "Two", each with `film.mkv` of 300,000 bytes.
    fn pair(second: &[u8]) -> Fixture {
        let tmp = tempfile::tempdir().unwrap();
        let (client, dl) = (tmp.path().join("client"), tmp.path().join("dl"));
        let one = held(&client, &dl, "One", 300_000, "all");
        let two = held(&client, &dl, "Two", 300_000, "all");
        write(&dl.join("One/film.mkv"), &content(300_000));
        write(&dl.join("Two/film.mkv"), second);
        Fixture {
            _tmp: tmp,
            client,
            dl,
            one,
            two,
            tickets: Mutex::default(),
        }
    }

    impl Fixture {
        fn compare(&self) -> Result<Compared, Fault> {
            let read = AtomicU64::new(0);
            let compared = compare(&self.client, &self.one, &self.two, &self.tickets, &read);
            if let Ok(Compared::Same(_)) = compared {
                assert_eq!(read.into_inner(), 300_000);
            }
            compared
        }

        fn ticket(&self) -> u64 {
            match self.compare() {
                Ok(Compared::Same(ticket)) => ticket,
                other => panic!("not the same: {other:?}"),
            }
        }
    }

    #[test]
    fn says_where_two_files_differ() {
        let mut other = content(300_000);
        other[123_456] ^= 1;
        let f = pair(&other);
        assert_eq!(f.compare().unwrap(), Compared::Differ(123_456));
        // Nothing to act on.
        assert!(f.tickets.lock().unwrap().pairs.is_empty());
    }

    #[test]
    fn removes_one_of_two_files_that_are_the_same() {
        let f = pair(&content(300_000));
        let ticket = f.ticket();
        let (kept, gone) = remove(&f.tickets, ticket, Side::B, false).unwrap();
        assert_eq!(
            (kept, gone.clone()),
            (f.dl.join("One/film.mkv"), f.dl.join("Two/film.mkv"))
        );
        assert!(!gone.exists());
        // The folder it left empty went too; the client's own folder stays.
        assert!(!f.dl.join("Two").exists() && f.dl.is_dir());
        assert_eq!(
            std::fs::read(f.dl.join("One/film.mkv")).unwrap(),
            content(300_000)
        );
        // A ticket is good once.
        let again = remove(&f.tickets, ticket, Side::A, false).unwrap_err();
        assert!(again.to_string().contains("acted on them already"));
        assert!(f.dl.join("One/film.mkv").exists());
    }

    #[test]
    fn leaves_a_folder_that_holds_something_else() {
        let f = pair(&content(300_000));
        write(&f.dl.join("One/cover.jpg"), b"x");
        let ticket = f.ticket();
        remove(&f.tickets, ticket, Side::A, false).unwrap();
        assert!(!f.dl.join("One/film.mkv").exists());
        assert!(f.dl.join("One/cover.jpg").exists());
    }

    #[test]
    fn touches_nothing_when_either_file_changed_after_it_was_read() {
        for changed in ["One", "Two"] {
            let f = pair(&content(300_000));
            let ticket = f.ticket();
            write(&f.dl.join(changed).join("film.mkv"), b"something else");
            let refused = remove(&f.tickets, ticket, Side::B, false).unwrap_err();
            assert!(refused.to_string().contains("has changed"), "{refused}");
            assert!(f.dl.join("One/film.mkv").exists() && f.dl.join("Two/film.mkv").exists());
            // The file that was to stay is gone: the other is all there is, and stays.
            let ticket = f.ticket_after_restoring(changed);
            std::fs::remove_file(f.dl.join("One/film.mkv")).unwrap();
            assert!(remove(&f.tickets, ticket, Side::B, false).is_err());
            assert!(f.dl.join("Two/film.mkv").exists());
        }
    }

    impl Fixture {
        fn ticket_after_restoring(&self, name: &str) -> u64 {
            write(&self.dl.join(name).join("film.mkv"), &content(300_000));
            self.ticket()
        }
    }

    #[test]
    fn refuses_what_it_should_not_compare() {
        let side = |f: &Fixture| {
            let fault = f.compare().unwrap_err();
            (fault.side, format!("{:#}", fault.why))
        };
        // Shorter on disk than the torrent says.
        let f = pair(&content(299_999));
        let (which, why) = side(&f);
        assert!(which == Some(Side::B) && why.contains("not whole"), "{why}");
        // Not there.
        std::fs::remove_file(f.dl.join("One/film.mkv")).unwrap();
        let (which, why) = side(&f);
        assert!(
            which == Some(Side::A) && why.contains("it is not at"),
            "{why}"
        );
        // A link to the other file, and a second name for it: nothing to free.
        let f = pair(&content(300_000));
        let (one, two) = (f.dl.join("One/film.mkv"), f.dl.join("Two/film.mkv"));
        std::fs::remove_file(&two).unwrap();
        std::os::unix::fs::symlink(&one, &two).unwrap();
        let (which, why) = side(&f);
        assert!(
            which == Some(Side::B) && why.contains("not a plain file"),
            "{why}"
        );
        std::fs::remove_file(&two).unwrap();
        std::fs::hard_link(&one, &two).unwrap();
        let (which, why) = side(&f);
        assert!(which.is_none() && why.contains("one file already"), "{why}");
        // A file the client has not finished, and a torrent it doesn't have.
        let f = pair(&content(300_000));
        let unfinished = held(&f.client, &f.dl, "Two", 300_000, "none");
        assert_eq!(unfinished, f.two);
        let (which, why) = side(&f);
        assert!(
            which == Some(Side::B) && why.contains("not finished"),
            "{why}"
        );
        let gone = Source {
            hash: "ff".repeat(20),
            idx: 0,
        };
        let read = AtomicU64::new(0);
        let fault = compare(&f.client, &gone, &f.one, &f.tickets, &read).unwrap_err();
        assert_eq!(fault.side, Some(Side::A));
        // And a ticket never given.
        assert!(share(&f.tickets, 1, Side::A).is_err());
        assert!(remove(&f.tickets, 1, Side::A, false).is_err());
    }

    /// Needs a drive that can share space, as a Mac's own is.
    #[cfg(target_os = "macos")]
    #[test]
    fn makes_one_file_a_second_name_for_the_other() {
        use std::os::unix::fs::PermissionsExt;
        let f = pair(&content(300_000));
        let (one, two) = (f.dl.join("One/film.mkv"), f.dl.join("Two/film.mkv"));
        // The second has its own date and is locked; both are kept.
        let old = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000);
        std::fs::File::open(&two)
            .unwrap()
            .set_modified(old)
            .unwrap();
        std::fs::set_permissions(&two, std::fs::Permissions::from_mode(0o444)).unwrap();
        let before = std::fs::metadata(&two).unwrap().ino();
        let ticket = f.ticket();
        let (kept, given) = share(&f.tickets, ticket, Side::B).unwrap();
        assert_eq!((kept, given), (one.clone(), two.clone()));
        let after = std::fs::metadata(&two).unwrap();
        assert_ne!(after.ino(), before);
        assert_ne!(after.ino(), std::fs::metadata(&one).unwrap().ino());
        assert_eq!(after.modified().unwrap(), old);
        assert_eq!(after.permissions().mode() & 0o777, 0o444);
        assert_eq!(std::fs::read(&two).unwrap(), content(300_000));
        // Nothing is left beside it, and writing to one leaves the other as it was.
        let names: Vec<_> = std::fs::read_dir(f.dl.join("Two")).unwrap().collect();
        assert_eq!(names.len(), 1);
        std::fs::write(&one, b"other").unwrap();
        assert_eq!(std::fs::read(&two).unwrap(), content(300_000));
    }
}
