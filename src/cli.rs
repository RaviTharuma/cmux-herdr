//! Complete clap parser and command dispatch for `cmux-herdr`.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    LazyLock,
};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use clap::{Arg, ArgAction, ArgMatches, Command};
use serde_json::{json, Map, Value};

use crate::api::{self, ApiError, ApiOutcome, HerdrApi};
use crate::bridge::{self, BridgeError, API_TIMEOUT};
use crate::machine_link::MachineLink;
use crate::state::{self, SystemEnv};
use crate::viewer_writer::ViewerWriter;

static VERSION: LazyLock<String> = LazyLock::new(crate::version::read_version);

static WATCH_STOP: AtomicBool = AtomicBool::new(false);

#[derive(Default)]
struct ErrorDeduplicator {
    last: String,
}
impl ErrorDeduplicator {
    fn success(&mut self) {
        self.last.clear();
    }
    fn report(&mut self, text: String) {
        if self.last != text {
            eprintln!("{text}");
            self.last = text;
        }
    }
}

#[cfg(unix)]
extern "C" fn stop_watch(_: i32) {
    WATCH_STOP.store(true, Ordering::Relaxed);
}

#[cfg(unix)]
fn install_watch_signals() {
    unsafe extern "C" {
        fn signal(signal: i32, handler: extern "C" fn(i32)) -> usize;
    }
    unsafe {
        signal(2, stop_watch);
        signal(15, stop_watch);
    }
}

#[cfg(not(unix))]
fn install_watch_signals() {}

fn json_flag() -> Arg {
    Arg::new("json").long("json").action(ArgAction::SetTrue)
}
fn str_arg(name: &'static str) -> Arg {
    Arg::new(name)
}
fn opt(name: &'static str) -> Arg {
    Arg::new(name).long(name)
}
fn bool_opt(name: &'static str) -> Arg {
    opt(name).action(ArgAction::SetTrue)
}
fn direction_arg(name: &'static str) -> Arg {
    Arg::new(name).value_parser(["right", "left", "up", "down"])
}
fn machine_names(command: Command) -> Command {
    command
        .arg(
            str_arg("names")
                .value_name("NAME")
                .num_args(0..)
                .conflicts_with("all")
                .help("Name or id of a machine in Herdr; this computer is \"This Mac\" on a Mac, else \"This computer\""),
        )
        .arg(bool_opt("all").help("This computer and every machine that is turned on in Herdr"))
}
fn timeout_args(command: Command) -> Command {
    command
        .arg(opt("timeout").value_parser(clap::value_parser!(i64)))
        .arg(
            opt("timeout-ms")
                .value_parser(clap::value_parser!(i64))
                .hide(true),
        )
}
fn read_args(command: Command, raw: bool) -> Command {
    let command = command
        .arg(opt("source").value_parser(["visible", "recent", "recent-unwrapped", "detection"]))
        .arg(opt("lines").value_parser(clap::value_parser!(i64)))
        .arg(opt("format").value_parser(["text", "ansi"]))
        .arg(bool_opt("ansi"));
    if raw {
        command.arg(bool_opt("raw"))
    } else {
        command
    }
}
fn sync_args(command: Command) -> Command {
    command
        .arg(opt("workspace"))
        .arg(bool_opt("no-clear-stale"))
        .arg(bool_opt("no-progress"))
        .arg(bool_opt("no-log"))
        .arg(json_flag())
}
fn mirror_args(command: Command) -> Command {
    command
        .arg(bool_opt("all"))
        .arg(opt("herdr-workspace"))
        .arg(opt("tab"))
        .arg(bool_opt("prune"))
        .arg(bool_opt("dry-run"))
        .arg(bool_opt("no-status"))
        .arg(bool_opt("tmux-parity"))
        .arg(bool_opt("focus"))
        .arg(bool_opt("order"))
        .arg(bool_opt("ratios"))
        .arg(bool_opt("no-layout"))
}
fn lifecycle_args(command: Command) -> Command {
    command
        .arg(opt("session").help("One Herdr workspace, by id or by name"))
        .arg(json_flag())
}

/// Build the complete command parser. Every Python `cmd_*` handler has one
/// identically named subcommand; `sidebar` is the native launcher entrypoint.
pub fn build_parser() -> Command {
    let status = Command::new("status")
        .about("Show dual cmux+herdr context")
        .arg(json_flag());
    let doctor = Command::new("doctor")
        .about("Diagnose install like cmux ssh-tmux help: herdr, socket, fingerprint, LaunchAgent, CLI/right-rail")
        .arg(json_flag());
    let lease = Command::new("lease")
        .about("Show plugin↔native writer lease for this host fingerprint")
        .arg(json_flag());
    let tree = Command::new("tree")
        .about("Pretty-print herdr workspaces/tabs/panes/agents")
        .arg(json_flag());
    let sync =
        sync_args(Command::new("sync").about("One-shot mirror herdr agents → cmux set-status"));
    let watch = mirror_args(sync_args(
        Command::new("watch").about("Live Herdr session as real cmux tabs/panes (default)"),
    ))
    .arg(
        Arg::new("interval")
            .short('n')
            .long("interval")
            .default_value("3.0")
            .value_parser(clap::value_parser!(f64)),
    )
    .arg(bool_opt("once"))
    .arg(bool_opt("mirror"))
    .arg(bool_opt("events"))
    .arg(
        Arg::new("pills-only")
            .long("pills-only")
            .action(ArgAction::SetTrue),
    )
    .arg(
        bool_opt("no-cmux-ratios")
            .help("Do not move the Herdr divider when you move its divider in cmux"),
    )
    .arg(
        bool_opt("cmux-splits")
            .help("Turn an idle shell split opened next to a viewer into a Herdr pane"),
    )
    .arg(bool_opt("restore-hidden").help("Bring viewers back that were closed by hand in cmux"));
    let mirror = mirror_args(sync_args(Command::new("mirror").about(
        "Project Herdr tabs/panes into real cmux tabs/splits (userspace ssh-tmux analogue)",
    )));
    let attach_pane = Command::new("attach-pane")
        .about("Follow one Herdr pane in this terminal (used by mirror surfaces)")
        .arg(str_arg("pane_id").required(true))
        .arg(
            Arg::new("interval")
                .short('n')
                .long("interval")
                .default_value("0.25")
                .value_parser(clap::value_parser!(f64)),
        )
        .arg(
            opt("lines")
                .default_value("200")
                .value_parser(clap::value_parser!(i64)),
        )
        .arg(bool_opt("read-only"))
        .arg(bool_opt("no-raw-tty"))
        .arg(
            bool_opt("no-resize")
                .help("Accepted for older callers; the viewer never resizes the Herdr pane"),
        )
        .arg(bool_opt("no-ansi"));
    let focus_tab = Command::new("focus-tab")
        .about("Focus herdr tab by id or label")
        .arg(str_arg("target").required(true));
    let focus_pane = Command::new("focus-pane")
        .about("Focus herdr pane by id (pane.focus; works for agents and plain shells)")
        .arg(str_arg("pane_id").required(true));
    let focus_workspace = Command::new("focus-workspace")
        .about("Focus herdr workspace by id")
        .arg(str_arg("workspace_id").required(true));
    let focus_agent = Command::new("focus-agent")
        .about("Focus herdr agent by pane id or label")
        .arg(str_arg("target").required(true));
    let read_pane = read_args(
        Command::new("read-pane")
            .about("Read herdr pane output (thin wrapper over herdr pane read)")
            .arg(str_arg("pane_id").required(true)),
        true,
    );
    let read_agent = read_args(
        Command::new("read-agent")
            .about("Read herdr agent output (thin wrapper over herdr agent read)")
            .arg(str_arg("target").required(true)),
        false,
    );
    let split = Command::new("split").about("Split current herdr pane").arg(
        opt("direction")
            .default_value("right")
            .value_parser(["right", "down"]),
    );
    let agents = Command::new("agents")
        .about("List herdr agents compactly (one row per herdr:<pane_id>; --rail emits right-rail JSON)")
        .arg(json_flag())
        .arg(
            Arg::new("rail")
                .long("rail")
                .action(ArgAction::SetTrue)
                .help("Emit cmux-native right-rail payload (Agents/sessions/feed/dock) instead of the compact list"),
        );
    let rail = Command::new("rail")
        .about("Project Herdr agents into cmux right-rail JSON (sessions/feed/dock); writes rail-<fingerprint>.json")
        .arg(json_flag())
        .arg(
            Arg::new("no-write")
                .long("no-write")
                .action(ArgAction::SetTrue)
                .help("Print only; do not write rail-<fingerprint>.json"),
        )
        .arg(
            Arg::new("read")
                .long("read")
                .action(ArgAction::SetTrue)
                .help("Print the last persisted rail snapshot for this fingerprint"),
        )
        .arg(opt("workspace"));
    let associations = Command::new("associations")
        .about("Show hybrid pane/session association cache (parent map + status keys)")
        .arg(json_flag());
    let lock_title = Command::new("lock-title")
        .about("Lock a pane display name (native-title lock; sync will not overwrite it)")
        .arg(str_arg("pane_id").required(true))
        .arg(opt("title"));
    let unlock_title = Command::new("unlock-title")
        .about("Clear the native-title lock so sync may update the display name")
        .arg(str_arg("pane_id").required(true));
    let clear = Command::new("clear")
        .about("Clear all cmux statuses with herdr: prefix")
        .arg(opt("workspace"));
    let json_dump = Command::new("json-dump").about("Raw snapshot for debugging");
    let send_key = Command::new("send-key")
        .about("Send a tmux-style named key (C-Up, F5, PPage) to one Herdr pane")
        .arg(str_arg("pane_id").required(true))
        .arg(str_arg("key").required(true));
    let observe = Command::new("observe")
        .about("remote.herdr.* observability (pane_surfaces / pane_grids / state / sessions)")
        .arg(opt("method").default_value("remote.herdr.pane_surfaces"))
        .arg(opt("session").default_value("main"))
        .arg(json_flag());
    let sessions = lifecycle_args(
        Command::new("sessions")
            .about("List Herdr sessions (remote.tmux.sessions analogue: id/name/windows/attached)"),
    );
    let attach = lifecycle_args(
        Command::new("attach")
            .about("Attach the live apply host (tmux remote.tmux.attach analogue)"),
    )
    .arg(
        Arg::new("no-activate")
            .long("no-activate")
            .visible_alias("no-focus")
            .action(ArgAction::SetTrue)
            .help(
                "Do not activate the mirror workspace (alias: --no-focus, matches cmux ssh-tmux)",
            ),
    );
    let detach = lifecycle_args(
        Command::new("detach").about("Detach every live mirror; never stops the Herdr server"),
    );
    let restore = lifecycle_args(
        Command::new("restore").about("Reattach after restart (never replay a stale tree)"),
    );
    let api = Command::new("api")
        .about("Allowlisted Herdr socket RPC (CLI fallback; never server.stop)")
        .arg(str_arg("method"))
        .arg(opt("params"))
        .arg(bool_opt("list"))
        .arg(json_flag());
    let new_tab = Command::new("new-tab")
        .about("Create a Herdr tab (tab.create)")
        .arg(opt("label"))
        .arg(opt("workspace"))
        .arg(json_flag());
    let close_tab = Command::new("close-tab")
        .about("Close a Herdr tab (never stops Herdr)")
        .arg(str_arg("tab_id").required(true))
        .arg(json_flag());
    let rename_tab = Command::new("rename-tab")
        .about("Rename a Herdr tab")
        .arg(str_arg("tab_id").required(true))
        .arg(str_arg("label").required(true))
        .arg(json_flag());
    let new_workspace = Command::new("new-workspace")
        .about("Create a Herdr workspace")
        .arg(opt("label"))
        .arg(opt("cwd"))
        .arg(json_flag());
    let close_workspace = Command::new("close-workspace")
        .about("Close a Herdr workspace (never server.stop)")
        .arg(str_arg("workspace_id").required(true))
        .arg(json_flag());
    let rename_workspace = Command::new("rename-workspace")
        .about("Rename a Herdr workspace")
        .arg(str_arg("workspace_id").required(true))
        .arg(str_arg("label").required(true))
        .arg(json_flag());
    let close_pane = Command::new("close-pane")
        .about("Close a Herdr pane (busy panes require --force)")
        .arg(str_arg("pane_id").required(true))
        .arg(bool_opt("force"))
        .arg(json_flag());
    let zoom_pane = Command::new("zoom-pane")
        .about("Zoom or unzoom a Herdr pane")
        .arg(str_arg("pane_id"))
        .arg(
            opt("mode")
                .default_value("toggle")
                .value_parser(["toggle", "on", "off"]),
        )
        .arg(json_flag());
    let resize_pane = Command::new("resize-pane")
        .about("Resize a Herdr pane")
        .arg(str_arg("pane_id"))
        .arg(direction_arg("direction").long("direction").required(true))
        .arg(
            opt("amount")
                .default_value("0.1")
                .value_parser(clap::value_parser!(f64)),
        )
        .arg(json_flag());
    let swap_pane = Command::new("swap-pane")
        .about("Swap panes in the same Herdr tab")
        .arg(str_arg("pane_id"))
        .arg(direction_arg("direction").long("direction"))
        .arg(opt("target"))
        .arg(json_flag());
    let send = Command::new("send")
        .about("Send text to a Herdr pane (pane.send_text)")
        .arg(str_arg("pane_id").required(true))
        .arg(str_arg("text").required(true).num_args(1..))
        .arg(json_flag());
    let neighbor = Command::new("neighbor")
        .about("Look up a neighboring Herdr pane")
        .arg(str_arg("pane_id"))
        .arg(
            direction_arg("direction")
                .long("direction")
                .default_value("right"),
        )
        .arg(json_flag());
    let layout = Command::new("layout")
        .about("Export a Herdr tab layout tree")
        .arg(opt("tab"))
        .arg(opt("pane"))
        .arg(json_flag());
    let set_ratio = Command::new("set-ratio")
        .about("Set a tab split ratio (layout.set_split_ratio)")
        .arg(opt("tab"))
        .arg(
            opt("ratio")
                .required(true)
                .value_parser(clap::value_parser!(f64)),
        )
        .arg(opt("path"))
        .arg(json_flag());
    let move_pane = Command::new("move-pane")
        .about("Move a running pane to another tab")
        .arg(str_arg("pane_id").required(true))
        .arg(opt("tab"))
        .arg(bool_opt("new-tab"))
        .arg(opt("label"))
        .arg(opt("workspace"))
        .arg(
            opt("split")
                .default_value("right")
                .value_parser(["right", "down"]),
        )
        .arg(opt("target"))
        .arg(bool_opt("no-focus"))
        .arg(json_flag());
    let focus_dir = Command::new("focus-dir")
        .about("Focus a neighboring pane (pane.focus_direction)")
        .arg(direction_arg("direction").required(true))
        .arg(json_flag());
    let move_tab = Command::new("move-tab")
        .about("Move a Herdr tab (tab.move)")
        .arg(str_arg("tab_id").required(true))
        .arg(
            opt("index")
                .value_parser(clap::value_parser!(i64))
                .help("Put it before the tab now at this place, counted from 0; the number of tabs puts it last"),
        )
        .arg(opt("workspace"))
        .arg(json_flag());
    let rename_pane = Command::new("rename-pane")
        .about("Rename a Herdr pane (pane.rename)")
        .arg(str_arg("pane_id").required(true))
        .arg(str_arg("label").required(true))
        .arg(json_flag());
    let rename_agent = Command::new("rename-agent")
        .about("Rename a Herdr agent (agent.rename)")
        .arg(str_arg("target").required(true))
        .arg(str_arg("label").required(true))
        .arg(json_flag());
    let start_agent = timeout_args(
        Command::new("start-agent")
            .about("Start a named agent in an existing shell pane (agent.start)")
            .arg(str_arg("name").required(true))
            .arg(opt("kind"))
            .arg(opt("agent"))
            .arg(opt("pane").required(true)),
    )
    .arg(json_flag());
    let notify = Command::new("notify")
        .about("Show a Herdr notification (notification.show)")
        .arg(str_arg("title").required(true))
        .arg(opt("body"))
        .arg(json_flag());
    let wait_output = timeout_args(
        Command::new("wait-output")
            .about("Wait for pane output (pane.wait_for_output)")
            .arg(str_arg("pane_id").required(true))
            .arg(str_arg("pattern"))
            .arg(opt("match"))
            .arg(opt("regex")),
    )
    .arg(json_flag());
    let agent_prompt = timeout_args(
        Command::new("agent-prompt")
            .about("Submit an agent prompt (optional --wait / --until)")
            .arg(str_arg("target").required(true))
            .arg(str_arg("prompt").required(true).num_args(1..))
            .arg(bool_opt("wait"))
            .arg(opt("until")),
    )
    .arg(json_flag());
    let agent_wait = timeout_args(
        Command::new("agent-wait")
            .about("Wait for semantic agent state")
            .arg(str_arg("target").required(true))
            .arg(opt("until")),
    )
    .arg(json_flag());
    let agent_explain = Command::new("agent-explain")
        .about("Explain agent/pane state (agent.explain; Herdr-only)")
        .arg(str_arg("target").required(true))
        .arg(json_flag());
    let agent_view = Command::new("agent-view")
        .about("Set/clear agent view (agent.view.*; Herdr-only)")
        .arg(str_arg("target").required(true))
        .arg(str_arg("view"))
        .arg(bool_opt("clear"))
        .arg(json_flag());
    let process_info = Command::new("process-info")
        .about("Show pane process info (pane.process_info; Herdr-only)")
        .arg(str_arg("pane_id").required(true))
        .arg(json_flag());
    let release_agent = Command::new("release-agent")
        .about("Release agent on a pane (pane.release_agent; Herdr-only)")
        .arg(str_arg("pane_id").required(true))
        .arg(opt("source").help("Release only the claim of this source (default: every claim)"))
        .arg(opt("agent").help("Agent label of that claim (default: the pane's agent)"))
        .arg(json_flag());
    let clear_agent_authority = Command::new("clear-agent-authority")
        .about("Clear pane agent authority (pane.clear_agent_authority)")
        .arg(str_arg("pane_id").required(true))
        .arg(json_flag());
    let window_title = Command::new("window-title")
        .about("Set/clear Herdr client window title (client.window_title.*)")
        .arg(str_arg("title"))
        .arg(bool_opt("clear"))
        .arg(json_flag());
    let layout_apply = Command::new("layout-apply")
        .about("Open a new tab with a layout tree JSON (layout.apply)")
        .arg(opt("tree").required(true))
        .arg(opt("tab").help("Replace this tab: its panes and their programs are closed"))
        .arg(bool_opt("force").help("Needed with --tab"))
        .arg(json_flag());
    let manifests = Command::new("manifests")
        .about("List/reload Herdr agent manifests (server.agent_manifests)")
        .arg(bool_opt("reload"))
        .arg(json_flag());
    let worktree = Command::new("worktree")
        .about("Herdr worktree list/create/open/remove (no tmux analogue)")
        .arg(
            str_arg("action")
                .required(true)
                .value_parser(["list", "create", "open", "remove"]),
        )
        .arg(str_arg("target"))
        .arg(opt("path"))
        .arg(opt("name"))
        .arg(json_flag());
    let workspace_move = Command::new("workspace-move")
        .about("Move a workspace or block (workspace.move / move_block)")
        .arg(str_arg("workspace_id").required(true))
        .arg(
            opt("index")
                .value_parser(clap::value_parser!(i64))
                .help("Put it before the workspace now at this place, counted from 0; the number of workspaces puts it last"),
        )
        .arg(opt("block"))
        .arg(json_flag());
    let sidebar = Command::new("sidebar")
        .about("Run the native cmux sidebar plugin TUI")
        .arg(bool_opt("once"));
    let update_install = Command::new("install")
        .arg(opt("manifest-url").required(true))
        .arg(opt("channel").default_value("preview"))
        .arg(opt("herdr"))
        .arg(json_flag());
    let update_uninstall = Command::new("uninstall").arg(opt("herdr")).arg(json_flag());
    let update_run = Command::new("run").arg(opt("herdr")).arg(json_flag());
    let update_status = Command::new("status").arg(opt("herdr")).arg(json_flag());
    let update_service = Command::new("update-service")
        .about("Manage the transactional Herdr auto-update service")
        .subcommand_required(true)
        .arg_required_else_help(true)
        .subcommands([update_install, update_uninstall, update_run, update_status]);
    let machines = Command::new("machines")
        .about("List this computer and the machines saved in Herdr, with state and workspaces, or show them in cmux")
        .arg(json_flag())
        .args_conflicts_with_subcommands(true)
        .subcommands([
            machine_names(Command::new("open").about(
                "Show each machine as a group of cmux workspaces, one for each Herdr workspace",
            )),
            Command::new("watch")
                .about("Keep the opened machines current until it is stopped")
                .arg(
                    opt("interval")
                        .value_name("SECONDS")
                        .value_parser(clap::value_parser!(f64))
                        .default_value("3"),
                ),
            machine_names(
                Command::new("close")
                    .about("Remove machines from cmux; only what the plugin made. Herdr goes on"),
            ),
            Command::new("go")
                .about("Show one workspace of an opened machine")
                .arg(str_arg("machine_name").value_name("MACHINE").required(true))
                .arg(
                    str_arg("workspace")
                        .value_name("WORKSPACE")
                        .required(true)
                        .help("Its title or its id in Herdr"),
                ),
        ]);

    Command::new("cmux-herdr")
        .about("cmux plugin for Herdr — project Herdr into cmux chrome the way cmux ssh-tmux projects remote tmux (status pills, tab/pane mirror, sessions/attach/detach/restore).")
        .version(VERSION.as_str()).subcommand_required(true).arg_required_else_help(true)
        .arg(
            opt("socket")
                .value_name("PATH")
                .global(true)
                .help("Herdr server to talk to, as the absolute path of its socket (default: HERDR_SOCKET_PATH)"),
        )
        .arg(
            opt("machine")
                .value_name("NAME")
                .global(true)
                .help("Talk to the Herdr server of this saved machine over ssh (`cmux-herdr machines` lists them)"),
        )
        .subcommands([status, doctor, lease, tree, sync, watch, mirror, attach_pane,
            focus_tab, focus_pane, focus_workspace, focus_agent, read_pane, read_agent,
            split, agents, associations, lock_title, unlock_title, clear, json_dump,
            send_key, observe, sessions, rail, attach, detach, restore, api, new_tab, close_tab,
            rename_tab, new_workspace, close_workspace, rename_workspace, close_pane,
            zoom_pane, resize_pane, swap_pane, send, neighbor, layout, set_ratio,
            move_pane, focus_dir, move_tab, rename_pane, rename_agent, start_agent,
            notify, wait_output, agent_prompt, agent_wait, agent_explain, agent_view,
            process_info, release_agent, clear_agent_authority, window_title,
            layout_apply, manifests, worktree, workspace_move, sidebar, update_service, machines])
}

fn s<'a>(m: &'a ArgMatches, key: &str) -> Option<&'a str> {
    m.get_one::<String>(key).map(String::as_str)
}
fn b(m: &ArgMatches, key: &str) -> bool {
    m.get_flag(key)
}
fn strings(m: &ArgMatches, key: &str) -> Vec<String> {
    m.get_many::<String>(key)
        .map(|v| v.cloned().collect())
        .unwrap_or_default()
}
fn timeout_ms(m: &ArgMatches) -> Option<i64> {
    m.get_one::<i64>("timeout")
        .copied()
        .or_else(|| m.get_one::<i64>("timeout-ms").copied())
}
fn insert_str(map: &mut Map<String, Value>, key: &str, value: Option<&str>) {
    if let Some(value) = value.filter(|v| !v.is_empty()) {
        map.insert(key.into(), Value::String(value.into()));
    }
}
fn pretty(value: &Value) {
    println!(
        "{}",
        serde_json::to_string_pretty(value).expect("JSON serialization")
    );
}
fn die(message: impl std::fmt::Display) -> i32 {
    eprintln!("cmux-herdr: {message}");
    1
}
fn ensure_herdr() -> Result<(), i32> {
    if bridge::herdr_available() {
        Ok(())
    } else {
        Err(die(
            "herdr was not found in this environment. cmux-herdr mirrors a live Herdr session the same way cmux ssh-tmux mirrors tmux.\nRun inside a Herdr pane nested in cmux, or start herdr and set HERDR_SOCKET_PATH.",
        ))
    }
}
fn call_api(method: &str, params: Value) -> Result<ApiOutcome, ApiError> {
    let mut api = HerdrApi::new(None, API_TIMEOUT).with_cli_runner(&bridge::ProcessCliRunner);
    api.call(method, params, false)
}
fn print_api(outcome: ApiOutcome, json_output: bool, line: Option<String>) -> i32 {
    if let Some(line) = line.as_deref().filter(|_| !json_output) {
        println!("{line}");
    }
    if json_output || line.is_none() {
        pretty(&outcome.to_json());
    }
    if outcome.ok {
        0
    } else {
        2
    }
}
fn run_api(m: &ArgMatches, method: &str, params: Value, line: Option<String>) -> i32 {
    match call_api(method, params) {
        Ok(outcome) => print_api(outcome, b(m, "json"), line),
        Err(error) => die(error),
    }
}

fn generic_dispatch(name: &str, m: &ArgMatches) -> Option<i32> {
    let mut p = Map::new();
    let (method, line): (&str, Option<String>) = match name {
        "new-tab" => {
            insert_str(&mut p, "label", s(m, "label"));
            insert_str(&mut p, "workspace_id", s(m, "workspace"));
            ("tab.create", Some("created tab".into()))
        }
        "close-tab" => {
            let id = s(m, "tab_id").unwrap();
            insert_str(&mut p, "tab_id", Some(id));
            ("tab.close", Some(format!("closed tab {id}")))
        }
        "rename-tab" => {
            let id = s(m, "tab_id").unwrap();
            insert_str(&mut p, "tab_id", Some(id));
            insert_str(&mut p, "label", s(m, "label"));
            ("tab.rename", Some(format!("renamed tab {id}")))
        }
        "new-workspace" => {
            insert_str(&mut p, "label", s(m, "label"));
            insert_str(&mut p, "cwd", s(m, "cwd"));
            ("workspace.create", Some("created workspace".into()))
        }
        "close-workspace" => {
            let id = s(m, "workspace_id").unwrap();
            insert_str(&mut p, "workspace_id", Some(id));
            ("workspace.close", Some(format!("closed workspace {id}")))
        }
        "rename-workspace" => {
            let id = s(m, "workspace_id").unwrap();
            insert_str(&mut p, "workspace_id", Some(id));
            insert_str(&mut p, "label", s(m, "label"));
            ("workspace.rename", Some(format!("renamed workspace {id}")))
        }
        "zoom-pane" => {
            insert_str(&mut p, "pane_id", s(m, "pane_id"));
            insert_str(&mut p, "mode", s(m, "mode"));
            ("pane.zoom", Some(format!("zoom {}", s(m, "mode").unwrap())))
        }
        "resize-pane" => {
            insert_str(&mut p, "pane_id", s(m, "pane_id"));
            insert_str(&mut p, "direction", s(m, "direction"));
            p.insert("amount".into(), json!(*m.get_one::<f64>("amount").unwrap()));
            ("pane.resize", Some("resized pane".into()))
        }
        "swap-pane" => {
            insert_str(&mut p, "pane_id", s(m, "pane_id"));
            if let Some(target) = s(m, "target") {
                insert_str(&mut p, "source_pane_id", s(m, "pane_id"));
                insert_str(&mut p, "target_pane_id", Some(target));
            }
            insert_str(&mut p, "direction", s(m, "direction"));
            ("pane.swap", Some("swapped pane".into()))
        }
        "send" => {
            let id = s(m, "pane_id").unwrap();
            insert_str(&mut p, "pane_id", Some(id));
            p.insert("text".into(), Value::String(strings(m, "text").join(" ")));
            ("pane.send_text", Some(format!("sent text to {id}")))
        }
        "neighbor" => {
            insert_str(&mut p, "pane_id", s(m, "pane_id"));
            insert_str(&mut p, "direction", s(m, "direction"));
            ("pane.neighbor", None)
        }
        "layout" => {
            insert_str(&mut p, "tab_id", s(m, "tab"));
            insert_str(&mut p, "pane_id", s(m, "pane"));
            ("layout.export", None)
        }
        "focus-dir" => {
            let d = s(m, "direction").unwrap();
            insert_str(&mut p, "direction", Some(d));
            ("pane.focus_direction", Some(format!("focus {d}")))
        }
        "move-tab" => {
            let id = s(m, "tab_id").unwrap();
            let Some(index) = m.get_one::<i64>("index") else {
                return Some(die("move-tab: pass --index N"));
            };
            if s(m, "workspace").is_some_and(|ws| !id.starts_with(&format!("{ws}:"))) {
                return Some(die(
                    "move-tab: Herdr moves a tab only inside its workspace; drop --workspace",
                ));
            }
            insert_str(&mut p, "tab_id", Some(id));
            p.insert("insert_index".into(), json!(index));
            ("tab.move", Some(format!("moved tab {id}")))
        }
        "rename-pane" => {
            let id = s(m, "pane_id").unwrap();
            insert_str(&mut p, "pane_id", Some(id));
            insert_str(&mut p, "label", s(m, "label"));
            ("pane.rename", Some(format!("renamed pane {id}")))
        }
        "rename-agent" => {
            let target = s(m, "target").unwrap();
            insert_str(&mut p, "target", Some(target));
            insert_str(&mut p, "name", s(m, "label"));
            ("agent.rename", Some(format!("renamed agent {target}")))
        }
        "notify" => {
            insert_str(&mut p, "title", s(m, "title"));
            insert_str(&mut p, "body", s(m, "body"));
            ("notification.show", Some("notified".into()))
        }
        "agent-explain" => {
            let target = s(m, "target").unwrap();
            insert_str(&mut p, "target", Some(target));
            ("agent.explain", Some(format!("explain {target}")))
        }
        "process-info" => {
            let id = s(m, "pane_id").unwrap();
            insert_str(&mut p, "pane_id", Some(id));
            ("pane.process_info", Some(format!("process {id}")))
        }
        "clear-agent-authority" => {
            let id = s(m, "pane_id").unwrap();
            insert_str(&mut p, "pane_id", Some(id));
            (
                "pane.clear_agent_authority",
                Some(format!("cleared authority {id}")),
            )
        }
        _ => return None,
    };
    Some(run_api(m, method, Value::Object(p), line))
}

fn dispatch(name: &str, m: &ArgMatches) -> i32 {
    if let Some(code) = generic_dispatch(name, m) {
        return code;
    }
    match name {
        "api" => cmd_api(m),
        "set-ratio" => cmd_set_ratio(m),
        "move-pane" => cmd_move_pane(m),
        "release-agent" => cmd_release_agent(m),
        "start-agent" => cmd_start_agent(m),
        "wait-output" => cmd_wait_output(m),
        "agent-prompt" => cmd_agent_prompt(m),
        "agent-wait" => cmd_agent_wait(m),
        "agent-view" => cmd_agent_view(m),
        "window-title" => cmd_window_title(m),
        "layout-apply" => cmd_layout_apply(m),
        "manifests" => cmd_manifests(m),
        "worktree" => cmd_worktree(m),
        "workspace-move" => cmd_workspace_move(m),
        "close-pane" => cmd_close_pane(m),
        "focus-tab" => cmd_focus_tab(m),
        "focus-pane" => cmd_focus_target(m, "pane"),
        "focus-workspace" => cmd_focus_target(m, "workspace"),
        "focus-agent" => cmd_focus_target(m, "agent"),
        "read-pane" => cmd_read(m, false),
        "read-agent" => cmd_read(m, true),
        "split" => cmd_split(m),
        "agents" => cmd_agents(m),
        "rail" => cmd_rail(m),
        "tree" => cmd_tree(m),
        "json-dump" => cmd_json_dump(),
        "associations" => cmd_associations(m),
        "lock-title" => cmd_title_lock(m, true),
        "unlock-title" => cmd_title_lock(m, false),
        "clear" => cmd_clear(m),
        "sync" => cmd_sync(m),
        "status" => cmd_status(m),
        "doctor" => cmd_doctor(m),
        "lease" => cmd_lease(m),
        "send-key" => cmd_send_key(m),
        "mirror" => cmd_mirror(m),
        "watch" => cmd_watch(m),
        "attach-pane" => cmd_attach_pane(m),
        "attach" | "detach" | "restore" | "observe" | "sessions" => cmd_live(name, m),
        "sidebar" => {
            let args = if b(m, "once") {
                vec!["--once".into()]
            } else {
                vec![]
            };
            crate::sidebar::main(&args)
        }
        "update-service" => cmd_update_service(m),
        "machines" => cmd_machines(m),
        _ => unreachable!("clap produced an unregistered subcommand: {name}"),
    }
}

fn cmd_machines(m: &ArgMatches) -> i32 {
    use crate::{machine_commands, machine_watch};
    let Some((name, m)) = m.subcommand() else {
        return crate::machine_list::print_machines(b(m, "json"));
    };
    let result = match name {
        "open" => match machine_commands::open_machines(&strings(m, "names"), b(m, "all")) {
            Ok(false) => return 1,
            result => result.map(|_| ()),
        },
        "close" => machine_commands::close_machines(&strings(m, "names"), b(m, "all")),
        "go" => {
            let text = |key: &str| s(m, key).unwrap_or_default();
            machine_commands::go_to_workspace(text("machine_name"), text("workspace"))
        }
        "watch" => {
            install_watch_signals();
            let seconds = m.get_one::<f64>("interval").copied().unwrap_or(3.0);
            if !seconds.is_finite() {
                return die(format!("the interval must be a number, not {seconds}"));
            }
            let interval = Duration::from_secs_f64(seconds.clamp(0.2, 60.0));
            machine_watch::watch_machines(interval, &WATCH_STOP)
        }
        _ => unreachable!("clap produced an unregistered subcommand: {name}"),
    };
    result.map_or_else(die, |()| 0)
}

/// Point this process and every `herdr` command it starts at `--socket`.
fn use_named_socket(m: &ArgMatches) -> Result<(), String> {
    let Some(given) = s(m, "socket") else {
        return Ok(());
    };
    let socket = crate::lifecycle::validate_socket_path(Some(given))
        .ok_or_else(|| format!("--socket needs an absolute path, not {given:?}"))?;
    use_socket(socket);
    Ok(())
}

fn use_socket(socket: String) {
    if std::env::var("HERDR_SOCKET_PATH").ok().as_ref() != Some(&socket) {
        // These belong to the server of the pane that this command runs in.
        for name in [
            "HERDR_PANE_ID",
            "HERDR_TAB_ID",
            "HERDR_WORKSPACE_ID",
            "HERDR_SERVER_PID",
        ] {
            std::env::remove_var(name);
        }
        std::env::set_var("HERDR_SOCKET_PATH", socket);
    }
}

/// Connect to the machine of `--machine` and point this process at it. The link
/// lasts as long as the returned value.
fn use_named_machine(
    matches: &ArgMatches,
    command: &str,
    m: &ArgMatches,
) -> Result<Option<MachineLink>, String> {
    let Some(name) = s(matches, "machine") else {
        return Ok(None);
    };
    if s(matches, "socket").is_some() {
        return Err("pass --machine or --socket, not both".into());
    }
    if let Some(reason) = find_machine_refusal(command, m) {
        return Err(format!("{command} does not work with --machine: {reason}"));
    }
    let is_group_viewer =
        command == "attach-pane" && std::env::var("CMUX_HERDR_KEEP_VIEWER").as_deref() == Ok("1");
    let connect = || {
        let machine = match std::env::var("CMUX_HERDR_MACHINE_SESSION") {
            Ok(session) if is_group_viewer => {
                match std::env::var("CMUX_HERDR_MACHINE_TARGET") {
                    // A new address in Herdr is not this viewer's machine: what
                    // it types must never run where it was not started for.
                    Ok(target) => crate::machine::find_machine_target(name, &session, &target)?,
                    Err(_) => crate::machine::find_machine_session(name, &session)?,
                }
            }
            _ => crate::machine::find_machine(name)?,
        };
        // A viewer waits for a machine that is away. Every other command says so.
        match command {
            "attach-pane" => MachineLink::start(&machine),
            _ => MachineLink::open(&machine),
        }
        .map_err(|failure| format!("machine {name:?}: {failure}. Nothing was sent."))
    };
    let link = if is_group_viewer {
        // A viewer whose machine does not exist any more ends instead of
        // waiting forever. An away machine is waited for, and so is a Herdr
        // that does not answer: it cannot prove that the machine is gone.
        let viewer_machine = || {
            match std::env::var("CMUX_HERDR_MACHINE_TARGET") {
                // Gone is only the address: another session of the same machine
                // is one that is away — the viewer waits for its own to come back.
                Ok(target) => crate::machine::machine_presence(name, |machine| {
                    machine.id == name && machine.target == target
                }),
                Err(_) => match std::env::var("CMUX_HERDR_MACHINE_SESSION") {
                    Ok(session) => crate::machine::machine_presence(name, |machine| {
                        machine.id == name && machine.session == session
                    }),
                    Err(_) => crate::machine::machine_presence(name, |machine| {
                        machine.id == name || machine.name == name
                    }),
                },
            }
        };
        let Some(link) = crate::mirror::wait_for_machine(connect, viewer_machine)? else {
            return Ok(None);
        };
        link
    } else {
        connect()?
    };
    use_socket(link.socket().to_string_lossy().into_owned());
    Ok(Some(link))
}

/// A command that is not named here does not take a machine.
fn find_machine_refusal(command: &str, m: &ArgMatches) -> Option<&'static str> {
    const LINK_ENDS: &str =
        "the link ends with the command, and what it opens would lose its server; use watch";
    match command {
        "watch" if b(m, "once") && !b(m, "pills-only") => Some(LINK_ENDS),
        "agents" if b(m, "rail") => Some(LINK_ENDS),
        "mirror" | "attach" | "restore" | "rail" => Some(LINK_ENDS),
        "worktree" => s(m, "path")
            .into_iter()
            .chain(s(m, "target").filter(|target| target.contains('/')))
            .any(|path| !path.starts_with('/'))
            .then_some("a path on another machine has to be absolute"),
        "watch"
        | "agents"
        | "status"
        | "tree"
        | "sync"
        | "attach-pane"
        | "focus-tab"
        | "focus-pane"
        | "focus-workspace"
        | "focus-agent"
        | "focus-dir"
        | "read-pane"
        | "read-agent"
        | "split"
        | "associations"
        | "lock-title"
        | "unlock-title"
        | "clear"
        | "json-dump"
        | "send-key"
        | "send"
        | "observe"
        | "sessions"
        | "lease"
        | "api"
        | "new-tab"
        | "close-tab"
        | "rename-tab"
        | "move-tab"
        | "new-workspace"
        | "close-workspace"
        | "rename-workspace"
        | "workspace-move"
        | "close-pane"
        | "zoom-pane"
        | "resize-pane"
        | "swap-pane"
        | "move-pane"
        | "rename-pane"
        | "neighbor"
        | "layout"
        | "set-ratio"
        | "layout-apply"
        | "rename-agent"
        | "start-agent"
        | "notify"
        | "wait-output"
        | "agent-prompt"
        | "agent-wait"
        | "agent-explain"
        | "agent-view"
        | "process-info"
        | "release-agent"
        | "clear-agent-authority"
        | "window-title"
        | "manifests" => None,
        _ => Some("it is about this computer"),
    }
}

/// Parse and dispatch process arguments, returning the exact process exit code.
pub fn run() -> i32 {
    run_from(std::env::args_os())
}

pub fn run_from<I, T>(args: I) -> i32
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    match build_parser().try_get_matches_from(args) {
        Ok(matches) => {
            let (name, sub) = matches.subcommand().expect("required subcommand");
            if let Err(error) = use_named_socket(&matches) {
                return die(error);
            }
            let _link = match use_named_machine(&matches, name, sub) {
                Ok(None) if s(&matches, "machine").is_some() => return 0,
                Ok(link) => link,
                Err(error) => return die(error),
            };
            dispatch(name, sub)
        }
        Err(error) => {
            let code = if matches!(
                error.kind(),
                clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion
            ) {
                0
            } else {
                2
            };
            let _ = error.print();
            code
        }
    }
}

fn cmd_api(m: &ArgMatches) -> i32 {
    if b(m, "list") {
        for method in api::allowed_methods() {
            println!("{method}");
        }
        return 0;
    }
    let Some(method) = s(m, "method") else {
        return die("api: pass a method or --list");
    };
    let params = match s(m, "params") {
        None => json!({}),
        Some(raw) => match serde_json::from_str::<Value>(raw) {
            Ok(Value::Null) => json!({}),
            Ok(v @ Value::Object(_)) => v,
            Ok(_) => return die("--params must be a JSON object"),
            Err(e) => return die(format!("invalid --params JSON: {e}")),
        },
    };
    run_api(m, method, params, None)
}
fn cmd_set_ratio(m: &ArgMatches) -> i32 {
    // One hop per split on the way: 0 or false is the first child.
    let path: Vec<bool> = match s(m, "path").map(serde_json::from_str::<Value>) {
        None => Vec::new(),
        Some(Ok(Value::Array(hops))) => {
            let sides = hops.iter().map(|hop| {
                hop.as_bool()
                    .or(hop.as_u64().filter(|n| *n < 2).map(|n| n == 1))
            });
            match sides.collect() {
                Some(path) => path,
                None => return die("--path hops must be 0 or 1"),
            }
        }
        Some(Ok(_)) => return die("--path must be a JSON array of hop indexes"),
        Some(Err(e)) => return die(format!("invalid --path JSON: {e}")),
    };
    let ratio = m.get_one::<f64>("ratio").unwrap().clamp(0.1, 0.9);
    let mut p = json!({"ratio":ratio,"path":path});
    if let Some(tab) = s(m, "tab") {
        p["tab_id"] = json!(tab)
    }
    run_api(
        m,
        "layout.set_split_ratio",
        p,
        Some("set split ratio".into()),
    )
}
fn cmd_move_pane(m: &ArgMatches) -> i32 {
    let id = s(m, "pane_id").unwrap();
    let dest = if b(m, "new-tab") {
        let mut d = json!({"type":"new_tab","label":s(m,"label").unwrap_or("moved")});
        if let Some(ws) = s(m, "workspace") {
            d["workspace_id"] = json!(ws)
        }
        d
    } else if let Some(tab) = s(m, "tab") {
        let mut d = json!({"type":"tab","tab_id":tab,"split":s(m,"split").unwrap()});
        if let Some(t) = s(m, "target") {
            d["target_pane_id"] = json!(t)
        }
        d
    } else {
        return die("move-pane: pass --tab or --new-tab");
    };
    run_api(
        m,
        "pane.move",
        json!({"pane_id":id,"destination":dest,"focus":!b(m,"no-focus")}),
        Some(format!("moved {id}")),
    )
}
fn cmd_release_agent(m: &ArgMatches) -> i32 {
    let id = s(m, "pane_id").unwrap();
    let line = Some(format!("released agent {id}"));
    // Herdr ignores a release from a source that has no claim on the pane.
    let Some(source) = s(m, "source") else {
        return run_api(
            m,
            "pane.clear_agent_authority",
            json!({"pane_id": id}),
            line,
        );
    };
    let agent = match s(m, "agent") {
        Some(agent) => agent.to_string(),
        None => match call_api("pane.get", json!({"pane_id": id})) {
            Ok(outcome) => match outcome.result["pane"]["agent"].as_str() {
                Some(agent) => agent.to_string(),
                None => return die(format!("pane {id} has no agent")),
            },
            Err(error) => return die(error),
        },
    };
    run_api(
        m,
        "pane.release_agent",
        json!({"pane_id": id, "source": source, "agent": agent}),
        line,
    )
}
fn cmd_start_agent(m: &ArgMatches) -> i32 {
    let Some(kind) = s(m, "kind").or_else(|| s(m, "agent")) else {
        return die("start-agent: --kind is required (Herdr agent kind, e.g. codex)");
    };
    let mut p = json!({"name":s(m,"name").unwrap(),"kind":kind,"pane_id":s(m,"pane").unwrap()});
    if let Some(t) = timeout_ms(m) {
        p["timeout_ms"] = json!(t)
    }
    run_api(
        m,
        "agent.start",
        p,
        Some(format!(
            "started {} on {}",
            s(m, "name").unwrap(),
            s(m, "pane").unwrap()
        )),
    )
}
fn cmd_wait_output(m: &ArgMatches) -> i32 {
    let condition = if let Some(regex) = s(m, "regex") {
        json!({"type": "regex", "value": regex})
    } else if let Some(literal) = s(m, "match").or_else(|| s(m, "pattern")) {
        json!({"type": "substring", "value": literal})
    } else {
        return die("wait-output: pass --match TEXT or --regex PATTERN");
    };
    let mut p = json!({"pane_id":s(m,"pane_id").unwrap(),"source":"recent","match":condition});
    if let Some(t) = timeout_ms(m) {
        p["timeout_ms"] = json!(t)
    }
    run_api(
        m,
        "pane.wait_for_output",
        p,
        Some(format!("wait output {}", s(m, "pane_id").unwrap())),
    )
}
fn cmd_agent_prompt(m: &ArgMatches) -> i32 {
    let target = s(m, "target").unwrap();
    let mut p = json!({"target":target,"text":strings(m,"prompt").join(" ")});
    if b(m, "wait") || s(m, "until").is_some() {
        p["wait"] = json!({});
        add_wait_options(m, &mut p["wait"]);
    }
    run_api(m, "agent.prompt", p, Some(format!("prompted {target}")))
}
/// `--until` takes one state or several separated by commas.
fn add_wait_options(m: &ArgMatches, params: &mut Value) {
    if let Some(until) = s(m, "until") {
        params["until"] = until.split(',').map(str::trim).collect();
    }
    if let Some(timeout) = timeout_ms(m) {
        params["timeout_ms"] = json!(timeout);
    }
}
fn cmd_agent_wait(m: &ArgMatches) -> i32 {
    let target = s(m, "target").unwrap();
    let mut p = json!({"target":target});
    add_wait_options(m, &mut p);
    run_api(
        m,
        "agent.wait",
        p,
        Some(format!(
            "wait {} {target}",
            s(m, "until").unwrap_or("settled")
        )),
    )
}
fn cmd_agent_view(m: &ArgMatches) -> i32 {
    // Herdr keeps one view per source, so the target names that source.
    let source = s(m, "target").unwrap();
    if b(m, "clear") {
        return run_api(
            m,
            "agent.view.clear",
            json!({"source": source}),
            Some(format!("cleared view {source}")),
        );
    }
    let Some(view) = s(m, "view") else {
        return die("agent-view: pass VIEW or --clear");
    };
    let mut p = match serde_json::from_str(view) {
        Ok(fields @ Value::Object(_)) => fields,
        _ => json!({"label": view}),
    };
    p["source"] = json!(source);
    run_api(
        m,
        "agent.view.set",
        p,
        Some(format!("view {source}={view}")),
    )
}
fn cmd_window_title(m: &ArgMatches) -> i32 {
    if b(m, "clear") {
        return run_api(
            m,
            "client.window_title.clear",
            json!({}),
            Some("cleared window title".into()),
        );
    }
    let Some(title) = s(m, "title") else {
        return die("window-title: pass TITLE or --clear");
    };
    run_api(
        m,
        "client.window_title.set",
        json!({"title":title}),
        Some("set window title".into()),
    )
}
fn cmd_layout_apply(m: &ArgMatches) -> i32 {
    let tree = match serde_json::from_str::<Value>(s(m, "tree").unwrap()) {
        Ok(v) => v,
        Err(e) => return die(format!("invalid --tree JSON: {e}")),
    };
    // Also take what `layout` and `layout --json` print.
    let root = ["/result/layout/root", "/layout/root", "/root"]
        .iter()
        .find_map(|place| tree.pointer(place))
        .unwrap_or(&tree);
    let mut p = json!({"root": root});
    if let Some(tab) = s(m, "tab") {
        if !b(m, "force") {
            return die(format!(
                "layout-apply: this closes every pane of tab {tab} and starts new ones; pass --force to do that"
            ));
        }
        p["tab_id"] = json!(tab)
    }
    run_api(m, "layout.apply", p, Some("applied layout".into()))
}
fn cmd_manifests(m: &ArgMatches) -> i32 {
    if b(m, "reload") {
        run_api(
            m,
            "server.reload_agent_manifests",
            json!({}),
            Some("reloaded agent manifests".into()),
        )
    } else {
        run_api(
            m,
            "server.agent_manifests",
            json!({}),
            Some("agent manifests".into()),
        )
    }
}
fn absolute_path(path: &str) -> String {
    std::path::absolute(path)
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_else(|_| path.into())
}
/// Also through a symbolic link, as for /tmp on macOS.
fn is_same_path(one: &str, other: &str) -> bool {
    let resolve = |path: &str| std::fs::canonicalize(path).unwrap_or_else(|_| path.into());
    resolve(one) == resolve(other)
}
/// Herdr removes a worktree by the workspace that shows it.
fn find_worktree_workspace(path: &str) -> Result<String, String> {
    let outcome =
        call_api("worktree.list", json!({"cwd": path})).map_err(|error| error.to_string())?;
    outcome.result["worktrees"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|worktree| {
            worktree["path"]
                .as_str()
                .is_some_and(|other| is_same_path(other, path))
        })
        .and_then(|worktree| worktree["open_workspace_id"].as_str())
        .map(str::to_string)
        .ok_or_else(|| format!("worktree {path} is not open in Herdr; run: worktree open {path}"))
}
fn cmd_worktree(m: &ArgMatches) -> i32 {
    let action = s(m, "action").unwrap();
    let (method, p, line) = match action {
        "list" => ("worktree.list", json!({}), "worktrees".into()),
        "create" => {
            let mut p = json!({});
            if let Some(v) = s(m, "path") {
                p["path"] = json!(absolute_path(v))
            }
            if let Some(v) = s(m, "name") {
                p["branch"] = json!(v)
            }
            ("worktree.create", p, "created worktree".into())
        }
        "open" | "remove" => {
            let Some(t) = s(m, "target") else {
                return die(format!("worktree {action}: pass TARGET id/path"));
            };
            let path = t.contains('/').then(|| absolute_path(t));
            if action == "open" {
                // The path also tells Herdr which repository is meant.
                let p = path.map_or_else(
                    || json!({"branch": t}),
                    |path| json!({"path": path, "cwd": path}),
                );
                ("worktree.open", p, format!("opened worktree {t}"))
            } else {
                let workspace = match path.map(|path| find_worktree_workspace(&path)) {
                    None => t.to_string(),
                    Some(Ok(workspace)) => workspace,
                    Some(Err(error)) => return die(error),
                };
                (
                    "worktree.remove",
                    json!({"workspace_id": workspace}),
                    format!("removed worktree {t}"),
                )
            }
        }
        _ => unreachable!(),
    };
    run_api(m, method, p, Some(line))
}
fn cmd_workspace_move(m: &ArgMatches) -> i32 {
    let id = s(m, "workspace_id").unwrap();
    let index = m.get_one::<i64>("index");
    let Some(block) = s(m, "block") else {
        let Some(index) = index else {
            return die("workspace-move: pass --index N");
        };
        return run_api(
            m,
            "workspace.move",
            json!({"workspace_id": id, "insert_index": index}),
            Some(format!("moved workspace {id}")),
        );
    };
    // `--block` names the workspaces that move along, separated by commas.
    let moved: Vec<&str> = std::iter::once(id)
        .chain(block.split(',').map(str::trim))
        .collect();
    let mut p = json!({"workspace_ids": moved});
    if let Some(index) = index {
        let outcome = match call_api("workspace.list", json!({})) {
            Ok(outcome) => outcome,
            Err(error) => return die(error),
        };
        let before = outcome.result["workspaces"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|workspace| workspace["workspace_id"].as_str())
            .skip(usize::try_from(*index).unwrap_or(0))
            .find(|workspace| !moved.contains(workspace));
        if let Some(before) = before {
            p["before_workspace_id"] = json!(before);
        }
    }
    run_api(
        m,
        "workspace.move_block",
        p,
        Some(format!("moved block {id}")),
    )
}

fn cmd_close_pane(m: &ArgMatches) -> i32 {
    if let Err(code) = ensure_herdr() {
        return code;
    }
    let pane_id = s(m, "pane_id").unwrap();
    if !b(m, "force") {
        match call_api("pane.get", json!({"pane_id": pane_id})) {
            Ok(outcome) => {
                if let Some(status) = api::extract_agent_status(&outcome.result) {
                    let intent =
                        crate::control::close_intent("user_pane", Some(pane_id), Some(&status));
                    if intent.action == "confirm_then_close_pane" {
                        return die(format!(
                            "pane {pane_id} is busy (agent_status={status}); pass --force to close"
                        ));
                    }
                }
            }
            Err(error) => return die(error),
        }
    }
    run_api(
        m,
        "pane.close",
        json!({"pane_id": pane_id}),
        Some(format!("closed pane {pane_id}")),
    )
}

fn cmd_focus_tab(_m: &ArgMatches) -> i32 {
    if let Err(code) = ensure_herdr() {
        return code;
    }
    let target = s(_m, "target").unwrap();
    let tabs = match bridge::fetch_tabs() {
        Ok(value) => value,
        Err(error) => return die(error),
    };
    let tab_id = if let Some(tab) = tabs.iter().find(|tab| tab.tab_id == target) {
        tab.tab_id.clone()
    } else {
        let needle = target.to_lowercase();
        let exact: Vec<_> = tabs
            .iter()
            .filter(|tab| tab.label.as_deref().unwrap_or("").to_lowercase() == needle)
            .collect();
        let matches = if exact.is_empty() {
            tabs.iter()
                .filter(|tab| {
                    tab.label
                        .as_deref()
                        .unwrap_or("")
                        .to_lowercase()
                        .starts_with(&needle)
                })
                .collect::<Vec<_>>()
        } else {
            exact
        };
        match matches.as_slice() {
            [tab] => tab.tab_id.clone(),
            [] => return die(format!("tab not found: {target}")),
            ambiguous => {
                let options = ambiguous
                    .iter()
                    .take(8)
                    .map(|tab| format!("{}({})", tab.tab_id, tab.label.as_deref().unwrap_or("")))
                    .collect::<Vec<_>>()
                    .join(", ");
                return die(format!("ambiguous tab label '{target}': {options}"));
            }
        }
    };
    match call_api("tab.focus", json!({"tab_id": tab_id})) {
        Ok(_) => {
            println!("focused tab {tab_id}");
            0
        }
        Err(error) => die(error),
    }
}

fn cmd_focus_target(m: &ArgMatches, kind: &str) -> i32 {
    if let Err(code) = ensure_herdr() {
        return code;
    }
    let (target, method, params) = match kind {
        "workspace" => {
            let value = s(m, "workspace_id").unwrap();
            (value, "workspace.focus", json!({"workspace_id":value}))
        }
        "pane" => {
            let value = s(m, "pane_id").unwrap();
            (value, "pane.focus", json!({"pane_id":value}))
        }
        _ => {
            let value = s(m, "target").unwrap();
            (value, "agent.focus", json!({"target":value}))
        }
    };
    match call_api(method, params) {
        Ok(_) => {
            println!("focused {kind} {target}");
            0
        }
        Err(error) => die(error),
    }
}

fn cmd_read(m: &ArgMatches, agent: bool) -> i32 {
    if let Err(code) = ensure_herdr() {
        return code;
    }
    let target = s(m, if agent { "target" } else { "pane_id" }).unwrap();
    let mut params = json!({"pane_id":target,"target":target});
    for key in ["source", "format"] {
        if let Some(value) = s(m, key) {
            params[key] = json!(value);
        }
    }
    if let Some(lines) = m.get_one::<i64>("lines") {
        params["lines"] = json!(lines);
    }
    if b(m, "ansi") {
        params["ansi"] = json!(true);
    }
    if !agent && b(m, "raw") {
        params["raw"] = json!(true);
    }
    let kind = if agent { "agent" } else { "pane" };
    let mut argv = vec![kind.to_string(), "read".to_string(), target.to_string()];
    for key in ["source", "lines", "format"] {
        if let Some(value) = params.get(key).filter(|value| !value.is_null()) {
            argv.extend([format!("--{key}"), plain(value)]);
        }
    }
    if b(m, "ansi") {
        argv.push("--ansi".into());
    }
    if !agent && b(m, "raw") {
        argv.push("--raw".into());
    }
    let Some(herdr) = bridge::which("herdr") else {
        return die("herdr not found on PATH");
    };
    let mut command = Vec::with_capacity(argv.len() + 1);
    command.push(herdr);
    command.extend(argv);
    let refs: Vec<&str> = command.iter().map(String::as_str).collect();
    let output = match bridge::run_cmd(&refs, Duration::from_secs(15), None) {
        Ok(output) => output,
        Err(error) => return die(error),
    };
    print!("{}", output.stdout);
    if !output.stdout.is_empty() && !output.stdout.ends_with('\n') {
        println!();
    }
    eprint!("{}", output.stderr);
    if !output.stderr.is_empty() && !output.stderr.ends_with('\n') {
        eprintln!();
    }
    output.returncode
}

fn cmd_split(m: &ArgMatches) -> i32 {
    if let Err(code) = ensure_herdr() {
        return code;
    }
    match call_api("pane.split", json!({"direction":s(m,"direction").unwrap()})) {
        Ok(outcome) => {
            if outcome.result.is_object() || outcome.result.is_array() {
                pretty(&outcome.result)
            } else {
                println!("{}", plain(&outcome.result))
            }
            0
        }
        Err(error) => die(error),
    }
}

fn plain(value: &Value) -> String {
    match value {
        Value::String(v) => v.clone(),
        Value::Null => "None".into(),
        Value::Bool(v) => {
            if *v {
                "True".into()
            } else {
                "False".into()
            }
        }
        _ => value.to_string(),
    }
}

fn fetch_snapshot() -> Result<crate::model::Snapshot, BridgeError> {
    let mut api = bridge::herdr_api();
    bridge::fetch_snapshot(&mut api)
}

fn cmd_agents(m: &ArgMatches) -> i32 {
    if b(m, "rail") {
        return cmd_rail(m);
    }
    if let Err(code) = ensure_herdr() {
        return code;
    }
    let agents = match bridge::fetch_agents() {
        Ok(v) => v,
        Err(e) => return die(e),
    };
    if b(m, "json") {
        pretty(&Value::Array(agents.into_iter().map(|a| a.raw).collect()));
        return 0;
    }
    if agents.is_empty() {
        println!("(no agents)");
        return 0;
    }
    for a in agents {
        let mark = if a.focused { "▶" } else { " " };
        let label = a.label.as_deref().unwrap_or("");
        let tail = if label.is_empty() {
            a.terminal_title
                .as_deref()
                .unwrap_or("")
                .chars()
                .take(40)
                .collect()
        } else {
            label.to_string()
        };
        println!(
            "{mark} {:10}  {:8}  {:10}  {:8}  {}",
            a.pane_id,
            a.tab_id,
            a.agent.as_deref().unwrap_or("-"),
            a.agent_status,
            tail
        );
    }
    0
}

fn current_socket_path() -> String {
    std::env::var("HERDR_SOCKET_PATH")
        .ok()
        .filter(|socket| !socket.is_empty())
        .unwrap_or_else(|| {
            crate::live::default_socket_path()
                .to_string_lossy()
                .into_owned()
        })
}

fn persist_rail_snapshot(snap: &crate::model::Snapshot, workspace: Option<&str>) -> Value {
    let fingerprint = state::collect_host_fingerprint(&SystemEnv);
    let socket = current_socket_path();
    let payload =
        crate::rail::project_and_persist(&SystemEnv, snap, &fingerprint, &socket, workspace);
    crate::rail::soft_publish_feed_events(workspace, &payload);
    payload
}

fn cmd_rail(m: &ArgMatches) -> i32 {
    let fingerprint = state::collect_host_fingerprint(&SystemEnv);
    let flag = |key: &str| {
        m.try_get_one::<bool>(key)
            .ok()
            .flatten()
            .copied()
            .unwrap_or(false)
    };
    if flag("read") {
        match crate::rail::load_rail_snapshot(&SystemEnv, &fingerprint) {
            Some(payload) => {
                pretty(&payload);
                return 0;
            }
            None => {
                return die(format!(
                    "no rail snapshot at {}",
                    crate::rail::rail_path(&SystemEnv, &fingerprint).display()
                ));
            }
        }
    }
    if let Err(code) = ensure_herdr() {
        return code;
    }
    let snap = match fetch_snapshot() {
        Ok(v) => v,
        Err(e) => return die(e),
    };
    let workspace = resolve_workspace(s(m, "workspace"));
    let socket = current_socket_path();
    let payload = if flag("no-write") {
        crate::rail::build_rail_payload(
            &snap,
            &fingerprint,
            &socket,
            crate::rail::load_rail_snapshot(&SystemEnv, &fingerprint).as_ref(),
            workspace.as_deref(),
        )
    } else {
        let payload = crate::rail::project_and_persist(
            &SystemEnv,
            &snap,
            &fingerprint,
            &socket,
            workspace.as_deref(),
        );
        crate::rail::soft_publish_feed_events(workspace.as_deref(), &payload);
        payload
    };
    if b(m, "json") || flag("rail") {
        // agents --rail and rail --json both emit the payload body.
        pretty(&payload);
    } else {
        let count = payload["agent_count"].as_u64().unwrap_or(0);
        let path = crate::rail::rail_path(&SystemEnv, &fingerprint);
        println!(
            "herdr rail: {count} agents → {} (dedupe herdr:<pane_id>; modes sessions/feed/dock)",
            path.display()
        );
        if let Some(agents) = payload["agents"].as_array() {
            for agent in agents {
                let mark = if agent["focused"].as_bool() == Some(true) {
                    "▶"
                } else {
                    " "
                };
                println!(
                    "{mark} {:18}  {:10}  {:8}  {}",
                    agent["status_key"].as_str().unwrap_or("-"),
                    agent["agent"].as_str().unwrap_or("-"),
                    agent["agent_status"].as_str().unwrap_or("-"),
                    agent["display_name"].as_str().unwrap_or("-"),
                );
            }
        }
    }
    0
}

fn cmd_tree(m: &ArgMatches) -> i32 {
    if let Err(code) = ensure_herdr() {
        return code;
    }
    let snap = match fetch_snapshot() {
        Ok(v) => v,
        Err(e) => return die(e),
    };
    if b(m, "json") {
        pretty(
            &json!({"workspaces":snap.workspaces.iter().map(|w|w.raw.clone()).collect::<Vec<_>>(),"tabs":snap.tabs.iter().map(|t|t.raw.clone()).collect::<Vec<_>>(),"panes":snap.panes.iter().map(|p|p.raw.clone()).collect::<Vec<_>>() }),
        );
    } else {
        println!("{}", format_tree(&snap));
    }
    0
}

fn format_tree(snap: &crate::model::Snapshot) -> String {
    let mut panes_by_tab: HashMap<&str, Vec<&crate::model::Pane>> = HashMap::new();
    for pane in &snap.panes {
        panes_by_tab.entry(&pane.tab_id).or_default().push(pane);
    }
    let mut tabs_by_ws: HashMap<&str, Vec<&crate::model::Tab>> = HashMap::new();
    for tab in &snap.tabs {
        tabs_by_ws.entry(&tab.workspace_id).or_default().push(tab);
    }
    let mut lines = Vec::new();
    for ws in &snap.workspaces {
        let mark = if ws.focused { "●" } else { "○" };
        let tabs = tabs_by_ws
            .get(ws.workspace_id.as_str())
            .cloned()
            .unwrap_or_default();
        lines.push(format!(
            "{mark} workspace {}  {}  [{}] tabs={} panes={}",
            ws.workspace_id,
            ws.label.as_deref().unwrap_or(&ws.workspace_id),
            ws.agent_status,
            if ws.tab_count != 0 {
                ws.tab_count
            } else {
                tabs.len() as i64
            },
            ws.pane_count
        ));
        let mut tabs = tabs;
        tabs.sort_by_key(|tab| {
            (
                tab.number.is_none(),
                tab.number.unwrap_or(0),
                tab.tab_id.clone(),
            )
        });
        let mut seen = HashSet::new();
        for tab in tabs {
            if !seen.insert(&tab.tab_id) {
                continue;
            }
            let panes = panes_by_tab
                .get(tab.tab_id.as_str())
                .cloned()
                .unwrap_or_default();
            let mark = if tab.focused { "▶" } else { "·" };
            lines.push(format!(
                "  {mark} tab {}  {}  [{}] panes={}",
                tab.tab_id,
                tab.label.as_deref().unwrap_or(&tab.tab_id),
                tab.agent_status,
                if tab.pane_count != 0 {
                    tab.pane_count
                } else {
                    panes.len() as i64
                }
            ));
            let mut panes = panes;
            panes.sort_by_key(|pane| (!pane.focused, pane.pane_id.clone()));
            for pane in panes {
                let mark = if pane.focused { "▶" } else { "·" };
                lines.push(format!(
                    "    {mark} pane {}  {}  [{}]  {}",
                    pane.pane_id,
                    pane.label.as_deref().unwrap_or(&pane.pane_id),
                    pane.agent_status,
                    pane.agent.as_deref().unwrap_or("-")
                ));
            }
        }
    }
    if lines.is_empty() {
        lines.push("(no herdr workspaces/panes)".into())
    }
    lines.join("\n")
}

fn cmd_json_dump() -> i32 {
    if let Err(code) = ensure_herdr() {
        return code;
    }
    let snap = match fetch_snapshot() {
        Ok(v) => v,
        Err(e) => return die(e),
    };
    let fetched_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64();
    let mut env = Map::new();
    for key in [
        "HERDR_ENV",
        "HERDR_PANE_ID",
        "HERDR_TAB_ID",
        "HERDR_WORKSPACE_ID",
        "HERDR_SOCKET_PATH",
        "CMUX_SURFACE_ID",
        "CMUX_TAB_ID",
        "CMUX_WORKSPACE_ID",
        "CMUX_SOCKET_PATH",
    ] {
        env.insert(
            key.into(),
            std::env::var(key).map(Value::String).unwrap_or(Value::Null),
        );
    }
    pretty(
        &json!({"fetched_at":fetched_at,"env":env,"cmux_resolved_workspace":resolve_workspace(None),"workspaces":snap.workspaces.iter().map(|w|w.raw.clone()).collect::<Vec<_>>(),"tabs":snap.tabs.iter().map(|t|t.raw.clone()).collect::<Vec<_>>(),"panes":snap.panes.iter().map(|p|p.raw.clone()).collect::<Vec<_>>() }),
    );
    0
}

fn cmd_associations(m: &ArgMatches) -> i32 {
    let fp = state::collect_host_fingerprint(&SystemEnv);
    let data = state::load_association_map(&SystemEnv, &fp);
    if b(m, "json") {
        pretty(&data)
    } else {
        println!("{}", state::format_associations(&SystemEnv, Some(&data)))
    }
    0
}
fn cmd_title_lock(m: &ArgMatches, locked: bool) -> i32 {
    let id = s(m, "pane_id").unwrap();
    match state::set_title_lock(&SystemEnv, id, locked, s(m, "title")) {
        Ok(entry) => {
            if locked {
                println!(
                    "locked title for {}: {}",
                    entry.get("pane_id").map(plain).unwrap_or_default(),
                    entry
                        .get("locked_title")
                        .filter(|v| !v.is_null())
                        .map(plain)
                        .unwrap_or_else(|| "-".into())
                )
            } else {
                println!(
                    "unlocked title for {}",
                    entry.get("pane_id").map(plain).unwrap_or_default()
                )
            }
            0
        }
        Err(e) => die(e),
    }
}

fn resolve_workspace(explicit: Option<&str>) -> Option<String> {
    crate::mirror::resolve_cmux_workspace(explicit)
}
fn list_status_keys(workspace: &str) -> Vec<String> {
    bridge::cmux_cmd(&["list-status"], Some(workspace))
        .ok()
        .filter(|p| p.returncode == 0)
        .map(|p| {
            p.stdout
                .lines()
                .filter_map(|line| {
                    line.split_once('=')
                        .map(|x| x.0.trim())
                        .filter(|k| k.starts_with("herdr:"))
                        .map(str::to_string)
                })
                .collect()
        })
        .unwrap_or_default()
}
fn cmd_clear(m: &ArgMatches) -> i32 {
    let Some(ws) = resolve_workspace(s(m, "workspace")) else {
        return die(
            "no cmux workspace resolved; need CMUX_SURFACE_ID + HERDR_SOCKET_PATH (or --workspace). Is cmux running in this surface?",
        );
    };
    let mut cleared = Vec::new();
    for key in list_status_keys(&ws) {
        if bridge::cmux_cmd(&["clear-status", &key], Some(&ws)).is_ok_and(|p| p.returncode == 0) {
            cleared.push(key)
        }
    }
    if cleared.is_empty() {
        println!("no herdr:* status keys to clear")
    } else {
        println!("cleared {} status keys:", cleared.len());
        for k in cleared {
            println!("  {k}")
        }
    }
    0
}

fn cmd_sync(m: &ArgMatches) -> i32 {
    sync_status(m, s(m, "workspace"))
}

fn sync_status(m: &ArgMatches, workspace: Option<&str>) -> i32 {
    if let Err(code) = ensure_herdr() {
        return code;
    }
    let snap = match fetch_snapshot() {
        Ok(value) => value,
        Err(error) => return die(error),
    };
    let Some(workspace) = resolve_workspace(workspace) else {
        return die(
            "could not resolve cmux workspace for status sync. Need a complete host fingerprint (CMUX_SURFACE_ID + HERDR_SOCKET_PATH) so identify --surface can pin the caller workspace, or pass --workspace explicitly. cmux-herdr will not borrow bare focused workspace (same fail-closed rule as cmux ssh-tmux launch context).",
        );
    };
    let fingerprint = state::collect_host_fingerprint(&SystemEnv);
    let fingerprint_key = state::parent_key(&fingerprint);
    let writer = crate::handoff::writer_status(&fingerprint_key);
    if writer["yields"].as_bool().unwrap_or(false) {
        let associations = state::load_association_map(&SystemEnv, &fingerprint);
        let summary = format!("herdr sync: skipped (another writer owns host) ws={workspace} fingerprint={fingerprint_key}");
        let result = json!({"workspace":workspace,"applied":[],"skipped_unchanged":[],"stale_cleared":[],"counts":{"working":0,"idle":0,"done":0,"blocked":0,"unknown":0,"other":0},"progress":null,"errors":[],"summary":summary,"pane_count":snap.panes.len(),"agent_count":0,"associations":associations,"host_fingerprint_key":fingerprint_key,"writer":writer["writer"],"native_live":writer["native_live"],"skipped_reason":"foreign_writer"});
        println!("{}", result["summary"].as_str().unwrap());
        if b(m, "json") {
            pretty(&result)
        }
        return 0;
    }
    let uuid = crate::viewers::is_uuid(&workspace).then_some(workspace.as_str());
    crate::mirror::remember_parent_workspace(&SystemEnv, &workspace, uuid);
    let tabs: HashMap<String, crate::model::Tab> = snap
        .tabs
        .iter()
        .map(|tab| (tab.tab_id.clone(), tab.clone()))
        .collect();
    let prior_state = state::load_association_map(&SystemEnv, &fingerprint);
    let previous = prior_state.get("panes").unwrap_or(&Value::Null);
    let mut panes: Vec<_> = snap
        .panes
        .iter()
        .filter(|pane| pane.agent.as_ref().is_some_and(|agent| !agent.is_empty()))
        .collect();
    if panes.is_empty() {
        panes = snap
            .panes
            .iter()
            .filter(|pane| {
                matches!(
                    pane.agent_status.as_str(),
                    "working" | "idle" | "done" | "blocked"
                )
            })
            .collect()
    }
    let mut counts = Map::new();
    for key in ["working", "idle", "done", "blocked", "unknown", "other"] {
        counts.insert(key.into(), json!(0));
    }
    let mut applied = Vec::new();
    let mut skipped = Vec::new();
    let mut errors = Vec::new();
    let mut desired = HashSet::new();
    let mut write_meta = Map::new();
    let shown = list_status_keys(&workspace);
    for pane in &panes {
        let key = pane.status_key();
        desired.insert(key.clone());
        let status = if counts.contains_key(&pane.agent_status.to_lowercase()) {
            pane.agent_status.to_lowercase()
        } else {
            "other".into()
        };
        counts[&status] = json!(counts[&status].as_i64().unwrap_or(0) + 1);
        let prior = state::prior_for_pane(pane, previous);
        let payload = crate::status::status_write_payload(pane, Some(&tabs), Some(prior));
        // A restart of cmux takes the pills away.
        if shown.contains(&key) && !crate::status::should_write_status_pill(&payload, Some(prior)) {
            skipped.push(key);
            continue;
        }
        let value = payload["value"].as_str().unwrap_or("");
        let icon = payload["icon"].as_str().unwrap_or("");
        let priority = payload["priority"].as_i64().unwrap_or(0).to_string();
        match bridge::cmux_cmd(
            &[
                "set-status",
                &key,
                value,
                "--icon",
                icon,
                "--priority",
                &priority,
            ],
            Some(&workspace),
        ) {
            Ok(proc) if proc.returncode == 0 => {
                applied.push(key);
                // Clear legacy palette state only after cmux accepts the native-color write.
                write_meta.insert(pane.pane_id.clone(),json!({"last_status_value":value,"last_icon":icon,"last_color":null,"last_priority":payload["priority"]}));
            }
            Ok(proc) => errors.push(if proc.stderr.trim().is_empty() {
                proc.stdout.trim().into()
            } else {
                proc.stderr.trim().into()
            }),
            Err(error) => errors.push(error.to_string()),
        }
    }
    let mut stale = Vec::new();
    if !b(m, "no-clear-stale") {
        for key in shown {
            if !desired.contains(&key)
                && !snap.panes.is_empty()
                && bridge::cmux_cmd(&["clear-status", &key], Some(&workspace))
                    .is_ok_and(|proc| proc.returncode == 0)
            {
                stale.push(key)
            }
        }
    }
    let active = counts["working"].as_i64().unwrap_or(0);
    let total = active
        + counts["idle"].as_i64().unwrap_or(0)
        + counts["done"].as_i64().unwrap_or(0)
        + counts["blocked"].as_i64().unwrap_or(0);
    let progress = if !b(m, "no-progress") && total > 0 {
        let value = ((active as f64 / total as f64) * 1000.0).round() / 1000.0;
        let mut text = value.to_string();
        if !text.contains('.') {
            text.push_str(".0")
        }
        let label = format!("herdr {active}/{total} working");
        let _ = bridge::cmux_cmd(
            &["set-progress", &text, "--label", &label],
            Some(&workspace),
        );
        Some(value)
    } else {
        None
    };
    let unchanged = if skipped.is_empty() {
        String::new()
    } else {
        format!(" unchanged={}", skipped.len())
    };
    let summary = format!(
        "herdr sync: {} panes → cmux ws={} (working={} idle={} done={} blocked={} unknown={}{}{})",
        applied.len(),
        workspace,
        counts["working"],
        counts["idle"],
        counts["done"],
        counts["blocked"],
        counts["unknown"],
        unchanged,
        ""
    );
    if !b(m, "no-log") {
        let _ = bridge::cmux_cmd(&["log", &summary], Some(&workspace));
    }
    let associations = match state::update_association_map(
        &SystemEnv,
        &snap,
        Some(&workspace),
        Some(&Value::Object(write_meta)),
    ) {
        Ok(value) => value,
        Err(error) => return die(error),
    };
    let rail = persist_rail_snapshot(&snap, Some(&workspace));
    let result = json!({"workspace":workspace,"applied":applied,"skipped_unchanged":skipped,"stale_cleared":stale,"counts":counts,"progress":progress,"errors":errors,"summary":summary,"pane_count":snap.panes.len(),"agent_count":panes.len(),"associations":associations,"rail":{"agent_count":rail["agent_count"].clone(),"path":crate::rail::rail_path(&SystemEnv,&fingerprint).to_string_lossy(),"schema_version":rail["schema_version"].clone()},"host_fingerprint_key":fingerprint_key,"writer":"plugin","native_live":false});
    println!("{}", result["summary"].as_str().unwrap());
    if !result["skipped_unchanged"].as_array().unwrap().is_empty() {
        println!(
            "unchanged: {} pills",
            result["skipped_unchanged"].as_array().unwrap().len()
        )
    }
    if !stale.is_empty() {
        println!("cleared stale: {}", stale.join(", "))
    }
    if b(m, "json") {
        pretty(&result)
    }
    if errors.is_empty() {
        0
    } else {
        for error in errors {
            eprintln!("error: {error}")
        }
        2
    }
}

fn cmd_status(m: &ArgMatches) -> i32 {
    let fingerprint = state::collect_host_fingerprint(&SystemEnv);
    let key = state::parent_key(&fingerprint);
    let available = bridge::herdr_available();
    let mut herdr = json!({"available":available,"cli":bridge::which("herdr"),"env":std::env::var("HERDR_ENV").ok(),"workspace_id":std::env::var("HERDR_WORKSPACE_ID").ok(),"tab_id":std::env::var("HERDR_TAB_ID").ok(),"pane_id":std::env::var("HERDR_PANE_ID").ok(),"socket_path":std::env::var("HERDR_SOCKET_PATH").ok(),"socket_exists":std::env::var("HERDR_SOCKET_PATH").ok().is_some_and(|path|std::path::Path::new(&path).exists()),"server_pid":fingerprint.herdr_server_pid});
    if available {
        match call_api("session.snapshot", json!({})) {
            Ok(outcome) => {
                herdr["api"] = json!({"ok":outcome.ok,"via":outcome.via});
                if let Some(snap) = crate::model::snapshot_from_session_payload(&outcome.result) {
                    herdr["workspace_count"] = json!(snap.workspaces.len());
                    herdr["tab_count"] = json!(snap.tabs.len());
                    herdr["pane_count"] = json!(snap.panes.len());
                    herdr["agent_count"] = json!(snap.agent_panes().len());
                    let mut counts = Map::new();
                    for pane in snap.agent_panes() {
                        let status = pane.agent_status.to_lowercase();
                        let count = counts.get(&status).and_then(Value::as_i64).unwrap_or(0) + 1;
                        counts.insert(status, json!(count));
                    }
                    herdr["status_counts"] = Value::Object(counts);
                }
            }
            Err(error) => herdr["api"] = json!({"ok":false,"error":error.to_string()}),
        }
    }
    let cmux = json!({"available":bridge::cmux_available(),"cli":bridge::which("cmux"),"workspace_id":std::env::var("CMUX_WORKSPACE_ID").ok(),"tab_id":std::env::var("CMUX_TAB_ID").ok(),"surface_id":std::env::var("CMUX_SURFACE_ID").ok(),"socket_path":std::env::var("CMUX_SOCKET_PATH").ok(),"socket_exists":std::env::var("CMUX_SOCKET_PATH").ok().is_some_and(|path|std::path::Path::new(&path).exists()),"resolved_workspace":resolve_workspace(None)});
    let writer = crate::handoff::writer_status(&key);
    let missing = state::fingerprint_missing_fields(&fingerprint);
    let nested = std::env::var_os("HERDR_ENV").is_some_and(|value| !value.is_empty())
        && (std::env::var_os("CMUX_SOCKET_PATH").is_some_and(|value| !value.is_empty())
            || std::env::var_os("CMUX_WORKSPACE_ID").is_some_and(|value| !value.is_empty()));
    let payload = json!({"nested":nested,"herdr":herdr,"cmux":cmux,"host_fingerprint":{"cmux_surface_id":fingerprint.cmux_surface_id,"herdr_socket_path":fingerprint.herdr_socket_path,"herdr_server_pid":fingerprint.herdr_server_pid,"herdr_workspace_id":fingerprint.herdr_workspace_id},"host_fingerprint_key":key,"host_fingerprint_missing":missing,"writer":writer});
    println!(
        "cmux-herdr status\n─────────────────\nnested context : {}",
        if nested { "yes" } else { "no" }
    );
    println!("herdr:\n  available    : {}\n  cli          : {}\n  env          : {}\n  workspace    : {}\n  tab          : {}\n  pane         : {}\n  socket       : {} (exists={})\n  server pid   : {}",plain(&herdr["available"]),plain(&herdr["cli"]),plain(&herdr["env"]),plain(&herdr["workspace_id"]),plain(&herdr["tab_id"]),plain(&herdr["pane_id"]),plain(&herdr["socket_path"]),plain(&herdr["socket_exists"]),herdr["server_pid"].as_i64().map(|value|value.to_string()).unwrap_or_else(||"-".into()));
    if herdr["api"]["ok"].as_bool() == Some(true) {
        println!("  api          : ok via {}", plain(&herdr["api"]["via"]))
    } else if !herdr["api"]["error"].is_null() {
        println!("  api          : {}", plain(&herdr["api"]["error"]))
    }
    if !herdr["pane_count"].is_null() {
        println!(
            "  topology     : workspaces={} tabs={} panes={} agents={}",
            plain(&herdr["workspace_count"]),
            plain(&herdr["tab_count"]),
            plain(&herdr["pane_count"]),
            plain(&herdr["agent_count"])
        );
        println!("  statuses     : {}", plain(&herdr["status_counts"]))
    }
    println!("cmux:\n  available    : {}\n  cli          : {}\n  env workspace: {}\n  env tab      : {}\n  env surface  : {}\n  socket       : {} (exists={})\n  resolved ws  : {}",plain(&cmux["available"]),plain(&cmux["cli"]),plain(&cmux["workspace_id"]),plain(&cmux["tab_id"]),plain(&cmux["surface_id"]),plain(&cmux["socket_path"]),plain(&cmux["socket_exists"]),plain(&cmux["resolved_workspace"]));
    println!(
        "host fingerprint:\n  key          : {}\n  missing      : {}",
        if key.is_empty() { "-" } else { &key },
        if missing.is_empty() {
            "(none)".into()
        } else {
            missing.join(", ")
        }
    );
    println!(
        "writer:\n  path         : {}\n  native live  : {}\n  plugin live  : {}",
        writer["writer"].as_str().unwrap_or("plugin"),
        plain(&writer["native_live"]),
        plain(&writer["plugin_live"])
    );
    if writer["lease_stale"].as_bool() == Some(true) {
        println!("  lease        : stale (other path may resume)")
    }
    if writer["force_plugin"].as_bool() == Some(true) {
        println!("  force plugin : yes")
    }
    if b(m, "json") {
        pretty(&payload)
    }
    0
}

const WATCH_LAUNCH_AGENT_LABEL: &str = "com.cmux-herdr.watch";

fn doctor_fingerprint_json(fingerprint: &state::Fingerprint) -> Value {
    json!({
        "cmux_surface_id": fingerprint.cmux_surface_id,
        "herdr_socket_path": fingerprint.herdr_socket_path,
        "herdr_server_pid": fingerprint.herdr_server_pid,
        "herdr_workspace_id": fingerprint.herdr_workspace_id,
    })
}

fn doctor_socket_info(path: &Path) -> Value {
    use std::os::unix::fs::MetadataExt;

    let mut info = json!({
        "path": path.to_string_lossy(),
        "exists": false,
        "mode": Value::Null,
        "owner": Value::Null,
        "uid": Value::Null,
        "gid": Value::Null,
    });
    match fs::metadata(path) {
        Ok(metadata) => {
            let uid = metadata.uid();
            info["exists"] = json!(true);
            info["mode"] = json!(format!("0o{:o}", metadata.mode() & 0o777));
            // Rust's standard library has no uid-to-name lookup. Keep the legacy
            // owner field useful and dependency-free by reporting the numeric uid.
            info["owner"] = json!(uid.to_string());
            info["uid"] = json!(uid);
            info["gid"] = json!(metadata.gid());
        }
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            info["stat_error"] = json!(error.to_string());
        }
        Err(_) => {}
    }
    info
}

fn doctor_herdr_version(herdr_path: &str) -> Option<String> {
    let output = bridge::run_cmd(&[herdr_path, "--version"], Duration::from_secs(5), None).ok()?;
    if output.returncode != 0 {
        return None;
    }
    let text = if output.stdout.trim().is_empty() {
        output.stderr.trim()
    } else {
        output.stdout.trim()
    };
    text.lines()
        .next()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
}

fn doctor_launch_agent_status() -> Value {
    if !cfg!(target_os = "macos") {
        return json!({
            "label": WATCH_LAUNCH_AGENT_LABEL,
            "checked": false,
            "skipped": true,
            "reason": format!("not macOS (platform={})", std::env::consts::OS),
            "loaded": Value::Null,
        });
    }
    let Some(launchctl) = bridge::which("launchctl") else {
        return json!({
            "label": WATCH_LAUNCH_AGENT_LABEL,
            "checked": false,
            "skipped": true,
            "reason": "launchctl not on PATH",
            "loaded": Value::Null,
        });
    };
    let target = format!(
        "gui/{}/{}",
        rustix::process::getuid().as_raw(),
        WATCH_LAUNCH_AGENT_LABEL
    );
    match bridge::run_cmd(
        &[launchctl.as_str(), "print", target.as_str()],
        Duration::from_secs(5),
        None,
    ) {
        Ok(output) if output.returncode == 0 => json!({
            "label": WATCH_LAUNCH_AGENT_LABEL,
            "checked": true,
            "skipped": false,
            "loaded": true,
        }),
        Ok(_) => match bridge::run_cmd(
            &[launchctl.as_str(), "list", WATCH_LAUNCH_AGENT_LABEL],
            Duration::from_secs(5),
            None,
        ) {
            Ok(output) => json!({
                "label": WATCH_LAUNCH_AGENT_LABEL,
                "checked": true,
                "skipped": false,
                "loaded": output.returncode == 0,
            }),
            Err(error) => json!({
                "label": WATCH_LAUNCH_AGENT_LABEL,
                "checked": false,
                "skipped": true,
                "reason": error.to_string(),
                "loaded": Value::Null,
            }),
        },
        Err(error) => json!({
            "label": WATCH_LAUNCH_AGENT_LABEL,
            "checked": false,
            "skipped": true,
            "reason": error.to_string(),
            "loaded": Value::Null,
        }),
    }
}

fn doctor_sidebar_path() -> PathBuf {
    let base = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default()
        .join(".config/cmux/sidebars");
    let javascript = base.join("herdr.js");
    let swift = base.join("herdr.swift");
    if javascript.is_file() {
        javascript
    } else if swift.is_file() {
        swift
    } else {
        javascript
    }
}

fn doctor_dry_sync_preview(
    herdr_path: Option<&str>,
    env_socket: Option<&str>,
    default_socket: &Path,
) -> Value {
    if !bridge::herdr_available() {
        let reason = if herdr_path.is_none() {
            "herdr not on PATH".to_string()
        } else if let Some(socket) = env_socket.filter(|socket| !Path::new(socket).exists()) {
            format!("HERDR_SOCKET_PATH missing on disk: {socket}")
        } else if env_socket.is_none() && !default_socket.exists() {
            format!(
                "no HERDR_SOCKET_PATH and default socket absent ({})",
                default_socket.display()
            )
        } else {
            "herdr status probe failed / socket unhealthy".to_string()
        };
        return json!({"skipped": true, "reasons": [reason]});
    }

    let mut api = bridge::herdr_api();
    let snapshot = match bridge::fetch_snapshot(&mut api) {
        Ok(snapshot) => snapshot,
        Err(error) => {
            return json!({
                "skipped": true,
                "reasons": [format!("snapshot failed: {error}")],
            })
        }
    };
    let mut agent_panes: Vec<_> = snapshot
        .panes
        .iter()
        .filter(|pane| pane.agent.as_deref().is_some_and(|agent| !agent.is_empty()))
        .collect();
    if agent_panes.is_empty() {
        agent_panes = snapshot
            .panes
            .iter()
            .filter(|pane| {
                matches!(
                    pane.agent_status.as_str(),
                    "working" | "idle" | "done" | "blocked"
                )
            })
            .collect();
    }
    let (mut working, mut idle, mut done, mut blocked, mut unknown) = (0, 0, 0, 0, 0);
    for pane in &agent_panes {
        match pane.agent_status.to_ascii_lowercase().as_str() {
            "working" => working += 1,
            "idle" => idle += 1,
            "done" => done += 1,
            "blocked" => blocked += 1,
            _ => unknown += 1,
        }
    }

    let fingerprint = state::collect_host_fingerprint(&SystemEnv);
    let missing = state::fingerprint_missing_fields(&fingerprint);
    let (workspace, workspace_error) = if missing.is_empty() {
        (crate::mirror::resolve_cmux_workspace(None), None)
    } else {
        (
            None,
            Some(format!(
                "incomplete host fingerprint (missing {}); dry sync cannot auto-resolve outer workspace",
                missing.join(", ")
            )),
        )
    };
    let mut summary = format!(
        "dry sync: {} agent panes (working={working} idle={idle} done={done} blocked={blocked})",
        agent_panes.len()
    );
    if let Some(workspace) = workspace.as_deref() {
        summary.push_str(&format!(" → ws={workspace}"));
    }
    json!({
        "skipped": false,
        "pane_count": snapshot.panes.len(),
        "agent_count": agent_panes.len(),
        "counts": {
            "working": working,
            "idle": idle,
            "done": done,
            "blocked": blocked,
            "unknown": unknown,
        },
        "workspace": workspace,
        "workspace_error": workspace_error,
        "summary": summary,
    })
}

fn doctor_state_binding_detail(
    state_dir: &Path,
    state_exists: bool,
    fingerprint_complete: bool,
    binding_exists: bool,
    bound_workspace: Option<&str>,
) -> String {
    let prefix = format!("state={} exists={state_exists}", state_dir.display());
    if !fingerprint_complete {
        format!("{prefix}; binding check skipped (incomplete fingerprint)")
    } else if let Some(workspace) = bound_workspace {
        format!("{prefix}; matching parent binding=yes ({workspace})")
    } else if binding_exists {
        format!("{prefix}; matching parent binding=file present (workspace unset)")
    } else {
        format!("{prefix}; matching parent binding=none")
    }
}

fn diagnose_install() -> Value {
    let mut checks = Vec::with_capacity(11);
    let mut hard_failures = Vec::with_capacity(2);

    let herdr_path = bridge::which("herdr");
    let version = herdr_path.as_deref().and_then(doctor_herdr_version);
    let herdr_ok = herdr_path.is_some();
    let herdr_detail = if herdr_ok {
        format!(
            "herdr on PATH ({})",
            version.as_deref().unwrap_or("version unknown")
        )
    } else {
        "herdr not found on PATH".to_string()
    };
    checks.push(json!({
        "name": "herdr_cli",
        "ok": herdr_ok,
        "hard": true,
        "path": herdr_path,
        "version": version,
        "detail": herdr_detail,
    }));
    if !herdr_ok {
        hard_failures.push("herdr not found on PATH".to_string());
    }
    let compatibility = crate::mirror::plugin_command_compatibility();
    checks.push(json!({
        "name": "cmux_plugin_compatibility", "ok": compatibility.is_ok(), "hard": true,
        "detail": format!("{}; plugin mirrors external panes via attach-pane; not native TTY takeover. Native Herdr UI is roadmap; native Sidebar issue #75 is blocked", compatibility.as_ref().map(|_| "cmux projection CLI available".to_string()).unwrap_or_else(|error| error.to_string())),
    }));
    if let Err(error) = compatibility {
        hard_failures.push(error.to_string());
    }

    let env_socket = std::env::var("HERDR_SOCKET_PATH")
        .ok()
        .filter(|socket| !socket.is_empty());
    let default_socket = crate::live::default_socket_path();
    let socket_path = env_socket
        .as_deref()
        .map(PathBuf::from)
        .unwrap_or_else(|| default_socket.clone());
    let mut socket_info = doctor_socket_info(&socket_path);
    socket_info["from_env"] = json!(env_socket.is_some());
    socket_info["default_path"] = json!(default_socket.to_string_lossy());
    let socket_exists = socket_info["exists"].as_bool().unwrap_or(false);
    let socket_detail = if socket_exists {
        format!(
            "socket {} exists mode={} owner={}",
            socket_path.display(),
            socket_info["mode"].as_str().unwrap_or("-"),
            socket_info["owner"].as_str().unwrap_or("-")
        )
    } else if env_socket.is_some() {
        format!(
            "HERDR_SOCKET_PATH set but missing: {}",
            socket_path.display()
        )
    } else {
        format!("default socket absent: {}", socket_path.display())
    };
    checks.push(json!({
        "name": "herdr_socket",
        "ok": socket_exists,
        "hard": false,
        "socket": socket_info,
        "detail": socket_detail,
    }));

    let mut ping_api = HerdrApi::new(
        Some(socket_path.to_string_lossy().into_owned()),
        Duration::from_secs(2),
    );
    let (api_ok, api_via, api_detail) = match ping_api.call("ping", json!({}), true) {
        Ok(ping) => (
            ping.ok,
            Some(ping.via.to_string()),
            format!("ping via {}", ping.via),
        ),
        Err(error) => (false, None, format!("ping failed: {error}")),
    };
    checks.push(json!({
        "name": "herdr_api",
        "ok": api_ok,
        "hard": false,
        "via": api_via,
        "detail": api_detail,
    }));

    checks.push(crate::event_stream::check_event_stream(
        &event_stream_record_path(),
    ));
    checks.push(crate::divider_sync::check_dividers(
        &event_stream_record_path(),
    ));
    checks.push(crate::layout_sync::check_layout(&event_stream_record_path()));

    let fingerprint = state::collect_host_fingerprint(&SystemEnv);
    let fingerprint_json = doctor_fingerprint_json(&fingerprint);
    let missing = state::fingerprint_missing_fields(&fingerprint);
    let claiming_nested = std::env::var_os("HERDR_ENV").is_some_and(|value| !value.is_empty());
    let fingerprint_complete = missing.is_empty();
    let fingerprint_ok = fingerprint_complete || !claiming_nested;
    let fingerprint_key = fingerprint_complete.then(|| state::parent_key(&fingerprint));
    let fingerprint_detail = if let Some(key) = fingerprint_key.as_deref() {
        format!("complete key={key}")
    } else {
        format!(
            "incomplete (missing {}){}",
            missing.join(", "),
            if claiming_nested {
                "; hard fail because HERDR_ENV claims nested context"
            } else {
                "; ok for non-nested inspect commands"
            }
        )
    };
    checks.push(json!({
        "name": "host_fingerprint",
        "ok": fingerprint_ok,
        "hard": claiming_nested && !fingerprint_complete,
        "fingerprint": fingerprint_json,
        "fingerprint_key": fingerprint_key,
        "missing": missing,
        "claiming_nested": claiming_nested,
        "detail": fingerprint_detail,
    }));
    if claiming_nested && !fingerprint_complete {
        hard_failures.push(format!(
            "incomplete host fingerprint while HERDR_ENV claims nested env (missing {})",
            missing.join(", ")
        ));
    }

    let state_dir = state::state_dir(&SystemEnv);
    let state_exists = state_dir.is_dir();
    let binding_path = fingerprint_complete.then(|| state::binding_path(&SystemEnv, &fingerprint));
    let binding_exists = binding_path.as_deref().is_some_and(Path::is_file);
    let bound_workspace = fingerprint_complete
        .then(|| state::load_parent_binding(&SystemEnv, &fingerprint))
        .flatten();
    checks.push(json!({
        "name": "state_binding",
        "ok": true,
        "hard": false,
        "state_dir": state_dir.to_string_lossy(),
        "state_dir_exists": state_exists,
        "binding_path": binding_path.as_ref().map(|path| path.to_string_lossy().into_owned()),
        "binding_exists": binding_exists,
        "bound_workspace": bound_workspace,
        "detail": doctor_state_binding_detail(
            &state_dir,
            state_exists,
            fingerprint_complete,
            binding_exists,
            bound_workspace.as_deref(),
        ),
    }));

    let writer = crate::handoff::writer_status(&state::parent_key(&fingerprint));
    let writer_detail = if writer["native_live"].as_bool() == Some(true) {
        format!(
            "writer=native (plugin projection skipped); marker={}",
            writer["marker_path"].as_str().unwrap_or("-")
        )
    } else if writer["force_plugin"].as_bool() == Some(true)
        && writer["native_detected"].as_bool() == Some(true)
    {
        format!(
            "writer=plugin-forced ({}=1 overrides native live)",
            crate::handoff::FORCE_PLUGIN_ENV
        )
    } else {
        "writer=plugin (no native attachment detected)".to_string()
    };
    checks.push(json!({
        "name": "writer",
        "ok": true,
        "hard": false,
        "writer": writer,
        "detail": writer_detail,
    }));

    let size_env = std::env::var(crate::mirror::SIZE_AUTHORITY_ENV)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    let size_file = fingerprint_complete
        .then(crate::mirror::read_size_authority)
        .flatten();
    let size_authority = size_env.clone().or(size_file);
    let size_detail = match size_authority.as_deref() {
        Some(authority) if authority == "native" || authority.starts_with("native:") => {
            format!("size-authority=native; value={authority}")
        }
        Some(authority) => format!("size-authority pane={authority}"),
        None => "size-authority unset".to_string(),
    };
    checks.push(json!({
        "name": "size_authority",
        "ok": true,
        "hard": false,
        "size_authority": size_authority,
        "size_authority_env": size_env,
        "size_authority_path": fingerprint_complete.then(|| crate::mirror::size_authority_path().to_string_lossy().into_owned()),
        "detail": size_detail,
    }));

    let association = if fingerprint_complete {
        state::load_association_map(&SystemEnv, &fingerprint)
    } else {
        json!({"panes": {}})
    };
    let locked: Vec<String> = association["panes"]
        .as_object()
        .into_iter()
        .flat_map(|panes| panes.iter())
        .filter(|(_, entry)| entry["title_lock"].as_bool() == Some(true))
        .map(|(pane_id, _)| pane_id.clone())
        .collect();
    let locked_preview = locked
        .iter()
        .take(5)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    let title_detail = if locked.is_empty() {
        "title locks=0".to_string()
    } else {
        format!(
            "title locks={} ({}{})",
            locked.len(),
            locked_preview,
            if locked.len() > 5 { "…" } else { "" }
        )
    };
    checks.push(json!({
        "name": "title_locks",
        "ok": true,
        "hard": false,
        "locked_count": locked.len(),
        "locked_panes": locked.into_iter().take(20).collect::<Vec<_>>(),
        "association_path": fingerprint_complete.then(|| state::association_path(&SystemEnv, &fingerprint).to_string_lossy().into_owned()),
        "detail": title_detail,
    }));

    let launch_agent = doctor_launch_agent_status();
    let launch_skipped = launch_agent["skipped"].as_bool() == Some(true);
    let launch_ok = launch_skipped || launch_agent["loaded"].as_bool() == Some(true);
    let launch_detail = if launch_skipped {
        format!(
            "LaunchAgent {}: skipped ({})",
            launch_agent["label"]
                .as_str()
                .unwrap_or(WATCH_LAUNCH_AGENT_LABEL),
            launch_agent["reason"].as_str().unwrap_or("unknown reason")
        )
    } else {
        format!(
            "LaunchAgent {}: {}",
            launch_agent["label"]
                .as_str()
                .unwrap_or(WATCH_LAUNCH_AGENT_LABEL),
            if launch_agent["loaded"].as_bool() == Some(true) {
                "loaded"
            } else {
                "not loaded"
            }
        )
    };
    checks.push(json!({
        "name": "launch_agent",
        "ok": launch_ok,
        "hard": false,
        "launch_agent": launch_agent,
        "detail": launch_detail,
    }));

    let sidebar_path = doctor_sidebar_path();
    let sidebar_exists = sidebar_path.is_file();
    checks.push(json!({
        "name": "sidebar",
        "ok": true,
        "hard": false,
        "path": sidebar_path.to_string_lossy(),
        "exists": sidebar_exists,
        "detail": if sidebar_exists {
            format!("sidebar present: {}", sidebar_path.display())
        } else {
            format!("sidebar absent (optional): {}", sidebar_path.display())
        },
    }));

    let dry_sync = doctor_dry_sync_preview(
        herdr_path.as_deref(),
        env_socket.as_deref(),
        &default_socket,
    );
    let dry_sync_ok = dry_sync["skipped"].as_bool() != Some(true);
    let dry_sync_detail = if dry_sync_ok {
        dry_sync["summary"]
            .as_str()
            .unwrap_or("dry sync complete")
            .to_string()
    } else {
        let reasons = dry_sync["reasons"]
            .as_array()
            .map(|reasons| {
                reasons
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join("; ")
            })
            .filter(|reasons| !reasons.is_empty())
            .unwrap_or_else(|| "unknown".to_string());
        format!("dry sync skipped: {reasons}")
    };
    checks.push(json!({
        "name": "dry_sync",
        "ok": dry_sync_ok || !herdr_ok,
        "hard": false,
        "dry_sync": dry_sync,
        "detail": dry_sync_detail,
    }));

    let rail_path = fingerprint_complete.then(|| crate::rail::rail_path(&SystemEnv, &fingerprint));
    let rail_exists = rail_path.as_deref().is_some_and(Path::is_file);
    let rail_loaded = fingerprint_complete
        .then(|| crate::rail::load_rail_snapshot(&SystemEnv, &fingerprint))
        .flatten();
    let cmux_notify = bridge::which("cmux").is_some_and(|cmux| {
        bridge::run_cmd(&[&cmux, "notify", "--help"], Duration::from_secs(2), None)
            .map(|out| {
                out.returncode == 0
                    || out.stdout.to_lowercase().contains("notify")
                    || out.stderr.to_lowercase().contains("notify")
            })
            .unwrap_or(false)
    });
    let rail_detail = if let Some(payload) = rail_loaded.as_ref() {
        format!(
            "rail snapshot ok agents={} path={}",
            payload["agent_count"].as_u64().unwrap_or(0),
            rail_path
                .as_ref()
                .map(|path| path.display().to_string())
                .unwrap_or_else(|| "-".into())
        )
    } else if rail_exists {
        format!(
            "rail file present but schema invalid: {}",
            rail_path
                .as_ref()
                .map(|path| path.display().to_string())
                .unwrap_or_else(|| "-".into())
        )
    } else {
        format!(
            "no rail snapshot yet (run cmux-herdr sync|watch|rail); cmux notify={}",
            if cmux_notify {
                "available"
            } else {
                "absent (use cmux-herdr notify)"
            }
        )
    };
    checks.push(json!({
        "name": "right_rail",
        "ok": true,
        "hard": false,
        "rail_path": rail_path.as_ref().map(|path| path.to_string_lossy().into_owned()),
        "rail_exists": rail_exists,
        "rail_schema_ok": rail_loaded.is_some(),
        "modes": crate::rail::RAIL_MODES,
        "cmux_notify": cmux_notify,
        "detail": rail_detail,
    }));

    json!({
        "ok": hard_failures.is_empty(),
        "hard_failures": hard_failures,
        "checks": checks,
        "claiming_nested": claiming_nested,
        "host_fingerprint": doctor_fingerprint_json(&fingerprint),
        "host_fingerprint_missing": missing,
    })
}

fn cmd_doctor(m: &ArgMatches) -> i32 {
    let report = diagnose_install();
    println!("cmux-herdr doctor");
    println!("─────────────────");
    println!(
        "Projects a nested Herdr session into cmux chrome the way `cmux ssh-tmux` projects remote tmux:"
    );
    println!("status pills, tab/pane mirror, right-rail sessions/feed/dock projection, and sessions/attach/detach/restore.");
    println!(
        "Run from a Herdr pane inside cmux so CMUX_SURFACE_ID + HERDR_SOCKET_PATH pin the outer workspace."
    );
    println!();
    if let Some(checks) = report["checks"].as_array() {
        for check in checks {
            let mark = if check["ok"].as_bool() == Some(true) {
                "ok"
            } else if check["hard"].as_bool() == Some(true) {
                "FAIL"
            } else {
                "warn"
            };
            println!(
                "[{mark:4}] {}: {}",
                check["name"].as_str().unwrap_or("?"),
                check["detail"].as_str().unwrap_or("None")
            );
        }
    }
    if let Some(failures) = report["hard_failures"]
        .as_array()
        .filter(|failures| !failures.is_empty())
    {
        println!();
        println!("hard failures:");
        for failure in failures {
            println!("  - {}", failure.as_str().unwrap_or("unknown hard failure"));
        }
    }
    if !b(m, "json") {
        println!();
        if report["ok"].as_bool() == Some(true) {
            println!("next:");
            println!("  cmux-herdr sessions --json");
            println!("  cmux-herdr rail --json");
            println!("  cmux right-sidebar set sessions   # closed-enum; Agents-adjacent");
            println!("  cmux-herdr watch");
            println!("  cmux-herdr attach");
        } else {
            println!("fix:");
            println!("  install herdr on PATH and open a Herdr pane inside cmux");
            println!("  export CMUX_SURFACE_ID + HERDR_SOCKET_PATH (or pass --workspace)");
            println!("  re-run: cmux-herdr doctor");
        }
    }
    if b(m, "json") {
        pretty(&report)
    }
    if report["ok"].as_bool() == Some(true) {
        0
    } else {
        1
    }
}

fn cmd_lease(m: &ArgMatches) -> i32 {
    let fingerprint = state::collect_host_fingerprint(&SystemEnv);
    let key = state::parent_key(&fingerprint);
    let decision = crate::handoff::resolve_writer(&key, None, None);
    let size_env = std::env::var(crate::mirror::SIZE_AUTHORITY_ENV)
        .ok()
        .filter(|value| !value.trim().is_empty());
    let size_authority = size_env.clone().or_else(crate::mirror::read_size_authority);
    let mut payload = json!({"fingerprint":key,"writer":decision.writer,"outcome":decision.outcome(),"native_live":decision.native_live,"plugin_live":decision.plugin_live,"lease_stale":decision.lease_stale,"force_plugin":decision.force_plugin,"env_native_live":decision.env_native_live,"size_authority":size_authority,"size_authority_path":crate::mirror::size_authority_path(),"size_authority_env":size_env});
    if let Some(lease) = decision.lease {
        payload["lease"] = lease.to_dict()
    }
    if b(m, "json") {
        pretty(&payload)
    } else {
        println!("fingerprint : {}\nwriter      : {}\noutcome     : {}\nnative_live : {}\nplugin_live : {}\nlease_stale : {}\nsize_auth   : {}",key,payload["writer"].as_str().unwrap(),payload["outcome"].as_str().unwrap(),plain(&payload["native_live"]),plain(&payload["plugin_live"]),plain(&payload["lease_stale"]),payload["size_authority"].as_str().unwrap_or("(none)"));
        if decision.force_plugin {
            println!("force_plugin: True")
        }
    }
    0
}

fn cmd_send_key(m: &ArgMatches) -> i32 {
    if let Err(code) = ensure_herdr() {
        return code;
    }
    let pane = s(m, "pane_id").unwrap();
    let name = s(m, "key").unwrap();
    let Some(input) = crate::control::encode_named_key(pane, name) else {
        return die(format!("unknown key name: {name}"));
    };
    if let Some(key) = input.key.as_deref() {
        match call_api("pane.send_keys", json!({"pane_id":pane,"keys":[key]})) {
            Ok(_) => {
                println!("sent {key} to {pane} via send_keys");
                return 0;
            }
            // Only a key that Herdr refused goes out as a terminal sequence.
            Err(error) if error.is_uncertain => return die(error),
            Err(_) => {}
        }
    }
    if let Some(csi) = input.csi {
        let text: String = csi.into_iter().map(char::from).collect();
        match call_api("pane.send_text", json!({"pane_id":pane,"text":text})) {
            Ok(_) => {
                println!(
                    "sent {} to {pane} via csi",
                    input.key.as_deref().unwrap_or("None")
                );
                0
            }
            Err(e) => die(e),
        }
    } else {
        die(format!("could not send key {name} to {pane}"))
    }
}

fn tmux_parity(m: &ArgMatches) -> bool {
    b(m, "tmux-parity")
        || m.try_get_one::<bool>("pills-only")
            .ok()
            .flatten()
            .is_some_and(|pills| !*pills)
}
fn mirror_scope(m: &ArgMatches) -> &'static str {
    if tmux_parity(m) || b(m, "all") {
        "all"
    } else if s(m, "herdr-workspace").is_some() {
        "workspace"
    } else {
        "current-tab"
    }
}
fn cmd_mirror(m: &ArgMatches) -> i32 {
    if crate::mirror::is_attach_process() {
        return die("refusing to nest mirror inside attach-pane");
    }
    if !b(m, "dry-run") {
        if let Err(error) = api::require_endpoint() {
            return die(error);
        }
    }
    if let Err(code) = ensure_herdr() {
        return code;
    }
    let tmux = tmux_parity(m);
    let result = match crate::mirror::mirror_to_cmux(
        mirror_scope(m),
        s(m, "workspace"),
        s(m, "herdr-workspace"),
        s(m, "tab"),
        b(m, "prune") || tmux,
        !b(m, "no-status") && !b(m, "no-progress"),
        !b(m, "no-layout"),
        b(m, "focus") || tmux,
        b(m, "order") || tmux,
        b(m, "ratios") || tmux,
        tmux,
        b(m, "dry-run"),
        !b(m, "no-log"),
        &mut ViewerWriter::default(),
    ) {
        Ok(value) => value,
        Err(error) => return die(error),
    };
    println!("{}", crate::mirror::format_mirror_plan(&result));
    if b(m, "json") {
        pretty(&result)
    }
    if result["plan"]["errors"]
        .as_array()
        .is_some_and(|errors| !errors.is_empty())
    {
        2
    } else {
        0
    }
}

const NEEDS_ABSOLUTE_SOCKET: &str = "need an absolute Herdr socket (--socket or HERDR_SOCKET_PATH)";

const FIRST_OFFLINE_PAUSE: Duration = Duration::from_millis(500);
const LAST_OFFLINE_PAUSE: Duration = Duration::from_secs(5);
/// How long a tab that a person seems to use is left alone before the next look.
const LEFT_TAB_PAUSE: Duration = Duration::from_secs(3);
const CLOCK_TOLERANCE: Duration = Duration::from_secs(5);

type WatchPump = crate::pump::LivePump<crate::pump::ApiTransport<'static>>;

fn watch_fingerprint_key() -> String {
    state::parent_key(&state::collect_host_fingerprint(&SystemEnv))
}

fn watch_note(note: &mut String, text: String) {
    if note == &text {
        return;
    }
    *note = text;
    eprintln!("{note}");
}

fn watch_attach_from_snapshot() -> Result<(Option<crate::live::LiveApplyHost>, Value), String> {
    let socket = crate::live::resolve_socket_path().ok_or(NEEDS_ABSOLUTE_SOCKET)?;
    let snap = fetch_snapshot().map_err(|error| error.to_string())?;
    let desired = crate::mirror::desired_mirrors(&snap, "all", None, None, true)
        .map_err(|error| error.to_string())?;
    let windows = crate::mirror::build_herdr_windows(&snap, &desired);
    let sessions = crate::live::sessions_from_snapshot(&snap);
    Ok(crate::live::attach_live(
        &windows, &sessions, &socket, true, true,
    ))
}

fn watch_reconcile_host(
    m: &ArgMatches,
    live_host: &mut Option<crate::live::LiveApplyHost>,
    note: &mut String,
) -> Result<(), String> {
    if b(m, "dry-run") {
        return Ok(());
    }
    let fingerprint = watch_fingerprint_key();
    let decision = crate::handoff::resolve_writer(&fingerprint, None, None);
    if decision.yields() {
        let yielded = live_host.take().map(|mut host| host.detach()).is_some();
        let text = match decision.lease.filter(|_| decision.foreign_plugin) {
            Some(lease) => note_other_watch(lease.pid),
            None if yielded => {
                "cmux-herdr watch: yielded to native (Herdr session left running)".into()
            }
            None => "cmux-herdr watch: native owns this host; plugin apply idle".into(),
        };
        watch_note(note, text);
        return Ok(());
    }
    if let Some(host) = live_host.as_mut() {
        let endpoint_hash = crate::live::endpoint_hash(&host.socket_path);
        let owned = host
            .writer_lease
            .as_ref()
            .ok_or("live host has no writer lease")?;
        let lease = crate::handoff::heartbeat_writer(owned, &host.socket_path, &endpoint_hash)
            .map_err(|error| format!("writer heartbeat failed: {error}"))?;
        if lease.is_some() {
            host.writer_lease = lease;
            return Ok(());
        }
        // It ran out while this process hung or the computer slept.
        let _ = host.detach();
        *live_host = None;
        if crate::handoff::resolve_writer(&fingerprint, None, None).yields() {
            return watch_reconcile_host(m, live_host, note);
        }
    }
    let (host, attached) = match watch_attach_from_snapshot() {
        Ok(attached) => attached,
        Err(error) => {
            watch_note(note, format!("cmux-herdr watch: attach skipped: {error}"));
            return Ok(());
        }
    };
    let Some(host) = host else {
        watch_note(
            note,
            format!(
                "cmux-herdr watch: {}; not starting a competing apply host",
                attached["outcome"].as_str().unwrap_or("unknown")
            ),
        );
        return Ok(());
    };
    let outcome = attached
        .get("attach")
        .and_then(Value::as_object)
        .and_then(|attach| attach.get("outcome"))
        .and_then(Value::as_str)
        .or_else(|| attached.get("outcome").and_then(Value::as_str))
        .unwrap_or("unknown");
    watch_note(
        note,
        format!("cmux-herdr watch: attached ({outcome}); Ctrl-C detaches and leaves Herdr running"),
    );
    *live_host = Some(host);
    Ok(())
}

fn watch_windows_from_live_snapshot() -> Result<Vec<crate::engine::HerdrWindow>, String> {
    let snap = fetch_snapshot().map_err(|error| error.to_string())?;
    let desired = crate::mirror::desired_mirrors(&snap, "all", None, None, true)
        .map_err(|error| error.to_string())?;
    Ok(crate::mirror::build_herdr_windows(&snap, &desired))
}

fn make_watch_pump() -> WatchPump {
    let api = HerdrApi::new(None, API_TIMEOUT);
    crate::pump::LivePump::new(crate::pump::ApiTransport::new(Some(api)))
}

fn note_other_watch(pid: i64) -> String {
    format!("cmux-herdr watch: another cmux-herdr (process {pid}) writes to this cmux workspace; waiting until it stops")
}

fn watch_sync_pills(m: &ArgMatches, writer: &mut ViewerWriter) -> Result<(), String> {
    if let (None, Some(name)) = (&writer.workspace_uuid, s(m, "workspace")) {
        // After a restart of cmux this name can belong to another workspace.
        let uuid = crate::viewers::read_workspace_uuid(&mut crate::mirror::SystemCmuxRunner, name);
        writer.workspace_uuid = Some(uuid.map_err(|error| error.to_string())?);
    }
    let workspace = writer.workspace_uuid.as_deref();
    let code = sync_status(m, workspace.or(s(m, "workspace")));
    if code == 0 {
        Ok(())
    } else {
        Err(format!("watch iteration failed ({code})"))
    }
}

fn watch_project(m: &ArgMatches, writer: &mut ViewerWriter) -> Result<(), String> {
    // A Herdr that hangs has already held this turn up once.
    if WATCH_STOP.load(Ordering::Relaxed) {
        return Ok(());
    }
    if !b(m, "mirror") && !tmux_parity(m) {
        return watch_sync_pills(m, writer);
    }
    let tmux = tmux_parity(m);
    let result = crate::mirror::mirror_to_cmux(
        mirror_scope(m),
        s(m, "workspace"),
        s(m, "herdr-workspace"),
        s(m, "tab"),
        b(m, "prune") || tmux,
        !b(m, "no-status") && !b(m, "no-progress"),
        !b(m, "no-layout"),
        b(m, "focus") || tmux,
        b(m, "order") || tmux,
        b(m, "ratios") || tmux,
        tmux,
        b(m, "dry-run"),
        false,
        writer,
    )
    .map_err(|error| error.to_string())?;
    if writer.waits_for().is_some() {
        return Ok(());
    }
    let formatted = crate::mirror::format_mirror_plan(&result);
    println!("{}", formatted.lines().next().unwrap_or_default());
    if let Some(restored) = result["plan"]["restored"].as_array() {
        eprintln!(
            "cmux-herdr watch: {} viewers are back in their tabs",
            restored.len()
        );
    }
    let left = crate::mirror::list_left_tabs(result["plan"].get("left"));
    for note in left.iter().filter(|note| !writer.left_notes.contains(note)) {
        eprintln!("cmux-herdr watch: {note}");
    }
    writer.left_notes = left;
    Ok(())
}

fn watch_resync(
    live_host: &mut crate::live::LiveApplyHost,
    pump: &mut WatchPump,
    log: &str,
) -> Result<(), String> {
    let windows = watch_windows_from_live_snapshot()?;
    live_host.apply_session(&windows)?;
    let _ = pump.poll(Some(live_host));
    pump.log.push(log.into());
    Ok(())
}

fn watch_apply_events(
    m: &ArgMatches,
    writer: &mut ViewerWriter,
    live_host: Option<&mut crate::live::LiveApplyHost>,
    pump: Option<&mut WatchPump>,
    events: &[Value],
    event_gap: bool,
) -> Result<(), String> {
    if let (Some(live_host), Some(pump)) = (live_host, pump) {
        if event_gap {
            watch_resync(live_host, pump, "event_gap")?;
            return watch_project(m, writer);
        }
        if events.is_empty() {
            let _ = pump.poll(Some(live_host));
            return Ok(());
        }
        let pumped: Vec<_> = events
            .iter()
            .map(|event| pump.handle_event(Some(event), Some(live_host)))
            .collect();
        // One projection covers the whole batch.
        let wants = |result: &&crate::pump::PumpResult, followup: &str| {
            crate::pump::watch_followup(Some(result), true, false) == followup
        };
        if let Some(changed) = pumped.iter().find(|result| wants(result, "project")) {
            watch_resync(live_host, pump, &changed.log)?;
            return watch_project(m, writer);
        }
        if pumped.iter().any(|result| wants(&result, "pills")) {
            return watch_sync_pills(m, writer);
        }
        return Ok(());
    }
    if event_gap || events.is_empty() || tmux_parity(m) {
        watch_project(m, writer)
    } else {
        watch_sync_pills(m, writer)
    }
}

/// One record per Herdr socket: `watch` and `doctor` can run in different
/// terminals, so the host fingerprint of the two may differ.
fn event_stream_record_path() -> PathBuf {
    state::state_dir(&SystemEnv).join(format!(
        "watch-events-{}.json",
        crate::live::endpoint_hash(&current_socket_path())
    ))
}

/// Does the named server answer? Any answer counts. Without a name there is
/// nothing to ask: the `herdr` command finds the server.
fn find_named_herdr() -> Result<(), String> {
    use crate::socket::{request_once, ErrorStage};
    // The `herdr` command can take a socket that this program refuses.
    if api::require_endpoint().is_err() || crate::socket::is_refused(&current_socket_path()) {
        return Ok(());
    }
    match request_once(&current_socket_path(), "ping", json!({})) {
        Err(error) if error.stage != ErrorStage::Remote => Err(error.message),
        _ => Ok(()),
    }
}

fn watch_pause(duration: Duration) {
    let deadline = std::time::Instant::now() + duration;
    while !WATCH_STOP.load(Ordering::Relaxed) && std::time::Instant::now() < deadline {
        std::thread::sleep(
            Duration::from_millis(250)
                .min(deadline.saturating_duration_since(std::time::Instant::now())),
        );
    }
}

/// A pause while a machine is away, probed so its return is noticed inside the
/// pause: only a probe that failed does the next pause wait out in full. A
/// pause that always ran its course would notice a return up to
/// LAST_OFFLINE_PAUSE late, and a viewer that starts then is half-built past
/// the deadline a loaded host already uses up.
///
/// The first probe runs a second into the pause and then once a second: a
/// probe is a subprocess, and a rain of them is what the backoff exists to
/// prevent. A pause of a second or less is over before its first probe, so a
/// machine that stays away costs one probe a second at most, and less while
/// the pauses are still short — the count stays inside what the backoff alone
/// would ask. The 250 ms slices only keep a stop answer fast; they cost no
/// probe.
fn watch_pause_until(duration: Duration, is_back: impl Fn() -> bool) {
    let deadline = std::time::Instant::now() + duration;
    let mut probe_at = std::time::Instant::now() + Duration::from_secs(1);
    while !WATCH_STOP.load(Ordering::Relaxed) && std::time::Instant::now() < deadline {
        if std::time::Instant::now() >= probe_at {
            if is_back() {
                return;
            }
            probe_at = std::time::Instant::now() + Duration::from_secs(1);
        }
        std::thread::sleep(
            Duration::from_millis(250)
                .min(deadline.saturating_duration_since(std::time::Instant::now())),
        );
    }
}

/// The two clocks at one moment. Only the wall clock goes on while the computer
/// sleeps.
struct ClockReading {
    steady: std::time::Instant,
    wall: std::time::SystemTime,
}

impl ClockReading {
    fn now() -> Self {
        Self {
            steady: std::time::Instant::now(),
            wall: std::time::SystemTime::now(),
        }
    }

    /// True when the wall clock jumped since then.
    fn has_jumped(&self) -> bool {
        let steady = self.steady.elapsed();
        self.wall
            .elapsed()
            .map_or(true, |wall| wall.abs_diff(steady) > CLOCK_TOLERANCE)
    }

    /// True when much more time went by than was planned: this process stood still.
    fn has_overrun(&self, planned: Duration) -> bool {
        self.steady.elapsed() > planned + CLOCK_TOLERANCE
    }
}

/// Reports when this process stood still, whatever it was doing at that moment.
/// A report is the last moment before that.
fn watch_for_standstill() -> std::sync::mpsc::Receiver<std::time::Instant> {
    const TICK: Duration = Duration::from_secs(1);
    let (sender, reports) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        while !WATCH_STOP.load(Ordering::Relaxed) {
            let reading = ClockReading::now();
            std::thread::sleep(TICK);
            if reading.has_overrun(TICK) && sender.send(reading.steady).is_err() {
                break;
            }
        }
    });
    reports
}

fn cmd_watch(m: &ArgMatches) -> i32 {
    if b(m, "once") {
        return if b(m, "pills-only") {
            cmd_sync(m)
        } else {
            cmd_mirror(m)
        };
    }
    if !b(m, "pills-only") && !b(m, "dry-run") {
        if let Err(error) = api::require_endpoint() {
            return die(error);
        }
    }
    // A named server may come up later. Without a name there is only the command.
    if api::require_endpoint().is_err() {
        if let Err(code) = ensure_herdr() {
            return code;
        }
    }
    let interval = (*m.get_one::<f64>("interval").unwrap()).max(0.5);
    let wait = Duration::from_secs_f64(interval);
    WATCH_STOP.store(false, Ordering::Relaxed);
    install_watch_signals();
    let standstills = watch_for_standstill();
    let mut last_full_read = std::time::Instant::now();
    eprintln!(
        "cmux-herdr watch: {} every {}s (workspace={}); Ctrl-C to stop",
        if b(m, "pills-only") {
            "status"
        } else {
            "tmux-parity"
        },
        interval,
        s(m, "workspace").unwrap_or("auto")
    );

    let want_events = tmux_parity(m) || b(m, "events");
    let mut stream = want_events.then(|| {
        crate::event_stream::EventStream::new((!b(m, "dry-run")).then(event_stream_record_path))
    });
    let mut live_host = None;
    let mut pump: Option<WatchPump> = None;
    let mut note = String::new();
    let mut errors = ErrorDeduplicator::default();

    let mut writer = if want_events {
        let mut writer = ViewerWriter::for_watch(s(m, "workspace"));
        writer.restore_hidden = b(m, "restore-hidden");
        writer
    } else {
        ViewerWriter::default()
    };
    let writes_viewers = (b(m, "mirror") || tmux_parity(m)) && !b(m, "dry-run");
    let is_wanted = tmux_parity(m) && writes_viewers && !b(m, "no-cmux-ratios");
    let mut dividers = crate::divider_sync::DividerSync::new(is_wanted);
    let mut layout_sync =
        crate::layout_sync::LayoutSync::new(tmux_parity(m) && writes_viewers, b(m, "cmux-splits"));
    let mut last_turn = std::time::Instant::now();

    let mut initial = true;
    let mut offline_pause: Option<Duration> = None;
    let mut cmux_pause: Option<Duration> = None;
    let mut last_resync: Option<std::time::Instant> = None;
    let mut clocks = ClockReading::now();
    let periodic_resync = Duration::from_secs_f64((interval * 10.0).max(15.0));
    while !WATCH_STOP.load(Ordering::Relaxed) {
        if let Err(reason) = find_named_herdr() {
            let pause = match offline_pause {
                Some(pause) => (pause * 2).min(LAST_OFFLINE_PAUSE),
                None => {
                    eprintln!("cmux-herdr watch: Herdr does not answer ({reason}). cmux stays as it is; trying again until Herdr is back");
                    if let Some(stream) = stream.as_mut() {
                        stream.note_offline(reason);
                    }
                    FIRST_OFFLINE_PAUSE
                }
            };
            if live_host.is_some() {
                // Only the heartbeat: this is still the writer.
                let _ = watch_reconcile_host(m, &mut live_host, &mut note);
            }
            let _ = writer.renew();
            offline_pause = Some(pause);
            // The same for Herdr: the probe ends the pause, the recovery path
            // at the top of the next iteration notices and answers.
            watch_pause_until(pause, || find_named_herdr().is_ok());
            continue;
        }
        let mut is_back = offline_pause.take().is_some();
        if is_back {
            eprintln!("cmux-herdr watch: Herdr answers again");
        }
        if let Some(pause) = cmux_pause {
            if crate::viewers::find_cmux().is_err() {
                if live_host.is_some() {
                    let _ = watch_reconcile_host(m, &mut live_host, &mut note);
                }
                let _ = writer.renew();
                cmux_pause = Some((pause * 2).min(LAST_OFFLINE_PAUSE));
                // A probe that fires ends only the pause: cmux_pause stays set,
                // so the next iteration runs the unchanged recovery path. The
                // probe only asks whether the socket answers: cmux answers a
                // ping while it starts, and such a pause ends early without
                // harm, since the recovery path renews the lease at once.
                watch_pause_until(pause, || crate::viewers::find_cmux().is_ok());
                continue;
            }
            eprintln!("cmux-herdr watch: cmux answers again");
            cmux_pause = None;
            is_back = true;
        }
        if is_back {
            last_resync = None;
            clocks = ClockReading::now();
            last_full_read = std::time::Instant::now();
        }
        if let Some(pump) = pump.as_mut() {
            pump.transport.is_silent = false;
        }
        let was_waiting = writer.waits_for().is_some();
        if writes_viewers {
            writer.read_request();
        }
        let iteration = (|| -> Result<(), String> {
            // Events count from here on, so the first snapshot comes after this.
            if initial && stream.as_mut().is_some_and(|stream| stream.refresh()) {
                eprintln!("cmux-herdr watch: holding Herdr events.subscribe session");
            }
            if tmux_parity(m) {
                watch_reconcile_host(m, &mut live_host, &mut note)?;
                if live_host.is_some() && pump.is_none() {
                    pump = Some(make_watch_pump());
                    eprintln!(
                        "cmux-herdr watch: pumping pane.read / focus / agent_status into the live apply host"
                    );
                } else if live_host.is_none() {
                    if let Some(mut old_pump) = pump.take() {
                        old_pump.close();
                    }
                    writer.release();
                }
            }
            if initial {
                if let (Some(host), Some(pump)) = (live_host.as_mut(), pump.as_mut()) {
                    let _ = pump.poll(Some(host));
                }
                watch_project(m, &mut writer)?;
                initial = false;
                last_resync = Some(std::time::Instant::now());
                if let Some(stream) = stream.as_mut() {
                    stream.note_refresh();
                }
                return Ok(());
            }
            if let Some(stream) = stream.as_mut() {
                let waiting = ClockReading::now();
                // A look at the dividers can come before the next turn.
                let rest = wait.saturating_sub(last_turn.elapsed());
                let pause = layout_sync.limit_wait(dividers.limit_wait(if rest.is_zero() {
                    wait
                } else {
                    rest
                }));
                let (events, lost) = if stream.is_open() {
                    stream.wait(pause)
                } else {
                    if !is_back {
                        watch_pause(pause);
                    }
                    (Vec::new(), false)
                };
                let mut lost = stream.leave_replaced_server() || lost;
                // The other thread can report a pause that was already noticed here.
                let has_stood_still = standstills.try_iter().any(|start| start > last_full_read);
                if clocks.has_jumped() || waiting.has_overrun(pause) || has_stood_still {
                    last_full_read = std::time::Instant::now();
                    eprintln!("cmux-herdr watch: the computer or this process slept, or the clock was set; reading everything again");
                    stream.leave();
                    lost = true;
                }
                clocks = ClockReading::now();
                if lost && find_named_herdr().is_err() {
                    // The next turn says so and waits.
                    return Ok(());
                }
                lost |= writer.renew().is_err() || writer.restore_asked_ms.is_some();
                if writer.waits_for().is_some() {
                    if !writer.may_take_over() {
                        return Ok(());
                    }
                    lost = true;
                }
                let is_due = live_host.is_some()
                    && pump.is_some()
                    && last_resync.is_none_or(|last| last.elapsed() >= periodic_resync);
                let panes_changed = events.iter().any(|event| {
                    crate::pump::classify_event(Some(event)) == crate::pump::KIND_TOPOLOGY
                });
                let mut event_gap = lost || is_due;
                let mut stream_replaced = false;
                if event_gap || panes_changed || !stream.is_open() {
                    stream_replaced = stream.refresh();
                    event_gap |= stream_replaced;
                }
                let has_news = event_gap || !events.is_empty();
                if has_news || last_turn.elapsed() >= wait {
                    last_turn = std::time::Instant::now();
                    watch_apply_events(
                        m,
                        &mut writer,
                        live_host.as_mut(),
                        pump.as_mut(),
                        &events,
                        event_gap,
                    )?;
                    if event_gap {
                        last_resync = Some(std::time::Instant::now());
                    }
                    if has_news || live_host.is_none() {
                        stream.note_refresh();
                    }
                }
                // A periodic resync is housekeeping, not a change: it must
                // not reset the idle clock of the dividers, or the quiet
                // minute a selected workspace polls faster after never comes.
                let is_housekeeping_only = is_due && events.is_empty() && !lost && !stream_replaced;
                if has_news && !is_housekeeping_only {
                    dividers.note_projection();
                    layout_sync.note_projection();
                }
                if live_host.is_some()
                    && writer.waits_for().is_none()
                    && !WATCH_STOP.load(Ordering::Relaxed)
                {
                    // The layout look rides on the divider look and reads the same
                    // `tree` answer, so at rest cmux is asked once a second, exactly
                    // as before layout sync existed. A sync that is in the middle of
                    // a change it started (a split whose answer is missing) does not
                    // wait for a slowed down divider look: it reads on its own.
                    // `--no-cmux-ratios` turns only the divider sync off; the layout
                    // sync then reads on its own schedule, or it would never run.
                    let tree_is_due = if dividers.is_enabled() {
                        dividers.is_due()
                    } else {
                        layout_sync.is_due()
                    };
                    let divider_tree = if tree_is_due {
                        crate::layout_sync::LayoutSync::read_tree(&mut writer).ok()
                    } else {
                        None
                    };
                    let divider_needs = match divider_tree.as_ref() {
                        Some(tree) => dividers.look_with_tree(&mut writer, tree),
                        None => dividers.look(&mut writer),
                    };
                    if divider_needs && !WATCH_STOP.load(Ordering::Relaxed) {
                        watch_project(m, &mut writer)?;
                        dividers.note_projection();
                        layout_sync.note_projection();
                    }
                    // Two looks never wait on the same silent Herdr twice in one turn:
                    // when the divider look already timed out on it, the layout look
                    // would only stack a second 5 s wait, and a stop even a third.
                    let herdr_is_silent = dividers.report["state"] == json!("paused")
                        && dividers.report["reason"]
                            .as_str()
                            .is_some_and(|reason| reason.contains(crate::socket::NO_ANSWER));
                    let layout_needs = if herdr_is_silent || WATCH_STOP.load(Ordering::Relaxed) {
                        false
                    } else {
                        match divider_tree.as_ref() {
                            Some(tree) => layout_sync.look_with_tree(&mut writer, tree),
                            None if layout_sync.has_open_work() && layout_sync.is_due() => {
                                layout_sync.look(&mut writer)
                            }
                            None => false,
                        }
                    };
                    if layout_needs && !WATCH_STOP.load(Ordering::Relaxed) {
                        watch_project(m, &mut writer)?;
                        dividers.note_projection();
                        layout_sync.note_projection();
                    }
                    stream.note_dividers(&dividers.report);
                    stream.note_layout(&layout_sync.report);
                }
            } else {
                watch_project(m, &mut writer)?;
            }
            Ok(())
        })();
        match iteration {
            Ok(()) => errors.success(),
            Err(error) => {
                initial = false;
                // The change is not shown yet, so read a snapshot next time.
                last_resync = None;
                if let Err(reason) = crate::viewers::find_cmux() {
                    eprintln!("cmux-herdr watch: cmux does not answer ({reason}). Waiting until it is back");
                    if let Some(stream) = stream.as_mut() {
                        stream.note_cmux_away(reason);
                    }
                    cmux_pause = Some(FIRST_OFFLINE_PAUSE);
                    continue;
                }
                errors.report(format!("cmux-herdr: {error}"));
            }
        }
        if let Some(pid) = writer.waits_for() {
            watch_note(&mut note, note_other_watch(pid));
        } else if was_waiting {
            watch_note(
                &mut note,
                "cmux-herdr watch: the other one is gone; this one writes to cmux now".into(),
            );
        }
        if let Some(stream) = stream.as_mut() {
            stream.show_record(writer.waits_for().is_none());
        }
        if writer.has_left_tabs {
            // Make the next full look come sooner.
            let soon = std::time::Instant::now() + LEFT_TAB_PAUSE;
            let due = soon.checked_sub(periodic_resync);
            last_resync = last_resync.and_then(|last| Some(last.min(due?)));
        }
        if !want_events {
            watch_pause(wait);
        }
    }

    eprintln!("\ncmux-herdr watch: stopping…");
    if let Some(host) = live_host.as_mut() {
        let closed = host.detach();
        eprintln!(
            "cmux-herdr watch: detached (server_stopped={})",
            closed["server_stopped"].as_bool().unwrap_or(false)
        );
    }
    if let Some(mut pump) = pump {
        pump.close();
    }
    0
}

fn cmd_attach_pane(m: &ArgMatches) -> i32 {
    if !b(m, "read-only") {
        if let Err(error) = api::require_endpoint() {
            return die(error);
        }
    }
    match crate::mirror::attach_pane_loop(
        &current_socket_path(),
        s(m, "pane_id").unwrap(),
        (*m.get_one::<f64>("interval").unwrap()).max(0.05),
        *m.get_one::<i64>("lines").unwrap(),
        !b(m, "read-only"),
        !b(m, "no-raw-tty"),
        !b(m, "no-ansi"),
    ) {
        Ok(code) => code,
        Err(error) => die(error),
    }
}

fn live_inputs() -> Result<
    (
        crate::model::Snapshot,
        Vec<crate::engine::HerdrWindow>,
        String,
    ),
    i32,
> {
    let socket = crate::live::resolve_socket_path().ok_or_else(|| die(NEEDS_ABSOLUTE_SOCKET))?;
    let snap = fetch_snapshot().map_err(die)?;
    let desired = crate::mirror::desired_mirrors(&snap, "all", None, None, true).map_err(die)?;
    let windows = crate::mirror::build_herdr_windows(&snap, &desired);
    Ok((snap, windows, socket))
}

fn print_restored_viewers(viewers: &Value) {
    let rows = |key: &str| viewers[key].as_array().cloned().unwrap_or_default();
    if viewers.is_object() {
        println!(
            "viewers: {} back in their tabs, {} in a new tab",
            rows("restored").len(),
            rows("created").len()
        );
    }
    if let Some(pid) = viewers["waits_for_pid"].as_i64() {
        println!("  another cmux-herdr (process {pid}) writes to this cmux workspace");
        println!("  a `watch` brings them back now and says so in its output; after a `mirror` run this again");
    }
    for note in crate::mirror::list_left_tabs(viewers.get("left")) {
        println!("  {note}");
    }
    for error in rows("errors") {
        println!("  error: {}", plain(&error));
    }
}

fn cmd_live(name: &str, m: &ArgMatches) -> i32 {
    if let Err(code) = ensure_herdr() {
        return code;
    }
    let (mut snap, windows, socket) = match live_inputs() {
        Ok(v) => v,
        Err(code) => return code,
    };
    // `observe` calls the whole server "main".
    let mut session = "main".to_string();
    if let Some(wanted) = s(m, "session").filter(|wanted| name != "observe" || *wanted != "main") {
        session = match crate::live::keep_session(&mut snap, wanted) {
            Ok(id) => id,
            Err(error) => return die(error),
        };
    }
    let payload = match name {
        "attach" => {
            let sessions = crate::live::sessions_from_snapshot(&snap);
            let (_, payload) =
                crate::live::attach_live(&windows, &sessions, &socket, !b(m, "no-activate"), true);
            payload
        }
        "detach" => crate::live::detach_live(&windows, &socket),
        "restore" => {
            let sessions = crate::live::sessions_from_snapshot(&snap);
            let (host, mut payload) = crate::live::restore_live(&windows, &sessions, &socket);
            // Without a host another writer is at work. A `watch` is asked to do this.
            if host.is_some() || payload["plugin_live"] == json!(true) {
                match crate::mirror::restore_viewers(&snap) {
                    Ok(Some(viewers)) => {
                        let is_done =
                            viewers["errors"] == json!([]) && viewers["waits_for_pid"].is_null();
                        if payload["outcome"] == json!("no_persist") && is_done {
                            payload["ok"] = json!(true);
                        }
                        payload["viewers"] = viewers;
                    }
                    Ok(None) => {}
                    Err(error) => payload["viewers"] = json!({"errors": [error.to_string()]}),
                }
            }
            payload
        }
        "sessions" => crate::live::list_sessions_live(&snap, &socket),
        "observe" => {
            let raw = s(m, "method").unwrap();
            let method = if raw.starts_with("remote.herdr.") {
                raw.to_string()
            } else {
                format!("remote.herdr.{raw}")
            };
            if method == "remote.herdr.sessions" {
                crate::live::list_sessions_live(&snap, &socket)
            } else {
                let (_, payload) = crate::live::observe_live(&windows, &socket, &method, &session);
                payload
            }
        }
        _ => unreachable!(),
    };
    if b(m, "json") {
        pretty(&payload)
    } else {
        match name {
            "attach" => {
                if payload["writer"] == json!("native")
                    || payload["outcome"] == json!("native_owns")
                {
                    println!("native owns this host; plugin apply not started")
                } else {
                    println!(
                        "attached {} tabs={} server_stopped={}",
                        plain(&payload["outcome"]),
                        payload["apply"]["tabs"].as_array().map_or(0, Vec::len),
                        plain(&payload["server_stopped"])
                    );
                    if let Some(path) = payload["restore_path"].as_str() {
                        println!("restore: {path}")
                    }
                }
            }
            "detach" => {
                if payload["outcome"] == json!("native_owns") {
                    println!("native owns this host; plugin did not detach native")
                } else {
                    println!(
                        "detached (server_stopped={}; Herdr session left running)",
                        plain(&payload["server_stopped"])
                    )
                }
            }
            "restore" => {
                if payload["outcome"] == json!("native_owns") {
                    println!("native owns this host; restore stays on the native path")
                } else {
                    println!(
                        "restore {} server_stopped={}",
                        payload
                            .get("mode")
                            .or_else(|| payload.get("outcome"))
                            .map(plain)
                            .unwrap_or_default(),
                        plain(&payload["server_stopped"])
                    );
                    print_restored_viewers(&payload["viewers"]);
                }
            }
            "sessions" => {
                println!("socket: {}", plain(&payload["socket"]));
                let sessions = payload["sessions"].as_array();
                if sessions.map(|items| items.is_empty()).unwrap_or(true) {
                    println!("sessions: (none)");
                } else {
                    println!("sessions:");
                    for session in sessions.unwrap() {
                        println!(
                            "  {}  name={}  windows={}  attached={}",
                            plain(&session["id"]),
                            plain(&session["name"]),
                            plain(&session["windows"]),
                            plain(&session["attached"])
                        );
                    }
                }
            }
            _ => println!("{}", payload),
        }
    }
    if name == "sessions" {
        return if payload["ok"].as_bool().unwrap_or(true) {
            0
        } else {
            2
        };
    }
    if payload["ok"].as_bool().unwrap_or(false) {
        0
    } else {
        2
    }
}

#[cfg(target_os = "macos")]
fn update_manager() -> crate::update::ServiceManager {
    crate::update::ServiceManager::Launchd {
        domain: format!("gui/{}", rustix::process::getuid().as_raw()),
    }
}
#[cfg(not(target_os = "macos"))]
fn update_manager() -> crate::update::ServiceManager {
    crate::update::ServiceManager::Systemd
}
fn file_change(value: crate::update::FileChange) -> &'static str {
    match value {
        crate::update::FileChange::Changed => "changed",
        crate::update::FileChange::Unchanged => "unchanged",
    }
}
fn update_paths(
    action: &str,
    m: &ArgMatches,
    manager: &crate::update::ServiceManager,
) -> Result<crate::update::ServicePaths, i32> {
    match action {
        "status" | "uninstall" => {
            crate::update::ServicePaths::discover_service_state(manager).map_err(die)
        }
        "install" | "run" => {
            crate::update::ServicePaths::discover(manager, s(m, "herdr").map(Path::new))
                .map_err(die)
        }
        _ => unreachable!(),
    }
}
fn cmd_update_service(m: &ArgMatches) -> i32 {
    let (action, sub) = m.subcommand().expect("required update-service action");
    let manager = update_manager();
    let paths = match update_paths(action, sub, &manager) {
        Ok(v) => v,
        Err(code) => return code,
    };
    let result = match action {
        "install" => {
            let request = crate::update::InstallRequest::new(
                manager,
                paths,
                s(sub, "channel").unwrap().to_string(),
                s(sub, "manifest-url").unwrap().to_string(),
            );
            match crate::update::install_service(&request, &crate::update::RealCommandRunner) {
                Ok(out) => {
                    json!({"ok":true,"action":"install","config":file_change(out.config),"runtime_binary":out.runtime_binary,"definitions":out.definitions,"uninstall_command":out.uninstall_command})
                }
                Err(e) => return die(e),
            }
        }
        "uninstall" => match crate::update::uninstall_service(
            &manager,
            &paths,
            &crate::update::RealCommandRunner,
        ) {
            Ok(out) => {
                json!({"ok":true,"action":"uninstall","config":file_change(out.config),"removed":out.removed,"command_warnings":out.command_warnings})
            }
            Err(e) => return die(e),
        },
        "run" => {
            let request = crate::update::UpdateRequest::new(
                paths.herdr_binary.clone(),
                paths.state_root.clone(),
            );
            match crate::update::run_update(
                &request,
                &crate::update::RealCommandRunner,
                &crate::update::SystemLiveness,
            ) {
                Ok(crate::update::UpdateOutcome::Busy { pid }) => {
                    json!({"ok":true,"action":"run","outcome":"busy","pid":pid})
                }
                Ok(crate::update::UpdateOutcome::Current { version, digest }) => {
                    json!({"ok":true,"action":"run","outcome":"current","version":version,"sha256":digest})
                }
                Ok(crate::update::UpdateOutcome::Updated {
                    from_version,
                    to_version,
                    digest,
                    backup,
                }) => {
                    json!({"ok":true,"action":"run","outcome":"updated","from_version":from_version,"to_version":to_version,"sha256":digest,"backup":backup})
                }
                Err(e) => return die(e),
            }
        }
        "status" => {
            let definitions = match manager {
                crate::update::ServiceManager::Launchd { .. } => vec![paths.launchd_plist()],
                crate::update::ServiceManager::Systemd => {
                    vec![paths.systemd_service(), paths.systemd_timer()]
                }
            };
            let runtime = paths.runtime_binary();
            json!({"ok":true,"action":"status","installed":runtime.exists()&&definitions.iter().all(|p|p.exists()),"runtime_binary":runtime,"runtime_exists":runtime.exists(),"definitions":definitions.iter().map(|p|json!({"path":p,"exists":p.exists()})).collect::<Vec<_>>(),"config_path":paths.config_path,"state_root":paths.state_root})
        }
        _ => unreachable!(),
    };
    if b(sub, "json") {
        pretty(&result)
    } else {
        println!(
            "update-service {action}: {}",
            if result["ok"].as_bool().unwrap_or(false) {
                result
                    .get("outcome")
                    .and_then(Value::as_str)
                    .unwrap_or("ok")
            } else {
                "failed"
            }
        )
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parser_registers_every_python_handler_once() {
        let fixture: Value =
            serde_json::from_str(include_str!("../tests/cli_golden.json")).unwrap();
        let expected: Vec<String> = fixture["python_commands"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        assert_eq!(expected.len(), 62);
        let extras = ["sidebar", "update-service", "rail", "machines"];
        let mut actual: Vec<String> = build_parser()
            .get_subcommands()
            .map(|c| c.get_name().to_string())
            .filter(|n| !extras.contains(&n.as_str()))
            .collect();
        actual.sort();
        assert_eq!(actual, expected);
        for extra in extras {
            assert!(build_parser().find_subcommand(extra).is_some());
        }
    }
    #[test]
    fn parser_preserves_watch_defaults_and_choices() {
        let watch = build_parser()
            .try_get_matches_from(["cmux-herdr", "watch"])
            .unwrap();
        let sub = watch.subcommand_matches("watch").unwrap();
        assert!(!b(sub, "pills-only"));
        assert!(tmux_parity(sub));
        assert_eq!(*sub.get_one::<f64>("interval").unwrap(), 3.0);
        let pills = build_parser()
            .try_get_matches_from(["cmux-herdr", "watch", "--pills-only"])
            .unwrap();
        assert!(!tmux_parity(pills.subcommand_matches("watch").unwrap()));
        assert!(build_parser()
            .try_get_matches_from(["cmux-herdr", "resize-pane", "--direction", "diagonal"])
            .is_err());
    }
    #[test]
    fn a_wall_clock_that_ran_on_alone_counts_as_sleep() {
        // While the computer sleeps the steady clock stands still.
        let hour = Duration::from_secs(3600);
        let mut clocks = ClockReading::now();
        assert!(!clocks.has_jumped());
        clocks.wall -= hour;
        assert!(clocks.has_jumped());
        clocks.wall += 2 * hour;
        assert!(clocks.has_jumped(), "the clock was set back");
    }
    #[test]
    fn error_deduplicator_resets_after_success() {
        let mut errors = ErrorDeduplicator::default();
        errors.report("same failure".into());
        errors.report("same failure".into());
        assert_eq!(errors.last, "same failure");
        errors.success();
        assert!(errors.last.is_empty());
        errors.report("same failure".into());
        assert_eq!(errors.last, "same failure");
    }
}
