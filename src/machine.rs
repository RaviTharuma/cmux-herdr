//! The machines that the user saved in Herdr (`herdr machine add`).
//!
//! Herdr owns that list. The plugin only reads it, through Herdr's own command.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::bridge;
use crate::lifecycle::has_hidden_character;

const LIST_LIMIT: Duration = Duration::from_secs(8);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Machine {
    pub id: String,
    pub name: String,
    /// What `ssh` connects to.
    pub target: String,
    /// The Herdr session on that machine.
    pub session: String,
    pub is_enabled: bool,
}

impl Machine {
    fn read(row: &Value) -> Self {
        let text = |key: &str| row[key].as_str().unwrap_or_default().to_string();
        Self {
            id: text("id"),
            name: text("label"),
            target: text("target"),
            session: text("session"),
            is_enabled: row["enabled"].as_bool().unwrap_or(false),
        }
    }

    /// Why the plugin must not connect to what Herdr saved.
    pub fn find_flaw(&self) -> Option<String> {
        let is_unsafe = |text: &str| text.is_empty() || has_hidden_character(text);
        if is_unsafe(&self.target) || self.target.starts_with('-') || self.target.contains(' ') {
            return Some("its ssh target is empty or could be read as an option".into());
        }
        if is_unsafe(&self.id) || is_unsafe(&self.session) {
            return Some("Herdr names no session for it".into());
        }
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MachineState {
    Online,
    Offline,
    SignInNeeded,
    ServerStopped,
    TurnedOff,
}

impl std::fmt::Display for MachineState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Online => "online",
            Self::Offline => "offline",
            Self::SignInNeeded => "sign-in needed",
            Self::ServerStopped => "server stopped",
            Self::TurnedOff => "turned off",
        })
    }
}

/// Why there is no connection to the Herdr server of a machine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineFailure {
    pub state: MachineState,
    pub reason: String,
}

impl MachineFailure {
    pub fn new(state: MachineState, reason: impl Into<String>) -> Self {
        Self {
            state,
            reason: reason.into(),
        }
    }
}

impl std::fmt::Display for MachineFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.state, self.reason)
    }
}

/// Read the machines that Herdr has saved.
pub fn list_machines() -> Result<Vec<Machine>, String> {
    let failed = |reason: &str| format!("Herdr did not list its machines: {reason}");
    let output = bridge::run_cmd(&["herdr", "machine", "list", "--json"], LIST_LIMIT, None)
        .map_err(|error| failed(&error.to_string()))?;
    if output.returncode != 0 {
        return Err(failed(output.stderr.trim()));
    }
    let list = bridge::parse_json_payload(&output.stdout).map_err(|error| failed(&error.0))?;
    let rows = list.as_array().ok_or_else(|| failed("not a list"))?;
    Ok(rows.iter().map(Machine::read).collect())
}

/// The one machine with this name or id. Never a guess.
pub fn find_machine(name: &str) -> Result<Machine, String> {
    find_matching_machine(name, |machine| machine.id == name || machine.name == name)
}

/// Viewers must not resolve to a reused label or another session of a profile.
pub fn find_machine_session(id: &str, session: &str) -> Result<Machine, String> {
    find_matching_machine(id, |machine| machine.id == id && machine.session == session)
}

/// A viewer pins the ssh target it was started for. When Herdr saves another
/// address for the machine, what the viewer types must never run there, so the
/// machine of its command does not exist any more.
pub fn find_machine_target(id: &str, session: &str, target: &str) -> Result<Machine, String> {
    find_matching_machine(id, |machine| {
        machine.id == id && machine.session == session && machine.target == target
    })
}

/// Only the existence check of a viewer: its machine is gone when the address it
/// was started for is gone — another session of it is a machine that is away,
/// never one that is gone. The viewer waits for its own session to come back,
/// and must never end for a machine that still answers at its address.
pub fn find_machine_home(id: &str, target: &str) -> Result<Machine, String> {
    find_matching_machine(id, |machine| machine.id == id && machine.target == target)
}

/// The one machine the matcher names: its machine, that it is gone, or nothing
/// when the list itself cannot be read — a Herdr that does not answer never
/// proves that a machine is gone.
/// The one machine the matcher picks out of a list: the machine, that it is
/// gone, or that it cannot be told apart.
fn machine_presence_in(
    machines: Vec<Machine>,
    name: &str,
    matches: impl Fn(&Machine) -> bool,
) -> Result<Machine, String> {
    let mut matched = machines;
    matched.retain(|machine| !name.is_empty() && matches(machine));
    match matched.len() {
        0 => Err(format!(
            "unknown machine {name:?}; `cmux-herdr machines` lists them"
        )),
        1 => Ok(matched.remove(0)),
        _ => {
            let ids: Vec<_> = matched.into_iter().map(|machine| machine.id).collect();
            Err(format!(
                "machine {name:?} is ambiguous; use its id: {}",
                ids.join(", ")
            ))
        }
    }
}

/// The one machine the matcher names — but only what can be proven: its machine,
/// or that it is gone. Nothing when the list itself cannot be read, because a
/// Herdr that does not answer never proves that a machine is gone.
pub fn machine_presence(
    name: &str,
    matches: impl Fn(&Machine) -> bool,
) -> Result<Option<Machine>, String> {
    match list_machines() {
        Ok(machines) => machine_presence_in(machines, name, matches).map(Some),
        Err(_) => Ok(None),
    }
}

fn find_matching_machine(
    name: &str,
    matches: impl Fn(&Machine) -> bool,
) -> Result<Machine, String> {
    let machine = machine_presence_in(list_machines()?, name, matches)?;
    if !machine.is_enabled {
        return Err(format!("machine {name:?} is turned off in Herdr"));
    }
    match machine.find_flaw() {
        Some(flaw) => Err(format!("machine {name:?} cannot be used: {flaw}")),
        None => Ok(machine),
    }
}
