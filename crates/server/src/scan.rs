//! `bbt-server scan`: look at the torrent client's records and at the disks, on the
//! machine that has them, and tell the bbt server what is where.
//!
//! It only reads. Transmission's own files say what it has and where it saved it;
//! the disks say whether the files are there. The server, which may run in a
//! container and see no disks, keeps the result in the catalog (see `catalog`).

use crate::catalog::{Applied, Report, TorrentSeen, VolumeSeen};
use crate::metainfo::{self, Metainfo, Value};
use anyhow::{Context, Result, bail};
use std::collections::{BTreeMap, HashSet};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

pub const DEFAULT_SERVER: &str = "http://localhost:24781";

pub struct Options {
    /// Where bbt answers.
    pub server: String,
    /// The torrent client's own folder, holding `Torrents` and `Resume`.
    pub client_dir: PathBuf,
    /// Look and print, and send nothing.
    pub dry_run: bool,
}

/// Transmission's folder on this machine: the Mac app's, else the Linux daemon's.
pub fn default_client_dir() -> Option<PathBuf> {
    let home = PathBuf::from(std::env::var_os("HOME")?);
    [
        "Library/Application Support/Transmission",
        ".config/transmission",
        ".config/transmission-daemon",
    ]
    .iter()
    .map(|dir| home.join(dir))
    .find(|dir| dir.join("Torrents").is_dir() || dir.join("torrents").is_dir())
}

/// The client counts what it has of a torrent in blocks of this many bytes, from the
/// torrent's first byte to its last.
const BLOCK: u64 = 16 * 1024;

/// How much of a torrent the client's record says it has.
#[derive(Debug, Default, PartialEq)]
enum Have {
    /// The record doesn't say.
    #[default]
    Unknown,
    All,
    Nothing,
    /// A bit for each block, the first block in the top bit of the first byte. The
    /// client leaves off the bytes after the last block it has.
    Blocks(Vec<u8>),
}

impl Have {
    fn read(progress: Option<&Value>) -> Self {
        let word = |key: &str| progress.and_then(|p| p.get(key)).and_then(Value::bytes);
        match word("blocks") {
            Some(b"all") => Have::All,
            Some(b"none") => Have::Nothing,
            Some(bits) => Have::Blocks(bits.to_vec()),
            // Records written by old versions of the client.
            None if word("have") == Some(b"all") => Have::All,
            None => Have::Unknown,
        }
    }
}

/// The files the client has not finished, by their place in the torrent; `None` when
/// its record doesn't say. A file is finished when the client has every piece that
/// holds a part of it: a piece is the least the client can check, and a piece at
/// either end of a file can run into the file beside it.
fn unfinished(meta: &Metainfo, have: &Have) -> Option<Vec<u32>> {
    let total = meta.size();
    let bits: &[u8] = match have {
        Have::Unknown => return None,
        Have::All => return Some(Vec::new()),
        Have::Nothing => &[],
        // More blocks than the torrent has: not a record of this torrent.
        Have::Blocks(bits) if bits.len() as u64 > total.div_ceil(BLOCK).div_ceil(8) => {
            return None;
        }
        Have::Blocks(bits) => bits,
    };
    let has = |block: u64| {
        let byte = bits.get((block / 8) as usize);
        byte.is_some_and(|b| b & (0x80 >> (block % 8)) != 0)
    };
    let piece = meta.piece_length.max(1);
    let (mut left, mut start) = (Vec::new(), 0);
    for (idx, file) in meta.files.iter().enumerate() {
        let end = start + file.length;
        if file.length > 0 {
            let first = start / piece * piece;
            let last = end.div_ceil(piece).saturating_mul(piece).min(total) - 1;
            if !(first / BLOCK..=last / BLOCK).all(has) {
                left.push(idx as u32);
            }
        }
        start = end;
    }
    Some(left)
}

/// What the client's own record of a torrent says.
#[derive(Debug, Default, PartialEq)]
struct Resume {
    /// The folder the torrent is saved in.
    folder: PathBuf,
    /// The torrent's top file or folder, if the client renamed it.
    name: Option<String>,
    /// Each file's path under `folder`, if the client lists them.
    files: Vec<String>,
    unwanted: Vec<u32>,
    added_at: Option<i64>,
    /// When the client last finished the files it was asked for. It may have been
    /// asked for more since, or have lost some.
    done_at: Option<i64>,
    have: Have,
}

fn parse_resume(data: &[u8]) -> Option<Resume> {
    let top = metainfo::decode(data).ok()?;
    let time = |key: &str| {
        top.get(key)
            .and_then(Value::uint)
            .filter(|t| *t > 0)
            .map(|t| t as i64)
    };
    Some(Resume {
        folder: PathBuf::from(top.get("destination")?.text()?),
        name: top.get("name").and_then(Value::text),
        files: top
            .get("files")
            .and_then(Value::list)
            .map(|l| l.iter().filter_map(Value::text).collect())
            .unwrap_or_default(),
        unwanted: top
            .get("dnd")
            .and_then(Value::list)
            .map(|l| {
                let skipped = l.iter().enumerate().filter(|(_, v)| v.uint() == Some(1));
                skipped.map(|(i, _)| i as u32).collect()
            })
            .unwrap_or_default(),
        added_at: time("added-date"),
        done_at: time("done-date"),
        have: Have::read(top.get("progress")),
    })
}

/// A torrent in the client's folder.
pub(crate) struct ClientTorrent {
    bytes: Vec<u8>,
    meta: Metainfo,
    /// `None` when the client's record of it is missing or can't be read.
    resume: Option<Resume>,
}

/// Every torrent in the client's folder, by file name, and how many .torrent files
/// could not be read.
pub(crate) fn read_client(dir: &Path) -> Result<(Vec<ClientTorrent>, u32)> {
    let sub = |upper: &str, lower: &str| {
        let d = dir.join(upper);
        if d.is_dir() { d } else { dir.join(lower) }
    };
    let (torrents, resume) = (sub("Torrents", "torrents"), sub("Resume", "resume"));
    let mut names: Vec<PathBuf> = std::fs::read_dir(&torrents)
        .with_context(|| format!("reading {}", torrents.display()))?
        .filter_map(|e| Some(e.ok()?.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "torrent"))
        .collect();
    names.sort();
    let (mut found, mut unreadable) = (Vec::new(), 0);
    for path in names {
        let Some(bytes) = std::fs::read(&path).ok() else {
            unreadable += 1;
            continue;
        };
        let Ok(meta) = metainfo::parse(&bytes) else {
            unreadable += 1;
            continue;
        };
        let record = path.file_stem().map(|stem| {
            let mut name = stem.to_os_string();
            name.push(".resume");
            resume.join(name)
        });
        // A record being rewritten this instant reads as nothing: the next scan gets it.
        let resume = record.and_then(|p| parse_resume(&std::fs::read(p).ok()?));
        found.push(ClientTorrent {
            bytes,
            meta,
            resume,
        });
    }
    Ok((found, unreadable))
}

/// Where the client keeps file `idx` of a torrent.
fn kept_at(t: &ClientTorrent, resume: &Resume, idx: usize) -> PathBuf {
    let listed = resume.files.get(idx).map(String::as_str);
    resume
        .folder
        .join(listed.unwrap_or(&t.meta.files[idx].path))
}

/// Where the client keeps file `idx` of the torrent with this info-hash, and the
/// file's length, if the client's record says it has every piece of it. The error
/// says why not, in words that follow "bbt couldn't use your copy:".
pub(crate) fn finished_file(
    torrents: &[ClientTorrent],
    hash: &str,
    idx: u32,
) -> Result<(PathBuf, u64)> {
    let Some(t) = torrents.iter().find(|t| t.meta.info_hash == hash) else {
        bail!("Transmission no longer has the torrent it belongs to");
    };
    let Some(resume) = &t.resume else {
        bail!("Transmission's record of the torrent it belongs to can't be read");
    };
    let Some(file) = t.meta.files.get(idx as usize) else {
        bail!("the torrent it belongs to has no such file");
    };
    match unfinished(&t.meta, &resume.have) {
        Some(left) if !left.contains(&idx) => {}
        _ => bail!("Transmission has not finished it"),
    }
    Ok((kept_at(t, resume, idx as usize), file.length))
}

/// The folder the client saves the torrent with this info-hash in, if its record says.
pub(crate) fn saved_in(torrents: &[ClientTorrent], hash: &str) -> Option<PathBuf> {
    let t = torrents.iter().find(|t| t.meta.info_hash == hash)?;
    Some(t.resume.as_ref()?.folder.clone())
}

/// Whether the client has the torrent with this info-hash.
pub(crate) fn has(torrents: &[ClientTorrent], hash: &str) -> bool {
    torrents.iter().any(|t| t.meta.info_hash == hash)
}

/// Where the client keeps a torrent it has finished, and its files.
pub(crate) struct Kept {
    pub folder: PathBuf,
    pub files: Vec<KeptFile>,
}

pub(crate) struct KeptFile {
    /// Its path under the folder.
    pub rel: PathBuf,
    pub length: u64,
    /// You chose it, and it holds something: it has to be there.
    pub needed: bool,
}

/// Every file of a torrent the client has finished what it was asked for of. The error
/// says why not, in words that can end a sentence.
pub(crate) fn kept_files(torrents: &[ClientTorrent], hash: &str) -> Result<Kept> {
    let Some(t) = torrents.iter().find(|t| t.meta.info_hash == hash) else {
        bail!("Transmission no longer has this torrent");
    };
    let Some(resume) = &t.resume else {
        bail!("Transmission's record of this torrent can't be read");
    };
    let Some(left) = unfinished(&t.meta, &resume.have) else {
        bail!("Transmission's record doesn't say what it has finished");
    };
    let wanted = |idx: u32| !resume.unwanted.contains(&idx);
    if left.iter().any(|idx| wanted(*idx)) {
        bail!("Transmission has not finished it");
    }
    let mut files = Vec::new();
    for (idx, file) in t.meta.files.iter().enumerate() {
        let rel = PathBuf::from(resume.files.get(idx).unwrap_or(&file.path));
        let plain = rel.components().all(|c| matches!(c, Component::Normal(_)));
        if !plain || rel.as_os_str().is_empty() {
            bail!("{} is not a place inside its folder", rel.display());
        }
        files.push(KeptFile {
            rel,
            length: file.length,
            needed: wanted(idx as u32) && !file.pad && file.length > 0,
        });
    }
    Ok(Kept {
        folder: tidy(&resume.folder),
        files,
    })
}

/// The name of another torrent the client keeps a file of in one of these places.
pub(crate) fn also_uses(
    torrents: &[ClientTorrent],
    hash: &str,
    place: impl Fn(&Path) -> bool,
) -> Option<String> {
    let uses = |t: &&ClientTorrent| {
        let Some(resume) = t.resume.as_ref().filter(|_| t.meta.info_hash != hash) else {
            return false;
        };
        (0..t.meta.files.len()).any(|idx| place(&tidy(&kept_at(t, resume, idx))))
    };
    torrents.iter().find(uses).map(|t| t.meta.name.clone())
}

/// Whether `path` is on the drive at `mount`, and that drive is there now.
pub(crate) fn on_drive(path: &Path, mount: &Path) -> bool {
    let place = place_of(path, &drive_parents());
    place.connected && place.mount == mount
}

#[cfg(test)]
pub(crate) fn mount_of(path: &Path) -> PathBuf {
    place_of(path, &drive_parents()).mount
}

/// The drive a path is on.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Place {
    mount: PathBuf,
    connected: bool,
}

/// Folders whose subfolders are drives: a path under `/Volumes/Archive` is on the
/// drive Archive whether or not it is plugged in. `~/.mounty` is where the Mounty app
/// puts NTFS drives.
fn drive_parents() -> Vec<PathBuf> {
    let mut parents = vec![PathBuf::from("/Volumes")];
    if let Some(home) = std::env::var_os("HOME") {
        parents.push(PathBuf::from(home).join(".mounty"));
    }
    parents
}

/// `path` with `.` and `..` worked out by name, without asking the disk.
pub(crate) fn tidy(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

/// The drive folder `path` is under, if it is under one of `parents`.
fn drive_folder(path: &Path, parents: &[PathBuf]) -> Option<PathBuf> {
    parents.iter().find_map(|parent| {
        let name = path.strip_prefix(parent).ok()?.components().next()?;
        Some(parent.join(name))
    })
}

fn device(path: &Path) -> Option<u64> {
    std::fs::metadata(path).ok().map(|m| m.dev())
}

/// Which drive `path` is on, and whether that drive is there now. `path` need not exist.
fn place_of(path: &Path, parents: &[PathBuf]) -> Place {
    let path = tidy(path);
    if let Some(mount) = drive_folder(&path, parents) {
        // A folder left behind by an unplugged drive is on its parent's disk.
        let connected = match (device(&mount), mount.parent().and_then(device)) {
            (Some(own), Some(parent)) => own != parent,
            _ => false,
        };
        return Place { mount, connected };
    }
    // Elsewhere: climb from the deepest folder that exists to where the disk changes.
    let mut at = path.as_path();
    while device(at).is_none() {
        match at.parent() {
            Some(up) => at = up,
            None => break,
        }
    }
    let mut mount = std::fs::canonicalize(at).unwrap_or_else(|_| at.to_path_buf());
    if let Some(drive) = drive_folder(&mount, parents) {
        // A link into a drive.
        return Place {
            mount: drive,
            connected: true,
        };
    }
    while let Some(up) = mount.parent() {
        if device(up) != device(&mount) {
            break;
        }
        mount = up.to_path_buf();
    }
    // macOS keeps user files on a second volume of the startup disk, shown under
    // `/Users` and other top folders: one disk to the user.
    let data = device(Path::new("/System/Volumes/Data"));
    if data.is_some() && device(&mount) == data {
        mount = PathBuf::from("/");
    }
    Place {
        mount,
        connected: true,
    }
}

/// A value from the property list `diskutil info -plist` prints.
fn plist<'a>(xml: &'a str, key: &str) -> Option<&'a str> {
    let rest = &xml[xml.find(&format!("<key>{key}</key>"))? + key.len() + 11..];
    let rest = rest.trim_start();
    if rest.starts_with("<true/>") {
        return Some("true");
    }
    if rest.starts_with("<false/>") {
        return Some("false");
    }
    let rest = rest
        .strip_prefix("<string>")
        .or_else(|| rest.strip_prefix("<integer>"))?;
    Some(&rest[..rest.find("</")?])
}

fn unescape(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// Fill in a connected drive's name, filesystem and room from what `diskutil` printed.
fn describe(volume: &mut VolumeSeen, xml: &str) {
    let number = |key: &str| {
        plist(xml, key)
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|n| *n > 0)
    };
    if let Some(name) = plist(xml, "VolumeName").filter(|n| !n.is_empty()) {
        volume.name = unescape(name);
    }
    volume.uuid = plist(xml, "VolumeUUID").map(str::to_string);
    volume.fs = plist(xml, "FilesystemUserVisibleName")
        .or_else(|| plist(xml, "FilesystemName"))
        .map(unescape);
    volume.writable = plist(xml, "WritableVolume").map(|v| v == "true");
    volume.total_bytes = number("TotalSize");
    // An APFS volume shares its container's free room and reports none of its own.
    volume.free_bytes = number("APFSContainerFree").or_else(|| number("FreeSpace"));
}

/// What the Mac says of the drive at `mount`.
fn diskutil(mount: &Path) -> Option<String> {
    let asked = Command::new("diskutil")
        .args(["info", "-plist"])
        .arg(mount)
        .output();
    Some(String::from_utf8_lossy(&asked.ok()?.stdout).into_owned())
}

/// Drives that are there and hold no torrent yet, bar those in `known`: one could be
/// moved there. Not disk images, and not drives this Mac can't write to.
fn empty_drives(parents: &[PathBuf], known: &[VolumeSeen]) -> Vec<VolumeSeen> {
    let mut mounts = vec![PathBuf::from("/")];
    for parent in parents {
        let entries = std::fs::read_dir(parent).into_iter().flatten().flatten();
        // The startup disk is a link here.
        let folders = entries.filter(|e| e.file_type().is_ok_and(|t| t.is_dir()));
        mounts.extend(folders.map(|e| e.path()));
    }
    let hidden = |p: &Path| {
        let name = p.file_name().map(|n| n.to_string_lossy().into_owned());
        name.is_some_and(|n| n.starts_with('.'))
    };
    (mounts.into_iter())
        .filter(|m| !hidden(m) && !known.iter().any(|v| Path::new(&v.mount) == m))
        .map(|m| place_of(&m, parents))
        .filter(|place| place.connected)
        .filter(|place| {
            let said = diskutil(&place.mount);
            said.is_none_or(|xml| plist(&xml, "BusProtocol") != Some("Disk Image"))
        })
        .map(|place| volume(&place))
        .filter(|v| v.writable == Some(true))
        .collect()
}

/// A drive as it is now. Its details come from `diskutil`, so only on a Mac.
fn volume(place: &Place) -> VolumeSeen {
    let mount = place.mount.to_string_lossy().into_owned();
    let name = match place.mount.file_name() {
        Some(name) => name.to_string_lossy().into_owned(),
        None => "This computer".to_string(),
    };
    let mut volume = VolumeSeen {
        mount,
        name,
        connected: place.connected,
        ..Default::default()
    };
    if place.connected {
        // The startup disk's own volume is sealed and read-only; files live on its
        // data volume, which is the one to ask about.
        let data = Path::new("/System/Volumes/Data");
        let startup = place.mount == Path::new("/") && data.is_dir();
        let ask = if startup { data } else { &place.mount };
        if let Some(out) = diskutil(ask) {
            describe(&mut volume, &out);
        }
        if let Some(plain) = volume.name.strip_suffix(" - Data").filter(|_| startup) {
            volume.name = plain.to_string();
        }
    }
    volume
}

/// Where one torrent is, which of its files the client has not finished, and which
/// of its wanted files are missing there.
fn look(t: &ClientTorrent, resume: &Resume, place: &Place) -> TorrentSeen {
    let unwanted: HashSet<u32> = resume.unwanted.iter().copied().collect();
    let missing = place.connected.then(|| {
        let wanted = (0..t.meta.files.len()).filter(|i| !unwanted.contains(&(*i as u32)));
        wanted
            .filter(|&i| {
                let full = std::fs::metadata(kept_at(t, resume, i))
                    .is_ok_and(|m| m.is_file() && m.len() == t.meta.files[i].length);
                !full
            })
            .map(|i| i as u32)
            .collect()
    });
    let unfinished = unfinished(&t.meta, &resume.have);
    let complete = match &unfinished {
        Some(left) => left.iter().all(|idx| unwanted.contains(idx)),
        // All the record gives is that the client finished once.
        None => resume.done_at.is_some(),
    };
    let top = resume.name.as_deref().unwrap_or(&t.meta.name);
    TorrentSeen {
        hash: t.meta.info_hash.clone(),
        mount: place.mount.to_string_lossy().into_owned(),
        path: resume.folder.join(top).to_string_lossy().into_owned(),
        added_at: resume.added_at,
        done_at: resume.done_at,
        complete,
        unwanted: resume.unwanted.clone(),
        unfinished,
        missing,
    }
}

/// Look for every torrent's files and gather the drives they are on.
fn build_report(torrents: &[ClientTorrent], parents: &[PathBuf]) -> Report {
    let mut report = Report::default();
    let mut places: BTreeMap<PathBuf, Place> = BTreeMap::new();
    for t in torrents {
        let Some(resume) = &t.resume else {
            report.unread.push(t.meta.info_hash.clone());
            continue;
        };
        let place = places
            .entry(resume.folder.clone())
            .or_insert_with(|| place_of(&resume.folder, parents));
        report.torrents.push(look(t, resume, place));
    }
    let mut drives: Vec<&Place> = places.values().collect();
    drives.sort();
    drives.dedup();
    report.volumes = drives.into_iter().map(volume).collect();
    report
}

fn gib(bytes: u64) -> String {
    format!("{:.1} GB", bytes as f64 / (1u64 << 30) as f64)
}

/// What the scan found, in a few lines.
fn summary(torrents: &[ClientTorrent], report: &Report) -> String {
    let sizes: std::collections::HashMap<&str, &Metainfo> = torrents
        .iter()
        .map(|t| (t.meta.info_hash.as_str(), &t.meta))
        .collect();
    let mut out = String::new();
    for v in &report.volumes {
        let here: Vec<&TorrentSeen> = report
            .torrents
            .iter()
            .filter(|t| t.mount == v.mount)
            .collect();
        let wanted: u64 = here
            .iter()
            .map(|t| {
                let skip: HashSet<u32> = t.unwanted.iter().copied().collect();
                let files = sizes[t.hash.as_str()].files.iter().enumerate();
                files
                    .filter(|(i, f)| !f.pad && !skip.contains(&(*i as u32)))
                    .map(|(_, f)| f.length)
                    .sum::<u64>()
            })
            .sum();
        let incomplete = here
            .iter()
            .filter(|t| !t.complete || t.missing.as_ref().is_some_and(|m| !m.is_empty()))
            .count();
        let detail = if !v.connected {
            let unfinished = match incomplete {
                0 => String::new(),
                n => format!("; the client has not finished {n}"),
            };
            format!("not connected, so its files were not looked for{unfinished}")
        } else {
            let room = match (v.free_bytes, v.total_bytes) {
                (Some(free), Some(total)) => format!(", {} free of {}", gib(free), gib(total)),
                _ => String::new(),
            };
            let fs =
                v.fs.as_deref()
                    .map(|f| format!(", {f}"))
                    .unwrap_or_default();
            let read_only = if v.writable == Some(false) {
                ", read-only"
            } else {
                ""
            };
            let gaps = match incomplete {
                0 => "every file found".to_string(),
                n => format!("{n} with files missing or unfinished"),
            };
            format!("{gaps}{fs}{read_only}{room}")
        };
        out += &format!(
            "  {} ({}): {} torrents, {}; {detail}\n",
            v.name,
            v.mount,
            here.len(),
            gib(wanted)
        );
    }
    if !report.unread.is_empty() {
        out += &format!(
            "  {} torrents have no readable record in the client yet; the next scan picks them up\n",
            report.unread.len()
        );
    }
    out
}

/// Ask the server; an error status becomes an error that says what the server said.
pub(crate) async fn send(request: reqwest::RequestBuilder, server: &str) -> Result<Vec<u8>> {
    let response = request
        .send()
        .await
        .with_context(|| format!("can't reach bbt at {server}: is it running?"))?;
    let status = response.status();
    let body = response.bytes().await?.to_vec();
    if !status.is_success() {
        let said = serde_json::from_slice::<serde_json::Value>(&body).ok();
        let said = said
            .as_ref()
            .and_then(|v| v["error"].as_str())
            .unwrap_or("no reason given");
        bail!("bbt at {server} answered {status}: {said}");
    }
    Ok(body)
}

pub async fn run(opts: &Options) -> Result<()> {
    let (torrents, unreadable) = read_client(&opts.client_dir)?;
    let mut report = build_report(&torrents, &drive_parents());
    let empty = empty_drives(&drive_parents(), &report.volumes);
    report.volumes.extend(empty);
    println!(
        "{} torrents in {}",
        torrents.len(),
        opts.client_dir.display()
    );
    if unreadable > 0 {
        println!("  {unreadable} .torrent files could not be read and were skipped");
    }
    print!("{}", summary(&torrents, &report));
    if opts.dry_run {
        println!("Dry run: nothing was sent to bbt.");
        return Ok(());
    }
    let server = opts.server.trim_end_matches('/');
    let http = reqwest::Client::builder().no_proxy().build()?;
    let known = send(http.get(format!("{server}/api/catalog/known")), server).await?;
    let known: HashSet<String> = serde_json::from_slice::<serde_json::Value>(&known)?["hashes"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|h| h.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let mut saved = 0;
    for t in torrents
        .iter()
        .filter(|t| !known.contains(&t.meta.info_hash))
    {
        let upload = http
            .post(format!("{server}/api/catalog/torrents"))
            .header(reqwest::header::CONTENT_TYPE, "application/x-bittorrent")
            .body(t.bytes.clone());
        send(upload, server).await?;
        saved += 1;
    }
    let scan = http
        .post(format!("{server}/api/catalog/scan"))
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(serde_json::to_vec(&report)?);
    let applied: Applied = serde_json::from_slice(&send(scan, server).await?)?;
    println!(
        "Sent to bbt: {saved} new .torrent files kept, {} torrents placed, {} tied to bbt's lists.",
        applied.torrents, applied.linked
    );
    if applied.gone > 0 {
        println!(
            "{} torrents are no longer in the client; bbt keeps their last known place.",
            applied.gone
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metainfo::testing::torrent;

    fn resume_bytes(folder: &str, extra: &str) -> Vec<u8> {
        format!("d11:destination{}:{folder}{extra}e", folder.len()).into_bytes()
    }

    fn client_torrent(
        name: &str,
        files: &[(&[&str], u64)],
        single: u64,
        resume: Option<Resume>,
    ) -> ClientTorrent {
        let bytes = torrent(name, files, single);
        let meta = metainfo::parse(&bytes).unwrap();
        ClientTorrent {
            bytes,
            meta,
            resume,
        }
    }

    #[test]
    fn reads_the_clients_record() {
        // Keys in the order the client writes them (sorted).
        let r = parse_resume(&resume_bytes(
            "/Volumes/Archive/dl",
            "3:dndli0ei1ei1ee9:done-datei0e5:filesl8:Show/a.x8:Show/b.x8:Show/c.xe4:name4:Show8:progressd6:blocks3:alle",
        ))
        .unwrap();
        assert_eq!(r.folder, Path::new("/Volumes/Archive/dl"));
        assert_eq!(r.name.as_deref(), Some("Show"));
        assert_eq!(r.files, ["Show/a.x", "Show/b.x", "Show/c.x"]);
        assert_eq!(r.unwanted, [1, 2]);
        assert_eq!((r.added_at, r.done_at), (None, None));
        assert_eq!(r.have, Have::All);
        // Some blocks, counted one bit each.
        let r = parse_resume(&resume_bytes(
            "/d",
            "10:added-datei50e9:done-datei70e8:progressd6:blocks2:\x0f\x00e",
        ))
        .unwrap();
        assert_eq!((r.added_at, r.done_at), (Some(50), Some(70)));
        assert_eq!(r.have, Have::Blocks(vec![0x0f, 0x00]));
        let r = parse_resume(&resume_bytes("/d", "8:progressd6:blocks4:nonee")).unwrap();
        assert_eq!(r.have, Have::Nothing);
        assert!(r.files.is_empty() && r.unwanted.is_empty());
        // An old client's way of saying everything, and a record that says nothing.
        let r = parse_resume(&resume_bytes("/d", "8:progressd4:have3:alle")).unwrap();
        assert_eq!(r.have, Have::All);
        let r = parse_resume(&resume_bytes("/d", "8:progressde")).unwrap();
        assert_eq!(r.have, Have::Unknown);
        assert_eq!(
            parse_resume(&resume_bytes("/d", "")).unwrap().have,
            Have::Unknown
        );
        assert_eq!(parse_resume(b"de"), None);
        assert_eq!(parse_resume(b"half a rec"), None);
    }

    #[test]
    fn tells_the_files_the_client_has_not_finished() {
        // Pieces of 16 blocks. `a` fills the first piece and half the second, `b` the
        // other half, `d` the third piece and 100 bytes of a fourth: 49 blocks.
        let (piece, half) = (16 * BLOCK, 8 * BLOCK);
        let meta = metainfo::parse(&torrent(
            "T",
            &[
                (&["a"], piece + half),
                (&["b"], half),
                (&["c"], 0),
                (&["d"], piece + 100),
            ],
            0,
        ))
        .unwrap();
        assert_eq!(meta.piece_length, piece);
        let left = |bits: &[u8]| unfinished(&meta, &Have::Blocks(bits.to_vec()));
        let full = [0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x80];
        assert_eq!(left(&full), Some(vec![]));
        // The last block, a short one, is `d`'s.
        assert_eq!(
            left(&[0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00]),
            Some(vec![3])
        );
        // The record stops after the last block the client has.
        assert_eq!(left(&[0xff, 0xff, 0xff, 0xff]), Some(vec![3]));
        assert_eq!(left(&[0xff, 0xff]), Some(vec![0, 1, 3]));
        // All of `b`'s own blocks, but the piece it shares with `a` is not whole, so
        // the client has not checked it.
        assert_eq!(
            left(&[0xff, 0xff, 0x00, 0xff, 0xff, 0xff, 0x80]),
            Some(vec![0, 1])
        );
        // A block short in the first piece leaves `b` alone.
        assert_eq!(
            left(&[0xfe, 0xff, 0xff, 0xff, 0xff, 0xff, 0x80]),
            Some(vec![0])
        );
        // An empty file is never unfinished.
        assert_eq!(unfinished(&meta, &Have::Nothing), Some(vec![0, 1, 3]));
        assert_eq!(unfinished(&meta, &Have::All), Some(vec![]));
        assert_eq!(unfinished(&meta, &Have::Unknown), None);
        // More blocks than the torrent has: some other torrent's record.
        assert_eq!(left(&[0xff; 8]), None);
    }

    #[test]
    fn a_torrent_is_done_when_its_wanted_files_are() {
        let dir = tempfile::tempdir().unwrap();
        let away = Place {
            mount: dir.path().join("drives/Away"),
            connected: false,
        };
        let piece = 16 * BLOCK;
        let seen = |have: Have, unwanted: Vec<u32>, done_at: Option<i64>| {
            let record = Resume {
                folder: away.mount.join("dl"),
                unwanted,
                done_at,
                have,
                ..Default::default()
            };
            let files: [(&[&str], u64); 2] = [(&["a"], piece), (&["b"], piece)];
            let t = client_torrent("T", &files, 0, Some(record));
            look(&t, t.resume.as_ref().unwrap(), &away)
        };
        // The drive is away, and the record still says which file is unfinished.
        let first_only = || Have::Blocks(vec![0xff, 0xff]);
        let t = seen(first_only(), vec![], Some(70));
        assert_eq!((t.unfinished, t.missing), (Some(vec![1]), None));
        // It finished once, and was then asked for more.
        assert!(!t.complete);
        // The file it lacks is one it was told to leave.
        let t = seen(first_only(), vec![1], None);
        assert!(t.complete && t.unfinished == Some(vec![1]));
        assert!(seen(Have::All, vec![], None).complete);
        assert!(!seen(Have::Nothing, vec![], Some(70)).complete);
        // A record that doesn't say: that it finished once is all there is to go on.
        assert!(seen(Have::Unknown, vec![], Some(70)).complete);
        assert!(!seen(Have::Unknown, vec![], None).complete);
    }

    #[test]
    fn knows_a_drive_by_its_folder_even_when_unplugged() {
        let parents = [PathBuf::from("/Volumes"), PathBuf::from("/home/me/.mounty")];
        let drive = |p: &str| drive_folder(Path::new(p), &parents);
        assert_eq!(
            drive("/Volumes/My Disk/dl/sub"),
            Some(PathBuf::from("/Volumes/My Disk"))
        );
        assert_eq!(
            drive("/home/me/.mounty/Old/x"),
            Some(PathBuf::from("/home/me/.mounty/Old"))
        );
        assert_eq!(drive("/home/me/dl"), None);
        assert_eq!(drive("/Volumes"), None);
        // No such drive here: named, and not connected.
        let away = place_of(
            Path::new("/Volumes/bbt-test-no-such-drive/dl/../dl2"),
            &parents,
        );
        assert_eq!(away.mount, Path::new("/Volumes/bbt-test-no-such-drive"));
        assert!(!away.connected);
    }

    #[test]
    fn a_plain_folder_is_on_the_disk_that_holds_it() {
        let dir = tempfile::tempdir().unwrap();
        let parents = [dir.path().join("drives")];
        // Neither folder exists yet: both are on the disk of the folder above them.
        let a = place_of(&dir.path().join("a/b"), &parents);
        let b = place_of(&dir.path().join("c"), &parents);
        assert!(a.connected && a == b);
        assert!(dir.path().canonicalize().unwrap().starts_with(&a.mount));
        // A drive's folder that is only a folder is an unplugged drive.
        std::fs::create_dir_all(dir.path().join("drives/Left/dl")).unwrap();
        let left = place_of(&dir.path().join("drives/Left/dl"), &parents);
        assert_eq!(
            (left.mount, left.connected),
            (dir.path().join("drives/Left"), false)
        );
    }

    #[test]
    fn reports_missing_and_unfinished_files() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("dl");
        std::fs::create_dir_all(folder.join("Show/sub")).unwrap();
        std::fs::write(folder.join("Show/sub/full.mkv"), [0u8; 30]).unwrap();
        std::fs::write(folder.join("Show/short.mkv"), [0u8; 5]).unwrap();
        std::fs::write(folder.join("renamed.bin"), [0u8; 8]).unwrap();
        let record = |unwanted: Vec<u32>| Resume {
            folder: folder.clone(),
            unwanted,
            have: Have::All,
            added_at: Some(9),
            ..Default::default()
        };
        let show = client_torrent(
            "Show",
            &[
                (&["sub", "full.mkv"], 30),
                (&["short.mkv"], 20),
                (&["gone.mkv"], 10),
                (&["skipped.mkv"], 10),
            ],
            0,
            Some(record(vec![3])),
        );
        // The client renamed this one: its record says where the file is.
        let renamed = client_torrent(
            "original.bin",
            &[],
            8,
            Some(Resume {
                name: Some("renamed.bin".into()),
                files: vec!["renamed.bin".into()],
                ..record(vec![])
            }),
        );
        let away = client_torrent(
            "Away.mkv",
            &[],
            7,
            Some(Resume {
                folder: dir.path().join("drives/Away/dl"),
                have: Have::Nothing,
                ..record(vec![])
            }),
        );
        let unread = client_torrent("New.mkv", &[], 7, None);
        let torrents = [show, renamed, away, unread];
        let report = build_report(&torrents, &[dir.path().join("drives")]);
        let seen = |i: usize| {
            report
                .torrents
                .iter()
                .find(|t| t.hash == torrents[i].meta.info_hash)
                .unwrap()
        };
        assert_eq!(seen(0).missing, Some(vec![1, 2]));
        assert_eq!(seen(0).unwanted, [3]);
        assert_eq!(seen(0).path, folder.join("Show").to_string_lossy());
        assert!(seen(0).complete && seen(0).added_at == Some(9));
        assert_eq!(seen(1).missing, Some(vec![]));
        assert_eq!(seen(1).path, folder.join("renamed.bin").to_string_lossy());
        assert_eq!((&seen(2).missing, seen(2).complete), (&None, false));
        assert_eq!(seen(2).unfinished, Some(vec![0]));
        assert_eq!(
            seen(2).mount,
            dir.path().join("drives/Away").to_string_lossy()
        );
        assert_eq!(report.unread, [torrents[3].meta.info_hash.clone()]);
        // Two drives: the one holding the folder, and the one that is away.
        assert_eq!(report.volumes.len(), 2);
        let away = report.volumes.iter().find(|v| v.name == "Away").unwrap();
        assert!(!away.connected && away.fs.is_none());
        assert!(
            report
                .volumes
                .iter()
                .any(|v| v.connected && v.mount == seen(0).mount)
        );
        let text = summary(&torrents, &report);
        assert!(
            text.contains("Away") && text.contains("not connected"),
            "{text}"
        );
        assert!(text.contains("the client has not finished 1"), "{text}");
        assert!(
            text.contains("1 with files missing or unfinished"),
            "{text}"
        );
        assert!(
            text.contains("1 torrents have no readable record"),
            "{text}"
        );
    }

    #[test]
    fn reads_what_the_disk_tool_prints() {
        let xml = "<dict>\n\t<key>APFSContainerFree</key>\n\t<integer>500</integer>\n\t<key>FilesystemName</key>\n\t<string>APFS</string>\n\
            \t<key>FreeSpace</key>\n\t<integer>0</integer>\n\t<key>TotalSize</key>\n\t<integer>2000</integer>\n\
            \t<key>VolumeName</key>\n\t<string>Films &amp; more</string>\n\t<key>VolumeUUID</key>\n\t<string>ABCD-12</string>\n\
            \t<key>WritableVolume</key>\n\t<false/>\n</dict>";
        let mut v = VolumeSeen {
            name: "x".into(),
            ..Default::default()
        };
        describe(&mut v, xml);
        assert_eq!(v.name, "Films & more");
        assert_eq!(
            (v.fs.as_deref(), v.uuid.as_deref()),
            (Some("APFS"), Some("ABCD-12"))
        );
        assert_eq!(
            (v.total_bytes, v.free_bytes, v.writable),
            (Some(2000), Some(500), Some(false))
        );
        // Nothing printed (not a Mac, or a drive the tool doesn't know): the name stays.
        let mut v = VolumeSeen {
            name: "Old".into(),
            ..Default::default()
        };
        describe(&mut v, "");
        assert_eq!((v.name.as_str(), v.fs, v.total_bytes), ("Old", None, None));
    }

    #[test]
    fn reads_the_clients_folder() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("Torrents")).unwrap();
        std::fs::create_dir_all(dir.path().join("Resume")).unwrap();
        std::fs::write(
            dir.path().join("Torrents/aa.torrent"),
            torrent("A.mkv", &[], 5),
        )
        .unwrap();
        std::fs::write(dir.path().join("Resume/aa.resume"), resume_bytes("/d", "")).unwrap();
        std::fs::write(
            dir.path().join("Torrents/bb.torrent"),
            torrent("B.mkv", &[], 5),
        )
        .unwrap();
        std::fs::write(dir.path().join("Torrents/cc.torrent"), b"not a torrent").unwrap();
        std::fs::write(dir.path().join("Torrents/notes.txt"), b"x").unwrap();
        let (found, unreadable) = read_client(dir.path()).unwrap();
        assert_eq!(unreadable, 1);
        let names: Vec<(&str, bool)> = found
            .iter()
            .map(|t| (t.meta.name.as_str(), t.resume.is_some()))
            .collect();
        assert_eq!(names, [("A.mkv", true), ("B.mkv", false)]);
        assert!(read_client(&dir.path().join("nowhere")).is_err());
    }
}
