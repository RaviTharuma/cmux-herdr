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

#[derive(Clone, Copy, PartialEq)]
enum Absent {
    Herdr,
    Cmux,
}

pub struct EventStream {
    session: Option<EventSession>,
    /// The socket file that the session was opened through.
    socket_file: Option<SocketFile>,
    /// What does not answer at all, so that `watch` waits for it.
    absent: Option<Absent>,
    /// The mode in the record, and since when it is like this.
    state: Option<(&'static str, i64)>,
    opened_at: Instant,
    next_attempt: Instant,
    retry_delay: Duration,
    last_rejection: Option<(String, i64)>,
    last_refresh_ms: Option<i64>,
    /// What `DividerSync` found last.
    dividers: Value,
    /// What `LayoutSync` found last.
    layout: Value,
    record_path: Option<PathBuf>,
    is_hidden: bool,
    /// This process took over from the one that wrote the record.
    may_replace: bool,
}

impl EventStream {
    /// `record_path` is `None` for a run that must not write anything.
    pub fn new(record_path: Option<PathBuf>) -> Self {
        let now = Instant::now();
        Self {
            session: None,
            socket_file: None,
            absent: None,
            state: None,
            opened_at: now,
            next_attempt: now,
            retry_delay: FIRST_RETRY,
            last_rejection: None,
            last_refresh_ms: None,
            dividers: Value::Null,
            layout: Value::Null,
            record_path,
            is_hidden: false,
            may_replace: false,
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
                    self.absent = None;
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

    /// Leave the stream. The next `refresh` opens a new one at once.
    pub fn leave(&mut self) {
        self.session = None;
        self.next_attempt = Instant::now();
        self.retry_delay = FIRST_RETRY;
    }

    /// Remember that Herdr does not answer.
    pub fn note_offline(&mut self, reason: String) {
        self.leave();
        self.absent = Some(Absent::Herdr);
        self.last_rejection = Some((reason, now_ms()));
        self.write_record();
    }

    /// Remember that cmux does not answer. What Herdr says meanwhile is read again
    /// when cmux is back.
    pub fn note_cmux_away(&mut self, reason: String) {
        self.leave();
        self.absent = Some(Absent::Cmux);
        self.last_rejection = Some((reason, now_ms()));
        self.write_record();
    }

    /// `doctor` shows the process that writes to cmux, not one that waits for it.
    pub fn show_record(&mut self, is_shown: bool) {
        if self.is_hidden != is_shown {
            return;
        }
        if !is_shown {
            self.remove_record();
        }
        self.is_hidden = !is_shown;
        self.may_replace = is_shown;
        self.write_record();
    }

    /// Remember that cmux now shows the current Herdr state.
    pub fn note_refresh(&mut self) {
        self.last_refresh_ms = Some(now_ms());
        self.write_record();
    }

    /// Remember how the dividers are kept the same, for `doctor`.
    pub fn note_dividers(&mut self, report: &Value) {
        if self.dividers != *report {
            self.dividers = report.clone();
            self.write_record();
        }
    }

    /// Remember two-way layout sync state and hidden viewer count, for `doctor`.
    pub fn note_layout(&mut self, report: &Value) {
        if self.layout != *report {
            self.layout = report.clone();
            self.write_record();
        }
    }

    fn note_rejection(&mut self, reason: String) {
        if self.last_rejection.as_ref().map(|(last, _)| last) != Some(&reason) {
            eprintln!("cmux-herdr watch: Herdr refused the event stream: {reason}");
        }
        self.last_rejection = Some((reason, now_ms()));
        self.absent = None;
        self.delay_retry();
        self.write_record();
    }

    fn delay_retry(&mut self) {
        self.next_attempt = Instant::now() + self.retry_delay;
        self.retry_delay = (self.retry_delay * 2).min(LAST_RETRY);
    }

    fn write_record(&mut self) {
        let mode = match (self.absent, self.is_open()) {
            (Some(Absent::Herdr), _) => "offline",
            (Some(Absent::Cmux), _) => "cmux_away",
            (None, true) => "stream",
            (None, false) => "polling",
        };
        let since = match self.state {
            Some((known, since)) if known == mode => since,
            _ => now_ms(),
        };
        self.state = Some((mode, since));
        let Some(path) = self.record_path.as_ref().filter(|_| !self.is_hidden) else {
            return;
        };
        // Another `watch` of the same Herdr keeps its record at the same path.
        let is_foreign = |record: &Value| {
            let pid = record["pid"].as_i64().unwrap_or(0);
            pid != i64::from(std::process::id()) && pid_alive(pid)
        };
        if !self.may_replace && read_record(path).as_ref().is_some_and(is_foreign) {
            return;
        }
        let record = json!({
            "pid": std::process::id(),
            "mode": mode,
            "since_ms": since,
            "status_panes": self.session.as_ref().map(|session| session.pane_ids().len()),
            "last_rejection": self.last_rejection.as_ref().map(|(reason, _)| reason),
            "last_rejection_ms": self.last_rejection.as_ref().map(|(_, at)| at),
            "last_refresh_ms": self.last_refresh_ms,
            "dividers": self.dividers,
            "layout": self.layout,
        });
        // The record is a diagnostic. A full disk must not stop the mirror.
        let _ = atomic_write(path, &record);
    }

    fn remove_record(&self) {
        let own = Some(i64::from(std::process::id()));
        if let Some(path) = &self.record_path {
            if read_record(path).is_some_and(|record| record["pid"].as_i64() == own) {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

impl Drop for EventStream {
    fn drop(&mut self) {
        self.remove_record();
    }
}

pub(crate) fn read_record(path: &Path) -> Option<Value> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

pub(crate) type SocketFile = (u64, u64, i64, i64);

/// Which socket file lies at the path now. A new file can get the inode of the
/// old one, so its time counts too.
pub(crate) fn find_socket_file() -> Option<SocketFile> {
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
    let Some(Value::Object(record)) =
        read_record(path).filter(|record| pid_alive(record["pid"].as_i64().unwrap_or(0)))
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
        "watch {} (since {}); last refresh {}",
        match mode {
            Some("stream") => "receives Herdr events",
            Some("offline") => "waits for Herdr, which does not answer",
            Some("cmux_away") => "waits for cmux, which does not answer",
            _ => "polls, it receives no Herdr events",
        },
        ago("since_ms"),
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
