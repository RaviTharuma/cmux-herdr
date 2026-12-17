//! The Herdr server of a machine, read over and over.

use std::time::Duration;

use serde_json::json;

use crate::bridge::read_whole_snapshot;
use crate::machine::{Machine, MachineFailure, MachineState};
use crate::machine_link::MachineLink;
use crate::model::Snapshot;
use crate::socket::SocketClient;

const ANSWER_LIMIT: Duration = Duration::from_secs(3);

/// What a machine said. `Ok(None)`: its server runs, but its answer proves nothing
/// about its workspaces.
pub type MachineAnswer = Result<Option<Snapshot>, MachineFailure>;

pub enum MachineServer {
    /// This computer.
    Local(String),
    Linked(MachineLink),
}

impl MachineServer {
    /// Connect and wait for it.
    pub fn open(machine: &Machine) -> Result<Self, MachineFailure> {
        MachineLink::open(machine).map(Self::Linked)
    }

    /// Connect in the background.
    pub fn start(machine: &Machine) -> Result<Self, MachineFailure> {
        MachineLink::start(machine).map(Self::Linked)
    }

    pub fn read(&self) -> MachineAnswer {
        let socket = match self {
            Self::Local(socket) => socket.clone(),
            Self::Linked(link) => link.socket().to_string_lossy().into_owned(),
        };
        // Never the `herdr` command: it would ask the server of this computer.
        let mut client = SocketClient::new(socket, ANSWER_LIMIT);
        let answer = client
            .connect()
            .and_then(|()| client.request("session.snapshot", json!({})));
        match answer {
            Ok(answer) => {
                // An empty list comes from a server that still starts.
                Ok(read_whole_snapshot(&answer).filter(|found| !found.workspaces.is_empty()))
            }
            Err(error) => Err(match self {
                Self::Local(_) => MachineFailure::new(MachineState::ServerStopped, error.message),
                Self::Linked(link) => link.explain_failure(),
            }),
        }
    }
}
