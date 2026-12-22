//! `cmux-herdr machines` and `--machine`: several Herdr servers behind ssh.
//!
//! See `tests/network` for the machines.

use std::fs;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use rustix::process::{kill_process, Signal};
use serde_json::{json, Value};

mod network;
mod strict_fakes;
use network::{is_running, machine, text, Network, Running, SOON};
use strict_fakes::wait_until;

#[test]
fn machines_shows_the_state_and_the_workspaces_of_each_one() {
    let mut network = Network::start();
    let _alpha = network.add_with_server("alpha", &["api", "docs"]);
    let _beta = network.add_with_server("beta", &["shop"]);
    for name in ["away", "locked", "gone", "stopped", "bare", "off"] {
        network.add(name);
    }
    network.set_mode("away", "offline");
    network.set_mode("locked", "auth");
    // `gone` says that it runs, but nothing answers behind its forward.
    let sessions = network.path("ssh/stopped/sessions.json");
    let stopped = fs::read_to_string(&sessions).unwrap();
    fs::write(
        &sessions,
        stopped.replace("\"running\":true", "\"running\":false"),
    )
    .unwrap();
    fs::remove_file(network.path("ssh/bare/.local/bin/herdr")).unwrap();
    network.saved.last_mut().unwrap()["enabled"] = json!(false);
    network.save(&[]);

    let list = network.list();
    let local = if cfg!(target_os = "macos") {
        "This Mac"
    } else {
        "This computer"
    };
    let labels = |name: &str| -> Vec<String> {
        let rows = list[name]["workspaces"].as_array().expect(name);
        rows.iter().map(|row| text(&row["label"])).collect()
    };
    assert_eq!(labels(local), ["home"]);
    assert_eq!(labels("alpha"), ["api", "docs"]);
    assert_eq!(labels("beta"), ["shop"]);
    for (name, state) in [
        (local, "online"),
        ("alpha", "online"),
        ("beta", "online"),
        ("away", "offline"),
        ("locked", "sign-in needed"),
        ("gone", "server stopped"),
        ("stopped", "server stopped"),
        ("bare", "server stopped"),
        ("off", "turned off"),
    ] {
        assert_eq!(list[name]["state"], state, "{name}: {list:#}");
        // Unknown is not the same as none.
        assert_eq!(
            list[name]["workspaces"].is_null(),
            state != "online",
            "{name}"
        );
    }
    assert!(
        text(&list["bare"]["reason"]).contains("not found"),
        "{list:#}"
    );
    assert!(!network
        .ssh_calls()
        .iter()
        .any(|call| call["target"] == "off"));

    let output = network.run(&["machines"]);
    let shown = String::from_utf8_lossy(&output.stdout);
    for line in [
        "alpha: online",
        "locked: sign-in needed",
        "off: turned off",
        "docs",
    ] {
        assert!(shown.contains(line), "{shown}");
    }
    assert!(wait_until(SOON, || network.sockets().is_empty()));
    assert!(!network.links().iter().any(is_running));
}

#[test]
fn a_frozen_machine_does_not_delay_or_hide_the_others() {
    let mut network = Network::start();
    for name in ["ice", "snow", "frost"] {
        network.add(name);
        network.set_mode(name, "frozen");
    }
    let _alpha = network.add_with_server("alpha", &["api"]);
    let start = Instant::now();
    let list = network.list();
    // One after the other would take three times ten seconds.
    assert!(
        start.elapsed() < Duration::from_secs(16),
        "{:?}",
        start.elapsed()
    );
    assert_eq!(list["alpha"]["state"], "online", "{list:#}");
    for name in ["ice", "snow", "frost"] {
        assert_eq!(list[name]["state"], "offline", "{list:#}");
    }
}

#[test]
fn a_command_reaches_the_named_machine_only() {
    let mut network = Network::start();
    let alpha = network.add_with_server("alpha", &["api"]);
    let beta = network.add_with_server("beta", &["shop"]);
    // As inside a Herdr pane of this computer.
    let inherited = network.path("config/herdr/herdr.sock");
    for (order, name) in [(0, "alpha"), (1, "id-beta")] {
        let send = ["send", "w1:p1", "hello"];
        let named = ["--machine", name];
        let args = if order == 0 {
            [&named[..], &send].concat()
        } else {
            [&send[..], &named].concat()
        };
        let mut command = network.plugin(&args);
        command.env("HERDR_SOCKET_PATH", &inherited);
        let output = command.env("HERDR_PANE_ID", "w9:p9").output().unwrap();
        assert!(output.status.success(), "{output:?}");
        let sent = [&alpha, &beta].map(|server| server.requests("pane.send_text").len());
        assert_eq!(sent, [1, order]);
    }
    let output = network.run(&["--machine", "beta", "tree"]);
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("shop"),
        "{output:?}"
    );
    network.assert_local_server_untouched();
}

#[test]
fn a_machine_that_is_not_certain_is_refused() {
    let mut network = Network::start();
    for name in ["away", "locked", "gone", "nosession"] {
        network.add(name);
    }
    network.set_mode("away", "offline");
    network.set_mode("locked", "auth");
    let sessions = network.path("ssh/nosession/sessions.json");
    let other = fs::read_to_string(&sessions).unwrap();
    fs::write(&sessions, other.replace("\"work\"", "\"play\"")).unwrap();
    let mut off = machine("off", "off");
    off["enabled"] = json!(false);
    let mut blank = machine("blank", "blank");
    blank["session"] = json!("");
    let mut second_twin = machine("twin", "two");
    second_twin["id"] = json!("id-other-twin");
    network.save(&[off, blank, machine("twin", "one"), second_twin]);
    network.save(&[machine("option", "-oProxyCommand=touch injected")]);

    let inherited = network.path("config/herdr/herdr.sock");
    let refuse = |name: &str, reason: &str| {
        for args in [
            &["send", "w1:p1", "hello"][..],
            &["tree"],
            &["watch", "--pills-only"],
        ] {
            let mut command = network.plugin(&[&["--machine", name], args].concat());
            let output = command
                .env("HERDR_SOCKET_PATH", &inherited)
                .output()
                .unwrap();
            let error = String::from_utf8_lossy(&output.stderr);
            assert_eq!(output.status.code(), Some(1), "{name}: {output:?}");
            assert!(error.contains(reason), "{name}: {error}");
        }
    };
    refuse("nowhere", "unknown machine");
    refuse("", "unknown machine");
    refuse("twin", "ambiguous");
    refuse("off", "turned off");
    refuse("blank", "session");
    refuse("option", "target");
    assert_eq!(network.ssh_calls(), [Value::Null; 0]);
    refuse("away", "offline");
    refuse("locked", "sign-in needed");
    refuse("gone", "server stopped");
    refuse("nosession", "work");
    let output = network.run(&["--machine", "gone", "--socket", "/tmp/x.sock", "tree"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    network.assert_local_server_untouched();
}

/// Their viewers would lose the link with the command, or they act on this computer.
#[test]
fn a_command_that_cannot_use_a_machine_says_so() {
    let mut network = Network::start();
    let _alpha = network.add_with_server("alpha", &["api"]);
    for args in [
        &["mirror", "--all", "--workspace", "workspace:1"][..],
        &["watch", "--once", "--workspace", "workspace:1"],
        &["attach"],
        &["restore"],
        &["detach"],
        &["rail"],
        &["agents", "--rail"],
        &["doctor"],
        &["machines"],
        &["update-service", "status"],
        &["worktree", "create", "--path", "tree"],
        &["worktree", "open", "some/tree"],
    ] {
        let output = network.run(&[&["--machine", "alpha"], args].concat());
        let error = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{args:?}: {output:?}");
        assert!(error.contains("--machine"), "{args:?}: {error}");
    }
    assert_eq!(network.ssh_calls(), [Value::Null; 0]);
    network.assert_local_server_untouched();
}

#[test]
fn commands_at_the_same_time_share_one_ssh() {
    let mut network = Network::start();
    let alpha = network.add_with_server("alpha", &["api"]);
    alpha.delay_replies(Duration::from_secs(1));
    let send = ["--machine", "alpha", "send", "w1:p1", "hello"];
    let mut commands: Vec<Running> = (0..4).map(|_| network.spawn(&send)).collect();
    for command in &mut commands {
        assert!(command.0.wait().unwrap().success());
    }
    assert_eq!(alpha.requests("pane.send_text").len(), 4);
    assert_eq!(network.links().len(), 1);
}

#[test]
fn ssh_ends_with_a_killed_command() {
    let mut network = Network::start();
    let alpha = network.add_with_server("alpha", &["api"]);
    let mut watch = network.spawn(&[
        "--machine",
        "alpha",
        "watch",
        "--pills-only",
        "--workspace",
        "workspace:1",
    ]);
    assert!(wait_until(SOON, || !alpha
        .requests("session.snapshot")
        .is_empty()));
    let links = network.links();
    assert_eq!((links.len(), network.sockets().len()), (1, 2));
    watch.kill();
    assert!(
        wait_until(SOON, || !is_running(&links[0])),
        "ssh still runs"
    );
    assert!(
        wait_until(SOON, || network.sockets().is_empty()),
        "{:?}",
        network.sockets()
    );
    assert!(network
        .run(&["--machine", "alpha", "tree"])
        .status
        .success());
}

#[test]
fn a_watch_opens_viewers_of_its_machine() {
    let mut network = Network::start();
    let alpha = network.add_with_server("alpha", &["api"]);
    let watch = ["--machine", "alpha", "watch", "--workspace", "workspace:1"];
    let _watch = network.spawn(&watch);
    let opened = || -> Option<String> {
        let cmux = fs::read_to_string(network.path("cmux.json")).ok()?;
        let cmux: Value = serde_json::from_str(&cmux).ok()?;
        let surfaces = cmux["surfaces"].as_object()?.values();
        let mut commands = surfaces.filter_map(|surface| surface["command"].as_str());
        commands
            .find(|command| command.contains("attach-pane"))
            .map(str::to_string)
    };
    assert!(wait_until(SOON, || opened().is_some()));
    // What cmux runs in the new tab, without any Herdr variable.
    let before = alpha.requests("pane.read").len();
    let mut viewer = network.plugin(&[]);
    viewer.env("PATH", "/usr/bin:/bin");
    let shell = format!("exec {}", opened().unwrap());
    let mut command = Command::new("sh");
    for (name, value) in viewer.get_envs() {
        match value {
            Some(value) => command.env(name, value),
            None => command.env_remove(name),
        };
    }
    command.args(["-c", &shell]).stdin(Stdio::null());
    let _viewer = Running(command.stdout(Stdio::null()).spawn().unwrap());
    assert!(wait_until(SOON, || alpha.requests("pane.read").len() > before + 2));
    network.assert_local_server_untouched();
}

#[test]
fn a_lost_link_comes_back() {
    let mut network = Network::start();
    let alpha = network.add_with_server("alpha", &["api"]);
    let _watch = network.spawn(&[
        "--machine",
        "alpha",
        "watch",
        "--pills-only",
        "--workspace",
        "workspace:1",
        "--interval",
        "0.5",
    ]);
    let reads = || alpha.requests("session.snapshot").len();
    assert!(wait_until(SOON, || reads() > 0));

    kill_process(network.links()[0], Signal::KILL).unwrap();
    assert!(wait_until(SOON, || network.links().len() == 2));
    let before = reads();
    assert!(
        wait_until(SOON, || reads() > before + 1),
        "no answer after the second ssh"
    );

    // The other side stops talking. ssh has to notice that by itself.
    network.set_mode("alpha", "frozen");
    let frozen = network.links()[1];
    assert!(
        wait_until(SOON, || !is_running(&frozen)),
        "the frozen ssh still runs"
    );
    network.set_mode("alpha", "online");
    let before = reads();
    assert!(
        wait_until(3 * SOON, || reads() > before + 1),
        "no answer after the freeze"
    );
    network.assert_local_server_untouched();
}

#[test]
fn the_ssh_of_a_machine_stays_until_its_last_user_is_gone() {
    let mut network = Network::start();
    let alpha = network.add_with_server("alpha", &["api"]);
    let watch = |interval| {
        let named = ["--machine", "alpha", "watch", "--pills-only"];
        let timed = ["--workspace", "workspace:1", "--interval", interval];
        network.spawn(&[named, timed].concat())
    };
    let reads = || alpha.requests("session.snapshot").len();
    let keeps_reading = || {
        let before = reads();
        wait_until(SOON, || reads() > before + 2)
    };
    let mut first = watch("60");
    assert!(wait_until(SOON, || reads() == 1));
    let mut second = watch("0.5");
    assert!(keeps_reading());
    first.kill();
    assert!(keeps_reading(), "the second watch lost its machine");
    assert_eq!(network.links().len(), 1);

    // Both lose it at the same moment. One starts the next, both use it.
    let mut third = watch("0.5");
    assert!(keeps_reading());
    std::thread::sleep(Duration::from_secs(1));
    kill_process(network.links()[0], Signal::KILL).unwrap();
    assert!(wait_until(SOON, || network.links().len() == 2));
    assert!(keeps_reading());
    std::thread::sleep(Duration::from_secs(1));
    second.kill();
    assert!(keeps_reading(), "the third watch lost its machine");
    third.kill();
    assert!(wait_until(SOON, || network.sockets().is_empty()));
    assert_eq!(network.links().len(), 2);
    assert!(!network.links().iter().any(is_running));
}

#[test]
fn an_open_runtime_directory_is_refused() {
    use std::os::unix::fs::PermissionsExt;
    let mut network = Network::start();
    let alpha = network.add_with_server("alpha", &["api"]);
    let links = network.path("run/cmux-herdr");
    fs::create_dir(&links).unwrap();
    fs::set_permissions(&links, fs::Permissions::from_mode(0o755)).unwrap();
    let output = network.run(&["--machine", "alpha", "send", "w1:p1", "hello"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("private"),
        "{output:?}"
    );
    assert_eq!(alpha.methods(), [""; 0]);
    network.assert_local_server_untouched();
}
