//! The helper: disk work done for the server on the machine that has the disks.
//!
//! Use my copy: seed a torrent from a file you already have, without downloading it
//! and without a second copy on disk.
//!
//! The file is put where the torrent client will look for it, as a clone: a second
//! name for the same space on disk, which the drive only gives up when both are
//! gone, and which splits off quietly if either is ever written to. So the client
//! can check it, and even overwrite it, and the copy you had is never touched.
//!
//! The server may run in a container and see no disks, so the work is done by
//! `bbt-server agent` on the machine that has them. It asks the server for work
//! (never the other way round: nothing listens on the machine but bbt itself), and
//! looks up each file in the client's own records before it touches anything.
//!
//! The same helper frees the room of files held twice (see `copies`), and looks at
//! the disks again when asked.

use crate::copies::{self, Compared, Tickets};
use crate::relocate::{self, Loads, Watch};
use crate::scan::{self, ClientTorrent};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, oneshot};

/// One piece of work for the helper.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Job {
    pub id: u64,
    pub work: Work,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Work {
    /// Put files in `folder`, where the client saves a torrent, for it to find.
    Place { folder: String, files: Vec<Place> },
    /// Read two finished files start to end and say whether they are the same.
    Compare { a: Source, b: Source },
    /// Make one of two files just found the same a second name for the other.
    Share { ticket: u64, give: Side },
    /// Remove one of two files just found the same: to the Trash, or for good.
    Remove {
        ticket: u64,
        which: Side,
        trash: bool,
    },
    /// Copy a torrent from the folder `from` to `to`, on the drive at `mount`, and read
    /// the copy back (see `relocate`). On one drive there is nothing to copy.
    Carry {
        hash: String,
        from: String,
        mount: String,
        to: String,
    },
    /// Put a checked copy in its place.
    CarryIn { ticket: u64 },
    /// Remove a copy the client was not told of after all.
    CarryBack { ticket: u64 },
    /// Remove the original, once the client's record names the new place.
    CarryOff { ticket: u64, trash: bool },
    /// Look at the disks again and tell the server what is where.
    Scan,
}

/// One of the two files of a [`Work::Compare`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Side {
    A,
    B,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Place {
    /// The file's place in the torrent it is put there for.
    pub idx: u32,
    /// Its path under the folder, as the client names it.
    pub dest: String,
    pub size_bytes: u64,
    /// The finished file whose space it shares. `None` for padding, which is zeros.
    pub from: Option<Source>,
}

/// A file of a torrent the client has.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Source {
    pub hash: String,
    pub idx: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Placed {
    pub idx: u32,
    /// Why it is not in place, in words that follow "bbt couldn't use your copy:".
    pub error: Option<String>,
}

/// How a job went.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Done {
    Placed {
        files: Vec<Placed>,
    },
    /// Every byte of the two files is the same. The ticket lets the helper act on
    /// them, once, while both stay as they were read.
    Same {
        ticket: u64,
    },
    /// The first byte, counted from 0, at which the two files differ.
    Differ {
        at: u64,
    },
    /// The torrent is copied, and the copy reads back the same.
    Carried {
        ticket: u64,
    },
    /// Both folders are on one drive, and nothing is in the way there.
    SameDrive,
    /// The client has not written the new place down: ask again.
    NotYet,
    Ok,
    /// Why not, in words that can end a sentence. `side` names the file it is about.
    Failed {
        error: String,
        #[serde(default)]
        side: Option<Side>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Outcome {
    pub id: u64,
    pub done: Done,
}

/// The helper is still at a job: how far it has read.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Beat {
    pub id: u64,
    pub bytes: u64,
}

#[derive(Debug, PartialEq, thiserror::Error)]
pub enum Missed {
    #[error(
        "bbt's helper isn't running, so your copy can't be put in place. Start it on the \
         Disks page or on the Mac that has Transmission (bbt-server agent), or choose Skip \
         or Download."
    )]
    Away,
    #[error("bbt's helper took the work and never said how it went")]
    Silent,
}

/// How long the server keeps the helper waiting for work before it answers "none".
pub const HOLD: Duration = Duration::from_secs(25);
/// The helper asks again at once: longer than this between two asks, it is gone.
const GAP: Duration = Duration::from_secs(6);

/// The work waiting for the helper, kept by the server.
#[derive(Default)]
pub struct Board {
    inner: Mutex<Inner>,
    wake: Notify,
}

#[derive(Default)]
struct Inner {
    last_id: u64,
    queue: VecDeque<Job>,
    /// Who waits to hear how each job went.
    waiting: HashMap<u64, Waiter>,
    /// Asks for work being held open now.
    asking: u32,
    /// When the helper last asked, or stopped asking.
    seen: Option<Instant>,
}

struct Waiter {
    tell: oneshot::Sender<Done>,
    /// How far the helper says it has read.
    read: Arc<AtomicU64>,
    /// Set when the job is to be given up.
    stop: Arc<AtomicBool>,
    /// When the job was given, or the helper last said it was still at it.
    heard: Instant,
}

/// An ask for work being held open: counted from start to end, however it ends.
struct Asking<'a>(&'a Board);

impl Drop for Asking<'_> {
    fn drop(&mut self) {
        let mut inner = self.0.inner.lock().expect("board lock");
        inner.asking -= 1;
        inner.seen = Some(Instant::now());
    }
}

impl Board {
    /// Whether the helper is there to take work.
    pub fn on(&self) -> bool {
        let inner = self.inner.lock().expect("board lock");
        inner.asking > 0 || inner.seen.is_some_and(|at| at.elapsed() < GAP)
    }

    /// The helper asks for work: the next job, or `None` after `hold` without one.
    pub async fn next(&self, hold: Duration) -> Option<Job> {
        self.inner.lock().expect("board lock").asking += 1;
        let _asking = Asking(self);
        let until = tokio::time::Instant::now() + hold;
        loop {
            if let Some(job) = self.inner.lock().expect("board lock").queue.pop_front() {
                return Some(job);
            }
            // A job added between the look and the wait leaves the wake-up waiting.
            if tokio::time::timeout_at(until, self.wake.notified())
                .await
                .is_err()
            {
                return None;
            }
        }
    }

    /// The helper says how a job went. False when nobody waits for it any more.
    pub fn done(&self, outcome: Outcome) -> bool {
        let waiter = self
            .inner
            .lock()
            .expect("board lock")
            .waiting
            .remove(&outcome.id);
        waiter.is_some_and(|w| w.tell.send(outcome.done).is_ok())
    }

    /// The helper says it is still at a job. False when nobody waits for it.
    pub fn beat(&self, beat: &Beat) -> bool {
        let mut inner = self.inner.lock().expect("board lock");
        let Some(waiter) = inner.waiting.get_mut(&beat.id) else {
            return false;
        };
        waiter.read.store(beat.bytes, Ordering::Relaxed);
        waiter.heard = Instant::now();
        true
    }

    /// Whether the helper is to give up a job: it was told to, or nobody waits any more.
    pub fn stops(&self, id: u64) -> bool {
        let inner = self.inner.lock().expect("board lock");
        (inner.waiting.get(&id)).is_none_or(|w| w.stop.load(Ordering::Relaxed))
    }

    /// Give the helper a job and wait to hear how it went: up to `wait`, and for as
    /// long after as it keeps saying it is still at it.
    pub async fn run(&self, work: Work, wait: Duration) -> Result<Done, Missed> {
        self.run_watched(work, wait, Arc::default()).await
    }

    /// [`Board::run`], with how far the helper has read kept in `read` meanwhile.
    pub async fn run_watched(
        &self,
        work: Work,
        wait: Duration,
        read: Arc<AtomicU64>,
    ) -> Result<Done, Missed> {
        self.run_stoppable(work, wait, read, Arc::default()).await
    }

    /// [`Board::run_watched`], given up by the helper when `stop` is set.
    pub async fn run_stoppable(
        &self,
        work: Work,
        wait: Duration,
        read: Arc<AtomicU64>,
        stop: Arc<AtomicBool>,
    ) -> Result<Done, Missed> {
        let (tell, mut told) = oneshot::channel();
        let id = {
            let mut inner = self.inner.lock().expect("board lock");
            inner.last_id += 1;
            let id = inner.last_id;
            inner.queue.push_back(Job { id, work });
            let heard = Instant::now();
            let waiter = Waiter {
                tell,
                read,
                stop,
                heard,
            };
            inner.waiting.insert(id, waiter);
            id
        };
        self.wake.notify_one();
        loop {
            match tokio::time::timeout(wait, &mut told).await {
                Ok(Ok(done)) => return Ok(done),
                Ok(Err(_)) => break,
                Err(_) => {
                    let inner = self.inner.lock().expect("board lock");
                    let at_it = |w: &Waiter| w.heard.elapsed() < wait;
                    if !inner.waiting.get(&id).is_some_and(at_it) {
                        break;
                    }
                }
            }
        }
        let mut inner = self.inner.lock().expect("board lock");
        inner.waiting.remove(&id);
        let before = inner.queue.len();
        inner.queue.retain(|job| job.id != id);
        // Still on the board: nobody came for it.
        Err(if inner.queue.len() < before {
            Missed::Away
        } else {
            Missed::Silent
        })
    }
}

/// Padding is shorter than a piece: nothing longer is made up of zeros.
const MAX_ZEROS: u64 = 64 << 20;

/// `dest` under `folder`, if it names a place inside it and nothing else.
fn inside(folder: &Path, dest: &str) -> Result<PathBuf> {
    let path = Path::new(dest);
    let plain = path.components().all(|c| matches!(c, Component::Normal(_)));
    if dest.is_empty() || !plain {
        bail!("{dest:?} is not a place inside the download folder");
    }
    Ok(folder.join(path))
}

/// Give the file at `from` a second name, `to`, sharing its space. Never a real copy:
/// where the drive can't share, it fails.
#[cfg(target_os = "macos")]
pub(crate) fn share(from: &Path, to: &Path) -> Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let c = |path: &Path| std::ffi::CString::new(path.as_os_str().as_bytes());
    let (from_c, to_c) = (c(from)?, c(to)?);
    // SAFETY: both are NUL-terminated strings that live until the call returns.
    if unsafe { libc::clonefile(from_c.as_ptr(), to_c.as_ptr(), 0) } == 0 {
        return Ok(());
    }
    let error = std::io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::EXDEV) => {
            bail!("it is on another drive than Transmission's download folder")
        }
        Some(libc::ENOTSUP) => {
            bail!("the drive can't share one file's space between two (it has to be APFS)")
        }
        _ => Err(error).with_context(|| format!("putting it at {}", to.display())),
    }
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn share(_from: &Path, _to: &Path) -> Result<()> {
    bail!("sharing a file's space between two files is only built for a Mac's APFS drives")
}

/// Put one file in place. Nothing that is there already is ever replaced.
fn place_one(folder: &Path, torrents: &[ClientTorrent], file: &Place) -> Result<()> {
    let dest = inside(folder, &file.dest)?;
    // The client keeps a file it has not finished under this second name.
    let mut part = dest.clone().into_os_string();
    part.push(".part");
    for taken in [dest.as_path(), Path::new(&part)] {
        if taken.symlink_metadata().is_ok() {
            bail!("there is already a file at {}", taken.display());
        }
    }
    let source = match &file.from {
        None if file.size_bytes > MAX_ZEROS => bail!("padding is never this long"),
        None => None,
        Some(from) => {
            let (path, size) = scan::finished_file(torrents, &from.hash, from.idx)?;
            let on_disk = std::fs::metadata(&path).ok().filter(|m| m.is_file());
            if size != file.size_bytes || on_disk.map(|m| m.len()) != Some(size) {
                bail!("it is not whole at {}", path.display());
            }
            Some(path)
        }
    };
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("making the folder {}", parent.display()))?;
    }
    let Some(source) = source else {
        return std::fs::File::create_new(&dest)
            .and_then(|made| made.set_len(file.size_bytes))
            .with_context(|| format!("making {}", dest.display()));
    };
    share(&source, &dest)?;
    // The client fills in a piece the file shares with the one beside it, so it must
    // be able to write here even if your copy was locked.
    if let Ok(meta) = std::fs::metadata(&dest) {
        use std::os::unix::fs::PermissionsExt;
        let mut allowed = meta.permissions();
        if allowed.mode() & 0o200 == 0 {
            allowed.set_mode(allowed.mode() | 0o200);
            std::fs::set_permissions(&dest, allowed).ok();
        }
    }
    Ok(())
}

/// Put files in place on this machine's disks: each is tried, and each says how it went.
pub fn place(client_dir: &Path, folder: &str, files: &[Place]) -> Vec<Placed> {
    let all = |why: String| -> Vec<Placed> {
        let failed = |f: &Place| Placed {
            idx: f.idx,
            error: Some(why.clone()),
        };
        files.iter().map(failed).collect()
    };
    let asked = folder;
    let folder = Path::new(folder);
    if !folder.is_absolute() {
        return all(format!("{asked:?} is not a folder on this machine"));
    }
    let torrents = match scan::read_client(client_dir) {
        Ok((torrents, _)) => torrents,
        Err(e) => return all(format!("Transmission's records can't be read: {e:#}")),
    };
    let one = |f: &Place| Placed {
        idx: f.idx,
        error: place_one(folder, &torrents, f)
            .err()
            .map(|e| format!("{e:#}")),
    };
    files.iter().map(one).collect()
}

#[derive(Clone)]
pub struct Options {
    /// Where bbt answers.
    pub server: String,
    /// The torrent client's own folder, holding `Torrents` and `Resume`.
    pub client_dir: PathBuf,
}

/// Between tries when bbt isn't answering.
const RETRY: Duration = Duration::from_secs(5);

async fn ask(http: &reqwest::Client, server: &str) -> Result<Option<Job>> {
    let request = http
        .post(format!("{server}/api/agent/next"))
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body("{}");
    let mut answer: serde_json::Value =
        serde_json::from_slice(&scan::send(request, server).await?)?;
    Ok(serde_json::from_value(answer["job"].take())?)
}

async fn tell(http: &reqwest::Client, server: &str, outcome: &Outcome) -> Result<()> {
    let request = http
        .post(format!("{server}/api/agent/done"))
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(serde_json::to_vec(outcome)?);
    scan::send(request, server).await.map(drop)
}

/// How often the helper says it is still at a long job.
const BEAT: Duration = Duration::from_secs(1);

/// Read two files on a thread of its own, telling the server meanwhile how far it is.
async fn compare(
    http: &reqwest::Client,
    opts: &Options,
    tickets: &Arc<Mutex<Tickets>>,
    id: u64,
    (a, b): (Source, Source),
) -> Done {
    let server = opts.server.trim_end_matches('/');
    let read = Arc::new(AtomicU64::new(0));
    let (dir, held, seen) = (opts.client_dir.clone(), tickets.clone(), read.clone());
    let mut reading =
        tokio::task::spawn_blocking(move || copies::compare(&dir, &a, &b, &held, &seen));
    let compared = loop {
        tokio::select! {
            ended = &mut reading => break ended,
            () = tokio::time::sleep(BEAT) => {
                let bytes = read.load(Ordering::Relaxed);
                let request = http
                    .post(format!("{server}/api/agent/beat"))
                    .header(reqwest::header::CONTENT_TYPE, "application/json")
                    .body(serde_json::to_vec(&Beat { id, bytes }).unwrap_or_default());
                // A beat that is lost is made up for by the next.
                let _ = scan::send(request, server).await;
            }
        }
    };
    match compared {
        Ok(Ok(Compared::Same(ticket))) => Done::Same { ticket },
        Ok(Ok(Compared::Differ(at))) => Done::Differ { at },
        Ok(Err(fault)) => Done::Failed {
            error: format!("{:#}", fault.why),
            side: fault.side,
        },
        Err(e) => failed(anyhow::anyhow!("the helper broke off: {e}")),
    }
}

/// Copy a torrent on a thread of its own, telling the server meanwhile how far it is
/// and hearing from it whether to give up.
async fn carry(
    http: &reqwest::Client,
    opts: &Options,
    loads: &Arc<Mutex<Loads>>,
    id: u64,
    (hash, from, mount, to): (String, String, String, String),
) -> Done {
    let server = opts.server.trim_end_matches('/');
    let (done, stop) = (
        Arc::new(AtomicU64::new(0)),
        Arc::new(AtomicBool::new(false)),
    );
    let (dir, held, seen, halt) = (
        opts.client_dir.clone(),
        loads.clone(),
        done.clone(),
        stop.clone(),
    );
    println!("Moving torrent {hash} to {to}");
    let mut copying = tokio::task::spawn_blocking(move || -> Result<Done> {
        let load = relocate::look(&dir, &hash, &from, &mount, &to)?;
        if load.same_drive {
            return Ok(Done::SameDrive);
        }
        let watch = Watch {
            done: &seen,
            stop: &halt,
        };
        let ticket = relocate::copy(load, &held, &watch).map_err(|e| {
            if scan::on_drive(Path::new(&to), Path::new(&mount)) {
                return e;
            }
            eprintln!("{e:#}");
            anyhow::anyhow!("{mount} was disconnected while bbt was copying to it")
        })?;
        Ok(Done::Carried { ticket })
    });
    loop {
        tokio::select! {
            ended = &mut copying => return match ended {
                Ok(Ok(done)) => done,
                Ok(Err(e)) => failed(e),
                Err(e) => failed(anyhow::anyhow!("the helper broke off: {e}")),
            },
            () = tokio::time::sleep(BEAT) => {
                let bytes = done.load(Ordering::Relaxed);
                let request = http
                    .post(format!("{server}/api/agent/beat"))
                    .header(reqwest::header::CONTENT_TYPE, "application/json")
                    .body(serde_json::to_vec(&Beat { id, bytes }).unwrap_or_default());
                // A beat that is lost is made up for by the next.
                if let Ok(heard) = scan::send(request, server).await {
                    let heard = serde_json::from_slice::<serde_json::Value>(&heard);
                    if heard.is_ok_and(|v| v["stop"] == true) {
                        stop.store(true, Ordering::Relaxed);
                    }
                }
            }
        }
    }
}

/// Do quick disk work on a thread of its own.
async fn aside(work: impl FnOnce() -> Result<Done> + Send + 'static) -> Done {
    match tokio::task::spawn_blocking(work).await {
        Ok(Ok(done)) => done,
        Ok(Err(e)) => failed(e),
        Err(e) => failed(anyhow::anyhow!("the helper broke off: {e}")),
    }
}

fn failed(e: anyhow::Error) -> Done {
    Done::Failed {
        error: format!("{e:#}"),
        side: None,
    }
}

/// Do one job on this machine, saying on the terminal what was done.
async fn work(
    http: &reqwest::Client,
    opts: &Options,
    tickets: &Arc<Mutex<Tickets>>,
    loads: &Arc<Mutex<Loads>>,
    job: Job,
) -> Done {
    match job.work {
        Work::Place { folder, files } => {
            let (dir, at, asked) = (opts.client_dir.clone(), folder.clone(), files.clone());
            let placed = tokio::task::spawn_blocking(move || place(&dir, &at, &asked)).await;
            let placed = match placed {
                Ok(placed) => placed,
                Err(e) => return failed(anyhow::anyhow!("the helper broke off: {e}")),
            };
            for (asked, placed) in files.iter().zip(&placed) {
                let at = Path::new(&folder).join(&asked.dest);
                match (&placed.error, &asked.from) {
                    (None, Some(_)) => println!("Your copy now also serves {}", at.display()),
                    (None, None) => {}
                    (Some(why), Some(_)) => eprintln!("Not placed: {}: {why}", at.display()),
                    (Some(why), None) => eprintln!("Padding not made: {}: {why}", at.display()),
                }
            }
            Done::Placed { files: placed }
        }
        Work::Compare { a, b } => compare(http, opts, tickets, job.id, (a, b)).await,
        Work::Share { ticket, give } => {
            let held = tickets.clone();
            let shared = tokio::task::spawn_blocking(move || copies::share(&held, ticket, give));
            match shared.await {
                Ok(Ok((kept, given))) => {
                    println!(
                        "{} is now a second name for {}",
                        given.display(),
                        kept.display()
                    );
                    Done::Ok
                }
                Ok(Err(e)) => failed(e),
                Err(e) => failed(anyhow::anyhow!("the helper broke off: {e}")),
            }
        }
        Work::Remove {
            ticket,
            which,
            trash,
        } => {
            let held = tickets.clone();
            let removed =
                tokio::task::spawn_blocking(move || copies::remove(&held, ticket, which, trash));
            match removed.await {
                Ok(Ok((kept, gone))) => {
                    let how = if trash {
                        "Moved to the Trash"
                    } else {
                        "Deleted"
                    };
                    println!("{how}: {} (the same as {})", gone.display(), kept.display());
                    Done::Ok
                }
                Ok(Err(e)) => failed(e),
                Err(e) => failed(anyhow::anyhow!("the helper broke off: {e}")),
            }
        }
        Work::Carry {
            hash,
            from,
            mount,
            to,
        } => carry(http, opts, loads, job.id, (hash, from, mount, to)).await,
        Work::CarryIn { ticket } => {
            let held = loads.clone();
            aside(move || relocate::put_in(&held, ticket).map(|()| Done::Ok)).await
        }
        Work::CarryBack { ticket } => {
            let held = loads.clone();
            aside(move || relocate::take_back(&held, ticket).map(|()| Done::Ok)).await
        }
        Work::CarryOff { ticket, trash } => {
            let (held, dir) = (loads.clone(), opts.client_dir.clone());
            aside(move || {
                let gone = relocate::clear(&dir, &held, ticket, trash)?;
                Ok(if gone { Done::Ok } else { Done::NotYet })
            })
            .await
        }
        Work::Scan => {
            let scan = scan::Options {
                server: opts.server.trim_end_matches('/').to_string(),
                client_dir: opts.client_dir.clone(),
                dry_run: false,
            };
            match scan::run(&scan).await {
                Ok(()) => Done::Ok,
                Err(e) => failed(e),
            }
        }
    }
}

/// `bbt-server agent`: tell bbt what is on the disks, then wait for work from it
/// until stopped.
pub async fn run(opts: &Options) -> Result<()> {
    let server = opts.server.trim_end_matches('/');
    let http = reqwest::Client::builder()
        .no_proxy()
        .timeout(HOLD + Duration::from_secs(15))
        .build()?;
    // What bbt offers rests on the last scan, so it starts from a fresh one.
    let scan = scan::Options {
        server: server.to_string(),
        client_dir: opts.client_dir.clone(),
        dry_run: false,
    };
    if let Err(e) = scan::run(&scan).await {
        eprintln!("The scan didn't go through: {e:#}");
    }
    println!("Waiting for work from bbt at {server}. Ctrl-C stops it.");
    // Pairs of files this run of the helper read and found the same.
    let tickets = Arc::new(Mutex::new(Tickets::default()));
    // Torrents it copied, on their way to their new place.
    let loads = Arc::new(Mutex::new(Loads::default()));
    let mut reached = true;
    loop {
        let job = match ask(&http, server).await {
            Ok(job) => {
                if !reached {
                    println!("bbt is answering again.");
                    reached = true;
                }
                job
            }
            Err(e) => {
                if reached {
                    eprintln!("{e:#}. Trying again every few seconds.");
                    reached = false;
                }
                tokio::time::sleep(RETRY).await;
                continue;
            }
        };
        let Some(job) = job else { continue };
        let (http, opts) = (http.clone(), opts.clone());
        let (tickets, loads) = (tickets.clone(), loads.clone());
        // A torrent can take an hour to copy: other work goes on beside it.
        let long = matches!(job.work, Work::Carry { .. });
        let doing = async move { see_to(&http, &opts, &tickets, &loads, job).await };
        if long {
            tokio::spawn(doing);
        } else {
            doing.await;
        }
    }
}

/// Do one job and tell the server how it went.
async fn see_to(
    http: &reqwest::Client,
    opts: &Options,
    tickets: &Arc<Mutex<Tickets>>,
    loads: &Arc<Mutex<Loads>>,
    job: Job,
) {
    let id = job.id;
    let done = work(http, opts, tickets, loads, job).await;
    if let Done::Failed { error, .. } = &done {
        eprintln!("Not done: {error}");
    }
    let outcome = Outcome { id, done };
    let server = opts.server.trim_end_matches('/');
    let mut tries = 0;
    while let Err(e) = tell(http, server, &outcome).await {
        tries += 1;
        if tries == 3 {
            eprintln!("bbt never heard how that went: {e:#}");
            break;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metainfo::{self, testing::torrent};

    const WAIT: Duration = Duration::from_secs(5);

    fn job_file(idx: u32) -> Place {
        Place {
            idx,
            dest: format!("New/{idx}.bin"),
            size_bytes: 10,
            from: None,
        }
    }

    fn work(idx: u32) -> Work {
        Work::Place {
            folder: "/dl".into(),
            files: vec![job_file(idx)],
        }
    }

    #[tokio::test]
    async fn hands_a_job_to_the_helper_and_hears_back() {
        let board = std::sync::Arc::new(Board::default());
        assert!(!board.on());
        let helper = board.clone();
        let asked = tokio::spawn(async move {
            let job = helper.next(WAIT).await.unwrap();
            assert_eq!(job.work, work(4));
            let done = Done::Failed {
                error: "no".into(),
                side: None,
            };
            assert!(helper.done(Outcome { id: job.id, done }));
            // Nobody waits for a job twice, or for one that never was.
            assert!(!helper.done(Outcome {
                id: job.id,
                done: Done::Ok
            }));
            assert!(!helper.beat(&Beat {
                id: job.id,
                bytes: 1
            }));
        });
        let done = board.run(work(4), WAIT).await;
        assert_eq!(
            done.unwrap(),
            Done::Failed {
                error: "no".into(),
                side: None
            }
        );
        asked.await.unwrap();
        // It asked a moment ago, so it is taken to be there still.
        assert!(board.on());
    }

    #[tokio::test]
    async fn says_when_the_helper_is_away_or_silent() {
        let board = Board::default();
        let short = Duration::from_millis(30);
        // Nobody asks: the job is taken back off the board.
        let away = board.run(work(0), short).await;
        assert_eq!(away, Err(Missed::Away));
        assert_eq!(board.next(short).await, None);
        // Somebody takes it and says nothing.
        let (ran, taken) = tokio::join!(
            board.run(work(1), Duration::from_millis(200)),
            board.next(WAIT)
        );
        assert_eq!(taken.unwrap().work, work(1));
        assert_eq!(ran, Err(Missed::Silent));
        assert!(Missed::Away.to_string().contains("bbt-server agent"));
    }

    #[tokio::test]
    async fn waits_for_a_helper_that_says_it_is_still_at_it() {
        let board = std::sync::Arc::new(Board::default());
        let helper = board.clone();
        let read = Arc::new(AtomicU64::new(0));
        let wait = Duration::from_millis(100);
        // The job takes four times the wait, and the helper says so all along.
        tokio::spawn(async move {
            let job = helper.next(WAIT).await.unwrap();
            for bytes in 1..=8 {
                tokio::time::sleep(Duration::from_millis(50)).await;
                assert!(helper.beat(&Beat { id: job.id, bytes }));
            }
            let done = Done::Same { ticket: 7 };
            assert!(helper.done(Outcome { id: job.id, done }));
        });
        let asked = Work::Compare {
            a: Source {
                hash: "a".into(),
                idx: 0,
            },
            b: Source {
                hash: "b".into(),
                idx: 1,
            },
        };
        let done = board.run_watched(asked, wait, read.clone()).await;
        assert_eq!(done, Ok(Done::Same { ticket: 7 }));
        assert_eq!(read.load(Ordering::Relaxed), 8);
    }

    #[test]
    fn work_goes_over_the_wire_by_name() {
        let job = Job {
            id: 3,
            work: Work::Remove {
                ticket: 9,
                which: Side::B,
                trash: true,
            },
        };
        let sent = serde_json::to_value(&job).unwrap();
        assert_eq!(
            sent,
            serde_json::json!({ "id": 3,
                "work": { "kind": "remove", "ticket": 9, "which": "b", "trash": true } })
        );
        assert_eq!(serde_json::from_value::<Job>(sent).unwrap(), job);
        let said = serde_json::json!({ "id": 3, "done": { "kind": "failed", "error": "no" } });
        let outcome: Outcome = serde_json::from_value(said).unwrap();
        assert_eq!(
            outcome.done,
            Done::Failed {
                error: "no".into(),
                side: None
            }
        );
        let scan = serde_json::to_value(Work::Scan).unwrap();
        assert_eq!(scan, serde_json::json!({ "kind": "scan" }));
    }

    #[tokio::test]
    async fn is_on_while_the_helper_waits_for_work() {
        let board = std::sync::Arc::new(Board::default());
        let helper = board.clone();
        let asking = tokio::spawn(async move { helper.next(WAIT).await });
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(board.on());
        // The ask is dropped, as when the helper's connection goes: counted out again.
        asking.abort();
        let _ = asking.await;
        assert_eq!(board.inner.lock().unwrap().asking, 0);
    }

    /// A client's folder with one torrent, saved under `dl`, that it says it has all
    /// (or none) of. Returns the torrent's info-hash.
    fn client_with(dir: &Path, dl: &Path, files: &[(&[&str], u64)], have: &str) -> String {
        let bytes = torrent("Old", files, 0);
        let hash = metainfo::parse(&bytes).unwrap().info_hash;
        std::fs::create_dir_all(dir.join("Torrents")).unwrap();
        std::fs::create_dir_all(dir.join("Resume")).unwrap();
        std::fs::write(dir.join(format!("Torrents/{hash}.torrent")), bytes).unwrap();
        let dl = dl.to_str().unwrap();
        let record = format!(
            "d11:destination{}:{dl}8:progressd6:blocks{}:{have}ee",
            dl.len(),
            have.len()
        );
        std::fs::write(dir.join(format!("Resume/{hash}.resume")), record).unwrap();
        hash
    }

    fn sized(path: &Path, len: u64) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::File::create(path).unwrap().set_len(len).unwrap();
    }

    fn place_in(client: &Path, folder: &Path, files: &[Place]) -> Vec<Placed> {
        place(client, folder.to_str().unwrap(), files)
    }

    #[test]
    fn refuses_what_it_should_not_touch() {
        let tmp = tempfile::tempdir().unwrap();
        let (client, dl) = (tmp.path().join("client"), tmp.path().join("dl"));
        let files: [(&[&str], u64); 2] = [(&["a.mkv"], 300_000), (&["b.mkv"], 300_000)];
        let hash = client_with(&client, &dl, &files, "all");
        sized(&dl.join("Old/a.mkv"), 300_000);
        sized(&dl.join("Old/b.mkv"), 299_999);
        sized(&dl.join("New/taken.mkv"), 5);
        sized(&dl.join("New/half.mkv.part"), 5);
        let from = |idx| {
            Some(Source {
                hash: hash.clone(),
                idx,
            })
        };
        let ask = |dest: &str, size_bytes, from| Place {
            idx: 0,
            dest: dest.into(),
            size_bytes,
            from,
        };
        let asked = vec![
            ask("../out.mkv", 300_000, from(0)),
            ask("/abs.mkv", 300_000, from(0)),
            ask("", 300_000, from(0)),
            ask("New/taken.mkv", 300_000, from(0)),
            ask("New/half.mkv", 300_000, from(0)),
            // Shorter on disk than the torrent says, another size than asked for,
            // no such file, no such torrent.
            ask("New/b.mkv", 300_000, from(1)),
            ask("New/a.mkv", 300_001, from(0)),
            ask("New/c.mkv", 300_000, from(2)),
            ask(
                "New/d.mkv",
                300_000,
                Some(Source {
                    hash: "ff".repeat(20),
                    idx: 0,
                }),
            ),
            ask("New/pad", MAX_ZEROS + 1, None),
        ];
        let placed = place_in(&client, &dl, &asked);
        let why: Vec<&str> = placed
            .iter()
            .map(|p| p.error.as_deref().expect("refused"))
            .collect();
        assert!(why[0].contains("not a place inside") && why[1].contains("not a place inside"));
        assert!(why[2].contains("not a place inside"), "{why:?}");
        assert!(why[3].contains("already a file") && why[4].contains("half.mkv.part"));
        assert!(why[5].contains("not whole") && why[6].contains("not whole"));
        assert!(why[7].contains("no such file"), "{why:?}");
        assert!(why[8].contains("no longer has the torrent"), "{why:?}");
        assert!(why[9].contains("padding"), "{why:?}");
        // Nothing was made, and what was there is as it was.
        let made: Vec<_> = std::fs::read_dir(dl.join("New"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(made.len(), 2, "{made:?}");
        assert_eq!(
            std::fs::metadata(dl.join("New/taken.mkv")).unwrap().len(),
            5
        );
        // A folder that is not one, and a client whose records are not there.
        assert!(
            place(&client, "dl", &[ask("x", 1, None)])[0]
                .error
                .is_some()
        );
        let lost = place_in(&tmp.path().join("none"), &dl, &[ask("x", 1, None)]);
        assert!(lost[0].error.as_deref().unwrap().contains("records"));
    }

    #[test]
    fn leaves_a_file_the_client_has_not_finished() {
        let tmp = tempfile::tempdir().unwrap();
        let (client, dl) = (tmp.path().join("client"), tmp.path().join("dl"));
        let hash = client_with(&client, &dl, &[(&["a.mkv"], 300_000)], "none");
        sized(&dl.join("Old/a.mkv"), 300_000);
        let asked = vec![Place {
            idx: 0,
            dest: "New/a.mkv".into(),
            size_bytes: 300_000,
            from: Some(Source { hash, idx: 0 }),
        }];
        let placed = place_in(&client, &dl, &asked);
        assert_eq!(
            placed[0].error.as_deref(),
            Some("Transmission has not finished it")
        );
        assert!(!dl.join("New").exists());
    }

    #[test]
    fn makes_padding_of_zeros() {
        let tmp = tempfile::tempdir().unwrap();
        let (client, dl) = (tmp.path().join("client"), tmp.path().join("dl"));
        client_with(&client, &dl, &[(&["a.mkv"], 300_000)], "all");
        let asked = vec![Place {
            idx: 3,
            dest: "New/.pad/77".into(),
            size_bytes: 77,
            from: None,
        }];
        let placed = place_in(&client, &dl, &asked);
        assert_eq!(
            placed,
            [Placed {
                idx: 3,
                error: None
            }]
        );
        assert_eq!(std::fs::read(dl.join("New/.pad/77")).unwrap(), vec![0; 77]);
    }

    /// Needs a drive that can share space, as a Mac's own is.
    #[cfg(target_os = "macos")]
    #[test]
    fn shares_the_space_of_a_finished_file() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let (client, dl) = (tmp.path().join("client"), tmp.path().join("dl"));
        let hash = client_with(&client, &dl, &[(&["a.mkv"], 300_000)], "all");
        let old = dl.join("Old/a.mkv");
        let content: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        std::fs::create_dir_all(old.parent().unwrap()).unwrap();
        std::fs::write(&old, &content).unwrap();
        // Locked, as a file kept for good might be.
        std::fs::set_permissions(&old, std::fs::Permissions::from_mode(0o444)).unwrap();
        let asked = vec![Place {
            idx: 0,
            dest: "New/sub/a.mkv".into(),
            size_bytes: 300_000,
            from: Some(Source { hash, idx: 0 }),
        }];
        assert_eq!(place_in(&client, &dl, &asked)[0].error, None);
        let new = dl.join("New/sub/a.mkv");
        assert_eq!(std::fs::read(&new).unwrap(), content);
        // Writing to the new name leaves your copy as it was.
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_ne!(mode(&new) & 0o200, 0);
        std::fs::write(&new, b"other").unwrap();
        assert_eq!(std::fs::read(&old).unwrap(), content);
        assert_eq!(mode(&old), 0o444);
        // Asked again, it is there already and stays.
        let again = place_in(&client, &dl, &asked);
        assert!(
            again[0]
                .error
                .as_deref()
                .unwrap()
                .contains("already a file")
        );
        assert_eq!(std::fs::read(&new).unwrap(), b"other");
    }
}
