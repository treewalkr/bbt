//! Starting the helper (see `agent`) with a button.
//!
//! The server may run in a container, and can't start a program on the Mac that has the
//! disks. But the folder its database is in is on that Mac. So `bbt-server agent --install`
//! has launchd, the Mac's own starter of programs, watch a folder in there. To start the
//! helper the server leaves a file in it, and launchd runs the command that was written
//! down when it was set up. All the server can say is "start": not what, and not how.
//!
//! `helper/`, next to the database, holds:
//! - `ask/`: the folder launchd watches, and `ask/start` in it once the server has asked;
//! - `running`: there from the moment launchd took the request until the helper ends;
//! - `helper.log`: what the helper said, from its last start.

use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// How long the Mac may take to pick a request up. launchd waits 10 seconds before it
/// runs a thing again that has just ended.
pub const PICK_UP: Duration = Duration::from_secs(25);
/// Building the helper and its first scan take less than this. After that, `running` is
/// what a Mac that lost power left behind.
const LONGEST_START: Duration = Duration::from_secs(20 * 60);
const LABEL: &str = "bbt.helper";

/// The server's side: the folder it asks through.
pub struct Starter {
    dir: PathBuf,
}

impl Starter {
    pub fn beside(db_path: &str) -> Self {
        let beside = Path::new(db_path).parent().unwrap_or(Path::new("."));
        let starter = Self {
            dir: beside.join("helper"),
        };
        // Asked before the server stopped: nobody waits for it any more.
        starter.withdraw();
        starter
    }

    /// Whether the Mac was set up to start the helper when asked.
    pub fn ready(&self) -> bool {
        self.dir.join("ask").is_dir()
    }

    /// Asked, and not picked up yet.
    pub fn asked(&self) -> bool {
        self.dir.join("ask/start").exists()
    }

    /// Asked or picked up. The helper only takes work once it is built and has scanned.
    pub fn starting(&self) -> bool {
        self.asked()
            || std::fs::metadata(self.dir.join("running"))
                .and_then(|m| m.modified())
                .is_ok_and(|at| at.elapsed().is_ok_and(|age| age < LONGEST_START))
    }

    pub fn ask(&self) -> std::io::Result<()> {
        std::fs::write(self.dir.join("ask/start"), "")
    }

    pub fn withdraw(&self) {
        let _ = std::fs::remove_file(self.dir.join("ask/start"));
    }

    /// The last lines the helper wrote: why it stopped, if it did.
    pub fn last_words(&self) -> Option<String> {
        const LINES: usize = 3;
        let log = std::fs::read(self.dir.join("helper.log")).ok()?;
        let end = &log[log.len().saturating_sub(4096)..];
        let end = String::from_utf8_lossy(end);
        let lines: Vec<&str> = (end.lines().map(str::trim))
            .filter(|line| !line.is_empty())
            .collect();
        let said = lines[lines.len().saturating_sub(LINES)..].join(" ");
        (!said.is_empty()).then_some(said)
    }
}

/// What launchd runs, as `sh -c SCRIPT bbt-helper FOLDER COMMAND...`. The watched folder is
/// emptied first, or launchd would run it again and again; a file in it that is not a
/// request (Finder leaves its own) starts nothing. Stopped by launchd, it stops at once
/// and the command with it.
const SCRIPT: &str = r#"d=$1; shift
asked=; [ -e "$d/ask/start" ] && asked=1 && : > "$d/running"
find "$d/ask" -mindepth 1 -delete
[ -n "$asked" ] || exit 0
trap 'rm -f "$d/running"' EXIT
trap 'exit 143' HUP INT TERM
"$@" > "$d/helper.log" 2>&1 &
wait $!"#;

fn escaped(text: &str) -> String {
    (text.replace('&', "&amp;"))
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// launchd's description of the helper: run `command` in `folder` when `helper/ask` holds
/// something. It is not started at login.
fn plist(folder: &Path, helper: &Path, command: &[String]) -> String {
    let item = |text: &str| format!("    <string>{}</string>\n", escaped(text));
    let helper = helper.display().to_string();
    let run: String = ["/bin/sh", "-c", SCRIPT, "bbt-helper", &helper]
        .into_iter()
        .chain(command.iter().map(String::as_str))
        .map(item)
        .collect();
    let watched = item(&format!("{helper}/ask"));
    let folder = escaped(&folder.display().to_string());
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{LABEL}</string>
  <key>ProgramArguments</key>
  <array>
{run}  </array>
  <key>WorkingDirectory</key>
  <string>{folder}</string>
  <key>QueueDirectories</key>
  <array>
{watched}  </array>
  <key>ProcessType</key>
  <string>Interactive</string>
</dict>
</plist>
"#
    )
}

/// `bbt-server agent --install`.
pub struct Setup {
    /// Where bbt answers.
    pub server: String,
    /// The torrent client's own folder, when it is not in the usual place.
    pub client_dir: Option<PathBuf>,
    /// The folder bbt's database is in, when it can't be found.
    pub data: Option<PathBuf>,
}

const COMMAND: &str = "cargo run --release -p bbt-server -- agent";

/// Where bbt's database can be: named, or `data` as with Docker, or where `BBT_DB` says.
fn data_folders(named: Option<&Path>) -> Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    let db = std::env::var("BBT_DB").unwrap_or_else(|_| "bbt.db".into());
    let own = Path::new(&db)
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let tried = match named {
        Some(dir) => vec![dir],
        None => vec![Path::new("data"), own],
    };
    for dir in tried {
        if let Ok(dir) = dir.canonicalize()
            && dir.is_dir()
            && !found.contains(&dir)
        {
            found.push(dir);
        }
    }
    if found.is_empty() {
        bail!("can't find the folder bbt's database is in: name it with --data");
    }
    Ok(found)
}

fn agent_file() -> Result<PathBuf> {
    let home = std::env::var_os("HOME").context("HOME is not set")?;
    Ok(Path::new(&home).join(format!("Library/LaunchAgents/{LABEL}.plist")))
}

fn launchctl(args: &[&str]) -> Result<()> {
    let out = std::process::Command::new("/bin/launchctl")
        .args(args)
        .output()
        .context("running launchctl")?;
    if !out.status.success() {
        bail!("launchctl: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

fn domain() -> String {
    // SAFETY: getuid has no preconditions and can't fail.
    format!("gui/{}", unsafe { libc::getuid() })
}

/// Whether the server at `server` can now ask for the helper.
async fn seen_by(http: &reqwest::Client, server: &str) -> Result<bool> {
    let answer = (http.get(format!("{server}/api/agent")).send().await)
        .with_context(|| format!("bbt isn't answering at {server}: start it first"))?;
    if answer.status() == reqwest::StatusCode::NOT_FOUND {
        bail!("the bbt at {server} is older than this command: update it first");
    }
    let said: serde_json::Value = serde_json::from_slice(&answer.bytes().await?)?;
    Ok(said["can_start"] == true)
}

fn forget(data: &Path) {
    let _ = std::fs::remove_dir_all(data.join("helper"));
}

/// Set this Mac up so that bbt's pages can start the helper. Starts nothing itself.
pub async fn install(setup: &Setup) -> Result<()> {
    if !cfg!(target_os = "macos") {
        bail!("starting the helper with a button is only built for a Mac");
    }
    let here = std::env::current_dir()?;
    if !here.join("crates/server/Cargo.toml").is_file() {
        bail!("run this in bbt's folder: the helper is started from there");
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    let cargo = std::env::split_paths(&path)
        .map(|dir| dir.join("cargo"))
        .find(|file| file.is_file())
        .context("can't find cargo")?;

    let server = setup.server.trim_end_matches('/');
    let http = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()?;
    seen_by(&http, server).await?;
    let _ = launchctl(&["bootout", &format!("{}/{LABEL}", domain())]);

    // The server says which folder is its own: it sees what is put there. From none, so
    // that a folder from an earlier time is not taken for this one.
    let folders = data_folders(setup.data.as_deref())?;
    folders.iter().for_each(|dir| forget(dir));
    let mut helper = None;
    'folders: for data in &folders {
        let dir = data.join("helper");
        std::fs::create_dir_all(dir.join("ask"))
            .with_context(|| format!("making {}", dir.display()))?;
        let until = Instant::now() + Duration::from_secs(4);
        while Instant::now() < until {
            if seen_by(&http, server).await? {
                helper = Some(dir);
                break 'folders;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        forget(data);
    }
    let helper = helper.with_context(|| {
        format!(
            "the bbt at {server} keeps its database somewhere else: name the folder with --data"
        )
    })?;

    let mut command: Vec<String> = vec![cargo.display().to_string()];
    command.extend(COMMAND.split(' ').skip(1).map(str::to_string));
    command.insert(2, "--quiet".into());
    command.extend(["--server".into(), server.into()]);
    if let Some(dir) = &setup.client_dir {
        let dir = dir.canonicalize().context("--client-dir")?;
        command.extend(["--client-dir".into(), dir.display().to_string()]);
    }
    let file = agent_file()?;
    let done = async {
        std::fs::create_dir_all(file.parent().context("no folder for launchd")?)?;
        std::fs::write(&file, plist(&here, &helper, &command))
            .with_context(|| format!("writing {}", file.display()))?;
        let load = ["bootstrap", &domain(), &file.display().to_string()];
        // One that was just taken out can still be on its way.
        for _ in 0..10 {
            if launchctl(&load).is_ok() {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        launchctl(&load)
    };
    if let Err(e) = done.await {
        let _ = std::fs::remove_file(&file);
        let _ = std::fs::remove_dir_all(&helper);
        return Err(e);
    }
    println!(
        "Done: the buttons on bbt's pages now start its helper on this Mac.\n\
         Nothing was started, and your disks were not looked at.\n\
         macOS keeps this in {}.\n\
         To take it back: {COMMAND} --uninstall",
        file.display()
    );
    Ok(())
}

/// Take back [`install`]. A helper that was started with a button stops.
pub fn uninstall(data: Option<&Path>) -> Result<()> {
    let file = agent_file()?;
    let was = file.is_file();
    let _ = launchctl(&["bootout", &format!("{}/{LABEL}", domain())]);
    if was {
        std::fs::remove_file(&file).with_context(|| format!("removing {}", file.display()))?;
    }
    for dir in data_folders(data).unwrap_or_default() {
        forget(&dir);
    }
    println!(
        "{}",
        if was {
            "Done: bbt's pages can't start its helper any more."
        } else {
            "It was not set up."
        }
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn starter(dir: &Path) -> Starter {
        Starter::beside(dir.join("bbt.db").to_str().unwrap())
    }

    #[test]
    fn a_request_is_left_only_where_it_was_set_up() {
        let dir = tempfile::tempdir().unwrap();
        let s = starter(dir.path());
        assert!(!s.ready() && !s.starting());
        assert!(s.ask().is_err());

        std::fs::create_dir_all(dir.path().join("helper/ask")).unwrap();
        assert!(s.ready() && !s.starting());
        s.ask().unwrap();
        assert!(s.asked() && s.starting());
        // A server that starts again does not go on asking.
        assert!(!starter(dir.path()).asked());
        assert_eq!(s.last_words(), None);
    }

    #[test]
    fn what_a_lost_mac_left_behind_is_not_a_helper_starting() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("helper/ask")).unwrap();
        let running = std::fs::File::create(dir.path().join("helper/running")).unwrap();
        let s = starter(dir.path());
        assert!(s.starting());
        let long_ago = std::time::SystemTime::now() - LONGEST_START;
        running.set_modified(long_ago).unwrap();
        assert!(!s.starting());
    }

    /// Run what launchd would run, with `command` in place of the helper.
    fn launched(dir: &Path, command: &[&str]) -> std::process::ExitStatus {
        std::process::Command::new("/bin/sh")
            .args(["-c", SCRIPT, "bbt-helper"])
            .arg(dir.join("helper"))
            .args(command)
            .status()
            .unwrap()
    }

    #[test]
    fn the_request_is_taken_and_the_helper_runs_once() {
        let dir = tempfile::tempdir().unwrap();
        let (ask, ran) = (dir.path().join("helper/ask"), dir.path().join("ran"));
        std::fs::create_dir_all(&ask).unwrap();
        let s = starter(dir.path());
        let ran_arg = ran.to_str().unwrap();
        // It sees itself running, and the watched folder already empty.
        let command = [
            "/bin/sh",
            "-c",
            r#"[ -e "$0/running" ] && [ -z "$(ls -A "$0/ask")" ] && echo x >> "$1"
               printf 'one\n\ntwo\nthree\n  Error: no such folder\n' >&2; exit 3"#,
            dir.path().join("helper").to_str().unwrap(),
            ran_arg,
        ]
        .map(str::to_string);
        let command: Vec<&str> = command.iter().map(String::as_str).collect();

        s.ask().unwrap();
        assert_eq!(launched(dir.path(), &command).code(), Some(3));
        assert_eq!(std::fs::read_to_string(&ran).unwrap(), "x\n");
        assert!(!s.starting());
        assert_eq!(
            s.last_words().unwrap(),
            "two three Error: no such folder",
            "the last lines, without the empty ones"
        );

        // A file that is not a request is cleared away and starts nothing.
        std::fs::write(ask.join(".DS_Store"), "").unwrap();
        assert!(launched(dir.path(), &command).success());
        assert_eq!(std::fs::read_to_string(&ran).unwrap(), "x\n");
        assert_eq!(std::fs::read_dir(&ask).unwrap().count(), 0);
    }

    #[test]
    fn launchd_is_told_what_to_run_and_what_to_watch() {
        let command = ["/x/cargo", "run", "--server", "http://localhost:1"].map(str::to_string);
        let text = plist(
            Path::new("/a & b/bbt"),
            Path::new("/a & b/bbt/data/helper"),
            &command,
        );
        assert!(text.contains("<string>/a &amp; b/bbt/data/helper/ask</string>"));
        assert!(text.contains("<key>WorkingDirectory</key>\n  <string>/a &amp; b/bbt</string>"));
        assert!(text.contains("<string>/x/cargo</string>\n    <string>run</string>"));
        assert!(!text.contains("RunAtLoad") && !text.contains("KeepAlive"));
        // Every & and < of the script is written as launchd reads it back.
        assert!(text.contains("&amp;&amp; asked=1") && !text.contains("&& asked"));
    }
}
