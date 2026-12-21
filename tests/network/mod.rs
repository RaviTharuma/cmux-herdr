//! This computer with its default Herdr server, and machines behind a fake ssh.
//!
//! Every server here has a pane `w1:p1`, as real Herdr servers do. The ssh is
//! `tests/fake_ssh.py`, the servers are strict fakes.
#![allow(dead_code)]

use std::fs;
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::time::Duration;

use rustix::process::{test_kill_process, Pid};
use serde_json::{json, Value};

use crate::strict_fakes::{install_fake_cmux, write_executable, FakeHerdr};

pub const SOON: Duration = Duration::from_secs(10);

/// This computer with its default Herdr server, and the machines behind ssh.
pub struct Network {
    pub temp: tempfile::TempDir,
    pub default: FakeHerdr,
    pub saved: Vec<Value>,
}

impl Network {
    pub fn start() -> Self {
        // Unix sockets need a short path.
        let temp = tempfile::Builder::new()
            .prefix("chm")
            .tempdir_in("/tmp")
            .unwrap();
        let root = temp.path();
        for directory in ["bin", "ssh", "run", "config/herdr"] {
            fs::create_dir_all(root.join(directory)).unwrap();
        }
        write_executable(&root.join("bin/ssh"), include_str!("../fake_ssh.py"));
        // Answers everything but the machine list from the default server.
        write_executable(
            &root.join("bin/herdr"),
            r#"#!/bin/sh
echo "$HERDR_SOCKET_PATH $*" >> "$0.log"
case "$*" in
  "machine list --json") cat "$0.machines" ;;
  *) echo '{"result":{"type":"ok"}}' ;;
esac
"#,
        );
        install_fake_cmux(&root.join("bin"));
        let default = FakeHerdr::start(&root.join("config/herdr/herdr.sock"), snapshot(&["home"]));
        let mut network = Self {
            temp,
            default,
            saved: Vec::new(),
        };
        network.save(&[]);
        network
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.temp.path().join(name)
    }

    pub fn save(&mut self, rows: &[Value]) {
        self.saved.extend_from_slice(rows);
        let saved = serde_json::to_string(&self.saved).unwrap();
        fs::write(self.path("bin/herdr.machines"), saved).unwrap();
    }

    /// Save a machine whose session `work` is not the only one there.
    pub fn add(&mut self, name: &str) {
        let home = self.path("ssh").join(name);
        fs::create_dir_all(home.join("work")).unwrap();
        fs::create_dir_all(home.join(".local/bin")).unwrap();
        let sessions = json!({"sessions": [
            {"name": "default", "default": true, "running": true, "socket_path": home.join("herdr.sock")},
            {"name": "work", "default": false, "running": true, "socket_path": home.join("work/herdr.sock")},
        ]});
        fs::write(home.join("sessions.json"), sessions.to_string()).unwrap();
        // A login message comes first, as on real machines.
        write_executable(
            &home.join(".local/bin/herdr"),
            "#!/bin/sh\n[ \"$*\" = 'session list --json' ] || exit 2\necho Welcome\ncat \"$HOME/sessions.json\"\n",
        );
        self.save(&[machine(name, name)]);
    }

    pub fn add_with_server(&mut self, name: &str, workspaces: &[&str]) -> FakeHerdr {
        self.add(name);
        let socket = self.path("ssh").join(name).join("work/herdr.sock");
        FakeHerdr::start(&socket, snapshot(workspaces))
    }

    pub fn set_mode(&self, name: &str, mode: &str) {
        let file = self.path("ssh").join(name).join("mode");
        fs::write(file.with_extension("new"), mode).unwrap();
        fs::rename(file.with_extension("new"), file).unwrap();
    }

    pub fn plugin(&self, args: &[&str]) -> Command {
        let path = std::env::var("PATH").unwrap_or_default();
        let mut command = Command::new(env!("CARGO_BIN_EXE_cmux-herdr"));
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("HERDR_") {
                command.env_remove(name);
            }
        }
        command
            .args(args)
            .env("PATH", format!("{}:{path}", self.path("bin").display()))
            .env("HOME", self.temp.path())
            .env("XDG_CONFIG_HOME", self.path("config"))
            .env("XDG_STATE_HOME", self.path("state"))
            .env("XDG_RUNTIME_DIR", self.path("run"))
            .env("FAKE_SSH_ROOT", self.path("ssh"))
            .env("CMUX_HERDR_NATIVE_STATE_DIR", self.path("native"))
            .env("CMUX_SURFACE_ID", "surface-host")
            .env("FAKE_CMUX_LOG", self.path("cmux.log"))
            .env("FAKE_CMUX_STATE", self.path("cmux.json"))
            .stdin(Stdio::null());
        command
    }

    pub fn run(&self, args: &[&str]) -> Output {
        self.plugin(args).output().unwrap()
    }

    pub fn spawn(&self, args: &[&str]) -> Running {
        let mut command = self.plugin(args);
        command.stdout(Stdio::null()).stderr(Stdio::null());
        Running(command.spawn().unwrap())
    }

    /// What `machines --json` says, by name.
    pub fn list(&self) -> Value {
        let output = self.run(&["machines", "--json"]);
        assert!(output.status.success(), "{output:?}");
        let rows: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap();
        let named = |row: Value| (text(&row["name"]), row);
        Value::Object(rows.into_iter().map(named).collect())
    }

    pub fn ssh_calls(&self) -> Vec<Value> {
        let log = fs::read_to_string(self.path("ssh/ssh.log")).unwrap_or_default();
        log.lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    /// Process ids of the ssh calls that forward sockets.
    pub fn links(&self) -> Vec<Pid> {
        self.ssh_calls()
            .iter()
            .filter(|call| call["options"]["-N"] == true)
            .map(|call| Pid::from_raw(call["pid"].as_i64().unwrap() as i32).unwrap())
            .collect()
    }

    pub fn sockets(&self) -> Vec<PathBuf> {
        let links = fs::read_dir(self.path("run/cmux-herdr"))
            .into_iter()
            .flatten();
        links
            .flat_map(|link| fs::read_dir(link.unwrap().path()).unwrap())
            .map(|file| file.unwrap().path())
            .filter(|path| path.extension().is_some_and(|kind| kind == "sock"))
            .collect()
    }

    /// Nothing but the machine list was asked on this computer. A command may ask
    /// the herdr command line, but only about the socket of the machine.
    #[track_caller]
    pub fn assert_local_server_untouched(&self) {
        assert_eq!(self.default.methods(), [""; 0]);
        let log = fs::read_to_string(self.path("bin/herdr.log")).unwrap_or_default();
        let links = self.path("run/cmux-herdr");
        let is_remote = |call: &&str| {
            call.ends_with("machine list --json") || call.starts_with(links.to_str().unwrap())
        };
        let others: Vec<&str> = log.lines().filter(|call| !is_remote(call)).collect();
        assert_eq!(others, [""; 0]);
    }
}

/// A command that is stopped with the test.
pub struct Running(pub Child);

impl Running {
    pub fn kill(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.kill();
    }
}

pub fn text(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_string()
}

pub fn is_running(pid: &Pid) -> bool {
    test_kill_process(*pid).is_ok()
}

pub fn machine(name: &str, target: &str) -> Value {
    json!({"id": format!("id-{name}"), "label": name, "target": target, "session": "work", "enabled": true, "selected": false})
}

pub fn snapshot(workspaces: &[&str]) -> Value {
    let rows = |row: &dyn Fn(String, &str) -> Value| -> Vec<Value> {
        let numbered = workspaces.iter().enumerate();
        numbered
            .map(|(index, label)| row(format!("w{}", index + 1), label))
            .collect()
    };
    json!({
        "workspaces": rows(&|id, label| json!({"workspace_id": id, "label": label, "tab_count": 1, "agent_status": "idle"})),
        "tabs": rows(&|id, _| json!({"tab_id": format!("{id}:t1"), "workspace_id": id, "label": "main"})),
        "panes": rows(&|id, _| json!({"pane_id": format!("{id}:p1"), "tab_id": format!("{id}:t1"),
            "workspace_id": id, "agent": "pi", "agent_status": "idle", "focused": id == "w1"})),
        "layouts": []
    })
}
