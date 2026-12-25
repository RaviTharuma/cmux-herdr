//! Who may change the viewers of one Herdr in one cmux workspace.
//!
//! The lease of the host does not cover this: two processes in different cmux
//! tabs have different hosts, and can still mirror the same Herdr into the same
//! workspace. The lease is the one from `handoff`, under a key of its own.

use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::bridge::{self, CmdOutput};
use crate::handoff::{self, lease_ttl_ms, now_ms, WriterLease};
use crate::live;
use crate::mirror::{CmuxRunner, MirrorError, SystemCmuxRunner};
use crate::state::{self, SystemEnv};

/// The part of one `mirror` or `watch` run that outlives a projection.
#[derive(Default)]
pub struct ViewerWriter {
    lease: Option<WriterLease>,
    /// Another process took the lease over while this one hung.
    is_lost: bool,
    /// The lease of another process that this one waits for.
    waits_for: Option<WriterLease>,
    /// The cmux workspace that `watch` stays with: a ref names another one after
    /// a restart of cmux.
    pub workspace_uuid: Option<String>,
    /// Some tabs still wait for their viewer.
    pub has_left_tabs: bool,
    /// What `watch` said last about the tabs that stay without a viewer.
    pub left_notes: Vec<String>,
    /// True when `watch` owns this writer (`for_watch`).
    pub is_watch: bool,
    /// Ask `watch` to restore any hand-closed (`hidden`) viewers once.
    pub restore_hidden: bool,
    /// When a person asked for the viewers, so also tabs that were given up count.
    pub restore_asked_ms: Option<i64>,
    /// The newest request that was carried out.
    pub last_request_ms: i64,
    /// The first look at the request file is done: only that look may drop a
    /// request as too old, never a later one.
    has_read_request: bool,
    /// Herdr panes whose asked look failed with an error that said nothing about
    /// their tab. Only they are tried again, the other tabs got their answer.
    retried_panes: Vec<String>,
    /// When the request that they belong to was asked.
    retried_since_ms: i64,
}

/// How long a restore request counts as meant for the watch that starts after it:
/// long enough to restart a died one, short enough that a tab is probably still as
/// the person who asked saw it.
const ASKED_ORPHAN_MS: i64 = 600_000;

/// One file per cmux workspace: two watches that mirror the same Herdr into
/// different workspaces have a request each, and one does not overwrite the other.
fn request_path(workspace_uuid: Option<&str>) -> std::path::PathBuf {
    let socket = live::resolve_socket_path().unwrap_or_default();
    let endpoint = live::endpoint_hash(&socket);
    let workspace = workspace_uuid.unwrap_or("none");
    state::state_dir(&SystemEnv).join(format!("restore-request-{endpoint}-{workspace}.json"))
}

/// Ask the `watch` that writes to this cmux workspace to bring the viewers back.
pub fn request_restore(workspace_uuid: Option<&str>) -> std::io::Result<()> {
    let request = json!({"at_ms": now_ms(), "cmux_workspace_uuid": workspace_uuid});
    handoff::atomic_write(&request_path(workspace_uuid), &request)
}

fn load_request(workspace_uuid: Option<&str>) -> Value {
    let request = std::fs::read_to_string(request_path(workspace_uuid)).unwrap_or_default();
    serde_json::from_str(&request).unwrap_or_default()
}

impl ViewerWriter {
    /// A `watch` that starts again, also after a restart of cmux, goes on in the
    /// workspace that it had under the same name.
    pub fn for_watch(workspace: Option<&str>) -> Self {
        let record =
            state::load_association_map(&SystemEnv, &state::collect_host_fingerprint(&SystemEnv));
        // A number is a place, where another workspace can be by now.
        let is_name = workspace.is_some_and(|name| name.parse::<u32>().is_err());
        let is_known = is_name && record["requested_workspace"].as_str() == workspace;
        let uuid = record["cmux_workspace_uuid"].as_str();
        let mut writer = Self::default();
        writer.is_watch = true;
        writer.workspace_uuid = uuid.filter(|_| is_known).map(str::to_string);
        writer
    }

    /// Look whether `restore` asked for the viewers in this workspace. A process that
    /// waits leaves the request to the one that writes, until it takes over. A request
    /// predating this process is still honored: it was written because a person asked,
    /// and this run may be the first one that can carry it out. Only what was asked
    /// too long before this run started is left alone — a person can have typed in
    /// the tab since. Once a run honors requests, it honors them whenever they come:
    /// a slow turn must not drop one.
    pub fn read_request(&mut self) {
        let asked_ms = self.find_request().filter(|_| self.waits_for.is_none());
        // Only the first look of this run may judge a request too old: it can be
        // all that is left of a crash days ago, and a person can have typed in the
        // tab since. Once the run goes on, every request is honored whenever it
        // comes — a slow turn must not drop one.
        let is_orphaned = !self.has_read_request
            && asked_ms.is_some_and(|at_ms| now_ms() - at_ms > ASKED_ORPHAN_MS);
        if is_orphaned {
            let _ = std::fs::remove_file(request_path(self.workspace_uuid.as_deref()));
        }
        self.has_read_request = true;
        self.restore_asked_ms = asked_ms
            .filter(|_| !is_orphaned)
            .filter(|at_ms| *at_ms > self.last_request_ms);
    }

    /// When `restore` asked for this workspace.
    fn find_request(&self) -> Option<i64> {
        let request = load_request(self.workspace_uuid.as_deref());
        let is_here = request["cmux_workspace_uuid"].as_str() == self.workspace_uuid.as_deref();
        request["at_ms"].as_i64().filter(|_| is_here)
    }

    /// The panes that a failed asked look left to try again, while their request
    /// is younger than one that a new run would still honor. A clock set back
    /// ends them too.
    pub fn retried_panes(&self) -> &[String] {
        let age = now_ms() - self.retried_since_ms;
        if (0..=ASKED_ORPHAN_MS).contains(&age) {
            &self.retried_panes
        } else {
            &[]
        }
    }

    /// Note which tabs met an error. `asked_ms`: the request of this look, which
    /// starts a new set; without it only tried-again panes that failed once more stay.
    pub fn note_unsure(&mut self, unsure: &[String], asked_ms: Option<i64>) {
        if !self.is_watch {
            return;
        }
        if let Some(at_ms) = asked_ms {
            self.retried_panes = unsure.to_vec();
            self.retried_since_ms = at_ms;
        } else {
            self.retried_panes.retain(|pane| unsure.contains(pane));
        }
    }

    /// The request is carried out, or `restore` did the work itself. Nobody may do it
    /// again after a takeover: by then a person can have typed something in the tab.
    /// The file is read again right before it is removed, so a request written after
    /// the first look almost always stays for the next turn instead of being deleted
    /// unprocessed.
    pub fn finish_request(&mut self) {
        let asked_ms = self.restore_asked_ms.take().unwrap_or_else(now_ms);
        self.last_request_ms = asked_ms;
        if self.find_request().is_some_and(|at_ms| at_ms <= asked_ms) {
            let _ = std::fs::remove_file(request_path(self.workspace_uuid.as_deref()));
        }
    }

    /// Start a run. It may look at cmux without the lease, but `claim` comes before
    /// the first change.
    pub fn start_run(&mut self) {
        self.is_lost = false;
        self.waits_for = None;
    }

    /// Become the one that changes the viewers in this workspace. False when
    /// another process is.
    pub fn claim(&mut self, workspace_uuid: &str) -> Result<bool, MirrorError> {
        let socket = live::resolve_socket_path().unwrap_or_default();
        let endpoint = live::endpoint_hash(&socket);
        let key = format!("view-{endpoint}-{}", workspace_uuid.to_lowercase());
        let has_lease = |lease: &WriterLease| lease.fingerprint == key;
        if self.lease.as_ref().is_some_and(has_lease) && self.renew().is_ok() {
            return Ok(true);
        }
        self.release();
        self.start_run();
        self.lease = handoff::claim_plugin_writer(&key, &socket, &endpoint)
            .map_err(|error| MirrorError(format!("writer lease: {error}")))?;
        if self.lease.is_none() {
            self.wait_for(&key);
        }
        Ok(self.lease.is_some())
    }

    /// Leave the work to the process that has the lease with this key.
    pub fn wait_for(&mut self, key: &str) {
        self.release();
        let decision = handoff::resolve_writer(key, None, None);
        self.waits_for = decision.lease.filter(|_| decision.foreign_plugin);
    }

    /// The process that this one waits for.
    pub fn waits_for(&self) -> Option<i64> {
        self.waits_for.as_ref().map(|lease| lease.pid)
    }

    /// True as soon as the other process is gone or silent for too long.
    pub fn may_take_over(&self) -> bool {
        let is_held =
            |lease: &WriterLease| handoff::resolve_writer(&lease.fingerprint, None, None).yields();
        !self.waits_for.as_ref().is_some_and(is_held)
    }

    /// Keep the lease. An error when it went to another process, because this one
    /// hung or the computer slept.
    pub fn renew(&mut self) -> Result<(), MirrorError> {
        if self.is_lost {
            return Err(MirrorError("the lease to change cmux is lost".into()));
        }
        let Some(lease) = &self.lease else {
            return Ok(());
        };
        if (0..lease_ttl_ms() / 3).contains(&(now_ms() - lease.heartbeat_ms)) {
            return Ok(());
        }
        self.lease = handoff::heartbeat_writer(lease, "", "")
            .map_err(|error| MirrorError(format!("writer lease: {error}")))?;
        self.is_lost = self.lease.is_none();
        self.renew()
    }

    pub fn release(&mut self) {
        if let Some(lease) = self.lease.take() {
            handoff::release_writer(&lease);
        }
    }
}

impl Drop for ViewerWriter {
    fn drop(&mut self) {
        self.release();
    }
}

/// Asks for the lease before every cmux command, so that a process that hung in
/// the middle of its work does not go on next to the one that took over.
impl CmuxRunner for ViewerWriter {
    fn run(&mut self, args: &[String], workspace: Option<&str>) -> Result<CmdOutput, MirrorError> {
        self.renew()?;
        let Some(lease) = self.lease.clone() else {
            return SystemCmuxRunner.run(args, workspace);
        };
        // A slow command is no hang: the lease stays alive while cmux works, or a
        // waiting watch takes over from one that is still running. A stopped
        // process stops this thread too, and still loses the lease.
        let (output, lease) = std::thread::scope(|scope| {
            let (done, is_done) = mpsc::channel::<()>();
            let beat = scope.spawn(move || keep_alive(lease, is_done));
            let output = SystemCmuxRunner.run(args, workspace);
            drop(done);
            (output, beat.join().ok().flatten())
        });
        self.is_lost = lease.is_none();
        self.lease = lease;
        output
    }
}

/// Heartbeat the lease until `is_done` hangs up. None when another process took it.
/// The beat stops a little after the command timeout: a command that never returns
/// then loses the lease like a hung process, instead of holding it forever.
fn keep_alive(mut lease: WriterLease, is_done: mpsc::Receiver<()>) -> Option<WriterLease> {
    let give_up = Instant::now() + bridge::DEFAULT_TIMEOUT + Duration::from_secs(5);
    loop {
        if Instant::now() >= give_up {
            // No more beats; the next `renew` finds out whether it was taken over.
            let _ = is_done.recv();
            return Some(lease);
        }
        let age = now_ms() - lease.heartbeat_ms;
        let wait = (lease_ttl_ms() / 3 - age).max(100) as u64;
        if is_done.recv_timeout(Duration::from_millis(wait)) != Err(RecvTimeoutError::Timeout) {
            return Some(lease);
        }
        match handoff::heartbeat_writer(&lease, "", "") {
            Ok(Some(renewed)) => lease = renewed,
            Ok(None) => return None,
            // The next beat tries again; `renew` reports a lasting failure.
            Err(_) => {}
        }
    }
}
