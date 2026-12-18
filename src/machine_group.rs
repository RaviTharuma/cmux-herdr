//! One machine as a group of cmux workspaces, one for each Herdr workspace.
//!
//! Each workspace shows the focused pane through the `attach-pane` viewer. What a
//! person closed, renamed or added stays as it is, and a machine that is away
//! loses nothing.

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::bridge;
use crate::cmux_listing::CmuxListing;
use crate::machine::{Machine, MachineState};
use crate::machine_server::MachineAnswer;
use crate::mirror::{
    cmux_json_with, focused_surface_ids, launch_surface_with, restore_focus_with, CmuxRunner,
    MirrorError,
};
use crate::model::{Snapshot, Workspace};
use crate::plain_shell::{call_cmux, ShellFinder};
use crate::status::map_status_to_style;
use crate::viewers::{is_given_up, is_not_found, note_refusal, shows_pane};

/// The key of the status pill in cmux.
const PILL: &str = "herdr";
const ONLINE_ICON: &str = "server.rack";
const AWAY_ICON: &str = "wifi.slash";
/// What ssh and Herdr need to find the same machine. cmux starts a viewer without
/// the environment of the terminal where the group was opened.
const VARIABLES: [&str; 5] = [
    "XDG_CONFIG_HOME",
    "XDG_STATE_HOME",
    "XDG_RUNTIME_DIR",
    "TMPDIR",
    "SSH_AUTH_SOCK",
];

/// The cmux workspace of one Herdr workspace.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MachineWorkspace {
    pub workspace_id: String,
    surface_id: String,
    /// The Herdr pane in it.
    pane_id: String,
    /// The last title that the plugin set. Another one is from a person.
    pub title: String,
    #[serde(default)]
    status: String,
    /// The start of cmux in which the viewer ran. Empty: it never did.
    #[serde(default)]
    boot_id: String,
    /// How long another program was seen in its place.
    #[serde(default)]
    refused: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MachineGroup {
    pub name: String,
    /// The machine in Herdr's list. `None`: this computer.
    pub machine_id: Option<String>,
    pub session: Option<String>,
    /// The ssh target the viewers of this group were started for. Never another
    /// one: what they type must never run on a machine they were not made for.
    #[serde(default)]
    pub target: Option<String>,
    /// The server on this computer.
    pub socket: Option<String>,
    group_id: Option<String>,
    #[serde(default)]
    icon: String,
    #[serde(default)]
    pub opened_at: i64,
    #[serde(default)]
    boot_id: String,
    /// By the id of the Herdr workspace.
    pub workspaces: BTreeMap<String, MachineWorkspace>,
}

/// What Herdr shows of one workspace.
struct Wanted {
    id: String,
    title: String,
    status: String,
    /// The focused pane.
    pane_id: String,
    panes: Vec<String>,
}

type Save<'a> = &'a mut dyn FnMut(&MachineGroup) -> Result<(), String>;

impl MachineGroup {
    pub fn of_machine(machine: &Machine) -> Self {
        let mut group = Self::new(
            machine.name.clone(),
            Some(machine.id.clone()),
            Some(machine.session.clone()),
            None,
        );
        group.target = Some(machine.target.clone());
        group
    }

    pub fn of_this_computer(name: &str, socket: String) -> Self {
        Self::new(name.into(), None, None, Some(socket))
    }

    fn new(
        name: String,
        machine_id: Option<String>,
        session: Option<String>,
        socket: Option<String>,
    ) -> Self {
        Self {
            name,
            machine_id,
            session,
            socket,
            target: None,
            group_id: None,
            icon: String::new(),
            opened_at: 0,
            boot_id: String::new(),
            workspaces: BTreeMap::new(),
        }
    }

    /// A name can change. Two machines never have the same key.
    pub fn key(&self) -> String {
        match (&self.machine_id, &self.session) {
            (Some(id), Some(session)) => format!("{id}:{session}"),
            _ => {
                let socket = self.socket.as_deref().unwrap_or_default();
                format!("local-{}", crate::lifecycle::endpoint_hash(socket))
            }
        }
    }

    pub fn is_of(&self, machine: &Machine) -> bool {
        self.machine_id.as_ref() == Some(&machine.id)
            && self.session.as_ref() == Some(&machine.session)
    }

    /// The machine this group was opened for. The target is part of it: viewers
    /// of a group keep running for the address they were started with, and a
    /// new address in Herdr is a new machine as far as input is concerned.
    pub fn matches_machine(&self, machine: &Machine) -> bool {
        self.is_of(machine)
            && self
                .target
                .as_ref()
                .is_none_or(|target| target == &machine.target)
    }

    fn external_id(&self) -> String {
        format!("cmux-herdr:machine:{}", self.key())
    }

    /// Bring cmux up to date with what the machine said. `is_asked`: a person asked
    /// for it just now, so what they closed comes back too.
    pub fn update<R: CmuxRunner>(
        &mut self,
        runner: &mut R,
        listing: &CmuxListing,
        answer: &MachineAnswer,
        is_asked: bool,
        save: Save,
    ) -> Result<(), MirrorError> {
        // A cmux that answers without a boot id gives no evidence of a restart.
        // The restarts it knows of are only counted then.
        if let Some(boot_id) = listing.boot_id.clone() {
            if self.boot_id != boot_id {
                // cmux forgets the pills when it restarts.
                let rows = self.workspaces.values_mut();
                rows.for_each(|row| row.status.clear());
                self.boot_id = boot_id;
            }
        }
        let state = match answer {
            Ok(_) => MachineState::Online,
            Err(failure) => failure.state,
        };
        let snapshot = answer.as_ref().ok().and_then(Option::as_ref);
        let wanted = snapshot.map(list_wanted).unwrap_or_default();
        if is_asked {
            self.workspaces.retain(|_, row| {
                let found = listing.find_workspace(&row.workspace_id, &row.surface_id);
                found.is_some()
            });
        }
        let has_new = wanted
            .iter()
            .any(|item| !self.workspaces.contains_key(&item.id));
        let shown_group = listing.find_group(&self.external_id());
        let mut is_there = shown_group.is_some();
        if let Some(id) = shown_group.and_then(|group| group["id"].as_str()) {
            if self.group_id.as_deref() != Some(id) {
                self.group_id = Some(id.into());
                self.icon.clear();
            }
        }
        // A group that a person took away comes back only when they ask for it.
        if is_asked || has_new && self.group_id.is_none() {
            if !is_there || self.group_id.is_none() {
                self.create_group(runner)?;
                store(self, save)?;
            }
            is_there = true;
        }
        let mut errors = Vec::new();
        if is_there {
            errors.extend(self.show_state(runner, state).err());
        }
        for item in &wanted {
            let result = if self.workspaces.contains_key(&item.id) {
                self.update_workspace(runner, listing, item)
            } else if is_there {
                self.create_workspace(runner, listing, item, save)
            } else {
                Ok(())
            };
            errors.extend(result.err());
        }
        if let Some(snapshot) = snapshot {
            errors.extend(self.drop_closed(runner, listing, snapshot).err());
        }
        if state != MachineState::Online {
            for (id, mut row) in self.workspaces.clone() {
                let found = listing.find_workspace(&row.workspace_id, &row.surface_id);
                if found.is_some() {
                    if listing.find_command(&row.surface_id) == Some(None)
                        && row.boot_id != self.boot_id
                        && row.is_free(runner, &self.boot_id)
                    {
                        let title = row.title.clone();
                        errors.extend(self.start_viewer(runner, &mut row, &title).err());
                    }
                    errors.extend(row.show_status(runner, &state.to_string(), AWAY_ICON).err());
                }
                self.workspaces.insert(id, row);
            }
        }
        store(self, save)?;
        // A workspace that a person closed just now is not an error.
        errors.retain(|error| !is_not_found(error));
        errors.into_iter().next().map_or(Ok(()), Err)
    }

    fn create_group<R: CmuxRunner>(&mut self, runner: &mut R) -> Result<(), MirrorError> {
        // cmux gives back the group that already has this identity.
        let params = json!({"name": self.name, "external_id": self.external_id()});
        let answer = call_cmux(runner, "workspace.group.create", params)?;
        let id = answer["group"]["id"].as_str();
        let id = id.ok_or_else(|| MirrorError("cmux created no group".into()))?;
        self.group_id = Some(id.to_string());
        self.icon.clear();
        Ok(())
    }

    fn show_state<R: CmuxRunner>(
        &mut self,
        runner: &mut R,
        state: MachineState,
    ) -> Result<(), MirrorError> {
        let icon = match state {
            MachineState::Online => ONLINE_ICON,
            _ => AWAY_ICON,
        };
        if self.icon != icon {
            let params = json!({"group_id": self.group_id, "symbol": icon});
            call_cmux(runner, "workspace.group.set_icon", params)?;
            self.icon = icon.into();
        }
        Ok(())
    }

    fn create_workspace<R: CmuxRunner>(
        &mut self,
        runner: &mut R,
        listing: &CmuxListing,
        item: &Wanted,
        save: Save,
    ) -> Result<(), MirrorError> {
        if let Some(row) = self.find_lost_viewer(listing, item) {
            self.workspaces.insert(item.id.clone(), row);
            store(self, save)?;
            return self.update_workspace(runner, listing, item);
        }
        if self.group_id.is_none() {
            // It went with a workspace whose viewer did not start.
            self.create_group(runner)?;
            self.show_state(runner, MachineState::Online)?;
        }
        let params = json!({
            "title": item.title,
            "group_id": self.group_id,
            "group_placement": "end",
            "focus": false,
            "eager_load_terminal": true,
        });
        let made = match call_cmux(runner, "workspace.create", params) {
            Ok(made) => made,
            Err(error) => {
                // The answer may be lost after cmux already made the workspace:
                // creating a second one would pile up empty duplicates. Adopt a
                // workspace of this group that has nothing but one untouched
                // shell in it — nobody can have typed in it yet, and a person
                // never makes a workspace inside a machine group by hand.
                if let Some(row) = self.find_fresh_workspace(runner, item)? {
                    self.workspaces.insert(item.id.clone(), row.clone());
                    store(self, save)?;
                    let mut row = row;
                    let started = self.start_viewer(runner, &mut row, &item.title);
                    self.workspaces.insert(item.id.clone(), row.clone());
                    store(self, save)?;
                    started?;
                    let shown = row.show_agent(runner, &item.status);
                    self.workspaces.insert(item.id.clone(), row);
                    store(self, save)?;
                    return shown;
                }
                return Err(error);
            }
        };
        let (Some(workspace), Some(surface)) =
            (made["workspace_id"].as_str(), made["surface_id"].as_str())
        else {
            return Err(MirrorError("cmux created no workspace".into()));
        };
        // Noted before anything runs in it, so it is never made twice.
        let mut row = MachineWorkspace {
            workspace_id: workspace.into(),
            surface_id: surface.into(),
            pane_id: item.pane_id.clone(),
            title: item.title.clone(),
            status: String::new(),
            boot_id: String::new(),
            refused: Value::Null,
        };
        self.workspaces.insert(item.id.clone(), row.clone());
        store(self, save)?;
        let is_in_group = made["group_id"].as_str() == self.group_id.as_deref();
        let started = if is_in_group {
            self.start_viewer(runner, &mut row, &item.title)
        } else {
            Err(MirrorError(
                "cmux put a workspace outside of its group".into(),
            ))
        };
        if let Err(error) = started {
            self.close_failed_start(runner, &item.id, &row);
            store(self, save)?;
            return Err(error);
        }
        let shown = row.show_agent(runner, &item.status);
        self.workspaces.insert(item.id.clone(), row);
        store(self, save)?;
        shown
    }

    /// A viewer in the group that is not in the record, such as a pinned workspace
    /// that stayed after `close`.
    fn find_lost_viewer(&self, listing: &CmuxListing, item: &Wanted) -> Option<MachineWorkspace> {
        let group = listing.find_group(&self.external_id())?;
        let members = group["member_workspace_ids"].as_array()?;
        members.iter().filter_map(Value::as_str).find_map(|id| {
            let workspace = listing.workspaces.get(id)?;
            let mut surfaces = workspace.surfaces.iter();
            let surface = surfaces.find(|surface| {
                let command = listing.find_command(surface).flatten();
                command.is_some_and(|command| self.is_viewer(command, &item.pane_id))
            })?;
            Some(MachineWorkspace {
                workspace_id: id.into(),
                surface_id: surface.clone(),
                pane_id: item.pane_id.clone(),
                title: item.title.clone(),
                status: String::new(),
                boot_id: self.boot_id.clone(),
                refused: Value::Null,
            })
        })
    }

    /// A workspace of this group that cmux may have made for a create whose
    /// answer never arrived: still its first title, one untouched shell, nothing
    /// started in it. Only such a workspace may be adopted — anything else is
    /// either in use or never was the lost one.
    fn find_fresh_workspace<R: CmuxRunner>(
        &self,
        runner: &mut R,
        item: &Wanted,
    ) -> Result<Option<MachineWorkspace>, MirrorError> {
        let listing = CmuxListing::read(runner)?;
        let Some(group) = listing.find_group(&self.external_id()) else {
            return Ok(None);
        };
        let Some(members) = group["member_workspace_ids"].as_array() else {
            return Ok(None);
        };
        for id in members.iter().filter_map(Value::as_str) {
            let Some(workspace) = listing.workspaces.get(id) else {
                continue;
            };
            let is_fresh = workspace.title == item.title
                && workspace.surfaces.len() == 1
                && workspace
                    .surfaces
                    .iter()
                    .all(|surface| is_unused_surface(runner, &listing, surface));
            if is_fresh {
                return Ok(Some(MachineWorkspace {
                    workspace_id: id.into(),
                    surface_id: workspace.surfaces[0].clone(),
                    pane_id: item.pane_id.clone(),
                    title: item.title.clone(),
                    status: String::new(),
                    boot_id: self.boot_id.clone(),
                    refused: Value::Null,
                }));
            }
        }
        Ok(None)
    }

    fn update_workspace<R: CmuxRunner>(
        &mut self,
        runner: &mut R,
        listing: &CmuxListing,
        item: &Wanted,
    ) -> Result<(), MirrorError> {
        let mut row = self.workspaces[&item.id].clone();
        // Not there: a person closed it.
        let Some(shown) = listing.find_workspace(&row.workspace_id, &row.surface_id) else {
            return Ok(());
        };
        let result = self.update_row(runner, listing, item, &shown.title, &mut row);
        self.workspaces.insert(item.id.clone(), row);
        result
    }

    fn update_row<R: CmuxRunner>(
        &self,
        runner: &mut R,
        listing: &CmuxListing,
        item: &Wanted,
        title: &str,
        row: &mut MachineWorkspace,
    ) -> Result<(), MirrorError> {
        if item.title != row.title && title == row.title {
            let params = json!({"workspace_id": row.workspace_id, "title": item.title});
            call_cmux(runner, "workspace.rename", params)?;
            row.title = item.title.clone();
        }
        let is_pane_gone = !item.panes.contains(&row.pane_id);
        match listing.find_command(&row.surface_id) {
            Some(Some(command)) if self.is_viewer(command, &row.pane_id) => {
                row.boot_id = self.boot_id.clone();
                if is_pane_gone {
                    let mut replacement = row.clone();
                    replacement.pane_id = item.pane_id.clone();
                    self.start_viewer(runner, &mut replacement, &item.title)?;
                    *row = replacement;
                }
            }
            // cmux was restarted and shows a shell in its place.
            Some(None) if row.boot_id != self.boot_id => {
                if !row.is_free(runner, &self.boot_id) {
                    return Ok(());
                }
                let mut replacement = row.clone();
                if is_pane_gone {
                    replacement.pane_id = item.pane_id.clone();
                }
                self.start_viewer(runner, &mut replacement, &item.title)?;
                *row = replacement;
            }
            _ => {}
        }
        row.show_agent(runner, &item.status)
    }

    fn start_viewer<R: CmuxRunner>(
        &self,
        runner: &mut R,
        row: &mut MachineWorkspace,
        title: &str,
    ) -> Result<(), MirrorError> {
        let command = self.make_command(&row.pane_id);
        let workspace = Some(row.workspace_id.as_str());
        let focus_before = focused_surface_ids(runner, workspace);
        let result = launch_surface_with(runner, &row.surface_id, title, &command, workspace);
        restore_focus_with(runner, &row.surface_id, &focus_before, None, workspace);
        result.map_err(|error| {
            // Without the long command in it.
            let reason = error.0.rsplit(" failed: ").next().unwrap_or_default();
            MirrorError(format!("cmux did not start a viewer: {reason}"))
        })?;
        row.boot_id = self.boot_id.clone();
        row.refused = Value::Null;
        Ok(())
    }

    fn make_command(&self, pane_id: &str) -> String {
        let mut argv = vec![
            "/usr/bin/env".into(),
            format!("PATH={}", shorten_path()),
            "CMUX_HERDR_KEEP_VIEWER=1".into(),
        ];
        let set = |name: &&str| Some(format!("{name}={}", std::env::var(name).ok()?));
        argv.extend(VARIABLES.iter().filter_map(set));
        if let Some(socket) = &self.socket {
            argv.push(format!("HERDR_SOCKET_PATH={socket}"));
        }
        if let Some(session) = &self.session {
            argv.push(format!("CMUX_HERDR_MACHINE_SESSION={session}"));
        }
        if let Some(target) = &self.target {
            argv.push(format!("CMUX_HERDR_MACHINE_TARGET={target}"));
        }
        argv.push(find_executable());
        if let Some(id) = &self.machine_id {
            argv.extend(["--machine".into(), id.clone()]);
        }
        argv.extend(["attach-pane".into(), pane_id.into()]);
        let quoted: Vec<_> = argv.iter().map(|arg| bridge::shell_quote(arg)).collect();
        quoted.join(" ")
    }

    /// Does this command show that pane of this machine?
    fn is_viewer(&self, command: &str, pane_id: &str) -> bool {
        let plain = command.replace('\'', "");
        match (&self.machine_id, &self.socket) {
            (Some(id), _) => plain.ends_with(&format!(" --machine {id} attach-pane {pane_id}")),
            (None, Some(socket)) => {
                shows_pane(command, pane_id)
                    && plain.contains(&format!(" HERDR_SOCKET_PATH={socket} "))
            }
            (None, None) => false,
        }
    }

    /// Close what belongs to Herdr workspaces that are gone.
    fn drop_closed<R: CmuxRunner>(
        &mut self,
        runner: &mut R,
        listing: &CmuxListing,
        snapshot: &Snapshot,
    ) -> Result<(), MirrorError> {
        let is_gone = |id: &&String| {
            let mut rows = snapshot.workspaces.iter();
            rows.all(|row| row.workspace_id != **id)
        };
        let gone: Vec<String> = self.workspaces.keys().filter(is_gone).cloned().collect();
        let mut has_closed = false;
        for id in &gone {
            let row = &self.workspaces[id];
            let is_shown = listing
                .find_workspace(&row.workspace_id, &row.surface_id)
                .is_some();
            let reason = self.close_workspace(runner, id)?;
            has_closed |= is_shown && reason.is_none();
            self.workspaces.remove(id);
        }
        if has_closed && listing.find_group(&self.external_id()).is_some() {
            self.forget_removed_group(runner);
        }
        Ok(())
    }

    /// cmux takes a group away with its last workspace. The next one makes a new group.
    fn forget_removed_group<R: CmuxRunner>(&mut self, runner: &mut R) {
        // Only after closing a workspace ourselves, and only from a fresh answer.
        if CmuxListing::read(runner)
            .is_ok_and(|listing| listing.find_group(&self.external_id()).is_none())
        {
            self.group_id = None;
        }
    }

    /// The machine got another address in Herdr. What was typed for the old
    /// one must never run there: the running viewers end because their machine
    /// does not exist any more, and what the plugin showed for the old address
    /// is closed. What a person keeps in it is theirs and stays. The group
    /// starts empty for the new one.
    pub fn move_to_machine<R: CmuxRunner>(
        &mut self,
        runner: &mut R,
        machine: &Machine,
    ) -> Result<(), MirrorError> {
        self.close(runner, &mut |_| Ok(()))?;
        self.target = Some(machine.target.clone());
        self.workspaces.clear();
        self.boot_id.clear();
        // A group that stayed for the workspaces of a person is found again.
        let listing = CmuxListing::read(runner)?;
        if listing.find_group(&self.external_id()).is_none() {
            self.group_id = None;
            self.icon.clear();
        }
        Ok(())
    }

    /// Close everything that the plugin made, and say what stays and why.
    pub fn close<R: CmuxRunner>(
        &mut self,
        runner: &mut R,
        save: Save,
    ) -> Result<Vec<String>, MirrorError> {
        let mut notes = Vec::new();
        let ids: Vec<String> = self.workspaces.keys().cloned().collect();
        for id in ids {
            if let Some(reason) = self.close_workspace(runner, &id)? {
                notes.push(format!("{} stays: {reason}", self.workspaces[&id].title));
            }
            self.workspaces.remove(&id);
            store(self, save)?;
        }
        let listing = CmuxListing::read(runner)?;
        let Some(group) = listing.find_group(&self.external_id()) else {
            return Ok(notes);
        };
        let header = &group["anchor_workspace_id"];
        let is_empty = group["member_workspace_ids"] == json!([header])
            && group["anchor_workspace_is_generated"] == true;
        if !is_empty || !is_unused(runner, &listing, header) {
            notes.push("the group stays: it has workspaces that the plugin did not make".into());
            return Ok(notes);
        }
        let params = json!({"group_id": group["id"], "remove_generated_anchor": true});
        match call_cmux(runner, "workspace.group.ungroup", params) {
            Err(error) if error.0.contains("invalid_") => {
                notes.push(format!("the group stays: {error}"));
            }
            Err(error) if !is_not_found(&error) => return Err(error),
            _ => {}
        }
        Ok(notes)
    }

    /// The viewer never started in a workspace this pass just made: nothing a
    /// person started can run in its shell yet. Read cmux again and close the
    /// workspace without force: cmux refuses when a program runs in it, and a
    /// workspace they renamed or added a tab to stays with everything in it.
    fn close_failed_start<R: CmuxRunner>(
        &mut self,
        runner: &mut R,
        id: &str,
        row: &MachineWorkspace,
    ) {
        let closed = (|| -> Result<bool, MirrorError> {
            let listing = CmuxListing::read(runner)?;
            let Some(shown) = listing.find_workspace(&row.workspace_id, &row.surface_id) else {
                return Ok(true);
            };
            let is_untouched = shown.title == row.title && shown.surfaces.len() == 1;
            if !is_untouched {
                return Ok(false);
            }
            // No force: a program a person started there keeps it open. Their
            // shell alone does not — closing it is what they asked for.
            let params = json!({"workspace_id": row.workspace_id});
            match call_cmux(runner, "workspace.close", params) {
                Ok(_) => Ok(true),
                // A person typed in it or pinned it: theirs now. Gone: done.
                Err(error) if error.0.contains("confirmation_required") => Ok(false),
                Err(error) if error.0.contains("protected") => Ok(false),
                Err(error) if is_not_found(&error) => Ok(true),
                Err(_) => Ok(false),
            }
        })()
        .unwrap_or(false);
        if closed {
            self.workspaces.remove(id);
            self.forget_removed_group(runner);
        }
    }

    /// Close one workspace. A reason when something of a person is in it.
    fn close_workspace<R: CmuxRunner>(
        &self,
        runner: &mut R,
        id: &str,
    ) -> Result<Option<String>, MirrorError> {
        let row = &self.workspaces[id];
        // Look right before it, since cmux is told not to ask.
        let listing = CmuxListing::read(runner)?;
        let Some(shown) = listing.find_workspace(&row.workspace_id, &row.surface_id) else {
            return Ok(None);
        };
        // A workspace that a person renamed is theirs: only its viewer may go.
        let was_renamed = shown.title != row.title;
        let is_ours = match listing.find_command(&row.surface_id) {
            Some(Some(command)) => self.is_viewer(command, &row.pane_id),
            Some(None) => is_free_shell(runner, &row.surface_id),
            None => false,
        };
        if !is_ours {
            return Ok(Some("another program runs in it".into()));
        }
        let mut reason = None;
        let result = if shown.surfaces.len() > 1 || was_renamed {
            reason = Some(if was_renamed {
                "the person renamed it".to_string()
            } else {
                "it has other tabs".to_string()
            });
            let args = ["close-surface", "--surface", &row.surface_id, "--force"];
            let args = args.map(str::to_string);
            cmux_json_with(runner, &args, Some(&row.workspace_id))
        } else {
            let params = json!({"workspace_id": row.workspace_id, "force": true});
            call_cmux(runner, "workspace.close", params)
        };
        match result {
            Err(error) if error.0.contains("protected") => reason = Some("it is pinned".into()),
            Err(error) if !is_not_found(&error) => return Err(error),
            _ => {}
        }
        if reason.is_some() {
            let _ = runner.run(
                &["clear-status".into(), PILL.into()],
                Some(&row.workspace_id),
            );
        }
        Ok(reason)
    }
}

impl MachineWorkspace {
    fn show_agent<R: CmuxRunner>(
        &mut self,
        runner: &mut R,
        status: &str,
    ) -> Result<(), MirrorError> {
        self.show_status(runner, status, map_status_to_style(Some(status)).icon)
    }

    fn show_status<R: CmuxRunner>(
        &mut self,
        runner: &mut R,
        status: &str,
        icon: &str,
    ) -> Result<(), MirrorError> {
        if self.status == status {
            return Ok(());
        }
        // Herdr says "unknown" where no agent runs.
        let args = match status {
            "unknown" | "" => vec!["clear-status", PILL],
            _ => vec!["set-status", PILL, status, "--icon", icon],
        };
        let args: Vec<String> = args.into_iter().map(str::to_string).collect();
        let output = runner.run(&args, Some(&self.workspace_id))?;
        if output.returncode != 0 {
            return Err(MirrorError(output.stderr.trim().to_string()));
        }
        self.status = status.into();
        Ok(())
    }

    /// Does only an idle shell run where the viewer was? After two minutes with
    /// another program the tab belongs to the person who runs it.
    fn is_free<R: CmuxRunner>(&mut self, runner: &mut R, boot_id: &str) -> bool {
        let mut note = json!({"refused": self.refused});
        if is_given_up(&note, boot_id) {
            return false;
        }
        match ShellFinder::default().check_is_free(runner, &self.surface_id, true) {
            Ok(()) => true,
            Err(refusal) => {
                if refusal.is_program {
                    note_refusal(&mut note, boot_id, crate::handoff::now_ms());
                    self.refused = note["refused"].take();
                }
                false
            }
        }
    }
}

fn store(group: &MachineGroup, save: Save) -> Result<(), MirrorError> {
    save(group).map_err(MirrorError)
}

fn is_free_shell<R: CmuxRunner>(runner: &mut R, surface: &str) -> bool {
    let mut finder = ShellFinder::default();
    finder.check_is_free(runner, surface, true).is_ok()
}

/// A shell cmux started itself, at its prompt, with nothing running in it.
fn is_unused_surface<R: CmuxRunner>(runner: &mut R, listing: &CmuxListing, surface: &str) -> bool {
    listing.find_command(surface) == Some(None) && is_free_shell(runner, surface)
}

/// True when nobody used this workspace: one terminal with an idle shell.
fn is_unused<R: CmuxRunner>(runner: &mut R, listing: &CmuxListing, workspace: &Value) -> bool {
    let workspace = workspace.as_str().and_then(|id| listing.workspaces.get(id));
    let surfaces = workspace.map(|workspace| workspace.surfaces.as_slice());
    let Some([surface]) = surfaces else {
        return false;
    };
    listing.find_command(surface) == Some(None) && is_free_shell(runner, surface)
}

/// The directories of `herdr` and `ssh` in their order, and the usual ones. cmux
/// 0.65.2 loses about every second request from somewhere between 1 and 2 KB on, so
/// not all of PATH.
/// shortcut: a ProxyCommand program elsewhere needs its absolute path in the ssh
/// config, until cmux takes long requests.
fn shorten_path() -> String {
    let programs = ["herdr", "ssh"].map(bridge::which);
    let holds_program = |directory: &&str| {
        let mut found = programs.iter().flatten();
        found.any(|program| Path::new(program).parent() == Some(Path::new(directory)))
    };
    let path = std::env::var("PATH").unwrap_or_default();
    let mut directories: Vec<&str> = path.split(':').filter(holds_program).collect();
    for usual in ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin", "/bin"] {
        if !directories.contains(&usual) {
            directories.push(usual);
        }
    }
    directories.join(":")
}

/// This program by an absolute path. The one on PATH stays the same after an
/// update, but it can be another version.
fn find_executable() -> String {
    let current = std::env::current_exe().unwrap_or("cmux-herdr".into());
    let resolved = current.canonicalize().ok();
    bridge::which("cmux-herdr")
        .filter(|path| std::fs::canonicalize(path).ok() == resolved)
        .unwrap_or_else(|| current.to_string_lossy().into_owned())
}

fn list_wanted(snapshot: &Snapshot) -> Vec<Wanted> {
    let wanted = snapshot.workspaces.iter().filter_map(|workspace| {
        let label = workspace.label.clone().filter(|label| !label.is_empty());
        Some(Wanted {
            id: workspace.workspace_id.clone(),
            title: label.unwrap_or_else(|| workspace.workspace_id.clone()),
            status: workspace.agent_status.clone(),
            pane_id: find_focused_pane(snapshot, workspace)?,
            panes: list_panes(snapshot, workspace),
        })
    });
    wanted.collect()
}

fn list_panes(snapshot: &Snapshot, workspace: &Workspace) -> Vec<String> {
    let panes = snapshot.panes.iter();
    panes
        .filter(|pane| pane.workspace_id == workspace.workspace_id)
        .map(|pane| pane.pane_id.clone())
        .collect()
}

/// The focused pane in the active tab. Without that in the answer: the first one.
fn find_focused_pane(snapshot: &Snapshot, workspace: &Workspace) -> Option<String> {
    let panes = list_panes(snapshot, workspace);
    let tab = workspace.raw["active_tab_id"].as_str();
    let mut layouts = snapshot.layouts.as_array().into_iter().flatten();
    let layout = layouts.find(|row| tab.is_some() && row["tab_id"].as_str() == tab);
    let focused = layout.and_then(|row| row["focused_pane_id"].as_str());
    let focused = focused.filter(|id| panes.iter().any(|pane| pane == id));
    focused
        .map(str::to_string)
        .or_else(|| panes.first().cloned())
}
