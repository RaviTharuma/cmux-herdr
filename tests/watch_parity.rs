use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

mod strict_fakes;
use strict_fakes::{install_fake_cmux, wait_until, write_executable, FakeHerdr};

fn snapshot() -> Value {
    json!({
        "workspaces": [{"workspace_id": "w1", "label": "work", "tab_count": 1}],
        "tabs": [{"tab_id": "t1", "workspace_id": "w1", "label": "main", "pane_count": 1}],
        "panes": [{
            "pane_id": "p1",
            "tab_id": "t1",
            "workspace_id": "w1",
            "label": "agent",
            "agent": "pi",
            "agent_status": "working",
            "focused": true
        }],
        "layouts": []
    })
}

fn find_state_file(directory: &Path, prefix: &str) -> Option<PathBuf> {
    fs::read_dir(directory).ok()?.flatten().find_map(|entry| {
        entry
            .file_name()
            .to_str()
            .filter(|name| name.starts_with(prefix))
            .map(|_| entry.path())
    })
}

fn heartbeat(path: &Path) -> i64 {
    serde_json::from_str::<Value>(&fs::read_to_string(path).unwrap()).unwrap()["heartbeat_ms"]
        .as_i64()
        .unwrap()
}

fn write_native_lease(state_dir: &Path, plugin_writer: &Path) -> PathBuf {
    let mut lease: Value =
        serde_json::from_str(&fs::read_to_string(plugin_writer).unwrap()).unwrap();
    lease["owner"] = json!("native");
    lease["pid"] = json!(std::process::id());
    lease["token"] = json!("native-successor");
    lease["heartbeat_ms"] = json!(SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64);
    let path = state_dir.join("native-live");
    fs::write(&path, serde_json::to_vec(&lease).unwrap()).unwrap();
    path
}

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn terminate(mut self) -> Output {
        let child = self.0.take().unwrap();
        let pid = rustix::process::Pid::from_raw(child.id() as i32).unwrap();
        rustix::process::kill_process(pid, rustix::process::Signal::TERM).unwrap();
        child.wait_with_output().unwrap()
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[test]
fn continuous_watch_holds_writer_pumps_events_resyncs_gaps_and_cleans_up() {
    let temp = tempfile::tempdir().unwrap();
    let socket_path = temp.path().join("herdr.sock");
    let socket = FakeHerdr::start(&socket_path, snapshot());
    let herdr_log = temp.path().join("herdr.log");
    let cmux_log = temp.path().join("cmux.log");
    write_executable(
        &temp.path().join("herdr"),
        r#"#!/bin/sh
printf '%s\n' "$*" >> "$FAKE_HERDR_LOG"
case "$*" in
  "status") printf '%s\n' '{"status":"ok"}' ;;
  *) printf 'unexpected command: %s\n' "$*" >&2; exit 9 ;;
esac
"#,
    );
    install_fake_cmux(temp.path());
    let inherited_path = std::env::var("PATH").unwrap_or_default();
    let mut command = Command::new(env!("CARGO_BIN_EXE_cmux-herdr"));
    command
        .args(["watch", "--interval", "0.5", "--workspace", "workspace:1"])
        .env(
            "PATH",
            format!("{}:{inherited_path}", temp.path().display()),
        )
        .env("HOME", temp.path())
        .env("XDG_STATE_HOME", temp.path().join("state"))
        .env("HERDR_ENV", "1")
        .env("HERDR_SOCKET_PATH", &socket_path)
        .env("HERDR_WORKSPACE_ID", "w1")
        .env("CMUX_SURFACE_ID", "surface-cli")
        .env("FAKE_HERDR_LOG", &herdr_log)
        .env("FAKE_CMUX_LOG", &cmux_log)
        .env("FAKE_CMUX_STATE", temp.path().join("cmux.json"))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let child = ChildGuard(Some(command.spawn().unwrap()));
    let state_dir = temp.path().join("state/cmux-herdr");

    assert!(
        wait_until(Duration::from_secs(3), || {
            find_state_file(&state_dir, "writer-surface-cli").is_some()
                && find_state_file(&state_dir, "restore-").is_some()
                && socket.requests("pane.read").len() >= 2
        }),
        "watch never acquired the writer, persisted restore state, and pumped pane output"
    );
    assert_eq!(
        socket.requests("events.subscribe").len(),
        1,
        "watch should retain its initial events.subscribe stream"
    );

    let writer = find_state_file(&state_dir, "writer-surface-cli").unwrap();
    let first_heartbeat = heartbeat(&writer);
    assert!(
        wait_until(Duration::from_secs(2), || heartbeat(&writer)
            > first_heartbeat),
        "writer heartbeat did not advance"
    );

    let snapshots_before_gap = socket.requests("session.snapshot").len();
    socket.disconnect();
    assert!(
        wait_until(Duration::from_secs(3), || {
            socket.requests("events.subscribe").len() >= 2
                && socket.requests("session.snapshot").len() >= snapshots_before_gap + 2
        }),
        "a lost event stream did not reconnect and resync live + projected topology"
    );

    let native_lease = write_native_lease(&state_dir, &writer);
    assert!(
        wait_until(Duration::from_secs(2), || {
            find_state_file(&state_dir, "writer-").is_none()
                && find_state_file(&state_dir, "plugin-live").is_none()
        }),
        "watch did not release plugin ownership after native takeover"
    );
    let reads_after_yield = socket.requests("pane.read").len();
    thread::sleep(Duration::from_millis(650));
    assert_eq!(
        socket.requests("pane.read").len(),
        reads_after_yield,
        "yielded plugin kept pumping the detached host"
    );
    fs::remove_file(native_lease).unwrap();
    assert!(
        wait_until(Duration::from_secs(3), || {
            find_state_file(&state_dir, "writer-surface-cli").is_some()
                && socket.requests("pane.read").len() > reads_after_yield
        }),
        "watch did not resume plugin ownership after native lease removal"
    );

    let resumed_writer = find_state_file(&state_dir, "writer-surface-cli").unwrap();
    let native_lease = write_native_lease(&state_dir, &resumed_writer);
    assert!(
        wait_until(Duration::from_secs(2), || {
            find_state_file(&state_dir, "writer-").is_none()
                && find_state_file(&state_dir, "plugin-live").is_none()
        }),
        "watch did not finish yielding before shutdown"
    );
    let restore = find_state_file(&state_dir, "restore-").unwrap();
    let successor_restore = br#"{"mode":"reattach","writer_owner":"native","writer_token":"native-successor","session_ids":["successor"]}"#;
    fs::write(&restore, successor_restore).unwrap();

    let output = child.terminate();
    assert!(
        output.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    fs::remove_file(native_lease).unwrap();
    assert!(find_state_file(&state_dir, "writer-").is_none());
    assert!(find_state_file(&state_dir, "plugin-live").is_none());
    assert_eq!(fs::read(restore).unwrap(), successor_restore);
    let herdr_calls = fs::read_to_string(herdr_log).unwrap_or_default();
    assert!(
        !herdr_calls.contains("server stop") && !herdr_calls.contains("server.stop"),
        "watch shutdown must leave Herdr running: {herdr_calls}"
    );
}

#[test]
fn continuous_dry_run_reads_events_without_writing_state_or_cmux() {
    let temp = tempfile::tempdir().unwrap();
    let socket_path = temp.path().join("herdr.sock");
    let socket = FakeHerdr::start(&socket_path, snapshot());
    write_executable(
        &temp.path().join("herdr"),
        "#!/bin/sh\nprintf '%s\\n' '{\"status\":\"ok\"}'\n",
    );
    let cmux_log = temp.path().join("cmux.log");
    install_fake_cmux(temp.path());
    let state_dir = temp.path().join("state/cmux-herdr");
    fs::create_dir_all(&state_dir).unwrap();
    let foreign_restore = state_dir.join("restore-foreign.json");
    fs::write(&foreign_restore, b"foreign restore").unwrap();
    let child = ChildGuard(Some(
        Command::new(env!("CARGO_BIN_EXE_cmux-herdr"))
            .args([
                "watch",
                "--dry-run",
                "--interval",
                "0.5",
                "--workspace",
                "workspace:1",
            ])
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    temp.path().display(),
                    std::env::var("PATH").unwrap_or_default()
                ),
            )
            .env("HOME", temp.path())
            .env("XDG_STATE_HOME", temp.path().join("state"))
            .env("CMUX_HERDR_NATIVE_STATE_DIR", temp.path().join("native"))
            .env("HERDR_SOCKET_PATH", &socket_path)
            .env("HERDR_WORKSPACE_ID", "w1")
            .env("CMUX_SURFACE_ID", "surface-cli")
            .env("HERDR_ENV", "1")
            .env_remove("CMUX_HERDR_NATIVE_LIVE")
            .env_remove("CMUX_HERDR_FORCE_PLUGIN")
            .env("FAKE_CMUX_LOG", &cmux_log)
            .env("FAKE_CMUX_STATE", temp.path().join("cmux.json"))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    ));
    assert!(wait_until(Duration::from_secs(3), || socket
        .requests("session.snapshot")
        .len()
        >= 2
        && !socket.requests("events.subscribe").is_empty()));
    let output = child.terminate();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(fs::read(&foreign_restore).unwrap(), b"foreign restore");
    assert_eq!(fs::read_dir(&state_dir).unwrap().count(), 1);
    assert!(!temp.path().join("native").exists());
    let calls = fs::read_to_string(cmux_log).unwrap_or_default();
    assert!(
        calls
            .lines()
            .all(|line| matches!(line.split_whitespace().next(), Some("tree" | "identify"))),
        "{calls}"
    );
}
