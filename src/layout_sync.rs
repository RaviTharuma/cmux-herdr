//! Two-way layout structure sync between cmux and Herdr while `watch` runs.
//!
//! Covers:
//! - Hand-closed viewers: remember `hidden: true` instead of killing the Herdr pane or
//!   fighting the person by recreating the viewer immediately. Restored by `mirror` or
//!   `watch --restore-hidden`.
//! - Reordered viewer tabs: compare each cmux pane's viewer tab order against the last
//!   agreed order (`tab_index` baseline) and move Herdr tabs with `tab.move` (`insert_index`
//!   gap semantics). Herdr wins conflicts.
//! - Opt-in splits (`--cmux-splits`, off by default): an idle shell split next to a
//!   viewer creates one Herdr pane (`pane.split` with `focus: false`) and respawns that
//!   idle shell as the viewer. Uncertain writes re-read Herdr before acting so a split
//!   never creates two panes.
//! - Tab renames in cmux are intentionally left one-way because cmux `surface.list` and
//!   `system.tree` expose a single `title` string for both user renames and terminal
//!   escape sequences.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use crate::bridge;
use crate::divider::read_layout;
use crate::event_stream::{find_socket_file, read_record, SocketFile};
use crate::handoff::{now_ms, pid_alive};
use crate::layout::LayoutNode;
use crate::mirror::{
    cmux_json_once, launch_surface_with, load_mirrors, save_mirrors, viewer_socket, with_both_ids,
    CmuxRunner, DesiredMirror, MirrorError,
};
use crate::model::{Pane, Snapshot};
use crate::plain_shell::ShellFinder;
use crate::state::{self, SystemEnv};
use crate::viewer_writer::ViewerWriter;
use crate::viewers::{self, viewer_surface, Listing};

const PAUSE: Duration = Duration::from_secs(1);
const IDLE_PAUSE: Duration = Duration::from_secs(3);
const IDLE_AFTER: Duration = Duration::from_secs(60);
const SLOW_PAUSE: Duration = Duration::from_secs(5);

#[derive(Default)]
pub struct LayoutSync {
    is_enabled: bool,
    adopt_splits: bool,
    next_look: Option<Instant>,
    last_change: Option<Instant>,
    last_seen: Option<Value>,
    herdr_file: Option<SocketFile>,
    is_refused: bool,
    has_asked: bool,
    /// cmux surfaces from `--cmux-splits` that should not be probed/adopted again
    /// (already busy, refused, or uncertain write confirmed not present).
    ignored_splits: HashSet<String>,
    /// An uncertain `pane.split` waiting for Herdr re-read before deciding whether
    /// it landed.
    pending_split: Option<PendingSplit>,
    /// `tab.move` write whose reply was lost; next look adopts Herdr's state instead
    /// of re-sending.
    uncertain_order: bool,
    pub report: Value,
}

#[derive(Clone)]
struct PendingSplit {
    surface_id: String,
    target_pane_id: String,
    tab_id: String,
    known_panes: HashSet<String>,
}

#[derive(Default)]
struct LayoutFindings {
    needs_projection: bool,
    has_changed: bool,
    is_open: bool,
}

impl LayoutSync {
    pub fn new(is_enabled: bool, adopt_splits: bool) -> Self {
        let now = Instant::now();
        let report = if is_enabled {
            Value::Null
        } else {
            describe_one_way(true, "--pills-only / dry-run")
        };
        Self {
            is_enabled,
            adopt_splits,
            next_look: Some(now),
            last_change: Some(now),
            last_seen: None,
            herdr_file: None,
            is_refused: false,
            has_asked: false,
            ignored_splits: HashSet::new(),
            pending_split: None,
            uncertain_order: false,
            report,
        }
    }

    pub fn limit_wait(&self, wait: Duration) -> Duration {
        let Some(next) = self.next_look else {
            return wait;
        };
        let rest = next.checked_duration_since(Instant::now());
        rest.filter(|rest| self.is_enabled && !rest.is_zero())
            .map_or(wait, |rest| wait.min(rest))
    }

    /// Whether a look is due right now, for sharing one `tree` read in a turn.
    pub fn is_due(&self) -> bool {
        self.is_enabled && self.next_look.is_some_and(|next| Instant::now() >= next)
    }

    /// Whether a change this sync started is not finished: a split whose answer never
    /// came, or a reorder with a lost reply. Then it cannot wait for a slowed down
    /// shared look and reads on its own.
    pub fn has_open_work(&self) -> bool {
        self.is_enabled && (self.pending_split.is_some() || self.uncertain_order)
    }

    pub fn note_projection(&mut self) {
        self.last_seen = None;
        self.last_change = Some(Instant::now());
    }

    /// Compare cmux layout structure against Herdr when it is time. True when
    /// cmux needs a follow-up projection.
    pub fn look(&mut self, cmux: &mut ViewerWriter) -> bool {
        if self.next_look.is_some_and(|next| Instant::now() < next) {
            return false;
        }
        self.look_shared(cmux, None)
    }

    /// The same look with a tree the caller already read in this turn, so one turn
    /// of `watch` costs cmux one `tree` read and not one for each sync. The caller
    /// reads the tree on the shared schedule, so this look is not gated on its own.
    pub fn look_with_tree(&mut self, cmux: &mut ViewerWriter, tree: &Value) -> bool {
        self.look_shared(cmux, Some(tree))
    }

    fn look_shared(&mut self, cmux: &mut ViewerWriter, shared_tree: Option<&Value>) -> bool {
        if !self.is_enabled {
            return false;
        }
        let (pause, needs_projection) = match self.compare(cmux, shared_tree) {
            Ok(found) => found,
            Err(error) => {
                self.last_seen = None;
                self.report = json!({
                    "state": "paused",
                    "reason": error.0,
                    "hidden": count_hidden_from_disk(),
                });
                (SLOW_PAUSE, false)
            }
        };
        let is_repeated = needs_projection && self.has_asked;
        self.has_asked = needs_projection;
        self.next_look = Some(Instant::now() + if is_repeated { SLOW_PAUSE } else { pause });
        needs_projection
    }

    /// The workspace part of one `tree` answer, for sharing one read in a turn.
    pub fn read_tree(cmux: &mut ViewerWriter) -> Result<Value, MirrorError> {
        let Some(uuid) = cmux.workspace_uuid.clone() else {
            return Err(MirrorError("no cmux workspace yet".into()));
        };
        cmux_json_once(cmux, &with_both_ids("tree"), Some(&uuid))
    }

    fn compare(
        &mut self,
        cmux: &mut ViewerWriter,
        shared_tree: Option<&Value>,
    ) -> Result<(Duration, bool), MirrorError> {
        let nothing = Ok((SLOW_PAUSE, false));
        let herdr_file = find_socket_file();
        let is_new_herdr = self.herdr_file.is_some() && self.herdr_file != herdr_file;
        let Some(uuid) = cmux.workspace_uuid.clone() else {
            return nothing;
        };
        let owned_tree;
        let tree = match shared_tree {
            Some(tree) => tree,
            None => {
                owned_tree = cmux_json_once(cmux, &with_both_ids("tree"), Some(&uuid))?;
                &owned_tree
            }
        };
        let windows = tree["windows"].as_array().into_iter().flatten();
        let mut workspaces = windows
            .filter_map(|window| window["workspaces"].as_array())
            .flatten();
        let Some(workspace) = workspaces.find(|workspace| workspace["id"] == *uuid) else {
            return nothing;
        };
        let last_change = self.last_change.get_or_insert_with(Instant::now);
        let pause = if workspace["selected"] == false {
            SLOW_PAUSE
        } else if last_change.elapsed() > IDLE_AFTER {
            IDLE_PAUSE
        } else {
            PAUSE
        };
        // A divider move changes only ratios in this answer, and ratios are the
        // divider sync's part: without this the drag would re-run the whole structure
        // comparison every second and slow the loop down for nothing.
        let structure = structure_without_ratios(workspace);
        if !self.is_refused
            && self.pending_split.is_none()
            && self.last_seen.as_ref() == Some(&structure)
            && !is_new_herdr
        {
            return Ok((pause, false));
        }
        self.last_seen = None;

        let Some(layout_raw) = workspace.get("layout") else {
            let reason = "this cmux does not report its layout (0.64.23 and later do)";
            self.report = describe_one_way(false, reason);
            self.is_refused = true;
            return nothing;
        };
        let Some(cmux_layout) = read_layout(layout_raw) else {
            return Err(MirrorError(
                "cmux does not report the layout while a Dock is open".into(),
            ));
        };

        let snapshot = bridge::fetch_snapshot(&mut bridge::herdr_api())
            .map_err(|error| MirrorError(error.to_string()))?;
        let mut mirrors = load_mirrors();
        let viewers = mirrors
            .as_object_mut()
            .expect("load_mirrors gives an object");
        let before = viewers.clone();
        let hidden_count = viewers.values().filter(|entry| is_hidden(entry)).count();

        if self.is_refused && !is_new_herdr {
            self.report["hidden"] = json!(hidden_count);
            return nothing;
        }
        if is_new_herdr {
            self.is_refused = false;
            self.pending_split = None;
            self.uncertain_order = false;
        }

        let mut findings = LayoutFindings::default();
        if !self.is_refused {
            self.sync_hidden(cmux, &uuid, workspace, &snapshot, viewers, &mut findings)?;
            let mut has_stale_terminal = false;
            for (pane_id, entry) in viewers.iter_mut() {
                if terminal_id_changed(entry, &snapshot, pane_id) {
                    if let Some(pane) = snapshot.panes.iter().find(|p| p.pane_id == *pane_id) {
                        if let Some(tid) = pane_terminal_id(pane) {
                            entry["terminal_id"] = json!(tid);
                        }
                    }
                    has_stale_terminal = true;
                }
            }
            if has_stale_terminal {
                // Saved state came from before a Herdr restart or reused pane id:
                // clear baseline tab_index so Herdr's current tab order wins on cmux
                // instead of pushing stale cmux changes back into the reused pane id.
                for entry in viewers.values_mut() {
                    if let Some(obj) = entry.as_object_mut() {
                        obj.insert("tab_index".into(), Value::Null);
                    }
                }
                findings.needs_projection = true;
            } else {
                self.sync_order(workspace, &snapshot, viewers, is_new_herdr, &mut findings)?;
                if !self.is_refused && self.adopt_splits {
                    self.sync_splits(
                        cmux,
                        &uuid,
                        workspace,
                        &cmux_layout,
                        &snapshot,
                        viewers,
                        &mut findings,
                    )?;
                }
            }
        }

        let changed = *viewers != before;
        let hidden_count = viewers.values().filter(|entry| is_hidden(entry)).count();
        if changed {
            save_mirrors(&mirrors, Some(&uuid))?;
        }
        self.herdr_file = herdr_file;
        if findings.has_changed || findings.needs_projection {
            self.last_change = Some(Instant::now());
        }
        if !findings.is_open && !findings.needs_projection && self.pending_split.is_none() {
            self.last_seen = Some(structure);
        }
        if !self.is_refused {
            self.report = json!({
                "state": "both_ways",
                "hidden": hidden_count,
                "adopt_splits": self.adopt_splits,
            });
        } else {
            self.report["hidden"] = json!(hidden_count);
        }
        Ok((pause, findings.needs_projection))
    }

    fn sync_hidden(
        &mut self,
        cmux: &mut ViewerWriter,
        workspace_uuid: &str,
        workspace: &Value,
        snapshot: &Snapshot,
        viewers: &mut Map<String, Value>,
        findings: &mut LayoutFindings,
    ) -> Result<(), MirrorError> {
        // Verify full listing (no missing panes/surfaces) and same cmux boot before
        // treating a missing surface as closed by hand.
        let Some(panes) = workspace["panes"].as_array() else {
            return Ok(());
        };
        let mut live_ids = HashSet::new();
        for pane in panes {
            let Some(surfaces) = pane["surfaces"].as_array() else {
                return Ok(());
            };
            for surface in surfaces {
                if let Some(id) = surface["id"].as_str() {
                    live_ids.insert(id.to_string());
                }
                if let Some(reference) = surface["ref"].as_str() {
                    live_ids.insert(reference.to_string());
                }
            }
        }
        let boot_id = viewers::read_boot_id(cmux).ok().flatten();
        let active_panes: HashSet<&str> = snapshot
            .panes
            .iter()
            .map(|pane| pane.pane_id.as_str())
            .collect();
        for (pane_id, entry) in viewers.iter_mut() {
            if !active_panes.contains(pane_id.as_str()) || is_hidden(entry) || is_left_entry(entry)
            {
                continue;
            }
            let Some(surface) = viewer_surface(entry) else {
                continue;
            };
            if live_ids.contains(surface) {
                continue;
            }
            let stored_boot = entry["cmux_boot_id"].as_str();
            let same_boot = match (stored_boot, boot_id.as_deref()) {
                (Some(before), Some(now)) => before == now,
                (None, None) => entry.get("cmux_boot_id").is_some(),
                _ => false,
            };
            if same_boot {
                // Re-read the workspace once to rule out a startup transient, then the
                // whole of cmux: a surface in another workspace (moved there, or the
                // workspace of the plugin moved by its place) is still alive, not closed.
                let listing = viewers::read_listing(cmux, Some(workspace_uuid))?;
                if listing.live_ids.contains(surface) {
                    continue;
                }
                // A failed or empty global read is no proof of a close: hide nothing.
                if let Ok(global) = viewers::read_global_surface_ids(cmux) {
                    if !global.is_empty() && !global.contains(surface) {
                        entry["hidden"] = json!(true);
                        entry["hidden_ms"] = json!(now_ms());
                        findings.has_changed = true;
                    }
                }
            }
        }
        Ok(())
    }

    fn sync_order(
        &mut self,
        workspace: &Value,
        snapshot: &Snapshot,
        viewers: &mut Map<String, Value>,
        is_new_herdr: bool,
        findings: &mut LayoutFindings,
    ) -> Result<(), MirrorError> {
        let desired_tabs = ordered_herdr_tabs(snapshot);
        if desired_tabs.len() < 2 {
            return Ok(());
        }
        let mut baseline_tabs: Vec<String> = Vec::new();
        for tab_id in &desired_tabs {
            let Some((pane_id, entry)) = root_entry_for_tab(viewers, tab_id) else {
                // New or unmirrored tab: projection must settle first.
                return Ok(());
            };
            if is_hidden(entry) || is_left_entry(entry) {
                continue;
            }
            if entry["terminal_id"].is_null() {
                // An older version noted this order, maybe before cmux had it.
                return Ok(());
            }
            if terminal_id_changed(entry, snapshot, pane_id) {
                // Herdr restarted / reused pane id: let projection adopt first,
                // and force Herdr's current order to win over stale cmux order.
                findings.needs_projection = true;
                return Ok(());
            }
            let Some(tab_index) = entry["tab_index"].as_i64() else {
                return Ok(());
            };
            baseline_tabs.push(format!("{tab_index:08}\0{tab_id}"));
        }
        baseline_tabs.sort();
        let baseline_order: Vec<String> = baseline_tabs
            .into_iter()
            .filter_map(|item| item.split_once('\0').map(|(_, id)| id.to_string()))
            .collect();
        if baseline_order.len() < 2 {
            return Ok(());
        }

        let live_herdr_order: Vec<String> = desired_tabs
            .iter()
            .filter(|tab_id| baseline_order.contains(tab_id))
            .cloned()
            .collect();

        if self.uncertain_order {
            self.uncertain_order = false;
            adopt_tab_order(viewers, &live_herdr_order);
            findings.has_changed = true;
            if live_herdr_order != baseline_order {
                findings.needs_projection = true;
            }
            return Ok(());
        }

        if is_new_herdr {
            return Ok(());
        }

        let Some(cmux_order) = cmux_viewer_tab_order(workspace, viewers, &baseline_order) else {
            return Ok(());
        };
        if cmux_order == baseline_order {
            return Ok(());
        }
        // Order conflict or Herdr moved first: Herdr wins.
        if live_herdr_order != baseline_order {
            findings.needs_projection = true;
            return Ok(());
        }
        if cmux_order == live_herdr_order {
            adopt_tab_order(viewers, &cmux_order);
            findings.has_changed = true;
            return Ok(());
        }

        // Only cmux changed relative to baseline -> apply tab.move to Herdr.
        let mut current = live_herdr_order.clone();
        for (target_pos, wanted_tab) in cmux_order.iter().enumerate() {
            let Some(current_pos) = current.iter().position(|tab_id| tab_id == wanted_tab) else {
                continue;
            };
            if current_pos == target_pos {
                continue;
            }
            // Herdr `tab.move` `insert_index` is the gap before removal.
            let insert_index = if target_pos > current_pos {
                target_pos + 1
            } else {
                target_pos
            };
            let params = json!({"tab_id": wanted_tab, "insert_index": insert_index});
            match bridge::herdr_api().call("tab.move", params, true) {
                Ok(_) => {
                    let moved = current.remove(current_pos);
                    current.insert(target_pos, moved);
                    findings.has_changed = true;
                }
                Err(error) if error.is_uncertain => {
                    self.uncertain_order = true;
                    findings.is_open = true;
                    findings.has_changed = true;
                    return Ok(());
                }
                Err(error) if error.message.contains("unknown variant") => {
                    let reason = "this Herdr cannot move a tab on request";
                    eprintln!("cmux-herdr watch: {reason}; tabs reordered in cmux stay different in Herdr");
                    self.report = describe_one_way(false, reason);
                    self.is_refused = true;
                    return Ok(());
                }
                Err(error) => return Err(MirrorError(error.message)),
            }
        }
        adopt_tab_order(viewers, &cmux_order);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn sync_splits(
        &mut self,
        cmux: &mut ViewerWriter,
        workspace_uuid: &str,
        workspace: &Value,
        cmux_layout: &LayoutNode,
        snapshot: &Snapshot,
        viewers: &mut Map<String, Value>,
        findings: &mut LayoutFindings,
    ) -> Result<(), MirrorError> {
        if let Some(pending) = self.pending_split.take() {
            let current_panes: HashSet<String> = snapshot
                .panes
                .iter()
                .filter(|pane| pane.tab_id == pending.tab_id)
                .map(|pane| pane.pane_id.clone())
                .collect();
            let created: Vec<&Pane> = snapshot
                .panes
                .iter()
                .filter(|pane| {
                    pane.tab_id == pending.tab_id && !pending.known_panes.contains(&pane.pane_id)
                })
                .collect();
            if created.len() == 1 && current_panes.contains(&pending.target_pane_id) {
                let new_pane = created[0];
                if self.adopt_surface_as_pane(
                    cmux,
                    workspace_uuid,
                    &pending.surface_id,
                    new_pane,
                    false,
                    viewers,
                )? {
                    findings.has_changed = true;
                }
                return Ok(());
            }
            // Uncertain `pane.split` did not create a pane (or topology changed): never blind-repeat.
            // More than one new pane in the same window cannot be told apart, so
            // none of them is closed: closing somebody else's pane is worse than
            // one pane too many.
            self.ignored_splits.insert(pending.surface_id);
            return Ok(());
        }

        let live_surfaces = collect_live_surfaces(workspace);
        let mapped_surfaces: HashMap<String, String> = viewers
            .iter()
            .filter(|(_, entry)| !is_hidden(entry) && !is_left_entry(entry))
            .filter_map(|(pane_id, entry)| {
                let surface = viewer_surface(entry)?;
                let uuid = live_surfaces
                    .get(surface)
                    .cloned()
                    .unwrap_or_else(|| surface.to_string());
                Some((uuid, pane_id.clone()))
            })
            .collect();

        // Find unmapped single-surface panes adjacent to a viewer pane in `cmux_layout`.
        // Note: the first cmux pane also holds the host surface ("surface:1") alongside the
        // first viewer ("surface:2"), so a pane with a single mapped viewer surface counts even
        // when the user's host surface is in the same pane.
        let cmux_panes = workspace["panes"].as_array().map_or(&[][..], Vec::as_slice);
        let mut pane_to_viewer: HashMap<&str, &str> = HashMap::new();
        let mut candidate_pane_surfaces: HashMap<&str, &str> = HashMap::new();
        for pane in cmux_panes {
            let Some(cmux_pane_id) = pane["id"].as_str() else {
                continue;
            };
            let surfaces = pane["surfaces"].as_array().map_or(&[][..], Vec::as_slice);
            let mapped: Vec<&str> = surfaces
                .iter()
                .filter_map(|surface| surface["id"].as_str())
                .filter_map(|id| mapped_surfaces.get(id).map(String::as_str))
                .collect();
            if let Some(selected) = surfaces
                .iter()
                .find(|surface| surface["selected"] == json!(true))
                .and_then(|surface| surface["id"].as_str())
                .and_then(|id| mapped_surfaces.get(id).map(String::as_str))
            {
                pane_to_viewer.insert(cmux_pane_id, selected);
            } else if mapped.len() == 1 {
                pane_to_viewer.insert(cmux_pane_id, mapped[0]);
            } else if mapped.is_empty() && surfaces.len() == 1 {
                if let Some(surface_id) = surfaces[0]["id"].as_str() {
                    if !self.ignored_splits.contains(surface_id) {
                        candidate_pane_surfaces.insert(cmux_pane_id, surface_id);
                    }
                }
            }
        }

        if candidate_pane_surfaces.is_empty() {
            return Ok(());
        }

        let candidates =
            find_adjacent_splits(cmux_layout, &pane_to_viewer, &candidate_pane_surfaces);
        if candidates.is_empty() {
            return Ok(());
        }

        let listing = viewers::read_listing(cmux, Some(workspace_uuid))?;
        let mut finder = ShellFinder::default();
        for candidate in candidates {
            let Some(herdr_pane) = snapshot
                .panes
                .iter()
                .find(|pane| pane.pane_id == candidate.viewer_pane_id)
            else {
                continue;
            };
            let Some(viewer_entry) = viewers.get(&candidate.viewer_pane_id) else {
                continue;
            };
            if terminal_id_changed(viewer_entry, snapshot, &candidate.viewer_pane_id) {
                // Stale viewer entry after Herdr restart/reuse: do not act on this split
                // against the reused pane id, and mark the split ignored until the user
                // opens a new split against the refreshed pane.
                self.ignored_splits.insert(candidate.new_surface_id);
                findings.needs_projection = true;
                continue;
            }
            if !listing.is_plain_idle_shell(&candidate.new_surface_id) {
                self.ignored_splits.insert(candidate.new_surface_id);
                continue;
            }
            if finder
                .check_is_free(cmux, &candidate.new_surface_id, true)
                .is_err()
            {
                self.ignored_splits.insert(candidate.new_surface_id);
                continue;
            }

            let known_panes: HashSet<String> = snapshot
                .panes
                .iter()
                .filter(|pane| pane.tab_id == herdr_pane.tab_id)
                .map(|pane| pane.pane_id.clone())
                .collect();
            let params = json!({
                "target_pane_id": candidate.viewer_pane_id,
                "direction": candidate.direction,
                "focus": false,
            });
            match bridge::herdr_api().call("pane.split", params, true) {
                Ok(outcome) => {
                    let new_pane_id = outcome.result["pane"]["pane_id"]
                        .as_str()
                        .or_else(|| outcome.result["pane_id"].as_str())
                        .map(str::to_string);
                    let Some(new_pane_id) = new_pane_id else {
                        self.ignored_splits.insert(candidate.new_surface_id);
                        continue;
                    };
                    // Re-check before respawning in case the person started typing mid-call.
                    if finder
                        .check_is_free(cmux, &candidate.new_surface_id, true)
                        .is_err()
                    {
                        // The pane was already created on Herdr. Nothing in cmux
                        // shows it, so the projection would bring it up as a
                        // viewer the person never asked for: close it again.
                        close_unused_pane(&new_pane_id);
                        self.ignored_splits.insert(candidate.new_surface_id);
                        continue;
                    }
                    let new_pane = Pane {
                        pane_id: new_pane_id.clone(),
                        tab_id: herdr_pane.tab_id.clone(),
                        workspace_id: herdr_pane.workspace_id.clone(),
                        agent: None,
                        agent_status: "unknown".into(),
                        label: None,
                        cwd: None,
                        focused: false,
                        terminal_title: None,
                        agent_session_path: None,
                        agent_session_id: None,
                        agent_session_kind: None,
                        revision: None,
                        raw: outcome.result["pane"].clone(),
                    };
                    if self.adopt_surface_as_pane(
                        cmux,
                        workspace_uuid,
                        &candidate.new_surface_id,
                        &new_pane,
                        true,
                        viewers,
                    )? {
                        findings.has_changed = true;
                    }
                }
                Err(error) if error.is_uncertain => {
                    self.pending_split = Some(PendingSplit {
                        surface_id: candidate.new_surface_id,
                        target_pane_id: candidate.viewer_pane_id,
                        tab_id: herdr_pane.tab_id.clone(),
                        known_panes,
                    });
                    findings.is_open = true;
                    findings.has_changed = true;
                    return Ok(());
                }
                Err(error) if error.message.contains("unknown variant") => {
                    let reason = "this Herdr cannot split a pane on request";
                    eprintln!("cmux-herdr watch: {reason}; splits made in cmux stay separate");
                    self.report = describe_one_way(false, reason);
                    self.is_refused = true;
                    return Ok(());
                }
                Err(error) => return Err(MirrorError(error.message)),
            }
        }
        Ok(())
    }

    /// `is_ours`: Herdr named this pane in its answer to our split.
    fn adopt_surface_as_pane<R: CmuxRunner>(
        &mut self,
        runner: &mut R,
        workspace_uuid: &str,
        surface_uuid: &str,
        pane: &Pane,
        is_ours: bool,
        viewers: &mut Map<String, Value>,
    ) -> Result<bool, MirrorError> {
        let mut finder = ShellFinder::default();
        if finder.check_is_free(runner, surface_uuid, true).is_err() {
            // Same as above: nothing in cmux may show this pane, so it is
            // closed again instead of becoming an unasked-for viewer. After a
            // lost answer the new pane can be somebody else's: it stays.
            if is_ours {
                close_unused_pane(&pane.pane_id);
            }
            self.ignored_splits.insert(surface_uuid.to_string());
            return Ok(false);
        }
        let focus_before = crate::mirror::focused_surface_ids(runner, Some(workspace_uuid));
        let title = pane
            .label
            .as_deref()
            .filter(|label| !label.is_empty())
            .unwrap_or(&pane.pane_id);
        let command = crate::mirror::attach_command(&pane.pane_id);
        launch_surface_with(runner, surface_uuid, title, &command, Some(workspace_uuid))?;
        crate::mirror::restore_focus_with(
            runner,
            surface_uuid,
            &focus_before,
            None,
            Some(workspace_uuid),
        );
        let boot_id = viewers::read_boot_id(runner).ok().flatten();
        let entry = json!({
            "pane_id": pane.pane_id,
            "tab_id": pane.tab_id,
            "role": "split",
            "title": title,
            "key": crate::mirror::mirror_key_for_pane(&pane.pane_id),
            "cmux_surface_id": surface_uuid,
            "cmux_surface_uuid": surface_uuid,
            "cmux_boot_id": boot_id,
            "terminal_id": pane_terminal_id(pane),
            "herdr_socket": viewer_socket(),
            "focused": false,
        });
        viewers.insert(pane.pane_id.clone(), entry);
        Ok(true)
    }
}

struct SplitCandidate {
    viewer_pane_id: String,
    new_surface_id: String,
    direction: &'static str,
}

fn find_adjacent_splits(
    node: &LayoutNode,
    pane_to_viewer: &HashMap<&str, &str>,
    candidates: &HashMap<&str, &str>,
) -> Vec<SplitCandidate> {
    let mut found = Vec::new();
    collect_adjacent_splits(node, pane_to_viewer, candidates, &mut found);
    found
}

fn collect_adjacent_splits(
    node: &LayoutNode,
    pane_to_viewer: &HashMap<&str, &str>,
    candidates: &HashMap<&str, &str>,
    found: &mut Vec<SplitCandidate>,
) {
    let [first, second] = node.children.as_slice() else {
        return;
    };
    if let (Some(first_id), Some(second_id)) = (
        first.pane_id.as_deref().filter(|_| first.kind == "pane"),
        second.pane_id.as_deref().filter(|_| second.kind == "pane"),
    ) {
        if let (Some(viewer), Some(new_surface)) =
            (pane_to_viewer.get(first_id), candidates.get(second_id))
        {
            found.push(SplitCandidate {
                viewer_pane_id: (*viewer).to_string(),
                new_surface_id: (*new_surface).to_string(),
                direction: if node.kind == "horizontal" {
                    "right"
                } else {
                    "down"
                },
            });
            return;
        }
        if let (Some(new_surface), Some(viewer)) =
            (candidates.get(first_id), pane_to_viewer.get(second_id))
        {
            found.push(SplitCandidate {
                viewer_pane_id: (*viewer).to_string(),
                new_surface_id: (*new_surface).to_string(),
                direction: if node.kind == "horizontal" {
                    "left"
                } else {
                    "up"
                },
            });
            return;
        }
    }
    collect_adjacent_splits(first, pane_to_viewer, candidates, found);
    collect_adjacent_splits(second, pane_to_viewer, candidates, found);
}

fn collect_live_surfaces(workspace: &Value) -> HashMap<String, String> {
    let mut found = HashMap::new();
    for pane in workspace["panes"].as_array().into_iter().flatten() {
        for surface in pane["surfaces"].as_array().into_iter().flatten() {
            let Some(uuid) = surface["id"].as_str() else {
                continue;
            };
            found.insert(uuid.to_string(), uuid.to_string());
            if let Some(reference) = surface["ref"].as_str() {
                found.insert(reference.to_string(), uuid.to_string());
            }
        }
    }
    found
}

pub(crate) fn is_hidden(entry: &Value) -> bool {
    entry["hidden"] == json!(true)
}

/// The workspace answer with every divider ratio taken out: surfaces, their order and
/// the split structure stay, a drag in cmux does not. Layout sync compares this so a
/// pure divider move — the divider sync's own part — does not re-run its comparison.
fn structure_without_ratios(workspace: &Value) -> Value {
    fn strip(node: &Value) -> Value {
        if let Some(children) = node.get("children").and_then(Value::as_array) {
            let mut stripped = node.clone();
            if let Some(object) = stripped.as_object_mut() {
                object.remove("split");
                object.remove("frame");
                object.remove("rect");
            }
            let children: Vec<Value> = children.iter().map(strip).collect();
            stripped["children"] = json!(children);
            return stripped;
        }
        node.clone()
    }
    let mut structure = workspace.clone();
    if let Some(object) = structure.as_object_mut() {
        if let Some(layout) = object.get("layout").cloned() {
            object.insert("layout".into(), strip(&layout));
        }
    }
    structure
}

fn is_left_entry(entry: &Value) -> bool {
    entry["is_left"] == json!(true)
}

pub(crate) fn pane_terminal_id(pane: &Pane) -> Option<&str> {
    pane.raw["terminal_id"].as_str().filter(|id| !id.is_empty())
}

fn terminal_id_changed(entry: &Value, snapshot: &Snapshot, pane_id: &str) -> bool {
    let Some(stored) = entry["terminal_id"].as_str().filter(|id| !id.is_empty()) else {
        return false;
    };
    let Some(pane) = snapshot.panes.iter().find(|pane| pane.pane_id == pane_id) else {
        return false;
    };
    pane_terminal_id(pane).is_some_and(|current| current != stored)
}

/// Mark viewers whose cmux surface disappeared from the whole of cmux while the same
/// cmux boot was still running as `hidden` so `watch` does not recreate them
/// immediately and never closes their Herdr panes. `global_ids` must cover every
/// workspace: a viewer the person moved elsewhere is still alive, not closed.
pub(crate) fn mark_hand_closed(
    entries: &mut Map<String, Value>,
    desired: &[DesiredMirror],
    listing: &Listing,
    global_ids: &HashSet<String>,
    boot_id: Option<&str>,
    restore_hidden: bool,
) {
    if restore_hidden {
        clear_hidden(entries);
        return;
    }
    let desired_ids: HashSet<&str> = desired.iter().map(|item| item.pane_id.as_str()).collect();
    for (pane_id, entry) in entries.iter_mut() {
        if !desired_ids.contains(pane_id.as_str()) {
            continue;
        }
        if is_hidden(entry) || is_left_entry(entry) {
            continue;
        }
        let Some(surface) = viewer_surface(entry) else {
            continue;
        };
        if listing.live_ids.contains(surface) || global_ids.contains(surface) {
            continue;
        }
        // Only a surface missing in the SAME cmux run (or when this cmux has no boot_id
        // and the entry never had one) is a hand-close. A boot change means cmux
        // restarted/crashed and lost the tab before autosave — let projection restore it.
        let stored_boot = entry["cmux_boot_id"].as_str();
        let same_boot = match (stored_boot, boot_id) {
            (Some(before), Some(now)) => before == now,
            (None, None) => entry.get("cmux_boot_id").is_some(),
            _ => false,
        };
        if !same_boot {
            continue;
        }
        entry["hidden"] = json!(true);
        entry["hidden_ms"] = json!(now_ms());
    }
}

pub(crate) fn clear_hidden(entries: &mut Map<String, Value>) {
    for entry in entries.values_mut() {
        if is_hidden(entry) {
            if let Some(object) = entry.as_object_mut() {
                object.remove("hidden");
                object.remove("hidden_ms");
            }
        }
    }
}

fn ordered_herdr_tabs(snapshot: &Snapshot) -> Vec<String> {
    let mut tab_ids: Vec<String> = snapshot
        .tabs
        .iter()
        .filter(|tab| !tab.tab_id.is_empty())
        .map(|tab| tab.tab_id.clone())
        .collect();
    if tab_ids.is_empty() {
        for pane in &snapshot.panes {
            if !pane.tab_id.is_empty() && !tab_ids.contains(&pane.tab_id) {
                tab_ids.push(pane.tab_id.clone());
            }
        }
    }
    tab_ids
}

fn root_entry_for_tab<'a>(
    viewers: &'a Map<String, Value>,
    tab_id: &str,
) -> Option<(&'a str, &'a Value)> {
    viewers.iter().find_map(|(pane_id, entry)| {
        (entry["tab_id"] == tab_id && entry["role"] == "tab-root")
            .then_some((pane_id.as_str(), entry))
    })
}

fn cmux_viewer_tab_order(
    workspace: &Value,
    viewers: &Map<String, Value>,
    baseline_tabs: &[String],
) -> Option<Vec<String>> {
    let baseline_set: HashSet<&str> = baseline_tabs.iter().map(String::as_str).collect();
    let mut surface_to_tab: HashMap<String, String> = HashMap::new();
    for tab_id in baseline_tabs {
        let (_, entry) = root_entry_for_tab(viewers, tab_id)?;
        let surface = viewer_surface(entry)?;
        surface_to_tab.insert(surface.to_string(), tab_id.clone());
    }
    let mut best_pane_order: Option<Vec<String>> = None;
    for pane in workspace["panes"].as_array().into_iter().flatten() {
        let mut order = Vec::new();
        for surface in pane["surfaces"].as_array().into_iter().flatten() {
            for key in ["id", "ref"] {
                if let Some(tab_id) = surface[key].as_str().and_then(|id| surface_to_tab.get(id)) {
                    if baseline_set.contains(tab_id.as_str()) && !order.contains(tab_id) {
                        order.push(tab_id.clone());
                    }
                    break;
                }
            }
        }
        if order.len() == baseline_tabs.len() {
            best_pane_order = Some(order);
            break;
        }
    }
    best_pane_order
}

fn adopt_tab_order(viewers: &mut Map<String, Value>, order: &[String]) {
    let positions: HashMap<&str, usize> = order
        .iter()
        .enumerate()
        .map(|(index, tab_id)| (tab_id.as_str(), index))
        .collect();
    for entry in viewers.values_mut() {
        let Some(tab_id) = entry["tab_id"].as_str() else {
            continue;
        };
        if let Some(index) = positions.get(tab_id) {
            entry["tab_index"] = json!(*index as i64);
        }
    }
}

fn describe_one_way(is_wanted: bool, reason: &str) -> Value {
    json!({"state": "one_way", "is_wanted": is_wanted, "reason": reason})
}

/// Close a pane that adoption created on Herdr but can no longer use, so it
/// does not come back as a viewer the person never asked for. A close whose
/// answer does not arrive is not repeated: the pane may be gone, and the next
/// projection adopting it as a viewer is the safe fallback.
fn close_unused_pane(pane_id: &str) {
    let params = json!({"pane_id": pane_id});
    if let Err(error) = bridge::herdr_api().call("pane.close", params, true) {
        if !error.is_uncertain {
            eprintln!(
                "cmux-herdr watch: an unused split pane stays in Herdr: {}",
                error.message
            );
        }
    }
}

fn count_hidden_from_disk() -> usize {
    let fingerprint = state::collect_host_fingerprint(&SystemEnv);
    let map = state::load_association_map(&SystemEnv, &fingerprint);
    map["mirrors"]
        .as_object()
        .map(|mirrors| mirrors.values().filter(|entry| is_hidden(entry)).count())
        .unwrap_or(0)
}

/// The `doctor` check for two-way layout sync and hidden viewers.
pub fn check_layout(path: &Path) -> Value {
    let hidden = count_hidden_from_disk();
    let record = read_record(path)
        .filter(|record| pid_alive(record["pid"].as_i64().unwrap_or(0)))
        .unwrap_or_default();
    let report = &record["layout"];
    let hidden_count = report["hidden"].as_u64().unwrap_or(hidden as u64);
    let reason = report["reason"].as_str().unwrap_or_default();
    let detail = match report["state"].as_str() {
        Some("both_ways") => {
            let splits = if report["adopt_splits"] == json!(true) {
                "with opt-in splits"
            } else {
                "splits stay separate"
            };
            format!("two-way ({splits}); {hidden_count} hidden")
        }
        Some("one_way") => format!("only from Herdr to cmux: {reason}; {hidden_count} hidden"),
        Some(_) => format!("from cmux to Herdr paused: {reason}; {hidden_count} hidden"),
        None => format!("no running watch; {hidden_count} hidden"),
    };
    let is_ok = match report["state"].as_str() {
        Some("one_way") => report["is_wanted"] == true,
        Some("paused") => false,
        _ => true,
    };
    let mut check = json!({
        "name": "layout",
        "ok": is_ok,
        "hard": false,
        "state": Value::Null,
        "hidden": hidden_count,
    });
    for (key, value) in report.as_object().into_iter().flatten() {
        check[key] = value.clone();
    }
    check["hidden"] = json!(hidden_count);
    check["detail"] = json!(detail);
    check
}
