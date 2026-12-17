//! Which cmux groups and workspaces belong to which machine.
//!
//! One file for all machines. A process that changes cmux keeps it locked, so an
//! `open` and a `watch` never make the same workspace twice.

use std::collections::BTreeMap;
use std::fs::{self, DirBuilder, File};
use std::io::ErrorKind;
use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;

use rustix::fs::{flock, FlockOperation};
use serde_json::{json, Value};

use crate::machine_group::MachineGroup;
use crate::state::{state_dir, SystemEnv};

const VERSION: i64 = 1;

pub struct MachineRecord {
    path: PathBuf,
    pub groups: BTreeMap<String, MachineGroup>,
    _lock: File,
}

impl MachineRecord {
    /// Waits for another process that changes the groups now.
    pub fn open() -> Result<Self, String> {
        let directory = state_dir(&SystemEnv);
        let path = directory.join("machines.json");
        let failed = |error: std::io::Error| format!("{}: {error}", path.display());
        let mut builder = DirBuilder::new();
        let created = builder.recursive(true).mode(0o700).create(&directory);
        created.map_err(failed)?;
        let lock = File::create(directory.join("machines.lock")).map_err(failed)?;
        flock(&lock, FlockOperation::LockExclusive).map_err(|error| failed(error.into()))?;
        let groups = match fs::read(&path) {
            Ok(text) => {
                read_groups(&text).map_err(|error| format!("{}: {error}", path.display()))?
            }
            Err(error) if error.kind() == ErrorKind::NotFound => BTreeMap::new(),
            Err(error) => return Err(failed(error)),
        };
        Ok(Self {
            path,
            groups,
            _lock: lock,
        })
    }

    pub fn save(&self) -> Result<(), String> {
        let payload = json!({"version": VERSION, "groups": self.groups});
        crate::handoff::atomic_write(&self.path, &payload)
            .map_err(|error| format!("{}: {error}", self.path.display()))
    }
}

/// A record that cannot be read is an error: an empty one would make every
/// workspace a second time.
fn read_groups(text: &[u8]) -> Result<BTreeMap<String, MachineGroup>, String> {
    let mut payload: Value = serde_json::from_slice(text).map_err(|error| error.to_string())?;
    if payload["version"] != VERSION {
        return Err(format!("unknown version {}", payload["version"]));
    }
    serde_json::from_value(payload["groups"].take()).map_err(|error| error.to_string())
}
