//! `watch` against a Herdr that rejects what the real Herdr 0.9.5 rejects.

use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

mod strict_fakes;
use strict_fakes::{
    check_request, install_fake_cmux, wait_until, write_executable, DeadForward, FakeHerdr,
};

/// Below the 15 s periodic resync: a change seen in this time came by event.
const EVENT_DELAY: Duration = Duration::from_secs(6);

struct WatchRun {
    temp: tempfile::TempDir,
    herdr: FakeHerdr,
    watch: Option<Child>,
}

impl WatchRun {
    fn start(panes: &[(&str, Option<&str>)], prepare: impl FnOnce(&mut FakeHerdr)) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let mut herdr = FakeHerdr::start(&temp.path().join("herdr.sock"), snapshot(panes));
        prepare(&mut herdr);
        write_executable(
            &temp.path().join("herdr"),
            "#!/bin/sh\necho \"unexpected herdr command: $*\" >&2\nexit 9\n",
        );
        install_fake_cmux(temp.path());
        let mut run = Self {
            temp,
            herdr,
            watch: None,
        };
        let log = fs::File::create(run.temp.path().join("watch.log")).unwrap();
        run.watch = Some(
            run.plugin()
                .args(["watch", "--interval", "0.5", "--workspace", "workspace:1"])
                .stdout(Stdio::null())
                .stderr(log)
                .spawn()
                .unwrap(),
        );
        run
    }

    fn plugin(&self) -> Command {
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
            .env("HERDR_WORKSPACE_ID", "w1")
            .env("CMUX_SURFACE_ID", "surface-host")
            .env("FAKE_CMUX_LOG", root.join("cmux.log"))
            .env("FAKE_CMUX_STATE", root.join("cmux.json"));
        command
    }

    fn cmux(&self) -> Value {
        fs::read(self.temp.path().join("cmux.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or(Value::Null)
    }

    /// Herdr panes that have a running viewer in cmux.
    fn mirrored(&self) -> HashSet<String> {
        self.cmux()["surfaces"]
            .as_object()
            .into_iter()
            .flat_map(|surfaces| surfaces.values())
            .filter_map(|surface| surface["command"].as_str())
            .filter_map(|command| command.split('\'').rev().nth(1).map(str::to_string))
            .collect()
    }

    fn pill(&self, pane_id: &str) -> String {
        self.cmux()["status"][format!("herdr:{pane_id}")]
            .as_str()
            .unwrap_or_default()
            .to_string()
    }

    fn doctor_event_stream(&self) -> Value {
        let output = self.plugin().args(["doctor", "--json"]).output().unwrap();
        let text = String::from_utf8_lossy(&output.stdout).into_owned();
        let report: Value = serde_json::from_str(&text[text.find("{\n").unwrap()..]).unwrap();
        report["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|check| check["name"] == "event_stream")
            .cloned()
            .unwrap_or_else(|| panic!("doctor has no event_stream check: {text}"))
    }

    fn watch_log(&self) -> String {
        fs::read_to_string(self.temp.path().join("watch.log")).unwrap_or_default()
    }

    /// Start Herdr again at the same path.
    fn restart_herdr(&mut self, panes: &[(&str, Option<&str>)]) {
        self.herdr = FakeHerdr::start(&self.temp.path().join("herdr.sock"), snapshot(panes));
    }

    fn mode(&self) -> String {
        self.doctor_event_stream()["mode"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    }

    /// cmux tabs that the plugin closed.
    fn count_closed(&self) -> usize {
        let calls = fs::read_to_string(self.temp.path().join("cmux.log")).unwrap_or_default();
        let is_close = |call: &&str| call.starts_with("close-") && call.contains("--force");
        calls.lines().filter(is_close).count()
    }

    fn assert_every_request_was_valid(&self) {
        for method in ["events.subscribe", "pane.read", "pane.get", "pane.list"] {
            for params in self.herdr.requests(method) {
                assert_eq!(check_request(method, &params), Ok(()), "{method} {params}");
            }
        }
    }
}

impl Drop for WatchRun {
    fn drop(&mut self) {
        if let Some(mut child) = self.watch.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn snapshot(panes: &[(&str, Option<&str>)]) -> Value {
    let panes: Vec<Value> = panes
        .iter()
        .enumerate()
        .map(|(index, (pane_id, status))| {
            let mut pane = json!({
                "pane_id": pane_id, "tab_id": "w1:t1", "workspace_id": "w1",
                "focused": index == 0, "agent_status": status.unwrap_or("unknown")
            });
            if status.is_some() {
                pane["agent"] = json!("pi");
            }
            pane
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

fn ids(names: &[&str]) -> HashSet<String> {
    names.iter().map(|name| name.to_string()).collect()
}

#[test]
fn watch_follows_status_new_panes_and_a_lost_stream() {
    let run = WatchRun::start(&[("w1:p1", Some("working")), ("w1:p2", None)], |_| {});
    assert!(
        wait_until(EVENT_DELAY, || run.mirrored() == ids(&["w1:p1", "w1:p2"])
            && run.pill("w1:p1").contains("working")),
        "first projection missing: {}\n{}",
        run.cmux(),
        run.watch_log()
    );
    assert_eq!(
        run.herdr.status_panes(),
        ids(&["w1:p1", "w1:p2"]),
        "every live pane needs its own agent status subscription; requests: {:?}",
        run.herdr.requests("events.subscribe")
    );

    run.herdr
        .set_snapshot(snapshot(&[("w1:p1", Some("blocked")), ("w1:p2", None)]));
    assert_eq!(run.herdr.publish_status("w1:p1", "w1", "blocked"), 1);
    assert!(
        wait_until(EVENT_DELAY, || run.pill("w1:p1").contains("blocked")),
        "a status event did not reach cmux: {}",
        run.watch_log()
    );

    let grown = [
        ("w1:p1", Some("blocked")),
        ("w1:p2", None),
        ("w1:p3", Some("working")),
    ];
    run.herdr.set_snapshot(snapshot(&grown));
    run.herdr.publish(
        "pane.created",
        json!({"pane": {"pane_id": "w1:p3", "tab_id": "w1:t1", "workspace_id": "w1"}}),
    );
    assert!(
        wait_until(EVENT_DELAY, || run.mirrored()
            == ids(&["w1:p1", "w1:p2", "w1:p3"])
            && run.herdr.status_panes().contains("w1:p3")),
        "a new pane was not projected and followed: {}",
        run.watch_log()
    );
    let mut done = grown;
    done[2].1 = Some("done");
    run.herdr.set_snapshot(snapshot(&done));
    assert!(run.herdr.publish_status("w1:p3", "w1", "done") >= 1);
    assert!(
        wait_until(EVENT_DELAY, || run.pill("w1:p3").contains("done")),
        "the new pane's status did not reach cmux: {}",
        run.watch_log()
    );

    // The change happens while nobody listens. Only a fresh snapshot shows it.
    run.herdr.set_snapshot(snapshot(&done[..2]));
    run.herdr.lose_events();
    assert!(
        wait_until(EVENT_DELAY, || run.herdr.status_panes()
            == ids(&["w1:p1", "w1:p2"])
            && run.mirrored() == ids(&["w1:p1", "w1:p2"])),
        "events_lost was not followed by a new stream and a snapshot: {} {}",
        run.cmux(),
        run.watch_log()
    );
    let stream = run.doctor_event_stream();
    assert_eq!(stream["mode"], "stream", "{stream}");
    run.assert_every_request_was_valid();
}

#[test]
fn doctor_reports_a_rejected_stream_until_it_opens() {
    let refusal = "invalid request: unknown variant `pane.moved`, expected one of `pane.created`";
    let run = WatchRun::start(&[("w1:p1", Some("working"))], |herdr| {
        herdr.use_empty_error_ids();
        herdr.reject_subscriptions(Some(("invalid_request", refusal)));
    });
    assert!(
        wait_until(EVENT_DELAY, || run.mirrored() == ids(&["w1:p1"])),
        "without events the first projection must still happen: {}",
        run.watch_log()
    );
    let mut stream = Value::Null;
    wait_until(EVENT_DELAY, || {
        stream = run.doctor_event_stream();
        stream["mode"] == "polling" && stream["last_refresh_ms"].is_i64()
    });
    assert_eq!(stream["mode"], "polling", "{stream}");
    assert_eq!(stream["ok"], false, "{stream}");
    assert_eq!(stream["last_rejection"], refusal, "{stream}");
    assert!(stream["last_refresh_ms"].as_i64().unwrap() > 0, "{stream}");
    assert!(stream["detail"].as_str().unwrap().contains("pane.moved"));
    assert!(run.watch_log().contains(refusal), "{}", run.watch_log());

    run.herdr.reject_subscriptions(None);
    assert!(
        wait_until(Duration::from_secs(12), || run.doctor_event_stream()
            ["mode"]
            == "stream"),
        "watch never left polling: {}",
        run.watch_log()
    );
}

#[test]
fn a_pane_that_closes_before_the_subscription_does_not_end_the_stream() {
    let run = WatchRun::start(&[("w1:p1", Some("working"))], |herdr| {
        herdr.forget_pane_in_subscriptions("w1:p1");
    });
    assert!(
        wait_until(EVENT_DELAY, || run.herdr.subscriber_count() >= 1),
        "pane_not_found must not cost the global events: {}",
        run.watch_log()
    );
    assert_eq!(run.herdr.status_panes(), ids(&[]));
}

#[test]
fn a_flood_of_events_does_not_hold_back_the_screen() {
    let run = WatchRun::start(&[("w1:p1", Some("working"))], |_| {});
    assert!(wait_until(EVENT_DELAY, || run
        .pill("w1:p1")
        .contains("working")
        && run.herdr.subscriber_count() >= 1));
    run.herdr
        .set_snapshot(snapshot(&[("w1:p1", Some("blocked"))]));
    // Faster than the pause that normally ends a batch, but not so fast that the
    // socket fills up while the plugin works.
    let is_shown = wait_until(EVENT_DELAY, || {
        std::thread::sleep(Duration::from_millis(20));
        run.herdr.publish_status("w1:p1", "w1", "blocked");
        run.pill("w1:p1").contains("blocked")
    });
    assert!(is_shown, "{}", run.watch_log());
}

#[test]
fn a_stream_that_always_ends_is_not_opened_in_a_hurry() {
    let started = Instant::now();
    let run = WatchRun::start(&[("w1:p1", Some("working"))], |_| {});
    let is_opened_again = || {
        run.herdr.disconnect();
        run.herdr.requests("events.subscribe").len() >= 4
    };
    assert!(wait_until(Duration::from_secs(120), is_opened_again));
    // 1, 2 and 4 s of waiting, or a new start of that after a stream of 5 s. A slow
    // host only adds to it.
    let spent = started.elapsed();
    assert!(
        spent >= Duration::from_secs(7),
        "opened 4 times in {spent:?}"
    );
}

#[test]
fn a_failed_refresh_is_made_up_for_at_once() {
    let run = WatchRun::start(&[("w1:p1", None)], |_| {});
    assert!(wait_until(EVENT_DELAY, || run.mirrored()
        == ids(&["w1:p1"])
        && run.herdr.subscriber_count() >= 1));
    let grown = snapshot(&[("w1:p1", None), ("w1:p2", None)]);
    run.herdr.set_snapshot(grown);
    run.herdr
        .refuse("session.snapshot", "internal_error", "busy");
    let before = run.herdr.requests("session.snapshot").len();
    let pane = json!({"pane_id": "w1:p2", "tab_id": "w1:t1", "workspace_id": "w1"});
    run.herdr.publish("pane.created", json!({"pane": pane}));
    let has_failed = || run.herdr.requests("session.snapshot").len() > before;
    assert!(wait_until(EVENT_DELAY, has_failed));
    run.herdr.accept("session.snapshot");
    assert!(
        wait_until(EVENT_DELAY, || run.mirrored() == ids(&["w1:p1", "w1:p2"])),
        "{}",
        run.watch_log()
    );
}

#[test]
fn watch_keeps_its_viewers_until_herdr_is_really_empty() {
    let full = [("w1:p1", None), ("w1:p2", None)];
    let run = WatchRun::start(&full, |_| {});
    let both = ids(&["w1:p1", "w1:p2"]);
    assert!(wait_until(EVENT_DELAY, || run.mirrored() == both
        && run.herdr.subscriber_count() >= 1));
    let reads = || run.herdr.requests("session.snapshot").len();
    let closed = json!({"pane_id": "w1:p2", "workspace_id": "w1"});

    // Its tab is still listed, so this is no answer about the panes.
    run.herdr.set_snapshot(snapshot(&[]));
    run.herdr.publish("pane.closed", closed);
    let before = reads();
    wait_until(Duration::from_secs(4), || run.mirrored() != both);
    assert_eq!(run.mirrored(), both, "{}", run.watch_log());
    assert!(reads() > before + 2, "watch did not read again");

    let mut empty = snapshot(&[]);
    empty["tabs"] = json!([]);
    empty["workspaces"] = json!([]);
    run.herdr.set_snapshot(empty);
    assert!(
        wait_until(Duration::from_secs(10), || run.mirrored().is_empty()),
        "{}",
        run.watch_log()
    );
}

#[test]
fn doctor_without_a_watch_record_creates_nothing() {
    let temp = tempfile::tempdir().unwrap();
    let state = temp.path().join("state");
    let output = Command::new(env!("CARGO_BIN_EXE_cmux-herdr"))
        .args(["doctor", "--json"])
        .env_clear()
        .env("PATH", temp.path())
        .env("HOME", temp.path())
        .env("XDG_STATE_HOME", &state)
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&output.stdout).contains("\"event_stream\""));
    assert!(!Path::new(&state).exists());
}

/// Longer than the longest pause between two attempts to reach Herdr.
const RETURN_DELAY: Duration = Duration::from_secs(14);

#[test]
fn watch_comes_back_after_every_outage_and_closes_nothing_meanwhile() {
    let two = [("w1:p1", Some("working")), ("w1:p2", None)];
    let three = [two[0], two[1], ("w1:p3", None)];
    let mut run = WatchRun::start(&two, |_| {});
    let socket = run.temp.path().join("herdr.sock");
    assert!(wait_until(EVENT_DELAY, || run.mirrored()
        == ids(&["w1:p1", "w1:p2"])
        && run.herdr.subscriber_count() >= 1));

    for (outage, panes) in [
        ("killed", &three[..]),
        ("stopped", &three),
        ("dead forward", &three),
    ] {
        run.herdr.stop();
        let forward = match outage {
            "stopped" => {
                fs::remove_file(&socket).unwrap();
                None
            }
            "dead forward" => Some(DeadForward::start(&socket, false)),
            _ => None,
        };
        let shown = run.mirrored();
        assert!(
            wait_until(EVENT_DELAY, || run.mode() == "offline"),
            "{outage}: {} {}",
            run.doctor_event_stream(),
            run.watch_log()
        );
        std::thread::sleep(Duration::from_secs(2));
        assert_eq!(run.mirrored(), shown, "{outage}: {}", run.watch_log());
        drop(forward);
        run.restart_herdr(panes);
        assert!(
            wait_until(RETURN_DELAY, || run.mirrored()
                == ids(&["w1:p1", "w1:p2", "w1:p3"])
                && run.mode() == "stream"),
            "{outage}: {} {}",
            run.cmux(),
            run.watch_log()
        );
    }
    assert_eq!(run.count_closed(), 0);
    let told = run.watch_log().matches("Herdr does not answer").count();
    assert_eq!(told, 3, "one line for one outage: {}", run.watch_log());
    assert!(
        !run.watch_log().contains("pane list failed"),
        "{}",
        run.watch_log()
    );

    // What Herdr really closed while it was away goes away.
    run.herdr.stop();
    assert!(wait_until(EVENT_DELAY, || run.mode() == "offline"));
    run.restart_herdr(&two);
    assert!(
        wait_until(RETURN_DELAY, || run.mirrored() == ids(&["w1:p1", "w1:p2"])),
        "{}",
        run.watch_log()
    );
}

#[test]
fn watch_leaves_a_server_whose_socket_file_was_replaced() {
    let mut run = WatchRun::start(&[("w1:p1", None)], |_| {});
    assert!(wait_until(EVENT_DELAY, || run.mirrored()
        == ids(&["w1:p1"])
        && run.herdr.subscriber_count() >= 1));
    // The old server keeps its stream open and never says a word again.
    let socket = run.temp.path().join("herdr.sock");
    let new = FakeHerdr::start(&socket, snapshot(&[("w1:p1", None), ("w1:p2", None)]));
    let old = std::mem::replace(&mut run.herdr, new);
    assert!(
        wait_until(EVENT_DELAY, || run.mirrored() == ids(&["w1:p1", "w1:p2"])
            && run.herdr.subscriber_count() >= 1),
        "{}",
        run.watch_log()
    );
    drop(old);
}

#[test]
fn a_frozen_herdr_is_noticed_and_does_not_hold_the_watch() {
    let mut run = WatchRun::start(&[("w1:p1", None), ("w1:p2", None)], |_| {});
    assert!(wait_until(EVENT_DELAY, || run.mirrored()
        == ids(&["w1:p1", "w1:p2"])
        && run.herdr.subscriber_count() >= 1));
    // The stream stays open, but nothing is answered.
    let hour = Duration::from_secs(3600);
    run.herdr.delay_replies(hour);
    let limit = Duration::from_secs(30);
    assert!(
        wait_until(limit, || run.mode() == "offline"),
        "{}",
        run.doctor_event_stream()
    );
    let grown = [("w1:p1", None), ("w1:p2", None), ("w1:p3", None)];
    run.herdr.set_snapshot(snapshot(&grown));
    run.herdr.delay_replies(Duration::ZERO);
    assert!(
        wait_until(limit, || run.mirrored()
            == ids(&["w1:p1", "w1:p2", "w1:p3"])
            && run.mode() == "stream"),
        "{}",
        run.watch_log()
    );
    assert_eq!(run.count_closed(), 0);

    run.herdr.delay_replies(hour);
    std::thread::sleep(Duration::from_secs(2));
    let mut watch = run.watch.take().unwrap();
    let pid = rustix::process::Pid::from_raw(watch.id() as i32).unwrap();
    rustix::process::kill_process(pid, rustix::process::Signal::TERM).unwrap();
    let has_ended = wait_until(Duration::from_secs(15), || {
        watch.try_wait().unwrap().is_some()
    });
    let _ = watch.kill();
    let _ = watch.wait();
    assert!(has_ended, "Ctrl-C waits for a frozen Herdr");
}

#[test]
fn watch_waits_for_a_herdr_that_is_not_up_yet() {
    let panes = [("w1:p1", None)];
    let mut run = WatchRun::start(&panes, FakeHerdr::stop);
    assert!(
        wait_until(EVENT_DELAY, || run.mode() == "offline"),
        "{}",
        run.watch_log()
    );
    run.restart_herdr(&panes);
    assert!(
        wait_until(RETURN_DELAY, || run.mirrored() == ids(&["w1:p1"])
            && run.mode() == "stream"),
        "{}",
        run.watch_log()
    );
}

#[test]
fn a_first_projection_that_fails_is_tried_again() {
    let run = WatchRun::start(&[("w1:p1", None)], |herdr| {
        herdr.refuse("session.snapshot", "internal_error", "busy");
    });
    let has_failed = || run.herdr.requests("session.snapshot").len() >= 3;
    assert!(wait_until(EVENT_DELAY, has_failed), "{}", run.watch_log());
    run.herdr.accept("session.snapshot");
    assert!(
        wait_until(EVENT_DELAY, || run.mirrored() == ids(&["w1:p1"])),
        "{}",
        run.watch_log()
    );
}

#[test]
fn an_empty_or_incomplete_snapshot_closes_nothing() {
    let both = [("w1:p1", Some("working")), ("w1:p2", None)];
    let run = WatchRun::start(&both, |_| {});
    let is_shown =
        || run.mirrored() == ids(&["w1:p1", "w1:p2"]) && run.pill("w1:p1").contains("working");
    assert!(wait_until(EVENT_DELAY, is_shown), "{}", run.watch_log());

    let mut without_tabs = snapshot(&both[1..]);
    without_tabs["tabs"] = json!([]);
    let mut without_panes = snapshot(&both);
    without_panes.as_object_mut().unwrap().remove("panes");
    for broken in [snapshot(&[]), without_tabs, without_panes] {
        run.herdr.set_snapshot(broken.clone());
        let before = run.herdr.requests("session.snapshot").len();
        run.herdr.lose_events();
        let has_read = || run.herdr.requests("session.snapshot").len() >= before + 2;
        assert!(wait_until(RETURN_DELAY, has_read), "{}", run.watch_log());
        std::thread::sleep(Duration::from_secs(1));
        assert!(is_shown(), "{broken}: {} {}", run.cmux(), run.watch_log());
    }
    // A whole snapshot that lacks the pane does close it.
    run.herdr.set_snapshot(snapshot(&both[..1]));
    run.herdr.lose_events();
    assert!(
        wait_until(RETURN_DELAY, || run.mirrored() == ids(&["w1:p1"])),
        "{}",
        run.watch_log()
    );
}

#[test]
fn a_list_that_fails_halfway_prunes_nothing() {
    let run = WatchRun::start(&[("w1:p1", None), ("w1:p2", None)], |_| {});
    assert!(wait_until(EVENT_DELAY, || run.mirrored() == ids(&["w1:p1", "w1:p2"])));
    let mut run = run;
    let mut watch = run.watch.take().unwrap();
    let _ = watch.kill();
    let _ = watch.wait();
    // The command line gives the panes and then fails on the tabs.
    run.herdr
        .refuse("session.snapshot", "internal_error", "busy");
    let panes = json!({"result": {"panes": snapshot(&[("w1:p1", None)])["panes"]}});
    write_executable(
        &run.temp.path().join("herdr"),
        &format!("#!/bin/sh\n[ \"$1 $2\" = 'pane list' ] && echo '{panes}' && exit 0\nexit 1\n"),
    );
    let mirror = ["mirror", "--all", "--prune", "--workspace", "workspace:1"];
    let output = run.plugin().args(mirror).output().unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(run.mirrored(), ids(&["w1:p1", "w1:p2"]));
}
