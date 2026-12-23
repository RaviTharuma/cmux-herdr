//! Divider sizes in both directions while the real `watch` runs between a strict fake
//! cmux 0.65.2 and a strict fake Herdr 0.9.5. Both fakes answer a write like the real
//! tools: Herdr sends an event for every one, cmux shows the old value for a while.

use std::fs::{self, File};
use std::process::{Child, Command, Stdio};
use std::thread::sleep;
use std::time::Duration;

use serde_json::{json, Value};

mod strict_fakes;
use strict_fakes::{
    describe, install_fake_cmux, snapshot, wait_until, write_executable, FakeHerdr,
};

/// Below the 15 s periodic resync of `watch`.
const SOON: Duration = Duration::from_secs(8);
/// Longer than any echo, and longer than `watch` waits for cmux to show a write.
const SETTLED: Duration = Duration::from_secs(5);
const ROOT: &[bool] = &[];

struct Run {
    temp: tempfile::TempDir,
    herdr: FakeHerdr,
    watches: Vec<Child>,
}

impl Run {
    /// Start a `watch` and wait until cmux has this shape.
    fn start(tabs: &[(&str, Value)], cmux: Value, options: &[&str], shape: &str) -> Self {
        let mut run = Self::prepare(tabs, cmux);
        run.watch("host", options);
        assert!(run.gets(shape), "{} {}", run.shape(), run.log("host"));
        assert!(
            wait_until(SOON, || run.doctor()["state"].is_string()),
            "doctor says nothing about dividers: {}",
            run.doctor()
        );
        run
    }

    fn prepare(tabs: &[(&str, Value)], cmux: Value) -> Self {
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
        };
        // The fake adds the rest of its state.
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

    fn log(&self, host: &str) -> String {
        fs::read_to_string(self.temp.path().join(format!("{host}.log"))).unwrap_or_default()
    }

    /// Something that only the cmux app does.
    fn fake(&self, arguments: &[&str]) {
        let status = Command::new(self.temp.path().join("cmux"))
            .args(arguments)
            .stdout(Stdio::null())
            .env("FAKE_CMUX_LOG", "/dev/null")
            .env("FAKE_CMUX_STATE", self.temp.path().join("cmux.json"))
            .status();
        assert!(status.unwrap().success());
    }

    /// The mouse on the cmux divider in front of this viewer.
    fn drag_in_cmux(&self, pane_id: &str, ratio: f64) {
        self.fake(&["fake-drag", pane_id, &ratio.to_string()]);
    }

    fn cmux(&self) -> Value {
        let bytes = fs::read(self.temp.path().join("cmux.json")).unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    fn shape(&self) -> String {
        let cmux = self.cmux();
        describe(&cmux, &cmux["tree"])
    }

    fn gets(&self, shape: &str) -> bool {
        wait_until(SOON, || self.shape() == shape)
    }

    /// Set a switch of the fake cmux. No plugin command may run at that moment, so it
    /// takes the lock that the fake takes.
    fn switch_cmux(&self, key: &str, value: Value) {
        self.fake(&["fake-switch", key, &value.to_string()]);
    }

    /// How often the plugin moved a divider: in Herdr, and in cmux.
    fn writes(&self) -> (usize, usize) {
        let calls = fs::read_to_string(self.temp.path().join("cmux.log")).unwrap_or_default();
        let is_resize =
            |call: &&str| call.starts_with("resize-pane") || call.contains("pane.resize");
        (
            self.herdr.requests("layout.set_split_ratio").len(),
            calls.lines().filter(is_resize).count(),
        )
    }

    /// Nobody writes any more.
    fn assert_settled(&self) {
        // The echo of the last write may still be on its way.
        sleep(Duration::from_secs(1));
        let before = (self.writes(), self.shape());
        sleep(SETTLED);
        assert_eq!(
            (self.writes(), self.shape()),
            before,
            "{}",
            self.log("host")
        );
    }

    fn herdr_gets(&self, tab_id: &str, path: &[bool], ratio: f64) -> bool {
        wait_until(SOON, || {
            (self.herdr.ratio(tab_id, path) - ratio).abs() < 0.001
        })
    }

    fn doctor(&self) -> Value {
        let output = self.plugin("host").args(["doctor", "--json"]).output();
        let text = String::from_utf8_lossy(&output.unwrap().stdout).into_owned();
        let report: Value = serde_json::from_str(&text[text.find("{\n").unwrap()..]).unwrap();
        let mut checks = report["checks"].as_array().unwrap().iter();
        let found = checks.find(|check| check["name"] == "dividers");
        found.cloned().unwrap_or_default()
    }

    fn doctor_says(&self, text: &str) -> bool {
        let detail = || {
            self.doctor()["detail"]
                .as_str()
                .unwrap_or_default()
                .to_string()
        };
        wait_until(SOON, || detail().contains(text))
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        for watch in &mut self.watches {
            let _ = watch.kill();
            let _ = watch.wait();
        }
    }
}

fn two_panes() -> Vec<(&'static str, Value)> {
    vec![("w1:t1", json!(["right", 0.5, "p1", "p2"]))]
}

fn three_panes() -> Vec<(&'static str, Value)> {
    let tree = json!(["right", 0.5, "p1", ["down", 0.4, "p2", "p3"]]);
    vec![("w1:t1", tree)]
}

#[test]
fn a_divider_moved_in_cmux_moves_in_herdr_and_then_nobody_writes() {
    let run = Run::start(&three_panes(), json!({}), &[], "H0.50(p1,V0.40(p2,p3))");
    let (_, resizes) = run.writes();
    run.drag_in_cmux("p2", 0.7);
    assert!(run.herdr_gets("w1:t1", ROOT, 0.7), "{}", run.log("host"));
    run.assert_settled();
    run.drag_in_cmux("p3", 0.25);
    assert!(
        run.herdr_gets("w1:t1", &[true], 0.25),
        "{}",
        run.log("host")
    );
    run.assert_settled();
    // The cmux side was right already.
    assert_eq!(run.writes(), (2, resizes));
    assert_eq!(run.shape(), "H0.70(p1,V0.25(p2,p3))");
    assert_eq!(run.doctor()["state"], "both_ways", "{}", run.doctor());
}

#[test]
fn a_late_cmux_does_not_undo_a_herdr_drag() {
    for slow_ms in [0, 900, 3000] {
        let cmux = json!({ "slow_ms": slow_ms });
        let run = Run::start(&two_panes(), cmux, &[], "H0.50(p1,p2)");
        run.assert_settled();
        // Herdr sends an event for every step of the mouse, and the mouse turns round.
        for step in (51..=80).chain((50..80).rev()) {
            run.herdr.drag("w1:t1", ROOT, f64::from(step) / 100.0);
            sleep(Duration::from_millis(25));
        }
        sleep(Duration::from_millis(500));
        run.herdr.drag("w1:t1", ROOT, 0.35);
        sleep(Duration::from_millis(700));
        // The drag is followed before it is over: a watcher that never moves
        // the divider fails here, not only in the count of its writes.
        assert!(
            wait_until(SETTLED, || {
                let ratio = run
                    .shape()
                    .trim_start_matches('H')
                    .split('(')
                    .next()
                    .and_then(|ratio| ratio.parse::<f64>().ok());
                ratio.is_some_and(|ratio| (ratio - 0.5).abs() > 0.05)
            }),
            "{slow_ms}: the drag was never followed: {}",
            run.shape()
        );
        run.herdr.drag("w1:t1", ROOT, 0.5);
        assert!(run.gets("H0.50(p1,p2)"), "{slow_ms}: {}", run.shape());
        run.assert_settled();
        assert_eq!(run.shape(), "H0.50(p1,p2)", "{slow_ms}");
        assert_eq!(run.herdr.ratio("w1:t1", ROOT), 0.5);
        let (to_herdr, to_cmux) = run.writes();
        assert_eq!(
            to_herdr, 0,
            "{slow_ms}: an old picture was taken for a drag"
        );
        assert!(to_cmux < 30, "60 steps led to {to_cmux} calls");
    }
}

/// True when this sentinel file of the one-shot write gate exists.
fn gate_is(run: &Run, name: &str, stage: &str) -> bool {
    run.temp
        .path()
        .join(format!("{name}.{stage}"))
        .exists()
}

fn wait_gate(run: &Run, name: &str, stage: &str) -> bool {
    wait_until(SOON, || gate_is(run, name, stage))
}

#[test]
fn a_write_that_herdr_has_left_behind_is_not_sent() {
    // cmux answers a resize slowly. While the plugin waits for the answer of a
    // projection for 0.7, Herdr moves back to 0.5. The write for 0.7 is already
    // on its way and lands, but the end state is 0.5: no write may put back a
    // ratio Herdr has left behind. The one-shot gate of the fake cmux orders
    // the three acts exactly instead of racing wall clocks: the drag back
    // provably happens while the write is in flight, and the write provably
    // lands before the end state is judged.
    let cmux = json!({ "gate": { "resize-pane": "write-gate" } });
    let run = Run::start(&two_panes(), cmux, &[], "H0.50(p1,p2)");
    run.assert_settled();
    let before = run.writes();
    run.herdr.drag("w1:t1", ROOT, 0.7);
    // The projection reads 0.7 and starts the write; the gate holds it in flight.
    assert!(
        wait_gate(&run, "write-gate", "entered"),
        "the write never started: {}",
        run.log("host")
    );
    assert!(run.writes().1 > before.1, "no resize call in flight");
    run.herdr.drag("w1:t1", ROOT, 0.5);
    // Now let the write for 0.7 land, provably before anything is judged.
    fs::write(run.temp.path().join("write-gate.release"), "").unwrap();
    assert!(
        wait_gate(&run, "write-gate", "done"),
        "the write never landed: {}",
        run.log("host")
    );
    // The watch sees the landed 0.7 and brings cmux back to what Herdr says.
    assert!(
        run.gets("H0.50(p1,p2)"),
        "{} {}",
        run.shape(),
        run.log("host")
    );
    run.assert_settled();
    assert_eq!(run.shape(), "H0.50(p1,p2)");
    assert_eq!(run.herdr.ratio("w1:t1", ROOT), 0.5);
    assert_eq!(run.writes().0, 0, "an old picture was taken for a drag");
}

#[test]
fn herdr_wins_the_same_divider_and_different_ones_both_count() {
    let run = Run::start(&three_panes(), json!({}), &[], "H0.50(p1,V0.40(p2,p3))");
    // Without an event only the look at cmux can find out that both moved.
    run.herdr.set_snapshot(snapshot(&[(
        "w1:t1",
        json!(["right", 0.3, "p1", ["down", 0.4, "p2", "p3"]]),
    )]));
    run.drag_in_cmux("p2", 0.8);
    assert!(run.gets("H0.30(p1,V0.40(p2,p3))"), "{}", run.shape());
    assert_eq!(run.writes().0, 0);

    run.drag_in_cmux("p3", 0.6);
    run.herdr.drag("w1:t1", ROOT, 0.45);
    assert!(run.gets("H0.45(p1,V0.60(p2,p3))"), "{}", run.shape());
    assert!(run.herdr_gets("w1:t1", &[true], 0.6));
    run.assert_settled();
    assert_eq!(run.writes().0, 1);
}

#[test]
fn only_a_divider_between_the_same_panes_goes_back() {
    let tabs = [
        ("w1:t1", json!(["right", 0.3, "p1", "p2"])),
        ("w1:t2", json!(["right", 0.6, "q1", "q2"])),
    ];
    // q2 stands between p1 and p2, so that divider has no partner in Herdr.
    let run = Run::start(&tabs, json!({}), &[], "H0.30(H0.60(p1+q1,q2),p2)");
    assert!(
        run.doctor_says("1 goes only from Herdr to cmux"),
        "{}",
        run.doctor()
    );
    run.drag_in_cmux("p2", 0.8);
    run.drag_in_cmux("q2", 0.4);
    assert!(
        run.herdr_gets("w1:t2", ROOT, 0.4),
        "{} {} {}",
        run.shape(),
        run.doctor(),
        run.log("host")
    );
    run.assert_settled();
    assert_eq!(run.writes().0, 1);
    assert!((run.herdr.ratio("w1:t1", ROOT) - 0.3).abs() < 0.001);

    // A pane that a person opened between the viewers belongs to no Herdr split.
    run.fake(&["new-split", "right", "--surface", "surface:1"]);
    run.drag_in_cmux("q2", 0.7);
    assert!(
        run.doctor_says("2 go only from Herdr to cmux"),
        "{}",
        run.doctor()
    );
    run.assert_settled();
    assert_eq!(run.writes().0, 1);
}

#[test]
fn a_cmux_that_cannot_tell_is_not_a_change() {
    let run = Run::start(&two_panes(), json!({}), &[], "H0.50(p1,p2)");
    run.switch_cmux("dock", json!(true));
    assert!(run.doctor_says("Dock"), "{}", run.doctor());
    run.drag_in_cmux("p2", 0.65);
    run.assert_settled();
    assert_eq!(run.writes().0, 0);
    run.switch_cmux("dock", json!(false));
    assert!(run.herdr_gets("w1:t1", ROOT, 0.65), "{}", run.log("host"));

    run.switch_cmux("fail", json!(["tree"]));
    run.drag_in_cmux("p2", 0.4);
    run.assert_settled();
    assert_eq!(run.writes().0, 1);
    run.switch_cmux("fail", json!([]));
    assert!(run.herdr_gets("w1:t1", ROOT, 0.4), "{}", run.log("host"));
    run.assert_settled();
    assert_eq!(run.writes().0, 2);
}

#[test]
fn an_older_tool_turns_the_way_back_off_with_one_line() {
    let run = Run::start(&two_panes(), json!({"old": true}), &[], "H0.50(p1,p2)");
    assert!(
        run.doctor_says("does not report its layout"),
        "{}",
        run.doctor()
    );
    run.herdr.drag("w1:t1", ROOT, 0.7);
    assert!(run.gets("H0.70(p1,p2)"), "{}", run.shape());
    run.assert_settled();
    assert_eq!(run.writes().0, 0);

    let run = Run::start(&two_panes(), json!({}), &[], "H0.50(p1,p2)");
    run.herdr.refuse(
        "layout.set_split_ratio",
        "invalid_request",
        "invalid request: unknown variant `layout.set_split_ratio`, expected one of ...",
    );
    run.drag_in_cmux("p2", 0.65);
    assert!(
        run.doctor_says("Herdr cannot move a divider"),
        "{}",
        run.doctor()
    );
    run.drag_in_cmux("p2", 0.75);
    run.assert_settled();
    assert_eq!(run.writes().0, 1);
    let log = run.log("host");
    assert_eq!(log.matches("cannot move a divider").count(), 1, "{log}");
}

#[test]
fn an_empty_cmux_reply_is_not_resized_again() {
    let run = Run::start(
        &two_panes(),
        json!({ "slow_ms": 3000 }),
        &[],
        "H0.50(p1,p2)",
    );
    // Real cmux applies the resize before it answers: an empty reply is the
    // answer that got lost, and the divider DID move. A relative resize must
    // never be sent again on a guess: a second one moves it twice as far.
    // The first two replies are lost, and cmux shows the position from before
    // each move for some seconds. The projection that the second drag causes
    // is the one Astra described: cmux still shows the old geometry.
    run.switch_cmux("empty_resize_reply", json!(2));
    run.herdr.drag("w1:t1", ROOT, 0.65);
    assert!(
        wait_until(SOON, || run.writes().1 == 1),
        "no resize happened"
    );
    run.herdr.drag("w1:t1", ROOT, 0.80);
    assert!(run.gets("H0.80(p1,p2)"), "{}", run.shape());
    // One resize per drag, never a repeat of one whose answer was lost. The
    // divider is exactly where the second drag put it: repeating the first
    // resize on the stale geometry would have moved it twice as far.
    assert_eq!(run.writes().1, 2, "{}", run.log("host"));
    assert_eq!(run.shape(), "H0.80(p1,p2)");
}

#[test]
fn a_stale_read_after_two_fast_drags_is_not_a_drag_back() {
    // cmux shows the position from before a resize for some seconds. Two fast
    // drags mean two moves inside that window: the stale read can be from
    // before the FIRST one, and must still be known as old, not as the mouse
    // pulling the divider back to where it started.
    let run = Run::start(
        &two_panes(),
        json!({ "slow_ms": 5000 }),
        &[],
        "H0.50(p1,p2)",
    );
    run.herdr.drag("w1:t1", ROOT, 0.65);
    assert!(
        wait_until(SOON, || run.writes().1 == 1),
        "no resize happened"
    );
    run.herdr.drag("w1:t1", ROOT, 0.80);
    assert!(run.gets("H0.80(p1,p2)"), "{}", run.shape());
    run.assert_settled();
    // No write to Herdr: the 0.50 that cmux kept showing was never a user drag.
    assert_eq!(run.writes().0, 0, "{}", run.log("host"));
    assert!((run.herdr.ratio("w1:t1", ROOT) - 0.8).abs() < 0.001);
}

#[test]
fn a_lost_answer_is_looked_up_and_not_sent_again() {
    let run = Run::start(&two_panes(), json!({}), &[], "H0.50(p1,p2)");
    run.herdr.lose_replies("layout.set_split_ratio");
    run.drag_in_cmux("p2", 0.65);
    assert!(run.herdr_gets("w1:t1", ROOT, 0.65));
    run.assert_settled();
    assert_eq!(run.writes().0, 1);
    assert_eq!(run.shape(), "H0.65(p1,p2)");
}

#[test]
fn an_uncertain_write_that_herdr_never_saw_is_not_sent_again() {
    let run = Run::start(&two_panes(), json!({}), &[], "H0.50(p1,p2)");
    // The connection dies before Herdr acts: the ratio stays at 0.50 there.
    run.herdr.drop_requests("layout.set_split_ratio");
    run.drag_in_cmux("p2", 0.65);
    // The first write attempt goes out and dies on the wire.
    assert!(
        wait_until(SOON, || !run
            .herdr
            .dropped_requests("layout.set_split_ratio")
            .is_empty()),
        "no write was ever attempted: {}",
        run.log("host")
    );
    // Herdr never applied it: the ratio stays. The plugin cannot know the
    // outcome and must not send it again, not even after writes work again:
    // when the first one did land, a second one types the command twice.
    run.herdr.pass_requests("layout.set_split_ratio");
    sleep(SETTLED);
    sleep(SETTLED);
    let landed = run.herdr.requests("layout.set_split_ratio").len();
    let dropped = run.herdr.dropped_requests("layout.set_split_ratio").len();
    assert_eq!(
        (landed, dropped),
        (0, 1),
        "the uncertain write was sent again: {}",
        run.log("host")
    );
    assert_eq!(run.herdr.ratio("w1:t1", ROOT), 0.5);
}

#[test]
fn after_a_restart_of_either_side_herdr_wins() {
    let mut run = Run::start(&two_panes(), json!({}), &[], "H0.50(p1,p2)");
    run.assert_settled();
    // cmux comes back with the ratio from its last saved session.
    run.drag_in_cmux("p2", 0.5);
    // A tab that nobody has seen yet runs no shell, so its viewer can start there.
    run.switch_cmux("shown", json!(false));
    run.fake(&["fake-restart-with", "0.8"]);
    run.switch_cmux("shown", json!(true));
    assert!(
        run.gets("H0.50(p1,p2)"),
        "{} {}",
        run.shape(),
        run.log("host")
    );
    assert_eq!(run.writes().0, 0);
    run.drag_in_cmux("p2", 0.6);
    assert!(run.herdr_gets("w1:t1", ROOT, 0.6), "{}", run.log("host"));

    // So does Herdr, and somebody moved the divider in cmux meanwhile.
    run.herdr.stop();
    sleep(Duration::from_secs(1));
    run.drag_in_cmux("p2", 0.2);
    let socket = run.temp.path().join("herdr.sock");
    run.herdr = FakeHerdr::start(
        &socket,
        snapshot(&[("w1:t1", json!(["right", 0.6, "p1", "p2"]))]),
    );
    let late = wait_until(Duration::from_secs(20), || run.shape() == "H0.60(p1,p2)");
    assert!(late, "{} {}", run.shape(), run.log("host"));
    run.assert_settled();
    assert_eq!(run.writes().0, 0, "the new Herdr has got a ratio");
}

#[test]
fn zoom_is_no_resize() {
    let run = Run::start(&three_panes(), json!({}), &[], "H0.50(p1,V0.40(p2,p3))");
    let before = run.writes();
    let mut zoomed = snapshot(&three_panes());
    zoomed["layouts"][0]["zoomed"] = json!(true);
    let layout = zoomed["layouts"][0].clone();
    run.herdr.set_snapshot(zoomed);
    run.herdr
        .publish("layout.updated", json!({ "layout": layout }));
    run.assert_settled();
    assert_eq!(run.writes(), before);
    run.drag_in_cmux("p3", 0.7);
    assert!(run.herdr_gets("w1:t1", &[true], 0.7));
}

#[test]
fn a_hidden_workspace_is_followed_slowly_and_one_without_size_not_at_all() {
    let cmux = json!({"shown": false, "container": [0.0, 0.0]});
    let run = Run::start(
        &[("w1:t1", json!(["right", 0.3, "p1", "p2"]))],
        cmux,
        &[],
        "H0.50(p1,p2)",
    );
    run.assert_settled();
    assert_eq!(run.writes(), (0, 0));
    run.switch_cmux("container", json!([1200.0, 800.0]));
    run.switch_cmux("shown", json!(true));
    let late = wait_until(Duration::from_secs(20), || run.shape() == "H0.30(p1,p2)");
    assert!(late, "{}", run.shape());
    run.switch_cmux("shown", json!(false));
    run.drag_in_cmux("p2", 0.95);
    let is_there = || (run.herdr.ratio("w1:t1", ROOT) - 0.9).abs() < 0.001;
    assert!(wait_until(Duration::from_secs(15), is_there));
    run.assert_settled();
    assert_eq!(run.writes().0, 1);
}

#[test]
fn the_flag_keeps_cmux_dividers_out_of_herdr() {
    let flag = ["--no-cmux-ratios"];
    let run = Run::start(&two_panes(), json!({}), &flag, "H0.50(p1,p2)");
    assert!(run.doctor_says("--no-cmux-ratios"), "{}", run.doctor());
    run.drag_in_cmux("p2", 0.7);
    run.assert_settled();
    assert_eq!(run.writes().0, 0);
    run.herdr.drag("w1:t1", ROOT, 0.4);
    assert!(run.gets("H0.40(p1,p2)"), "{}", run.shape());
}

#[test]
fn of_two_watches_only_one_moves_a_divider() {
    let mut run = Run::start(&two_panes(), json!({}), &[], "H0.50(p1,p2)");
    run.watch("second", &[]);
    let waits = || run.log("second").contains("another cmux-herdr");
    assert!(wait_until(SOON, waits), "{}", run.log("second"));
    run.drag_in_cmux("p2", 0.7);
    assert!(run.herdr_gets("w1:t1", ROOT, 0.7));
    run.assert_settled();
    assert_eq!(run.writes().0, 1);
    // Every turn of a watch begins with a ping. The one that waits must not spin.
    let count = || run.herdr.requests("ping").len();
    let before = count();
    sleep(Duration::from_secs(3));
    assert!(count() - before < 30, "{} turns in 3 s", count() - before);
}
