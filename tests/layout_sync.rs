//! Two-way layout sync (`cmux -> Herdr`) while the real `watch` runs between a strict
//! fake cmux 0.65.2 and a strict fake Herdr 0.9.5, plus real shells on real pseudo
//! terminals for opt-in split adoption.

use std::fs::{self, File};
use std::io::{Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::sleep;
use std::time::Duration;

use serde_json::{json, Value};

mod strict_fakes;
use strict_fakes::{
    describe, install_fake_cmux, kill_whole_tree, open_terminal, snapshot, spawn_in_terminal,
    viewer, wait_until, write_executable, FakeHerdr,
};

const SOON: Duration = Duration::from_secs(8);
const SETTLED: Duration = Duration::from_secs(5);
const PROMPT: &str = "bash-5.2$ ";

struct RunSlot;

impl Drop for RunSlot {
    fn drop(&mut self) {
        let (in_flight, free) = run_gate();
        *in_flight.lock().unwrap() -= 1;
        free.notify_one();
    }
}

fn runs_at_once() -> usize {
    std::env::var("CMUX_HERDR_TEST_RUNS_AT_ONCE")
        .ok()
        .and_then(|raw| raw.parse().ok())
        .unwrap_or(4)
}

fn run_gate() -> &'static (Mutex<usize>, Condvar) {
    static GATE: OnceLock<(Mutex<usize>, Condvar)> = OnceLock::new();
    GATE.get_or_init(|| (Mutex::new(0), Condvar::new()))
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

struct Shell {
    child: Child,
    keyboard: File,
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
        assert!(
            wait_until(Duration::from_secs(30), || read().contains(text)),
            "{}",
            read()
        );
        sleep(Duration::from_millis(200));
    }

    fn run(&mut self, command: &str) {
        write!(self.keyboard, "echo be''gun; {command}\r").unwrap();
        self.wait_for("begun");
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }

    fn tty(&self) -> String {
        let output = Command::new("ps")
            .args(["-o", "tty=", "-p", &self.pid().to_string()])
            .output()
            .unwrap();
        String::from_utf8_lossy(&output.stdout).trim().to_string()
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
    watches: Vec<Child>,
    _slot: RunSlot,
}

impl Run {
    fn start(tabs: &[(&str, Value)], cmux: Value, options: &[&str], shape: &str) -> Self {
        let mut run = Self::prepare(tabs, cmux);
        run.watch("host", options);
        assert!(run.gets(shape), "{} {}", run.shape(), run.log("host"));
        assert!(
            wait_until(SOON, || run.doctor("layout")["state"].is_string()),
            "doctor says nothing about layout: {}",
            run.doctor("layout")
        );
        run
    }

    fn prepare(tabs: &[(&str, Value)], cmux: Value) -> Self {
        let slot = take_slot();
        let temp = tempfile::tempdir().unwrap();
        let herdr = FakeHerdr::start(&temp.path().join("herdr.sock"), snapshot(tabs));
        write_executable(
            &temp.path().join("herdr"),
            "#!/bin/sh\necho \"unexpected herdr command: $*\" >&2\nexit 9\n",
        );
        install_fake_cmux(temp.path());
        fs::write(temp.path().join("cmux.json"), cmux.to_string()).unwrap();
        let run = Self {
            temp,
            herdr,
            watches: Vec::new(),
            _slot: slot,
        };
        run.fake(&["ping"]);
        run
    }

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
            .env("CMUX_HERDR_LEASE_TTL_MS", "30000")
            .env("FAKE_CMUX_LOG", root.join("cmux.log"))
            .env("FAKE_CMUX_STATE", root.join("cmux.json"));
        command
    }

    fn watch(&mut self, host: &str, options: &[&str]) {
        let log = File::create(self.temp.path().join(format!("{host}.log"))).unwrap();
        let mut command = self.plugin(host);
        command
            .args(["watch", "--interval", "0.5", "--workspace", "workspace:1"])
            .args(options)
            .stdout(Stdio::null())
            .stderr(log);
        self.watches.push(command.spawn().unwrap());
    }

    fn stop_watches(&mut self) {
        for mut watch in self.watches.drain(..) {
            kill_whole_tree(&mut watch);
        }
    }

    fn log(&self, host: &str) -> String {
        fs::read_to_string(self.temp.path().join(format!("{host}.log"))).unwrap_or_default()
    }

    fn fake(&self, arguments: &[&str]) -> String {
        let output = Command::new(self.temp.path().join("cmux"))
            .args(arguments)
            .env("FAKE_CMUX_LOG", "/dev/null")
            .env("FAKE_CMUX_STATE", self.temp.path().join("cmux.json"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "fake cmux {:?} failed: {}",
            arguments,
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    fn edit_cmux(&self, edit: impl FnOnce(&mut Value)) {
        use rustix::fs::{flock, FlockOperation};
        let path = self.temp.path().join("cmux.json");
        let lock = File::create(self.temp.path().join("cmux.json.lock")).unwrap();
        flock(&lock, FlockOperation::LockExclusive).unwrap();
        let mut state: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        edit(&mut state);
        let next = self.temp.path().join("cmux.json.edit");
        fs::write(&next, serde_json::to_vec_pretty(&state).unwrap()).unwrap();
        fs::rename(next, path).unwrap();
    }

    fn cmux(&self) -> Value {
        let bytes = fs::read(self.temp.path().join("cmux.json")).unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    fn surface_of(&self, pane_id: &str) -> Option<String> {
        let cmux = self.cmux();
        cmux["surfaces"]
            .as_object()?
            .iter()
            .find_map(|(surface_ref, surface)| {
                (viewer(surface).as_deref() == Some(pane_id)).then(|| surface_ref.clone())
            })
    }

    fn shape(&self) -> String {
        let cmux = self.cmux();
        describe(&cmux, &cmux["tree"])
    }

    fn gets(&self, shape: &str) -> bool {
        wait_until(SOON, || self.shape() == shape)
    }

    fn switch_cmux(&self, key: &str, value: Value) {
        self.fake(&["fake-switch", key, &value.to_string()]);
    }

    /// Mutations on Herdr and cmux (excluding pure reads and periodic status pills).
    fn layout_writes(&self) -> (usize, usize) {
        let herdr_writes = self.herdr.requests("tab.move").len()
            + self.herdr.requests("pane.split").len()
            + self.herdr.requests("pane.close").len()
            + self.herdr.requests("tab.close").len()
            + self.herdr.requests("layout.set_split_ratio").len();
        let calls = fs::read_to_string(self.temp.path().join("cmux.log")).unwrap_or_default();
        let is_mutation = |call: &&str| {
            !call.contains("--help")
                && (call.starts_with("new-surface")
                    || call.starts_with("new-split")
                    || call.starts_with("respawn-pane")
                    || call.starts_with("close-surface")
                    || call.starts_with("reorder-surface")
                    || call.starts_with("rename-tab")
                    || call.starts_with("resize-pane")
                    || call.contains("pane.resize"))
        };
        let cmux_writes = calls.lines().filter(is_mutation).count();
        (herdr_writes, cmux_writes)
    }

    fn assert_settled(&self) {
        sleep(Duration::from_secs(1));
        let before = (self.layout_writes(), self.shape(), self.herdr.tab_order());
        sleep(SETTLED);
        assert_eq!(
            (self.layout_writes(), self.shape(), self.herdr.tab_order()),
            before,
            "did not settle: {}",
            self.log("host")
        );
    }

    fn doctor(&self, name: &str) -> Value {
        let output = self.plugin("host").args(["doctor", "--json"]).output();
        let text = String::from_utf8_lossy(&output.unwrap().stdout).into_owned();
        let report: Value = serde_json::from_str(&text[text.find("{\n").unwrap()..]).unwrap();
        let mut checks = report["checks"].as_array().unwrap().iter();
        let found = checks.find(|check| check["name"] == name);
        found.cloned().unwrap_or_default()
    }

    fn doctor_says(&self, name: &str, text: &str) -> bool {
        let detail = || {
            self.doctor(name)["detail"]
                .as_str()
                .unwrap_or_default()
                .to_string()
        };
        wait_until(SOON, || detail().contains(text))
    }

    fn split_with_shell(&self, from_surface: &str, direction: &str, shell: &Shell) -> String {
        let reply: Value = serde_json::from_str(&self.fake(&[
            "new-split",
            direction,
            "--surface",
            from_surface,
            "--json",
        ]))
        .unwrap();
        let new_ref = reply["surface_ref"].as_str().unwrap().to_string();
        let pid = shell.pid();
        let tty = shell.tty();
        self.edit_cmux(|state| {
            state["surfaces"][&new_ref]["shell"] = json!(pid);
            state["surfaces"][&new_ref]["tty"] = json!(tty);
            state["surfaces"][&new_ref]["ready"] = json!(true);
        });
        new_ref
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        self.stop_watches();
    }
}

fn three_tabs() -> Vec<(&'static str, Value)> {
    vec![
        ("w1:t1", json!("p1")),
        ("w1:t2", json!("p2")),
        ("w1:t3", json!("p3")),
    ]
}

fn two_panes() -> Vec<(&'static str, Value)> {
    vec![("w1:t1", json!(["right", 0.5, "p1", "p2"]))]
}

#[test]
fn a_viewer_closed_by_hand_never_closes_the_herdr_pane_and_stays_hidden_until_mirror() {
    let mut run = Run::start(&three_tabs(), json!({}), &[], "p1+p2+p3");
    let surface_p2 = run.surface_of("p2").unwrap();
    run.fake(&["close-surface", "--surface", &surface_p2, "--force"]);

    assert!(
        wait_until(SOON, || run.doctor("layout")["hidden"] == json!(1)),
        "doctor did not report 1 hidden viewer: {} {}",
        run.doctor("layout"),
        run.log("host")
    );
    run.assert_settled();
    assert_eq!(run.shape(), "p1+p3");
    assert_eq!(run.herdr.requests("pane.close").len(), 0);
    assert_eq!(run.herdr.requests("tab.close").len(), 0);
    assert!(run.herdr.pane_ids().contains(&"p2".to_string()));
    assert!(run.doctor_says("layout", "1 hidden"));

    // Stop watch so a manual `mirror` can claim the workspace and bring the hidden viewer back,
    // or run `mirror` while watch is stopped, then verify watch keeps it visible!
    // Wait: let's also verify `watch --restore-hidden` or `mirror` brings it back!
    run.stop_watches();
    let mirror = run
        .plugin("host")
        .args(["mirror", "--tmux-parity", "--workspace", "workspace:1"])
        .output()
        .unwrap();
    assert!(
        mirror.status.success(),
        "{}",
        String::from_utf8_lossy(&mirror.stderr)
    );
    assert_eq!(run.shape(), "p1+p2+p3");

    run.watch("host", &[]);
    assert!(
        wait_until(SOON, || run.doctor("layout")["hidden"] == json!(0)),
        "{}",
        run.doctor("layout")
    );
    run.assert_settled();
    assert_eq!(run.shape(), "p1+p2+p3");
}

#[test]
fn no_cmux_ratios_still_syncs_layout_two_way() {
    // `--no-cmux-ratios` turns only the divider sync off. Two-way layout sync is a
    // separate feature: a viewer closed by hand must stay hidden, and a tab moved
    // in cmux must move in Herdr, exactly as without the flag.
    let run = Run::start(&three_tabs(), json!({}), &["--no-cmux-ratios"], "p1+p2+p3");
    assert!(
        run.doctor_says("layout", "two-way"),
        "layout sync silently off with --no-cmux-ratios: {}",
        run.doctor("layout")
    );

    let surface_p2 = run.surface_of("p2").unwrap();
    run.fake(&["close-surface", "--surface", &surface_p2, "--force"]);
    assert!(
        wait_until(SOON, || run.doctor("layout")["hidden"] == json!(1)),
        "the hand-closed viewer was recreated: {} {}",
        run.doctor("layout"),
        run.log("host")
    );
    assert_eq!(run.shape(), "p1+p3");
    assert!(run.herdr.pane_ids().contains(&"p2".to_string()));
    assert_eq!(run.herdr.requests("pane.close").len(), 0);

    // Move p3 before p1 in cmux -> desired Herdr order [t3, t1, t2].
    let s1 = run.surface_of("p1").unwrap();
    let s3 = run.surface_of("p3").unwrap();
    run.fake(&["reorder-surface", "--surface", &s3, "--before", &s1]);
    assert!(
        wait_until(SOON, || {
            run.herdr.tab_order() == vec!["w1:t3", "w1:t1", "w1:t2"]
        }),
        "tab order did not reach Herdr: {:?} {}",
        run.herdr.tab_order(),
        run.log("host")
    );
    run.assert_settled();
}

#[test]
fn restore_hidden_flag_on_watch_brings_back_a_hidden_viewer() {
    let mut run = Run::start(&two_panes(), json!({}), &[], "H0.50(p1,p2)");
    let surface_p2 = run.surface_of("p2").unwrap();
    run.fake(&["close-surface", "--surface", &surface_p2, "--force"]);
    assert!(wait_until(SOON, || run.doctor("layout")["hidden"] == json!(1)));
    assert_eq!(run.shape(), "p1");

    run.stop_watches();
    run.watch("host", &["--restore-hidden"]);
    assert!(
        run.gets("H0.50(p1,p2)"),
        "{} {}",
        run.shape(),
        run.log("host")
    );
    assert!(wait_until(SOON, || run.doctor("layout")["hidden"] == json!(0)));
}

#[test]
fn a_cmux_restart_or_failed_read_is_never_a_hand_close() {
    let run = Run::start(&two_panes(), json!({}), &[], "H0.50(p1,p2)");
    // 1. Failed reads never hide or close anything.
    run.switch_cmux("fail", json!(["tree"]));
    sleep(Duration::from_secs(2));
    assert_eq!(run.herdr.requests("pane.close").len(), 0);
    run.switch_cmux("fail", json!([]));
    assert!(run.gets("H0.50(p1,p2)"));
    assert_eq!(run.doctor("layout")["hidden"], json!(0));

    // 2. A cmux restart where the workspace was not yet shown (`shown: false`, so
    // `ready: false` shells) restores the viewers in place instead of hiding them,
    // AND even if a surface was lost in an unsaved cmux crash across a boot change,
    // it is recreated rather than hidden! The loss happens before the restart, as it
    // does in a real crash: afterwards the surface never existed in the new boot, so
    // no scan can mistake it for one the person closed.
    run.switch_cmux("shown", json!(false));
    run.edit_cmux(|state| {
        if let Some(tree_second) = state["tree"]["children"][1].as_str().map(str::to_string) {
            let surf = state["panes"][&tree_second]["surfaces"][0]
                .as_str()
                .unwrap()
                .to_string();
            state["panes"].as_object_mut().unwrap().remove(&tree_second);
            state["surfaces"].as_object_mut().unwrap().remove(&surf);
            let first = state["tree"]["children"][0].clone();
            state["tree"] = first;
        }
    });
    run.fake(&["fake-restart"]);
    run.switch_cmux("shown", json!(true));
    // Nothing in Herdr changes here, so `watch` notices the restart of cmux on its
    // periodic full resync (15 s) and the tab-return pause adds 2 s: recovery takes
    // about 17 s in the best case, longer on a loaded machine.
    assert!(
        wait_until(Duration::from_secs(60), || run.shape() == "H0.50(p1,p2)"),
        "crash-lost viewer after boot change was hidden instead of restored: {} {}",
        run.shape(),
        run.log("host")
    );
    assert_eq!(run.doctor("layout")["hidden"], json!(0));
    assert_eq!(run.herdr.requests("pane.close").len(), 0);
}

#[test]
fn viewer_tabs_reordered_in_cmux_move_in_herdr_without_echo() {
    let run = Run::start(&three_tabs(), json!({}), &[], "p1+p2+p3");
    // Open an unrelated user tab between p1 and p2 so interleaved private tabs are tested.
    let s1 = run.surface_of("p1").unwrap();
    let pane = run.cmux()["panes"]
        .as_object()
        .unwrap()
        .iter()
        .find_map(|(pane, row)| {
            row["surfaces"]
                .as_array()
                .unwrap()
                .iter()
                .any(|s| s.as_str() == Some(&s1))
                .then(|| pane.clone())
        })
        .unwrap();
    run.fake(&["new-surface", "--pane", &pane]);
    run.assert_settled();

    // Move p3 before p1 in cmux -> desired Herdr order [t3, t1, t2].
    let s3 = run.surface_of("p3").unwrap();
    run.fake(&["reorder-surface", "--surface", &s3, "--before", &s1]);
    assert!(
        wait_until(SOON, || {
            run.herdr.tab_order() == vec!["w1:t3", "w1:t1", "w1:t2"]
        }),
        "herdr order: {:?}, shape: {}, log: {}",
        run.herdr.tab_order(),
        run.shape(),
        run.log("host")
    );
    run.assert_settled();
    assert_eq!(run.shape(), "p3+p1+p2");

    // Forward reorder from Herdr (move w1:t2 to front, insert_index 0) updates cmux and does not echo back.
    let moves_before = run.herdr.requests("tab.move").len();
    run.herdr.move_tab("w1:t2", 0);
    assert!(
        run.gets("p2+p3+p1"),
        "cmux did not follow Herdr tab move: {} {}",
        run.shape(),
        run.log("host")
    );
    run.assert_settled();
    assert_eq!(
        run.herdr.requests("tab.move").len(),
        moves_before,
        "forward tab reorder echoed back to Herdr"
    );
}

#[test]
fn opt_in_split_creates_one_herdr_pane_keeps_focus_and_ignores_busy_or_default_splits() {
    // 1. Default (without --cmux-splits): idle shell split in cmux stays private.
    let idle_default = Shell::start();
    let mut run = Run::start(&[("w1:t1", json!("p1"))], json!({}), &[], "p1");
    let s1 = run.surface_of("p1").unwrap();
    let _private_ref = run.split_with_shell(&s1, "right", &idle_default);
    run.assert_settled();
    assert_eq!(run.herdr.requests("pane.split").len(), 0);
    assert_eq!(run.herdr.pane_ids(), vec!["p1"]);

    // 2. Restart watch with --cmux-splits: existing private split from before is NOT hijacked,
    // or let's test a fresh run with --cmux-splits for both busy and idle splits!
    run.stop_watches();
    drop(run);
    drop(idle_default);

    let mut busy_shell = Shell::start();
    busy_shell.run("sleep 30");
    let idle_shell = Shell::start();

    let run = Run::start(
        &[("w1:t1", json!("p1"))],
        json!({}),
        &["--cmux-splits"],
        "p1",
    );
    let s1 = run.surface_of("p1").unwrap();

    // Busy split is left alone.
    let _busy_ref = run.split_with_shell(&s1, "down", &busy_shell);
    sleep(Duration::from_secs(2));
    assert_eq!(
        run.herdr.requests("pane.split").len(),
        0,
        "busy shell split was turned into a Herdr pane"
    );

    // Idle split next to p1 becomes a Herdr pane in the same direction, focus unchanged in Herdr.
    let _idle_ref = run.split_with_shell(&s1, "right", &idle_shell);
    assert!(
        wait_until(SOON, || run.herdr.pane_ids().len() == 2),
        "idle split was not adopted: panes={:?} log={}",
        run.herdr.pane_ids(),
        run.log("host")
    );
    let split_reqs = run.herdr.requests("pane.split");
    assert_eq!(split_reqs.len(), 1);
    assert_eq!(split_reqs[0]["target_pane_id"], json!("p1"));
    assert_eq!(split_reqs[0]["direction"], json!("right"));
    assert_eq!(split_reqs[0]["focus"], json!(false));

    assert!(
        wait_until(SOON, || run.surface_of("p_split_2").is_some()),
        "new Herdr pane was not respawned into the cmux split: {} {}",
        run.shape(),
        run.log("host")
    );
    run.assert_settled();
    assert_eq!(run.herdr.requests("pane.split").len(), 1);
}

#[test]
fn lost_pane_split_reply_adopts_on_reread_and_never_creates_two_panes() {
    let idle_shell = Shell::start();
    let run = Run::start(
        &[("w1:t1", json!("p1"))],
        json!({}),
        &["--cmux-splits"],
        "p1",
    );
    run.herdr.lose_replies("pane.split");
    let s1 = run.surface_of("p1").unwrap();
    let _idle_ref = run.split_with_shell(&s1, "right", &idle_shell);

    assert!(
        wait_until(SOON, || run.surface_of("p_split_2").is_some()),
        "lost pane.split reply did not adopt the created Herdr pane: panes={:?} shape={} log={}",
        run.herdr.pane_ids(),
        run.shape(),
        run.log("host")
    );
    run.assert_settled();
    assert_eq!(
        run.herdr.requests("pane.split").len(),
        1,
        "repeated pane.split made two panes!"
    );
    assert_eq!(run.herdr.pane_ids().len(), 2);

    // And when the connection drops BEFORE Herdr receives pane.split, an uncertain write is never sent again.
    let second_shell = Shell::start();
    let run2 = Run::start(
        &[("w1:t1", json!("p1"))],
        json!({}),
        &["--cmux-splits"],
        "p1",
    );
    run2.herdr.drop_requests("pane.split");
    let s1 = run2.surface_of("p1").unwrap();
    let _second_ref = run2.split_with_shell(&s1, "down", &second_shell);
    assert!(wait_until(SOON, || !run2
        .herdr
        .dropped_requests("pane.split")
        .is_empty()));
    run2.herdr.pass_requests("pane.split");
    sleep(SETTLED);
    assert_eq!(run2.herdr.requests("pane.split").len(), 0);
    assert_eq!(run2.herdr.dropped_requests("pane.split").len(), 1);
}

#[test]
fn a_split_adopted_while_the_user_types_closes_its_pane_again() {
    // pane.split already ran on Herdr when the re-check finds the shell busy.
    // The pane must not stay as an orphan the projection then mirrors as a
    // viewer nobody asked for: it is closed again, and the split is left alone.
    let idle_shell = Shell::start();
    let run = Run::start(
        &[("w1:t1", json!("p1"))],
        json!({}),
        &["--cmux-splits"],
        "p1",
    );
    // The answer of pane.split names the new pane, but it is slow. In that window
    // the person starts a program: the re-check before the respawn finds the shell
    // busy and stops, and the pane that Herdr already created is closed again
    // instead of staying an orphan.
    run.herdr.delay_reply("pane.split", Duration::from_secs(3));
    let mut shell = idle_shell;
    let s1 = run.surface_of("p1").unwrap();
    let surface_ref = run.split_with_shell(&s1, "right", &shell);
    assert!(
        wait_until(SOON, || !run.herdr.requests("pane.split").is_empty()),
        "{}",
        run.log("host")
    );
    // The re-check scans the live processes and finds it busy.
    shell.run("sleep 30");
    let _ = surface_ref;

    assert!(
        wait_until(SOON, || !run.herdr.requests("pane.close").is_empty()),
        "the orphan pane was never closed: {:?} shape={} surface={:?} {}",
        run.herdr.pane_ids(),
        run.shape(),
        run.surface_of("p_split_2"),
        run.log("host")
    );
    run.assert_settled();
    assert_eq!(run.herdr.pane_ids(), vec!["p1"]);
    // The split itself stays what it was: the person's own shell, no viewer.
    assert_eq!(run.shape(), "H0.50(p1,)");
    assert!(run.surface_of("p_split_2").is_none());
    // The busy split is not probed again and again: one split, one close, then rest.
    assert_eq!(run.herdr.requests("pane.split").len(), 1);
    assert_eq!(run.herdr.requests("pane.close").len(), 1);
}

#[test]
fn a_pane_of_somebody_else_is_never_closed_after_a_lost_split_request() {
    let mut shell = Shell::start();
    let run = Run::start(
        &[("w1:t1", json!("p1"))],
        json!({}),
        &["--cmux-splits"],
        "p1",
    );
    // The request never reaches Herdr, so the plugin has created no pane at all.
    run.herdr.drop_requests("pane.split");
    let s1 = run.surface_of("p1").unwrap();
    let _surface_ref = run.split_with_shell(&s1, "right", &shell);
    assert!(
        wait_until(SOON, || !run
            .herdr
            .dropped_requests("pane.split")
            .is_empty()),
        "{}",
        run.log("host")
    );
    // Before the next look somebody else opens a pane in the same Herdr tab, and
    // the person starts a program in the cmux split.
    run.herdr
        .set_snapshot(snapshot(&[("w1:t1", json!(["right", 0.5, "p1", "p9"]))]));
    shell.run("sleep 30");
    run.assert_settled();
    assert_eq!(
        run.herdr.requests("pane.close"),
        Vec::<Value>::new(),
        "closed a pane that the plugin did not create: {}",
        run.log("host")
    );
}

/// Three viewer tabs, the ones in `older` as v0.8.x left them: cmux has the reverse order,
/// the record says otherwise.
fn three_tabs_with_older_ones(older: &[&str]) -> Run {
    let mut run = Run::start(&three_tabs(), json!({}), &[], "p1+p2+p3");
    run.assert_settled();
    run.stop_watches();

    // v0.8.x noted the order when it opened a viewer, also in a hidden workspace
    // where cmux kept the tabs in reverse. It knew neither of the two ids.
    let state_dir = run.temp.path().join("state/cmux-herdr");
    let is_record = |entry: &fs::DirEntry| {
        let name = entry.file_name().to_string_lossy().into_owned();
        name.starts_with("associations-") && name.ends_with(".json")
    };
    let mut files = fs::read_dir(state_dir).unwrap().filter_map(Result::ok);
    let record = files.find(is_record).unwrap().path();
    let mut saved: Value = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
    for (index, pane_id) in ["p1", "p2", "p3"].iter().enumerate() {
        let entry = saved["mirrors"][*pane_id].as_object_mut().unwrap();
        if older.contains(pane_id) {
            entry.remove("terminal_id");
            entry.remove("cmux_boot_id");
        }
        entry.insert("tab_index".into(), json!(index));
    }
    fs::write(&record, serde_json::to_vec(&saved).unwrap()).unwrap();
    let [s1, s2, s3] = ["p1", "p2", "p3"].map(|pane_id| run.surface_of(pane_id).unwrap());
    run.fake(&["reorder-surface", "--surface", &s2, "--before", &s1]);
    run.fake(&["reorder-surface", "--surface", &s3, "--before", &s2]);
    assert_eq!(run.shape(), "p3+p2+p1");
    run
}

#[test]
fn viewer_tabs_of_an_older_version_get_the_herdr_order_and_never_change_it() {
    let mut run = three_tabs_with_older_ones(&["p1", "p2", "p3"]);

    run.watch("host", &[]);
    assert!(
        run.gets("p1+p2+p3"),
        "cmux: {}, Herdr: {:?}, {}",
        run.shape(),
        run.herdr.tab_order(),
        run.log("host")
    );
    run.assert_settled();
    assert_eq!(run.herdr.tab_order(), ["w1:t1", "w1:t2", "w1:t3"]);
    assert_eq!(run.herdr.requests("tab.move").len(), 0);
}

#[test]
fn a_mirror_of_one_tab_does_not_make_the_order_of_an_older_version_valid() {
    let mut run = three_tabs_with_older_ones(&["p2", "p3"]);

    // With a tab `mirror` looks at that tab only. This version already noted that one, so
    // only the two others still show that the order is not to be trusted.
    let output = run
        .plugin("host")
        .args(["mirror", "--workspace", "workspace:1", "--tab", "w1:t1"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    run.watch("host", &[]);
    assert!(
        run.gets("p1+p2+p3"),
        "cmux: {}, Herdr: {:?}, {}",
        run.shape(),
        run.herdr.tab_order(),
        run.log("host")
    );
    run.assert_settled();
    assert_eq!(run.herdr.tab_order(), ["w1:t1", "w1:t2", "w1:t3"]);
    assert_eq!(run.herdr.requests("tab.move").len(), 0);
}

#[test]
fn changes_on_both_sides_at_once_herdr_wins_conflicts_and_independent_changes_both_apply() {
    // 1. Order conflict: Herdr reorders [t2, t1, t3] while cmux reorders [t3, t1, t2] -> Herdr wins.
    let run = Run::start(&three_tabs(), json!({}), &[], "p1+p2+p3");
    let s1 = run.surface_of("p1").unwrap();
    let s3 = run.surface_of("p3").unwrap();
    let mut conflict_snap = snapshot(&[
        ("w1:t2", json!("p2")),
        ("w1:t1", json!("p1")),
        ("w1:t3", json!("p3")),
    ]);
    // Keep original tab numbers
    conflict_snap["tabs"][0]["number"] = json!(2);
    conflict_snap["tabs"][1]["number"] = json!(1);
    conflict_snap["tabs"][2]["number"] = json!(3);
    run.herdr.set_snapshot(conflict_snap);
    run.fake(&["reorder-surface", "--surface", &s3, "--before", &s1]);

    assert!(
        run.gets("p2+p1+p3"),
        "Herdr did not win order conflict: {} {}",
        run.shape(),
        run.log("host")
    );
    run.assert_settled();
    assert_eq!(run.herdr.requests("tab.move").len(), 0);

    // 2. Independent changes at the same moment: cmux reorders tabs [t3, t2, t1] while Herdr splits p1 -> both apply!
    let s2 = run.surface_of("p2").unwrap();
    let s3 = run.surface_of("p3").unwrap();
    run.fake(&["reorder-surface", "--surface", &s3, "--before", &s2]);
    let split_snap = snapshot(&[
        ("w1:t2", json!("p2")),
        ("w1:t1", json!(["right", 0.5, "p1", "p4"])),
        ("w1:t3", json!("p3")),
    ]);
    run.herdr.set_snapshot(split_snap);
    run.herdr.publish(
        "pane.created",
        json!({"pane": {"pane_id": "p4", "tab_id": "w1:t1", "workspace_id": "w1"}}),
    );

    assert!(
        wait_until(SOON, || {
            run.herdr.tab_order() == vec!["w1:t3", "w1:t2", "w1:t1"]
        }),
        "independent cmux reorder was lost: {:?}",
        run.herdr.tab_order()
    );
    assert!(
        run.gets("H0.50(p3+p2+p1,p4)"),
        "independent Herdr split + cmux reorder did not converge: {} {}",
        run.shape(),
        run.log("host")
    );
    run.assert_settled();
}

#[test]
fn older_cmux_or_herdr_and_two_watches_behave_safely() {
    // 1. Older cmux ("old": true) turns off two-way layout sync with one plain doctor line.
    let run_old = Run::start(&two_panes(), json!({"old": true}), &[], "H0.50(p1,p2)");
    assert!(
        run_old.doctor_says("layout", "does not report its layout"),
        "{}",
        run_old.doctor("layout")
    );
    assert_eq!(run_old.herdr.requests("tab.move").len(), 0);

    // 2. Older Herdr refusing tab.move turns off layout sync with one plain doctor line.
    let mut run = Run::start(&three_tabs(), json!({}), &[], "p1+p2+p3");
    run.watch("second", &[]);
    assert!(
        wait_until(SOON, || run.log("second").contains("another cmux-herdr")),
        "{}",
        run.log("second")
    );
    // Close p3 by hand while two watches run: only the lease holder acts, p3 stays hidden.
    let s3 = run.surface_of("p3").unwrap();
    run.fake(&["close-surface", "--surface", &s3, "--force"]);
    assert!(wait_until(SOON, || run.doctor("layout")["hidden"] == json!(1)));
    run.assert_settled();
    assert_eq!(run.shape(), "p1+p2");
    assert_eq!(run.herdr.requests("pane.close").len(), 0);

    // Older Herdr refuses tab.move:
    run.herdr.refuse(
        "tab.move",
        "invalid_request",
        "invalid request: unknown variant `tab.move`, expected one of ...",
    );
    let s1 = run.surface_of("p1").unwrap();
    let s2 = run.surface_of("p2").unwrap();
    run.fake(&["reorder-surface", "--surface", &s2, "--before", &s1]);
    assert!(
        run.doctor_says("layout", "Herdr cannot"),
        "{}",
        run.doctor("layout")
    );
    run.assert_settled();
    assert_eq!(run.herdr.requests("tab.move").len(), 1);
}

#[test]
fn stale_saved_state_with_reused_pane_id_updates_terminal_id_without_pushing_stale_cmux_layout() {
    let mut r = Run::prepare(&[("w1:t1", json!("p1")), ("w1:t2", json!("p2"))], json!({}));
    r.watch("host", &[]);
    assert!(r.gets("p1+p2"));
    assert!(wait_until(SOON, || r.doctor("layout")["state"].is_string()));
    let s1 = r.surface_of("p1").unwrap();
    let s2 = r.surface_of("p2").unwrap();
    r.stop_watches();

    let state_dir = r.temp.path().join("state/cmux-herdr");
    let assoc_path = fs::read_dir(&state_dir)
        .unwrap()
        .filter_map(Result::ok)
        .find(|e| e.file_name().to_string_lossy().starts_with("associations-"))
        .unwrap()
        .path();
    let mut saved: Value = serde_json::from_slice(&fs::read(&assoc_path).unwrap()).unwrap();
    saved["mirrors"]["p1"]["terminal_id"] = json!("term_from_before_crash");
    fs::write(&assoc_path, serde_json::to_vec(&saved).unwrap()).unwrap();

    r.fake(&["reorder-surface", "--surface", &s2, "--before", &s1]);
    r.watch("host", &[]);
    // Because terminal_id changed, LayoutSync refuses to push stale cmux reorder into Herdr
    // (0 `tab.move` requests) and refreshes `terminal_id` to match Herdr.
    assert!(
        wait_until(SOON, || {
            let saved: Value = serde_json::from_slice(&fs::read(&assoc_path).unwrap()).unwrap();
            saved["mirrors"]["p1"]["terminal_id"] == json!("term_p1")
        }),
        "terminal_id was not refreshed: {}",
        r.log("host")
    );
    r.assert_settled();
    assert_eq!(
        r.herdr.requests("tab.move").len(),
        0,
        "stale saved state with mismatched terminal_id pushed tab.move into reused pane"
    );
}
