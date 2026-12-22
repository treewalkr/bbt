//! Files held twice: what can be done about each, and doing it.
//!
//! The catalog says which big files more than one torrent holds (see `catalog`).
//! Here bbt works out what it may do with each group as things stand, and, when you
//! say so, does it one pair after another:
//!
//! - on a drive that can share one file's space between two names, the copies are
//!   made to share it, and every torrent keeps seeding;
//! - elsewhere one copy stays and the rest are removed, to the Trash unless you say
//!   for good. The torrent that loses its file is told to stop asking for it, or, if
//!   it held nothing else, to go. bbt keeps its .torrent file either way.
//!
//! Nothing is touched before the helper has read both copies start to end and found
//! every byte the same (see `copies`). The helper does the disk work; the server
//! talks to the torrent client and keeps the catalog right.

use crate::agent::{Done, Side, Source, Work};
use crate::api::AppState;
use crate::catalog::{DupFile, Duplicates, Volume};
use crate::transmission::{Doing, Transmission};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// One copy of a file held twice.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Copy {
    pub hash: String,
    pub idx: u32,
    pub torrent: String,
    /// Its path inside the torrent.
    pub path: String,
    /// Where it is on disk, going by where the torrent was last seen.
    pub at: Option<String>,
    pub volume_id: Option<i64>,
    pub drive: Option<String>,
    /// A second name for another of these files: it takes no room of its own.
    pub shared: bool,
    /// The torrent's other files that you chose.
    pub others: u32,
    /// What the client is doing with its torrent. `None` when the client didn't say.
    pub doing: Option<&'static str>,
    pub uploaded: Option<u64>,
}

/// Copies of one file, and what bbt may do with them now.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Group {
    pub size_bytes: u64,
    /// The torrents' own checksums agree. Otherwise only the size is known to match.
    pub proved: bool,
    pub files: Vec<Copy>,
    /// The copies can be made to share one file's room.
    pub share: bool,
    /// The copies, by their place in `files`, that may be the one that stays while
    /// the others are removed.
    pub keep: Vec<usize>,
    /// Why nothing can be done now.
    pub why: Option<String>,
}

fn list_and(names: &[&str]) -> String {
    match names {
        [] => String::new(),
        [one] => (*one).to_string(),
        [most @ .., last] => format!("{} and {last}", most.join(", ")),
    }
}

/// What can be done with each group of copies. `doings` is what the client says of
/// their torrents now, when it was asked.
pub fn plan(dups: &Duplicates, volumes: &[Volume], doings: Option<&[Doing]>) -> Vec<Group> {
    let volume = |f: &DupFile| volumes.iter().find(|v| Some(v.id) == f.volume_id);
    let doing = |f: &DupFile| doings.and_then(|all| all.iter().find(|d| d.hash == f.hash));
    let one = |g: &crate::catalog::DupGroup| {
        let files: Vec<Copy> = (g.files.iter())
            .map(|f| Copy {
                hash: f.hash.clone(),
                idx: f.idx,
                torrent: f.torrent.clone(),
                path: f.path.clone(),
                at: f.at.clone(),
                volume_id: f.volume_id,
                drive: volume(f).map(|v| v.name.clone()),
                shared: f.shared,
                others: f.others,
                doing: doing(f).map(|d| d.doing),
                uploaded: doing(f).map(|d| d.uploaded),
            })
            .collect();
        let own: Vec<(usize, &DupFile)> =
            (g.files.iter().enumerate().filter(|(_, f)| !f.shared)).collect();
        let (mut share, mut keep, mut why) = (false, Vec::new(), None);
        // The helper finds each file through the client's own record of its torrent.
        let dropped = |f: &DupFile| !f.in_client || (doings.is_some() && doing(f).is_none());
        let away: Vec<&str> = {
            let mut names: Vec<&str> = (own.iter())
                .filter(|(_, f)| !volume(f).is_some_and(|v| v.connected))
                .map(|(_, f)| volume(f).map_or("its drive", |v| v.name.as_str()))
                .collect();
            names.sort_unstable();
            names.dedup();
            names
        };
        if let Some((_, f)) = own.iter().find(|(_, f)| dropped(f)) {
            why = Some(format!(
                "Transmission no longer has {}, so bbt can't tell which file on disk is its own.",
                f.torrent
            ));
        } else if !away.is_empty() {
            why = Some(format!(
                "Connect {} and look at the disks again. bbt reads every copy before it touches one.",
                list_and(&away)
            ));
        } else {
            let first = volume(own[0].1);
            let one_drive = own.iter().all(|(_, f)| f.volume_id == own[0].1.volume_id);
            let shares = |v: &Volume| v.fs.as_deref().is_some_and(|fs| fs.contains("APFS"));
            share = one_drive && first.is_some_and(shares);
            let locked = |f: &DupFile| volume(f).is_some_and(|v| v.writable == Some(false));
            if share {
                // Nothing is removed, so there is nothing more to ask.
            } else if own.len() < g.files.len() {
                // Removing a file that another is a second name of frees nothing.
                why = Some(
                    "One of these already shares its room with another, so removing a copy \
                     would free nothing."
                        .into(),
                );
            } else {
                keep = (own.iter())
                    .filter(|(i, _)| own.iter().all(|(j, f)| i == j || !locked(f)))
                    .map(|(i, _)| *i)
                    .collect();
                if keep.is_empty() {
                    let mut names: Vec<&str> = (own.iter())
                        .filter(|(_, f)| locked(f))
                        .filter_map(|(_, f)| volume(f).map(|v| v.name.as_str()))
                        .collect();
                    names.dedup();
                    why = Some(format!(
                        "This Mac can only read {}, not write to it, so bbt can't remove anything there.",
                        list_and(&names)
                    ));
                }
            }
        }
        Group {
            size_bytes: g.size_bytes,
            proved: g.proved,
            files,
            share,
            keep,
            why,
        }
    };
    dups.groups.iter().map(one).collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Share,
    Remove,
}

/// What to do with one group: the copy that stays, and what becomes of the others.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Item {
    pub keep: Source,
    pub action: Action,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StepState {
    Waiting,
    /// The helper is reading the two files.
    Comparing,
    /// They are the same: sharing, or removing.
    Acting,
    Done,
    /// The two files differ: nothing was touched.
    Differ,
    /// Nothing was touched, or what was is said in the note.
    Failed,
    /// Never started.
    Skipped,
}

/// One copy to share with, or remove in favour of, the copy that stays.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Step {
    pub keep: Source,
    pub other: Source,
    pub action: Action,
    pub size_bytes: u64,
    /// The other copy's path inside its torrent, where it is, and its torrent.
    pub name: String,
    pub at: Option<String>,
    pub torrent: String,
    pub keep_torrent: String,
    /// The drive the other copy is on.
    pub volume_id: Option<i64>,
    pub drive: Option<String>,
    pub state: StepState,
    /// What went wrong, as a sentence.
    pub note: Option<String>,
    /// Where the two files first differ.
    pub differ_at: Option<u64>,
    /// The other copy's torrent held nothing else, and the client forgot it.
    pub gone: bool,
}

/// Turn what was asked for into steps, one per copy that does not stay. The error
/// names what bbt can't do as things stand.
pub fn steps(groups: &[Group], items: &[Item]) -> Result<Vec<Step>, String> {
    let mut steps = Vec::new();
    let mut taken: HashSet<usize> = HashSet::new();
    for item in items {
        let is = |c: &Copy| c.hash == item.keep.hash && c.idx == item.keep.idx;
        let found = (groups.iter().enumerate())
            .find_map(|(n, g)| Some((n, g, g.files.iter().position(is)?)));
        let Some((n, group, at)) = found else {
            return Err("One of these files is no longer held twice. Look again.".into());
        };
        let kept = &group.files[at];
        let allowed = match item.action {
            Action::Share => group.share && !kept.shared,
            Action::Remove => group.keep.contains(&at),
        };
        if !allowed || !taken.insert(n) {
            return Err(format!(
                "bbt can no longer do that with {}. Look again.",
                kept.path
            ));
        }
        for other in (group.files.iter()).filter(|c| !c.shared && !is(c)) {
            steps.push(Step {
                keep: item.keep.clone(),
                other: Source {
                    hash: other.hash.clone(),
                    idx: other.idx,
                },
                action: item.action,
                size_bytes: group.size_bytes,
                name: other.path.clone(),
                at: other.at.clone(),
                torrent: other.torrent.clone(),
                keep_torrent: kept.torrent.clone(),
                volume_id: other.volume_id,
                drive: other.drive.clone(),
                state: StepState::Waiting,
                note: None,
                differ_at: None,
                gone: false,
            });
        }
    }
    if steps.is_empty() {
        return Err("Nothing was chosen.".into());
    }
    Ok(steps)
}

/// A run through a list of steps: the one in hand, or the last one.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Status {
    pub running: bool,
    /// Asked to stop after the step in hand.
    pub stopping: bool,
    /// Removed copies go to the Trash, not for good.
    pub trash: bool,
    /// The step in hand. Past the last: looking at the disks again.
    pub at: usize,
    /// How far the helper has read into the files of the step in hand.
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

    /// Start a run. False when one is in hand.
    pub fn begin(&self, steps: Vec<Step>, trash: bool, now: i64) -> bool {
        let mut status = self.status.lock().expect("run lock");
        if status.as_ref().is_some_and(|s| s.running) {
            return false;
        }
        *status = Some(Status {
            running: true,
            trash,
            steps,
            started_at: now,
            ..Default::default()
        });
        true
    }

    /// Stop after the step in hand. False when nothing runs.
    pub fn stop(&self) -> bool {
        let mut status = self.status.lock().expect("run lock");
        match status.as_mut().filter(|s| s.running) {
            Some(run) => {
                run.stopping = true;
                true
            }
            None => false,
        }
    }

    fn with<T>(&self, change: impl FnOnce(&mut Status) -> T) -> Option<T> {
        self.status.lock().expect("run lock").as_mut().map(change)
    }
}

/// How long bbt waits for the helper to say it is still reading.
pub(crate) const READ_WAIT: Duration = if cfg!(test) {
    Duration::from_millis(400)
} else {
    Duration::from_secs(90)
};
/// How long it waits for the helper to share or remove a file, or to look at the disks.
pub(crate) const ACT_WAIT: Duration = if cfg!(test) {
    Duration::from_millis(400)
} else {
    Duration::from_secs(180)
};

pub(crate) const HELPER_GONE: &str = "bbt's helper stopped answering.";

/// A reason as a sentence of its own.
pub(crate) fn sentence(why: &str) -> String {
    let why = why.trim().trim_end_matches('.');
    let mut letters = why.chars();
    match letters.next() {
        Some(first) => format!("{}{}.", first.to_uppercase(), letters.as_str()),
        None => String::new(),
    }
}

/// How a step ended.
struct Ended {
    state: StepState,
    note: Option<String>,
    differ_at: Option<u64>,
    gone: bool,
    /// The helper is not there: no use going on.
    lost: bool,
}

impl Ended {
    fn done(gone: bool) -> Self {
        Self {
            state: StepState::Done,
            note: None,
            differ_at: None,
            gone,
            lost: false,
        }
    }

    fn failed(note: impl Into<String>) -> Self {
        Self {
            state: StepState::Failed,
            note: Some(note.into()),
            differ_at: None,
            gone: false,
            lost: false,
        }
    }

    fn lost() -> Self {
        Self {
            lost: true,
            ..Self::failed(HELPER_GONE)
        }
    }
}

/// Tell the client the other copy's file is going, then have the helper remove it.
/// If the file then can't be removed, the client is put back as it was.
async fn remove(
    s: &AppState,
    client: &Transmission,
    step: &Step,
    ticket: u64,
    trash: bool,
) -> Ended {
    let other = &step.other;
    let doing = match client.doings(std::slice::from_ref(&other.hash)).await {
        Ok(mut found) => found.pop(),
        Err(e) => return Ended::failed(e.to_string()),
    };
    let Some(doing) = doing else {
        return Ended::failed(format!("Transmission no longer has {}.", step.torrent));
    };
    let pads = match s.store.lock().await.pads(&other.hash) {
        Ok(pads) => pads,
        Err(e) => return Ended::failed(sentence(&format!("{e:#}"))),
    };
    // What the torrent would still hold: files asked for, bar this one and padding.
    let holds = |i: usize| doing.wanted[i] && i as u32 != other.idx && !pads.contains(&(i as u32));
    let gone = !(0..doing.wanted.len()).any(holds);
    let told = if gone {
        client.forget(&other.hash).await
    } else {
        client.set_wanted(&other.hash, other.idx, false).await
    };
    if let Err(e) = told {
        return Ended::failed(e.to_string());
    }
    let work = Work::Remove {
        ticket,
        which: Side::B,
        trash,
    };
    let (why, lost) = match s.agent.run(work, ACT_WAIT).await {
        Ok(Done::Ok) => {
            let now = chrono::Utc::now().timestamp();
            let noted = (s.store.lock().await).note_removed((&other.hash, other.idx), gone, now);
            if let Err(e) = noted {
                eprintln!("held twice: couldn't note the removed file: {e:#}");
            }
            return Ended::done(gone);
        }
        Ok(Done::Failed { error, .. }) => (sentence(&error), false),
        Ok(_) => (
            "The helper gave an answer bbt can't read.".to_string(),
            false,
        ),
        Err(_) => (HELPER_GONE.to_string(), true),
    };
    // The file is still there, so the client gets its torrent back as it was.
    let back = if gone {
        let file = s.torrents_dir.join(format!("{}.torrent", other.hash));
        let unwanted: Vec<u32> = (0..doing.wanted.len())
            .filter(|i| !doing.wanted[*i])
            .map(|i| i as u32)
            .collect();
        match tokio::fs::read(&file).await {
            Ok(bytes) => (client.add_back(&bytes, &unwanted, &doing.folder).await)
                .map(|()| "Transmission has the torrent again, held back."),
            Err(_) => Err(crate::transmission::Error::Unreadable),
        }
    } else {
        (client.set_wanted(&other.hash, other.idx, true).await)
            .map(|()| "Transmission asks for the file again, as before.")
    };
    let after = match back {
        Ok(said) => said.to_string(),
        Err(e) if gone => format!(
            "Transmission had already forgotten {}, and bbt could not give it back: {e} \
             Its .torrent file is kept by bbt.",
            step.torrent
        ),
        Err(e) => format!(
            "Transmission had already been told to stop asking for it, and bbt could not undo that: {e}"
        ),
    };
    Ended {
        lost,
        ..Ended::failed(format!("{why} The copy is still on disk. {after}"))
    }
}

/// Do one step: have the two files read, and if they are the same, act.
async fn one(s: &AppState, client: &Transmission, runs: &Runs, at: usize, step: &Step) -> Ended {
    if !s.agent.on() {
        return Ended::lost();
    }
    let trash = runs.with(|run| run.trash).unwrap_or(true);
    let work = Work::Compare {
        a: step.keep.clone(),
        b: step.other.clone(),
    };
    let ticket = match (s.agent.run_watched(work, READ_WAIT, runs.read.clone())).await {
        Ok(Done::Same { ticket }) => ticket,
        Ok(Done::Differ { at }) => {
            let now = chrono::Utc::now().timestamp();
            let (a, b) = (&step.keep, &step.other);
            let noted = (s.store.lock().await).note_unlike((&a.hash, a.idx), (&b.hash, b.idx), now);
            if let Err(e) = noted {
                eprintln!("held twice: couldn't note the two files that differ: {e:#}");
            }
            return Ended {
                state: StepState::Differ,
                differ_at: Some(at),
                ..Ended::done(false)
            };
        }
        Ok(Done::Failed { error, side }) => {
            let about = match side {
                Some(Side::A) => format!("{}: {error}", step.keep_torrent),
                Some(Side::B) => format!("{}: {error}", step.torrent),
                None => error,
            };
            return Ended::failed(sentence(&about));
        }
        Ok(_) => return Ended::failed("The helper gave an answer bbt can't read."),
        Err(_) => return Ended::lost(),
    };
    runs.with(|run| run.steps[at].state = StepState::Acting);
    match step.action {
        Action::Remove => remove(s, client, step, ticket, trash).await,
        Action::Share => {
            let work = Work::Share {
                ticket,
                give: Side::B,
            };
            match s.agent.run(work, ACT_WAIT).await {
                Ok(Done::Ok) => {
                    let now = chrono::Utc::now().timestamp();
                    let (a, b) = (&step.keep, &step.other);
                    let noted =
                        (s.store.lock().await).note_shared(&b.hash, b.idx, (&a.hash, a.idx), now);
                    if let Err(e) = noted {
                        eprintln!("held twice: couldn't note the shared file: {e:#}");
                    }
                    Ended::done(false)
                }
                Ok(Done::Failed { error, .. }) => Ended::failed(sentence(&error)),
                Ok(_) => Ended::failed("The helper gave an answer bbt can't read."),
                Err(_) => Ended::lost(),
            }
        }
    }
}

/// Work through the run that was just begun, one step after another, then have the
/// helper look at the disks again so the drives' free room is right.
pub async fn run(s: Arc<AppState>) {
    let runs = &s.dedup;
    let Some(client) = &s.transmission else {
        runs.with(|run| run.running = false);
        return;
    };
    let mut changed = false;
    loop {
        let next = runs.with(|run| {
            let at = (run.steps.iter()).position(|step| step.state == StepState::Waiting)?;
            if run.stopping {
                return None;
            }
            run.at = at;
            run.steps[at].state = StepState::Comparing;
            Some((at, run.steps[at].clone()))
        });
        let Some(Some((at, step))) = next else { break };
        runs.read.store(0, Ordering::Relaxed);
        let ended = one(&s, client, runs, at, &step).await;
        changed |= ended.state == StepState::Done;
        let lost = ended.lost;
        runs.with(|run| {
            let step = &mut run.steps[at];
            step.state = ended.state;
            step.note = ended.note;
            step.differ_at = ended.differ_at;
            step.gone = ended.gone;
        });
        if lost {
            break;
        }
    }
    runs.with(|run| {
        run.at = run.steps.len();
        let why = if run.stopping {
            "You stopped it before this one."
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
    if changed && s.agent.on() {
        // Whether it goes through or not: the next scan gets it.
        let _ = s.agent.run(Work::Scan, ACT_WAIT).await;
    }
    runs.with(|run| {
        run.running = false;
        run.finished_at = Some(chrono::Utc::now().timestamp());
    });
}

/// Files bbt removed whose torrents the client keeps, each with when the client was
/// first heard to say "not wanted" of it without a break since.
pub type Steady = std::collections::HashMap<(String, u32), i64>;

/// How often bbt asks the client whether it still leaves out what bbt removed.
const WATCH_EVERY: Duration = Duration::from_secs(60);
/// The client writes a change to its records within some six minutes. One that has
/// said "not wanted" for this long without a break has written it down.
const NOTED_AFTER: i64 = 15 * 60;

/// Watch over the files bbt removed from torrents the client keeps.
///
/// The client writes "not wanted" down some minutes after it is told. Killed before
/// that, it comes back wanting the file, and would download it again. So each minute
/// it is asked, and told once more if it has forgotten. A file it has left out for a
/// quarter of an hour without a break is in its records, and is let go; so is one a
/// scan finds there. Until then, asking for the file again in the client is undone.
pub async fn watch(s: Arc<AppState>) {
    let mut steady = Steady::new();
    loop {
        tokio::time::sleep(WATCH_EVERY).await;
        keep_unwanted(&s, chrono::Utc::now().timestamp(), &mut steady).await;
    }
}

/// One turn of [`watch`]. Nothing here fails: it is tried again at the next turn.
pub(crate) async fn keep_unwanted(s: &AppState, now: i64, steady: &mut Steady) {
    let files = match s.store.lock().await.removed_unnoted() {
        Ok(files) => files,
        Err(e) => return eprintln!("removed files: {e:#}"),
    };
    steady.retain(|file, _| files.contains(file));
    let Some(client) = s.transmission.as_ref().filter(|_| !files.is_empty()) else {
        return;
    };
    let mut hashes: Vec<String> = files.iter().map(|f| f.0.clone()).collect();
    hashes.dedup();
    let doings = match client.doings(&hashes).await {
        Ok(doings) => doings,
        Err(_) => {
            // Not answering: when it is back, the count starts anew.
            return steady.clear();
        }
    };
    for file in files {
        let (hash, idx) = (&file.0, file.1);
        let torrent = doings.iter().find(|d| d.hash == *hash);
        match torrent.and_then(|d| d.wanted.get(idx as usize)) {
            Some(true) => {
                steady.remove(&file);
                match client.set_wanted(hash, idx, false).await {
                    Ok(()) => eprintln!(
                        "{hash}: the client wanted file {idx} again, which bbt removed. Told it not to."
                    ),
                    Err(e) => {
                        eprintln!("{hash}: couldn't tell the client to leave file {idx}: {e}")
                    }
                }
            }
            Some(false) if now - *steady.entry(file.clone()).or_insert(now) >= NOTED_AFTER => {
                match s.store.lock().await.removed_noted((hash, idx)) {
                    Ok(()) => drop(steady.remove(&file)),
                    Err(e) => eprintln!("removed files: {e:#}"),
                }
            }
            Some(false) => {}
            // The client doesn't have the torrent now: the next scan says so.
            None => drop(steady.remove(&file)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::DupGroup;

    fn drive(id: i64, name: &str, fs: &str, connected: bool, writable: bool) -> Volume {
        Volume {
            id,
            mount: format!("/Volumes/{name}"),
            name: name.into(),
            fs: Some(fs.into()),
            writable: Some(writable),
            total_bytes: None,
            free_bytes: None,
            connected,
            seen_at: None,
            torrents: 0,
            bytes: 0,
        }
    }

    fn file(hash: &str, volume_id: i64) -> DupFile {
        DupFile {
            hash: hash.into(),
            idx: 0,
            torrent: format!("Torrent {hash}"),
            path: format!("{hash}.mkv"),
            at: None,
            volume_id: Some(volume_id),
            in_client: true,
            others: 0,
            shared: false,
        }
    }

    fn dups(groups: Vec<Vec<DupFile>>) -> Duplicates {
        let groups: Vec<DupGroup> = (groups.into_iter())
            .map(|files| DupGroup {
                size_bytes: 100,
                proved: false,
                files,
            })
            .collect();
        Duplicates {
            min_size: 1,
            group_count: groups.len() as u32,
            extra_bytes: 0,
            proved_bytes: 0,
            groups,
        }
    }

    fn drives() -> Vec<Volume> {
        vec![
            drive(1, "Mac", "APFS", true, true),
            drive(2, "Touch", "ExFAT", true, true),
            drive(3, "Seagate", "NTFS", true, false),
            drive(4, "Passport", "ExFAT", false, true),
        ]
    }

    #[test]
    fn says_what_can_be_done_with_each_group() {
        let d = dups(vec![
            vec![file("a", 1), file("b", 1)],
            vec![file("c", 2), file("d", 2)],
            vec![file("e", 1), file("f", 2)],
            vec![file("g", 1), file("h", 3)],
            vec![file("i", 3), file("j", 3)],
            vec![file("k", 2), file("l", 4)],
        ]);
        let groups = plan(&d, &drives(), None);
        let can = |n: usize| (groups[n].share, groups[n].keep.clone());
        // On the drive that can share: share. Elsewhere: either may stay.
        assert_eq!(can(0), (true, vec![]));
        assert_eq!(can(1), (false, vec![0, 1]));
        assert_eq!(can(2), (false, vec![0, 1]));
        // A copy on a drive that can only be read can stay, and can't go.
        assert_eq!(can(3), (false, vec![1]));
        assert_eq!(can(4), (false, vec![]));
        assert!(
            groups[4]
                .why
                .as_deref()
                .unwrap()
                .contains("only read Seagate")
        );
        // A drive that is away: nothing, and it says which.
        assert_eq!(can(5), (false, vec![]));
        assert!(
            groups[5]
                .why
                .as_deref()
                .unwrap()
                .contains("Connect Passport")
        );
        assert!(groups[..4].iter().all(|g| g.why.is_none()));
        assert_eq!(groups[0].files[0].drive.as_deref(), Some("Mac"));
    }

    #[test]
    fn leaves_alone_what_the_client_dropped_or_what_shares_already() {
        let mut gone = file("b", 2);
        gone.in_client = false;
        let mut second_name = file("e", 2);
        second_name.shared = true;
        let mut clone_on_mac = file("h", 1);
        clone_on_mac.shared = true;
        let d = dups(vec![
            vec![file("a", 2), gone],
            vec![file("c", 2), file("d", 2), second_name],
            vec![file("f", 1), file("g", 1), clone_on_mac],
            vec![file("x", 2), file("y", 2)],
        ]);
        // The client was asked, and has every torrent but `y`.
        let has = |hash: &str| Doing {
            hash: hash.into(),
            folder: "/dl".into(),
            doing: "seeding",
            paused: false,
            uploaded: 7,
            wanted: vec![true],
        };
        let doings: Vec<Doing> = ["a", "c", "d", "e", "f", "g", "h", "x"].map(has).into();
        let groups = plan(&d, &drives(), Some(&doings));
        assert!(
            groups[0]
                .why
                .as_deref()
                .unwrap()
                .contains("no longer has Torrent b")
        );
        assert!(groups[1].why.as_deref().unwrap().contains("free nothing"));
        assert!(groups[1].keep.is_empty());
        // Where space can be shared, the copy that doesn't share yet still can.
        assert!(groups[2].share && groups[2].why.is_none());
        assert!(
            groups[3]
                .why
                .as_deref()
                .unwrap()
                .contains("no longer has Torrent y")
        );
        assert_eq!(groups[2].files[0].doing, Some("seeding"));
        assert_eq!(groups[2].files[0].uploaded, Some(7));
    }

    #[test]
    fn turns_choices_into_steps() {
        let d = dups(vec![
            vec![file("a", 1), file("b", 1), file("b2", 1)],
            vec![file("c", 2), file("d", 2)],
            vec![file("i", 3), file("j", 3)],
        ]);
        let groups = plan(&d, &drives(), None);
        let item = |hash: &str, action| Item {
            keep: Source {
                hash: hash.into(),
                idx: 0,
            },
            action,
        };
        let made = steps(
            &groups,
            &[item("a", Action::Share), item("d", Action::Remove)],
        )
        .unwrap();
        let pairs: Vec<(&str, &str, Action)> = (made.iter())
            .map(|s| (s.keep.hash.as_str(), s.other.hash.as_str(), s.action))
            .collect();
        assert_eq!(
            pairs,
            [
                ("a", "b", Action::Share),
                ("a", "b2", Action::Share),
                ("d", "c", Action::Remove)
            ]
        );
        assert_eq!(made[2].drive.as_deref(), Some("Touch"));
        assert!(made.iter().all(|s| s.state == StepState::Waiting));
        // Not what the group allows, a file that is in no group, one group twice, nothing.
        for asked in [
            vec![item("a", Action::Remove)],
            vec![item("c", Action::Share)],
            vec![item("i", Action::Remove)],
            vec![item("zz", Action::Remove)],
            vec![item("c", Action::Remove), item("d", Action::Remove)],
            vec![],
        ] {
            assert!(steps(&groups, &asked).is_err(), "{asked:?}");
        }
    }

    #[test]
    fn one_run_at_a_time() {
        let runs = Runs::default();
        assert!(runs.status().is_none() && !runs.stop());
        assert!(runs.begin(vec![], true, 5));
        assert!(!runs.begin(vec![], true, 6));
        runs.read.store(77, Ordering::Relaxed);
        let status = runs.status().unwrap();
        assert!(status.running && status.trash && !status.stopping);
        assert_eq!((status.started_at, status.read_bytes), (5, 77));
        assert!(runs.stop() && runs.status().unwrap().stopping);
        runs.with(|run| run.running = false);
        assert!(!runs.stop() && runs.begin(vec![], false, 7));
    }

    #[test]
    fn makes_a_reason_a_sentence() {
        assert_eq!(sentence("it is not whole at /x."), "It is not whole at /x.");
        assert_eq!(sentence("One: no such file"), "One: no such file.");
    }
}
