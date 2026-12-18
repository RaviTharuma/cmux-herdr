//! `cmux-herdr machines open|watch|close|go`: each machine as a group of cmux workspaces.
//!
//! See `tests/network` for the machines. Pane `w1:p1` exists on every one of them.

use std::fs::{self, File};
use std::io::Write;
use std::process::{Child, Command, Output};
use std::time::Duration;

use rustix::fs::{flock, FlockOperation};
use rustix::process::{kill_process, Signal};
use serde_json::{json, Value};

mod network;
mod strict_fakes;
use network::{is_running, snapshot, text, Network, Running, SOON};
use strict_fakes::{open_terminal, spawn_in_terminal, wait_until, FakeHerdr};

const THIS_COMPUTER: &str = if cfg!(target_os = "macos") {
    "This Mac"
} else {
    "This computer"
};

/// What cmux shows of one Herdr workspace.
#[derive(Debug, Clone, PartialEq)]
struct Row {
    title: String,
    status: String,
    command: String,
}

/// cmux as a person and the plugin left it.
impl Network {
    fn read_cmux(&self) -> Value {
        let state = fs::read_to_string(self.path("cmux.json")).unwrap_or("{}".into());
        serde_json::from_str(&state).unwrap()
    }

    fn change_cmux(&self, change: impl FnOnce(&mut Value)) {
        let path = self.path("cmux.json");
        let lock = File::create(path.with_extension("json.lock")).unwrap();
        flock(&lock, FlockOperation::LockExclusive).unwrap();
        let mut state = self.read_cmux();
        change(&mut state);
        fs::write(path.with_extension("test"), state.to_string()).unwrap();
        fs::rename(path.with_extension("test"), path).unwrap();
    }

    /// Use cmux like a person, without a trace in the log.
    fn ask_cmux(&self, args: &[&str]) -> Value {
        let output = Command::new(self.path("bin/cmux"))
            .args(args)
            .env("FAKE_CMUX_STATE", self.path("cmux.json"))
            .env("FAKE_CMUX_LOG", "/dev/null")
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
        serde_json::from_slice(&output.stdout).unwrap_or(Value::Null)
    }

    /// UUID of the cmux workspace with this title.
    #[track_caller]
    fn find_uuid(&self, title: &str) -> String {
        let tree = self.ask_cmux(&["--id-format", "both", "tree", "--all"]);
        let rows = tree["windows"][0]["workspaces"].as_array().unwrap();
        let row = rows.iter().find(|row| row["title"] == title);
        text(&row.unwrap_or_else(|| panic!("no {title}: {tree:#}"))["id"])
    }

    fn close_by_hand(&self, title: &str) {
        let params = json!({"workspace_id": self.find_uuid(title), "force": true});
        self.ask_cmux(&["rpc", "workspace.close", &params.to_string()]);
    }

    fn find_group(&self, machine: &str) -> Option<Value> {
        let cmux = self.read_cmux();
        let mut groups = cmux["groups"].as_array().into_iter().flatten();
        groups.find(|group| group["name"] == machine).cloned()
    }

    fn icon(&self, machine: &str) -> String {
        self.find_group(machine)
            .map(|group| text(&group["icon"]))
            .unwrap_or_default()
    }

    /// The workspaces in the group of this machine, without its header.
    fn rows(&self, machine: &str) -> Vec<Row> {
        let Some(group) = self.find_group(machine) else {
            return Vec::new();
        };
        let cmux = self.read_cmux();
        let spaces = cmux["extra"].as_array().unwrap().iter();
        spaces
            .filter(|space| space["group"] == group["id"] && space["title"] != machine)
            .map(|space| Row {
                title: text(&space["title"]),
                status: text(&space["status"]["herdr"]),
                command: space["surfaces"]
                    .as_object()
                    .unwrap()
                    .values()
                    .find_map(|surface| surface["command"].as_str())
                    .unwrap_or_default()
                    .replace('\'', ""),
            })
            .collect()
    }

    fn titles(&self, machine: &str) -> Vec<String> {
        self.rows(machine)
            .into_iter()
            .map(|row| row.title)
            .collect()
    }

    #[track_caller]
    fn wait_for_state(&self, machine: &str, icon: &str, status: &str) {
        let is_shown = || {
            let rows = self.rows(machine);
            self.icon(machine) == icon
                && !rows.is_empty()
                && rows.iter().all(|row| row.status == status)
        };
        // The next try comes after up to 30 seconds and may take 10 more.
        assert!(
            wait_until(5 * SOON, is_shown),
            "{machine} is not {status}: {} {:?}",
            self.icon(machine),
            self.rows(machine)
        );
    }

    fn calls(&self) -> Vec<String> {
        let log = fs::read_to_string(self.path("cmux.log")).unwrap_or_default();
        log.lines().map(str::to_string).collect()
    }

    /// Calls that change something in cmux.
    fn changes(&self) -> Vec<String> {
        let reads = ["tree", "capabilities", "events", "ping", "--id-format"];
        let is_read = |call: &String| {
            reads.iter().any(|name| call.starts_with(name))
                || call.starts_with("rpc workspace.group.list")
                || call.starts_with("rpc debug.terminals")
        };
        self.calls()
            .into_iter()
            .filter(|call| !is_read(call))
            .collect()
    }

    #[track_caller]
    fn machines(&self, args: &[&str]) -> Output {
        let output = self.run(&[&["machines"], args].concat());
        assert!(output.status.success(), "{args:?}: {output:?}");
        output
    }

    #[track_caller]
    fn refuse(&self, args: &[&str], reason: &str) {
        let output = self.run(&[&["machines"], args].concat());
        let error = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{args:?}: {output:?}");
        assert!(error.contains(reason), "{args:?}: {error}");
        assert_eq!(error.trim().lines().count(), 1, "{args:?}: {error}");
    }

    fn watch(&self) -> Running {
        self.spawn(&["machines", "watch", "--interval", "0.5"])
    }

    /// Run what cmux runs in the tab of this workspace.
    fn view(&self, machine: &str, title: &str) -> Viewer {
        let cmux = self.read_cmux();
        let group = self.find_group(machine).unwrap();
        let spaces = cmux["extra"].as_array().unwrap();
        let space = spaces
            .iter()
            .find(|space| space["group"] == group["id"] && space["title"] == title);
        let surfaces = space.expect(title)["surfaces"].as_object().unwrap();
        let line = text(&surfaces.values().next().unwrap()["command"]);
        let (keyboard, terminal) = open_terminal();
        let mut command = Command::new("/bin/sh");
        // cmux starts it with an environment of its own.
        command
            .args(["-c", &line])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", self.temp.path())
            .env("FAKE_SSH_ROOT", self.path("ssh"));
        let child = spawn_in_terminal(&mut command, &terminal);
        let mut output = keyboard.try_clone().unwrap();
        std::thread::spawn(move || std::io::copy(&mut output, &mut std::io::sink()));
        Viewer {
            child,
            keyboard,
            _terminal: terminal,
        }
    }
}

struct Viewer {
    child: Child,
    keyboard: File,
    _terminal: File,
}

impl Viewer {
    fn type_text(&mut self, text: &str) {
        self.keyboard.write_all(text.as_bytes()).unwrap();
    }

    fn is_running(&mut self) -> bool {
        self.child.try_wait().unwrap().is_none()
    }
}

impl Drop for Viewer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Everything that was typed into this Herdr server.
fn typed(server: &FakeHerdr) -> String {
    let requests = server.requests("pane.send_text");
    requests
        .iter()
        .map(|params| text(&params["text"]))
        .collect()
}

/// Wait until a viewer reads from this server again and takes keys.
#[track_caller]
fn wait_for_viewer(server: &FakeHerdr) {
    let before = server.requests("pane.read").len();
    assert!(
        wait_until(4 * SOON, || server.requests("pane.read").len() > before + 2),
        "the viewer does not read"
    );
    // After an outage it drops keys until nobody typed for a moment.
    std::thread::sleep(Duration::from_secs(1));
}

#[test]
fn each_machine_becomes_a_group_with_its_workspaces() {
    let mut network = Network::start();
    let alpha = network.add_with_server("alpha", &["api", "docs"]);
    let _beta = network.add_with_server("beta", &["shop"]);
    // The focused pane of its active tab, not the first pane.
    let mut split = snapshot(&["api", "docs"]);
    let mut second = split["panes"][0].clone();
    second["pane_id"] = json!("w1:p2");
    second["agent_status"] = json!("working");
    split["panes"].as_array_mut().unwrap().push(second);
    split["workspaces"][0]["active_tab_id"] = json!("w1:t1");
    split["workspaces"][0]["agent_status"] = json!("working");
    split["layouts"] =
        json!([{"tab_id": "w1:t1", "workspace_id": "w1", "focused_pane_id": "w1:p2"}]);
    alpha.set_snapshot(split);
    network.change_cmux(|cmux| *cmux = json!({}));

    let output = network.machines(&["open", "--all"]);
    let shown = String::from_utf8_lossy(&output.stdout);
    assert!(shown.contains("alpha: online"), "{shown}");
    assert_eq!(network.titles("alpha"), ["api", "docs"]);
    assert_eq!(network.titles("beta"), ["shop"]);
    assert_eq!(network.titles(THIS_COMPUTER), ["home"]);
    for machine in ["alpha", "beta", THIS_COMPUTER] {
        assert_eq!(network.icon(machine), "server.rack");
    }
    let alpha_rows = network.rows("alpha");
    assert!(alpha_rows[0]
        .command
        .ends_with("--machine id-alpha attach-pane w1:p2"));
    assert!(alpha_rows[1]
        .command
        .ends_with("--machine id-alpha attach-pane w2:p1"));
    let statuses: Vec<_> = alpha_rows.iter().map(|row| row.status.as_str()).collect();
    assert_eq!(statuses, ["working", "idle"]);
    assert!(network.rows("beta")[0]
        .command
        .ends_with("--machine id-beta attach-pane w1:p1"));

    // Nothing is added a second time, and the person keeps looking where they were.
    let before = network.read_cmux();
    let count = network.changes().len();
    network.machines(&["open", "--all"]);
    assert_eq!(network.changes()[count..], [""; 0]);
    assert_eq!(network.read_cmux(), before);
    assert_eq!(before["selected"], Value::Null);
    let methods = network.default.methods();
    assert!(
        methods.iter().all(|method| method == "session.snapshot"),
        "{methods:?}"
    );
}

#[test]
fn a_watch_follows_herdr_and_leaves_alone_what_a_person_changed() {
    let mut network = Network::start();
    let alpha = network.add_with_server("alpha", &["api", "docs", "shop"]);
    network.refuse(&["watch"], "machines open");
    network.machines(&["open", "alpha"]);
    let _watch = network.watch();

    // New, renamed and busy.
    let mut changed = snapshot(&["api-2", "docs", "shop", "blog"]);
    changed["workspaces"][1]["agent_status"] = json!("blocked");
    alpha.set_snapshot(changed.clone());
    let follows = || network.titles("alpha") == ["api-2", "docs", "shop", "blog"];
    assert!(wait_until(SOON, follows), "{:?}", network.rows("alpha"));
    assert!(wait_until(SOON, || network.rows("alpha")[1].status == "blocked"));

    // A name and a closed workspace of the person stay.
    let params = json!({"workspace_id": network.find_uuid("docs"), "title": "my docs"});
    network.ask_cmux(&["rpc", "workspace.rename", &params.to_string()]);
    network.close_by_hand("shop");
    changed["workspaces"][1]["label"] = json!("docs-2");
    changed["workspaces"][3]["label"] = json!("blog-2");
    alpha.set_snapshot(changed.clone());
    let follows = || network.titles("alpha") == ["api-2", "my docs", "blog-2"];
    assert!(wait_until(SOON, follows), "{:?}", network.rows("alpha"));
    std::thread::sleep(Duration::from_secs(2));
    assert!(follows(), "{:?}", network.rows("alpha"));

    // A tab that the person opened next to a viewer outlives the Herdr workspace.
    let blog = network.find_uuid("blog-2");
    network.ask_cmux(&["new-surface", "--workspace", &blog]);
    for name in ["workspaces", "tabs", "panes"] {
        let rows = changed[name].as_array_mut().unwrap();
        rows.remove(3);
        rows.remove(0);
    }
    alpha.set_snapshot(changed);
    let follows = || network.titles("alpha") == ["my docs", "blog-2"];
    assert!(wait_until(SOON, follows), "{:?}", network.rows("alpha"));
    assert!(wait_until(SOON, || network.rows("alpha")[1]
        .command
        .is_empty()));

    // An empty answer is no proof that everything was closed.
    alpha.set_snapshot(json!({"workspaces": [], "tabs": [], "panes": [], "layouts": []}));
    std::thread::sleep(Duration::from_secs(2));
    assert!(follows(), "{:?}", network.rows("alpha"));
    alpha.set_snapshot(snapshot(&["api", "docs", "shop"]));
    let is_back = || network.titles("alpha").contains(&"api".to_string());
    assert!(wait_until(SOON, is_back), "{:?}", network.rows("alpha"));
    assert!(!network.titles("alpha").contains(&"shop".to_string()));
    network.machines(&["open", "alpha"]);
    assert!(network.titles("alpha").contains(&"shop".to_string()));
}

#[test]
fn a_viewer_moves_on_when_its_pane_is_closed() {
    let mut network = Network::start();
    let alpha = network.add_with_server("alpha", &["api"]);
    network.machines(&["open", "alpha"]);
    let before = network.find_uuid("api");
    let mut viewer = network.view("alpha", "api");
    wait_for_viewer(&alpha);
    let mut other = snapshot(&["api"]);
    other["panes"][0]["pane_id"] = json!("w1:p7");
    alpha.set_snapshot(other);
    let _watch = network.watch();
    let has_moved = || {
        network.rows("alpha")[0]
            .command
            .ends_with("attach-pane w1:p7")
    };
    assert!(wait_until(SOON, has_moved), "{:?}", network.rows("alpha"));
    assert!(viewer.is_running(), "cmux would close the only terminal");
    assert_eq!(network.find_uuid("api"), before);
    assert_eq!(network.titles("alpha"), ["api"]);
    let created = |call: &&String| call.starts_with("rpc workspace.create");
    assert_eq!(network.changes().iter().filter(created).count(), 1);
}

#[test]
fn a_failed_retarget_does_not_strand_the_workspace_viewer() {
    let network = Network::start();
    network.default.set_snapshot(snapshot(&["api"]));
    network.machines(&["open", THIS_COMPUTER]);
    let workspace = network.find_uuid("api");

    let mut replacement = snapshot(&["api"]);
    replacement["panes"][0]["pane_id"] = json!("w1:p7");
    network.default.set_snapshot(replacement);
    network.change_cmux(|cmux| cmux["fail_times"] = json!({"respawn-pane": 2}));
    network.refuse(&["open", THIS_COMPUTER], "cmux did not start a viewer");

    network.change_cmux(|cmux| cmux["fail_times"] = json!({}));
    network.machines(&["open", THIS_COMPUTER]);
    assert_eq!(network.find_uuid("api"), workspace);
    assert!(network.rows(THIS_COMPUTER)[0]
        .command
        .ends_with("attach-pane w1:p7"));
}

#[test]
fn retargeting_a_viewer_does_not_take_focus_from_another_split() {
    let network = Network::start();
    network.default.set_snapshot(snapshot(&["api"]));
    network.machines(&["open", THIS_COMPUTER]);
    let workspace = network.find_uuid("api");
    let original =
        network.ask_cmux(&["--id-format", "both", "identify", "--workspace", &workspace]);
    let viewer = text(&original["focused"]["surface_id"]);
    let split = network.ask_cmux(&[
        "--id-format",
        "both",
        "new-split",
        "right",
        "--surface",
        &viewer,
        "--workspace",
        &workspace,
    ]);
    let local = text(&split["surface_id"]);
    network.ask_cmux(&["focus-panel", "--panel", &local, "--workspace", &workspace]);
    let focus = || {
        network.ask_cmux(&["--id-format", "both", "identify", "--workspace", &workspace])["focused"]
            ["surface_id"]
            .clone()
    };
    assert_eq!(focus(), local);

    let mut replacement = snapshot(&["api"]);
    replacement["panes"][0]["pane_id"] = json!("w1:p7");
    network.default.set_snapshot(replacement);
    network.machines(&["open", THIS_COMPUTER]);
    assert!(network.rows(THIS_COMPUTER)[0]
        .command
        .ends_with("attach-pane w1:p7"));
    assert_eq!(focus(), local);
}

#[test]
fn a_group_keeps_its_status_when_one_workspace_replaces_another() {
    let mut network = Network::start();
    network.default.set_snapshot(snapshot(&["api"]));
    network.machines(&["open", THIS_COMPUTER]);
    let before = network.find_group(THIS_COMPUTER).unwrap()["id"].clone();
    let params = json!({"title": "mine", "group_id": before, "focus": false});
    network.ask_cmux(&["rpc", "workspace.create", &params.to_string()]);
    let _watch = network.watch();
    let mut replacement = snapshot(&["api", "later"]);
    for key in ["workspaces", "tabs", "panes"] {
        replacement[key].as_array_mut().unwrap().remove(0);
    }
    network.default.set_snapshot(replacement);
    assert!(wait_until(SOON, || network.titles(THIS_COMPUTER) == ["mine", "later"]));
    network.default.stop();
    assert!(wait_until(5 * SOON, || network
        .rows(THIS_COMPUTER)
        .iter()
        .any(
            |row| row.title == "later" && row.status == "server stopped"
        )));
    assert_eq!(network.icon(THIS_COMPUTER), "wifi.slash");
    assert_eq!(network.find_group(THIS_COMPUTER).unwrap()["id"], before);
}

#[test]
fn a_cached_watch_answer_does_not_close_a_workspace_just_opened() {
    let network = Network::start();
    let server = &network.default;
    network.machines(&["open", THIS_COMPUTER]);
    let mut old = snapshot(&["home"]);
    old["workspaces"][0]["agent_status"] = json!("blocked");
    server.set_snapshot(old);
    let watch = network.watch();
    network.wait_for_state(THIS_COMPUTER, "server.rack", "blocked");
    let pid = rustix::process::Pid::from_child(&watch.0);
    let lock = File::open(network.path("state/cmux-herdr/machines.lock")).unwrap();
    flock(&lock, FlockOperation::LockExclusive).unwrap();
    kill_process(pid, Signal::STOP).unwrap();
    drop(lock);

    let mut current = snapshot(&["home", "new"]);
    server.set_snapshot(current.clone());
    network.machines(&["open", THIS_COMPUTER]);
    let opened = network.find_uuid("new");
    current["workspaces"][1]["agent_status"] = json!("working");
    server.set_snapshot(current);
    server.delay_reply("session.snapshot", Duration::from_millis(1500));
    kill_process(pid, Signal::CONT).unwrap();
    assert!(wait_until(2 * SOON, || network
        .rows(THIS_COMPUTER)
        .iter()
        .any(|row| row.title == "new" && row.status == "working")));
    assert_eq!(network.find_uuid("new"), opened);
}

#[test]
fn watch_does_not_reopen_a_group_that_the_person_closed() {
    let network = Network::start();
    network.default.set_snapshot(snapshot(&["api", "docs"]));
    network.machines(&["open", THIS_COMPUTER]);
    network.close_by_hand("api");
    network.close_by_hand("docs");
    assert!(network.find_group(THIS_COMPUTER).is_none());
    let _watch = network.watch();

    let mut replacement = snapshot(&["api", "unused", "new"]);
    for key in ["workspaces", "tabs", "panes"] {
        replacement[key].as_array_mut().unwrap().remove(1);
    }
    network.default.set_snapshot(replacement);
    assert!(wait_until(SOON, || {
        let saved = fs::read_to_string(network.path("state/cmux-herdr/machines.json")).unwrap();
        !saved.contains("\"w2\":")
    }));
    assert!(!wait_until(Duration::from_secs(3), || network
        .find_group(THIS_COMPUTER)
        .is_some()));
    network.machines(&["open", THIS_COMPUTER]);
    let mut titles = network.titles(THIS_COMPUTER);
    titles.sort();
    assert_eq!(titles, ["api", "new"]);
}

#[test]
fn a_lost_machine_keeps_its_group_and_says_why() {
    let mut network = Network::start();
    let mut alpha = network.add_with_server("alpha", &["api", "docs"]);
    let _beta = network.add_with_server("beta", &["shop"]);
    network.machines(&["open", "alpha", "beta"]);
    let _watch = network.watch();
    // The viewers use the same ssh, and one of them may be the one that started it.
    let mut viewer = network.view("alpha", "api");
    wait_for_viewer(&alpha);
    let kept = |cmux: Value| {
        let spaces = cmux["extra"].as_array().unwrap().iter();
        let names = spaces.map(|space| (space["workspace"].clone(), space["surfaces"].clone()));
        names.collect::<Vec<_>>()
    };
    let before = kept(network.read_cmux());
    for (mode, status) in [
        ("offline", "offline"),
        ("auth", "sign-in needed"),
        ("frozen", "offline"),
    ] {
        network.set_mode("alpha", mode);
        network.wait_for_state("alpha", "wifi.slash", status);
        network.wait_for_state("beta", "server.rack", "idle");
        network.set_mode("alpha", "online");
        network.wait_for_state("alpha", "server.rack", "idle");
    }
    alpha.stop();
    network.wait_for_state("alpha", "wifi.slash", "server stopped");
    let socket = network.path("ssh/alpha/work/herdr.sock");
    alpha = FakeHerdr::start(&socket, snapshot(&["api", "docs"]));
    network.wait_for_state("alpha", "server.rack", "idle");
    wait_for_viewer(&alpha);

    network.saved[0]["enabled"] = json!(false);
    network.save(&[]);
    network.wait_for_state("alpha", "wifi.slash", "turned off");
    assert_eq!(kept(network.read_cmux()), before);
    assert!(viewer.is_running());
}

#[test]
fn keys_typed_into_a_lost_machine_never_run() {
    let mut network = Network::start();
    let alpha = network.add_with_server("alpha", &["api"]);
    let beta = network.add_with_server("beta", &["shop"]);
    network.machines(&["open", "alpha", "beta"]);
    let mut on_alpha = network.view("alpha", "api");
    let mut on_beta = network.view("beta", "shop");
    wait_for_viewer(&alpha);
    wait_for_viewer(&beta);
    on_alpha.type_text("one\r");
    on_beta.type_text("two\r");
    assert!(wait_until(SOON, || typed(&alpha) == "one\r"));
    assert!(wait_until(SOON, || typed(&beta) == "two\r"));

    // The link freezes in the middle of typing, holds what it got, and thaws
    // before ssh gives up.
    network.set_mode("alpha", "frozen");
    for _ in 0..20 {
        on_alpha.type_text("rm -rf x\r");
        std::thread::sleep(Duration::from_millis(150));
    }
    network.set_mode("alpha", "online");
    wait_for_viewer(&alpha);
    assert_eq!(typed(&alpha), "one\r");

    // The link breaks off, and everybody needs a new ssh.
    let links = network.links().len();
    network.set_mode("alpha", "offline");
    let count = || network.links().iter().filter(|pid| is_running(pid)).count();
    assert!(wait_until(SOON, || count() == 1));
    for _ in 0..20 {
        on_alpha.type_text("rm -rf y\r");
        std::thread::sleep(Duration::from_millis(150));
    }
    network.set_mode("alpha", "online");
    wait_for_viewer(&alpha);
    assert!(network.links().len() > links);
    on_alpha.type_text("three\r");
    assert!(wait_until(SOON, || typed(&alpha).ends_with("three\r")));
    assert_eq!(typed(&alpha), "one\rthree\r");

    // The other machine has the same pane ids and never lost anything.
    assert_eq!(typed(&beta), "two\r");
    network.assert_local_server_untouched();
}

#[test]
fn a_machine_that_is_away_can_be_opened_and_fills_up_later() {
    let mut network = Network::start();
    let _alpha = network.add_with_server("alpha", &["api"]);
    network.set_mode("alpha", "auth");
    let output = network.run(&["machines", "open", "alpha"]);
    let said = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(said.contains("alpha: sign-in needed"), "{output:?}");
    assert_eq!(network.icon("alpha"), "wifi.slash");
    assert_eq!(network.titles("alpha"), [""; 0]);
    let _watch = network.watch();
    network.set_mode("alpha", "online");
    network.wait_for_state("alpha", "server.rack", "idle");
    assert_eq!(network.titles("alpha"), ["api"]);
}

#[test]
fn a_cmux_without_group_identities_is_left_alone() {
    for lack in ["layout", "method"] {
        let mut network = Network::start();
        let _alpha = network.add_with_server("alpha", &["api"]);
        network.change_cmux(|cmux| {
            *cmux = match lack {
                "layout" => json!({"old": true}),
                _ => json!({"fail": ["workspace.group.create"]}),
            }
        });
        for args in [&["open", "--all"][..], &["open", "alpha"], &["watch"]] {
            network.refuse(args, "0.64.23");
        }
        assert_eq!(network.changes(), [""; 0], "{lack}");
        assert_eq!(network.ssh_calls(), [Value::Null; 0]);
        assert!(!network.path("state/cmux-herdr/machines.json").exists());
    }
}

#[test]
fn a_viewer_that_cmux_does_not_start_leaves_nothing_behind() {
    // A mutation never runs twice: its answer may only be lost. 1: only the first
    // viewer, which is also the only workspace of the group then. 2: both of alpha.
    for (failures, titles) in [(1, &["docs"][..]), (2, &[])] {
        let mut network = Network::start();
        let _alpha = network.add_with_server("alpha", &["api", "docs"]);
        let _beta = network.add_with_server("beta", &["shop"]);
        network.change_cmux(|cmux| *cmux = json!({"fail_times": {"respawn-pane": failures}}));
        let output = network.run(&["machines", "open", "alpha", "beta"]);
        let error = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert!(error.contains("alpha: cmux did not start"), "{error}");
        assert!(!error.contains("attach-pane"), "{error}");
        assert_eq!(network.titles("alpha"), titles, "{failures}");
        assert_eq!(network.titles("beta"), ["shop"]);

        network.machines(&["open", "alpha", "beta"]);
        let mut rows = network.rows("alpha");
        rows.sort_by(|one, other| one.title.cmp(&other.title));
        let shown: Vec<_> = rows.iter().map(|row| row.title.as_str()).collect();
        assert_eq!(shown, ["api", "docs"]);
        assert!(rows.iter().all(|row| row.command.contains("attach-pane")));
        assert_eq!(network.icon("alpha"), "server.rack");
        assert_eq!(network.titles("beta"), ["shop"]);
    }
}

#[test]
fn names_that_are_not_certain_are_refused_before_anything_is_created() {
    let mut network = Network::start();
    let _alpha = network.add_with_server("alpha", &["api"]);
    let mut twins = [
        network::machine("twin", "one"),
        network::machine("twin", "two"),
    ];
    twins[1]["id"] = json!("id-other");
    let mut off = network::machine("off", "off");
    off["enabled"] = json!(false);
    network.save(&twins);
    network.save(&[off]);
    network.refuse(&["open", "alpha", "nowhere"], "unknown machine");
    network.refuse(&["open", "alpha", "twin"], "ambiguous");
    network.refuse(&["open", "alpha", "off"], "turned off");
    network.refuse(&["open"], "--all");
    network.refuse(&["close"], "--all");
    network.refuse(&["close", "alpha"], "not open");
    assert_eq!(network.changes(), [""; 0]);
}

#[test]
fn close_removes_only_what_the_plugin_made() {
    let mut network = Network::start();
    let _alpha = network.add_with_server("alpha", &["api", "docs", "shop"]);
    let _beta = network.add_with_server("beta", &["web"]);
    network.machines(&["open", "--all"]);
    let watch = network.watch();
    // The person opened a tab in one workspace and pinned another one.
    network.ask_cmux(&["new-surface", "--workspace", &network.find_uuid("docs")]);
    network.change_cmux(|cmux| {
        let spaces = cmux["extra"].as_array_mut().unwrap();
        let shop = spaces.iter_mut().find(|space| space["title"] == "shop");
        shop.unwrap()["pinned"] = json!(true);
    });
    // Also while the machine is away.
    network.set_mode("alpha", "offline");
    network.wait_for_state("alpha", "wifi.slash", "offline");
    let output = network.machines(&["close", "alpha"]);
    let said = String::from_utf8_lossy(&output.stdout);
    assert!(said.contains("shop") && said.contains("docs"), "{said}");
    assert_eq!(network.titles("alpha"), ["docs", "shop"]);
    assert!(network.rows("alpha")[0].command.is_empty());
    // The watch does not bring it back.
    network.set_mode("alpha", "online");
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(network.titles("alpha"), ["docs", "shop"]);
    assert_eq!(network.titles("beta"), ["web"]);
    drop(watch);

    network.machines(&["close", "--all"]);
    assert_eq!(network.find_group("beta"), None);
    assert_eq!(network.find_group(THIS_COMPUTER), None);
    let cmux = network.read_cmux();
    let left = cmux["extra"].as_array().unwrap();
    assert_eq!(left.len(), 3, "{left:#?}");
    assert!(cmux["surfaces"]["surface:1"].is_object());
}

#[test]
fn close_leaves_programs_in_restored_workspaces_and_group_headers() {
    let mut network = Network::start();
    let _alpha = network.add_with_server("alpha", &["api"]);
    let _beta = network.add_with_server("beta", &["web"]);
    network.machines(&["open", "alpha", "beta"]);
    network.ask_cmux(&["fake-restart"]);
    let api = network.find_uuid("api");
    let header = network.find_uuid("beta");
    network.change_cmux(|cmux| {
        for space in cmux["extra"].as_array_mut().unwrap() {
            if matches!(space["title"].as_str(), Some("api" | "beta")) {
                for surface in space["surfaces"].as_object_mut().unwrap().values_mut() {
                    surface["command"] = json!("vim notes.txt");
                    surface["ready"] = json!(true);
                }
            }
        }
    });
    network.machines(&["close", "alpha", "beta"]);
    assert_eq!(network.find_uuid("api"), api);
    assert_eq!(network.find_uuid("beta"), header);
    assert!(network.titles("beta").is_empty());
    assert_eq!(network.rows("alpha")[0].command, "vim notes.txt");
}

#[test]
fn local_sessions_can_be_selected_by_id_when_their_labels_match() {
    let network = Network::start();
    let socket = network.path("other.sock");
    let _other = FakeHerdr::start(&socket, snapshot(&["docs"]));
    network.machines(&["open", THIS_COMPUTER]);
    let opened = network
        .plugin(&["machines", "open", THIS_COMPUTER])
        .env("HERDR_SOCKET_PATH", socket)
        .output()
        .unwrap();
    assert!(opened.status.success(), "{opened:?}");
    let ambiguous = network.run(&["machines", "go", THIS_COMPUTER, "w1"]);
    assert!(!ambiguous.status.success());
    let error = String::from_utf8_lossy(&ambiguous.stderr);
    let (_, ids) = error.trim().split_once("use its id: ").expect(&error);
    let ids: Vec<_> = ids.split(", ").collect();
    assert_eq!(ids.len(), 2, "{error}");
    let mut selected = Vec::new();
    for id in &ids {
        network.machines(&["go", id, "w1"]);
        selected.push(network.read_cmux()["selected"].clone());
    }
    assert_ne!(selected[0], selected[1]);
    network.machines(&["close", ids[0]]);
    network.machines(&["go", ids[1], "w1"]);
    assert_eq!(network.read_cmux()["selected"], selected[1]);
}

#[test]
fn watch_learns_a_new_machine_name_without_renaming_the_cmux_group() {
    let mut network = Network::start();
    let _alpha = network.add_with_server("alpha", &["api"]);
    network.machines(&["open", "alpha"]);
    network.saved[0]["label"] = json!("omega");
    network.save(&[]);
    network.set_mode("alpha", "offline");
    let watch = network.watch();
    let can_go = || {
        network
            .run(&["machines", "go", "omega", "api"])
            .status
            .success()
    };
    let is_renamed = wait_until(SOON, can_go);
    drop(watch);
    assert!(is_renamed);
    assert!(network.find_group("alpha").is_some());
    network.refuse(&["go", "alpha", "api"], "not open");
    network.machines(&["close", "omega"]);
    assert!(network.find_group("alpha").is_none());
}

#[test]
fn go_shows_the_workspace_of_the_named_machine() {
    let mut network = Network::start();
    let _alpha = network.add_with_server("alpha", &["api", "twin", "twin"]);
    let _beta = network.add_with_server("beta", &["api-b"]);
    network.refuse(&["go", "alpha", "api"], "not open");
    network.machines(&["open", "--all"]);
    for (machine, workspace, title) in [
        ("beta", "w1", "api-b"),
        ("alpha", "w1", "api"),
        ("id-beta", "api-b", "api-b"),
        ("alpha", "api", "api"),
    ] {
        network.machines(&["go", machine, workspace]);
        assert_eq!(network.read_cmux()["selected"], network.find_uuid(title));
    }
    network.refuse(&["go", "alpha", "twin"], "ambiguous");
    network.refuse(&["go", "alpha", "shop"], "no workspace");
    network.refuse(&["go", "gamma", "api"], "not open");
    network.close_by_hand("api");
    network.refuse(&["go", "alpha", "api"], "closed");
}

#[test]
fn an_offline_machine_gets_its_viewers_back_after_cmux_restarts() {
    let mut network = Network::start();
    network.default.set_snapshot(snapshot(&["api"]));
    network.machines(&["open", THIS_COMPUTER]);
    let before = network.find_uuid("api");
    let _watch = network.watch();
    network.wait_for_state(THIS_COMPUTER, "server.rack", "idle");
    network.default.stop();
    network.wait_for_state(THIS_COMPUTER, "wifi.slash", "server stopped");
    network.ask_cmux(&["fake-restart"]);
    assert!(
        wait_until(2 * SOON, || network.rows(THIS_COMPUTER)[0]
            .command
            .ends_with("attach-pane w1:p1")),
        "{:?}",
        network.rows(THIS_COMPUTER)
    );
    let mut viewer = network.view(THIS_COMPUTER, "api");
    viewer.type_text("discard while offline\r");
    let socket = network.path("config/herdr/herdr.sock");
    let server = FakeHerdr::start(&socket, snapshot(&["api"]));
    wait_for_viewer(&server);
    viewer.type_text("after reconnect\r");
    assert!(wait_until(SOON, || typed(&server) == "after reconnect\r"));
    assert_eq!(network.find_uuid("api"), before);
}

#[test]
fn a_remote_viewer_waits_for_its_catalog_and_link_at_startup() {
    let mut network = Network::start();
    let alpha = network.add_with_server("alpha", &["api"]);
    network.machines(&["open", "alpha"]);
    let catalog = network.path("bin/herdr.machines");
    let saved = catalog.with_extension("saved");
    fs::rename(&catalog, &saved).unwrap();
    network.set_mode("alpha", "offline");
    let log = network.path("bin/herdr.log");
    let lookups = || {
        fs::read_to_string(&log)
            .unwrap_or_default()
            .lines()
            .filter(|line| line.ends_with("machine list --json"))
            .count()
    };
    let before = lookups();
    let mut viewer = network.view("alpha", "api");
    assert!(wait_until(SOON, || lookups() > before));
    assert!(
        viewer.is_running(),
        "viewer exited when the catalog was unavailable"
    );
    viewer.type_text("discard before catalog recovery\r");
    let attempts = network.ssh_calls().len();
    fs::rename(saved, catalog).unwrap();
    assert!(wait_until(SOON, || network.ssh_calls().len() > attempts));
    assert!(
        viewer.is_running(),
        "viewer exited while the link was unavailable"
    );
    viewer.type_text("discard before link recovery\r");
    network.set_mode("alpha", "online");
    wait_for_viewer(&alpha);
    viewer.type_text("after reconnect\r");
    assert!(wait_until(SOON, || typed(&alpha) == "after reconnect\r"));
    assert!(typed(&network.default).is_empty());
}

/// Herdr not answering its machine list is not proof that the machine is gone:
/// the catalog can be unreadable for a moment — Herdr itself is restarted or the
/// computer was asleep — and a viewer that ends then never comes back. It has to
/// wait for the catalog exactly as it waits for the machine behind it.
#[test]
fn a_remote_viewer_survives_a_catalog_that_cannot_be_read() {
    let mut network = Network::start();
    let alpha = network.add_with_server("alpha", &["api"]);
    network.machines(&["open", "alpha"]);
    let catalog = network.path("bin/herdr.machines");
    let saved = catalog.with_extension("saved");
    fs::rename(&catalog, &saved).unwrap();
    network.set_mode("alpha", "offline");
    let mut viewer = network.view("alpha", "api");
    // Long enough that the first lookup of the catalog is surely over: a viewer
    // that mistakes the missing list for a gone machine ends in its first turn.
    std::thread::sleep(Duration::from_secs(3));
    assert!(
        viewer.is_running(),
        "viewer ended while the catalog could not be read"
    );
    fs::rename(saved, catalog).unwrap();
    network.set_mode("alpha", "online");
    wait_for_viewer(&alpha);
    viewer.type_text("after catalog recovery\r");
    assert!(wait_until(SOON, || typed(&alpha) == "after catalog recovery\r"));
    assert!(typed(&network.default).is_empty());
}

#[test]
fn a_viewer_never_follows_its_machine_profile_into_another_session() {
    let mut network = Network::start();
    let original = network.add_with_server("alpha", &["api"]);
    network.machines(&["open", "alpha"]);
    let home = network.path("ssh/alpha");
    let replacement = FakeHerdr::start(&home.join("herdr.sock"), snapshot(&["replacement"]));
    network.saved[0]["session"] = json!("default");
    network.save(&[]);
    let mut viewer = network.view("alpha", "api");
    let was_read = || !replacement.requests("pane.get").is_empty();
    assert!(
        !wait_until(Duration::from_secs(3), was_read),
        "viewer read the replacement session"
    );
    assert!(viewer.is_running());
    viewer.type_text("discard under wrong session\r");
    network.saved[0]["session"] = json!("work");
    network.save(&[]);
    wait_for_viewer(&original);
    viewer.type_text("original session only\r");
    assert!(wait_until(SOON, || typed(&original) == "original session only\r"));
    assert!(typed(&replacement).is_empty());
}

#[test]
fn viewers_return_after_a_restart_of_cmux() {
    let mut network = Network::start();
    let _alpha = network.add_with_server("alpha", &["api", "docs"]);
    network.machines(&["open", "alpha"]);
    let before = network.rows("alpha");
    let mut watch = network.watch();
    network.wait_for_state("alpha", "server.rack", "idle");
    network.change_cmux(|cmux| cmux["down"] = json!(true));
    std::thread::sleep(Duration::from_secs(2));
    assert!(watch.0.try_wait().unwrap().is_none());
    network.change_cmux(|cmux| cmux["down"] = json!(false));
    network.ask_cmux(&["fake-restart"]);
    assert!(network
        .rows("alpha")
        .iter()
        .all(|row| row.command.is_empty()));
    let is_back = || network.rows("alpha") == before;
    assert!(wait_until(2 * SOON, is_back), "{:?}", network.rows("alpha"));
    let created = |call: &&String| call.starts_with("rpc workspace.create");
    assert_eq!(network.changes().iter().filter(created).count(), 2);

    // A program that a person started there is theirs.
    network.ask_cmux(&["fake-restart"]);
    network.change_cmux(|cmux| {
        for space in cmux["extra"].as_array_mut().unwrap() {
            for surface in space["surfaces"].as_object_mut().unwrap().values_mut() {
                // No process of this id has a terminal, so cmux cannot say it is free.
                surface["ready"] = json!(true);
            }
        }
    });
    std::thread::sleep(Duration::from_secs(3));
    assert!(network
        .rows("alpha")
        .iter()
        .all(|row| row.command.is_empty()));
}

/// Both servers have a pane w1:p1, and both viewers could stand in one workspace.
#[test]
fn a_plain_mirror_does_not_take_the_viewer_of_a_machine() {
    let mut network = Network::start();
    let _alpha = network.add_with_server("alpha", &["api"]);
    network.machines(&["open", "alpha"]);
    let before = network.rows("alpha");
    assert!(!cmux_herdr::viewers::shows_pane(
        &before[0].command,
        "w1:p1"
    ));
    let workspace = network.find_uuid("api");
    let mut mirror = network.plugin(&["mirror", "--all", "--workspace", &workspace]);
    let socket = network.path("config/herdr/herdr.sock");
    let output = mirror.env("HERDR_SOCKET_PATH", socket).output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let shown = network.read_cmux()["extra"].to_string();
    assert!(
        shown.contains(&before[0].command.replace('"', "\\\""))
            || network.rows("alpha")[0] == before[0]
    );
    assert_eq!(shown.matches("attach-pane").count(), 2, "{shown}");
    // And the watch of the machines leaves the local viewer alone.
    network.machines(&["close", "alpha"]);
    let shown = network.read_cmux()["extra"].to_string();
    assert_eq!(shown.matches("attach-pane").count(), 1, "{shown}");
    assert!(!shown.contains("--machine"), "{shown}");
}

#[test]
fn opening_again_adopts_a_viewer_in_a_pinned_workspace() {
    let network = Network::start();
    network.default.set_snapshot(snapshot(&["api"]));
    network.machines(&["open", THIS_COMPUTER]);
    let original = network.find_uuid("api");
    network.change_cmux(|cmux| {
        let spaces = cmux["extra"].as_array_mut().unwrap();
        spaces
            .iter_mut()
            .find(|space| space["title"] == "api")
            .unwrap()["pinned"] = json!(true);
    });
    network.machines(&["close", THIS_COMPUTER]);
    network.machines(&["open", THIS_COMPUTER]);
    assert_eq!(network.titles(THIS_COMPUTER), ["api"]);
    assert_eq!(network.find_uuid("api"), original);
}

#[test]
fn a_profile_with_two_sessions_gets_distinct_groups() {
    let mut network = Network::start();
    let _original = network.add_with_server("alpha", &["api"]);
    network.machines(&["open", "alpha"]);
    let original = network.find_uuid("api");
    let _other = FakeHerdr::start(&network.path("ssh/alpha/herdr.sock"), snapshot(&["docs"]));
    // A name change makes the groups easy for a person to distinguish, but only
    // the session makes the identity distinct: the profile id stays the same.
    network.saved[0]["session"] = json!("default");
    network.saved[0]["label"] = json!("beta");
    network.save(&[]);
    network.machines(&["open", "beta"]);
    assert_eq!(network.find_uuid("api"), original);
    assert_eq!(network.titles("alpha"), ["api"]);
    assert_eq!(network.titles("beta"), ["docs"]);
}

#[test]
fn watch_updates_the_group_in_an_inactive_window() {
    let mut network = Network::start();
    network.default.set_snapshot(snapshot(&["api"]));
    network.machines(&["open", THIS_COMPUTER]);
    network.change_cmux(|cmux| cmux["second_window"] = json!(true));
    let _watch = network.watch();
    network.default.stop();
    network.wait_for_state(THIS_COMPUTER, "wifi.slash", "server stopped");
}

#[test]
fn a_misplaced_workspace_never_runs_a_viewer() {
    let network = Network::start();
    network.default.set_snapshot(snapshot(&["api"]));
    network.change_cmux(|cmux| cmux["create_outside_group"] = json!(true));
    network.refuse(&["open", THIS_COMPUTER], "outside of its group");
    assert!(!network.read_cmux()["extra"].to_string().contains("api"));
    assert!(!network
        .changes()
        .iter()
        .any(|call| call.starts_with("respawn-pane")));
}

#[test]
fn watch_reads_the_new_address_of_a_machine() {
    let mut network = Network::start();
    let _original = network.add_with_server("alpha", &["api"]);
    let _replacement = network.add_with_server("beta", &["docs"]);
    network.machines(&["open", "alpha"]);
    let original = network.find_uuid("api");
    let _watch = network.watch();
    let log = network.path("bin/herdr.log");
    let lookups = || fs::read_to_string(&log).unwrap_or_default().lines().count();
    let before = lookups();
    assert!(wait_until(SOON, || lookups() > before));
    network.saved[0]["target"] = json!("beta");
    network.save(&[]);
    assert!(wait_until(3 * SOON, || network.titles("alpha") == ["docs"]));
    // The group follows the new address empty: what the old one showed is
    // closed, so the workspace of the new one is a new one.
    assert_ne!(network.find_uuid("docs"), original);
}

/// A new address in Herdr never redirects a running viewer: watch closes what
/// the old address showed and puts a viewer for the new one in its place, so
/// nothing is typed under the title of one machine into the other.
#[test]
fn a_new_address_never_redirects_the_input_of_a_viewer() {
    let mut network = Network::start();
    let alpha = network.add_with_server("alpha", &["api"]);
    let beta = network.add_with_server("beta", &["api"]);
    network.machines(&["open", "alpha"]);
    let _viewer = network.view("alpha", "api");
    wait_for_viewer(&alpha);
    let _watch = network.watch();
    network.wait_for_state("alpha", "server.rack", "idle");
    let for_alpha = || {
        network
            .rows("alpha")
            .first()
            .is_some_and(|row| row.command.contains("CMUX_HERDR_MACHINE_TARGET=alpha"))
    };
    assert!(wait_until(SOON, for_alpha), "{:?}", network.rows("alpha"));

    // Herdr saves another address for alpha: the one where beta answers.
    network.saved[0]["target"] = json!("beta");
    network.save(&[]);
    // The viewer of the old address goes, and one for the new address comes.
    let for_beta = || {
        network
            .rows("alpha")
            .first()
            .is_some_and(|row| row.command.contains("CMUX_HERDR_MACHINE_TARGET=beta"))
    };
    assert!(
        wait_until(3 * SOON, for_beta),
        "{:?}",
        network.rows("alpha")
    );
    assert_eq!(network.titles("alpha"), ["api"]);
    // What was typed into the old viewer meanwhile never reaches the new machine.
    assert!(!typed(&beta).contains("must never run"), "{}", typed(&beta));
    // The new viewer is the one that answers, and input goes to the new machine.
    let mut viewer = network.view("alpha", "api");
    wait_for_viewer(&beta);
    viewer.type_text("only beta\n");
    assert!(wait_until(SOON, || typed(&beta).contains("only beta")));
    assert!(!typed(&alpha).contains("only beta"), "{}", typed(&alpha));
}

/// The reason reaches every process, not only the one that started the ssh.
#[test]
fn a_killed_ssh_is_replaced_for_everybody() {
    let mut network = Network::start();
    let alpha = network.add_with_server("alpha", &["api"]);
    network.machines(&["open", "alpha"]);
    let _viewer = network.view("alpha", "api");
    wait_for_viewer(&alpha);
    let _watch = network.watch();
    network.wait_for_state("alpha", "server.rack", "idle");
    let links = network.links();
    kill_process(*links.last().unwrap(), Signal::KILL).unwrap();
    assert!(wait_until(SOON, || network.links().len() > links.len()));
    wait_for_viewer(&alpha);
    network.wait_for_state("alpha", "server.rack", "idle");
}

#[test]
fn watch_refuses_an_interval_that_is_not_a_number() {
    let network = Network::start();
    let output = network.run(&["machines", "watch", "--interval", "NaN"]);
    assert!(!output.status.success(), "{output:?}");
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("interval"), "{error}");
    let output = network.run(&["machines", "watch", "--interval", "inf"]);
    assert!(!output.status.success(), "{output:?}");
}

/// A stopped process that holds the record must not hang every other command.
#[test]
fn a_held_record_lock_lets_other_commands_answer() {
    let network = Network::start();
    network.default.set_snapshot(snapshot(&["api"]));
    network.machines(&["open", THIS_COMPUTER]);
    let mut watch = network.watch();
    network.wait_for_state(THIS_COMPUTER, "server.rack", "idle");
    // Hold the lock, as a frozen watch process would.
    let lock = File::open(network.path("state/cmux-herdr/machines.lock")).unwrap();
    flock(&lock, FlockOperation::LockExclusive).unwrap();
    let output = network.run(&["machines", "go", THIS_COMPUTER, "api"]);
    assert!(
        output.status.code().is_some(),
        "machines go hung on the held lock"
    );
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{output:?}");
    assert!(error.contains("holds the machine record"), "{error}");
    drop(lock);
    watch.kill();
}

/// A cmux that answers without a boot id gives no evidence of a restart. An
/// answer without one must never overwrite the boot id that was seen before,
/// or the next real restart hides behind it: a viewer that is gone would be
/// treated as a program that a person ended.
#[test]
fn a_missing_boot_id_is_no_proof_of_a_restart() {
    let network = Network::start();
    network.default.set_snapshot(snapshot(&["api"]));
    network.machines(&["open", THIS_COMPUTER]);
    let _watch = network.watch();
    network.wait_for_state(THIS_COMPUTER, "server.rack", "idle");
    // cmux answers for a while without a boot id, as one that cannot fully
    // answer `events` would. The viewer keeps running.
    network.change_cmux(|cmux| cmux["no_boot_id"] = json!(true));
    std::thread::sleep(Duration::from_secs(3));
    let record =
        || fs::read_to_string(network.path("state/cmux-herdr/machines.json")).unwrap_or_default();
    // Nothing overwrote the seen boot id, nowhere the invented "unknown".
    let saved = record();
    assert!(!saved.contains("unknown"), "{saved}");
    assert!(saved.contains("boot-0"), "{saved}");
    // The viewer stands.
    let rows = || network.rows(THIS_COMPUTER);
    assert!(rows()[0].command.contains("attach-pane"), "{:?}", rows());
}

/// A workspace that a person renamed is theirs. `machines close` must leave it,
/// even when the viewer is its only surface.
#[test]
fn close_leaves_a_workspace_that_the_person_renamed() {
    let network = Network::start();
    network.default.set_snapshot(snapshot(&["api"]));
    network.machines(&["open", THIS_COMPUTER]);
    let _watch = network.watch();
    network.wait_for_state(THIS_COMPUTER, "server.rack", "idle");
    // The person renames the workspace in cmux, and Herdr still shows "api".
    let params = json!({"workspace_id": network.find_uuid("api"), "title": "my api"});
    network.ask_cmux(&["rpc", "workspace.rename", &params.to_string()]);
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(network.titles(THIS_COMPUTER), ["my api"]);

    network.machines(&["close", THIS_COMPUTER]);
    std::thread::sleep(Duration::from_secs(2));
    // The renamed workspace stays; only the viewer in it may go.
    assert_eq!(network.titles(THIS_COMPUTER), ["my api"]);
}

/// A snapshot answer that misses rows must not look like closed workspaces:
/// what was opened stays on the screen instead of being taken away.
#[test]
fn a_partly_read_snapshot_never_closes_a_workspace() {
    let mut network = Network::start();
    let alpha = network.add_with_server("alpha", &["api", "docs"]);
    network.machines(&["open", "alpha"]);
    let _watch = network.watch();
    network.wait_for_state("alpha", "server.rack", "idle");

    // The answer names only the first workspace but still lists the tabs and
    // panes of the second: the second workspace was not closed, it was missed.
    let mut torn = snapshot(&["api", "docs"]);
    torn["workspaces"].as_array_mut().unwrap().remove(1);
    alpha.set_snapshot(torn);
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(
        network.titles("alpha"),
        ["api", "docs"],
        "{:?}",
        network.rows("alpha")
    );

    // A pane without its tab in the answer is missed the same way.
    let mut torn = snapshot(&["api", "docs"]);
    torn["tabs"].as_array_mut().unwrap().remove(1);
    alpha.set_snapshot(torn);
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(
        network.titles("alpha"),
        ["api", "docs"],
        "{:?}",
        network.rows("alpha")
    );

    // The next whole answer still keeps them; nothing was reopened.
    alpha.set_snapshot(snapshot(&["api", "docs"]));
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(
        network.titles("alpha"),
        ["api", "docs"],
        "{:?}",
        network.rows("alpha")
    );
}

/// cmux that cannot describe every surface must stop the close: what a person
/// runs next to a viewer is never closed with it, not even by mistake.
#[test]
fn an_unreadable_surface_never_closes_a_workspace() {
    let network = Network::start();
    network.default.set_snapshot(snapshot(&["api"]));
    network.machines(&["open", THIS_COMPUTER]);
    let _watch = network.watch();
    network.wait_for_state(THIS_COMPUTER, "server.rack", "idle");
    // A person opens an editor next to the viewer.
    let uuid = network.find_uuid("api");
    network.ask_cmux(&["new-surface", "--workspace", &uuid]);
    let editor = network.read_cmux();
    let space = editor["extra"].as_array().unwrap();
    let space = space.iter().find(|space| space["title"] == "api").unwrap();
    let (pane, _) = space["panes"].as_object().unwrap().iter().next().unwrap();

    // cmux answers without the surfaces of one pane — an incomplete read.
    network.change_cmux(|cmux| {
        let spaces = cmux["extra"].as_array_mut().unwrap();
        let space = spaces
            .iter_mut()
            .find(|space| space["title"] == "api")
            .unwrap();
        space["panes"][pane]
            .as_object_mut()
            .unwrap()
            .remove("surfaces");
    });

    // The close itself refuses on half an answer — and nothing is destroyed.
    let output = network.run(&["machines", "close", THIS_COMPUTER]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        error.contains("did not describe all of its workspaces"),
        "{error}"
    );
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(network.titles(THIS_COMPUTER), ["api"]);
    // Nothing was closed: neither the workspace nor the viewer surface in it.
    assert!(!network
        .changes()
        .iter()
        .any(|call| call.starts_with("close-surface") || call.contains("workspace.close")));
    // The editor of the person is still a tab of the workspace.
    let space = network.read_cmux()["extra"].as_array().unwrap().clone();
    let space = space.iter().find(|space| space["title"] == "api").unwrap();
    assert_eq!(space["surfaces"].as_object().unwrap().len(), 2, "{space:#}");
}

/// A viewer that does not start must never take a workspace of a person down
/// with it: the cleanup reads what is in it now, and force-closes only what
/// the plugin itself just made.
#[test]
fn a_failed_viewer_start_never_closes_the_tabs_of_a_person() {
    let mut network = Network::start();
    let alpha = network.add_with_server("alpha", &["api"]);
    network.machines(&["open", "alpha"]);

    // The person opened a terminal next to the viewer while it started.
    network.ask_cmux(&["new-surface", "--workspace", &network.find_uuid("api")]);

    // Herdr shows docs now, but cmux never starts its viewer. What the cleanup
    // takes away is only the empty workspace it just made — never the tabs of
    // the person next to the viewer that already runs.
    alpha.set_snapshot(snapshot(&["api", "docs"]));
    network.change_cmux(|cmux| cmux["fail_times"] = json!({"respawn-pane": 1}));
    let output = network.run(&["machines", "open", "alpha"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("cmux did not start"), "{error}");
    assert_eq!(
        network.titles("alpha"),
        ["api"],
        "{:?}",
        network.rows("alpha")
    );
    let cmux = network.read_cmux();
    let space = cmux["extra"]
        .as_array()
        .unwrap()
        .iter()
        .find(|space| space["title"] == "api")
        .unwrap();
    assert_eq!(space["surfaces"].as_object().unwrap().len(), 2, "{space:#}");
    assert!(network
        .rows("alpha")
        .iter()
        .any(|row| row.command.contains("attach-pane")));
}
