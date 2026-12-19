//! Every command talks to the Herdr server that the user named, or to none.
//!
//! Two servers have the same pane ids here, as two real Herdr servers do.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;

use serde_json::{json, Value};

mod strict_fakes;
use strict_fakes::{install_fake_cmux, wait_until, write_executable, FakeHerdr};

/// A home directory with a running default Herdr server, a second server and a
/// herdr command line that answers everything from the default server.
struct TwoServers {
    temp: tempfile::TempDir,
    default: FakeHerdr,
    other: FakeHerdr,
}

impl TwoServers {
    fn start() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let config = temp.path().join("config/herdr");
        fs::create_dir_all(&config).unwrap();
        let default = FakeHerdr::start(&config.join("herdr.sock"), snapshot(&["home"]));
        let other = FakeHerdr::start(
            &temp.path().join("other.sock"),
            snapshot(&["work", "twin", "twin"]),
        );
        write_executable(
            &temp.path().join("herdr"),
            r#"#!/bin/sh
echo "$*" >> "$0.log"
case "$*" in
  "pane list"*) echo '{"result":{"panes":[{"pane_id":"w1:p1","tab_id":"w1:t1","workspace_id":"w1","agent":"pi"}]}}' ;;
  "tab list") echo '{"result":{"tabs":[{"tab_id":"w1:t1","workspace_id":"w1","label":"main"}]}}' ;;
  "workspace list") echo '{"result":{"workspaces":[{"workspace_id":"w1","label":"home"}]}}' ;;
  *) echo '{"result":{"type":"ok"}}' ;;
esac
"#,
        );
        install_fake_cmux(temp.path());
        Self {
            temp,
            default,
            other,
        }
    }

    fn other_socket(&self) -> PathBuf {
        self.temp.path().join("other.sock")
    }

    /// A shell outside Herdr: no Herdr variable is set.
    fn command(&self, program: impl AsRef<Path>) -> Command {
        let root = self.temp.path();
        let path = std::env::var("PATH").unwrap_or_default();
        let mut command = Command::new(program.as_ref());
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("HERDR_") {
                command.env_remove(name);
            }
        }
        command
            .env("PATH", format!("{}:{path}", root.display()))
            .env("HOME", root)
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_STATE_HOME", root.join("state"))
            .env("CMUX_HERDR_NATIVE_STATE_DIR", root.join("native"))
            .env("CMUX_SURFACE_ID", "surface-host")
            .env("FAKE_CMUX_LOG", root.join("cmux.log"))
            .env("FAKE_CMUX_STATE", root.join("cmux.json"));
        command
    }

    fn plugin(&self, args: &[&str]) -> Command {
        let mut command = self.command(env!("CARGO_BIN_EXE_cmux-herdr"));
        command.args(args);
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.plugin(args).output().unwrap()
    }

    /// Calls of the herdr command line that do more than read.
    fn cli_writes(&self) -> Vec<String> {
        let log = fs::read_to_string(self.temp.path().join("herdr.log")).unwrap_or_default();
        let is_read = |call: &str| {
            [
                "status",
                "pane list",
                "tab list",
                "workspace list",
                "agent list",
                "api snapshot",
                "pane layout",
                "pane read",
                "pane get",
                "--version",
            ]
            .iter()
            .any(|read| call.starts_with(read))
        };
        let writes = log.lines().filter(|call| !is_read(call));
        writes.map(str::to_string).collect()
    }
}

fn snapshot(workspaces: &[&str]) -> Value {
    let rows = |row: &dyn Fn(String, &str) -> Value| -> Vec<Value> {
        let numbered = workspaces.iter().enumerate();
        numbered
            .map(|(index, label)| row(format!("w{}", index + 1), label))
            .collect()
    };
    json!({
        "workspaces": rows(&|id, label| json!({"workspace_id": id, "label": label, "tab_count": 1})),
        "tabs": rows(&|id, _| json!({"tab_id": format!("{id}:t1"), "workspace_id": id, "label": "main"})),
        "panes": rows(&|id, _| json!({"pane_id": format!("{id}:p1"), "tab_id": format!("{id}:t1"),
            "workspace_id": id, "agent": "pi", "agent_status": "idle", "focused": id == "w1"})),
        "layouts": []
    })
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn a_write_without_a_named_server_is_refused() {
    let servers = TwoServers::start();
    for args in [
        &["send", "w1:p1", "hello"][..],
        &["send-key", "w1:p1", "Enter"],
        &["focus-pane", "w1:p1"],
        &["focus-agent", "w1:p1"],
        &["focus-tab", "main"],
        &["focus-workspace", "w1"],
        &["close-pane", "w1:p1"],
        &["close-pane", "w1:p1", "--force"],
        &["close-tab", "w1:t1"],
        &["split"],
        &["resize-pane", "w1:p1", "--direction", "right"],
        &["rename-agent", "w1:p1", "x"],
        &["api", "pane.close", "--params", "{\"pane_id\":\"w1:p1\"}"],
        &["attach-pane", "w1:p1"],
        &["mirror", "--all", "--workspace", "workspace:1"],
        &["watch", "--workspace", "workspace:1"],
        &["watch", "--once", "--workspace", "workspace:1"],
    ] {
        let mut run = servers.plugin(args);
        let run = run.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut run = run.spawn().unwrap();
        // Without the refusal `watch` and `attach-pane` run until they are stopped.
        wait_until(Duration::from_secs(10), || {
            run.try_wait().unwrap().is_some()
        });
        let _ = run.kill();
        let output = run.wait_with_output().unwrap();
        assert_eq!(output.status.code(), Some(1), "{args:?}: {output:?}");
        assert!(stderr(&output).contains("--socket"), "{args:?}: {output:?}");
    }
    assert_eq!(servers.cli_writes(), [""; 0]);
    assert_eq!(servers.default.methods(), [""; 0]);
    let cmux = fs::read_to_string(servers.temp.path().join("cmux.json")).unwrap_or_default();
    assert!(!cmux.contains("attach-pane"), "{cmux}");
}

#[test]
fn a_read_without_a_named_server_still_works() {
    let servers = TwoServers::start();
    for args in [
        &["tree"][..],
        &["agents"],
        &["read-pane", "w1:p1"],
        &["sessions", "--json"],
        &["mirror", "--all", "--workspace", "workspace:1", "--dry-run"],
        &["api", "pane.list"],
    ] {
        let output = servers.run(args);
        assert!(output.status.success(), "{args:?}: {output:?}");
    }
    assert_eq!(servers.cli_writes(), [""; 0]);
}

#[test]
fn the_socket_option_beats_the_environment() {
    let servers = TwoServers::start();
    let socket = servers.other_socket();
    let socket = socket.to_str().unwrap();
    let default = servers.temp.path().join("config/herdr/herdr.sock");
    for args in [
        &["--socket", socket, "send", "w1:p1", "hello"][..],
        &["focus-pane", "w1:p1", "--socket", socket],
        &["sessions", "--json", "--socket", socket],
        &["attach", "--session", "work", "--json", "--socket", socket],
    ] {
        let mut command = servers.plugin(args);
        command.env("HERDR_SOCKET_PATH", &default);
        let output = command.output().unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
        if args[0] == "sessions" {
            let text = String::from_utf8_lossy(&output.stdout).into_owned();
            assert!(text.contains("twin") && !text.contains("home"), "{text}");
        }
    }
    assert_eq!(
        servers.other.requests("pane.send_text"),
        [json!({"pane_id": "w1:p1", "text": "hello"})]
    );
    assert_eq!(servers.other.requests("pane.focus").len(), 1);
    assert_eq!(servers.default.methods(), [""; 0]);
    assert_eq!(servers.cli_writes(), [""; 0]);

    // The tab of this shell belongs to the other server.
    let mut command = servers.plugin(&["mirror", "--workspace", "workspace:1", "--socket", socket]);
    command
        .env("HERDR_SOCKET_PATH", &default)
        .env("HERDR_TAB_ID", "w1:t1");
    let output = command.output().unwrap();
    assert!(stderr(&output).contains("needs HERDR_TAB_ID"), "{output:?}");

    // A wrong path must not fall back to the server of the environment.
    let mut command = servers.plugin(&["--socket", "other.sock", "send", "w1:p1", "hello"]);
    let output = command.env("HERDR_SOCKET_PATH", &default).output().unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(servers.default.methods(), [""; 0]);
}

#[test]
fn an_unknown_or_ambiguous_session_changes_nothing() {
    let servers = TwoServers::start();
    let socket = servers.other_socket();
    let socket = socket.to_str().unwrap();
    for command in ["attach", "restore", "detach", "sessions", "observe"] {
        for (session, reason) in [("nowhere", "not found"), ("twin", "ambiguous")] {
            let output = servers.run(&[command, "--socket", socket, "--session", session]);
            let error = stderr(&output);
            assert_eq!(output.status.code(), Some(1), "{command}: {output:?}");
            assert!(error.contains(reason) && error.contains(session), "{error}");
        }
    }
    let state = servers.temp.path().join("state");
    assert!(
        !state.exists(),
        "state was written: {:?}",
        fs::read_dir(state)
    );
    // Its id names one of the two.
    let output = servers.run(&["attach", "--socket", socket, "--session", "w3", "--json"]);
    assert!(output.status.success(), "{output:?}");
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["attach"]["workspace_ids"], json!(["ws-w3"]));
}

/// Run what a cmux surface runs: a shell command without any Herdr variable.
#[track_caller]
fn assert_viewer_reads_the_other_server(servers: &TwoServers, command: &str) {
    let before = servers.other.requests("pane.read").len();
    let mut viewer = servers
        .command("sh")
        .args(["-c", &format!("exec {command} > /dev/null")])
        .spawn()
        .unwrap();
    let reads = || servers.other.requests("pane.read").len() > before;
    let has_read = wait_until(Duration::from_secs(5), reads);
    let _ = viewer.kill();
    let _ = viewer.wait();
    assert!(has_read, "{command}");
    assert_eq!(servers.default.methods(), [""; 0]);
}

#[test]
fn a_mirrored_viewer_keeps_its_server() {
    let servers = TwoServers::start();
    // The viewer starts in another directory.
    for (index, socket) in [servers.other_socket(), "other.sock".into()]
        .iter()
        .enumerate()
    {
        let workspace = ["mirror", "--all", "--workspace", "workspace:1"];
        let output = servers
            .plugin(&workspace)
            .current_dir(servers.temp.path())
            .env("HERDR_SOCKET_PATH", socket)
            .env(
                "XDG_STATE_HOME",
                servers.temp.path().join(index.to_string()),
            )
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let cmux = fs::read(servers.temp.path().join("cmux.json")).unwrap();
        let cmux: Value = serde_json::from_slice(&cmux).unwrap();
        let newest = format!("surface:{}", cmux["next"].as_i64().unwrap() - 1);
        let viewer = cmux["surfaces"][newest]["command"].as_str().unwrap();
        assert_viewer_reads_the_other_server(&servers, viewer);
    }
}

/// The plugin asks the herdr command line when nothing listens on the socket.
#[test]
fn the_command_line_is_used_once_and_in_its_own_words() {
    let servers = TwoServers::start();
    let herdr = servers.temp.path().join("herdr");
    // What a server leaves behind when it dies.
    let socket = servers.temp.path().join("gone.sock");
    drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());
    let run = |script: &str, args: &[&str]| {
        let _ = fs::remove_file(herdr.with_extension("log"));
        write_executable(
            &herdr,
            &format!("#!/bin/sh\necho \"$*\" >> \"$0.log\"\n{script}\n"),
        );
        let mut command = servers.plugin(args);
        command.env("HERDR_SOCKET_PATH", &socket);
        let output = command.output().unwrap();
        let log = fs::read_to_string(herdr.with_extension("log")).unwrap_or_default();
        (output, log)
    };
    let press = ["send-key", "w1:p1", "C-Up"];
    // It ends without a word or does not end: the key may be in the pane.
    for script in ["exit 1", "exec sleep 20"] {
        let (output, log) = run(script, &press);
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert!(stderr(&output).contains("delivery uncertain"), "{output:?}");
        assert_eq!(log, "pane send-keys w1:p1 ctrl+up\n");
    }
    // It refused the key, so the terminal sequence is safe.
    let refusal = r#"case "$2" in send-keys) echo '{"id":"cli:request","error":{"code":"invalid_key","message":"no"}}' >&2; exit 1;; esac"#;
    let (output, log) = run(refusal, &press);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(log.lines().count(), 2, "{log}");

    let (_, log) = run(
        "",
        &[
            "release-agent",
            "w1:p1",
            "--source",
            "hook",
            "--agent",
            "pi",
        ],
    );
    assert_eq!(log, "pane release-agent w1:p1 --source hook --agent pi\n");
    let params = r#"{"pane_id":"w1:p1","source":"recent_unwrapped"}"#;
    let (_, log) = run("", &["api", "pane.read", "--params", params]);
    assert_eq!(log, "pane read w1:p1 --source recent-unwrapped\n");
    // The wait that the user asked for comes on top of the normal limit.
    let wait = ["wait-output", "w1:p1", "ready", "--timeout", "4000"];
    let (output, _) = run("sleep 9; echo '{\"result\":{\"type\":\"ok\"}}'", &wait);
    assert!(output.status.success(), "{output:?}");
}

#[test]
fn dock_actions_run_as_they_are_written() {
    let servers = TwoServers::start();
    let plugin = servers.temp.path().join("cmux-herdr");
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_cmux-herdr"), plugin).unwrap();
    let output = servers
        .plugin(&["rail", "--json"])
        .env("HERDR_SOCKET_PATH", servers.other_socket())
        .output()
        .unwrap();
    let rail: Value = serde_json::from_slice(&output.stdout).unwrap();
    let actions = rail["dock_actions"].as_array().unwrap();
    assert!(actions.len() >= 4, "{rail}");
    for action in actions {
        let command = action["cli"]
            .as_str()
            .unwrap()
            .replace("<pane_id>", "w1:p1");
        if action["id"] == "attach-pane" {
            assert_viewer_reads_the_other_server(&servers, &command);
            continue;
        }
        let output = servers.command("sh").args(["-c", &command]).output();
        let output = output.unwrap();
        assert!(output.status.success(), "{command}: {output:?}");
    }
    assert_eq!(servers.other.requests("agent.focus").len(), 2);
    assert_eq!(servers.default.methods(), [""; 0]);
}

#[test]
fn a_named_key_is_sent_once() {
    let servers = TwoServers::start();
    let socket = servers.other_socket();
    let press = |key: &str| {
        let args = [
            "--socket",
            socket.to_str().unwrap(),
            "send-key",
            "w1:p1",
            key,
        ];
        servers.run(&args)
    };
    // A key name that this Herdr does not know goes out as a terminal sequence.
    servers
        .other
        .refuse("pane.send_keys", "invalid_key", "unsupported key ctrl+up");
    let output = press("C-Up");
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        servers.other.requests("pane.send_text"),
        [json!({"pane_id": "w1:p1", "text": "\u{1b}[1;5A"})]
    );
    // A lost answer is no refusal: the key may be in the pane already.
    servers.other.lose_replies("pane.send_keys");
    let output = press("C-Up");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(stderr(&output).contains("delivery uncertain"), "{output:?}");
    assert_eq!(servers.other.requests("pane.send_keys").len(), 2);
    assert_eq!(servers.other.requests("pane.send_text").len(), 1);
    assert_eq!(servers.cli_writes(), [""; 0]);
}

#[test]
fn a_named_key_does_not_fall_back_after_an_unrelated_error() {
    let servers = TwoServers::start();
    let socket = servers.other_socket();
    let press = [
        "--socket",
        socket.to_str().unwrap(),
        "send-key",
        "w1:p1",
        "C-Up",
    ];
    servers
        .other
        .refuse("pane.send_keys", "pane_send_failed", "delivery failed");
    let output = servers.run(&press);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(servers.other.requests("pane.send_text").len(), 0);

    servers
        .other
        .refuse("pane.send_keys", "invalid_key", "unsupported key ctrl+up");
    for id in [Value::Null, json!(""), json!("unrelated")] {
        servers.other.use_error_id(id);
        let output = servers.run(&press);
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert!(stderr(&output).contains("delivery uncertain"), "{output:?}");
    }
    assert_eq!(servers.other.requests("pane.send_keys").len(), 4);
    assert_eq!(servers.other.requests("pane.send_text").len(), 0);
    assert_eq!(servers.cli_writes(), [""; 0]);
}

#[test]
fn a_named_key_does_not_fall_back_after_a_contradictory_socket_reply() {
    let servers = TwoServers::start();
    let socket = servers.other_socket();
    servers
        .other
        .refuse("pane.send_keys", "invalid_key", "unsupported key ctrl+up");
    servers.other.use_error_result(json!({"type":"ok"}));
    let output = servers.run(&[
        "--socket",
        socket.to_str().unwrap(),
        "send-key",
        "w1:p1",
        "C-Up",
    ]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(stderr(&output).contains("delivery uncertain"), "{output:?}");
    assert_eq!(servers.other.requests("pane.send_keys").len(), 1);
    assert_eq!(servers.other.requests("pane.send_text").len(), 0);
    assert_eq!(servers.cli_writes(), [""; 0]);
}

#[test]
fn a_named_key_does_not_fall_back_after_contradictory_cli_output() {
    let servers = TwoServers::start();
    let herdr = servers.temp.path().join("herdr");
    let socket = servers.temp.path().join("gone.sock");
    drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());
    let error = json!({"id":"cli:request","error":{"code":"invalid_key","message":"no"}});
    let success = json!({"id":"cli:request","result":{"type":"ok"}});
    let mut mixed = error.clone();
    mixed["result"] = success["result"].clone();
    let quotes = char::from(39);
    for output in [
        format!("echo {quotes}{mixed}{quotes} >&2"),
        format!("echo {quotes}{error}{quotes} >&2; echo {quotes}{success}{quotes} >&2"),
        format!("echo {quotes}{error}{quotes} >&2; echo {quotes}{success}{quotes}"),
    ] {
        let _ = fs::remove_file(herdr.with_extension("log"));
        write_executable(
            &herdr,
            &format!(
                r#"#!/bin/sh
echo "$*" >> "$0.log"
case "$2" in send-keys) {output}; exit 1;; esac
"#
            ),
        );
        let result = servers
            .plugin(&["send-key", "w1:p1", "C-Up"])
            .env("HERDR_SOCKET_PATH", &socket)
            .output()
            .unwrap();
        assert_eq!(result.status.code(), Some(1), "{result:?}");
        let log = fs::read_to_string(herdr.with_extension("log")).unwrap();
        assert_eq!(log, "pane send-keys w1:p1 ctrl+up\n");
    }
}

#[test]
fn the_live_check_refuses_a_server_that_it_did_not_create() {
    let servers = TwoServers::start();
    let socket = servers.temp.path().join("config/herdr/herdr.sock");
    let status = json!({"running": false, "socket": socket});
    write_executable(
        &servers.temp.path().join("herdr"),
        &format!("#!/bin/sh\necho \"$* $XDG_CONFIG_HOME\" >> \"$0.log\"\necho '{status}'\n"),
    );
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("e2e/live.sh");
    let mut command = servers.command(script);
    command.arg(env!("CARGO_BIN_EXE_cmux-herdr"));
    let output = command.output().unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(stderr(&output).contains("REFUSED"), "{output:?}");
    let log = fs::read_to_string(servers.temp.path().join("herdr.log")).unwrap();
    assert_eq!(log.lines().count(), 1, "{log}");
    let (call, own_config) = log.trim_end().rsplit_once(' ').unwrap();
    assert!(call.ends_with("status server --json"), "{log}");
    assert!(own_config.starts_with("/tmp/chx."), "{log}");
    assert!(!Path::new(own_config).exists(), "{own_config} is left over");
}
