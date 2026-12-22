//! Moving torrents to another drive or folder: what can go, and seeing it through.
//!
//! One torrent after another, bbt has the helper copy it and read the copy back (see
//! `relocate`), tells the torrent client the new place, and has the original removed.
//! The client keeps seeding the original until the copy is ready. It could do the
//! moving itself, but it stands still while it copies, never reads the copy back, and
//! replaces what is in the way.
//!
//! The original goes only once the client has written the new place down, which can
//! take it six minutes. The next torrent does not wait for that.
//!
//! Between two folders of one drive nothing is copied: the client renames the files.

use crate::agent::{Done, Work};
use crate::api::AppState;
use crate::catalog::{Catalog, Held, State, Volume};
use crate::dedup::{ACT_WAIT, HELPER_GONE, READ_WAIT, sentence};
use crate::transmission::{Doing, Transmission};
use serde::Serialize;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Why a torrent can't be moved now, in a few words. `doings` is what the client says
/// of its torrents, when it was asked.
pub fn why(held: &Held, volumes: &[Volume], doings: Option<&[Doing]>) -> Option<String> {
    let doing = doings.map(|all| all.iter().find(|d| d.hash == held.hash));
    if !held.in_client || doing == Some(None) {
        return Some("Not in Transmission, so bbt can't tell which files are its own".into());
    }
    if held.files == 0 {
        return Some("No file chosen".into());
    }
    let Some(volume) = volumes.iter().find(|v| Some(v.id) == held.volume_id) else {
        return Some("Not placed yet".into());
    };
    if !volume.connected {
        return Some(format!("Connect {} to move it", volume.name));
    }
    if !held.complete {
        return Some("Unfinished".into());
    }
    if held.state != State::Found {
        return Some("Some files not found".into());
    }
    if volume.writable == Some(false) {
        return Some(format!("This Mac can only read {}", volume.name));
    }
    if doing.flatten().is_some_and(|d| d.checking()) {
        return Some("Transmission is checking its files".into());
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StepState {
    Waiting,
    /// The helper is copying it, or reading the copy back.
    Copying,
    /// Putting it in its place and telling the client.
    Switching,
    /// The client uses the new place. The original waits for it to write that down.
    Settling,
    Done,
    /// Left where it was, or what else is said in the note.
    Failed,
    /// Never started.
    Skipped,
}

/// One torrent to move.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Step {
    pub hash: String,
    pub name: String,
    pub size_bytes: u64,
    /// What moving it frees where it was: less than its size when it shares space.
    pub frees_bytes: u64,
    /// Its file or top folder now, as a full path.
    pub path: String,
    pub from_volume: i64,
    pub from_drive: String,
    pub same_drive: bool,
    pub state: StepState,
    /// What went wrong, as a sentence.
    pub note: Option<String>,
    /// The torrent moved, and its original could not be removed.
    pub original_left: bool,
}

/// Where a run moves its torrents.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Target {
    pub volume_id: i64,
    pub drive: String,
    pub mount: String,
    /// The full path of the folder the torrents go in.
    pub folder: String,
}

/// The folder a torrent is saved in: what holds its file or top folder.
fn saved_in(path: &str) -> &str {
    let parent = Path::new(path).parent().and_then(Path::to_str);
    parent.unwrap_or(path)
}

/// Turn what was asked for into steps. The error says what bbt can't do as things stand.
pub fn steps(
    catalog: &Catalog,
    doings: &[Doing],
    hashes: &[String],
    volume_id: i64,
    folder: &str,
) -> Result<(Target, Vec<Step>), String> {
    let volumes = &catalog.volumes;
    let Some(volume) = volumes.iter().find(|v| v.id == volume_id) else {
        return Err("bbt doesn't know that drive. Look again.".into());
    };
    if !volume.connected {
        return Err(format!("{} is not connected.", volume.name));
    }
    if volume.writable == Some(false) {
        return Err(format!("This Mac can only read {}.", volume.name));
    }
    let inside = folder.trim().trim_matches('/');
    let odd = |part: &str| part.is_empty() || part == "." || part == "..";
    if !folder.trim().starts_with('/') || inside.contains('\0') {
        return Err("Start the folder with /.".into());
    }
    // The top of a drive will do, but not of the startup disk.
    let top = inside.is_empty() && volume.mount != "/";
    if !top && inside.split('/').any(odd) {
        return Err("That is not a folder bbt can move to.".into());
    }
    let mount = volume.mount.trim_end_matches('/');
    let folder = if top {
        mount.to_string()
    } else {
        format!("{mount}/{inside}")
    };
    let mut steps: Vec<Step> = Vec::new();
    for hash in hashes {
        let Some(held) = catalog.held.iter().find(|h| h.hash == *hash) else {
            return Err("bbt doesn't know one of these torrents. Look again.".into());
        };
        if let Some(why) = why(held, volumes, Some(doings)) {
            return Err(format!("{}: {why}.", held.name));
        }
        let (Some(path), Some(from)) = (&held.path, held.volume_id) else {
            return Err(format!("{}: not placed yet.", held.name));
        };
        if saved_in(path) == folder || steps.iter().any(|s| s.hash == *hash) {
            continue;
        }
        let drive = volumes.iter().find(|v| v.id == from);
        steps.push(Step {
            hash: hash.clone(),
            name: held.name.clone(),
            size_bytes: held.size_bytes,
            frees_bytes: held.size_bytes.saturating_sub(held.shared_bytes),
            path: path.clone(),
            from_volume: from,
            from_drive: drive.map(|v| v.name.clone()).unwrap_or_default(),
            same_drive: from == volume_id,
            state: StepState::Waiting,
            note: None,
            original_left: false,
        });
    }
    if steps.is_empty() {
        return Err("Nothing to move: they are there already.".into());
    }
    let need: u64 = (steps.iter().filter(|s| !s.same_drive))
        .map(|s| s.size_bytes)
        .sum();
    if volume.free_bytes.is_some_and(|free| free < need) {
        return Err(format!("{} has not enough room for these.", volume.name));
    }
    let target = Target {
        volume_id,
        drive: volume.name.clone(),
        mount: volume.mount.clone(),
        folder,
    };
    Ok((target, steps))
}

/// A run through a list of torrents: the one in hand, or the last one.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Status {
    pub running: bool,
    /// Asked to stop after the torrent in hand.
    pub stopping: bool,
    /// Originals go to the Trash, not for good.
    pub trash: bool,
    pub to: Target,
    /// The step in hand. Past the last: the originals that still wait, then a look at
    /// the disks.
    pub at: usize,
    /// Bytes of the step in hand copied, plus bytes of the copy read back.
    pub read_bytes: u64,
    pub steps: Vec<Step>,
    pub started_at: i64,
    pub finished_at: Option<i64>,
}

/// The server's one run at a time.
#[derive(Default)]
pub struct Runs {
    status: Mutex<Option<Status>>,
    read: Arc<AtomicU64>,
    /// Give up the copy in hand.
    halt: Arc<AtomicBool>,
}

impl Runs {
    /// The run in hand, or the last one.
    pub fn status(&self) -> Option<Status> {
        let mut status = self.status.lock().expect("run lock").clone()?;
        if status.running {
            status.read_bytes = self.read.load(Ordering::Relaxed);
        }
        Some(status)
    }

    pub fn running(&self) -> bool {
        let status = self.status.lock().expect("run lock");
        status.as_ref().is_some_and(|s| s.running)
    }

    /// Start a run. False when one is in hand.
    pub fn begin(&self, to: Target, steps: Vec<Step>, trash: bool, now: i64) -> bool {
        let mut status = self.status.lock().expect("run lock");
        if status.as_ref().is_some_and(|s| s.running) {
            return false;
        }
        self.halt.store(false, Ordering::Relaxed);
        self.read.store(0, Ordering::Relaxed);
        *status = Some(Status {
            running: true,
            stopping: false,
            trash,
            to,
            at: 0,
            read_bytes: 0,
            steps,
            started_at: now,
            finished_at: None,
        });
        true
    }

    /// Stop after the torrent in hand, or `now`: give up its copy too. False when
    /// nothing runs.
    pub fn stop(&self, now: bool) -> bool {
        let mut status = self.status.lock().expect("run lock");
        match status.as_mut().filter(|s| s.running) {
            Some(run) => {
                run.stopping = true;
                if now {
                    self.halt.store(true, Ordering::Relaxed);
                }
                true
            }
            None => false,
        }
    }

    fn with<T>(&self, change: impl FnOnce(&mut Status) -> T) -> Option<T> {
        self.status.lock().expect("run lock").as_mut().map(change)
    }

    fn set(&self, at: usize, state: StepState, note: Option<String>) {
        self.with(|run| {
            run.steps[at].state = state;
            run.steps[at].note = note;
        });
    }
}

/// How long the client may take to write the new place down. It does so every six
/// minutes.
const NOTE_WAIT: Duration = if cfg!(test) {
    Duration::from_millis(300)
} else {
    Duration::from_secs(10 * 60)
};
/// How often the helper is asked to look whether it has.
const NOTE_EVERY: Duration = if cfg!(test) {
    Duration::from_millis(20)
} else {
    Duration::from_secs(15)
};

enum Ended {
    /// Moved, with nothing left to remove.
    Done,
    /// The client uses the copy: the original can go once that is written down.
    Settling(u64),
    Failed(String),
    /// The helper is not there: no use going on.
    Lost(String),
}

/// Tell the client where a torrent is now, and see that it took it. `Ok(false)`: it
/// still has it at the old place.
async fn tell(client: &Transmission, hash: &str, to: &str, rename: bool) -> Result<bool, String> {
    let told = client.relocate(hash, to, rename).await;
    let hashes = [hash.to_string()];
    let now = client.doings(&hashes).await.map_err(|e| e.to_string())?;
    let Some(now) = now.first() else {
        return Err("Transmission no longer has it.".into());
    };
    if now.folder.trim_end_matches('/') != to {
        if let Err(e) = told {
            eprintln!("moving {hash}: {e}");
        }
        return Ok(false);
    }
    Ok(true)
}

/// Move one torrent.
async fn one(s: &AppState, client: &Transmission, at: usize, step: &Step, to: &Target) -> Ended {
    let runs = &s.moves;
    if !s.agent.on() {
        return Ended::Lost(HELPER_GONE.into());
    }
    let from = match client.doings(std::slice::from_ref(&step.hash)).await {
        Ok(found) => match found.into_iter().next() {
            Some(doing) if doing.checking() => {
                return Ended::Failed("Transmission is checking its files.".into());
            }
            Some(doing) => doing.folder,
            None => return Ended::Failed("Transmission no longer has it.".into()),
        },
        Err(e) => return Ended::Failed(e.to_string()),
    };
    let work = Work::Carry {
        hash: step.hash.clone(),
        from,
        mount: to.mount.clone(),
        to: to.folder.clone(),
    };
    let copied = (s.agent)
        .run_stoppable(work, READ_WAIT, runs.read.clone(), runs.halt.clone())
        .await;
    let ticket = match copied {
        Ok(Done::Carried { ticket }) => Some(ticket),
        Ok(Done::SameDrive) => None,
        Ok(Done::Failed { error, .. }) => {
            return Ended::Failed(format!("{} The original is untouched.", sentence(&error)));
        }
        Ok(_) => return Ended::Failed("The helper gave an answer bbt can't read.".into()),
        Err(_) => return Ended::Lost(format!("{HELPER_GONE} The original is untouched.")),
    };
    runs.set(at, StepState::Switching, None);
    if let Some(ticket) = ticket {
        match s.agent.run(Work::CarryIn { ticket }, ACT_WAIT).await {
            Ok(Done::Ok) => {}
            Ok(Done::Failed { error, .. }) => {
                return Ended::Failed(format!("{} The original is untouched.", sentence(&error)));
            }
            _ => return Ended::Lost(format!("{HELPER_GONE} The original is untouched.")),
        }
    }
    match tell(client, &step.hash, &to.folder, ticket.is_none()).await {
        Ok(true) => {}
        Ok(false) => {
            let Some(ticket) = ticket else {
                return Ended::Failed(
                    "Transmission could not move it. Look at the torrent there.".into(),
                );
            };
            let back = s.agent.run(Work::CarryBack { ticket }, ACT_WAIT).await;
            let copy = if matches!(back, Ok(Done::Ok)) {
                "The original is untouched.".to_string()
            } else {
                format!(
                    "The original is untouched. The copy is still in {}.",
                    to.folder
                )
            };
            return Ended::Failed(format!("Transmission would not take the new place. {copy}"));
        }
        // It may or may not have heard. Whichever it uses, it finds its files.
        Err(e) if ticket.is_some() => {
            return Ended::Failed(format!(
                "{e} bbt can't tell which place it uses now, so both the original and the copy \
                 in {} are kept.",
                to.folder
            ));
        }
        Err(e) => return Ended::Failed(e),
    }
    let now = chrono::Utc::now().timestamp();
    let noted = (s.store.lock().await).note_moved(&step.hash, to.volume_id, &to.folder, now);
    if let Err(e) = noted {
        eprintln!("moving: couldn't note the new place: {e:#}");
    }
    let Some(ticket) = ticket else {
        return Ended::Done;
    };
    // Told once more to move there, the client has nothing to move, but lets go of the
    // files it holds open: until then a removed original would keep its room.
    if let Err(e) = client.relocate(&step.hash, &to.folder, true).await {
        eprintln!("moving {}: {e}", step.hash);
    }
    Ended::Settling(ticket)
}

/// An original that waits for the client to write the new place down.
struct Pending {
    at: usize,
    ticket: u64,
    until: tokio::time::Instant,
}

/// Have the originals removed that can go now. The rest stay in `pending`.
async fn settle(s: &AppState, pending: &mut Vec<Pending>, trash: bool) {
    for p in std::mem::take(pending) {
        let work = Work::CarryOff {
            ticket: p.ticket,
            trash,
        };
        let why = match s.agent.run(work, ACT_WAIT).await {
            Ok(Done::Ok) => {
                s.moves.set(p.at, StepState::Done, None);
                continue;
            }
            Ok(Done::NotYet) if tokio::time::Instant::now() < p.until => {
                pending.push(p);
                continue;
            }
            Ok(Done::NotYet) => "Transmission has not written down the new place.".to_string(),
            Ok(Done::Failed { error, .. }) => sentence(&error),
            _ => HELPER_GONE.to_string(),
        };
        s.moves.with(|run| {
            let step = &mut run.steps[p.at];
            step.state = StepState::Done;
            step.original_left = true;
            step.note = Some(format!("{why} The original is still at {}.", step.path));
        });
    }
}

/// Work through the run that was just begun, then have the helper look at the disks
/// again so the drives' free room is right.
pub async fn run(s: Arc<AppState>) {
    let runs = &s.moves;
    let Some((to, trash)) = runs.with(|run| (run.to.clone(), run.trash)) else {
        return;
    };
    let Some(client) = &s.transmission else {
        runs.with(|run| run.running = false);
        return;
    };
    let (mut changed, mut pending) = (false, Vec::new());
    loop {
        let next = runs.with(|run| {
            let at = (run.steps.iter()).position(|step| step.state == StepState::Waiting)?;
            if run.stopping {
                return None;
            }
            run.at = at;
            run.steps[at].state = StepState::Copying;
            Some((at, run.steps[at].clone()))
        });
        let Some(Some((at, step))) = next else { break };
        runs.read.store(0, Ordering::Relaxed);
        match one(&s, client, at, &step, &to).await {
            Ended::Done => {
                changed = true;
                runs.set(at, StepState::Done, None);
            }
            Ended::Settling(ticket) => {
                changed = true;
                runs.set(at, StepState::Settling, None);
                pending.push(Pending {
                    at,
                    ticket,
                    until: tokio::time::Instant::now() + NOTE_WAIT,
                });
            }
            Ended::Failed(why) => runs.set(at, StepState::Failed, Some(why)),
            Ended::Lost(why) => {
                runs.set(at, StepState::Failed, Some(why));
                break;
            }
        }
        settle(&s, &mut pending, trash).await;
    }
    runs.with(|run| {
        run.at = run.steps.len();
        let why = if run.stopping {
            "You stopped before this one."
        } else {
            HELPER_GONE
        };
        for step in &mut run.steps {
            if step.state == StepState::Waiting {
                step.state = StepState::Skipped;
                step.note = Some(why.into());
            }
        }
    });
    while !pending.is_empty() {
        tokio::time::sleep(NOTE_EVERY).await;
        settle(&s, &mut pending, trash).await;
    }
    if changed && s.agent.on() {
        // Whether it goes through or not: the next scan gets it.
        let _ = s.agent.run(Work::Scan, ACT_WAIT).await;
    }
    runs.with(|run| {
        run.running = false;
        run.finished_at = Some(chrono::Utc::now().timestamp());
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn drive(id: i64, name: &str, mount: &str, connected: bool, writable: bool) -> Volume {
        Volume {
            id,
            mount: mount.into(),
            name: name.into(),
            fs: None,
            writable: Some(writable),
            total_bytes: Some(1000),
            free_bytes: Some(250),
            connected,
            seen_at: None,
            torrents: 0,
            bytes: 0,
        }
    }

    fn held(hash: &str, volume_id: i64, path: &str) -> Held {
        Held {
            hash: hash.into(),
            name: format!("Torrent {hash}"),
            size_bytes: 100,
            shared_bytes: 0,
            files: 1,
            torrent_id: None,
            in_client: true,
            complete: true,
            volume_id: Some(volume_id),
            path: Some(path.into()),
            state: State::Found,
            added_at: None,
            checked_at: Some(1),
        }
    }

    fn catalog() -> Catalog {
        let mut shares = held("s", 1, "/dl/S");
        shares.shared_bytes = 40;
        let mut unfinished = held("u", 1, "/dl/U");
        unfinished.complete = false;
        Catalog {
            scanned_at: Some(1),
            volumes: vec![
                drive(1, "Mac", "/", true, true),
                drive(2, "Touch", "/Volumes/Touch", true, true),
                drive(3, "Seagate", "/Volumes/Seagate", true, false),
                drive(4, "Passport", "/Volumes/Passport", false, true),
            ],
            held: vec![
                held("a", 1, "/dl/A"),
                held("b", 1, "/dl/B"),
                held("t", 2, "/Volumes/Touch/txdl/T"),
                held("r", 3, "/Volumes/Seagate/R"),
                held("p", 4, "/Volumes/Passport/P"),
                shares,
                unfinished,
            ],
        }
    }

    fn doing(hash: &str) -> Doing {
        Doing {
            hash: hash.into(),
            folder: "/dl".into(),
            doing: "seeding",
            paused: false,
            uploaded: 0,
            wanted: vec![true],
        }
    }

    fn asked(hashes: &[&str], volume: i64, folder: &str) -> Result<(Target, Vec<Step>), String> {
        let doings: Vec<Doing> = ["a", "b", "t", "r", "p", "s", "u"].map(doing).into();
        let hashes: Vec<String> = hashes.iter().map(|h| h.to_string()).collect();
        steps(&catalog(), &doings, &hashes, volume, folder)
    }

    #[test]
    fn plans_what_was_asked_for() {
        let (to, steps) = asked(&["a", "t", "s", "a"], 2, "/txdl/").unwrap();
        assert_eq!(to.folder, "/Volumes/Touch/txdl");
        // `t` is there already, and `a` was named twice.
        let made: Vec<(&str, u64, bool)> = (steps.iter())
            .map(|s| (s.hash.as_str(), s.frees_bytes, s.same_drive))
            .collect();
        assert_eq!(made, [("a", 100, false), ("s", 60, false)]);
        assert_eq!(steps[0].from_drive, "Mac");
        assert_eq!(asked(&["a"], 2, "/").unwrap().0.folder, "/Volumes/Touch");
        let (to, steps) = asked(&["a"], 1, "/keep/films").unwrap();
        assert!(to.folder == "/keep/films" && steps[0].same_drive);
    }

    #[test]
    fn refuses_what_cannot_be_done() {
        for (hashes, volume, folder, says) in [
            (vec!["t"], 2, "/txdl", "there already"),
            (vec![], 2, "/txdl", "Nothing to move"),
            (vec!["a"], 3, "/x", "only read Seagate"),
            (vec!["a"], 4, "/x", "not connected"),
            (vec!["a"], 9, "/x", "doesn't know"),
            (vec!["zz"], 2, "/x", "doesn't know"),
            (vec!["a"], 2, "x", "Start the folder"),
            (vec!["a"], 2, "/x/../../y", "not a folder"),
            (vec!["a"], 2, "/x//y", "not a folder"),
            (vec!["a"], 1, "/", "not a folder"),
            (vec!["r"], 2, "/x", "only read Seagate"),
            (vec!["p"], 2, "/x", "Connect Passport"),
            (vec!["u"], 2, "/x", "Unfinished"),
            (vec!["a", "b", "s"], 2, "/x", "not enough room"),
        ] {
            let why = asked(&hashes, volume, folder).unwrap_err();
            assert!(why.contains(says), "{hashes:?} {folder}: {why}");
        }
        // The client was asked, and doesn't have it.
        let c = catalog();
        assert!(why(&c.held[0], &c.volumes, Some(&[])).is_some());
        assert!(why(&c.held[0], &c.volumes, None).is_none());
        let mut busy = doing("a");
        busy.doing = "checking its files";
        assert!(why(&c.held[0], &c.volumes, Some(&[busy])).is_some());
    }
}
