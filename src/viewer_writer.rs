//! Who may change the viewers of one Herdr in one cmux workspace.
//!
//! The lease of the host does not cover this: two processes in different cmux
//! tabs have different hosts, and can still mirror the same Herdr into the same
//! workspace. The lease is the one from `handoff`, under a key of its own.

use crate::bridge::CmdOutput;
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
}

impl ViewerWriter {
    /// A `watch` that starts again, also after a restart of cmux, goes on in the
    /// workspace that it had under the same name.
    pub fn for_watch(workspace: Option<&str>) -> Self {
        let record =
            state::load_association_map(&SystemEnv, &state::collect_host_fingerprint(&SystemEnv));
        let is_known = workspace.is_some() && record["requested_workspace"].as_str() == workspace;
        let uuid = record["cmux_workspace_uuid"].as_str();
        let mut writer = Self::default();
        writer.workspace_uuid = uuid.filter(|_| is_known).map(str::to_string);
        writer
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
        SystemCmuxRunner.run(args, workspace)
    }
}
