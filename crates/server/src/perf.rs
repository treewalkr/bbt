//! Timings, written as they happen to `perf.log` next to the database, so the next
//! slow download can be explained from what was measured. One line per event:
//!
//! ```text
//! 2026-01-05T21:14:03+07:00 request kind=download step=details id=7 queue_ms=2 gap_ms=0 tracker_ms=412 requests=1
//! 2026-01-05T21:14:10+07:00 download id=7 total_ms=7480 queue_ms=5 gap_ms=1000 tracker_ms=1130 countdown_ms=5000 other_ms=345 ok=1
//! 2026-01-05T21:14:10+07:00 click id=7 sent_ms=4 first_byte_ms=7490 saved_ms=7502 ok=1
//! 2026-01-05T21:14:31+07:00 image ms=4210 queued_ms=3900
//! ```
//!
//! - `request`: one turn with the tracker client (see `queue`). `queue_ms` is the wait
//!   for the client (others using it, or a download going first), `gap_ms` the wait for
//!   the request gap, `tracker_ms` the time the tracker took. `requests` is above 1
//!   when it had to log in first.
//! - `download`: a whole download inside bbt, with its requests added up. `other_ms`
//!   is what is left of the total: time spent on neither the tracker nor the countdown.
//! - `click`: the same download as the browser saw it, counted from the click: the
//!   request leaving the browser, the answer starting, the file saved.
//! - `image`: a picture that took over 3 seconds; `queued_ms` is how long the browser
//!   held it back before asking.
//!
//! Only numbers and words fixed in the code are written: no addresses, links or
//! titles. Lines older than three days are dropped. `GET /api/perf` sums the file up.

use crate::refresh::LOCAL_OFFSET_SECS;
use chrono::{DateTime, FixedOffset, TimeZone, Utc};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The log's file name, next to the database.
pub const FILE: &str = "perf.log";
/// Lines older than this are dropped.
pub const KEEP_SECS: i64 = 3 * 86_400;
/// How often the old lines are dropped.
const PRUNE_EVERY_SECS: i64 = 3600;
/// How many of the latest slow lines the summary shows.
const SLOW_SHOWN: usize = 30;

pub enum Event {
    Request {
        kind: &'static str,
        /// Which of a download's requests: `details`, `start` or `finish`.
        step: Option<&'static str>,
        id: Option<u64>,
        queue: Duration,
        gap: Duration,
        tracker: Duration,
        requests: u32,
    },
    Download {
        id: u64,
        total: Duration,
        queue: Duration,
        gap: Duration,
        tracker: Duration,
        countdown: Duration,
        ok: bool,
    },
    Browser(Seen),
}

/// What the browser may report. Numbers and yes/no only, and nothing else is
/// accepted, so whatever a page sends, no text of its own reaches the log.
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Seen {
    /// A Download click. Each time is counted from the click; one the browser
    /// couldn't tell is left out.
    Click {
        id: u64,
        sent_ms: Option<u32>,
        first_byte_ms: Option<u32>,
        saved_ms: Option<u32>,
        ok: bool,
    },
    /// A picture that took long to load.
    Image { ms: u32, queued_ms: Option<u32> },
}

impl Event {
    /// The line without its time.
    fn text(&self) -> String {
        let mut out = String::new();
        let mut put = |key: &str, value: Option<String>| {
            if let Some(v) = value {
                out.push_str(&format!(" {key}={v}"));
            }
        };
        let ms = |d: &Duration| Some(d.as_millis().to_string());
        let yes = |b: &bool| Some(if *b { "1" } else { "0" }.to_string());
        let name = match self {
            Event::Request {
                kind,
                step,
                id,
                queue,
                gap,
                tracker,
                requests,
            } => {
                put("kind", Some(kind.to_string()));
                put("step", step.map(str::to_string));
                put("id", id.map(|n| n.to_string()));
                put("queue_ms", ms(queue));
                put("gap_ms", ms(gap));
                put("tracker_ms", ms(tracker));
                put("requests", Some(requests.to_string()));
                "request"
            }
            Event::Download {
                id,
                total,
                queue,
                gap,
                tracker,
                countdown,
                ok,
            } => {
                let other = total.saturating_sub(*queue + *gap + *tracker + *countdown);
                put("id", Some(id.to_string()));
                put("total_ms", ms(total));
                put("queue_ms", ms(queue));
                put("gap_ms", ms(gap));
                put("tracker_ms", ms(tracker));
                put("countdown_ms", ms(countdown));
                put("other_ms", ms(&other));
                put("ok", yes(ok));
                "download"
            }
            Event::Browser(Seen::Click {
                id,
                sent_ms,
                first_byte_ms,
                saved_ms,
                ok,
            }) => {
                put("id", Some(id.to_string()));
                put("sent_ms", sent_ms.map(|n| n.to_string()));
                put("first_byte_ms", first_byte_ms.map(|n| n.to_string()));
                put("saved_ms", saved_ms.map(|n| n.to_string()));
                put("ok", yes(ok));
                "click"
            }
            Event::Browser(Seen::Image { ms, queued_ms }) => {
                put("ms", Some(ms.to_string()));
                put("queued_ms", queued_ms.map(|n| n.to_string()));
                "image"
            }
        };
        format!("{name}{out}")
    }
}

pub struct Perf {
    path: PathBuf,
    /// One writer at a time.
    state: Mutex<State>,
}

struct State {
    /// When old lines are next dropped (unix seconds).
    prune_at: i64,
    /// A failed write was reported, so the next ones stay quiet.
    warned: bool,
}

impl Perf {
    /// The log that goes with the database at `db_path`.
    pub fn beside(db_path: &str) -> Arc<Self> {
        Arc::new(Self {
            path: Path::new(db_path).with_file_name(FILE),
            state: Mutex::new(State {
                prune_at: 0,
                warned: false,
            }),
        })
    }

    pub fn record(&self, event: Event) {
        self.record_at(Utc::now().timestamp(), event);
    }

    /// Add one line. A log that can't be written never stops the work it measures.
    pub fn record_at(&self, now: i64, event: Event) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if now >= state.prune_at {
            state.prune_at = now + PRUNE_EVERY_SECS;
            self.prune(now);
        }
        let line = format!("{} {}\n", stamp(now), event.text());
        let written = std::fs::File::options()
            .create(true)
            .append(true)
            .open(&self.path)
            .and_then(|mut f| f.write_all(line.as_bytes()));
        match written {
            Ok(()) => state.warned = false,
            Err(e) if !state.warned => {
                state.warned = true;
                eprintln!("timing log {}: {e}", self.path.display());
            }
            Err(_) => {}
        }
    }

    /// Drop the lines older than three days.
    fn prune(&self, now: i64) {
        let Ok(text) = std::fs::read_to_string(&self.path) else {
            return;
        };
        let kept: String = text
            .lines()
            .filter(|l| is_fresh(l, now))
            .flat_map(|l| [l, "\n"])
            .collect();
        if kept.len() == text.len() {
            return;
        }
        let tmp = self.path.with_extension("log.tmp");
        if std::fs::write(&tmp, kept).is_ok() {
            let _ = std::fs::rename(&tmp, &self.path);
        }
    }

    /// The last three days in short: how many of each event, the usual and the worst
    /// of each timing, and the latest slow lines as written.
    pub fn summary(&self, now: i64) -> Value {
        let text = {
            let _writing = self.state.lock().unwrap_or_else(|e| e.into_inner());
            std::fs::read_to_string(&self.path).unwrap_or_default()
        };
        let mut groups: BTreeMap<String, Group> = BTreeMap::new();
        let (mut lines, mut from, mut slow) = (0, None, Vec::new());
        for line in text.lines().filter(|l| is_fresh(l, now)) {
            let mut words = line.split(' ');
            let (Some(time), Some(event)) = (words.next(), words.next()) else {
                continue;
            };
            let fields: Vec<(&str, &str)> = words.filter_map(|w| w.split_once('=')).collect();
            let text_of = |key: &str| fields.iter().find(|f| f.0 == key).map(|f| f.1);
            let num = |key: &str| text_of(key).and_then(|v| v.parse::<u64>().ok());
            lines += 1;
            from.get_or_insert(time);
            let name = match text_of("kind") {
                Some(kind) => format!("{event} {kind}"),
                None => event.to_string(),
            };
            let group = groups.entry(name).or_default();
            group.n += 1;
            group.failed += u64::from(text_of("ok") == Some("0"));
            for (key, value) in &fields {
                if let (true, Ok(n)) = (key.ends_with("_ms") || *key == "ms", value.parse()) {
                    group.times.entry(key.to_string()).or_default().push(n);
                }
            }
            if is_slow(event, text_of("kind"), text_of("ok"), &num) {
                slow.push(line);
            }
        }
        let by_event: Map<String, Value> = groups
            .into_iter()
            .map(|(name, g)| (name, g.into_json()))
            .collect();
        json!({
            "file": self.path.display().to_string(),
            "kept_days": KEEP_SECS / 86_400,
            "from": from,
            "lines": lines,
            "by_event": by_event,
            "slow_is": SLOW_IS,
            "slow_count": slow.len(),
            "slow": slow[slow.len().saturating_sub(SLOW_SHOWN)..],
        })
    }
}

#[derive(Default)]
struct Group {
    n: u64,
    failed: u64,
    times: BTreeMap<String, Vec<u64>>,
}

impl Group {
    fn into_json(self) -> Value {
        let mut out = Map::new();
        out.insert("n".into(), json!(self.n));
        if self.failed > 0 {
            out.insert("failed".into(), json!(self.failed));
        }
        for (key, mut values) in self.times {
            values.sort_unstable();
            out.insert(
                key,
                json!({
                    "p50": percentile(&values, 50),
                    "p95": percentile(&values, 95),
                    "max": values.last(),
                }),
            );
        }
        Value::Object(out)
    }
}

/// The value `p` percent of the sorted `values` are at or under.
fn percentile(values: &[u64], p: usize) -> Option<u64> {
    let at = (values.len() * p).div_ceil(100).max(1) - 1;
    values.get(at).copied()
}

const SLOW_IS: &str = "request: 5 s or more waiting (2 s for a download's), or 10 s at the \
                       tracker. download: 10 s or more besides its countdown, or failed. \
                       click: 1 s or more before the request left the browser, or failed. \
                       image: 10 s or more.";

fn is_slow(
    event: &str,
    kind: Option<&str>,
    ok: Option<&str>,
    num: &dyn Fn(&str) -> Option<u64>,
) -> bool {
    let n = |key| num(key).unwrap_or(0);
    let failed = ok == Some("0");
    match event {
        "request" => {
            let limit = if kind == Some("download") { 2000 } else { 5000 };
            n("queue_ms") + n("gap_ms") >= limit || n("tracker_ms") >= 10_000
        }
        "download" => failed || n("total_ms").saturating_sub(n("countdown_ms")) >= 10_000,
        "click" => failed || n("sent_ms") >= 1000,
        "image" => n("ms") >= 10_000,
        _ => false,
    }
}

/// Local time, the zone the quiet hours use, so the log reads like the clock on the wall.
fn stamp(now: i64) -> String {
    let zone = FixedOffset::east_opt(LOCAL_OFFSET_SECS as i32).expect("offset within a day");
    match Utc.timestamp_opt(now, 0).single() {
        Some(t) => t
            .with_timezone(&zone)
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, false),
        None => "0".into(),
    }
}

/// Written within the last three days. A line without a readable time is not kept.
fn is_fresh(line: &str, now: i64) -> bool {
    line.split(' ')
        .next()
        .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
        .is_some_and(|t| t.timestamp() >= now - KEEP_SECS)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000;
    const MS: fn(u64) -> Duration = Duration::from_millis;

    fn log() -> (Arc<Perf>, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let perf = Perf::beside(dir.path().join("t.db").to_str().unwrap());
        (perf, dir)
    }

    fn request(kind: &'static str, queue: u64, tracker: u64) -> Event {
        Event::Request {
            kind,
            step: None,
            id: None,
            queue: MS(queue),
            gap: MS(0),
            tracker: MS(tracker),
            requests: 1,
        }
    }

    fn read(perf: &Perf) -> Vec<String> {
        std::fs::read_to_string(&perf.path)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    #[test]
    fn writes_one_line_per_event() {
        let (perf, _dir) = log();
        perf.record_at(
            NOW,
            Event::Request {
                kind: "download",
                step: Some("details"),
                id: Some(7),
                queue: MS(2),
                gap: MS(500),
                tracker: MS(412),
                requests: 1,
            },
        );
        perf.record_at(NOW, request("watch", 0, 300));
        perf.record_at(
            NOW + 7,
            Event::Download {
                id: 7,
                total: MS(7480),
                queue: MS(5),
                gap: MS(1000),
                tracker: MS(1130),
                countdown: MS(5000),
                ok: true,
            },
        );
        perf.record_at(
            NOW + 7,
            Event::Browser(Seen::Click {
                id: 7,
                sent_ms: Some(4),
                first_byte_ms: Some(7490),
                saved_ms: None,
                ok: false,
            }),
        );
        perf.record_at(
            NOW + 9,
            Event::Browser(Seen::Image {
                ms: 4210,
                queued_ms: Some(3900),
            }),
        );
        assert_eq!(
            read(&perf),
            [
                "2027-01-15T15:00:00+07:00 request kind=download step=details id=7 queue_ms=2 gap_ms=500 tracker_ms=412 requests=1",
                "2027-01-15T15:00:00+07:00 request kind=watch queue_ms=0 gap_ms=0 tracker_ms=300 requests=1",
                "2027-01-15T15:00:07+07:00 download id=7 total_ms=7480 queue_ms=5 gap_ms=1000 tracker_ms=1130 countdown_ms=5000 other_ms=345 ok=1",
                "2027-01-15T15:00:07+07:00 click id=7 sent_ms=4 first_byte_ms=7490 ok=0",
                "2027-01-15T15:00:09+07:00 image ms=4210 queued_ms=3900",
            ]
        );
    }

    #[test]
    fn drops_lines_older_than_three_days() {
        let (perf, _dir) = log();
        perf.record_at(NOW - KEEP_SECS - 60, request("sync", 1, 1));
        perf.record_at(NOW - KEEP_SECS + 60, request("watch", 2, 2));
        std::fs::File::options()
            .append(true)
            .open(&perf.path)
            .unwrap()
            .write_all(b"not a timed line\n")
            .unwrap();
        // Within the hour of the last tidy-up nothing is dropped yet.
        perf.record_at(NOW - KEEP_SECS + 120, request("top", 3, 3));
        assert_eq!(read(&perf).len(), 4);
        // The summary still leaves out what is too old.
        assert_eq!(perf.summary(NOW)["lines"], 2);

        perf.record_at(NOW, request("pass", 4, 4));
        let kinds: Vec<String> = read(&perf)
            .iter()
            .map(|l| l.split(' ').nth(2).unwrap().to_string())
            .collect();
        assert_eq!(kinds, ["kind=watch", "kind=top", "kind=pass"]);
        assert!(!perf.path.with_extension("log.tmp").exists());
    }

    #[test]
    fn sums_up_by_event_and_lists_the_slow_ones() {
        let (perf, _dir) = log();
        for (queue, tracker) in [(0, 100), (10, 200), (20, 300), (6000, 400)] {
            perf.record_at(NOW, request("watch", queue, tracker));
        }
        perf.record_at(NOW, request("download", 2500, 100));
        perf.record_at(
            NOW,
            Event::Browser(Seen::Click {
                id: 3,
                sent_ms: Some(1500),
                first_byte_ms: Some(9000),
                saved_ms: Some(9010),
                ok: true,
            }),
        );
        perf.record_at(
            NOW,
            Event::Browser(Seen::Image {
                ms: 3500,
                queued_ms: None,
            }),
        );
        let s = perf.summary(NOW);
        assert_eq!(s["lines"], 7);
        assert_eq!(s["from"], "2027-01-15T15:00:00+07:00");
        let watch = &s["by_event"]["request watch"];
        assert_eq!(watch["n"], 4);
        assert_eq!(
            watch["queue_ms"],
            json!({"p50": 10, "p95": 6000, "max": 6000})
        );
        assert_eq!(watch["tracker_ms"]["p50"], 200);
        assert_eq!(s["by_event"]["click"]["sent_ms"]["max"], 1500);
        assert_eq!(s["by_event"]["image"]["ms"]["max"], 3500);
        let slow: Vec<&str> = s["slow"]
            .as_array()
            .unwrap()
            .iter()
            .map(|l| l.as_str().unwrap().split(' ').nth(1).unwrap())
            .collect();
        // The long wait, the download request that waited, and the late click.
        assert_eq!(slow, ["request", "request", "click"]);
        assert_eq!(s["slow_count"], 3);
    }

    #[test]
    fn percentiles() {
        assert_eq!(percentile(&[], 50), None);
        assert_eq!(percentile(&[7], 95), Some(7));
        let v: Vec<u64> = (1..=100).collect();
        assert_eq!(percentile(&v, 50), Some(50));
        assert_eq!(percentile(&v, 95), Some(95));
    }

    #[test]
    fn the_browser_can_send_numbers_only() {
        let ok: Seen =
            serde_json::from_str(r#"{"type":"click","id":7,"sent_ms":3,"ok":true}"#).unwrap();
        assert!(matches!(
            ok,
            Seen::Click {
                id: 7,
                sent_ms: Some(3),
                first_byte_ms: None,
                ..
            }
        ));
        for bad in [
            r#"{"type":"click","id":7,"ok":true,"note":"https://example.org/x?token=abc"}"#,
            r#"{"type":"click","id":"7 https://example.org","ok":true}"#,
            r#"{"type":"image","ms":"4000 example.org"}"#,
            r#"{"type":"image","ms":4000,"url":"https://example.org/a.jpg"}"#,
            r#"{"type":"https://example.org","ms":4000}"#,
            r#"{"type":"image","ms":-1}"#,
        ] {
            assert!(serde_json::from_str::<Seen>(bad).is_err(), "{bad}");
        }
    }
}
