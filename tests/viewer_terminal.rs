//! The pane viewer in a real terminal, against a Herdr that answers, refuses
//! or stays silent.

use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use rustix::termios::{tcgetattr, InputModes, LocalModes};
use serde_json::json;

mod strict_fakes;
use strict_fakes::{wait_until, write_executable, FakeHerdr};

const SOON: Duration = Duration::from_secs(10);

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
        let temp = tempfile::tempdir().unwrap();
        let herdr = FakeHerdr::start(
            &temp.path().join("herdr.sock"),
            json!({"panes": [{"pane_id": "w1:p1", "tab_id": "w1:t1", "workspace_id": "w1"}]}),
        );
        // It answers every command, so a second delivery would look fine.
        write_executable(
            &temp.path().join("herdr"),
            "#!/bin/sh\necho \"$*\" >> \"$0.log\"\necho '{\"result\":{\"type\":\"ok\"}}'\n",
        );
        let (keyboard, terminal) = open_terminal();
        let path = std::env::var("PATH").unwrap_or_default();
        let mut command = Command::new(env!("CARGO_BIN_EXE_cmux-herdr"));
        command
            .args(["attach-pane", "w1:p1", "--interval", "0.1"])
            .env("PATH", format!("{}:{path}", temp.path().display()))
            .env("HOME", temp.path())
            .env("XDG_STATE_HOME", temp.path().join("state"))
            .env("HERDR_SOCKET_PATH", temp.path().join("herdr.sock"))
            .stdin(Stdio::from(terminal.try_clone().unwrap()))
            .stdout(Stdio::from(terminal.try_clone().unwrap()))
            .stderr(Stdio::from(terminal.try_clone().unwrap()));
        // SAFETY: both calls are plain system calls on the child's own descriptors.
        unsafe {
            command.pre_exec(|| {
                rustix::process::setsid()?;
                rustix::process::ioctl_tiocsctty(std::io::stdin())?;
                Ok(())
            });
        }
        let child = command.spawn().unwrap();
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
            herdr: Some(herdr),
            child,
            keyboard,
            _terminal: terminal,
            screen,
        };
        viewer.wait_for_text("watch frame");
        viewer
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

fn open_terminal() -> (File, File) {
    use rustix::pty::{grantpt, openpt, ptsname, unlockpt, OpenptFlags};
    let keyboard = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).unwrap();
    grantpt(&keyboard).unwrap();
    unlockpt(&keyboard).unwrap();
    let name = ptsname(&keyboard, Vec::new()).unwrap();
    let terminal = rustix::fs::open(
        Path::new(name.to_str().unwrap()),
        rustix::fs::OFlags::RDWR | rustix::fs::OFlags::NOCTTY,
        rustix::fs::Mode::empty(),
    )
    .unwrap();
    (File::from(keyboard), File::from(terminal))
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
    write_executable(
        &viewer.temp.path().join("herdr"),
        "#!/bin/sh\necho read > \"$0.log\"\nsleep 1\nexit 1\n",
    );
    viewer.herdr = None;
    assert!(wait_until(SOON, || !viewer.cli_calls().is_empty()));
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
    let waiting = rustix::io::ioctl_fionread(&viewer._terminal).unwrap();
    assert_eq!(waiting, 0, "bytes wait for the shell");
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

    let mut failed = Viewer::start();
    assert!(wait_until(SOON, || !failed.is_line_mode()));
    failed.herdr = None;
    write_executable(&failed.temp.path().join("herdr"), "#!/bin/sh\nexit 1\n");
    assert_eq!(failed.wait_for_exit().code(), Some(1));
    assert!(failed.is_line_mode(), "after an error");
}
