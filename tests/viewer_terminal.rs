//! The pane viewer in a real terminal, against a Herdr that answers, refuses
//! or stays silent.

use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Child, Command, ExitStatus};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use rustix::termios::{tcgetattr, InputModes, LocalModes};
use serde_json::{json, Value};

mod strict_fakes;
use strict_fakes::{
    install_fake_herdr, open_terminal, spawn_in_terminal, wait_until, write_executable,
    DeadForward, FakeHerdr,
};

const SOON: Duration = Duration::from_secs(10);
/// After an outage the viewer throws keys away until nobody typed for a moment.
const PAUSE: Duration = Duration::from_millis(600);

/// Panes with the terminal that runs in each.
fn panes(rows: &[(&str, &str)]) -> Value {
    let panes: Vec<Value> = rows
        .iter()
        .map(|(pane_id, terminal_id)| {
            json!({"pane_id": pane_id, "terminal_id": terminal_id, "tab_id": "w1:t1", "workspace_id": "w1"})
        })
        .collect();
    json!({ "panes": panes })
}

/// One viewer of pane w1:p1 in a pseudo terminal of its own.
struct Viewer {
    temp: tempfile::TempDir,
    herdr: Option<FakeHerdr>,
    child: Child,
    /// Where the user types.
    keyboard: File,
    /// Keeps the terminal open after the viewer is gone.
    _terminal: File,
    screen: Arc<Mutex<Vec<u8>>>,
}

impl Viewer {
    fn start() -> Self {
        Self::start_with(&[], true)
    }

    fn start_with(options: &[&str], is_herdr_up: bool) -> Self {
        Self::start_where(options, is_herdr_up, |_, _| ())
    }

    /// `prepare` gets the directory with the socket and the keyboard before the
    /// viewer runs.
    fn start_where(
        options: &[&str],
        is_herdr_up: bool,
        prepare: impl FnOnce(&Path, &mut File),
    ) -> Self {
        Self::start_viewer(options, is_herdr_up, false, prepare)
    }

    fn start_viewer(
        options: &[&str],
        is_herdr_up: bool,
        is_machine_viewer: bool,
        prepare: impl FnOnce(&Path, &mut File),
    ) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let herdr = is_herdr_up.then(|| {
            FakeHerdr::start(
                &temp.path().join("herdr.sock"),
                panes(&[("w1:p1", "term_1")]),
            )
        });
        // It answers every command, so a second delivery would look fine.
        write_executable(
            &temp.path().join("herdr"),
            "#!/bin/sh\necho \"$*\" >> \"$0.log\"\necho '{\"result\":{\"type\":\"ok\"}}'\n",
        );
        let (mut keyboard, terminal) = open_terminal();
        prepare(temp.path(), &mut keyboard);
        let path = std::env::var("PATH").unwrap_or_default();
        let mut command = Command::new(env!("CARGO_BIN_EXE_cmux-herdr"));
        command
            .args(["attach-pane", "w1:p1", "--interval", "0.1"])
            .args(options)
            .env("PATH", format!("{}:{path}", temp.path().display()))
            .env("HOME", temp.path())
            .env("XDG_STATE_HOME", temp.path().join("state"))
            .env("HERDR_SOCKET_PATH", temp.path().join("herdr.sock"));
        if is_machine_viewer {
            command.env("CMUX_HERDR_KEEP_VIEWER", "1");
        }
        let child = spawn_in_terminal(&mut command, &terminal);
        let screen = Arc::new(Mutex::new(Vec::new()));
        let (mut output, shown) = (keyboard.try_clone().unwrap(), Arc::clone(&screen));
        thread::spawn(move || {
            let mut chunk = [0; 4096];
            while let Ok(size @ 1..) = output.read(&mut chunk) {
                shown.lock().unwrap().extend_from_slice(&chunk[..size]);
            }
        });
        let viewer = Self {
            temp,
            herdr,
            child,
            keyboard,
            _terminal: terminal,
            screen,
        };
        if is_herdr_up {
            viewer.wait_for_text("watch frame");
        }
        viewer
    }

    /// Start Herdr again at the same path.
    fn restart_herdr(&mut self, rows: &[(&str, &str)]) {
        self.herdr = Some(FakeHerdr::start(
            &self.temp.path().join("herdr.sock"),
            panes(rows),
        ));
    }

    fn count_on_screen(&self, text: &str) -> usize {
        self.screen().matches(text).count()
    }

    /// Keys that the viewer has not read from its terminal.
    fn unread_keys(&self) -> u64 {
        rustix::io::ioctl_fionread(&self._terminal).unwrap()
    }

    fn is_running(&mut self) -> bool {
        self.child.try_wait().unwrap().is_none()
    }

    fn herdr(&self) -> &FakeHerdr {
        self.herdr.as_ref().unwrap()
    }

    fn type_bytes(&mut self, bytes: &[u8]) {
        self.keyboard.write_all(bytes).unwrap();
    }

    fn screen(&self) -> String {
        String::from_utf8_lossy(&self.screen.lock().unwrap()).into_owned()
    }

    #[track_caller]
    fn wait_for_text(&self, text: &str) {
        let is_shown = wait_until(SOON, || self.screen().contains(text));
        assert!(
            is_shown,
            "{text:?} is not on the screen: {:?}",
            self.screen()
        );
    }

    /// All text that Herdr got for the pane, in one piece.
    fn sent_text(&self) -> String {
        let requests = self.herdr().requests("pane.send_text");
        let texts = requests.iter().map(|params| {
            assert_eq!(params["pane_id"], "w1:p1");
            params["text"].as_str().unwrap()
        });
        texts.collect()
    }

    #[track_caller]
    fn wait_for_sent_text(&self, text: &str) {
        wait_until(SOON, || self.sent_text().len() >= text.len());
        assert_eq!(self.sent_text(), text);
    }

    /// Commands the viewer ran through the herdr command line.
    fn cli_calls(&self) -> String {
        fs::read_to_string(self.temp.path().join("herdr.log")).unwrap_or_default()
    }

    /// Is the terminal in the mode in which a normal shell reads a line?
    fn is_line_mode(&self) -> bool {
        // macOS revokes the other end when the viewer exits.
        let mode = tcgetattr(&self.keyboard).unwrap();
        mode.local_modes
            .contains(LocalModes::ICANON | LocalModes::ECHO | LocalModes::ISIG)
            && mode.input_modes.contains(InputModes::ICRNL)
    }

    #[track_caller]
    fn wait_for_exit(&mut self) -> ExitStatus {
        assert!(
            wait_until(SOON, || self.child.try_wait().unwrap().is_some()),
            "the viewer still runs"
        );
        self.child.wait().unwrap()
    }
}

impl Drop for Viewer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn typed_bytes_arrive_complete_and_in_order() {
    let mut viewer = Viewer::start();
    // The emoji lies across byte 64, the é across two separate writes.
    let typed = format!("{}\u{1F600}", "a".repeat(63));
    viewer.type_bytes(typed.as_bytes());
    viewer.wait_for_sent_text(&typed);
    viewer.type_bytes(&"é".as_bytes()[..1]);
    thread::sleep(Duration::from_millis(400));
    assert_eq!(viewer.sent_text(), typed, "half a character was sent");
    viewer.type_bytes(&"é".as_bytes()[1..]);
    // An agent submits on a carriage return and takes a line feed as text.
    viewer.type_bytes(b"\r");
    viewer.wait_for_sent_text(&format!("{typed}é\r"));
    let is_echoed = viewer.screen().contains("aaa");
    assert!(!is_echoed, "the terminal echoed what the pane shows itself");
}

#[test]
fn keys_that_waited_in_the_terminal_before_the_viewer_started_go_nowhere() {
    for options in [&[][..], &["--no-raw-tty"]] {
        // A person was typing into the shell that the viewer took the place of.
        let mut viewer = Viewer::start_where(options, true, |_, keyboard| {
            keyboard.write_all(b"ce-with-lease\r\n").unwrap();
        });
        thread::sleep(PAUSE);
        assert_eq!(viewer.sent_text(), "");
        viewer.type_bytes(b"ls\n");
        viewer.wait_for_sent_text("ls\n");
    }
}

#[test]
fn a_socket_that_only_the_herdr_command_accepts_still_works() {
    for problem in ["link", "mode"] {
        let mut viewer = Viewer::start_where(&[], true, |directory, _| {
            install_fake_herdr(directory);
            let socket = directory.join("herdr.sock");
            if problem == "link" {
                fs::rename(&socket, directory.join("real.sock")).unwrap();
                std::os::unix::fs::symlink(directory.join("real.sock"), socket).unwrap();
            } else {
                fs::set_permissions(socket, fs::Permissions::from_mode(0o644)).unwrap();
            }
        });
        viewer.type_bytes(b"ls\r");
        viewer.wait_for_sent_text("ls\r");
        assert_eq!(viewer.count_on_screen("offline"), 0);
        // The pane is gone.
        viewer.herdr().set_snapshot(panes(&[("w1:p2", "term_2")]));
        assert_eq!(viewer.wait_for_exit().code(), Some(1), "{problem}");
    }
}

#[test]
fn output_flows_while_nobody_types() {
    let viewer = Viewer::start();
    viewer.herdr().set_pane_text("second frame");
    viewer.wait_for_text("second frame");
    viewer.herdr().set_pane_text("third frame");
    viewer.wait_for_text("third frame");
}

#[test]
fn a_lost_acknowledgement_is_shown_and_not_sent_again() {
    let mut viewer = Viewer::start();
    viewer.herdr().lose_replies("pane.send_text");
    viewer.type_bytes(b"x");
    viewer.wait_for_text("delivery uncertain");
    thread::sleep(Duration::from_millis(500));
    assert_eq!(viewer.sent_text(), "x");
    assert_eq!(viewer.cli_calls(), "");
}

#[test]
fn keys_typed_while_herdr_is_silent_go_nowhere() {
    let mut viewer = Viewer::start();
    viewer.herdr().lose_replies("pane.send_text");
    viewer.herdr().delay_replies(Duration::from_secs(1));
    // The last byte starts a character that never comes.
    viewer.type_bytes(b"x\xc3");
    viewer.wait_for_sent_text("x");
    viewer.type_bytes(b"rm\r");
    viewer.wait_for_text("delivery uncertain");
    viewer.herdr().delay_replies(Duration::ZERO);
    viewer.type_bytes(b"z");
    viewer.wait_for_sent_text("xz");
}

// macOS revokes the terminal of a viewer that is gone.
#[cfg(target_os = "linux")]
#[test]
fn keys_for_a_gone_pane_do_not_reach_the_shell() {
    let mut viewer = Viewer::start();
    assert!(wait_until(SOON, || !viewer.is_line_mode()));
    viewer.herdr().delay_replies(Duration::from_millis(500));
    viewer.herdr().set_snapshot(panes(&[("w1:p2", "term_2")]));
    let before = viewer.herdr().requests("pane.list").len();
    assert!(wait_until(SOON, || viewer
        .herdr()
        .requests("pane.list")
        .len()
        > before));
    viewer.type_bytes(b"rm -r x\r");
    viewer.wait_for_exit();
    let mut mode = tcgetattr(&viewer._terminal).unwrap();
    mode.make_raw();
    rustix::termios::tcsetattr(
        &viewer._terminal,
        rustix::termios::OptionalActions::Now,
        &mode,
    )
    .unwrap();
    assert_eq!(viewer.unread_keys(), 0, "bytes wait for the shell");
}

#[test]
fn a_refusal_is_shown_as_a_refusal() {
    let mut viewer = Viewer::start();
    let herdr = viewer.herdr();
    herdr.use_empty_error_ids();
    herdr.refuse("pane.send_text", "invalid_request", "invalid request: no");
    viewer.type_bytes(b"x");
    viewer.wait_for_text("invalid request: no");
    thread::sleep(Duration::from_millis(500));
    assert_eq!(viewer.sent_text(), "x");
    assert_eq!(viewer.cli_calls(), "");
    assert!(!viewer.screen().contains("delivery uncertain"));
}

#[test]
fn the_terminal_gets_its_mode_back() {
    let mut detached = Viewer::start();
    assert!(wait_until(SOON, || !detached.is_line_mode()));
    detached.type_bytes(b"\x03");
    detached.wait_for_exit();
    assert!(detached.is_line_mode(), "after Ctrl-C");

    let mut gone = Viewer::start();
    assert!(wait_until(SOON, || !gone.is_line_mode()));
    gone.herdr().set_snapshot(panes(&[("w1:p2", "term_2")]));
    assert_eq!(gone.wait_for_exit().code(), Some(1));
    assert!(gone.is_line_mode(), "after the pane is gone");
}

const OFFLINE: &str = "Typing is ignored";

#[test]
fn a_viewer_outlives_every_outage_and_sends_nothing_that_was_typed_meanwhile() {
    let mut viewer = Viewer::start();
    let socket = viewer.temp.path().join("herdr.sock");
    for (round, outage) in ["killed", "stopped", "dead forward", "silent forward"]
        .into_iter()
        .enumerate()
    {
        viewer.herdr = None;
        let forward = match outage {
            "stopped" => {
                fs::remove_file(&socket).unwrap();
                None
            }
            "dead forward" => Some(DeadForward::start(&socket, false)),
            "silent forward" => Some(DeadForward::start(&socket, true)),
            _ => None,
        };
        let is_offline = || viewer.count_on_screen(OFFLINE) == round + 1;
        assert!(
            wait_until(SOON, is_offline),
            "{outage}: {}",
            viewer.screen()
        );
        for _ in 0..3 {
            viewer.type_bytes(b"touch marker\r");
            assert!(
                wait_until(Duration::from_secs(1), || viewer.unread_keys() == 0),
                "{outage}: keys wait in the terminal"
            );
            thread::sleep(Duration::from_millis(400));
        }
        assert!(viewer.is_running(), "{outage}: {}", viewer.screen());
        assert_eq!(viewer.count_on_screen(OFFLINE), round + 1, "{outage}");

        drop(forward);
        viewer.restart_herdr(&[("w1:p1", "term_1")]);
        let is_back = || viewer.count_on_screen("Herdr answers again") > round;
        assert!(wait_until(SOON, is_back), "{outage}: {}", viewer.screen());
        thread::sleep(PAUSE);
        assert_eq!(viewer.sent_text(), "", "{outage}");
        viewer.type_bytes(b"ok\r");
        viewer.wait_for_sent_text("ok\r");
        assert_eq!(viewer.cli_calls(), "", "{outage}");
    }
}

#[test]
fn keys_that_waited_for_seconds_go_nowhere() {
    use rustix::process::{kill_process, Pid, Signal};
    let mut viewer = Viewer::start();
    // A computer that is too busy for the viewer, or sleeps. No answer of Herdr is slow.
    let pid = Pid::from_child(&viewer.child);
    kill_process(pid, Signal::STOP).unwrap();
    viewer.type_bytes(b"rm\r");
    thread::sleep(Duration::from_secs(3));
    kill_process(pid, Signal::CONT).unwrap();
    viewer.wait_for_text("answered late");
    thread::sleep(PAUSE);
    assert_eq!(viewer.sent_text(), "");
    viewer.type_bytes(b"ls\r");
    viewer.wait_for_sent_text("ls\r");
}

#[test]
fn keys_typed_while_herdr_holds_a_delivery_go_nowhere() {
    let mut viewer = Viewer::start();
    let herdr = viewer.herdr();
    herdr.delay_reply("pane.send_text", Duration::from_secs(3));
    viewer.type_bytes(b"x");
    viewer.wait_for_sent_text("x");
    viewer.type_bytes(b"rm\r");
    viewer.wait_for_text("answered late");
    viewer.herdr().delay_reply("pane.send_text", Duration::ZERO);
    thread::sleep(PAUSE);
    assert_eq!(viewer.sent_text(), "x");
    viewer.type_bytes(b"z");
    viewer.wait_for_sent_text("xz");
}

#[test]
fn a_slow_herdr_still_gets_every_key() {
    let mut viewer = Viewer::start();
    viewer.herdr().delay_replies(Duration::from_secs(1));
    for number in 1..=4 {
        viewer.type_bytes(b"a");
        viewer.wait_for_sent_text(&"a".repeat(number));
    }
    thread::sleep(Duration::from_secs(3));
    assert_eq!(viewer.count_on_screen("answered late"), 0);
}

#[test]
fn a_paste_that_runs_into_the_reconnection_is_thrown_away_whole() {
    let mut viewer = Viewer::start();
    viewer.herdr = None;
    viewer.wait_for_text(OFFLINE);
    viewer.type_bytes(b"echo a; ");
    viewer.restart_herdr(&[("w1:p1", "term_1")]);
    let found = wait_until(SOON, || {
        viewer.type_bytes(b"rm -r /tmp/x\r");
        !viewer.herdr().requests("pane.read").is_empty()
    });
    assert!(found, "{}", viewer.screen());
    for _ in 0..50 {
        viewer.type_bytes(b"rm -r /tmp/x\r");
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(viewer.count_on_screen("Herdr answers again"), 0);
    viewer.wait_for_text("Herdr answers again");
    assert_eq!(viewer.sent_text(), "");
    viewer.type_bytes(b"ls\r");
    viewer.wait_for_sent_text("ls\r");
}

#[test]
fn keys_for_the_old_program_never_reach_a_new_one_in_the_same_pane() {
    let mut viewer = Viewer::start();
    viewer.type_bytes(b"a");
    viewer.wait_for_sent_text("a");
    // Herdr was killed and started between two looks of the viewer.
    viewer.herdr().set_snapshot(panes(&[("w1:p1", "term_2")]));
    viewer.type_bytes(b"rm -r x\r");
    viewer.wait_for_text("a new program runs in this pane");
    thread::sleep(PAUSE);
    assert_eq!(viewer.sent_text(), "a");
    viewer.type_bytes(b"y");
    viewer.wait_for_sent_text("ay");

    // The same after an outage that the viewer did see.
    viewer.herdr = None;
    viewer.wait_for_text(OFFLINE);
    viewer.restart_herdr(&[("w1:p1", "term_3")]);
    let is_told = || viewer.count_on_screen("a new program runs in this pane") > 1;
    assert!(wait_until(SOON, is_told), "{}", viewer.screen());
}

#[test]
fn a_machine_viewer_keeps_its_terminal_when_the_shown_pane_closes() {
    let mut viewer = Viewer::start_viewer(&[], true, true, |_, _| ());
    viewer.herdr().set_snapshot(panes(&[("w1:p2", "term_2")]));
    viewer.wait_for_text("pane w1:p1 is gone");
    viewer.type_bytes(b"must not reach the surviving pane\n");
    assert!(wait_until(SOON, || viewer.unread_keys() == 0));
    assert!(viewer.is_running(), "{}", viewer.screen());
    assert_eq!(viewer.sent_text(), "");
}

#[test]
fn only_a_list_with_other_panes_proves_that_a_pane_is_gone() {
    let mut viewer = Viewer::start();
    // A Herdr that lost its session, or has not loaded it, has no panes at all.
    viewer.herdr().set_snapshot(panes(&[]));
    viewer.wait_for_text(OFFLINE);
    thread::sleep(Duration::from_secs(1));
    assert!(viewer.is_running(), "{}", viewer.screen());
    // A refused list proves nothing either.
    let herdr = viewer.herdr();
    herdr.refuse("pane.list", "internal_error", "busy");
    herdr.set_snapshot(panes(&[("w1:p2", "term_2")]));
    thread::sleep(Duration::from_secs(3));
    assert!(viewer.is_running(), "{}", viewer.screen());
    viewer.herdr().accept("pane.list");
    assert_eq!(viewer.wait_for_exit().code(), Some(1));
    viewer.wait_for_text("pane w1:p1 is gone");
}

#[test]
fn a_viewer_waits_for_a_herdr_that_is_not_up_yet() {
    for options in [&[][..], &["--read-only"]] {
        let mut viewer = Viewer::start_with(options, false);
        viewer.wait_for_text("offline");
        viewer.restart_herdr(&[("w1:p1", "term_1")]);
        viewer.wait_for_text("watch frame");
        viewer.herdr = None;
        let is_offline = || viewer.count_on_screen("offline") == 2;
        assert!(wait_until(SOON, is_offline), "{}", viewer.screen());
        assert!(viewer.is_running());
    }
}

#[test]
fn the_end_of_the_input_ends_a_viewer_that_is_offline() {
    let mut viewer = Viewer::start_with(&["--no-raw-tty"], true);
    viewer.herdr = None;
    viewer.wait_for_text(OFFLINE);
    viewer.type_bytes(b"\x04");
    assert_eq!(viewer.wait_for_exit().code(), Some(0));
}
