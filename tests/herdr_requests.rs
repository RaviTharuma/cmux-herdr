//! Every plugin command sends a request that Herdr 0.9.5 accepts and that means
//! what the command says. The fake rejects any field outside the 0.9.5 schema.

use std::process::{Command, Output};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

mod strict_fakes;
use strict_fakes::{write_executable, FakeHerdr};

struct Plugin {
    temp: tempfile::TempDir,
    herdr: FakeHerdr,
}

impl Plugin {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let herdr = FakeHerdr::start(
            &temp.path().join("herdr.sock"),
            json!({
                "workspaces": [
                    {"workspace_id": "w1", "label": "one"},
                    {"workspace_id": "w2", "label": "two"},
                    {"workspace_id": "w3", "label": "three"}
                ],
                "tabs": [{"tab_id": "w1:t1", "workspace_id": "w1", "label": "main"}],
                "panes": [
                    {"pane_id": "w1:p1", "tab_id": "w1:t1", "workspace_id": "w1", "agent": "pi", "agent_status": "idle"},
                    {"pane_id": "w1:p2", "tab_id": "w1:t1", "workspace_id": "w1", "agent_status": "unknown"}
                ],
                "worktrees": [
                    {"path": "/repo", "branch": "main", "open_workspace_id": "w1"},
                    {"path": "/repo-feat", "branch": "feat", "open_workspace_id": "w3"},
                    {"path": "/repo-idle", "branch": "idle", "open_workspace_id": null}
                ],
                "layouts": [{"tab_id": "w1:t1", "splits": [{"id": "split_0_root"}, {"id": "split_2_01"}]}]
            }),
        );
        // A command must not need the herdr CLI while the socket works.
        // Only `focus-tab` reads the tabs with it.
        write_executable(
            &temp.path().join("herdr"),
            r#"#!/bin/sh
[ "$*" = "tab list" ] || exit 9
echo '{"result":{"tabs":[{"tab_id":"w1:t1","workspace_id":"w1","label":"main"}]}}'
"#,
        );
        Self { temp, herdr }
    }

    fn run(&self, args: &[&str]) -> Output {
        let path = std::env::var("PATH").unwrap_or_default();
        Command::new(env!("CARGO_BIN_EXE_cmux-herdr"))
            .args(args)
            .env("PATH", format!("{}:{path}", self.temp.path().display()))
            .env("HOME", self.temp.path())
            .env("XDG_STATE_HOME", self.temp.path().join("state"))
            .env("HERDR_SOCKET_PATH", self.temp.path().join("herdr.sock"))
            .output()
            .unwrap()
    }
}

#[track_caller]
fn assert_request(args: &[&str], method: &str, params: Value) {
    let plugin = Plugin::new();
    let output = plugin.run(args);
    assert_eq!(
        plugin.herdr.requests(method),
        [params],
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.status.success(), "{args:?}: {output:?}");
}

#[test]
fn moves_tabs_and_workspaces() {
    assert_request(
        &["move-tab", "w1:t1", "--index", "2"],
        "tab.move",
        json!({"tab_id": "w1:t1", "insert_index": 2}),
    );
    assert_request(
        &["workspace-move", "w3", "--index", "0"],
        "workspace.move",
        json!({"workspace_id": "w3", "insert_index": 0}),
    );
    // With a block the index means the same: the workspace now at that place,
    // or the first one after it that stays.
    for (id, block, index, before) in [
        ("w3", "w1", "0", json!("w2")),
        ("w1", "w2", "2", json!("w3")),
        ("w1", "w2", "3", Value::Null),
    ] {
        let mut params = json!({"workspace_ids": [id, block]});
        if !before.is_null() {
            params["before_workspace_id"] = before;
        }
        assert_request(
            &["workspace-move", id, "--block", block, "--index", index],
            "workspace.move_block",
            params,
        );
    }
    assert_request(
        &["workspace-move", "w1", "--block", "w2"],
        "workspace.move_block",
        json!({"workspace_ids": ["w1", "w2"]}),
    );
}

#[test]
fn a_move_without_a_target_says_what_is_missing() {
    let plugin = Plugin::new();
    for args in [
        &["move-tab", "w1:t1"][..],
        &["workspace-move", "w1"],
        &["move-tab", "w1:t1", "--index", "0", "--workspace", "w2"],
    ] {
        let output = plugin.run(args);
        assert!(!output.status.success(), "{args:?}");
        let error = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(error.contains("--"), "{args:?}: {error}");
    }
    assert!(plugin.herdr.requests("tab.move").is_empty());
}

#[test]
fn talks_to_agents() {
    assert_request(
        &["rename-agent", "w1:p1", "bob"],
        "agent.rename",
        json!({"target": "w1:p1", "name": "bob"}),
    );
    assert_request(
        &["agent-explain", "w1:p1"],
        "agent.explain",
        json!({"target": "w1:p1"}),
    );
    assert_request(
        &["start-agent", "bob", "--kind", "pi", "--pane", "w1:p2"],
        "agent.start",
        json!({"name": "bob", "kind": "pi", "pane_id": "w1:p2"}),
    );
    assert_request(
        &["agent-prompt", "w1:p1", "fix", "it"],
        "agent.prompt",
        json!({"target": "w1:p1", "text": "fix it"}),
    );
    assert_request(
        &["agent-prompt", "w1:p1", "go", "--wait"],
        "agent.prompt",
        json!({"target": "w1:p1", "text": "go", "wait": {}}),
    );
    assert_request(
        &[
            "agent-prompt",
            "w1:p1",
            "go",
            "--until",
            "idle",
            "--timeout",
            "500",
        ],
        "agent.prompt",
        json!({"target": "w1:p1", "text": "go", "wait": {"until": ["idle"], "timeout_ms": 500}}),
    );
    assert_request(
        &[
            "agent-wait",
            "w1:p1",
            "--until",
            "idle,done",
            "--timeout",
            "500",
        ],
        "agent.wait",
        json!({"target": "w1:p1", "until": ["idle", "done"], "timeout_ms": 500}),
    );
}

#[test]
fn releases_an_agent() {
    // Herdr answers "ok" and does nothing when the source does not match, so
    // without a source the command must clear every claim on the pane.
    assert_request(
        &["release-agent", "w1:p1"],
        "pane.clear_agent_authority",
        json!({"pane_id": "w1:p1"}),
    );
    assert_request(
        &["release-agent", "w1:p1", "--source", "hook"],
        "pane.release_agent",
        json!({"pane_id": "w1:p1", "source": "hook", "agent": "pi"}),
    );
}

#[test]
fn sets_and_clears_an_agent_view() {
    assert_request(
        &["agent-view", "mine", "Blocked"],
        "agent.view.set",
        json!({"source": "mine", "label": "Blocked"}),
    );
    let view = r#"{"label":"Blocked","filter":{"op":"eq","field":"status","value":"blocked"}}"#;
    let mut params: Value = serde_json::from_str(view).unwrap();
    params["source"] = json!("mine");
    assert_request(&["agent-view", "mine", view], "agent.view.set", params);
    assert_request(
        &["agent-view", "mine", "--clear"],
        "agent.view.clear",
        json!({"source": "mine"}),
    );
}

#[test]
fn waits_for_output_longer_than_a_normal_request() {
    assert_request(
        &["wait-output", "w1:p1", "ready", "--timeout", "725"],
        "pane.wait_for_output",
        json!({"pane_id": "w1:p1", "source": "recent", "timeout_ms": 725,
            "match": {"type": "substring", "value": "ready"}}),
    );
    assert_request(
        &["wait-output", "w1:p1", "--regex", "re+ady"],
        "pane.wait_for_output",
        json!({"pane_id": "w1:p1", "source": "recent",
            "match": {"type": "regex", "value": "re+ady"}}),
    );
    let plugin = Plugin::new();
    plugin.herdr.delay_replies(Duration::from_secs(9));
    let started = Instant::now();
    let output = plugin.run(&["wait-output", "w1:p1", "ready", "--timeout", "12000"]);
    assert!(output.status.success(), "{output:?}");
    assert!(started.elapsed() >= Duration::from_secs(9));
}

#[test]
fn applies_layouts_and_ratios() {
    let root = json!({"type": "split", "direction": "down", "ratio": 0.4,
        "first": {"type": "pane", "pane_id": "w1:p1"}, "second": {"type": "pane"}});
    let params = json!({"root": root, "tab_id": "w1:t1"});
    assert_request(
        &[
            "layout-apply",
            "--tree",
            &root.to_string(),
            "--tab",
            "w1:t1",
            "--force",
        ],
        "layout.apply",
        params.clone(),
    );
    // What `layout` prints can be given back.
    let exported = json!({"ok": true, "method": "layout.export", "via": "socket",
        "result": {"type": "layout_export", "layout": {"tab_id": "w1:t1", "root": root}}});
    assert_request(
        &[
            "layout-apply",
            "--tree",
            &exported.to_string(),
            "--tab",
            "w1:t1",
            "--force",
        ],
        "layout.apply",
        params,
    );
    assert_request(
        &[
            "set-ratio",
            "--ratio",
            "0.02",
            "--path",
            "[0, 1]",
            "--tab",
            "w1:t1",
        ],
        "layout.set_split_ratio",
        json!({"ratio": 0.1, "path": [false, true], "tab_id": "w1:t1"}),
    );
    assert_request(
        &["set-ratio", "--ratio", "0.6"],
        "layout.set_split_ratio",
        json!({"ratio": 0.6, "path": []}),
    );
    let plugin = Plugin::new();
    let output = plugin.run(&["set-ratio", "--ratio", "0.6", "--path", "[0, 2]"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stderr).contains("must be 0 or 1"));
    assert_eq!(plugin.herdr.methods(), [""; 0]);
}

#[test]
fn a_layout_replaces_a_tab_only_when_forced() {
    let tree = r#"{"type":"pane"}"#;
    let plugin = Plugin::new();
    let output = plugin.run(&["layout-apply", "--tree", tree, "--tab", "w1:t1"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let error = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(error.contains("closes every pane") && error.contains("--force"));
    assert_eq!(plugin.herdr.methods(), [""; 0]);
    assert_request(
        &["layout-apply", "--tree", tree],
        "layout.apply",
        json!({"root": {"type": "pane"}}),
    );
}

#[test]
fn finds_a_worktree_by_any_path_to_it() {
    let plugin = Plugin::new();
    let root = plugin.temp.path().canonicalize().unwrap();
    std::fs::create_dir(root.join("feat")).unwrap();
    std::os::unix::fs::symlink(root.join("feat"), root.join("link")).unwrap();
    plugin.herdr.set_snapshot(json!({"worktrees": [
        {"path": root, "branch": "main", "open_workspace_id": "w1"},
        {"path": root.join("feat"), "branch": "feat", "open_workspace_id": "w3"}
    ]}));
    for (name, count) in [("feat/", 1), ("link", 2), ("./link/", 3)] {
        let path = format!("{}/{name}", root.display());
        let output = plugin.run(&["worktree", "remove", &path]);
        assert!(output.status.success(), "{path}: {output:?}");
        let requests = plugin.herdr.requests("worktree.remove");
        assert_eq!(requests, vec![json!({"workspace_id": "w3"}); count]);
    }
}

#[test]
fn manages_worktrees() {
    assert_request(
        &["worktree", "create", "--path", "/repo-new", "--name", "new"],
        "worktree.create",
        json!({"path": "/repo-new", "branch": "new"}),
    );
    // The path itself tells Herdr which repository is meant.
    assert_request(
        &["worktree", "open", "/repo-feat"],
        "worktree.open",
        json!({"path": "/repo-feat", "cwd": "/repo-feat"}),
    );
    assert_request(
        &["worktree", "open", "feat"],
        "worktree.open",
        json!({"branch": "feat"}),
    );
    for target in ["w3", "/repo-feat"] {
        assert_request(
            &["worktree", "remove", target],
            "worktree.remove",
            json!({"workspace_id": "w3"}),
        );
    }
    let plugin = Plugin::new();
    let output = plugin.run(&["worktree", "remove", "/repo-idle"]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("not open"));
    assert!(plugin.herdr.requests("worktree.remove").is_empty());
}

#[test]
fn focuses_a_shell_pane_and_an_agent() {
    assert_request(
        &["focus-pane", "w1:p2"],
        "pane.focus",
        json!({"pane_id": "w1:p2"}),
    );
    assert_request(
        &["focus-agent", "w1:p1"],
        "agent.focus",
        json!({"target": "w1:p1"}),
    );
}

#[test]
fn every_other_command_is_accepted_as_it_is() {
    let plugin = Plugin::new();
    for args in [
        &["new-tab", "--label", "logs", "--workspace", "w1"][..],
        &["close-tab", "w1:t1"],
        &["rename-tab", "w1:t1", "logs"],
        &["focus-tab", "main"],
        &["new-workspace", "--label", "x", "--cwd", "/tmp"],
        &["close-workspace", "w1"],
        &["rename-workspace", "w1", "x"],
        &["focus-workspace", "w1"],
        &["close-pane", "w1:p1", "--force"],
        &["zoom-pane", "w1:p1", "--mode", "on"],
        &["resize-pane", "w1:p1", "--direction", "left"],
        &["swap-pane", "w1:p1", "--target", "w1:p2"],
        &["swap-pane", "w1:p1", "--direction", "right"],
        &["move-pane", "w1:p1", "--tab", "w1:t1", "--target", "w1:p2"],
        &["move-pane", "w1:p1", "--new-tab"],
        &["send", "w1:p1", "echo", "hi"],
        &["send-key", "w1:p1", "C-Up"],
        &["neighbor", "w1:p1", "--direction", "left"],
        &["layout", "--tab", "w1:t1"],
        &["focus-dir", "left"],
        &["rename-pane", "w1:p1", "x"],
        &["notify", "done", "--body", "all"],
        &["process-info", "w1:p1"],
        &["clear-agent-authority", "w1:p1"],
        &["window-title", "x"],
        &["window-title", "--clear"],
        &["manifests"],
        &["manifests", "--reload"],
        &["worktree", "list"],
        &["split", "--direction", "down"],
        &["api", "pane.focus", "--params", r#"{"pane_id":"w1:p2"}"#],
    ] {
        let output = plugin.run(args);
        assert!(output.status.success(), "{args:?}: {output:?}");
    }
    assert_eq!(
        plugin.herdr.requests("pane.send_keys"),
        [json!({"pane_id": "w1:p1", "keys": ["ctrl+up"]})]
    );
}
