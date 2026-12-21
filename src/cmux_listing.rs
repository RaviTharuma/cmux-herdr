//! All workspaces and workspace groups that cmux shows now.

use std::collections::HashMap;

use serde_json::{json, Value};

use crate::mirror::{cmux_json_with, with_both_ids, CmuxRunner, MirrorError};
use crate::plain_shell::call_cmux;
use crate::viewers::read_boot_id;

/// What the groups of the machines need. cmux 0.64.23 is the first with all of it.
const METHODS: [&str; 8] = [
    "workspace.create",
    "workspace.close",
    "workspace.rename",
    "workspace.select",
    "workspace.group.create",
    "workspace.group.list",
    "workspace.group.set_icon",
    "workspace.group.ungroup",
];

pub struct CmuxWorkspace {
    pub title: String,
    pub surfaces: Vec<String>,
}

pub struct CmuxListing {
    /// By UUID.
    pub workspaces: HashMap<String, CmuxWorkspace>,
    /// The groups of all windows.
    pub groups: Vec<Value>,
    /// What cmux started in each terminal. `None`: its usual shell.
    commands: HashMap<String, Option<String>>,
    /// Every start of cmux has its own.
    pub boot_id: Option<String>,
}

/// Can this cmux show machines as groups? An error when it did not answer.
pub fn supports_groups<R: CmuxRunner>(runner: &mut R) -> Result<bool, MirrorError> {
    crate::viewers::find_cmux()
        .map_err(|reason| MirrorError(format!("cmux does not answer ({reason})")))?;
    let answer = match cmux_json_with(runner, &["capabilities".into()], None) {
        Err(error) if error.0.to_lowercase().contains("unknown command") => return Ok(false),
        answer => answer?,
    };
    let methods = answer["methods"].as_array().map_or(&[][..], Vec::as_slice);
    let tree = read_tree(runner)?;
    let mut workspaces = list_workspaces(&tree);
    Ok(METHODS.iter().all(|name| methods.contains(&json!(name)))
        && workspaces.any(|workspace| workspace.get("layout").is_some()))
}

fn read_tree<R: CmuxRunner>(runner: &mut R) -> Result<Value, MirrorError> {
    let [option, both, tree] = with_both_ids("tree");
    cmux_json_with(runner, &[option, both, tree, "--all".into()], None)
}

fn list_workspaces(tree: &Value) -> impl Iterator<Item = &Value> {
    let windows = tree["windows"].as_array().into_iter().flatten();
    windows.flat_map(|window| window["workspaces"].as_array().into_iter().flatten())
}

impl CmuxListing {
    /// Half an answer is an error, never a workspace or a group that is gone.
    pub fn read<R: CmuxRunner>(runner: &mut R) -> Result<Self, MirrorError> {
        let incomplete = || MirrorError("cmux did not describe all of its workspaces".into());
        let text = |value: &Value| value.as_str().map(str::to_string).ok_or_else(incomplete);
        let boot_id = read_boot_id(runner)?;
        let tree = read_tree(runner)?;
        let mut workspaces = HashMap::new();
        for row in list_workspaces(&tree) {
            let panes = row["panes"].as_array().into_iter().flatten();
            // A pane without its surfaces is half an answer, never proof that
            // only the rest runs there: what a person uses must never be
            // closed because cmux could not describe it.
            let surfaces = panes
                .map(|pane| pane["surfaces"].as_array().ok_or_else(incomplete))
                .collect::<Result<Vec<_>, _>>()?
                .into_iter()
                .flatten();
            let workspace = CmuxWorkspace {
                title: text(&row["title"])?,
                surfaces: surfaces
                    .map(|surface| text(&surface["id"]))
                    .collect::<Result<_, _>>()?,
            };
            workspaces.insert(text(&row["id"])?, workspace);
        }
        // Without a window cmux answers for the active one only.
        let mut groups = Vec::new();
        for window in tree["windows"].as_array().into_iter().flatten() {
            let params = json!({"window_id": text(&window["id"])?});
            let mut answer = call_cmux(runner, "workspace.group.list", params)?;
            match answer["groups"].take() {
                Value::Array(rows) => groups.extend(rows),
                _ => return Err(incomplete()),
            }
        }
        let answer = call_cmux(runner, "debug.terminals", json!({}))?;
        let terminals = answer["terminals"].as_array().ok_or_else(incomplete)?;
        let commands = terminals.iter().filter_map(|row| {
            let command = row["tmux_start_command"].as_str().map(str::to_string);
            Some((row["surface_id"].as_str()?.to_string(), command))
        });
        Ok(Self {
            workspaces,
            groups,
            commands: commands.collect(),
            boot_id,
        })
    }

    /// The group that the plugin made under this identity.
    pub fn find_group(&self, external_id: &str) -> Option<&Value> {
        let mut groups = self.groups.iter();
        groups.find(|group| group["external_id"] == external_id)
    }

    /// The workspace, as long as this terminal is in it.
    pub fn find_workspace(&self, workspace: &str, surface: &str) -> Option<&CmuxWorkspace> {
        let found = self.workspaces.get(workspace)?;
        let is_there = found.surfaces.iter().any(|id| id == surface);
        is_there.then_some(found)
    }

    /// `None`: cmux does not know. `Some(None)`: it started its usual shell.
    pub fn find_command(&self, surface: &str) -> Option<Option<&str>> {
        self.commands.get(surface).map(Option::as_deref)
    }
}
