//! Viewers after a quit of cmux, two writers and a sleeping computer: the real
//! binary, a strict fake cmux 0.65.2, a strict fake Herdr and real shells on real
//! terminals.

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustix::fs::{flock, FlockOperation};
use rustix::process::{kill_process, Pid, Signal};
use serde_json::{json, Value};

mod strict_fakes;
use strict_fakes::{
    install_fake_cmux, install_fake_herdr, kill_whole_tree, open_terminal, spawn_in_terminal,
    wait_until, write_executable, FakeHerdr,
};

/// Below the 15 s periodic resync of `watch`.
const SOON: Duration = Duration::from_secs(8);
const LATE: Duration = Duration::from_secs(60);
const PROMPT: &str = "bash-5.2$ ";
/// The fake cmux names every workspace and tab like this before its first restart.
const WORKSPACE_UUID: &str = "10000000-0000-4000-8000-000000000001";

/// A shell that cmux started in a tab, with the person at its keyboard.
struct Shell {
    child: Child,
    keyboard: File,
    /// What it wrote. It is read all the time, as cmux does: on macOS a shell
    /// otherwise stops before its prompt and before its end.
    seen: Arc<Mutex<Vec<u8>>>,
    _terminal: File,
}

impl Shell {
    fn start() -> Self {
        let (keyboard, terminal) = open_terminal();
        let mut command = Command::new("bash");
        command
            .args(["--norc", "--noprofile", "-i"])
            .env("TERM", "xterm-256color")
            .env("PS1", PROMPT);
        let child = spawn_in_terminal(&mut command, &terminal);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (mut screen, text) = (keyboard.try_clone().unwrap(), Arc::clone(&seen));
        std::thread::spawn(move || {
            let mut chunk = [0; 1024];
            while let Ok(size @ 1..) = screen.read(&mut chunk) {
                text.lock().unwrap().extend_from_slice(&chunk[..size]);
            }
        });
        let shell = Self {
            child,
            keyboard,
            seen,
            _terminal: terminal,
        };
        shell.wait_for(PROMPT);
        shell
    }

    fn wait_for(&self, text: &str) {
        let read = || String::from_utf8_lossy(&self.seen.lock().unwrap()).into_owned();
        assert!(wait_until(LATE, || read().contains(text)), "{}", read());
        // The line editor takes the terminal over right after it wrote the prompt.
        std::thread::sleep(Duration::from_millis(200));
    }

    /// Type a command that says when it runs.
    fn run(&mut self, command: &str) {
        write!(self.keyboard, "echo be''gun; {command}\r").unwrap();
        self.wait_for("begun");
    }
}

impl Drop for Shell {
    fn drop(&mut self) {
        kill_whole_tree(&mut self.child);
    }
}

struct Run {
    temp: tempfile::TempDir,
    herdr: FakeHerdr,
    /// Held while the run lives: at most a few runs share the host. Every run
    /// spawns real shells on real terminals and a Python process per cmux
    /// call; all tests of this file at once starve even `ps` beyond its 10 s
    /// timeout, and every scan then proves nothing.
    _slot: RunSlot,
}

/// One place in the bounded set of runs on this host. Hands the place back
/// when it drops, so a waiting test can start.
struct RunSlot;

impl Drop for RunSlot {
    fn drop(&mut self) {
        let (in_flight, free) = run_gate();
        *in_flight.lock().unwrap() -= 1;
        free.notify_one();
    }
}

use std::sync::{Condvar, Mutex as StdMutex, OnceLock};

/// How many runs share the host at most. One run is real shells on real
/// terminals plus a Python process per cmux call; dozens of them at once are
/// a fork storm that stalls even `ps` beyond its 10 s timeout, and then every
/// scan proves nothing. Overridable for a fast or a loaded host.
fn runs_at_once() -> usize {
    std::env::var("CMUX_HERDR_TEST_RUNS_AT_ONCE")
        .ok()
        .and_then(|raw| raw.parse().ok())
        .unwrap_or(4)
}

fn run_gate() -> &'static (StdMutex<usize>, Condvar) {
    static GATE: OnceLock<(StdMutex<usize>, Condvar)> = OnceLock::new();
    GATE.get_or_init(|| (StdMutex::new(0), Condvar::new()))
}

fn take_slot() -> RunSlot {
    let (in_flight, free) = run_gate();
    let mut in_flight = in_flight.lock().unwrap();
    while *in_flight >= runs_at_once() {
        in_flight = free.wait(in_flight).unwrap();
    }
    *in_flight += 1;
    RunSlot
}

impl Run {
    fn start(panes: &[&str]) -> Self {
        let slot = take_slot();
        let temp = tempfile::tempdir().unwrap();
        let herdr = FakeHerdr::start(&temp.path().join("herdr.sock"), snapshot(panes));
        write_executable(
            &temp.path().join("herdr"),
            "#!/bin/sh\necho \"unexpected herdr command: $*\" >&2\nexit 9\n",
        );
        install_fake_cmux(temp.path());
        Self {
            temp,
            herdr,
            _slot: slot,
        }
    }

    /// The plugin as it runs in the cmux surface with this id.
    fn plugin(&self, host: &str) -> Command {
        let root = self.temp.path();
        let mut command = Command::new(env!("CARGO_BIN_EXE_cmux-herdr"));
        let path = std::env::var("PATH").unwrap_or_default();
        command
            .env("PATH", format!("{}:{path}", root.display()))
            .env("HOME", root)
            .env("USER", "me")
            .env("XDG_STATE_HOME", root.join("state"))
            .env("CMUX_HERDR_NATIVE_STATE_DIR", root.join("native"))
            .env("HERDR_ENV", "1")
            .env("HERDR_SOCKET_PATH", root.join("herdr.sock"))
            .env("CMUX_SURFACE_ID", host)
            .env("FAKE_CMUX_LOG", self.log_of(host))
            .env("FAKE_CMUX_STATE", root.join("cmux.json"));
        command
    }

    fn log_of(&self, host: &str) -> std::path::PathBuf {
        self.temp.path().join(format!("cmux-{host}.log"))
    }

    fn mirror(&self, flags: &[&str]) -> Value {
        let mut command = self.plugin("host");
        read_report(command.args(["mirror", "--all", "--json"]).args(flags))
    }

    fn cmux(&self) -> Value {
        fs::read(self.temp.path().join("cmux.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or(Value::Null)
    }

    fn change_cmux(&self, change: impl FnOnce(&mut Value)) {
        let path = self.temp.path().join("cmux.json");
        // A command of a running `watch` must not write back what it read before.
        let lock = File::create(path.with_extension("json.lock")).unwrap();
        flock(&lock, FlockOperation::LockExclusive).unwrap();
        let mut cmux = self.cmux();
        change(&mut cmux);
        fs::write(path.with_extension("test"), cmux.to_string()).unwrap();
        fs::rename(path.with_extension("test"), path).unwrap();
    }

    /// Write the state of a cmux that nobody has asked anything yet.
    fn change_cmux_before_its_first_call(&self, state: Value) {
        fs::write(self.temp.path().join("cmux.json"), state.to_string()).unwrap();
    }

    /// Quit cmux and open it again with its session.
    fn restart_cmux(&self) {
        let status = Command::new(self.temp.path().join("cmux"))
            .arg("fake-restart")
            .env("FAKE_CMUX_LOG", "/dev/null")
            .env("FAKE_CMUX_STATE", self.temp.path().join("cmux.json"))
            .status();
        assert!(status.unwrap().success());
    }

    fn rows(&self) -> Vec<Value> {
        let listing = Command::new(self.temp.path().join("cmux"))
            .args(["list-panels", "--id-format", "both"])
            .env("FAKE_CMUX_LOG", "/dev/null")
            .env("FAKE_CMUX_NEVER_LATE", "1")
            .env("FAKE_CMUX_STATE", self.temp.path().join("cmux.json"))
            .output()
            .unwrap();
        let listing: Value = serde_json::from_slice(&listing.stdout).unwrap();
        listing["surfaces"].as_array().unwrap().clone()
    }

    /// The UUID of every cmux tab with the program that cmux started there.
    fn tabs(&self) -> BTreeMap<String, String> {
        let rows = self.rows().into_iter();
        rows.map(|row| {
            let command = row["tmux_start_command"].as_str().unwrap_or_default();
            let pane = command.split('\'').rev().nth(1).unwrap_or(command);
            (row["id"].as_str().unwrap().into(), pane.into())
        })
        .collect()
    }

    /// The tabs that show a Herdr pane.
    fn viewers(&self) -> BTreeMap<String, String> {
        let mut tabs = self.tabs();
        tabs.retain(|_, pane| pane.starts_with('p'));
        tabs
    }

    fn pills(&self) -> Vec<String> {
        let cmux = self.cmux();
        let status = cmux["status"].as_object();
        status
            .into_iter()
            .flat_map(|pills| pills.keys().cloned())
            .collect()
    }

    fn shown(&self) -> Vec<String> {
        let mut panes: Vec<String> = self.viewers().into_values().collect();
        panes.sort();
        panes
    }

    /// Let this shell be what runs in the tab with this UUID.
    fn put_shell(&self, uuid: &str, shell: &Shell) {
        self.change_cmux(|cmux| {
            let found = cmux["uuids"].as_object().unwrap().iter();
            let surface = found.clone().find(|(_, id)| *id == uuid).unwrap().0.clone();
            cmux["surfaces"][surface.as_str()]["shell"] = json!(shell.child.id());
            // As the real cmux does after its shell integration answers: the
            // terminal of the tab, for `debug.terminals`.
            cmux["surfaces"][surface.as_str()]["tty"] = json!(tty_of(shell.child.id()));
        });
    }

    /// Restart cmux with an idle shell in every tab that had a viewer.
    fn restart_cmux_with_shells(&self) -> BTreeMap<String, Shell> {
        let viewers = self.viewers();
        self.restart_cmux();
        let shells = viewers.keys().map(|uuid| {
            let shell = Shell::start();
            self.put_shell(uuid, &shell);
            (uuid.clone(), shell)
        });
        shells.collect()
    }

    fn calls(&self, host: &str) -> Vec<String> {
        let log = fs::read_to_string(self.log_of(host)).unwrap_or_default();
        log.lines().map(str::to_string).collect()
    }

    fn count_calls(&self, host: &str, commands: &[&str]) -> usize {
        let calls = self.calls(host);
        let names = calls
            .iter()
            .filter(|call| !call.ends_with("--help"))
            .map(|call| call.split(' ').next().unwrap());
        names.filter(|name| commands.contains(name)).count()
    }

    /// The files with viewers, parsed.
    fn records(&self) -> Vec<(std::path::PathBuf, Value)> {
        let files = fs::read_dir(self.temp.path().join("state/cmux-herdr"));
        let paths = files.into_iter().flatten().map(|file| file.unwrap().path());
        let records = paths.filter_map(|path| {
            let record: Value = serde_json::from_slice(&fs::read(&path).ok()?).ok()?;
            record["mirrors"].is_object().then_some((path, record))
        });
        records.collect()
    }

    /// A person ends the viewer in this tab and stays in its shell, while cmux runs on.
    fn empty_tab(&self, uuid: &str) -> Shell {
        self.change_cmux(|cmux| {
            for surface in cmux["surfaces"].as_object_mut().unwrap().values_mut() {
                let command = surface["command"].as_str().unwrap_or_default();
                if command.contains("attach-pane") {
                    surface["command"] = Value::Null;
                }
            }
        });
        let shell = Shell::start();
        self.name_tabs();
        self.put_shell(uuid, &shell);
        shell
    }

    /// Note the UUID of every tab, as after a restart, so that `put_shell` finds them.
    fn name_tabs(&self) {
        let rows = self.rows();
        self.change_cmux(|cmux| {
            for row in &rows {
                cmux["uuids"][row["ref"].as_str().unwrap()] = row["id"].clone();
            }
        });
    }

    /// What a person sees in this tab.
    fn put_text(&self, uuid: &str, text: &str) {
        self.change_cmux(|cmux| {
            let found = cmux["uuids"].as_object().unwrap().iter();
            let surface = found.clone().find(|(_, id)| *id == uuid).unwrap().0.clone();
            cmux["surfaces"][surface]["screen"] = json!(text);
        });
    }

    /// Run the plugin in this cmux tab. The run may fail.
    fn try_plugin(&self, host: &str, arguments: &[&str]) -> Output {
        self.plugin(host).args(arguments).output().unwrap()
    }

    fn change_entries(&self, change: impl Fn(&mut Value)) {
        for (path, mut record) in self.records() {
            let entries = record["mirrors"].as_object_mut().unwrap();
            entries.values_mut().for_each(&change);
            fs::write(path, record.to_string()).unwrap();
        }
    }

    /// True when the plugin has noted the UUID of so many viewers.
    fn has_noted(&self, count: usize) -> bool {
        let records = self.records();
        let entries = records
            .iter()
            .flat_map(|(_, record)| record["mirrors"].as_object().unwrap().values());
        entries
            .filter(|entry| entry["cmux_boot_id"].is_string())
            .count()
            == count
    }

    /// A watch with production-like lease headroom. A turn of it may look at
    /// many shells on a loaded host, and `renew` only writes once a third of
    /// the lease is gone: a lease of a few seconds ends while an honest scan
    /// is still on its way. Tests about the lease itself pin their own value
    /// with `watch_with_lease`.
    fn watch(&self, host: &str, options: &[&str]) -> Watch {
        self.watch_with_lease(host, options, 30_000)
    }

    fn watch_with_lease(&self, host: &str, options: &[&str], lease_ms: u32) -> Watch {
        let log = self.temp.path().join(format!("watch-{host}.log"));
        let child = self
            .plugin(host)
            .args(["watch", "--interval", "0.5"])
            .args(options)
            .env("CMUX_HERDR_LEASE_TTL_MS", lease_ms.to_string())
            .stdout(Stdio::null())
            .stderr(File::create(&log).unwrap())
            .spawn()
            .unwrap();
        Watch { child, log }
    }

    fn doctor(&self) -> Value {
        let output = self.plugin("host").args(["doctor", "--json"]).output();
        let text = String::from_utf8_lossy(&output.unwrap().stdout).into_owned();
        let report: Value = serde_json::from_str(&text[text.find("{\n").unwrap()..]).unwrap();
        let mut checks = report["checks"].as_array().unwrap().iter();
        checks
            .find(|check| check["name"] == "event_stream")
            .unwrap()
            .clone()
    }
}

struct Watch {
    child: Child,
    log: std::path::PathBuf,
}

impl Watch {
    fn signal(&self, signal: Signal) {
        kill_process(Pid::from_child(&self.child), signal).unwrap();
    }

    fn log(&self) -> String {
        fs::read_to_string(&self.log).unwrap_or_default()
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        kill_whole_tree(&mut self.child);
    }
}

/// The terminal a process is at, as `ps` and cmux name it: `pts/4`, not `/dev/pts/4`.
fn tty_of(pid: u32) -> String {
    let output = Command::new("ps")
        .args(["-o", "tty=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn read_report(command: &mut Command) -> Value {
    let output = command.output().unwrap();
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(output.status.success(), "{}", describe(&output));
    let start = text.find("\n{").map(|at| at + 1);
    serde_json::from_str(&text[start.unwrap_or(0)..]).unwrap_or_else(|_| panic!("{text}"))
}

fn describe(output: &Output) -> String {
    format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn snapshot(panes: &[&str]) -> Value {
    let panes: Vec<Value> = panes
        .iter()
        .enumerate()
        .map(|(index, pane_id)| {
            json!({"pane_id": pane_id, "tab_id": "w1:t1", "workspace_id": "w1",
                "focused": index == 0, "agent_status": "unknown"})
        })
        .collect();
    json!({
        "version": "0.9.5", "protocol": 22,
        "workspaces": [{"workspace_id": "w1", "number": 1, "label": "work", "focused": true, "tab_count": 1}],
        "tabs": [{"tab_id": "w1:t1", "workspace_id": "w1", "number": 1, "label": "main", "pane_count": panes.len()}],
        "panes": panes,
        "layouts": []
    })
}

fn with_agent(mut snapshot: Value) -> Value {
    snapshot["panes"][0]["agent"] = json!("codex");
    snapshot["panes"][0]["agent_status"] = json!("working");
    snapshot
}

const CREATE: [&str; 2] = ["new-surface", "new-split"];

#[test]
fn viewers_return_to_their_own_tabs_after_a_cmux_restart() {
    let run = Run::start(&["p1", "p2", "p3"]);
    run.mirror(&["--prune"]);
    let before = run.tabs();
    assert_eq!(run.shown(), ["p1", "p2", "p3"]);
    let created = run.count_calls("host", &CREATE);

    let _shells = run.restart_cmux_with_shells();
    assert!(run.viewers().is_empty(), "a restart ends every viewer");
    let focused = run.cmux()["focused"].clone();
    let report = run.mirror(&["--prune"]);
    assert_eq!(run.tabs(), before, "{report}");
    assert_eq!(report["plan"]["restored"], json!(["p1", "p2", "p3"]));
    assert_eq!(run.count_calls("host", &CREATE), created);
    assert_eq!(run.cmux()["focused"], focused, "the focus moved");

    let respawned = run.count_calls("host", &["respawn-pane"]);
    let again = run.mirror(&["--prune"]);
    assert_eq!(again["plan"]["restored"], Value::Null);
    assert_eq!(run.count_calls("host", &["respawn-pane"]), respawned);
    assert_eq!(run.tabs(), before);
}

#[test]
fn a_program_of_a_person_is_never_replaced() {
    let panes = ["p1", "p2", "p3", "p4", "p5", "p6"];
    let run = Run::start(&panes);
    run.mirror(&[]);
    let mut shells = run.restart_cmux_with_shells();
    let programs = [
        "sleep 600",
        "sleep 600 &",
        // It puts the terminal in the same mode as a prompt.
        "stty -icanon; sleep 600",
        "while :; do read -t 1; done",
        // Nobody waits for it, and the prompt is back.
        "(sleep 600 &)",
    ];
    for (shell, program) in shells.values_mut().zip(programs) {
        shell.run(program);
    }
    std::thread::sleep(Duration::from_millis(300));
    let report = run.mirror(&[]);
    assert_eq!(run.viewers().len(), 1, "{report}");
    assert_eq!(report["plan"]["restored"].as_array().unwrap().len(), 1);
    let left = report["plan"]["left"].as_array().unwrap();
    assert_eq!(left.len(), 5, "{report}");
    assert_eq!(
        run.tabs().len(),
        7,
        "nothing may be added for them: {report}"
    );
    let last = shells.keys().last().unwrap();
    assert!(run.viewers().contains_key(last), "{report}");
    for shell in shells.values_mut().take(5) {
        assert!(shell.child.try_wait().unwrap().is_none());
    }
}

#[test]
fn without_proof_a_tab_stays_as_it_is() {
    // cmux cannot say what runs there, or whose terminal it is.
    for failing in ["debug.terminals", "agent.resolve_delivery_target"] {
        let run = Run::start(&["p1"]);
        run.mirror(&[]);
        let _shells = run.restart_cmux_with_shells();
        run.change_cmux(|cmux| cmux["fail"] = json!([failing]));
        let report = run.mirror(&[]);
        assert_eq!(report["plan"]["left"][0]["pane_id"], "p1", "{report}");
        assert_eq!((run.viewers().len(), run.tabs().len()), (0, 2), "{report}");
        run.change_cmux(|cmux| cmux["fail"] = json!([]));
        run.mirror(&[]);
        assert_eq!(run.shown(), ["p1"]);
    }
    // The shell of another tab is no proof for this one.
    let run = Run::start(&["p1"]);
    run.mirror(&[]);
    run.restart_cmux();
    let shell = Shell::start();
    run.put_shell("30000000-0000-4000-8000-000000000001", &shell);
    let report = run.mirror(&[]);
    assert_eq!(report["plan"]["left"][0]["pane_id"], "p1", "{report}");
    assert!(run.viewers().is_empty());
}

#[test]
fn a_tab_that_a_person_emptied_stays_empty() {
    let run = Run::start(&["p1"]);
    run.mirror(&[]);
    let uuid = run.viewers().into_keys().next().unwrap();
    // The same cmux still runs, so this plain shell is somebody's choice.
    let _shell = run.empty_tab(&uuid);
    run.mirror(&[]);
    assert!(run.viewers().is_empty());
    assert_eq!(run.tabs().len(), 2);
    // Without an answer about the start of cmux it stays too.
    run.change_cmux(|cmux| cmux["fail_times"] = json!({"events": 2}));
    let report = run.mirror(&[]);
    assert!(run.viewers().is_empty(), "{report}");
    assert_eq!(run.tabs().len(), 2);
}

#[test]
fn a_viewer_that_was_noted_without_the_start_of_cmux_is_not_replaced_later() {
    let run = Run::start(&["p1"]);
    run.change_cmux_before_its_first_call(json!({"fail_times": {"events": 2}}));
    run.mirror(&[]);
    assert!(!run.has_noted(1), "{:?}", run.records());
    let uuid = run.viewers().into_keys().next().unwrap();
    let mut shells = Vec::new();
    // The next run asks again. Before that nothing tells a restart from a person.
    for asks_again in [false, true] {
        if asks_again {
            let output = run.try_plugin("host", &["restore"]);
            assert_eq!(run.shown(), ["p1"], "{}", describe(&output));
            run.mirror(&[]);
            assert!(run.has_noted(1), "{:?}", run.records());
        }
        shells.push(run.empty_tab(&uuid));
        let report = run.mirror(&[]);
        assert!(run.viewers().is_empty(), "{report}");
        assert_eq!(report["plan"]["left"][0]["pane_id"], "p1", "{report}");
    }
}

#[test]
fn tabs_that_nobody_looked_at_get_their_viewer_too() {
    let run = Run::start(&["p1", "p2"]);
    run.mirror(&[]);
    let before = run.tabs();
    // cmux starts no process in a workspace before somebody opens it.
    run.change_cmux(|cmux| cmux["shown"] = json!(false));
    run.restart_cmux();
    run.mirror(&[]);
    assert_eq!(run.tabs(), before);
    assert_eq!(run.cmux()["shown"], false, "the person was pulled away");
}

#[test]
fn a_tab_that_is_gone_is_created_once() {
    let run = Run::start(&["p1", "p2"]);
    run.mirror(&[]);
    let before = run.viewers();
    let _shells = run.restart_cmux_with_shells();
    run.change_cmux(|cmux| {
        // p2 did not come back with the session.
        let gone = before.iter().find(|(_, pane)| *pane == "p2").unwrap().0;
        let uuids = cmux["uuids"].as_object().unwrap().clone();
        let surface = uuids.iter().find(|(_, id)| *id == gone).unwrap().0;
        cmux["surfaces"].as_object_mut().unwrap().remove(surface);
        let panes = cmux["panes"].as_object_mut().unwrap();
        let (pane, _) = panes
            .iter()
            .find(|(_, pane)| pane["selected"] == json!(surface))
            .unwrap();
        let pane = pane.clone();
        panes.remove(&pane);
        let left = panes.keys().next().unwrap().clone();
        cmux["focused"] = cmux["panes"][&left]["selected"].clone();
        cmux["tree"] = json!(left);
    });
    for _ in 0..2 {
        let report = run.mirror(&[]);
        assert_eq!(run.shown(), ["p1", "p2"], "{report}");
        assert_eq!(run.tabs().len(), 3);
    }
}

#[test]
fn a_record_without_uuids_claims_no_foreign_tab() {
    let forget = |entry: &mut Value| {
        let entry = entry.as_object_mut().unwrap();
        entry.remove("cmux_surface_uuid");
        entry.remove("cmux_boot_id");
        entry.remove("herdr_socket");
    };
    let run = Run::start(&["p1", "p2"]);
    run.mirror(&[]);
    let before = run.tabs();
    // Version 0.8.0 wrote it, and cmux still runs: the UUIDs are filled in.
    run.change_entries(forget);
    run.mirror(&[]);
    assert_eq!(run.tabs(), before);
    let shells = run.restart_cmux_with_shells();
    run.mirror(&[]);
    assert_eq!(run.tabs(), before);
    drop(shells);

    // cmux restarted before the new version ran. The old refs name other tabs now.
    run.change_entries(forget);
    let _shells = run.restart_cmux_with_shells();
    for _ in 0..2 {
        run.mirror(&["--prune"]);
        assert_eq!(run.shown(), ["p1", "p2"]);
        assert_eq!(run.tabs().len(), 5);
        assert!(before.keys().all(|uuid| run.tabs()[uuid].is_empty()));
    }
}

#[test]
fn a_viewer_without_a_record_is_taken_over() {
    let run = Run::start(&["p1", "p2"]);
    run.mirror(&[]);
    let before = run.tabs();
    let mut other = run.plugin("other");
    let report = read_report(other.args(["mirror", "--all", "--json"]));
    assert_eq!(run.tabs(), before, "{report}");
    fs::remove_dir_all(run.temp.path().join("state")).unwrap();
    let report = run.mirror(&[]);
    assert_eq!(run.tabs(), before, "{report}");
}

#[test]
fn mirrors_at_the_same_time_create_no_second_viewer() {
    let run = Run::start(&["p1", "p2", "p3"]);
    let hosts = ["a", "b", "c", "d"];
    let children: Vec<Child> = hosts
        .iter()
        .map(|host| {
            let mut command = run.plugin(host);
            command.args(["mirror", "--all"]).stdout(Stdio::piped());
            command.stderr(Stdio::piped()).spawn().unwrap()
        })
        .collect();
    for child in children {
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{}", describe(&output));
    }
    assert_eq!(run.shown(), ["p1", "p2", "p3"]);
}

#[test]
fn restore_brings_back_what_was_there_and_nothing_else() {
    let run = Run::start(&["p1", "p2"]);
    run.mirror(&[]);
    let before = run.tabs();
    let _shells = run.restart_cmux_with_shells();
    // p2 closed and p3 is new. Neither is a matter for `restore`.
    run.herdr.set_snapshot(snapshot(&["p1", "p3"]));
    for _ in 0..2 {
        let output = run.plugin("host").arg("restore").output().unwrap();
        assert!(output.status.success(), "{}", describe(&output));
        assert_eq!(run.shown(), ["p1"], "{}", describe(&output));
        assert!(run.tabs().keys().eq(before.keys()));
    }
}

#[test]
fn watch_waits_for_a_closed_cmux_and_goes_on_when_it_returns() {
    let run = Run::start(&["p1", "p2"]);
    let watch = run.watch("host", &["--workspace", "workspace:1"]);
    assert!(wait_until(SOON, || run.has_noted(2)), "{}", watch.log());
    let before = run.tabs();
    let resync = |pane: &str| {
        let pane = json!({"pane_id": pane, "tab_id": "w1:t1", "workspace_id": "w1"});
        run.herdr.publish("pane.created", json!({ "pane": pane }));
    };

    run.change_cmux(|cmux| cmux["down"] = json!(true));
    run.herdr.set_snapshot(snapshot(&["p1", "p2", "p3"]));
    resync("p3");
    let is_waiting = || watch.log().contains("cmux does not answer");
    assert!(wait_until(SOON, is_waiting), "{}", watch.log());
    let (lines, calls) = (watch.log().lines().count(), run.calls("host").len());
    std::thread::sleep(Duration::from_secs(6));
    assert_eq!(watch.log().lines().count(), lines, "{}", watch.log());
    let asked = run.calls("host").len() - calls;
    assert!(asked <= 8, "{asked} calls to a closed cmux in 6 s");
    assert_eq!(run.doctor()["mode"], "cmux_away", "{}", run.doctor());

    // It comes back with other refs for the same tabs.
    run.change_cmux(|cmux| cmux["down"] = json!(false));
    let shells = run.restart_cmux_with_shells();
    run.change_cmux(|cmux| cmux["down"] = json!(false));
    let is_back = || run.shown() == ["p1", "p2", "p3"];
    assert!(wait_until(LATE, is_back), "{}{}", run.cmux(), watch.log());
    let after = run.tabs();
    assert!(before.iter().all(|(uuid, pane)| after[uuid] == *pane));
    assert_eq!(after.len(), 4);
    assert_eq!(run.count_calls("host", &["close-surface"]), 0);
    assert!(wait_until(SOON, || run.doctor()["mode"] == "stream"));
    drop(shells);
}

#[test]
fn a_watch_that_starts_before_cmux_waits_for_it() {
    let run = Run::start(&["p1"]);
    run.herdr.set_snapshot(with_agent(snapshot(&["p1"])));
    run.change_cmux(|cmux| cmux["down"] = json!(true));
    let watches = [
        run.watch("host", &[]),
        run.watch("pills", &["--pills-only"]),
    ];
    for watch in &watches {
        let is_waiting = || watch.log().contains("cmux does not answer");
        assert!(wait_until(SOON, is_waiting), "{}", watch.log());
    }
    assert_eq!(run.doctor()["mode"], "cmux_away", "{}", run.doctor());
    std::thread::sleep(Duration::from_secs(3));
    for watch in &watches {
        assert_eq!(watch.log().matches("does not answer").count(), 1);
    }
    run.change_cmux(|cmux| cmux["down"] = json!(false));
    let is_shown = || run.shown() == ["p1"] && run.pills() == ["herdr:p1"];
    assert!(wait_until(SOON, is_shown), "{}", watches[0].log());
    for (host, watch) in ["host", "pills"].iter().zip(&watches) {
        let has_written = || run.count_calls(host, &["set-status"]) > 0;
        assert!(wait_until(SOON, has_written), "{}", watch.log());
    }
}

#[test]
fn sync_writes_the_pills_again_after_a_cmux_restart() {
    let run = Run::start(&["p1"]);
    run.herdr.set_snapshot(with_agent(snapshot(&["p1"])));
    let sync = || {
        let output = run.plugin("host").arg("sync").output().unwrap();
        assert!(output.status.success(), "{}", describe(&output));
        assert_eq!(run.pills(), ["herdr:p1"], "{}", describe(&output));
        run.count_calls("host", &["set-status"])
    };
    assert_eq!((sync(), sync()), (1, 1), "an unchanged pill is not written");
    // The workspace has another ref now, and cmux forgot the pill.
    run.restart_cmux();
    assert!(run.pills().is_empty());
    assert_eq!((sync(), sync()), (2, 2));
}

#[test]
fn watch_notices_a_cmux_restart_by_itself() {
    let run = Run::start(&["p1", "p2"]);
    let watch = run.watch("host", &["--workspace", "workspace:1"]);
    assert!(wait_until(SOON, || run.has_noted(2)), "{}", watch.log());
    let before = run.tabs();
    // The shell still reads its startup file, so the first look finds it busy.
    let mut shells = run.restart_cmux_with_shells();
    shells.values_mut().next().unwrap().run("sleep 20");
    assert!(
        wait_until(Duration::from_secs(45), || run.tabs() == before),
        "{}{}",
        run.cmux(),
        watch.log()
    );
}

#[test]
fn a_pause_of_the_process_leads_to_one_full_resync() {
    let run = Run::start(&["p1"]);
    let watch = run.watch("host", &[]);
    assert!(wait_until(SOON, || run.shown() == ["p1"]
        && run.herdr.subscriber_count() >= 1));
    // Stop it while it waits for events, not in the middle of its first projection.
    let is_quiet = || {
        let calls = run.calls("host").len();
        std::thread::sleep(Duration::from_secs(1));
        run.calls("host").len() == calls
    };
    assert!(wait_until(SOON, is_quiet));
    // Each turn starts with a ping, does its small work and then waits.
    let turns = run.herdr.requests("ping").len();
    assert!(wait_until(SOON, || run.herdr.requests("ping").len() > turns));
    std::thread::sleep(Duration::from_millis(200));
    watch.signal(Signal::STOP);
    run.herdr.set_snapshot(snapshot(&["p1", "p2"]));
    std::thread::sleep(Duration::from_secs(8));
    let streams = run.herdr.requests("events.subscribe").len();
    watch.signal(Signal::CONT);
    assert!(
        wait_until(SOON, || run.shown() == ["p1", "p2"]),
        "{}",
        watch.log()
    );
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(watch.log().matches("slept").count(), 1, "{}", watch.log());
    assert_eq!(run.herdr.requests("events.subscribe").len(), streams + 1);
}

#[test]
fn a_pause_in_the_middle_of_a_look_at_cmux_is_noticed_too() {
    let run = Run::start(&["p1"]);
    let watch = run.watch("host", &[]);
    assert!(wait_until(SOON, || run.shown() == ["p1"]
        && run.herdr.subscriber_count() >= 1));
    let looks = || {
        let calls = run.calls("host");
        calls.iter().filter(|call| call.contains("tree")).count()
    };
    for panes in [&["p1", "p2"][..], &["p1", "p2", "p3"]] {
        let is_seen = || watch.log().matches("slept").count() == panes.len() - 1;
        // The watch looks for moved dividers, and now waits for the answer of cmux.
        std::thread::sleep(Duration::from_secs(3));
        let (before, limit) = (looks(), Instant::now() + SOON);
        while looks() == before {
            assert!(Instant::now() < limit, "{}", watch.log());
            std::thread::sleep(Duration::from_millis(1));
        }
        watch.signal(Signal::STOP);
        run.herdr.set_snapshot(snapshot(panes));
        std::thread::sleep(Duration::from_secs(8));
        watch.signal(Signal::CONT);
        assert!(wait_until(SOON, || run.shown() == panes), "{}", watch.log());
        std::thread::sleep(Duration::from_secs(3));
        assert!(is_seen(), "{}", watch.log());
    }
}

#[test]
fn of_two_watches_one_writes_and_the_other_takes_over() {
    let run = Run::start(&["p1"]);
    let writes = |host| {
        run.count_calls(
            host,
            &["new-surface", "new-split", "respawn-pane", "close-surface"],
        )
    };
    let add_pane = |panes: &[&str]| {
        run.herdr.set_snapshot(snapshot(panes));
        let pane = json!({"pane_id": panes.last(), "tab_id": "w1:t1", "workspace_id": "w1"});
        run.herdr.publish("pane.created", json!({ "pane": pane }));
    };
    // Both pin the short lease this test is about: the stopped one loses it
    // after 3 s, and the other one takes over inside the wait.
    let first = run.watch_with_lease("a", &[], 3_000);
    assert!(wait_until(SOON, || run.shown() == ["p1"]));
    let second = run.watch_with_lease("b", &[], 3_000);
    let waits = || second.log().contains("another cmux-herdr");
    assert!(wait_until(SOON, waits), "{}", second.log());
    add_pane(&["p1", "p2"]);
    assert!(wait_until(SOON, || run.shown() == ["p1", "p2"]));
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(writes("b"), 0, "{}", second.log());
    assert_eq!(run.doctor()["pid"], first.child.id(), "{}", run.doctor());

    // The first one hangs. Its lease runs out after 3 s.
    first.signal(Signal::STOP);
    add_pane(&["p1", "p2", "p3"]);
    let is_shown = || run.shown() == ["p1", "p2", "p3"];
    // Should it have stopped with the state files in its hand, 5 s more.
    assert!(wait_until(LATE, is_shown), "{}", second.log());
    let (before, by_first) = (run.tabs(), writes("a"));
    first.signal(Signal::CONT);
    add_pane(&["p1", "p2", "p3", "p4"]);
    assert!(wait_until(SOON, || run.shown() == ["p1", "p2", "p3", "p4"]));
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(writes("a"), by_first, "{}", first.log());
    assert_eq!(run.tabs().len(), before.len() + 1);

    // The second one dies without a word.
    drop(second);
    add_pane(&["p1", "p2", "p3", "p4", "p5"]);
    let panes = ["p1", "p2", "p3", "p4", "p5"];
    assert!(wait_until(SOON, || run.shown() == panes), "{}", first.log());
    let tabs: HashSet<String> = run.tabs().into_keys().collect();
    assert_eq!(tabs.len(), 6);
}

#[test]
fn doctor_says_since_when() {
    let mut run = Run::start(&["p1"]);
    let _watch = run.watch("host", &[]);
    assert!(wait_until(SOON, || run.doctor()["mode"] == "stream"));
    let since = run.doctor()["since_ms"].as_i64().unwrap();
    std::thread::sleep(Duration::from_secs(3));
    let stream = run.doctor();
    assert_eq!(stream["since_ms"], since, "a refresh is no new state");
    assert!(stream["detail"].as_str().unwrap().contains("since"));
    run.herdr.stop();
    assert!(wait_until(SOON, || run.doctor()["mode"] == "offline"));
    assert!(run.doctor()["since_ms"].as_i64().unwrap() > since);
}

/// Let cmux time out on this command so many times. One look asks twice.
fn let_time_out(run: &Run, command: &str, times: u32) {
    run.change_cmux(|cmux| cmux["fail_times"] = json!({command: times}));
}

#[test]
fn a_failed_look_at_cmux_creates_no_second_viewer() {
    for command in ["tree", "list-panels"] {
        for times in 1..=4 {
            // The other tab has no record and must find the running viewers.
            for host in ["host", "other"] {
                let run = Run::start(&["p1", "p2"]);
                run.mirror(&[]);
                let before = run.tabs();
                let_time_out(&run, command, times);
                for _ in 0..4 {
                    let output = run.try_plugin(host, &["mirror", "--all", "--prune"]);
                    let told = describe(&output);
                    assert_eq!(run.tabs(), before, "{command} {times} {host}: {told}");
                }
            }
        }
    }
}

/// Bring the only viewer into a tab that the plugin has given up.
fn give_tab_up(run: &Run) -> Shell {
    run.mirror(&[]);
    let mut shells = run.restart_cmux_with_shells();
    let (_, mut shell) = shells.pop_first().unwrap();
    shell.run("sleep 600");
    run.mirror(&[]);
    assert!(run.viewers().is_empty());
    run.change_entries(|entry| {
        assert!(entry["refused"]["watched_ms"].is_i64(), "{entry}");
        entry["refused"]["watched_ms"] = json!(120_000);
    });
    shell.keyboard.write_all(b"\x03").unwrap();
    let is_idle = || shell.seen.lock().unwrap().ends_with(PROMPT.as_bytes());
    assert!(wait_until(LATE, is_idle));
    std::thread::sleep(Duration::from_millis(200));
    shell
}

#[test]
fn a_tab_in_use_is_given_up_and_restore_takes_it_back() {
    let run = Run::start(&["p1"]);
    let _shell = give_tab_up(&run);
    let report = run.mirror(&[]);
    assert!(run.viewers().is_empty(), "{report}");
    let reason = report["plan"]["left"][0]["reason"].as_str().unwrap();
    assert!(reason.contains("cmux-herdr restore"), "{report}");
    let output = run.try_plugin("host", &["restore"]);
    assert_eq!(run.shown(), ["p1"], "{}", describe(&output));
}

#[test]
fn only_looks_at_a_program_count_towards_giving_up() {
    let run = Run::start(&["p1"]);
    run.mirror(&[]);
    let mut shells = run.restart_cmux_with_shells();
    // cmux says nothing about the tab: that is no sign of a person.
    run.change_cmux(|cmux| cmux["fail"] = json!(["debug.terminals"]));
    run.mirror(&[]);
    run.change_entries(|entry| assert!(entry["refused"].is_null(), "{entry}"));
    run.change_cmux(|cmux| cmux["fail"] = json!([]));
    // The computer sleeps for an hour between two looks at the same program.
    let shell = shells.values_mut().next().unwrap();
    shell.run("sleep 600");
    run.mirror(&[]);
    run.change_entries(|entry| {
        let last = entry["refused"]["last_ms"].as_i64().unwrap();
        entry["refused"]["last_ms"] = json!(last - 3_600_000);
    });
    run.mirror(&[]);
    shell.keyboard.write_all(b"\x03").unwrap();
    std::thread::sleep(Duration::from_millis(500));
    let report = run.mirror(&[]);
    assert_eq!(run.shown(), ["p1"], "{report}");
}

/// A computer full of other people's shells — a shared host, a busy builder —
/// must not slow the scan for the one shell of a tab down so much that the
/// restore never lands: the answer to `restore` comes while the person waits.
#[test]
fn restore_is_not_held_up_by_shells_that_belong_to_nobody() {
    // Idle shells at prompts, none of them in a cmux tab. A scan that asks cmux
    // about every one of them never finishes while the person waits.
    let crowd: Vec<Shell> = (0..30).map(|_| Shell::start()).collect();
    let run = Run::start(&["p1"]);
    let _shell = give_tab_up(&run);
    let watch = run.watch("host", &[]);
    let names_tab = || watch.log().contains("the tab of p1");
    assert!(wait_until(SOON, names_tab), "{}", watch.log());
    std::thread::sleep(Duration::from_secs(2));
    assert!(run.viewers().is_empty());

    // Every question to cmux costs what a slow answer costs on a loaded host.
    // Who asks once per foreign shell never comes back inside the wait.
    run.change_cmux(|cmux| cmux["sleep"] = json!({"rpc": 0.4}));

    let before = run.calls("host").len();
    let output = run.try_plugin("host", &["restore"]);
    let told = describe(&output);
    assert!(output.status.success(), "{told}");
    let is_shown = || run.shown() == ["p1"];
    assert!(wait_until(SOON, is_shown), "{told}{}", watch.log());
    let after = run.calls("host").len();
    let rpcs = run
        .calls("host")
        .into_iter()
        .skip(before)
        .take(after - before)
        .filter(|call| call.starts_with("rpc "))
        .count();
    assert!(
        rpcs <= 8,
        "restore asked cmux {rpcs} times; that is a scan over foreign shells"
    );
    drop(crowd);
}

#[test]
fn restore_reaches_the_watch_that_writes() {
    for host in ["host", "other"] {
        let run = Run::start(&["p1"]);
        let _shell = give_tab_up(&run);
        let watch = run.watch("host", &[]);
        let names_tab = || watch.log().contains("the tab of p1");
        assert!(wait_until(SOON, names_tab), "{}", watch.log());
        std::thread::sleep(Duration::from_secs(2));
        assert!(run.viewers().is_empty());
        assert_eq!(watch.log().matches("the tab of p1").count(), 1);

        let output = run.try_plugin(host, &["restore"]);
        let told = describe(&output);
        assert!(output.status.success(), "{host}: {told}");
        assert!(
            told.contains(&watch.child.id().to_string()),
            "{host}: {told}"
        );
        let is_shown = || run.shown() == ["p1"];
        assert!(wait_until(SOON, is_shown), "{host}: {told}{}", watch.log());
    }
}

#[test]
fn a_restore_that_meets_an_error_of_cmux_is_tried_again() {
    let run = Run::start(&["p1"]);
    let _shell = give_tab_up(&run);
    let watch = run.watch("host", &[]);
    let names_tab = || watch.log().contains("the tab of p1");
    assert!(wait_until(SOON, names_tab), "{}", watch.log());
    // Only the asked look reads the terminals: a tab that was given up is left
    // before it. The error says nothing about the tab, so it is tried again.
    run.change_cmux(|cmux| cmux["fail"] = json!(["debug.terminals"]));
    let output = run.try_plugin("host", &["restore"]);
    assert!(output.status.success(), "{}", describe(&output));
    let meets_error = || watch.log().contains("cmux does not say what runs there");
    assert!(wait_until(LATE, meets_error), "{}", watch.log());
    run.change_cmux(|cmux| cmux["fail"] = json!([]));
    let is_shown = || run.shown() == ["p1"];
    assert!(wait_until(LATE, is_shown), "{}", watch.log());
}

#[test]
fn a_restore_whose_look_ran_out_of_time_is_tried_again() {
    // cmux still lists the terminal from before its restart, so the shell of
    // the tab ranks behind a crowd of foreign ones that are younger than it;
    // every question to cmux is slow. The asked look runs out of time before
    // it reaches that shell: that says nothing about the tab, so the tab must
    // be tried again.
    let run = Run::start(&["p1"]);
    let _shell = give_tab_up(&run);
    // Started after the shell of the tab: a younger shell is asked first.
    std::thread::sleep(Duration::from_secs(1));
    let crowd: Vec<Shell> = (0..30).map(|_| Shell::start()).collect();
    let watch = run.watch("host", &[]);
    let names_tab = || watch.log().contains("the tab of p1");
    assert!(wait_until(SOON, names_tab), "{}", watch.log());
    let stale_tty = |is_stale: bool| {
        run.change_cmux(|cmux| {
            let surfaces = cmux["surfaces"].as_object_mut().unwrap();
            for surface in surfaces.values_mut().filter(|s| s["shell"].is_number()) {
                let real = tty_of(surface["shell"].as_u64().unwrap() as u32);
                surface["tty"] = json!(if is_stale {
                    "ttys999".to_string()
                } else {
                    real
                });
            }
            cmux["sleep"] = json!({"rpc": if is_stale { 0.4 } else { 0.0 }});
        })
    };
    stale_tty(true);
    let output = run.try_plugin("host", &["restore"]);
    assert!(output.status.success(), "{}", describe(&output));
    let ran_out = || watch.log().matches("the tab of p1").count() >= 2;
    assert!(wait_until(LATE, ran_out), "{}", watch.log());
    assert!(run.viewers().is_empty(), "{}", watch.log());
    // cmux lists the fresh terminal, as it does a turn after its restart.
    stale_tty(false);
    let is_shown = || run.shown() == ["p1"];
    assert!(wait_until(LATE, is_shown), "{}", watch.log());
    drop(crowd);
}

#[test]
fn only_the_tab_that_met_an_error_is_tried_again() {
    // One request, two given-up tabs: cmux does not list the terminal of the
    // first, and a program runs in the second. Only the first is tried again.
    // The second answered: when its program ends, its tab stays given up, even at
    // an empty prompt that a retry would take.
    let run = Run::start(&["p1", "p2"]);
    run.mirror(&[]);
    let mut shells = run.restart_cmux_with_shells();
    let (unlisted, busy) = {
        let mut uuids = shells.keys().cloned();
        (uuids.next().unwrap(), uuids.next().unwrap())
    };
    for shell in shells.values_mut() {
        shell.run("sleep 600");
    }
    run.mirror(&[]);
    assert!(run.viewers().is_empty());
    run.change_entries(|entry| entry["refused"]["watched_ms"] = json!(120_000));
    let first = shells.get_mut(&unlisted).unwrap();
    first.keyboard.write_all(b"\x03").unwrap();
    let is_idle = || first.seen.lock().unwrap().ends_with(PROMPT.as_bytes());
    assert!(wait_until(LATE, is_idle));
    let set_unlisted = |is_unlisted: bool| {
        run.change_cmux(|cmux| {
            let uuids = cmux["uuids"].as_object().unwrap().clone();
            let surface = uuids.iter().find(|(_, id)| **id == unlisted).unwrap().0;
            cmux["surfaces"][surface.as_str()]["unlisted"] = json!(is_unlisted);
        })
    };
    set_unlisted(true);
    let watch = run.watch("host", &[]);
    let names_tabs = || watch.log().matches("in use for too long").count() >= 1;
    assert!(wait_until(SOON, names_tabs), "{}", watch.log());

    let output = run.try_plugin("host", &["restore"]);
    assert!(output.status.success(), "{}", describe(&output));
    let looked = || watch.log().contains("cmux does not list its terminal");
    assert!(wait_until(LATE, looked), "{}", watch.log());
    // The program in the second tab ends; nothing is typed, so only the given-up
    // note protects that tab.
    let second = shells.get_mut(&busy).unwrap();
    second.keyboard.write_all(b"\x03").unwrap();
    let is_idle = || second.seen.lock().unwrap().ends_with(PROMPT.as_bytes());
    assert!(wait_until(LATE, is_idle));
    set_unlisted(false);

    let first_is_back = || run.viewers().contains_key(&unlisted);
    assert!(wait_until(LATE, first_is_back), "{}", watch.log());
    // Another full look of the watch: a retry of the second tab would take it.
    std::thread::sleep(Duration::from_secs(20));
    assert!(!run.viewers().contains_key(&busy), "{}", watch.log());
    assert!(
        second.child.try_wait().unwrap().is_none(),
        "{}",
        watch.log()
    );
}

#[test]
fn a_restore_asked_during_a_projection_is_carried_out_by_that_projection() {
    // Under load one projection takes many seconds. A request that came while it
    // ran must not wait for another whole one.
    let run = Run::start(&["p1"]);
    let _shell = give_tab_up(&run);
    let watch = run.watch("host", &[]);
    let names_tab = || watch.log().contains("the tab of p1");
    assert!(wait_until(SOON, names_tab), "{}", watch.log());
    // Its first cmux command holds the next full projection of the watch.
    run.change_cmux(|cmux| cmux["gate"] = json!({"new-split": "projection"}));
    let gate = run.temp.path().join("projection");
    let entered = gate.with_extension("entered");
    assert!(wait_until(LATE, || entered.exists()), "{}", watch.log());

    // From the tab of the watch, `restore` leaves the work to it without asking
    // cmux, so the held lock does not hold the request up.
    let output = run.try_plugin("host", &["restore"]);
    let told = describe(&output);
    assert!(output.status.success(), "{told}");
    assert!(told.contains(&watch.child.id().to_string()), "{told}");
    assert!(
        !entered.with_extension("done").exists(),
        "the gate opened early"
    );
    let released_at = run.calls("host").len();
    fs::write(gate.with_extension("release"), "").unwrap();

    let is_shown = || run.shown() == ["p1"];
    assert!(wait_until(LATE, is_shown), "{told}{}", watch.log());
    let after: Vec<String> = run.calls("host").split_off(released_at);
    // The viewer itself, not the `respawn-pane --help` of the compatibility check.
    let respawn = after
        .iter()
        .position(|call| call.starts_with("respawn-pane --surface"));
    let respawn = respawn.unwrap_or_else(|| panic!("{after:#?}"));
    let is_new_projection = |call: &String| call == "new-split --help";
    assert!(
        !after[..respawn].iter().any(is_new_projection),
        "the viewer waited for another projection: {after:#?}"
    );
}

#[test]
fn a_command_that_waits_for_enter_is_not_thrown_away() {
    // The keys, and what they leave on the screen of some shell.
    let unfinished = [
        ("git push --force", "bash-5.2$ git push --force"),
        ("echo 5 >", "bash-5.2$ echo 5 >"),
        ("echo 5 $", "mac:~ me$ echo 5 $"),
        ("echo 5 %", "me@mac ~ % echo 5 %"),
        ("cat <<EOF\r", "bash-5.2$ cat <<EOF\n> "),
        ("cat <<EOF\r5 $", "bash-5.2$ cat <<EOF\n> 5 $"),
        ("echo 'open\r", "me@mac ~ % echo 'open\nquote> "),
        ("if :; then\r", "me@mac ~ % if :; then\nthen> "),
        // Pasted into zsh, which shows no sign of its own before the second line.
        ("cat <<EOF\rfull 100%", "me@mac ~ % cat <<EOF\nfull 100%"),
        // A custom prompt without a trailing space: what is typed starts right
        // behind the sign, and no bare sign stands alone as a word.
        ("echo 5 >", "me@mac ~ %echo 5 >"),
        ("echo 5 $", "me@mac ~ %echo 5 $"),
        ("ls", "mac:~ me$ls"),
    ];
    let finished = [
        ("ls\x7f\x7f", "last login\nbash-5.2$ \n"),
        (":\r", "me@mac ~ % :\nme@mac ~ % "),
        (":\r", "(base) me@mac My Files % "),
        (":\r", "mac:~ me$ "),
        (":\r", "Welcome to fish\nme@mac ~> "),
        (":\r", "~/project on main\n❯ "),
    ];
    let count = unfinished.len() + finished.len();
    let panes: Vec<String> = (1..=count).map(|number| format!("p{number}")).collect();
    let panes: Vec<&str> = panes.iter().map(String::as_str).collect();
    let run = Run::start(&panes);
    run.mirror(&[]);
    let mut shells = run.restart_cmux_with_shells();
    // Right after its start a shell may itself ask the terminal something.
    std::thread::sleep(Duration::from_secs(12));
    let cases = unfinished.iter().chain(&finished);
    for ((uuid, shell), (keys, screen)) in shells.iter_mut().zip(cases) {
        shell.keyboard.write_all(keys.as_bytes()).unwrap();
        // On a busy machine the shell has not read them yet.
        shell.wait_for(keys.split(['\r', '\x7f']).next().unwrap());
        run.put_text(uuid, screen);
    }
    // The person scrolled up, to an empty prompt from before.
    run.change_cmux(|cmux| {
        for surface in cmux["surfaces"].as_object_mut().unwrap().values_mut() {
            surface["view"] = json!(PROMPT);
        }
    });
    std::thread::sleep(Duration::from_millis(500));
    let report = run.mirror(&[]);
    let viewers = run.viewers();
    let (kept, replaced) = (unfinished.len(), finished.len());
    for (uuid, (_, screen)) in shells.keys().zip(&unfinished) {
        assert!(!viewers.contains_key(uuid), "{screen:?} is lost: {report}");
    }
    for (uuid, (_, screen)) in shells.keys().skip(kept).zip(&finished) {
        assert!(viewers.contains_key(uuid), "{screen:?} is empty: {report}");
    }
    assert_eq!(viewers.len(), replaced);
    let left = report["plan"]["left"].as_array().unwrap();
    let names_restore = |tab: &Value| tab["reason"].to_string().contains("cmux-herdr restore");
    assert!(
        left.len() == kept && left.iter().all(names_restore),
        "{report}"
    );
    let output = run.try_plugin("host", &["restore"]);
    assert_eq!(run.viewers().len(), count, "{}", describe(&output));
}

#[test]
fn a_slow_cmux_does_not_hide_that_something_was_typed() {
    let run = Run::start(&["p1"]);
    run.mirror(&[]);
    let mut shells = run.restart_cmux_with_shells();
    let (uuid, shell) = shells.iter_mut().next().unwrap();
    std::thread::sleep(Duration::from_secs(12));
    shell.keyboard.write_all(b"git push --force").unwrap();
    shell.wait_for("git push --force");
    run.put_text(uuid, "bash-5.2$ git push --force");
    run.change_cmux(|cmux| cmux["sleep"] = json!({"rpc": 4}));
    let report = run.mirror(&[]);
    assert!(run.viewers().is_empty(), "{report}");
    let reason = report["plan"]["left"][0]["reason"].to_string();
    assert!(reason.contains("may wait there for Enter"), "{report}");
}

#[test]
fn a_restore_request_survives_into_a_watch_that_starts_later() {
    // The first watch dies after `restore` wrote its request but before its next
    // turn. The lease it leaves is fresh, so `restore` only asks and does not act.
    // A watch that is started after that has to carry the request out, not drop it
    // as older than its own start.
    let run = Run::start(&["p1"]);
    let _shell = give_tab_up(&run);
    let first = run.watch_with_lease("host", &[], 60_000);
    let names_tab = || first.log().contains("the tab of p1");
    assert!(wait_until(LATE, names_tab), "{}", first.log());
    first.signal(Signal::KILL);
    let mut restore = run.plugin("host");
    let restore = restore.env("CMUX_HERDR_LEASE_TTL_MS", "60000");
    let told = describe(&restore.arg("restore").output().unwrap());
    assert!(run.viewers().is_empty(), "{told}");
    // The request lies in a file of this one workspace, so a request for another
    // workspace does not overwrite it.
    let state = run.temp.path().join("state").join("cmux-herdr");
    let requests = || {
        fs::read_dir(&state)
            .map(|entries| {
                entries
                    .flatten()
                    .map(|entry| entry.file_name().to_string_lossy().into_owned())
                    .filter(|name| name.starts_with("restore-request-"))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    };
    assert_eq!(requests().len(), 1, "{}: {told}", requests().join(","));
    assert!(
        requests()[0].contains(WORKSPACE_UUID),
        "{}: {told}",
        requests()[0]
    );
    drop(first);
    // Only now the replacement starts: the request predates it.
    let second = run.watch_with_lease("other", &[], 60_000);
    let is_shown = || run.shown() == ["p1"];
    assert!(wait_until(LATE, is_shown), "{told}{}", second.log());
}

#[test]
fn a_restore_request_outlives_the_watch_that_dies_before_its_turn() {
    let run = Run::start(&["p1"]);
    let _shell = give_tab_up(&run);
    let first = run.watch_with_lease("host", &[], 60_000);
    let names_tab = || first.log().contains("the tab of p1");
    assert!(wait_until(LATE, names_tab), "{}", first.log());
    let second = run.watch_with_lease("other", &[], 60_000);
    let waits = || second.log().contains("another cmux-herdr");
    assert!(wait_until(LATE, waits), "{}", second.log());
    first.signal(Signal::STOP);
    let mut restore = run.plugin("host");
    let restore = restore.env("CMUX_HERDR_LEASE_TTL_MS", "60000");
    let told = describe(&restore.arg("restore").output().unwrap());
    assert!(told.contains(&first.child.id().to_string()), "{told}");
    // The second one has its turns, and it still has to wait.
    std::thread::sleep(Duration::from_secs(3));
    assert!(run.viewers().is_empty(), "{told}");
    drop(first);
    let is_shown = || run.shown() == ["p1"];
    assert!(wait_until(LATE, is_shown), "{told}{}", second.log());
}

#[test]
fn a_restore_request_is_not_carried_out_again_after_a_takeover() {
    let run = Run::start(&["p1"]);
    let shell = give_tab_up(&run);
    let first = run.watch_with_lease("host", &[], 60_000);
    let names_tab = || first.log().contains("the tab of p1");
    assert!(wait_until(LATE, names_tab), "{}", first.log());
    let second = run.watch_with_lease("other", &[], 60_000);
    let waits = || second.log().contains("another cmux-herdr");
    assert!(wait_until(LATE, waits), "{}", second.log());
    let mut restore = run.plugin("host");
    let restore = restore.env("CMUX_HERDR_LEASE_TTL_MS", "60000");
    let told = describe(&restore.arg("restore").output().unwrap());
    assert!(wait_until(LATE, || run.shown() == ["p1"]), "{told}");
    drop(shell);

    // Later a person has something open in this tab.
    let uuid = run.viewers().into_keys().next().unwrap();
    run.restart_cmux();
    let mut shell = Shell::start();
    std::thread::sleep(Duration::from_secs(12));
    shell.keyboard.write_all(b"cat <<EOF\r").unwrap();
    shell.wait_for("> ");
    run.put_text(&uuid, "bash-5.2$ cat <<EOF\n> ");
    run.put_shell(&uuid, &shell);
    let says_why = || first.log().contains("may wait there for Enter");
    assert!(wait_until(LATE, says_why), "{}", first.log());
    assert!(run.viewers().is_empty(), "{}", first.log());
    drop(first);
    let has_taken_over = || second.log().contains("the other one is gone");
    assert!(wait_until(LATE, has_taken_over), "{}", second.log());
    std::thread::sleep(Duration::from_secs(4));
    assert!(run.viewers().is_empty(), "{}", second.log());
}

/// Another workspace gets the short id that the one of the plugin had before the
/// restart, and cmux does not know the surface that the plugin runs in.
fn reuse_the_old_ref(run: &Run) {
    run.change_cmux(|cmux| {
        cmux["fail"] = json!(["identify"]);
        cmux["index"] = json!(1);
        cmux["other"] = json!({
            "workspace": "workspace:1", "index": 0, "tree": "pane:50", "focused": "surface:50",
            "surfaces": {"surface:50": {"title": "first", "command": null}},
            "panes": {"pane:50": {"surfaces": ["surface:50"], "selected": "surface:50"}},
        });
    });
}

/// The workspaces that got a pill since the log had so many lines.
fn list_pill_targets(run: &Run, since: usize) -> Vec<String> {
    let calls = run.calls("host").into_iter().skip(since);
    calls
        .filter(|call| call.starts_with("set-status "))
        .map(|call| call.rsplit(' ').next().unwrap().to_string())
        .collect()
}

#[test]
fn pills_go_only_to_a_workspace_that_is_certainly_the_right_one() {
    for knows_uuid in [true, false] {
        let run = Run::start(&["p1"]);
        run.herdr.set_snapshot(with_agent(snapshot(&["p1"])));
        if knows_uuid {
            run.mirror(&[]);
        }
        let output = run.try_plugin("host", &["sync", "--workspace", "workspace:1"]);
        assert!(output.status.success(), "{}", describe(&output));
        run.restart_cmux();
        reuse_the_old_ref(&run);
        let since = run.calls("host").len();
        let output = run.try_plugin("host", &["sync"]);
        let expected: &[&str] = if knows_uuid { &[WORKSPACE_UUID] } else { &[] };
        let told = describe(&output);
        assert_eq!(list_pill_targets(&run, since), expected, "{told}");
        assert_eq!(output.status.success(), knows_uuid, "{told}");
    }
}

#[test]
fn a_pills_only_watch_stays_in_its_workspace_after_a_cmux_restart() {
    let run = Run::start(&["p1"]);
    run.herdr.set_snapshot(with_agent(snapshot(&["p1"])));
    let watch = run.watch("host", &["--pills-only", "--workspace", "workspace:1"]);
    assert!(
        wait_until(LATE, || run.pills() == ["herdr:p1"]),
        "{}",
        watch.log()
    );
    run.change_cmux(|cmux| cmux["down"] = json!(true));
    let is_waiting = || watch.log().contains("cmux does not answer");
    assert!(wait_until(LATE, is_waiting), "{}", watch.log());
    let since = run.calls("host").len();
    run.change_cmux(|cmux| cmux["down"] = json!(false));
    run.restart_cmux();
    run.change_cmux(|cmux| cmux["down"] = json!(true));
    reuse_the_old_ref(&run);
    run.change_cmux(|cmux| cmux["down"] = json!(false));
    let is_back = || !list_pill_targets(&run, since).is_empty();
    assert!(wait_until(LATE, is_back), "{}", watch.log());
    std::thread::sleep(Duration::from_secs(2));
    let targets = list_pill_targets(&run, since);
    assert!(
        targets.iter().all(|target| target == WORKSPACE_UUID),
        "{targets:?}"
    );
}

#[test]
fn viewers_return_also_when_the_plugin_runs_somewhere_else() {
    for way in ["mirror", "restore", "new server process"] {
        let run = Run::start(&["p1", "p2"]);
        run.mirror(&[]);
        let before = run.tabs();
        let _shells = run.restart_cmux_with_shells();
        let output = match way {
            "mirror" => run.try_plugin("other", &["mirror", "--all"]),
            "restore" => run.try_plugin("other", &["restore"]),
            // It is a part of the name of the record.
            _ => {
                fs::write(run.temp.path().join("herdr.pid"), "4711").unwrap();
                run.try_plugin("host", &["mirror", "--all"])
            }
        };
        assert_eq!(run.tabs(), before, "{way}: {}", describe(&output));
        if way == "mirror" {
            // The first tab still has the note from before the restart.
            let uuid = run.viewers().into_keys().next().unwrap();
            let _shell = run.empty_tab(&uuid);
            let report = run.mirror(&[]);
            assert!(run.viewers().is_empty(), "{report}");
        }
    }
}

#[test]
fn tabs_that_come_back_late_are_waited_for() {
    for host in ["host", "other"] {
        let run = Run::start(&["p1", "p2"]);
        run.mirror(&[]);
        let before = run.tabs();
        let _shells = run.restart_cmux_with_shells();
        let soon = std::time::SystemTime::now() + Duration::from_secs(1);
        let soon = soon.duration_since(std::time::UNIX_EPOCH).unwrap();
        run.change_cmux(|cmux| cmux["late"] = json!(soon.as_secs_f64()));
        let output = run.try_plugin(host, &["mirror", "--all"]);
        assert!(wait_until(SOON, || run.tabs().len() == before.len()));
        assert_eq!(run.tabs(), before, "{host}: {}", describe(&output));
    }
}

#[test]
fn a_tab_that_went_to_a_person_is_left_alone_also_when_its_pane_is_gone() {
    let run = Run::start(&["p1", "p2"]);
    run.mirror(&["--prune"]);
    let before = run.tabs();
    let mut shells = run.restart_cmux_with_shells();
    for shell in shells.values_mut() {
        shell.run("sleep 600");
    }
    run.mirror(&["--prune"]);
    run.change_entries(|entry| entry["refused"]["watched_ms"] = json!(120_000));
    for shell in shells.values_mut() {
        shell.keyboard.write_all(b"\x03").unwrap();
    }
    std::thread::sleep(Duration::from_millis(500));
    let mut renamed = snapshot(&["p1", "p2"]);
    renamed["tabs"][0]["label"] = json!("new name");
    run.herdr.set_snapshot(renamed);
    let changes = [
        "rename-tab",
        "focus-panel",
        "reorder-surface",
        "rpc pane.resize",
    ];
    let asked = run.count_calls("host", &changes);
    let report = run.mirror(&["--prune", "--focus", "--order", "--ratios"]);
    assert_eq!(report["plan"]["renamed"], json!([]), "{report}");
    assert_eq!(run.count_calls("host", &changes), asked, "{report}");
    // The pane of the second tab closes.
    run.herdr.set_snapshot(snapshot(&["p1"]));
    for tells_of_it in [true, false] {
        let told = describe(&run.try_plugin("host", &["mirror", "--all", "--prune"]));
        assert_eq!(
            told.contains("prune p2: its cmux tab"),
            tells_of_it,
            "{told}"
        );
        assert!(run.tabs().keys().eq(before.keys()), "a tab is gone");
    }
    assert_eq!(run.count_calls("host", &["close-surface"]), 0);
}

#[test]
fn what_cmux_starts_in_a_tab_by_itself_is_not_replaced() {
    for field in ["initial", "resume"] {
        let run = Run::start(&["p1"]);
        run.mirror(&[]);
        let before = run.tabs();
        let _shells = run.restart_cmux_with_shells();
        let program = match field {
            "initial" => json!("herdr"),
            _ => json!({"command": "herdr", "source": "process-detected"}),
        };
        run.change_cmux(|cmux| {
            for surface in cmux["surfaces"].as_object_mut().unwrap().values_mut() {
                surface[field] = program.clone();
            }
        });
        for command in [&["mirror", "--all"][..], &["restore"]] {
            let told = describe(&run.try_plugin("host", command));
            assert!(run.viewers().is_empty(), "{field}: {told}");
            assert!(run.tabs().keys().eq(before.keys()), "{field}: {told}");
            assert!(told.contains("the tab of p1"), "{field}: {told}");
        }
    }
}

#[test]
fn the_viewer_of_another_herdr_with_the_same_pane_id_is_not_ours() {
    let run = Run::start(&["p1"]);
    run.mirror(&[]);
    let other = run.temp.path().join("other.sock");
    let _herdr = FakeHerdr::start(&other, snapshot(&["p1"]));
    let mut command = run.plugin("host");
    command.env("HERDR_SOCKET_PATH", &other);
    let report = read_report(command.args(["mirror", "--all", "--json"]));
    assert_eq!(run.shown(), ["p1", "p1"], "{report}");
}

#[test]
fn a_watch_that_starts_again_stays_in_its_workspace() {
    let run = Run::start(&["p1"]);
    let watch = run.watch("host", &["--workspace", "workspace:1"]);
    assert!(wait_until(SOON, || run.has_noted(1)), "{}", watch.log());
    let before = run.tabs();
    drop(watch);
    // Its ref is another one now.
    let _shells = run.restart_cmux_with_shells();
    let watch = run.watch("host", &["--workspace", "workspace:1"]);
    assert!(wait_until(LATE, || run.tabs() == before), "{}", watch.log());
}

#[test]
fn a_workspace_by_its_place_is_looked_up_at_every_start() {
    let run = Run::start(&["p1"]);
    let watch = run.watch("host", &["--workspace", "0"]);
    assert!(wait_until(SOON, || run.has_noted(1)), "{}", watch.log());
    let before = run.tabs();
    drop(watch);
    // Another workspace was moved to the first place.
    run.change_cmux(|cmux| {
        cmux["index"] = json!(1);
        cmux["other"] = json!({
            "workspace": "workspace:50", "index": 0, "tree": "pane:50", "focused": "surface:50",
            "surfaces": {"surface:50": {"title": "first", "command": null}},
            "panes": {"pane:50": {"surfaces": ["surface:50"], "selected": "surface:50"}},
        });
    });
    let watch = run.watch("host", &["--workspace", "0"]);
    let is_there = || run.cmux()["other"].to_string().contains("attach-pane");
    assert!(wait_until(SOON, is_there), "{}{}", run.cmux(), watch.log());
    assert_eq!(run.tabs(), before);
}

#[test]
fn a_closed_workspace_gives_way_to_the_one_of_the_host() {
    let run = Run::start(&["p1"]);
    run.mirror(&[]);
    run.change_cmux(|cmux| {
        cmux["workspace"] = json!("workspace:9");
        cmux["surfaces"] = json!({"surface:1": {"title": "host", "command": null}});
        cmux["panes"] = json!({"pane:1": {"surfaces": ["surface:1"], "selected": "surface:1"}});
        cmux["tree"] = json!("pane:1");
        cmux["focused"] = json!("surface:1");
    });
    let report = run.mirror(&[]);
    assert_eq!(report["workspace"], "workspace:9", "{report}");
    assert_eq!(run.shown(), ["p1"]);
}

#[test]
fn a_process_that_stands_still_with_the_state_files_holds_nobody_up() {
    let run = Run::start(&["p1"]);
    run.mirror(&[]);
    let guards: Vec<File> = ["state/cmux-herdr", "native"]
        .iter()
        .map(|place| {
            let path = run.temp.path().join(place).join("writer.guard");
            let guard = File::options().read(true).write(true).open(path).unwrap();
            flock(&guard, FlockOperation::LockExclusive).unwrap();
            guard
        })
        .collect();
    let children: Vec<Child> = ["a", "b", "c"]
        .iter()
        .map(|host| {
            let mut command = run.plugin(host);
            command.args(["mirror", "--all"]).stdout(Stdio::null());
            command.stderr(Stdio::null()).spawn().unwrap()
        })
        .collect();
    for mut child in children {
        let is_done = || child.try_wait().unwrap().is_some();
        let has_ended = wait_until(Duration::from_secs(60), is_done);
        let _ = child.kill();
        assert!(child.wait().unwrap().success() && has_ended);
    }
    assert_eq!(run.shown(), ["p1"]);
    drop(guards);
}

#[test]
fn a_watch_that_stops_in_the_middle_of_its_work_does_not_finish_it_later() {
    let run = Run::start(&["p1"]);
    let first = run.watch_with_lease("a", &[], 3_000);
    assert!(wait_until(SOON, || run.has_noted(1)), "{}", first.log());
    // The short lease is what this test is about: the stopped writer loses it
    // after 3 s, and only then the second one may finish the work.
    let second = run.watch_with_lease("b", &[], 3_000);
    let waits = || second.log().contains("another cmux-herdr");
    assert!(wait_until(SOON, waits), "{}", second.log());

    // A slow cmux command on a loaded host: a writer that waits for one is still
    // running and must keep its lease. Here that is the second one, whose splits
    // take longer than the lease after it took over from the stopped first.
    run.change_cmux(|cmux| cmux["sleep"] = json!({"new-split": 4}));
    let panes = ["p1", "p2", "p3", "p4"];
    run.herdr.set_snapshot(snapshot(&panes));
    let pane = json!({"pane_id": "p4", "tab_id": "w1:t1", "workspace_id": "w1"});
    run.herdr.publish("pane.created", json!({ "pane": pane }));
    let splits = |host| run.count_calls(host, &["new-split"]);
    assert!(wait_until(SOON, || splits("a") == 1), "{}", first.log());
    first.signal(Signal::STOP);
    // The command that cmux already has runs to its end.
    let is_shown = || {
        panes
            .iter()
            .all(|pane| run.shown().contains(&pane.to_string()))
    };
    assert!(
        wait_until(LATE * 2, is_shown),
        "{:?}{}",
        run.shown(),
        second.log()
    );
    first.signal(Signal::CONT);
    std::thread::sleep(Duration::from_secs(5));
    assert_eq!(splits("a"), 1, "{}", first.log());
    assert_eq!(run.shown(), panes, "{}", first.log());
}

#[test]
fn a_socket_that_only_the_herdr_command_accepts_still_works() {
    use std::os::unix::fs::PermissionsExt;
    for problem in ["link", "mode"] {
        let run = Run::start(&["p1"]);
        install_fake_herdr(run.temp.path());
        let socket = run.temp.path().join("herdr.sock");
        if problem == "link" {
            fs::rename(&socket, socket.with_extension("real")).unwrap();
            std::os::unix::fs::symlink(socket.with_extension("real"), &socket).unwrap();
        } else {
            fs::set_permissions(&socket, fs::Permissions::from_mode(0o644)).unwrap();
        }
        let watch = run.watch("host", &[]);
        let is_shown = || run.shown() == ["p1"];
        assert!(wait_until(SOON, is_shown), "{problem}: {}", watch.log());
        assert!(!watch.log().contains("does not answer"), "{}", watch.log());
        run.herdr.set_snapshot(snapshot(&["p1", "p2"]));
        let is_shown = || run.shown() == ["p1", "p2"];
        assert!(wait_until(LATE, is_shown), "{problem}: {}", watch.log());
    }
}

/// The end of a test ends the whole session of every helper it started. A shell
/// is the leader of its own session, and a program it runs is in that session:
/// it survives the death of the shell unless the whole session is ended. On a
/// shared build host a leftover `sleep` kept an inherited lock for ten minutes,
/// so every mirror and restore stood still.
#[test]
fn the_end_of_a_test_ends_the_whole_session_of_its_shell() {
    let mut shell = Shell::start();
    shell.run("sleep 5400");
    let shell_pid = Pid::from_child(&shell.child);
    let session = rustix::process::getsid(Some(shell_pid)).unwrap();
    drop(shell);
    let leftover = || -> Vec<String> {
        // `ps` has no portable session keyword: Linux calls it `sid`, macOS
        // knows neither `sid` nor the POSIX meaning of `sess`. Enumerate pids
        // instead — `pid` exists everywhere — and ask the system for each
        // session, which is the only meaning every platform agrees on.
        let listing = Command::new("ps")
            .args(["-eo", "pid=,args="])
            .output()
            .unwrap();
        // An empty listing is no proof: when `ps` fails, nothing was checked.
        assert!(listing.status.success(), "ps failed: {listing:?}");
        assert!(!listing.stdout.is_empty(), "ps listed no process at all");
        let text = String::from_utf8_lossy(&listing.stdout).into_owned();
        text.lines()
            .filter(|line| {
                // Not `rustix::process::getsid`: the kernel reports the
                // session of a process in another pid namespace as 0, and
                // rustix turns that 0 into a panic in a debug build. The raw
                // call answers -1 for a dead process and 0 for a foreign one;
                // both simply are not this session.
                let raw = line
                    .split_whitespace()
                    .next()
                    .and_then(|digits| digits.parse::<i32>().ok());
                raw.is_some_and(|pid| unsafe { libc::getsid(pid) } == session.as_raw_pid())
            })
            .map(str::to_string)
            .collect()
    };
    // The sleep needs a moment to die. A zombie is not a leftover: it is
    // reaped by a subreaper or by init in their time, not in the time of this
    // test. What must not live on is a process that still runs; `rtest` itself
    // fails the run when anything is left behind at the end.
    let runs_on = |line: &String| !line.contains(']');
    assert!(
        wait_until(SOON, || !leftover().iter().any(runs_on)),
        "a process of the shell lives on: {:?}",
        leftover()
    );
}

/// A plain `spawn` keeps the child in the group and session of the test binary
/// itself: ending them would end the whole run in the middle of it. The end of
/// a watch that shares them must take only the child, and the test must live on
/// to tell of it.
#[test]
fn the_end_of_a_plain_child_leaves_the_test_alive() {
    let mut child = Command::new("sleep")
        .args(["5400"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let pid = child.id();
    kill_whole_tree(&mut child);
    // This line must be reached: before, the end of the group killed the test
    // binary itself, and the run died in silence in the middle of the suite.
    assert!(
        !std::path::Path::new(&format!("/proc/{pid}")).exists(),
        "the plain child lives on"
    );
}
