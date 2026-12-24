//! Which cmux tab shows which Herdr pane, also after cmux was restarted.
//!
//! A restart of cmux ends every viewer. With its session cmux brings the tabs
//! back as plain shells: the UUID of a surface stays, its short ref does not.

use std::collections::HashSet;

use serde_json::{json, Map, Value};

use crate::bridge;
use crate::mirror::{
    cmux_json_with, collect_cmux_panes, collect_ids, viewer_socket, with_both_ids, CmuxRunner,
    DesiredMirror, MirrorError,
};

/// So long the plugin watches a program in a tab of its own. After that the tab
/// belongs to the person who runs it.
const GRACE_MS: i64 = 120_000;
/// What one look adds at most: nobody watched while the computer slept, or while
/// no `watch` ran.
const LOOK_MS: i64 = 10_000;

pub fn is_uuid(id: &str) -> bool {
    id.len() == 36 && id.split('-').map(str::len).eq([8, 4, 4, 4, 12])
}

/// How to address the tab of this viewer: by UUID where it is known, since a ref
/// names another tab after a restart.
pub fn viewer_surface(entry: &Value) -> Option<&str> {
    ["cmux_surface_uuid", "cmux_surface_id"]
        .iter()
        .find_map(|key| entry.get(key)?.as_str().filter(|id| !id.is_empty()))
}

/// True when this start command is the viewer of that Herdr pane.
pub fn shows_pane(command: &str, pane_id: &str) -> bool {
    let command = command.replace('\'', "");
    // Another machine has panes with the same ids.
    command.ends_with(&format!(" attach-pane {pane_id}")) && !command.contains(" --machine ")
}

/// The same, and the viewer asks the Herdr server of this process.
fn shows_our_pane(command: &str, pane_id: &str) -> bool {
    let server = match viewer_socket() {
        Some(socket) => format!("HERDR_SOCKET_PATH={} ", socket.display()),
        None => return shows_pane(command, pane_id) && !command.contains("HERDR_SOCKET_PATH="),
    };
    shows_pane(command, pane_id) && command.replace('\'', "").contains(&server)
}

enum Program {
    Unknown,
    /// cmux started its usual shell.
    Shell,
    /// cmux started something by itself, such as a program that it resumes.
    Other,
    Command(String),
}

struct Tab {
    uuid: String,
    reference: String,
    title: String,
    program: Program,
}

/// What cmux shows in one workspace now.
pub struct Listing {
    pub workspace_uuid: String,
    pub workspace_ref: String,
    /// Every id in the workspace, as UUID and as ref.
    pub live_ids: HashSet<String>,
    tabs: Vec<Tab>,
}

/// A tab of ours where no viewer runs.
pub struct EmptiedTab<'a> {
    pub item: &'a DesiredMirror,
    pub uuid: String,
    pub has_shell: bool,
}

/// Does cmux answer? Without the command there is nothing to wait for.
pub fn find_cmux() -> Result<(), String> {
    if bridge::which("cmux").is_none() {
        return Ok(());
    }
    let timeout = std::time::Duration::from_secs(5);
    let output =
        bridge::run_cmd(&["cmux", "ping"], timeout, None).map_err(|error| error.to_string())?;
    let detail = output.stderr.trim();
    if output.returncode == 0 || detail.to_lowercase().contains("unknown command") {
        Ok(())
    } else {
        Err(detail.trim_start_matches("Error: ").to_string())
    }
}

fn read_tree<R: CmuxRunner>(runner: &mut R, workspace: Option<&str>) -> Result<Value, MirrorError> {
    cmux_json_with(runner, &with_both_ids("tree"), workspace).map_err(|error| match find_cmux() {
        Err(reason) => MirrorError(format!("cmux does not answer ({reason})")),
        Ok(()) => error,
    })
}

/// The workspace with this id or ref, or the only one that cmux told of.
fn find_workspace<'a>(tree: &'a Value, workspace: Option<&str>) -> Option<&'a Value> {
    let windows = tree["windows"].as_array().into_iter().flatten();
    let workspaces: Vec<&Value> = windows
        .filter_map(|window| window["workspaces"].as_array())
        .flatten()
        .collect();
    let is_named = |node: &&&Value| {
        ["id", "ref"]
            .iter()
            .any(|key| node[key].as_str() == workspace)
    };
    let node = workspaces.iter().find(is_named);
    node.or(workspaces.first().filter(|_| workspaces.len() == 1))
        .copied()
}

fn read_id(node: Option<&Value>, key: &str) -> Result<String, MirrorError> {
    let id = node.and_then(|node| node[key].as_str());
    let no_answer = || MirrorError("cmux did not describe its workspace".into());
    id.map(str::to_string).ok_or_else(no_answer)
}

/// The UUID of the workspace that has this ref or place now.
pub fn read_workspace_uuid<R: CmuxRunner>(
    runner: &mut R,
    workspace: &str,
) -> Result<String, MirrorError> {
    let tree = read_tree(runner, Some(workspace))?;
    read_id(find_workspace(&tree, Some(workspace)), "id")
}

/// Read the workspace. Half an answer is an error too: a failed look never means
/// that a viewer is gone, or that nothing runs in a tab.
pub fn read_listing<R: CmuxRunner>(
    runner: &mut R,
    workspace: Option<&str>,
) -> Result<Listing, MirrorError> {
    let tree = read_tree(runner, workspace)?;
    let mut live_ids = HashSet::new();
    collect_ids(&tree, &mut live_ids);
    let node = find_workspace(&tree, workspace);
    let (workspace_uuid, workspace_ref) = (read_id(node, "id")?, read_id(node, "ref")?);
    let mut panes = Vec::new();
    node.into_iter()
        .for_each(|node| collect_cmux_panes(node, &mut panes));
    let panels = cmux_json_with(runner, &with_both_ids("list-panels"), workspace)?;
    let rows = panels["surfaces"].as_array().map_or(&[][..], Vec::as_slice);
    let tabs = panes.into_iter().flatten().filter_map(|tab| {
        let uuid = tab["id"].as_str()?;
        Some(Tab {
            uuid: uuid.to_string(),
            reference: tab["ref"].as_str()?.to_string(),
            title: tab["title"].as_str().unwrap_or_default().to_string(),
            program: rows
                .iter()
                .find(|row| row["id"] == uuid)
                .map_or(Program::Unknown, read_program),
        })
    });
    Ok(Listing {
        tabs: tabs.collect(),
        workspace_uuid,
        workspace_ref,
        live_ids,
    })
}

fn read_program(row: &Value) -> Program {
    // A cmux without this field cannot say what it started.
    match row.get("tmux_start_command") {
        Some(Value::String(command)) => Program::Command(command.clone()),
        Some(_) if row["initial_command"].is_null() && row["resume_binding"].is_null() => {
            Program::Shell
        }
        Some(_) => Program::Other,
        None => Program::Unknown,
    }
}

pub fn is_not_found(error: &MirrorError) -> bool {
    let text = error.0.to_lowercase();
    text.contains("not_found") || text.contains("not found")
}

/// Every start of cmux has its own id. `None`: this cmux has no such id. An error
/// when it did not answer.
pub fn read_boot_id<R: CmuxRunner>(runner: &mut R) -> Result<Option<String>, MirrorError> {
    let args = ["events".into(), "--snapshot".into()];
    match cmux_json_with(runner, &args, None) {
        Ok(reply) => Ok(reply["boot_id"].as_str().map(str::to_string)),
        Err(error) if error.0.to_lowercase().contains("unknown command") => Ok(None),
        Err(error) => Err(error),
    }
}

/// Every surface id and ref in the whole of cmux, across all workspaces. A hand-close
/// is only what is missing here: a surface in another workspace (after the person moved
/// it, or after the workspace of the plugin moved by its place) is still alive, and the
/// workspace-scoped `Listing::live_ids` must never count as a close.
pub fn read_global_surface_ids<R: CmuxRunner>(
    runner: &mut R,
) -> Result<HashSet<String>, MirrorError> {
    let args = [
        "--id-format".to_string(),
        "both".to_string(),
        "tree".to_string(),
        "--all".to_string(),
    ];
    let tree = cmux_json_with(runner, &args, None)?;
    let mut ids = HashSet::new();
    collect_ids(&tree, &mut ids);
    Ok(ids)
}

impl Listing {
    fn find(&self, id: &str) -> Option<&Tab> {
        let is_it = |tab: &&Tab| tab.uuid.eq_ignore_ascii_case(id) || tab.reference == id;
        self.tabs.iter().find(is_it)
    }

    fn find_viewer(&self, entry: Option<&Value>) -> Option<&Tab> {
        self.find(viewer_surface(entry?)?)
    }

    /// Bring the stored viewers up to date: refs of this run of cmux, and UUIDs
    /// for what an older version stored. A ref alone is only believed where our
    /// viewer runs.
    pub fn refresh(&self, entries: &mut Map<String, Value>) {
        for (pane_id, entry) in entries.iter_mut() {
            let is_known = entry["cmux_surface_uuid"].is_string();
            let Some(tab) = self.find_viewer(Some(entry)) else {
                continue;
            };
            let is_ours = match &tab.program {
                Program::Command(command) => shows_pane(command, pane_id),
                Program::Unknown => continue,
                Program::Shell | Program::Other => false,
            };
            if is_known || is_ours {
                entry["cmux_surface_id"] = json!(tab.reference);
                entry["cmux_surface_uuid"] = json!(tab.uuid);
                entry["is_left"] = json!(!is_ours);
            } else {
                entry["cmux_surface_id"] = Value::Null;
            }
        }
    }

    /// Take over a viewer that already runs here but is not in the record: another
    /// terminal started it, or the plugin was stopped before it could write.
    pub fn adopt(&self, entries: &mut Map<String, Value>, desired: &[DesiredMirror]) {
        for item in desired {
            if self.find_viewer(entries.get(&item.pane_id)).is_some() {
                continue;
            }
            let found = self.tabs.iter().find(|tab| match &tab.program {
                Program::Command(command) => shows_our_pane(command, &item.pane_id),
                _ => false,
            });
            if let Some(tab) = found {
                entries.insert(
                    item.pane_id.clone(),
                    json!({
                        "pane_id": item.pane_id,
                        "title": tab.title,
                        "key": item.key(),
                        "cmux_surface_id": tab.reference,
                        "cmux_surface_uuid": tab.uuid,
                        "herdr_socket": viewer_socket(),
                    }),
                );
            }
        }
    }

    /// Take over what the plugin noted in another cmux tab about the viewers here.
    pub fn recall(
        &self,
        entries: &mut Map<String, Value>,
        desired: &[DesiredMirror],
        others: &[Value],
    ) {
        for item in desired {
            if self.find_viewer(entries.get(&item.pane_id)).is_some() {
                continue;
            }
            let mut known = others.iter().filter_map(|other| noted_uuid(other, item));
            if let Some((entry, _)) = known.find(|(_, uuid)| self.find(uuid).is_some()) {
                entries.insert(item.pane_id.clone(), entry.clone());
            }
        }
    }

    pub fn is_plain_idle_shell(&self, surface: &str) -> bool {
        self.find(surface)
            .is_some_and(|tab| matches!(tab.program, Program::Shell))
    }

    /// Tabs of ours where no viewer runs.
    pub fn find_emptied<'a>(
        &self,
        entries: &Map<String, Value>,
        desired: &'a [DesiredMirror],
    ) -> Vec<EmptiedTab<'a>> {
        let emptied = desired.iter().filter_map(|item| {
            let entry = entries.get(&item.pane_id)?;
            entry["cmux_surface_uuid"].as_str()?;
            let tab = self.find_viewer(Some(entry))?;
            matches!(tab.program, Program::Shell | Program::Other).then(|| EmptiedTab {
                item,
                uuid: tab.uuid.clone(),
                has_shell: matches!(tab.program, Program::Shell),
            })
        });
        emptied.collect()
    }

    /// True when a pane has no tab here, and one that the plugin knows by UUID is
    /// not there.
    pub fn misses_any(&self, records: &[&Value], desired: &[DesiredMirror]) -> bool {
        desired.iter().any(|item| {
            let known = records.iter().filter_map(|record| noted_uuid(record, item));
            let mut tabs = known.map(|(_, uuid)| self.find(uuid)).peekable();
            tabs.peek().is_some() && tabs.all(|tab| tab.is_none())
        })
    }

    /// Viewers that run, but without a note of the start of cmux they belong to.
    pub fn has_unstamped(&self, entries: &Map<String, Value>) -> bool {
        entries.values().any(|entry| self.is_unstamped(entry))
    }

    pub fn stamp(&self, entries: &mut Map<String, Value>, boot_id: Option<&str>) {
        for entry in entries
            .values_mut()
            .filter(|entry| self.is_unstamped(entry))
        {
            entry["cmux_boot_id"] = json!(boot_id);
        }
    }

    fn is_unstamped(&self, entry: &Value) -> bool {
        // A stored null: this cmux has no such id.
        entry.get("cmux_boot_id").is_none()
            && self
                .find_viewer(Some(entry))
                .is_some_and(|tab| matches!(tab.program, Program::Command(_)))
    }
}

/// The viewer of this pane in a record, when its tab is known by UUID.
fn noted_uuid<'a>(record: &'a Value, item: &DesiredMirror) -> Option<(&'a Value, &'a str)> {
    let entry = record.get(&item.pane_id)?;
    Some((entry, entry["cmux_surface_uuid"].as_str()?))
}

/// Add what the plugin learned about this tab from other cmux tabs in this run of
/// cmux: that a viewer ran here, or how long it watched another program.
pub fn share_notes(entry: &mut Value, item: &DesiredMirror, others: &[Value], boot_id: &str) {
    for (other, uuid) in others.iter().filter_map(|other| noted_uuid(other, item)) {
        if entry["cmux_surface_uuid"] != uuid {
            continue;
        }
        if other["cmux_boot_id"] == boot_id {
            entry["cmux_boot_id"] = json!(boot_id);
        }
        if watched_ms(other, boot_id) > watched_ms(entry, boot_id) {
            entry["refused"] = other["refused"].clone();
        }
    }
}

/// How long the plugin watched another program in this tab, in this run of cmux.
fn watched_ms(entry: &Value, boot_id: &str) -> i64 {
    let refused = &entry["refused"];
    let is_current = refused["cmux_boot_id"] == boot_id;
    refused["watched_ms"]
        .as_i64()
        .filter(|_| is_current)
        .unwrap_or(0)
}

/// True when a program was in the tab for so long that the tab is a person's.
pub fn is_given_up(entry: &Value, boot_id: &str) -> bool {
    watched_ms(entry, boot_id) >= GRACE_MS
}

/// Note that a program was seen in the tab.
pub fn note_refusal(entry: &mut Value, boot_id: &str, now: i64) {
    let last = entry["refused"]["last_ms"].as_i64().unwrap_or(now);
    let watched = watched_ms(entry, boot_id) + (now - last).clamp(0, LOOK_MS);
    entry["refused"] = json!({"cmux_boot_id": boot_id, "watched_ms": watched, "last_ms": now});
}
