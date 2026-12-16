//! Which cmux tab shows which Herdr pane, also after cmux was restarted.
//!
//! A restart of cmux ends every viewer. With its session cmux brings the tabs
//! back as plain shells: the UUID of a surface stays, its short ref does not.

use std::collections::HashSet;

use serde_json::{json, Map, Value};

use crate::bridge;
use crate::mirror::{
    cmux_json_with, collect_cmux_panes, collect_ids, list_live_surface_ids_with, viewer_socket,
    CmuxRunner, DesiredMirror, MirrorError,
};

/// So long after its first look the plugin still takes a tab back from a shell.
/// Later a person may have made it theirs.
const GRACE_MS: i64 = 120_000;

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
    command
        .replace('\'', "")
        .ends_with(&format!(" attach-pane {pane_id}"))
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
    pub workspace_uuid: Option<String>,
    pub workspace_ref: Option<String>,
    /// Every id in the workspace, as UUID and as ref. `None`: cmux cannot tell.
    pub live_ids: Option<HashSet<String>>,
    tabs: Vec<Tab>,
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

/// Read the workspace. An error when cmux is away or the workspace is gone: a
/// failed look never means that a viewer is gone.
pub fn read_listing<R: CmuxRunner>(
    runner: &mut R,
    workspace: Option<&str>,
) -> Result<Listing, MirrorError> {
    let both = |command: &str| [command.into(), "--id-format".into(), "both".into()];
    let tree = match cmux_json_with(runner, &both("tree"), workspace) {
        Ok(tree) => tree,
        Err(error) => {
            find_cmux()
                .map_err(|reason| MirrorError(format!("cmux does not answer ({reason})")))?;
            if is_not_found(&error) {
                return Err(error);
            }
            return Ok(Listing {
                workspace_uuid: None,
                workspace_ref: None,
                live_ids: list_live_surface_ids_with(runner, workspace),
                tabs: Vec::new(),
            });
        }
    };
    let mut live_ids = HashSet::new();
    collect_ids(&tree, &mut live_ids);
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
    let node = node.or(workspaces.first().filter(|_| workspaces.len() == 1));
    let text = |key: &str| node?[key].as_str().map(str::to_string);
    let mut panes = Vec::new();
    node.into_iter()
        .for_each(|node| collect_cmux_panes(node, &mut panes));
    let panels = cmux_json_with(runner, &both("list-panels"), workspace).unwrap_or_default();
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
        workspace_uuid: text("id"),
        workspace_ref: text("ref"),
        live_ids: Some(live_ids).filter(|ids| !ids.is_empty()),
    })
}

fn read_program(row: &Value) -> Program {
    // A cmux without this field cannot say what it started.
    match row.get("tmux_start_command") {
        Some(Value::String(command)) => Program::Command(command.clone()),
        Some(Value::Null)
            if row["initial_command"].is_null() && row["resume_binding"].is_null() =>
        {
            Program::Shell
        }
        _ => Program::Unknown,
    }
}

pub fn is_not_found(error: &MirrorError) -> bool {
    let text = error.0.to_lowercase();
    text.contains("not_found") || text.contains("not found")
}

/// Every start of cmux has its own id. `None` when this cmux cannot tell.
pub fn read_boot_id<R: CmuxRunner>(runner: &mut R) -> Option<String> {
    let args = ["events".into(), "--snapshot".into()];
    let reply = cmux_json_with(runner, &args, None).ok()?;
    reply["boot_id"].as_str().map(str::to_string)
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
                Program::Shell => false,
            };
            if is_known || is_ours {
                entry["cmux_surface_id"] = json!(tab.reference);
                entry["cmux_surface_uuid"] = json!(tab.uuid);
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

    /// Tabs of ours where cmux now has a plain shell.
    pub fn find_emptied<'a>(
        &self,
        entries: &Map<String, Value>,
        desired: &'a [DesiredMirror],
    ) -> Vec<(&'a DesiredMirror, String)> {
        let emptied = desired.iter().filter_map(|item| {
            let entry = entries.get(&item.pane_id)?;
            entry["cmux_surface_uuid"].as_str()?;
            let tab = self.find_viewer(Some(entry))?;
            matches!(tab.program, Program::Shell).then(|| (item, tab.uuid.clone()))
        });
        emptied.collect()
    }

    /// True when a tab that the plugin knows by UUID is not there.
    pub fn misses_any(&self, entries: &Map<String, Value>, desired: &[DesiredMirror]) -> bool {
        !self.tabs.is_empty()
            && desired.iter().any(|item| {
                entries.get(&item.pane_id).is_some_and(|entry| {
                    entry["cmux_surface_uuid"].is_string()
                        && self.find_viewer(Some(entry)).is_none()
                })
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

/// True when the plugin looked at this tab some time ago in this run of cmux and
/// could not take it back. By now it is the tab of a person.
pub fn is_given_up(entry: &Value, boot_id: Option<&str>, now: i64) -> bool {
    let refusal = &entry["refused"];
    refusal["cmux_boot_id"].as_str() == boot_id
        && refusal["since_ms"]
            .as_i64()
            .is_some_and(|since| now - since >= GRACE_MS)
}

pub fn note_refusal(entry: &mut Value, boot_id: Option<&str>, now: i64) {
    let is_noted =
        entry["refused"].is_object() && entry["refused"]["cmux_boot_id"].as_str() == boot_id;
    if !is_noted {
        entry["refused"] = json!({"cmux_boot_id": boot_id, "since_ms": now});
    }
}
