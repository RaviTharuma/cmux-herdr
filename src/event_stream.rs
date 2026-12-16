//! The Herdr event stream of one `watch` run, and the record `doctor` reads.
//!
//! Events only say that something changed. The state comes from a snapshot that
//! is read after Herdr has confirmed the subscription, so nothing that happens
//! in between is missed. While no stream is open, `watch` polls.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::api::HerdrApi;
use crate::handoff::{atomic_write, now_ms, pid_alive};
use crate::socket::{socket_path_from_env, EventSession};

/// Herdr reports one change as several events within a few milliseconds.
const BATCH_PAUSE: Duration = Duration::from_millis(50);
/// A constant flow of events, such as a dragged divider, is cut here.
const BATCH_LIMIT: Duration = Duration::from_millis(500);
const FIRST_RETRY: Duration = Duration::from_secs(1);
const LAST_RETRY: Duration = Duration::from_secs(30);
/// A stream that ends sooner than this does not reset the retry delay.
const STABLE_AFTER: Duration = Duration::from_secs(5);

pub struct EventStream {
    session: Option<EventSession>,
    /// The socket file that the session was opened through.
    socket_file: Option<SocketFile>,
    /// Herdr does not answer at all, so `watch` waits for it.
    is_offline: bool,
    opened_at: Instant,
    next_attempt: Instant,
    retry_delay: Duration,
    last_rejection: Option<(String, i64)>,
    last_refresh_ms: Option<i64>,
    record_path: Option<PathBuf>,
}

impl EventStream {
    /// `record_path` is `None` for a run that must not write anything.
    pub fn new(record_path: Option<PathBuf>) -> Self {
        let now = Instant::now();
        Self {
            session: None,
            socket_file: None,
            is_offline: false,
            opened_at: now,
            next_attempt: now,
            retry_delay: FIRST_RETRY,
            last_rejection: None,
            last_refresh_ms: None,
            record_path,
        }
    }

    pub fn is_open(&self) -> bool {
        self.session.is_some()
    }

    /// Follow the live panes: open a stream, or replace it when panes came or
    /// went. True when a new stream is open; the caller must then read a
    /// snapshot, because the old stream may have held unread events.
    pub fn refresh(&mut self) -> bool {
        if !self.is_open() && Instant::now() < self.next_attempt {
            return false;
        }
        let mut opened = false;
        // The panes are listed again after the confirmation. A pane that came
        // in between would otherwise stay without a status subscription.
        for _ in 0..3 {
            let socket_file = find_socket_file();
            let pane_ids = match list_pane_ids() {
                Ok(pane_ids) => pane_ids,
                Err(error) => {
                    // The stream of a Herdr that does not answer says nothing.
                    self.session = None;
                    self.note_rejection(error);
                    break;
                }
            };
            let is_current = |open: &EventSession| *open.pane_ids() == pane_ids;
            if self.session.as_ref().is_some_and(is_current) {
                break;
            }
            match EventSession::open(None, pane_ids) {
                Ok(session) => {
                    self.session = Some(session);
                    self.socket_file = socket_file;
                    self.opened_at = Instant::now();
                    self.is_offline = false;
                    opened = true;
                }
                Err(error) => {
                    self.note_rejection(error.message);
                    break;
                }
            }
        }
        if opened {
            self.write_record();
        }
        opened
    }

    /// Wait for events. Returns those that arrived together, and whether the
    /// stream ended, so that later events are lost.
    pub fn wait(&mut self, timeout: Duration) -> (Vec<Value>, bool) {
        let mut events = Vec::new();
        let Some(session) = self.session.as_mut() else {
            return (events, false);
        };
        let mut pause = timeout;
        let mut deadline = None;
        while let Some(frame) = session.wait(pause) {
            // Herdr's last word is `events_lost`: this reader was too slow.
            if frame.get("error").is_some() {
                session.close();
                break;
            }
            events.push(frame);
            if Instant::now() >= *deadline.get_or_insert_with(|| Instant::now() + BATCH_LIMIT) {
                break;
            }
            pause = BATCH_PAUSE;
        }
        if session.alive() {
            return (events, false);
        }
        self.session = None;
        self.next_attempt = Instant::now();
        if self.opened_at.elapsed() >= STABLE_AFTER {
            self.retry_delay = FIRST_RETRY;
        } else {
            self.delay_retry();
        }
        self.write_record();
        (events, true)
    }

    /// Leave a server whose socket file is not the one at this path any more. Its
    /// stream can stay open and silent. True when there was one to leave.
    pub fn leave_replaced_server(&mut self) -> bool {
        if !self.is_open() || self.socket_file == find_socket_file() {
            return false;
        }
        self.session = None;
        self.next_attempt = Instant::now();
        self.write_record();
        true
    }

    /// Remember that Herdr does not answer. The next `refresh` opens a new stream
    /// at once.
    pub fn note_offline(&mut self, reason: String) {
        self.session = None;
        self.is_offline = true;
        self.next_attempt = Instant::now();
        self.retry_delay = FIRST_RETRY;
        self.last_rejection = Some((reason, now_ms()));
        self.write_record();
    }

    /// Remember that cmux now shows the current Herdr state.
    pub fn note_refresh(&mut self) {
        self.last_refresh_ms = Some(now_ms());
        self.write_record();
    }

    fn note_rejection(&mut self, reason: String) {
        if self.last_rejection.as_ref().map(|(last, _)| last) != Some(&reason) {
            eprintln!("cmux-herdr watch: Herdr refused the event stream: {reason}");
        }
        self.last_rejection = Some((reason, now_ms()));
        self.is_offline = false;
        self.delay_retry();
        self.write_record();
    }

    fn delay_retry(&mut self) {
        self.next_attempt = Instant::now() + self.retry_delay;
        self.retry_delay = (self.retry_delay * 2).min(LAST_RETRY);
    }

    fn write_record(&self) {
        let Some(path) = &self.record_path else {
            return;
        };
        let record = json!({
            "pid": std::process::id(),
            "mode": match (self.is_open(), self.is_offline) {
                (true, _) => "stream",
                (false, true) => "offline",
                (false, false) => "polling",
            },
            "status_panes": self.session.as_ref().map(|session| session.pane_ids().len()),
            "last_rejection": self.last_rejection.as_ref().map(|(reason, _)| reason),
            "last_rejection_ms": self.last_rejection.as_ref().map(|(_, at)| at),
            "last_refresh_ms": self.last_refresh_ms,
        });
        // The record is a diagnostic. A full disk must not stop the mirror.
        let _ = atomic_write(path, &record);
    }
}

impl Drop for EventStream {
    fn drop(&mut self) {
        if let Some(path) = &self.record_path {
            let _ = std::fs::remove_file(path);
        }
    }
}

type SocketFile = (u64, u64, i64, i64);

/// Which socket file lies at the path now. A new file can get the inode of the
/// old one, so its time counts too.
fn find_socket_file() -> Option<SocketFile> {
    use std::os::unix::fs::MetadataExt;
    let file = std::fs::symlink_metadata(socket_path_from_env()?).ok()?;
    Some((file.dev(), file.ino(), file.mtime(), file.mtime_nsec()))
}

fn list_pane_ids() -> Result<BTreeSet<String>, String> {
    let outcome = HerdrApi::new(None, Duration::from_secs(5))
        .call("pane.list", json!({}), true)
        .map_err(|error| error.to_string())?;
    let panes = outcome.result["panes"]
        .as_array()
        .ok_or("pane.list returned no panes")?;
    Ok(panes
        .iter()
        .filter_map(|pane| pane["pane_id"].as_str().map(str::to_string))
        .collect())
}

/// The `doctor` check for the record that a running `watch` keeps at `path`.
pub fn check_event_stream(path: &Path) -> Value {
    let mut check = json!({"name": "event_stream", "ok": true, "hard": false, "mode": null,
        "detail": "no running watch for this Herdr socket"});
    let record: Option<Value> = std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok());
    let Some(Value::Object(record)) =
        record.filter(|record| pid_alive(record["pid"].as_i64().unwrap_or(0)))
    else {
        return check;
    };
    let ago = |key: &str| {
        record
            .get(key)
            .and_then(Value::as_i64)
            .map_or("never".into(), |at| {
                format!("{} s ago", (now_ms() - at) / 1000)
            })
    };
    let mode = record.get("mode").and_then(Value::as_str);
    let is_stream = mode == Some("stream");
    let mut detail = format!(
        "watch {}; last refresh {}",
        match mode {
            Some("stream") => "receives Herdr events",
            Some("offline") => "waits for Herdr, which does not answer",
            _ => "polls, it receives no Herdr events",
        },
        ago("last_refresh_ms")
    );
    if let Some(reason) = record.get("last_rejection").and_then(Value::as_str) {
        detail += &format!("; last rejection {}: {reason}", ago("last_rejection_ms"));
    }
    check["ok"] = json!(is_stream);
    check["detail"] = json!(detail);
    for (key, value) in record {
        check[key] = value;
    }
    check
}
