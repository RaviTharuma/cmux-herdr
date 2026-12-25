//! The cmux side of the projection: what the fake cmux 0.65.2 looks like after
//! the real binary mirrored a Herdr 0.9.5 snapshot into it.

use std::fs;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use serde_json::{json, Value};

mod strict_fakes;
use strict_fakes::{install_fake_cmux, wait_until, write_executable, FakeHerdr};

/// Commands that earlier versions of the plugin called and cmux 0.65.2 refuses.
const UNKNOWN: [&str; 10] = [
    "set-ratio",
    "set-split-ratio",
    "apply-layout",
    "move-tab",
    "focus-surface",
    "select-pane",
    "focus",
    "focused",
    "list-terminals",
    "ids",
];

/// A second look at an empty Herdr counts after this time.
const LATER: Duration = Duration::from_millis(1100);

struct Projection {
    temp: tempfile::TempDir,
    herdr: FakeHerdr,
}

impl Projection {
    fn start(snapshot: Value) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let herdr = FakeHerdr::start(&temp.path().join("herdr.sock"), snapshot);
        write_executable(
            &temp.path().join("herdr"),
            "#!/bin/sh\necho \"unexpected herdr command: $*\" >&2\nexit 9\n",
        );
        install_fake_cmux(temp.path());
        Self { temp, herdr }
    }

    fn mirror(&self, flags: &[&str]) -> Output {
        self.mirror_into("workspace:1", flags)
    }

    fn mirror_into(&self, workspace: &str, flags: &[&str]) -> Output {
        let root = self.temp.path();
        let path = std::env::var("PATH").unwrap_or_default();
        Command::new(env!("CARGO_BIN_EXE_cmux-herdr"))
            .args(["mirror", "--all", "--workspace", workspace, "--json"])
            .args(flags)
            .env("PATH", format!("{}:{path}", root.display()))
            .env("HOME", root)
            .env("XDG_STATE_HOME", root.join("state"))
            .env("CMUX_HERDR_NATIVE_STATE_DIR", root.join("native"))
            .env("HERDR_ENV", "1")
            .env("HERDR_SOCKET_PATH", root.join("herdr.sock"))
            .env("CMUX_SURFACE_ID", "surface-host")
            .env("FAKE_CMUX_LOG", root.join("cmux.log"))
            .env("FAKE_CMUX_STATE", root.join("cmux.json"))
            .output()
            .unwrap()
    }

    /// Mirror, require that nothing failed and return the report.
    fn mirror_cleanly(&self, flags: &[&str]) -> Value {
        let output = self.mirror(flags);
        let text = String::from_utf8_lossy(&output.stdout).into_owned();
        assert!(
            output.status.success(),
            "mirror failed\n{text}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        for call in self.cmux_calls() {
            let command = call.split(' ').next().unwrap();
            assert!(!UNKNOWN.contains(&command), "cmux 0.65.2 has no {call}");
        }
        serde_json::from_str(&text[text.find("\n{").unwrap()..]).unwrap()
    }

    fn cmux_calls(&self) -> Vec<String> {
        let log = fs::read_to_string(self.temp.path().join("cmux.log")).unwrap_or_default();
        log.lines().map(str::to_string).collect()
    }

    fn change_cmux(&self, change: impl FnOnce(&mut Value)) {
        let path = self.temp.path().join("cmux.json");
        let mut cmux = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap(),
            Err(_) => json!({}),
        };
        change(&mut cmux);
        fs::write(path, cmux.to_string()).unwrap();
    }

    fn surface_of(&self, pane_id: &str) -> String {
        let cmux = self.cmux();
        let surfaces = cmux["surfaces"].as_object().unwrap();
        let shown = |surface: &Value| viewer(surface).as_deref() == Some(pane_id);
        let found = surfaces.iter().find(|(_, surface)| shown(surface));
        found.unwrap().0.clone()
    }

    /// What a click on a viewer does.
    fn click(&self, pane_id: &str) {
        let surface = self.surface_of(pane_id);
        self.change_cmux(|cmux| {
            for pane in cmux["panes"].as_object_mut().unwrap().values_mut() {
                if pane["surfaces"]
                    .as_array()
                    .unwrap()
                    .contains(&json!(surface))
                {
                    pane["selected"] = json!(surface);
                }
            }
            cmux["focused"] = json!(surface);
        });
    }

    fn focused_viewer(&self) -> String {
        let cmux = self.cmux();
        let focused = cmux["focused"].as_str().unwrap();
        viewer(&cmux["surfaces"][focused]).unwrap_or_default()
    }

    /// Change the plugin's record of its viewers.
    fn change_entries(&self, change: impl Fn(&mut Value)) {
        let state = self.temp.path().join("state/cmux-herdr");
        for file in fs::read_dir(state)
            .unwrap()
            .map(|file| file.unwrap().path())
        {
            let Ok(mut record) = serde_json::from_slice::<Value>(&fs::read(&file).unwrap()) else {
                continue;
            };
            let entries = record.get_mut("mirrors").and_then(Value::as_object_mut);
            entries
                .into_iter()
                .flatten()
                .for_each(|(_, entry)| change(entry));
            fs::write(file, record.to_string()).unwrap();
        }
    }

    fn calls_of(&self, command: &str) -> Vec<String> {
        let mut calls = self.cmux_calls();
        calls.retain(|call| call.split(' ').next() == Some(command));
        calls
    }

    fn cmux(&self) -> Value {
        serde_json::from_slice(&fs::read(self.temp.path().join("cmux.json")).unwrap()).unwrap()
    }

    /// The cmux split tree with Herdr pane ids as leaves and tabs joined by "+":
    /// "V0.30(H0.50(a,b+d),c)".
    fn shape(&self) -> String {
        let cmux = self.cmux();
        describe(&cmux, &cmux["tree"])
    }
}

fn describe(cmux: &Value, node: &Value) -> String {
    if let Some(pane) = node.as_str() {
        let surfaces = cmux["panes"][pane]["surfaces"].as_array().unwrap();
        let shown: Vec<String> = surfaces
            .iter()
            .filter_map(|surface| viewer(&cmux["surfaces"][surface.as_str()?]))
            .collect();
        return shown.join("+");
    }
    format!(
        "{}{:.2}({},{})",
        if node["direction"] == "horizontal" {
            "H"
        } else {
            "V"
        },
        node["split"].as_f64().unwrap(),
        describe(cmux, &node["children"][0]),
        describe(cmux, &node["children"][1])
    )
}

/// The Herdr pane whose viewer runs in this cmux surface.
fn viewer(surface: &Value) -> Option<String> {
    let command = surface["command"].as_str()?;
    command.split('\'').rev().nth(1).map(str::to_string)
}

/// One tab as Herdr 0.9.5 reports it. `tree` is a pane id or
/// `[direction, ratio, first, second]`.
fn tab_layout(tab_id: &str, tree: &Value) -> Value {
    fn visit(
        node: &Value,
        path: &str,
        area: [f64; 4],
        panes: &mut Vec<Value>,
        splits: &mut Vec<Value>,
    ) {
        let rect = json!({"x": area[0].round() as i64, "y": area[1].round() as i64,
            "width": area[2].round() as i64, "height": area[3].round() as i64});
        if let Some(pane_id) = node.as_str() {
            panes.push(json!({"pane_id": pane_id, "focused": panes.is_empty(), "rect": rect}));
            return;
        }
        let ratio = node[1].as_f64().unwrap();
        // Herdr keeps ratios as f32 and reports them as f64.
        let id = format!(
            "split_{}_{}",
            splits.len(),
            if path.is_empty() { "root" } else { path }
        );
        splits.push(
            json!({"id": id, "direction": node[0], "ratio": f64::from(ratio as f32), "rect": rect}),
        );
        let [x, y, width, height] = area;
        let (first, second) = if node[0] == "right" {
            let cut = (width * ratio).round();
            ([x, y, cut, height], [x + cut, y, width - cut, height])
        } else {
            let cut = (height * ratio).round();
            ([x, y, width, cut], [x, y + cut, width, height - cut])
        };
        visit(&node[2], &format!("{path}0"), first, panes, splits);
        visit(&node[3], &format!("{path}1"), second, panes, splits);
    }
    let (mut panes, mut splits) = (Vec::new(), Vec::new());
    visit(tree, "", [0.0, 0.0, 120.0, 40.0], &mut panes, &mut splits);
    json!({"workspace_id": "w1", "tab_id": tab_id, "zoomed": false, "focused_pane_id": panes[0]["pane_id"],
        "area": {"x": 0, "y": 0, "width": 120, "height": 40}, "panes": panes, "splits": splits})
}

/// A Herdr 0.9.5 snapshot with one workspace and the given tabs in this order.
fn snapshot(tabs: &[(&str, Value)]) -> Value {
    let layouts: Vec<Value> = tabs.iter().map(|(id, tree)| tab_layout(id, tree)).collect();
    let panes: Vec<Value> = layouts
        .iter()
        .flat_map(|layout| {
            // The pane list is not in layout order: it follows creation.
            let mut ids: Vec<&Value> = layout["panes"]
                .as_array()
                .unwrap()
                .iter()
                .map(|p| &p["pane_id"])
                .collect();
            ids.sort_by_key(|id| id.to_string());
            ids.into_iter()
                .map(|id| {
                    json!({"pane_id": id, "tab_id": layout["tab_id"], "workspace_id": "w1",
                "focused": id == &layouts[0]["focused_pane_id"], "agent_status": "unknown"})
                })
                .collect::<Vec<_>>()
        })
        .collect();
    let tab_rows: Vec<Value> = tabs.iter().map(|(id, _)| {
        // Herdr numbers a tab when it creates it and keeps the number on a move.
        let number: i64 = id.rsplit('t').next().unwrap().parse().unwrap();
        json!({"tab_id": id, "workspace_id": "w1", "number": number, "label": id, "pane_count": 1})
    }).collect();
    json!({
        "version": "0.9.5", "protocol": 22,
        "workspaces": [{"workspace_id": "w1", "number": 1, "label": "work", "focused": true, "tab_count": tabs.len()}],
        "tabs": tab_rows, "panes": panes, "layouts": layouts
    })
}

/// A Herdr that has no workspace.
fn empty() -> Value {
    json!({"version": "0.9.5", "protocol": 22, "workspaces": [], "tabs": [], "panes": [], "layouts": []})
}

/// The same snapshot with the Herdr focus on this pane.
fn focus(mut snapshot: Value, pane_id: &str) -> Value {
    for pane in snapshot["panes"].as_array_mut().unwrap() {
        pane["focused"] = json!(pane["pane_id"] == pane_id);
    }
    snapshot
}

#[test]
fn split_panes_keep_the_herdr_shape() {
    let mut shapes = Vec::new();
    for (tree, shape) in [
        (json!(["down", 0.5, "p1", "p2"]), "V0.50(p1,p2)"),
        (
            json!(["down", 0.3, ["right", 0.4, "p1", "p2"], "p3"]),
            "V0.30(H0.40(p1,p2),p3)",
        ),
        (
            json!(["right", 0.6, "p1", ["down", 0.25, "p2", "p3"]]),
            "H0.60(p1,V0.25(p2,p3))",
        ),
        // Both halves are cut at the same column: the rectangles alone are ambiguous.
        (
            json!([
                "down",
                0.5,
                ["right", 0.5, "p1", "p3"],
                ["right", 0.5, "p2", "p4"]
            ]),
            "V0.50(H0.50(p1,p3),H0.50(p2,p4))",
        ),
        // No pane has the outer divider as its nearest one on both sides.
        (
            json!([
                "right",
                0.6,
                ["right", 0.3, "p1", "p2"],
                ["right", 0.7, "p3", "p4"]
            ]),
            "H0.60(H0.30(p1,p2),H0.70(p3,p4))",
        ),
    ] {
        for slow in [false, true] {
            let run = Projection::start(snapshot(&[("w1:t1", tree.clone())]));
            run.change_cmux(|cmux| cmux["slow"] = json!(slow));
            run.mirror_cleanly(&["--ratios"]);
            shapes.push((run.shape(), shape.to_string()));
        }
    }
    let (projected, expected): (Vec<String>, Vec<String>) = shapes.into_iter().unzip();
    assert_eq!(projected, expected);
}

#[test]
fn two_herdr_tabs_with_splits_keep_their_own_dividers() {
    let tabs = |first: f64, second: f64| {
        snapshot(&[
            ("w1:t1", json!(["down", first, "p1", "p2"])),
            ("w1:t2", json!(["right", second, "p3", "p4"])),
        ])
    };
    let run = Projection::start(tabs(0.3, 0.6));
    run.mirror_cleanly(&["--ratios", "--order"]);
    assert_eq!(run.shape(), "V0.30(H0.60(p1+p3,p4),p2)");

    run.herdr.set_snapshot(tabs(0.8, 0.6));
    run.mirror_cleanly(&["--ratios"]);
    assert_eq!(run.shape(), "V0.80(H0.60(p1+p3,p4),p2)");
}

#[test]
fn a_divider_that_could_not_be_set_is_set_later() {
    let run = Projection::start(snapshot(&[("w1:t1", json!(["down", 0.3, "p1", "p2"]))]));
    // cmux has no size for a workspace that was never shown.
    run.change_cmux(|cmux| cmux["container"] = json!([0.0, 0.0]));
    let report = run.mirror_cleanly(&["--ratios"]);
    assert_eq!(report["plan"]["ratios"], json!([]), "{report}");
    assert_eq!(run.shape(), "V0.50(p1,p2)");

    run.change_cmux(|cmux| cmux["container"] = json!([1200.0, 800.0]));
    let report = run.mirror_cleanly(&["--ratios"]);
    assert_eq!(report["plan"]["ratios"], json!(["p2"]), "{report}");
    assert_eq!(run.shape(), "V0.30(p1,p2)");
    let report = run.mirror_cleanly(&["--ratios"]);
    assert_eq!(report["plan"]["ratios"], json!([]), "{report}");
}

#[test]
fn an_existing_mirror_is_recognised() {
    let run = Projection::start(snapshot(&[
        ("w1:t1", json!(["down", 0.5, "p1", "p2"])),
        ("w1:t2", json!("p3")),
    ]));
    run.mirror_cleanly(&[]);
    let before = run.cmux()["surfaces"].clone();
    let report = run.mirror_cleanly(&[]);
    assert_eq!(report["plan"]["created"], json!([]), "{report}");
    assert_eq!(run.cmux()["surfaces"], before);
}

/// A cmux opened from the Finder or the Dock gives its tabs the PATH of the system,
/// where neither Homebrew nor a private directory with `herdr` is.
#[test]
fn a_viewer_shows_its_pane_with_the_path_of_the_system() {
    for (is_refused, text) in [(false, "text by the socket"), (true, "text by the command")] {
        let run = Projection::start(snapshot(&[("w1:t1", json!("p1"))]));
        run.herdr.set_pane_text("text by the socket");
        if is_refused {
            run.herdr.refuse("pane.read", "unsupported", "not here");
        }
        write_executable(
            &run.temp.path().join("herdr"),
            "#!/bin/sh\necho '{\"result\":{\"read\":{\"text\":\"text by the command\"}}}'\n",
        );
        // Otherwise the viewer is the cmux-herdr that this computer has installed.
        let tested = env!("CARGO_BIN_EXE_cmux-herdr");
        std::os::unix::fs::symlink(tested, run.temp.path().join("cmux-herdr")).unwrap();
        run.mirror_cleanly(&[]);
        let command = run.cmux()["surfaces"][run.surface_of("p1")]["command"].clone();
        let screen = show_in_system_shell(command.as_str().unwrap(), run.temp.path(), text);
        assert!(screen.contains(text), "{command}\n{screen}");
    }
}

/// Run what cmux got as it does, until `text` shows up, and return the screen.
fn show_in_system_shell(command: &str, home: &Path, text: &str) -> String {
    let mut viewer = Command::new("/bin/sh")
        .args(["-c", &format!("exec {command} 2>&1")])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", home)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut screen = viewer.stdout.take().unwrap();
    let shown = Arc::new(Mutex::new(Vec::new()));
    let copy = Arc::clone(&shown);
    thread::spawn(move || {
        let mut chunk = [0; 4096];
        while let Ok(size @ 1..) = screen.read(&mut chunk) {
            copy.lock().unwrap().extend_from_slice(&chunk[..size]);
        }
    });
    let read = || String::from_utf8_lossy(&shown.lock().unwrap()).into_owned();
    wait_until(Duration::from_secs(20), || read().contains(text));
    let _ = viewer.kill();
    viewer.wait().unwrap();
    read()
}

#[test]
fn cmux_tabs_follow_the_herdr_tab_order() {
    let tabs = |order: &[&str]| {
        let rows: Vec<(String, Value)> = order
            .iter()
            .map(|number| (format!("w1:t{number}"), json!(format!("p{number}"))))
            .collect();
        let rows: Vec<(&str, Value)> = rows
            .iter()
            .map(|(id, tree)| (id.as_str(), tree.clone()))
            .collect();
        snapshot(&rows)
    };
    let run = Projection::start(tabs(&["1", "2", "3"]));
    for order in [["1", "2", "3"], ["3", "2", "1"], ["2", "3", "1"]] {
        run.herdr.set_snapshot(tabs(&order));
        run.mirror_cleanly(&["--order"]);
        assert_eq!(
            run.shape(),
            order.map(|number| format!("p{number}")).join("+")
        );
    }
    // A viewer that a person dragged to another cmux pane cannot be sorted in.
    run.change_cmux(|cmux| {
        let moved = cmux["panes"]["pane:1"]["surfaces"]
            .as_array_mut()
            .unwrap()
            .pop();
        cmux["panes"]["pane:9"] = json!({"surfaces": [moved], "selected": null});
        cmux["tree"] =
            json!({"direction": "horizontal", "split": 0.5, "children": ["pane:1", "pane:9"]});
    });
    run.herdr.set_snapshot(tabs(&["1", "3", "2"]));
    run.mirror_cleanly(&["--order"]);
    assert_eq!(run.shape(), "H0.50(p3+p2,p1)");
}

#[test]
fn focus_moves_both_ways() {
    let focused = |pane_id: &str| {
        let tree = json!(["down", 0.5, "p1", "p2"]);
        focus(snapshot(&[("w1:t1", tree)]), pane_id)
    };
    let run = Projection::start(focused("p1"));
    run.mirror_cleanly(&["--focus"]);
    run.click("p1");
    run.herdr.set_snapshot(focused("p2"));
    run.mirror_cleanly(&["--focus"]);
    assert_eq!(run.focused_viewer(), "p2");
    assert!(run.herdr.requests("pane.focus").is_empty());

    run.click("p1");
    run.mirror_cleanly(&["--focus"]);
    assert_eq!(run.herdr.requests("pane.focus"), [json!({"pane_id": "p1"})]);
    assert_eq!(run.focused_viewer(), "p1");
}

#[test]
fn the_focus_stays_in_a_terminal_of_the_person() {
    let focused = |pane_id: &str| {
        let tree = json!(["down", 0.5, "p1", "p2"]);
        focus(snapshot(&[("w1:t1", tree)]), pane_id)
    };
    let run = Projection::start(focused("p1"));
    for pane_id in ["p1", "p2", "p1"] {
        run.herdr.set_snapshot(focused(pane_id));
        let report = run.mirror_cleanly(&["--focus"]);
        assert_eq!(run.cmux()["focused"], "surface:1", "{report}");
    }
    // The click is news, although cmux never showed the changes before it.
    run.click("p2");
    run.mirror_cleanly(&["--focus"]);
    assert_eq!(run.herdr.requests("pane.focus"), [json!({"pane_id": "p2"})]);
}

#[test]
fn the_focus_follows_when_its_pane_closes() {
    let tree = json!(["down", 0.5, "p1", "p2"]);
    let run = Projection::start(snapshot(&[("w1:t1", tree)]));
    run.mirror_cleanly(&["--focus", "--prune"]);
    run.click("p2");
    run.mirror_cleanly(&["--focus", "--prune"]);
    run.herdr.set_snapshot(snapshot(&[("w1:t1", json!("p1"))]));
    run.mirror_cleanly(&["--focus", "--prune"]);
    assert_eq!(run.focused_viewer(), "p1");
}

#[test]
fn a_focus_without_a_viewer_does_not_send_the_old_one_back() {
    let run = Projection::start(snapshot(&[("w1:t1", json!("p1"))]));
    run.mirror_cleanly(&["--focus"]);
    run.click("p1");
    let tree = json!(["down", 0.5, "p1", "p2"]);
    run.herdr
        .set_snapshot(focus(snapshot(&[("w1:t1", tree)]), "p2"));
    run.change_cmux(|cmux| cmux["fail"] = json!(["new-split"]));
    for _ in 0..2 {
        let output = run.mirror(&["--focus"]);
        assert_eq!(output.status.code(), Some(2), "{output:?}");
    }
    run.change_cmux(|cmux| cmux["fail"] = json!([]));
    run.mirror_cleanly(&["--focus"]);
    assert_eq!(run.focused_viewer(), "p2");
    assert!(run.herdr.requests("pane.focus").is_empty());
}

#[test]
fn a_failed_command_is_reported_and_tried_again() {
    let focused = |pane_id: &str, ratio: f64| {
        let tree = json!(["down", ratio, "p1", "p2"]);
        focus(snapshot(&[("w1:t1", tree)]), pane_id)
    };
    let flags = ["--ratios", "--focus"];
    let run = Projection::start(focused("p1", 0.3));
    run.mirror_cleanly(&flags);
    run.click("p1");

    run.herdr.set_snapshot(focused("p2", 0.6));
    run.change_cmux(|cmux| cmux["fail"] = json!(["resize-pane", "focus-panel"]));
    let output = run.mirror(&flags);
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    assert_eq!(output.status.code(), Some(2), "{text}");
    assert!(text.contains("resize-pane failed"), "{text}");
    assert!(text.contains("focus-panel failed"), "{text}");
    assert!(
        run.herdr.requests("pane.focus").is_empty(),
        "the old cmux focus must not undo the new Herdr focus"
    );

    run.change_cmux(|cmux| cmux["fail"] = json!([]));
    run.mirror_cleanly(&flags);
    assert_eq!(run.shape(), "V0.60(p1,p2)");
    assert_eq!(run.focused_viewer(), "p2");
}

#[test]
fn sorting_tabs_does_not_move_the_focus() {
    let tabs = |order: [&str; 3]| {
        let rows = order.map(|id| match id {
            "1" => ("w1:t1", json!(["down", 0.5, "p1", "p2"])),
            "2" => ("w1:t2", json!("p3")),
            _ => ("w1:t3", json!("p4")),
        });
        focus(snapshot(&rows), "p2")
    };
    let flags = ["--order", "--focus"];
    let run = Projection::start(tabs(["1", "2", "3"]));
    run.mirror_cleanly(&flags);
    run.click("p2");
    run.herdr.set_snapshot(tabs(["3", "1", "2"]));
    run.mirror_cleanly(&flags);
    assert_eq!(run.shape(), "V0.50(p4+p1+p3,p2)");
    assert_eq!(run.focused_viewer(), "p2");
    assert!(run.herdr.requests("pane.focus").is_empty());
}

#[test]
fn a_workspace_in_the_background_stays_there() {
    let state = |order: [&str; 2], focused: &str| {
        let rows = order.map(|id| match id {
            "1" => ("w1:t1", json!(["down", 0.5, "p1", "p2"])),
            _ => ("w1:t2", json!("p3")),
        });
        focus(snapshot(&rows), focused)
    };
    let flags = ["--order", "--focus"];
    let run = Projection::start(state(["1", "2"], "p1"));
    run.mirror_cleanly(&flags);
    run.click("p1");
    run.change_cmux(|cmux| cmux["shown"] = json!(false));
    run.herdr.set_snapshot(state(["2", "1"], "p2"));
    for failing in [json!([]), json!(["identify"])] {
        run.change_cmux(|cmux| cmux["fail"] = failing);
        run.mirror_cleanly(&flags);
        assert_eq!(run.cmux()["shown"], false, "the person was pulled away");
    }

    run.change_cmux(|cmux| cmux["shown"] = json!(true));
    run.change_cmux(|cmux| cmux["fail"] = json!([]));
    run.mirror_cleanly(&flags);
    assert_eq!(run.shape(), "V0.50(p3+p1,p2)");
    assert_eq!(run.focused_viewer(), "p2");
    assert!(run.herdr.requests("pane.focus").is_empty());
}

/// cmux puts every new tab next to the selected one, so they start in reverse.
#[test]
fn tabs_made_in_the_background_are_sorted_when_the_workspace_is_shown() {
    let tabs = ["1", "2", "3"].map(|id| (format!("w1:t{id}"), json!(format!("p{id}"))));
    let rows = tabs
        .each_ref()
        .map(|(id, tree)| (id.as_str(), tree.clone()));
    let run = Projection::start(snapshot(&rows[..2]));
    run.mirror_cleanly(&["--order"]);
    run.change_cmux(|cmux| cmux["shown"] = json!(false));
    run.herdr.set_snapshot(snapshot(&rows));
    run.mirror_cleanly(&["--order"]);
    run.mirror_cleanly(&["--order"]);
    assert_eq!(run.shape(), "p3+p1+p2");
    assert_eq!(run.cmux()["shown"], false, "the person was pulled away");

    run.change_cmux(|cmux| cmux["shown"] = json!(true));
    run.mirror_cleanly(&["--order"]);
    assert_eq!(run.shape(), "p1+p2+p3");
    let sorted = run.calls_of("reorder-surface").len();
    run.mirror_cleanly(&["--order"]);
    assert_eq!(run.calls_of("reorder-surface").len(), sorted);
}

#[test]
fn a_tab_made_in_the_background_takes_no_focus() {
    let first = ("w1:t1", json!(["down", 0.5, "p1", "p2"]));
    let flags = ["--order", "--focus"];
    for is_shown in [true, false] {
        let run = Projection::start(focus(snapshot(std::slice::from_ref(&first)), "p2"));
        run.mirror_cleanly(&flags);
        run.click("p1");
        run.mirror_cleanly(&flags);
        run.click("p2");
        run.mirror_cleanly(&flags);
        let sent = run.herdr.requests("pane.focus").len();
        run.change_cmux(|cmux| cmux["shown"] = json!(is_shown));
        let tabs = [first.clone(), ("w1:t2", json!("p3"))];
        run.herdr.set_snapshot(focus(snapshot(&tabs), "p2"));
        run.mirror_cleanly(&flags);
        assert_eq!(run.cmux()["shown"], is_shown, "the person was pulled away");
        run.change_cmux(|cmux| cmux["shown"] = json!(true));
        // A focus that fails must not send the one that cmux has instead.
        run.change_cmux(|cmux| cmux["fail"] = json!(["focus-panel"]));
        run.mirror(&flags);
        run.change_cmux(|cmux| cmux["fail"] = json!([]));
        run.mirror_cleanly(&flags);
        assert_eq!(run.shape(), "V0.50(p1+p3,p2)");
        assert_eq!(run.focused_viewer(), "p2");
        assert_eq!(run.herdr.requests("pane.focus").len(), sent);
        if is_shown {
            let cmux = run.cmux();
            assert_eq!(cmux["panes"]["pane:1"]["selected"], run.surface_of("p1"));
        }
    }
}

#[test]
fn a_new_tab_finds_the_others_after_the_first_pane_closed() {
    let tree = json!(["down", 0.5, "p1", "p2"]);
    let run = Projection::start(snapshot(&[("w1:t1", tree)]));
    run.mirror_cleanly(&["--prune"]);
    run.herdr.set_snapshot(snapshot(&[("w1:t1", json!("p2"))]));
    run.mirror_cleanly(&["--prune"]);
    // The focus is in the pane of the terminal that the person started from.
    let tabs = [("w1:t1", json!("p2")), ("w1:t2", json!("p3"))];
    run.herdr.set_snapshot(snapshot(&tabs));
    run.mirror_cleanly(&["--prune"]);
    assert_eq!(run.shape(), "V0.50(,p2+p3)");
}

#[test]
fn a_workspace_given_by_index_gets_focus_and_order() {
    let tabs = |order: [&str; 2], focused: &str| {
        let rows = order.map(|id| match id {
            "1" => ("w1:t1", json!(["down", 0.5, "p1", "p2"])),
            _ => ("w1:t2", json!("p3")),
        });
        focus(snapshot(&rows), focused)
    };
    let run = Projection::start(tabs(["1", "2"], "p1"));
    for (state, shape, pane_id) in [
        (tabs(["1", "2"], "p1"), "V0.50(p1+p3,p2)", "p1"),
        (tabs(["2", "1"], "p2"), "V0.50(p3+p1,p2)", "p2"),
    ] {
        run.herdr.set_snapshot(state);
        let report = run.mirror_into("0", &["--order", "--focus"]);
        assert!(report.status.success(), "{report:?}");
        assert_eq!(run.shape(), shape);
        if pane_id == "p2" {
            assert_eq!(run.focused_viewer(), pane_id);
        }
        run.click(pane_id);
    }
}

#[test]
fn a_new_tab_finds_the_others_after_a_cmux_restart() {
    let tabs = [
        ("w1:t1", json!("p1")),
        ("w1:t2", json!("p2")),
        ("w1:t3", json!("p3")),
    ];
    let run = Projection::start(snapshot(&tabs));
    run.mirror_cleanly(&[]);
    // A new cmux has new refs. Here it also has a second pane with the focus.
    run.change_cmux(|cmux| {
        cmux["next"] = json!(1002);
        cmux["focused"] = json!("surface:1000");
        cmux["tree"] = json!({"direction": "horizontal", "split": 0.5,
            "children": ["pane:1000", "pane:1001"]});
        cmux["surfaces"] = json!({});
        cmux["panes"] = json!({});
        for id in ["1000", "1001"] {
            let surface = format!("surface:{id}");
            cmux["surfaces"][&surface] = json!({"title": "Terminal", "command": null});
            cmux["panes"][format!("pane:{id}")] =
                json!({"surfaces": [surface], "selected": surface});
        }
    });
    // Without --prune the old entry of p1 stays.
    run.herdr.set_snapshot(snapshot(&tabs[1..2]));
    run.mirror_cleanly(&[]);
    run.change_cmux(|cmux| cmux["focused"] = json!("surface:1001"));
    run.herdr.set_snapshot(snapshot(&tabs[1..]));
    run.mirror_cleanly(&[]);
    let cmux = run.cmux();
    let viewers = cmux["panes"]["pane:1000"]["surfaces"].as_array().unwrap();
    assert_eq!(viewers.len(), 3, "{cmux}");
}

#[test]
fn an_old_entry_does_not_close_a_new_viewer() {
    let tabs = [("w1:t1", json!("p1")), ("w1:t2", json!("p2"))];
    let run = Projection::start(snapshot(&tabs));
    run.mirror_cleanly(&["--prune"]);
    // A new start. An older cmux counts its refs from 1 again.
    fs::remove_file(run.temp.path().join("cmux.json")).unwrap();
    run.herdr.set_snapshot(snapshot(&tabs[1..]));
    for _ in 0..2 {
        run.mirror_cleanly(&["--prune"]);
        assert_eq!(run.shape(), "p2");
    }
}

#[test]
fn a_new_split_leaves_the_focus_alone() {
    let run = Projection::start(snapshot(&[("w1:t1", json!(["down", 0.5, "p1", "p2"]))]));
    run.mirror_cleanly(&["--focus"]);
    run.click("p1");
    run.mirror_cleanly(&["--focus"]);
    let tree = json!(["down", 0.5, "p1", ["right", 0.5, "p2", "p3"]]);
    run.herdr
        .set_snapshot(focus(snapshot(&[("w1:t1", tree)]), "p1"));
    run.mirror_cleanly(&["--focus"]);
    assert_eq!(run.shape(), "V0.50(p1,H0.50(p2,p3))");
    assert_eq!(run.focused_viewer(), "p1");
    assert!(run.herdr.requests("pane.focus").is_empty());
}

#[test]
fn the_viewer_of_a_closed_pane_goes_away() {
    let run = Projection::start(snapshot(&[(
        "w1:t1",
        json!(["down", 0.3, ["right", 0.4, "p1", "p2"], "p3"]),
    )]));
    run.mirror_cleanly(&["--ratios", "--prune"]);
    run.herdr
        .set_snapshot(snapshot(&[("w1:t1", json!(["down", 0.6, "p1", "p3"]))]));
    let report = run.mirror_cleanly(&["--ratios", "--prune"]);
    assert_eq!(report["plan"]["pruned"], json!(["p2"]), "{report}");
    assert_eq!(run.shape(), "V0.60(p1,p3)");
    // cmux asks first. Only then is it clear that a process ends.
    let calls = run.calls_of("close-surface");
    assert!(!calls[0].contains("--force"), "{calls:?}");
    assert!(calls.last().unwrap().contains("--force"), "{calls:?}");
}

#[test]
fn a_tab_that_runs_no_viewer_stays_open() {
    // cmux closes the idle shell without asking.
    for command in [Value::Null, json!("vim notes.txt")] {
        let tree = json!(["down", 0.5, "p1", "p2"]);
        let run = Projection::start(snapshot(&[("w1:t1", tree)]));
        run.mirror_cleanly(&["--prune"]);
        let surface = run.surface_of("p2");
        run.change_cmux(|cmux| cmux["surfaces"][&surface]["command"] = command);
        run.herdr.set_snapshot(snapshot(&[("w1:t1", json!("p1"))]));
        let output = run.mirror(&["--prune"]);
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        let text = String::from_utf8_lossy(&output.stdout).into_owned();
        assert!(text.contains("no longer runs the viewer"), "{text}");
        // It was reported once. The tab belongs to the person now.
        run.mirror_cleanly(&["--prune"]);
        assert!(run.cmux()["surfaces"][&surface].is_object());
        assert_eq!(run.calls_of("close-surface"), [""; 0]);
    }
}

#[test]
fn a_viewer_that_cmux_could_not_look_up_is_closed_later() {
    let tree = json!(["down", 0.5, "p1", "p2"]);
    let run = Projection::start(snapshot(&[("w1:t1", tree)]));
    run.mirror_cleanly(&["--prune"]);
    run.herdr.set_snapshot(snapshot(&[("w1:t1", json!("p1"))]));
    run.change_cmux(|cmux| cmux["fail"] = json!(["list-panels"]));
    let output = run.mirror(&["--prune"]);
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert_eq!(run.shape(), "V0.50(p1,p2)");
    run.change_cmux(|cmux| cmux["fail"] = json!([]));
    run.mirror_cleanly(&["--prune"]);
    assert_eq!(run.shape(), "p1");
}

#[test]
fn a_read_without_panes_closes_no_viewer() {
    let full = snapshot(&[("w1:t1", json!(["down", 0.5, "p1", "p2"]))]);
    let run = Projection::start(full.clone());
    run.mirror_cleanly(&["--prune"]);
    let mut without_list = full.clone();
    without_list.as_object_mut().unwrap().remove("panes");
    let mut without_panes = full.clone();
    without_panes["panes"] = json!([]);
    // A broken answer stays broken. An empty Herdr counts from its second read.
    for answer in [
        &without_list,
        &without_list,
        &without_panes,
        &without_panes,
        &empty(),
        &full,
        &empty(),
    ] {
        run.herdr.set_snapshot(answer.clone());
        let output = run.mirror(&["--prune"]);
        let code = if *answer == full { 0 } else { 1 };
        assert_eq!(output.status.code(), Some(code), "{answer} {output:?}");
        assert_eq!(run.shape(), "V0.50(p1,p2)", "{answer}");
        thread::sleep(LATER);
    }
    assert_eq!(run.calls_of("close-surface"), [""; 0]);
}

#[test]
fn the_viewers_of_an_empty_herdr_close_on_the_second_read() {
    let tree = json!(["down", 0.5, "p1", "p2"]);
    let run = Projection::start(snapshot(&[("w1:t1", tree)]));
    run.mirror_cleanly(&["--prune"]);
    run.herdr.set_snapshot(empty());
    let output = run.mirror(&["--prune"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    thread::sleep(LATER);
    let report = run.mirror_cleanly(&["--prune"]);
    assert_eq!(report["plan"]["pruned"], json!(["p1", "p2"]), "{report}");
    assert_eq!(run.shape(), "");
}

#[test]
fn a_viewer_without_its_server_gets_it_in_place() {
    let tree = json!(["down", 0.5, "p1", "p2"]);
    let run = Projection::start(snapshot(&[("w1:t1", tree)]));
    run.mirror_cleanly(&[]);
    run.click("p1");
    let expected = run.cmux();
    // Version 0.8.0 started its viewers like this and stored no server.
    let forget_server = |is_viewer: bool| {
        run.change_entries(|entry| {
            entry.as_object_mut().unwrap().remove("herdr_socket");
        });
        run.change_cmux(|cmux| {
            let surfaces = cmux["surfaces"].as_object_mut().unwrap().values_mut();
            for surface in surfaces.filter(|surface| surface["command"].is_string()) {
                let pane_id = viewer(surface).unwrap_or_default();
                let old = format!("'/bin/cmux-herdr' 'attach-pane' '{pane_id}'");
                surface["command"] = json!(if is_viewer { old } else { "vim".into() });
            }
        });
    };
    forget_server(true);
    run.mirror_cleanly(&[]);
    assert_eq!(run.cmux(), expected);

    forget_server(false);
    let output = run.mirror(&[]);
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(text.contains("close its cmux tab"), "{text}");
    for surface in ["surface:2", "surface:3"] {
        assert_eq!(run.cmux()["surfaces"][surface]["command"], "vim");
    }
}

#[test]
fn a_viewer_restarted_in_the_background_takes_no_focus() {
    let tree = json!(["down", 0.5, "p1", "p2"]);
    let run = Projection::start(focus(snapshot(&[("w1:t1", tree)]), "p1"));
    let flags = ["--order", "--focus"];
    run.mirror_cleanly(&flags);
    run.click("p2");
    run.mirror_cleanly(&flags);
    run.click("p1");
    run.mirror_cleanly(&flags);
    let sent = run.herdr.requests("pane.focus").len();
    run.change_entries(|entry| {
        entry.as_object_mut().unwrap().remove("herdr_socket");
    });
    run.change_cmux(|cmux| cmux["shown"] = json!(false));
    run.mirror_cleanly(&flags);
    assert_eq!(run.cmux()["shown"], false, "the person was pulled away");

    run.change_cmux(|cmux| cmux["shown"] = json!(true));
    run.mirror_cleanly(&flags);
    assert_eq!(run.focused_viewer(), "p1");
    assert_eq!(run.herdr.requests("pane.focus").len(), sent);
}

#[test]
fn a_divider_of_the_other_direction_stays() {
    let state = |ratio: f64| snapshot(&[("w1:t1", json!(["down", ratio, "p1", "p2"]))]);
    let run = Projection::start(state(0.3));
    run.mirror_cleanly(&["--ratios"]);
    // A person dragged the viewer from below to the right.
    run.change_cmux(|cmux| cmux["tree"]["direction"] = json!("horizontal"));
    run.herdr.set_snapshot(state(0.6));
    let report = run.mirror_cleanly(&["--ratios"]);
    assert_eq!(report["plan"]["ratios"], json!([]), "{report}");
    assert_eq!(run.shape(), "H0.30(p1,p2)");
}

#[test]
fn a_closed_viewer_comes_back_in_its_place() {
    let run = Projection::start(snapshot(&[
        (
            "w1:t1",
            json!(["down", 0.3, ["right", 0.4, "p1", "p2"], "p3"]),
        ),
        ("w1:t2", json!("p4")),
    ]));
    let flags = ["--ratios", "--order", "--focus"];
    run.mirror_cleanly(&flags);
    let closed = run.surface_of("p2");
    run.change_cmux(|cmux| {
        cmux["surfaces"].as_object_mut().unwrap().remove(&closed);
        let pane = cmux["panes"].as_object().unwrap().iter();
        let pane = pane.filter(|(_, pane)| pane["surfaces"] == json!([closed]));
        let pane = pane.map(|(id, _)| id.clone()).next().unwrap();
        cmux["panes"].as_object_mut().unwrap().remove(&pane);
        let first = cmux["tree"]["children"][0]["children"][0].clone();
        cmux["tree"]["children"][0] = first;
    });
    assert_eq!(run.shape(), "V0.30(p1+p4,p3)");
    let report = run.mirror_cleanly(&flags);
    assert_eq!(report["plan"]["created"], json!(["p2"]), "{report}");
    assert_eq!(run.shape(), "V0.30(H0.40(p1+p4,p2),p3)");
}

/// cmux has no layout in its tree while a Dock is open, and none before 0.64.23.
#[test]
fn a_cmux_without_a_layout_gets_everything() {
    let first = (
        "w1:t1",
        json!(["down", 0.3, ["right", 0.4, "p1", "p2"], "p3"]),
    );
    let second = ("w1:t2", json!("p4"));
    let flags = ["--ratios", "--order", "--focus", "--prune"];
    for kind in ["dock", "old"] {
        let run = Projection::start(snapshot(&[first.clone(), second.clone()]));
        run.change_cmux(|cmux| cmux[kind] = json!(true));
        run.mirror_cleanly(&flags);
        assert_eq!(run.shape(), "V0.30(H0.40(p1+p4,p2),p3)", "{kind}");
        run.click("p1");
        let smaller = ("w1:t1", json!(["down", 0.6, "p1", "p3"]));
        let tabs = snapshot(&[second.clone(), smaller]);
        run.herdr.set_snapshot(focus(tabs, "p3"));
        run.mirror_cleanly(&flags);
        assert_eq!(run.shape(), "V0.60(p4+p1,p3)", "{kind}");
        assert_eq!(run.focused_viewer(), "p3", "{kind}");
    }
}
