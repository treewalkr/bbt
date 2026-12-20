//! Who talks to the tracker next. Every request goes through one client, one at a
//! time, so the request gap holds for all of them together. A plain lock would serve
//! them first come, first served, and a download would wait behind every list page and
//! details read asked before it. So each asker says what it is:
//!
//! - a download goes first. It waits only for the request already on its way, never
//!   for one that is still waiting, and its own requests are half a second apart;
//! - a details read (screenshots, counts) lets any waiting download request go first;
//! - list reading (watch, sync, top, older, backfill, passes) stops for as long as a
//!   download is in progress, its countdown included.
//!
//! The gap goes with the request about to be sent: a download's goes half a second
//! after the request before it, whatever that was, and any other request 3 seconds
//! after the one before it, a download's included. So the tracker never gets two
//! requests less than half a second apart, and list and details reading is as slow
//! as it always was.
//!
//! Each turn is timed for the log (see `perf`).

use crate::config;
use crate::perf::{Event, Perf};
use crate::tracker::Client;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::{Mutex, MutexGuard, watch};
use tokio::time::{Instant, sleep, sleep_until};

/// What a request is for. The name is what the log calls it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Download,
    /// A details page read for its screenshots.
    Details,
    /// A details page read again for its counts.
    Counts,
    Watch,
    Sync,
    Top,
    Older,
    Backfill,
    Pass,
    PassOld,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Download => "download",
            Kind::Details => "details",
            Kind::Counts => "counts",
            Kind::Watch => "watch",
            Kind::Sync => "sync",
            Kind::Top => "top",
            Kind::Older => "older",
            Kind::Backfill => "backfill",
            Kind::Pass => "pass",
            Kind::PassOld => "pass_old",
        }
    }

    /// Whether a request of this kind stands back for the downloads there are now.
    fn waits_for(self, d: &Downloads) -> bool {
        match self {
            Kind::Download => false,
            Kind::Details | Kind::Counts => d.wanting > 0,
            _ => d.running > 0 || d.wanting > 0,
        }
    }
}

/// How long after any request the next one may go.
#[derive(Debug, Clone, Copy)]
pub struct Gaps {
    /// Before a download's request.
    pub download: Duration,
    /// Before any other request.
    pub other: Duration,
}

impl Default for Gaps {
    fn default() -> Self {
        Self {
            download: config::DOWNLOAD_GAP,
            other: config::REQUEST_GAP,
        }
    }
}

impl Gaps {
    fn before(&self, kind: Kind) -> Duration {
        match kind {
            Kind::Download => self.download,
            _ => self.other,
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct Downloads {
    /// Downloads in progress, from the click to the file.
    running: u32,
    /// Download requests waiting for the client or using it.
    wanting: u32,
}

/// What is going on right now, for the UI to show: every request that waits or is
/// on its way, and every download in progress. Torrent ids only, like the log.
#[derive(Default)]
struct Board {
    next: u64,
    asks: BTreeMap<u64, Ask>,
    runs: BTreeMap<u64, Run>,
}

struct Ask {
    kind: &'static str,
    id: Option<u64>,
    step: Option<&'static str>,
    /// `waiting` for its turn, `gap` before it may go, or `tracker` once sent.
    state: &'static str,
    asked: Instant,
    since: Instant,
}

struct Run {
    id: u64,
    /// `requests`, or `countdown` while the tracker's timer runs.
    state: &'static str,
    started: Instant,
    since: Instant,
}

/// One request on the board, from when it asks until its turn ends or it gives up.
struct Listed<'a>(&'a Queue, u64);

impl<'a> Listed<'a> {
    fn new(
        queue: &'a Queue,
        kind: Kind,
        id: Option<u64>,
        step: Option<&'static str>,
        asked: Instant,
    ) -> Self {
        let mut b = queue.board.lock().expect("board lock");
        b.next += 1;
        let key = b.next;
        b.asks.insert(
            key,
            Ask {
                kind: kind.name(),
                id,
                step,
                state: "waiting",
                asked,
                since: asked,
            },
        );
        Self(queue, key)
    }

    fn state(&self, state: &'static str) {
        if let Some(a) = self.0.board.lock().expect("board lock").asks.get_mut(&self.1)
            && a.state != state
        {
            a.state = state;
            a.since = Instant::now();
        }
    }
}

impl Drop for Listed<'_> {
    fn drop(&mut self) {
        self.0.board.lock().expect("board lock").asks.remove(&self.1);
    }
}

pub struct Queue {
    /// `None` until the first request needs it.
    client: Mutex<Option<Client>>,
    downloads: watch::Sender<Downloads>,
    board: std::sync::Mutex<Board>,
    gaps: Gaps,
    perf: Arc<Perf>,
}

impl Queue {
    pub fn new(gaps: Gaps, perf: Arc<Perf>) -> Self {
        Self {
            client: Mutex::new(None),
            downloads: watch::Sender::new(Downloads::default()),
            board: Default::default(),
            gaps,
            perf,
        }
    }

    /// The client as it is, to set it up or read its cookies and counters. Not for
    /// sending requests: those take a [`Queue::turn`].
    pub async fn peek(&self) -> MutexGuard<'_, Option<Client>> {
        self.client.lock().await
    }

    /// The client for one request of `kind`, once it is this request's turn and its
    /// gap has passed. `id` is the torrent, for the log.
    pub async fn turn(&self, kind: Kind, id: Option<u64>) -> Turn<'_> {
        self.take(kind, id, None, None).await
    }

    /// What waits and what runs right now, oldest first (see [`Board`]).
    pub fn now(&self) -> Value {
        let b = self.board.lock().expect("board lock");
        let ms = |t: Instant| t.elapsed().as_millis() as u64;
        json!({
            "requests": b.asks.values().map(|a| json!({
                "kind": a.kind, "id": a.id, "step": a.step, "state": a.state,
                "ms": ms(a.asked), "state_ms": ms(a.since),
            })).collect::<Vec<_>>(),
            "downloads": b.runs.values().map(|r| json!({
                "id": r.id, "state": r.state, "ms": ms(r.started), "state_ms": ms(r.since),
            })).collect::<Vec<_>>(),
        })
    }

    /// Start a download: from now until the returned value is dropped, list reading
    /// waits. The download's own requests take their turns through it.
    pub fn download(&self, id: u64) -> DownloadRun<'_> {
        self.downloads.send_modify(|d| d.running += 1);
        let started = Instant::now();
        let key = {
            let mut b = self.board.lock().expect("board lock");
            b.next += 1;
            let key = b.next;
            b.runs.insert(
                key,
                Run {
                    id,
                    state: "requests",
                    started,
                    since: started,
                },
            );
            key
        };
        DownloadRun {
            queue: self,
            id,
            key,
            started,
            queue_ms: AtomicU64::new(0),
            gap_ms: AtomicU64::new(0),
            tracker_ms: AtomicU64::new(0),
            countdown_ms: AtomicU64::new(0),
            ok: AtomicBool::new(false),
        }
    }

    async fn take<'a>(
        &'a self,
        kind: Kind,
        id: Option<u64>,
        step: Option<&'static str>,
        run: Option<&'a DownloadRun<'a>>,
    ) -> Turn<'a> {
        let asked = Instant::now();
        let listed = Listed::new(self, kind, id, step, asked);
        let wanting = (kind == Kind::Download).then(|| Wanting::new(self));
        let gap = self.gaps.before(kind);
        let mut seen = self.downloads.subscribe();
        let mut gap_waited = Duration::ZERO;
        let mut guard = loop {
            // Downloads first.
            listed.state("waiting");
            let _ = seen.wait_for(|d| !kind.waits_for(d)).await;
            let guard = self.client.lock().await;
            if kind.waits_for(&self.downloads.borrow()) {
                continue; // one turned up while this request stood in line
            }
            let ready = guard
                .as_ref()
                .and_then(|c| c.ready_at(gap))
                .filter(|at| *at > Instant::now());
            match ready {
                // The others wait for their gap without the client in hand, so a
                // download asked meanwhile finds it free. A download keeps it: its
                // gap is short and nothing goes before it anyway.
                Some(at) if kind != Kind::Download => {
                    drop(guard);
                    listed.state("gap");
                    let from = Instant::now();
                    tokio::select! {
                        _ = sleep_until(at) => {}
                        _ = seen.wait_for(|d| kind.waits_for(d)) => {}
                    }
                    gap_waited += from.elapsed();
                }
                _ => break guard,
            }
        };
        if let Some(client) = guard.as_mut() {
            client.set_gap(gap);
        }
        let before = guard
            .as_ref()
            .map_or((0, Duration::ZERO), |c| (c.requests(), c.gap_waited()));
        listed.state("tracker");
        Turn {
            queue: self,
            kind,
            id,
            step,
            run,
            gap,
            queued: asked.elapsed().saturating_sub(gap_waited),
            gap_waited,
            got_at: Instant::now(),
            before,
            guard,
            _wanting: wanting,
            _listed: listed,
        }
    }
}

/// The client, for one request. Dropping it lets the next asker in and writes the
/// request's timings to the log.
pub struct Turn<'a> {
    queue: &'a Queue,
    kind: Kind,
    id: Option<u64>,
    step: Option<&'static str>,
    run: Option<&'a DownloadRun<'a>>,
    gap: Duration,
    /// Time spent waiting for the client.
    queued: Duration,
    /// Time spent waiting for the gap before the client was taken.
    gap_waited: Duration,
    got_at: Instant,
    /// The client's request count and gap wait when the turn began.
    before: (u32, Duration),
    guard: MutexGuard<'a, Option<Client>>,
    _wanting: Option<Wanting<'a>>,
    _listed: Listed<'a>,
}

impl Turn<'_> {
    /// No client has been made yet: make one and [`Turn::put`] it.
    pub fn is_none(&self) -> bool {
        self.guard.is_none()
    }

    pub fn put(&mut self, mut client: Client) {
        client.set_gap(self.gap);
        self.before = (client.requests(), client.gap_waited());
        *self.guard = Some(client);
    }

    pub fn client(&mut self) -> &mut Client {
        self.guard.as_mut().expect("client made before its turn")
    }
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        let Some(client) = self.guard.as_ref() else {
            return;
        };
        let requests = client.requests() - self.before.0;
        if requests == 0 {
            return; // nothing was asked
        }
        // The client also waits between the requests of one turn (logging in, then
        // the page): that is gap time, not the tracker's.
        let gap_inside = client.gap_waited().saturating_sub(self.before.1);
        let tracker = self.got_at.elapsed().saturating_sub(gap_inside);
        let gap = self.gap_waited + gap_inside;
        if let Some(run) = self.run {
            run.add(self.queued, gap, tracker);
        }
        self.queue.perf.record(Event::Request {
            kind: self.kind.name(),
            step: self.step,
            id: self.id,
            queue: self.queued,
            gap,
            tracker,
            requests,
        });
    }
}

/// One download request waiting for the client or using it.
struct Wanting<'a>(&'a Queue);

impl<'a> Wanting<'a> {
    fn new(queue: &'a Queue) -> Self {
        queue.downloads.send_modify(|d| d.wanting += 1);
        Self(queue)
    }
}

impl Drop for Wanting<'_> {
    fn drop(&mut self) {
        self.0.downloads.send_modify(|d| d.wanting -= 1);
    }
}

/// A download in progress. Dropping it, finished or not, lets list reading go on
/// and writes the download's line to the log.
pub struct DownloadRun<'a> {
    queue: &'a Queue,
    id: u64,
    /// Its place on the board.
    key: u64,
    started: Instant,
    queue_ms: AtomicU64,
    gap_ms: AtomicU64,
    tracker_ms: AtomicU64,
    countdown_ms: AtomicU64,
    ok: AtomicBool,
}

impl DownloadRun<'_> {
    /// The client for this download's next request. `step` names it in the log.
    pub async fn turn(&self, step: &'static str) -> Turn<'_> {
        self.queue
            .take(Kind::Download, Some(self.id), Some(step), Some(self))
            .await
    }

    /// Wait out the tracker's countdown. The client is free meanwhile, for other
    /// downloads and for details reads.
    pub async fn countdown(&self, wait: Duration) {
        let from = Instant::now();
        self.state("countdown");
        sleep(wait).await;
        self.state("requests");
        self.countdown_ms
            .fetch_add(from.elapsed().as_millis() as u64, Ordering::Relaxed);
    }

    /// The file arrived. Without this the log counts the download as failed.
    pub fn done(&self) {
        self.ok.store(true, Ordering::Relaxed);
    }

    fn state(&self, state: &'static str) {
        if let Some(r) = self
            .queue
            .board
            .lock()
            .expect("board lock")
            .runs
            .get_mut(&self.key)
        {
            r.state = state;
            r.since = Instant::now();
        }
    }

    fn add(&self, queue: Duration, gap: Duration, tracker: Duration) {
        let add =
            |to: &AtomicU64, d: Duration| to.fetch_add(d.as_millis() as u64, Ordering::Relaxed);
        add(&self.queue_ms, queue);
        add(&self.gap_ms, gap);
        add(&self.tracker_ms, tracker);
    }
}

impl Drop for DownloadRun<'_> {
    fn drop(&mut self) {
        self.queue.downloads.send_modify(|d| d.running -= 1);
        self.queue
            .board
            .lock()
            .expect("board lock")
            .runs
            .remove(&self.key);
        let ms = |n: &AtomicU64| Duration::from_millis(n.load(Ordering::Relaxed));
        self.queue.perf.record(Event::Download {
            id: self.id,
            total: self.started.elapsed(),
            queue: ms(&self.queue_ms),
            gap: ms(&self.gap_ms),
            tracker: ms(&self.tracker_ms),
            countdown: ms(&self.countdown_ms),
            ok: self.ok.load(Ordering::Relaxed),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::extract::Request;
    use std::sync::Mutex as StdMutex;

    const MS: fn(u64) -> Duration = Duration::from_millis;

    /// A stand-in tracker on a local port. It notes what it was asked and when, and
    /// takes `delay` to answer.
    struct Fake {
        queue: Queue,
        seen: Arc<StdMutex<Vec<(String, std::time::Instant)>>>,
        dir: tempfile::TempDir,
        server: tokio::task::JoinHandle<()>,
    }

    impl Fake {
        async fn start(delay: Duration, gaps: Gaps) -> Self {
            let seen: Arc<StdMutex<Vec<(String, std::time::Instant)>>> = Arc::default();
            let app = Router::new().fallback({
                let seen = seen.clone();
                move |req: Request| {
                    let page = req.uri().path().trim_start_matches('/').to_string();
                    seen.lock().unwrap().push((page, std::time::Instant::now()));
                    async move {
                        sleep(delay).await;
                        axum::response::Html("<html><body>a page</body></html>")
                    }
                }
            });
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async move {
                axum::serve(listener, app).await.unwrap();
            });
            let dir = tempfile::tempdir().unwrap();
            let perf = Perf::beside(dir.path().join("t.db").to_str().unwrap());
            let queue = Queue::new(gaps, perf);
            // A saved session, so no test logs in.
            *queue.peek().await =
                Some(Client::new(&base, "did", "dev", Some("uid=1"), Duration::ZERO).unwrap());
            Self {
                queue,
                seen,
                dir,
                server,
            }
        }

        /// One request of `kind` for `page`.
        async fn ask(&self, kind: Kind, page: &str) {
            let mut turn = self.queue.turn(kind, None).await;
            turn.client().get_html(page).await.unwrap();
        }

        /// A download of two requests with a countdown between them.
        async fn download(&self, first: &str, countdown: Duration, second: &str) {
            let run = self.queue.download(1);
            run.turn("start")
                .await
                .client()
                .get_html(first)
                .await
                .unwrap();
            run.countdown(countdown).await;
            run.turn("finish")
                .await
                .client()
                .get_html(second)
                .await
                .unwrap();
            run.done();
        }

        fn pages(&self) -> Vec<String> {
            self.seen
                .lock()
                .unwrap()
                .iter()
                .map(|s| s.0.clone())
                .collect()
        }

        /// Milliseconds between two requests reaching the tracker.
        fn between(&self, a: &str, b: &str) -> u128 {
            let seen = self.seen.lock().unwrap();
            let at = |page: &str| seen.iter().find(|s| s.0 == page).unwrap().1;
            at(b).duration_since(at(a)).as_millis()
        }

        fn log(&self) -> Vec<String> {
            std::fs::read_to_string(self.dir.path().join(crate::perf::FILE))
                .unwrap_or_default()
                .lines()
                .map(|l| l.split_once(' ').unwrap().1.to_string())
                .collect()
        }
    }

    impl Drop for Fake {
        fn drop(&mut self) {
            self.server.abort();
        }
    }

    async fn after<T>(wait: Duration, then: impl Future<Output = T>) -> T {
        sleep(wait).await;
        then.await
    }

    const NO_GAPS: Gaps = Gaps {
        download: Duration::ZERO,
        other: Duration::ZERO,
    };

    #[test]
    fn a_download_asks_every_half_second_and_the_rest_every_three() {
        let gaps = Gaps::default();
        assert_eq!(gaps.before(Kind::Download), MS(500));
        for kind in [
            Kind::Details,
            Kind::Counts,
            Kind::Watch,
            Kind::Sync,
            Kind::Top,
        ] {
            assert_eq!(gaps.before(kind), Duration::from_secs(3), "{kind:?}");
        }
    }

    #[tokio::test]
    async fn a_download_goes_before_requests_asked_earlier() {
        // Each answer takes a while, so the others line up behind the first request.
        let t = Fake::start(MS(250), NO_GAPS).await;
        tokio::join!(
            t.ask(Kind::Watch, "first"),
            after(MS(20), t.ask(Kind::Sync, "list-a")),
            after(MS(40), t.ask(Kind::Details, "details")),
            after(MS(60), t.ask(Kind::Older, "list-b")),
            after(MS(80), t.download("download-a", MS(600), "download-b")),
        );
        let pages = t.pages();
        // The request on its way is finished, then the download asked last goes first.
        // Its countdown leaves room for the details read, and the list pages wait
        // until the download is done.
        assert_eq!(
            pages[..4],
            ["first", "download-a", "details", "download-b"],
            "{pages:?}"
        );
        let mut rest = pages[4..].to_vec();
        rest.sort();
        assert_eq!(rest, ["list-a", "list-b"]);
    }

    #[tokio::test]
    async fn list_reading_stops_while_a_download_counts_down() {
        let t = Fake::start(Duration::ZERO, NO_GAPS).await;
        tokio::join!(
            t.download("download-a", MS(400), "download-b"),
            // Both asked during the countdown, when nobody holds the client.
            after(MS(100), t.ask(Kind::Pass, "list")),
            after(MS(150), t.ask(Kind::Counts, "counts")),
        );
        assert_eq!(t.pages(), ["download-a", "counts", "download-b", "list"]);
        // What the list page waited is in the log as time in the queue.
        let log = t.log();
        let list = log.iter().find(|l| l.contains("kind=pass")).unwrap();
        let waited: u64 = list
            .split(' ')
            .find_map(|w| w.strip_prefix("queue_ms="))
            .unwrap()
            .parse()
            .unwrap();
        assert!(waited >= 250, "{list}");
    }

    #[tokio::test]
    async fn the_board_shows_what_waits_and_what_runs() {
        let t = Fake::start(Duration::ZERO, NO_GAPS).await;
        let look = async {
            sleep(MS(250)).await;
            t.queue.now()
        };
        let (_, _, now) = tokio::join!(
            t.download("download-a", MS(400), "download-b"),
            after(MS(100), t.ask(Kind::Pass, "list")),
            look,
        );
        assert_eq!(now["downloads"][0]["state"], "countdown");
        assert_eq!(now["requests"][0]["kind"], "pass");
        assert_eq!(now["requests"][0]["state"], "waiting");
        assert!(now["requests"][0]["ms"].as_u64().unwrap() >= 100);
        // Nothing is left on it afterwards.
        let after = t.queue.now();
        assert_eq!(after["requests"], json!([]));
        assert_eq!(after["downloads"], json!([]));
    }

    #[tokio::test]
    async fn gaps_are_short_for_downloads_and_long_for_the_rest() {
        let gaps = Gaps {
            download: MS(150),
            other: MS(700),
        };
        let t = Fake::start(Duration::ZERO, gaps).await;
        t.ask(Kind::Watch, "list-a").await;
        tokio::join!(
            // Waits out the long gap without holding the client...
            t.ask(Kind::Sync, "list-b"),
            // ...so a download asked meanwhile goes after its own short one.
            after(
                MS(50),
                t.download("download-a", Duration::ZERO, "download-b")
            ),
        );
        t.ask(Kind::Details, "details").await;
        assert_eq!(
            t.pages(),
            ["list-a", "download-a", "download-b", "list-b", "details"]
        );
        // Never two requests closer than the short gap, a list page before included.
        let short = t.between("list-a", "download-a");
        assert!((150..700).contains(&short), "{short} ms");
        let short = t.between("download-a", "download-b");
        assert!((150..700).contains(&short), "{short} ms");
        // List and details reads keep their distance, from a download too.
        assert!(t.between("download-b", "list-b") >= 700);
        assert!(t.between("list-b", "details") >= 700);

        let log = t.log();
        let starts = [
            "request kind=watch queue_ms=",
            "request kind=download step=start id=1 queue_ms=",
            "request kind=download step=finish id=1 queue_ms=",
            "download id=1 total_ms=",
            "request kind=sync queue_ms=",
            "request kind=details queue_ms=",
        ];
        assert_eq!(log.len(), starts.len(), "{log:?}");
        for (line, start) in log.iter().zip(starts) {
            assert!(line.starts_with(start), "{line}");
        }
        // The wait for the gap is counted apart from the wait for the client.
        let gap_ms = |line: &String| -> u64 {
            line.split(' ')
                .find_map(|w| w.strip_prefix("gap_ms="))
                .unwrap()
                .parse()
                .unwrap()
        };
        assert!(gap_ms(&log[0]) < 50, "{}", log[0]);
        // Asked 50 ms into its 150 ms gap, the download waited out the rest of it.
        assert!((50..150).contains(&gap_ms(&log[1])), "{}", log[1]);
        assert!(gap_ms(&log[5]) >= 650, "{}", log[5]);
    }

    #[tokio::test]
    async fn a_download_given_up_lets_list_reading_go_on() {
        let t = Fake::start(Duration::ZERO, NO_GAPS).await;
        let run = t.queue.download(1);
        let list = t.ask(Kind::Watch, "list");
        tokio::pin!(list);
        // Held back for as long as the download is there...
        assert!(tokio::time::timeout(MS(100), &mut list).await.is_err());
        assert!(t.pages().is_empty());
        // ...and let go when it ends without its file (the browser went away).
        drop(run);
        tokio::time::timeout(MS(2000), &mut list).await.unwrap();
        assert_eq!(t.pages(), ["list"]);
        assert!(t.log()[0].starts_with("download id=1 ") && t.log()[0].ends_with(" ok=0"));
    }
}
