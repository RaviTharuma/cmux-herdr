//! `cmux-herdr machines`: this computer and the saved machines, with their
//! workspaces.

use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::machine::{self, Machine, MachineFailure, MachineState};
use crate::machine_link::{MachineLink, CONNECT_LIMIT};
use crate::socket::SocketClient;

const ANSWER_LIMIT: Duration = Duration::from_secs(3);

pub const THIS_COMPUTER: &str = if cfg!(target_os = "macos") {
    "This Mac"
} else {
    "This computer"
};

/// Ask every machine at the same time. One that does not answer keeps its own row.
pub fn check_machines(machines: &[Machine]) -> Vec<Value> {
    let (sender, receiver) = mpsc::channel();
    for (index, machine) in machines.iter().cloned().enumerate() {
        let sender = sender.clone();
        std::thread::spawn(move || sender.send((index, find_workspaces(&machine))));
    }
    drop(sender);
    let this_computer = match crate::live::resolve_socket_path() {
        Some(socket) => list_workspaces(&socket),
        None => Err(stopped("HERDR_SOCKET_PATH is not an absolute path")),
    };
    let mut answers = vec![None; machines.len()];
    let deadline = Instant::now() + CONNECT_LIMIT + 2 * ANSWER_LIMIT;
    while let Ok((index, answer)) =
        receiver.recv_timeout(deadline.saturating_duration_since(Instant::now()))
    {
        answers[index] = Some(answer);
    }
    let first = describe(None, this_computer);
    let others = machines.iter().zip(answers).map(|(machine, answer)| {
        let silent = || Err(MachineFailure::new(MachineState::Offline, "no answer"));
        describe(Some(machine), answer.unwrap_or_else(silent))
    });
    std::iter::once(first).chain(others).collect()
}

fn find_workspaces(machine: &Machine) -> Result<Vec<Value>, MachineFailure> {
    if !machine.is_enabled {
        return Err(MachineFailure::new(
            MachineState::TurnedOff,
            "turned off in Herdr",
        ));
    }
    let link = MachineLink::open(machine)?;
    list_workspaces(&link.socket().to_string_lossy())
}

fn stopped(reason: impl Into<String>) -> MachineFailure {
    MachineFailure::new(MachineState::ServerStopped, reason)
}

/// The list itself, or a reason. Never an empty list because nothing answered.
fn list_workspaces(socket: &str) -> Result<Vec<Value>, MachineFailure> {
    let mut client = SocketClient::new(socket, ANSWER_LIMIT);
    client
        .connect()
        .and_then(|()| client.request("workspace.list", json!({})))
        .map_err(|error| stopped(error.message))?
        .get("workspaces")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .map(|row| json!({"workspace_id": row["workspace_id"], "label": row["label"]}))
                .collect()
        })
        .ok_or_else(|| stopped("Herdr answered without a list of workspaces"))
}

fn describe(machine: Option<&Machine>, answer: Result<Vec<Value>, MachineFailure>) -> Value {
    let (state, reason, workspaces) = match answer {
        Ok(workspaces) => (MachineState::Online, None, Some(workspaces)),
        Err(failure) => (failure.state, Some(failure.reason), None),
    };
    json!({
        "id": machine.map(|machine| &machine.id),
        "name": machine.map_or(THIS_COMPUTER, |machine| &machine.name),
        "target": machine.map(|machine| &machine.target),
        "session": machine.map(|machine| &machine.session),
        "state": state.to_string(),
        "reason": reason,
        "workspaces": workspaces,
    })
}

/// Print the list. The exit code is 1 when Herdr could not name its machines.
pub fn print_machines(as_json: bool) -> i32 {
    let saved = machine::list_machines();
    let rows = check_machines(saved.as_deref().unwrap_or_default());
    if as_json {
        println!("{:#}", Value::Array(rows));
    } else {
        for row in &rows {
            print_row(row);
        }
    }
    match saved {
        Ok(_) => 0,
        Err(error) => {
            eprintln!("cmux-herdr: {error}");
            1
        }
    }
}

fn print_row(row: &Value) {
    let text = |value: &Value| value.as_str().unwrap_or_default().to_string();
    let reason = match &row["reason"] {
        Value::Null => String::new(),
        reason => format!(" ({})", text(reason)),
    };
    println!("{}: {}{reason}", text(&row["name"]), text(&row["state"]));
    for workspace in row["workspaces"].as_array().into_iter().flatten() {
        println!(
            "  {}  {}",
            text(&workspace["workspace_id"]),
            text(&workspace["label"])
        );
    }
}
