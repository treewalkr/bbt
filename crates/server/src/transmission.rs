//! The torrent client's remote control (Transmission's RPC). bbt uses it to hand over
//! a torrent with some of its files left out, which a watch folder can't do, to ask
//! whether the client has a torrent and how much room is left where it saves, and to
//! have it check files put in place for it (see `agent`).

use reqwest::header::{CONTENT_TYPE, HOST};
use serde::Serialize;
use serde_json::{Value, json};
use std::sync::Mutex;
use std::time::Duration;

/// Sent back by the client on the first call, and wanted on every call after.
const SESSION: &str = "X-Transmission-Session-Id";

/// Where the client answers, from `TRANSMISSION_RPC_URL`, and who to say bbt is,
/// from `TRANSMISSION_RPC_USERNAME` and `TRANSMISSION_RPC_PASSWORD`.
#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    pub url: String,
    pub login: Option<(String, String)>,
}

impl Settings {
    /// `None` when the address is not set, or set to `off`.
    pub fn from_env() -> Option<Self> {
        let var = |key: &str| std::env::var(key).ok().filter(|v| !v.trim().is_empty());
        let url = var("TRANSMISSION_RPC_URL")?.trim().to_string();
        if url.eq_ignore_ascii_case("off") {
            return None;
        }
        let login = var("TRANSMISSION_RPC_USERNAME")
            .map(|user| (user, var("TRANSMISSION_RPC_PASSWORD").unwrap_or_default()));
        Some(Self { url, login })
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("Transmission isn't answering. Is it open, with remote access turned on?")]
    Unreachable,
    #[error("Transmission said no: {0}.")]
    Refused(String),
    #[error("Transmission sent an answer bbt can't read.")]
    Unreadable,
}

pub type Result<T> = std::result::Result<T, Error>;

/// What the client did with a torrent handed to it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Added {
    pub name: String,
    /// It had the torrent already, and changed nothing.
    pub duplicate: bool,
}

/// A torrent the client has.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Has {
    pub name: String,
    pub folder: String,
    /// What it is doing with it, in a word or two.
    pub doing: &'static str,
    /// How much of what it was asked for it has, 0 to 100.
    pub percent: u32,
    pub added_at: Option<i64>,
}

/// A torrent's files as the client keeps them.
#[derive(Debug, Clone, PartialEq)]
pub struct Layout {
    /// The folder the torrent is saved in.
    pub folder: String,
    /// The client is checking the torrent's files, or about to.
    pub checking: bool,
    /// In the torrent's order.
    pub files: Vec<FileState>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FileState {
    /// Its path under the folder, as the client names it. The client changes names
    /// that some disks can't hold, so this is not always the torrent's own.
    pub name: String,
    pub size_bytes: u64,
    /// How much of it the client has checked and found good.
    pub have_bytes: u64,
}

/// What the client is doing with a torrent it has.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Doing {
    pub hash: String,
    /// The folder the torrent is saved in.
    pub folder: String,
    /// In a word or two.
    pub doing: &'static str,
    /// Stopped: neither downloading nor seeding, nor waiting to.
    pub paused: bool,
    /// Bytes it has sent to others, ever.
    pub uploaded: u64,
    /// For each file, in the torrent's order, whether it is asked for.
    pub wanted: Vec<bool>,
}

impl Doing {
    pub fn checking(&self) -> bool {
        self.doing == CHECKING
    }
}

const CHECKING: &str = "checking its files";

/// The folder new torrents are saved in, and the room left there.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Room {
    pub folder: String,
    pub free_bytes: u64,
}

pub struct Transmission {
    url: reqwest::Url,
    /// The host name to give, when it is not the one in the address.
    host: Option<String>,
    login: Option<(String, String)>,
    http: reqwest::Client,
    session: Mutex<Option<String>>,
}

/// The client turns away a request that names a host it doesn't know, unless that
/// host is an address or `localhost`. From inside a container, `host.docker.internal`
/// is this computer: bbt connects there and gives the name the client expects.
fn host_for(url: &reqwest::Url) -> Option<String> {
    (url.host_str() == Some("host.docker.internal"))
        .then(|| format!("localhost:{}", url.port_or_known_default().unwrap_or(80)))
}

pub(crate) fn base64(data: &[u8]) -> String {
    const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let byte = |i: usize| u32::from(chunk.get(i).copied().unwrap_or(0));
        let n = byte(0) << 16 | byte(1) << 8 | byte(2);
        for i in 0..4 {
            out.push(if i <= chunk.len() {
                ABC[(n >> (18 - 6 * i) & 63) as usize] as char
            } else {
                '='
            });
        }
    }
    out
}

/// The client's number for what a torrent is doing.
fn doing(status: u64) -> &'static str {
    match status {
        0 => "paused",
        1 | 2 => CHECKING,
        3 => "waiting to download",
        4 => "downloading",
        5 => "waiting to seed",
        6 => "seeding",
        _ => "there",
    }
}

impl Transmission {
    pub fn new(settings: &Settings) -> anyhow::Result<Self> {
        let url = reqwest::Url::parse(&settings.url)?;
        Ok(Self {
            host: host_for(&url),
            url,
            login: settings.login.clone(),
            // It is on this computer or beside it: no proxy, and no long waits.
            http: reqwest::Client::builder()
                .no_proxy()
                .connect_timeout(Duration::from_secs(3))
                .timeout(Duration::from_secs(20))
                .build()?,
            session: Mutex::new(None),
        })
    }

    /// The client named in the environment, if one is.
    pub fn from_env() -> Option<Self> {
        let settings = Settings::from_env()?;
        match Self::new(&settings) {
            Ok(client) => Some(client),
            Err(e) => {
                eprintln!("TRANSMISSION_RPC_URL is not an address bbt can use: {e}");
                None
            }
        }
    }

    async fn call(&self, method: &str, arguments: Value) -> Result<Value> {
        let body = serde_json::to_vec(&json!({ "method": method, "arguments": arguments }))
            .map_err(|_| Error::Unreadable)?;
        // The first call of a session is turned away with the session's id.
        for _ in 0..2 {
            let mut request = self
                .http
                .post(self.url.clone())
                .header(CONTENT_TYPE, "application/json")
                .body(body.clone());
            if let Some(host) = &self.host {
                request = request.header(HOST, host);
            }
            if let Some((user, password)) = &self.login {
                request = request.basic_auth(user, Some(password));
            }
            let session = self.session.lock().expect("session lock").clone();
            if let Some(id) = session {
                request = request.header(SESSION, id);
            }
            let response = request.send().await.map_err(|_| Error::Unreachable)?;
            let status = response.status().as_u16();
            if status == 409 {
                let id = response
                    .headers()
                    .get(SESSION)
                    .and_then(|v| v.to_str().ok());
                *self.session.lock().expect("session lock") = id.map(str::to_string);
                continue;
            }
            match status {
                200..=299 => {}
                401 => {
                    return Err(Error::Refused(
                        "it wants a user name and password (TRANSMISSION_RPC_USERNAME and \
                         TRANSMISSION_RPC_PASSWORD in .env)"
                            .into(),
                    ));
                }
                403 => {
                    return Err(Error::Refused(
                        "bbt's address is not among those its remote access allows".into(),
                    ));
                }
                other => return Err(Error::Refused(format!("it answered {other}"))),
            }
            let bytes = response.bytes().await.map_err(|_| Error::Unreachable)?;
            let mut answer: Value =
                serde_json::from_slice(&bytes).map_err(|_| Error::Unreadable)?;
            return match answer["result"].as_str() {
                Some("success") => Ok(answer["arguments"].take()),
                Some(why) => Err(Error::Refused(why.to_string())),
                None => Err(Error::Unreadable),
            };
        }
        Err(Error::Unreadable)
    }

    /// Hand over a .torrent file, with the files at `unwanted` (their places in the
    /// torrent) left out. `paused` holds it back; otherwise whether it starts at once
    /// is the client's own setting.
    pub async fn add(&self, torrent: &[u8], unwanted: &[u32], paused: bool) -> Result<Added> {
        let mut arguments = json!({ "metainfo": base64(torrent) });
        if !unwanted.is_empty() {
            arguments["files-unwanted"] = json!(unwanted);
        }
        if paused {
            arguments["paused"] = json!(true);
        }
        let answer = self.call("torrent-add", arguments).await?;
        let (torrent, duplicate) = match (&answer["torrent-added"], &answer["torrent-duplicate"]) {
            (added, _) if added.is_object() => (added, false),
            (_, had) if had.is_object() => (had, true),
            _ => return Err(Error::Unreadable),
        };
        Ok(Added {
            name: torrent["name"].as_str().unwrap_or_default().to_string(),
            duplicate,
        })
    }

    /// The torrent with this info-hash, if the client has it.
    pub async fn find(&self, hash: &str) -> Result<Option<Has>> {
        let fields = ["name", "downloadDir", "status", "percentDone", "addedDate"];
        let arguments = json!({ "ids": [hash], "fields": fields });
        let answer = self.call("torrent-get", arguments).await?;
        let Some(t) = answer["torrents"]
            .as_array()
            .ok_or(Error::Unreadable)?
            .first()
        else {
            return Ok(None);
        };
        Ok(Some(Has {
            name: t["name"].as_str().unwrap_or_default().to_string(),
            folder: t["downloadDir"].as_str().unwrap_or_default().to_string(),
            doing: doing(t["status"].as_u64().unwrap_or(u64::MAX)),
            percent: (t["percentDone"].as_f64().unwrap_or(0.0) * 100.0).clamp(0.0, 100.0) as u32,
            added_at: t["addedDate"].as_i64().filter(|at| *at > 0),
        }))
    }

    /// Where the client keeps each file of the torrent with this info-hash, and how
    /// much of each it has.
    pub async fn layout(&self, hash: &str) -> Result<Option<Layout>> {
        let arguments = json!({ "ids": [hash], "fields": ["downloadDir", "status", "files"] });
        let answer = self.call("torrent-get", arguments).await?;
        let Some(t) = answer["torrents"]
            .as_array()
            .ok_or(Error::Unreadable)?
            .first()
        else {
            return Ok(None);
        };
        let file = |f: &Value| {
            Some(FileState {
                name: f["name"].as_str()?.to_string(),
                size_bytes: f["length"].as_u64()?,
                have_bytes: f["bytesCompleted"].as_u64()?,
            })
        };
        let files = t["files"].as_array().ok_or(Error::Unreadable)?;
        Ok(Some(Layout {
            folder: t["downloadDir"]
                .as_str()
                .ok_or(Error::Unreadable)?
                .to_string(),
            checking: matches!(t["status"].as_u64(), Some(1 | 2)),
            files: files
                .iter()
                .map(file)
                .collect::<Option<_>>()
                .ok_or(Error::Unreadable)?,
        }))
    }

    /// Have the client check the torrent's files on disk against its checksums.
    pub async fn verify(&self, hash: &str) -> Result<()> {
        self.call("torrent-verify", json!({ "ids": [hash] }))
            .await
            .map(drop)
    }

    /// Start a torrent that was held back. One being checked starts when that is done.
    pub async fn start(&self, hash: &str) -> Result<()> {
        self.call("torrent-start", json!({ "ids": [hash] }))
            .await
            .map(drop)
    }

    /// What the client is doing with each of these torrents. One it doesn't have is
    /// left out.
    pub async fn doings(&self, hashes: &[String]) -> Result<Vec<Doing>> {
        if hashes.is_empty() {
            return Ok(Vec::new());
        }
        let fields = [
            "hashString",
            "downloadDir",
            "status",
            "uploadedEver",
            "wanted",
        ];
        let arguments = json!({ "ids": hashes, "fields": fields });
        let answer = self.call("torrent-get", arguments).await?;
        let one = |t: &Value| {
            let status = t["status"].as_u64()?;
            let wanted = t["wanted"].as_array()?;
            Some(Doing {
                hash: t["hashString"].as_str()?.to_string(),
                folder: t["downloadDir"].as_str()?.to_string(),
                doing: doing(status),
                paused: status == 0,
                uploaded: t["uploadedEver"].as_u64().unwrap_or(0),
                // A number in old versions of the client, true or false in new ones.
                wanted: (wanted.iter())
                    .map(|w| w.as_bool().unwrap_or(w.as_u64() == Some(1)))
                    .collect(),
            })
        };
        let torrents = answer["torrents"].as_array().ok_or(Error::Unreadable)?;
        (torrents.iter().map(one).collect::<Option<_>>()).ok_or(Error::Unreadable)
    }

    /// Ask for file `idx` of a torrent, or stop asking for it. What is on disk stays.
    pub async fn set_wanted(&self, hash: &str, idx: u32, wanted: bool) -> Result<()> {
        let key = if wanted {
            "files-wanted"
        } else {
            "files-unwanted"
        };
        self.call("torrent-set", json!({ "ids": [hash], key: [idx] }))
            .await
            .map(drop)
    }

    /// Tell the client a torrent is saved in `folder` now. `rename`: have it move the
    /// files there itself. bbt asks that only within one drive, or when they are there.
    pub async fn relocate(&self, hash: &str, folder: &str, rename: bool) -> Result<()> {
        let arguments = json!({ "ids": [hash], "location": folder, "move": rename });
        self.call("torrent-set-location", arguments).await.map(drop)
    }

    /// Have the client forget a torrent. What is on disk stays.
    pub async fn forget(&self, hash: &str) -> Result<()> {
        let arguments = json!({ "ids": [hash], "delete-local-data": false });
        self.call("torrent-remove", arguments).await.map(drop)
    }

    /// Give back a torrent the client was told to forget: held back, saved in
    /// `folder`, with the files at `unwanted` left out.
    pub async fn add_back(&self, torrent: &[u8], unwanted: &[u32], folder: &str) -> Result<()> {
        let mut arguments =
            json!({ "metainfo": base64(torrent), "paused": true, "download-dir": folder });
        if !unwanted.is_empty() {
            arguments["files-unwanted"] = json!(unwanted);
        }
        self.call("torrent-add", arguments).await.map(drop)
    }

    /// Whether the client starts a torrent as soon as it is added: its own setting.
    pub async fn starts_added(&self) -> Result<bool> {
        let session = self
            .call("session-get", json!({ "fields": ["start-added-torrents"] }))
            .await?;
        session["start-added-torrents"]
            .as_bool()
            .ok_or(Error::Unreadable)
    }

    /// Where new torrents are saved, and the room left there.
    pub async fn room(&self) -> Result<Room> {
        let session = self
            .call("session-get", json!({ "fields": ["download-dir"] }))
            .await?;
        let folder = session["download-dir"].as_str().ok_or(Error::Unreadable)?;
        let space = self.call("free-space", json!({ "path": folder })).await?;
        Ok(Room {
            folder: folder.to_string(),
            free_bytes: space["size-bytes"].as_u64().ok_or(Error::Unreadable)?,
        })
    }
}

#[cfg(test)]
pub(crate) mod testing {
    //! A stand-in for the client, answering on a port of this computer.

    use super::*;
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::IntoResponse;
    use axum::routing::post;
    use std::sync::Arc;

    #[derive(Default)]
    pub struct Fake {
        /// Every call it took, as sent.
        pub calls: Mutex<Vec<Value>>,
        /// Info-hashes it says it already has.
        pub has: Mutex<Vec<String>>,
        /// Turn every call away, as a client asking for a password would.
        pub locked: std::sync::atomic::AtomicBool,
        /// A torrent was handed over: it has that one from then on.
        pub added: std::sync::atomic::AtomicBool,
        /// The files of every torrent it has, as `torrent-get` gives them.
        pub files: Mutex<Vec<Value>>,
        /// Its own setting: start a torrent as soon as it is added.
        pub starts: std::sync::atomic::AtomicBool,
        /// Whether each file of every torrent it has is asked for. Empty: one file, asked for.
        pub wanted: Mutex<Vec<bool>>,
        /// Where it was told each torrent is; the rest are in `/dl`.
        pub places: Mutex<std::collections::HashMap<String, String>>,
        /// Turn away calls of this name.
        pub refuses: Mutex<Option<String>>,
    }

    impl Fake {
        pub fn methods(&self) -> Vec<String> {
            let calls = self.calls.lock().unwrap();
            let name = |c: &Value| c["method"].as_str().unwrap_or_default().to_string();
            calls.iter().map(name).collect()
        }
    }

    async fn answer(fake: Arc<Fake>, headers: HeaderMap, body: String) -> axum::response::Response {
        if headers.get(SESSION).and_then(|v| v.to_str().ok()) != Some("s1") {
            return (StatusCode::CONFLICT, [(SESSION, "s1")]).into_response();
        }
        if fake.locked.load(std::sync::atomic::Ordering::Relaxed) {
            return StatusCode::UNAUTHORIZED.into_response();
        }
        use std::sync::atomic::Ordering::Relaxed;
        let call: Value = serde_json::from_str(&body).unwrap();
        fake.calls.lock().unwrap().push(call.clone());
        let has = fake.has.lock().unwrap().clone();
        if fake.refuses.lock().unwrap().as_deref() == call["method"].as_str() {
            return axum::Json(json!({ "result": "no" })).into_response();
        }
        let arguments = match call["method"].as_str().unwrap() {
            "torrent-add" => {
                // The stand-in reads no torrents: having any, it has this one too.
                let key = if has.is_empty() {
                    fake.added.store(true, Relaxed);
                    "torrent-added"
                } else {
                    "torrent-duplicate"
                };
                json!({ key: { "id": 1, "name": "Added" } })
            }
            "torrent-get" => {
                let asked = call["arguments"]["ids"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default();
                let mut wanted = fake.wanted.lock().unwrap().clone();
                if wanted.is_empty() {
                    wanted.push(true);
                }
                let places = fake.places.lock().unwrap().clone();
                let torrents: Vec<Value> = (asked.iter())
                    .filter_map(Value::as_str)
                    .filter(|id| has.iter().any(|h| h == id) || fake.added.load(Relaxed))
                    .map(|id| {
                        json!({ "hashString": id, "name": "Kept",
                            "downloadDir": places.get(id).map_or("/dl", String::as_str), "status": 6,
                            "percentDone": 0.5, "addedDate": 77, "uploadedEver": 9000,
                            "wanted": wanted, "files": fake.files.lock().unwrap().clone() })
                    })
                    .collect();
                json!({ "torrents": torrents })
            }
            "torrent-remove" => {
                let gone = call["arguments"]["ids"][0].as_str().unwrap_or_default();
                fake.has.lock().unwrap().retain(|h| h != gone);
                json!({})
            }
            "torrent-set-location" => {
                let told = &call["arguments"];
                let word = |v: &Value| v.as_str().unwrap_or_default().to_string();
                let mut places = fake.places.lock().unwrap();
                places.insert(word(&told["ids"][0]), word(&told["location"]));
                json!({})
            }
            "torrent-verify" | "torrent-start" | "torrent-set" => json!({}),
            "session-get" => json!({ "download-dir": "/dl",
                "start-added-torrents": fake.starts.load(Relaxed) }),
            "free-space" => json!({ "path": "/dl", "size-bytes": 5000 }),
            _ => {
                return axum::Json(json!({ "result": "method name not recognized" }))
                    .into_response();
            }
        };
        axum::Json(json!({ "result": "success", "arguments": arguments })).into_response()
    }

    /// Start the stand-in and a client that talks to it.
    pub async fn start() -> (Arc<Fake>, Transmission) {
        let fake = Arc::new(Fake::default());
        let served = fake.clone();
        let app = axum::Router::new().route(
            "/transmission/rpc",
            post(move |headers: HeaderMap, body: String| answer(served.clone(), headers, body)),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/transmission/rpc", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = Transmission::new(&Settings { url, login: None }).unwrap();
        (fake, client)
    }

    /// A client whose address nothing answers at.
    pub async fn nowhere() -> Transmission {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/transmission/rpc", listener.local_addr().unwrap());
        drop(listener);
        Transmission::new(&Settings { url, login: None }).unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_a_file_for_the_client() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
        assert_eq!(base64(&[0xfb, 0xff, 0xfe]), "+//+");
    }

    #[test]
    fn gives_the_name_the_client_expects_from_a_container() {
        let host = |url: &str| host_for(&reqwest::Url::parse(url).unwrap());
        assert_eq!(
            host("http://host.docker.internal:9091/transmission/rpc").as_deref(),
            Some("localhost:9091")
        );
        assert_eq!(
            host("http://host.docker.internal/rpc").as_deref(),
            Some("localhost:80")
        );
        assert_eq!(host("http://localhost:9091/transmission/rpc"), None);
        assert_eq!(host("http://192.168.1.5:9091/transmission/rpc"), None);
    }

    #[tokio::test]
    async fn hands_over_a_torrent_with_files_left_out() {
        let (fake, client) = testing::start().await;
        let added = client.add(b"foo", &[1, 4], false).await.unwrap();
        assert_eq!((added.name.as_str(), added.duplicate), ("Added", false));
        // The first try was turned away with the session's id; the second carried it.
        let calls = fake.calls.lock().unwrap().clone();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["arguments"]["metainfo"], "Zm9v");
        assert_eq!(calls[0]["arguments"]["files-unwanted"], json!([1, 4]));
        // Every file wanted: the list is left out, and the session's id is kept.
        client.add(b"foo", &[], false).await.unwrap();
        let calls = fake.calls.lock().unwrap().clone();
        assert!(calls[1]["arguments"].get("files-unwanted").is_none());
        assert!(calls[1]["arguments"].get("paused").is_none());
        // Held back, for files to be put in place first.
        client.add(b"foo", &[], true).await.unwrap();
        let calls = fake.calls.lock().unwrap().clone();
        assert_eq!(calls[2]["arguments"]["paused"], true);
    }

    #[tokio::test]
    async fn asks_where_the_files_go_and_has_them_checked() {
        let (fake, client) = testing::start().await;
        assert_eq!(client.layout("aa").await.unwrap(), None);
        fake.has.lock().unwrap().push("aa".into());
        *fake.files.lock().unwrap() = vec![
            json!({ "name": "Pack/a.mkv", "length": 90, "bytesCompleted": 80 }),
            json!({ "name": "Pack/b.nfo", "length": 5, "bytesCompleted": 0 }),
        ];
        let layout = client.layout("aa").await.unwrap().unwrap();
        assert_eq!((layout.folder.as_str(), layout.checking), ("/dl", false));
        let names: Vec<_> = layout.files.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["Pack/a.mkv", "Pack/b.nfo"]);
        assert_eq!(
            (layout.files[0].size_bytes, layout.files[0].have_bytes),
            (90, 80)
        );
        assert!(!client.starts_added().await.unwrap());
        fake.starts
            .store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(client.starts_added().await.unwrap());
        client.verify("aa").await.unwrap();
        client.start("aa").await.unwrap();
        let calls = fake.calls.lock().unwrap().clone();
        let last: Vec<_> = calls[calls.len() - 2..]
            .iter()
            .map(|c| {
                (
                    c["method"].as_str().unwrap(),
                    c["arguments"]["ids"][0].as_str(),
                )
            })
            .collect();
        assert_eq!(
            last,
            [
                ("torrent-verify", Some("aa")),
                ("torrent-start", Some("aa"))
            ]
        );
    }

    #[tokio::test]
    async fn asks_what_the_client_has_and_how_much_room() {
        let (fake, client) = testing::start().await;
        assert_eq!(client.find("aa").await.unwrap(), None);
        fake.has.lock().unwrap().push("aa".into());
        let has = client.find("aa").await.unwrap().unwrap();
        assert_eq!((has.name.as_str(), has.folder.as_str()), ("Kept", "/dl"));
        assert_eq!(
            (has.doing, has.percent, has.added_at),
            ("seeding", 50, Some(77))
        );
        let room = client.room().await.unwrap();
        assert_eq!((room.folder.as_str(), room.free_bytes), ("/dl", 5000));
    }

    #[tokio::test]
    async fn says_why_a_call_failed() {
        let (fake, client) = testing::start().await;
        let unknown = client.call("no-such-method", json!({})).await;
        assert!(matches!(unknown, Err(Error::Refused(why)) if why.contains("not recognized")));
        fake.locked
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let locked = client.room().await.unwrap_err();
        assert!(
            locked.to_string().contains("user name and password"),
            "{locked}"
        );
        let nowhere = testing::nowhere().await.room().await.unwrap_err();
        assert!(matches!(nowhere, Error::Unreachable));
        assert!(
            nowhere
                .to_string()
                .starts_with("Transmission isn't answering")
        );
    }

    #[tokio::test]
    async fn names_the_host_it_was_told_to() {
        use axum::http::HeaderMap;
        // A client that says back which host it was asked for.
        let echo = |headers: HeaderMap| async move {
            let host = headers[HOST].to_str().unwrap().to_string();
            axum::Json(json!({ "result": "success", "arguments": { "host": host } }))
        };
        let app = axum::Router::new().route("/rpc", axum::routing::post(echo));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let url = format!("http://{at}/rpc");
        let mut client = Transmission::new(&Settings { url, login: None }).unwrap();
        let plain = client.call("x", json!({})).await.unwrap();
        assert_eq!(plain["host"], at.to_string());
        client.host = Some("localhost:9091".into());
        let named = client.call("x", json!({})).await.unwrap();
        assert_eq!(named["host"], "localhost:9091");
    }

    #[test]
    fn reads_its_settings() {
        // Only the parts that don't touch the environment: the address must parse.
        let bad = Settings {
            url: "not an address".into(),
            login: None,
        };
        assert!(Transmission::new(&bad).is_err());
    }
}
