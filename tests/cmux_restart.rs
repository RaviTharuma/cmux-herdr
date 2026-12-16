//! Viewers after a quit of cmux, two writers and a sleeping computer: the real
//! binary, a strict fake cmux 0.65.2, a strict fake Herdr and real shells on real
//! terminals.

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::process::{Child, Command, Output, Stdio};
use std::time::Duration;

use rustix::process::{kill_process, Pid, Signal};
use serde_json::{json, Value};

mod strict_fakes;
use strict_fakes::{
    install_fake_cmux, open_terminal, spawn_in_terminal, wait_until, write_executable, FakeHerdr,
};

/// Below the 15 s periodic resync of `watch`.
const SOON: Duration = Duration::from_secs(8);
const LATE: Duration = Duration::from_secs(25);

/// A shell that cmux started in a tab, with the person at its keyboard.
struct Shell {
    child: Child,
    keyboard: File,
    _terminal: File,
}

impl Shell {
    fn start() -> Self {
        let (keyboard, terminal) = open_terminal();
        let mut command = Command::new("bash");
        command
            .args(["--norc", "--noprofile", "-i"])
            .env("TERM", "xterm-256color")
            .env("PS1", "> ");
        let child = spawn_in_terminal(&mut command, &terminal);
        let mut shell = Self {
            child,
            keyboard,
            _terminal: terminal,
        };
        shell.wait_for("> ");
        shell
    }

    fn wait_for(&mut self, text: &str) {
        let (mut seen, mut chunk) = (Vec::new(), [0; 1024]);
        while !String::from_utf8_lossy(&seen).contains(text) {
            let size = self.keyboard.read(&mut chunk).unwrap();
            seen.extend_from_slice(&chunk[..size]);
        }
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
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Run {
    temp: tempfile::TempDir,
    herdr: FakeHerdr,
}

impl Run {
    fn start(panes: &[&str]) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let herdr = FakeHerdr::start(&temp.path().join("herdr.sock"), snapshot(panes));
        write_executable(
            &temp.path().join("herdr"),
            "#!/bin/sh\necho \"unexpected herdr command: $*\" >&2\nexit 9\n",
        );
        install_fake_cmux(temp.path());
        Self { temp, herdr }
    }

    /// The plugin as it runs in the cmux surface with this id.
    fn plugin(&self, host: &str) -> Command {
        let root = self.temp.path();
        let mut command = Command::new(env!("CARGO_BIN_EXE_cmux-herdr"));
        let path = std::env::var("PATH").unwrap_or_default();
        command
            .env("PATH", format!("{}:{path}", root.display()))
            .env("HOME", root)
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
        let mut cmux = self.cmux();
        change(&mut cmux);
        let path = self.temp.path().join("cmux.json");
        fs::write(path.with_extension("test"), cmux.to_string()).unwrap();
        fs::rename(path.with_extension("test"), path).unwrap();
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

    /// The UUID of every cmux tab with the program that cmux started there.
    fn tabs(&self) -> BTreeMap<String, String> {
        let listing = Command::new(self.temp.path().join("cmux"))
            .args(["list-panels", "--id-format", "both"])
            .env("FAKE_CMUX_LOG", "/dev/null")
            .env("FAKE_CMUX_STATE", self.temp.path().join("cmux.json"))
            .output()
            .unwrap();
        let listing: Value = serde_json::from_slice(&listing.stdout).unwrap();
        let rows = listing["surfaces"].as_array().unwrap().iter();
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
            cmux["surfaces"][surface]["shell"] = json!(shell.child.id());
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

    fn watch(&self, host: &str, options: &[&str]) -> Watch {
        let log = self.temp.path().join(format!("watch-{host}.log"));
        let child = self
            .plugin(host)
            .args(["watch", "--interval", "0.5"])
            .args(options)
            .env("CMUX_HERDR_LEASE_TTL_MS", "3000")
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
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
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
    let shell = Shell::start();
    // The same cmux still runs, so this plain shell is somebody's choice.
    run.change_cmux(|cmux| {
        cmux["surfaces"]["surface:2"]["command"] = Value::Null;
        cmux["uuids"]["surface:2"] = json!(uuid);
    });
    run.put_shell(&uuid, &shell);
    run.mirror(&[]);
    assert!(run.viewers().is_empty());
    assert_eq!(run.tabs().len(), 2);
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
    watch.signal(Signal::STOP);
    run.herdr.set_snapshot(snapshot(&["p1", "p2"]));
    std::thread::sleep(Duration::from_secs(8));
    let streams = run.herdr.requests("events.subscribe").len();
    watch.signal(Signal::CONT);
    assert!(
        wait_until(Duration::from_secs(5), || run.shown() == ["p1", "p2"]),
        "{}",
        watch.log()
    );
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(watch.log().matches("slept").count(), 1, "{}", watch.log());
    assert_eq!(run.herdr.requests("events.subscribe").len(), streams + 1);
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
    let first = run.watch("a", &[]);
    assert!(wait_until(SOON, || run.shown() == ["p1"]));
    let second = run.watch("b", &[]);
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
    assert!(wait_until(SOON * 2, is_shown), "{}", second.log());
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
