//! The Herdr server of another machine as two sockets on this computer.
//!
//! One ssh per machine forwards them into a private directory. The path depends
//! only on the machine, so it stays the same after a reconnect and for every
//! command. The first process starts the ssh and locks the directory with it. Others
//! use its sockets. The ssh ends with the last of them, and when it breaks off, one
//! of them starts the next. Why there is no connection is in a file next to the
//! sockets, so every process can say it.

use std::fs::{self, DirBuilder, File, OpenOptions};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rustix::fs::{flock, FlockOperation};
use serde_json::json;

use crate::bridge;
use crate::guarded_ssh::{join_users, GuardedSsh};
use crate::lifecycle::{endpoint_hash, has_hidden_character};
use crate::machine::{Machine, MachineFailure, MachineState};
use crate::socket::{ErrorStage, SocketClient};

/// How long one machine may take until it counts as offline. Longer than ssh
/// needs to notice a dead link by itself.
pub const CONNECT_LIMIT: Duration = Duration::from_secs(10);
const PING_LIMIT: Duration = Duration::from_secs(2);
const FIRST_PAUSE: Duration = Duration::from_secs(1);
const LONGEST_PAUSE: Duration = Duration::from_secs(30);
const POLL: Duration = Duration::from_millis(50);
/// Somebody tries again before that, so an older reason is from another day.
const REASON_LIMIT: Duration = Duration::from_secs(45);

/// `herdr terminal attach` looks for the second one next to the first.
const API_SOCKET: &str = "herdr.sock";
const CLIENT_SOCKET: &str = "herdr-client.sock";
/// Why there is no connection now. Gone while there is one.
const FAILURE: &str = "failure";
/// macOS takes 103 bytes, Linux 107.
const LONGEST_SOCKET_PATH: usize = 103;

/// Always the same text, so nothing from Herdr's list reaches a remote shell. ssh
/// starts it without the login profile, so it looks where Herdr is installed.
const LIST_SESSIONS: &str = r#"exec /bin/sh -c 'PATH="$HOME/.local/bin:$PATH:/opt/homebrew/bin:/usr/local/bin:/home/linuxbrew/.linuxbrew/bin:$HOME/.nix-profile/bin:/run/current-system/sw/bin"; export PATH; exec herdr session list --json'"#;

/// Keeps the sockets of one machine connected until it is dropped.
pub struct MachineLink {
    socket: PathBuf,
    stop: Arc<AtomicBool>,
    keeper: Option<JoinHandle<()>>,
}

impl MachineLink {
    /// Connect, and return once the Herdr server there answers.
    pub fn open(machine: &Machine) -> Result<Self, MachineFailure> {
        let route = Route::new(machine)?;
        let hold = route.join()?;
        Ok(Self::hold(route, Some(hold)))
    }

    /// Connect in the background, also when the machine is away now.
    pub fn start(machine: &Machine) -> Result<Self, MachineFailure> {
        Ok(Self::hold(Route::new(machine)?, None))
    }

    fn hold(route: Route, hold: Option<Hold>) -> Self {
        Self {
            socket: route.directory.join(API_SOCKET),
            stop: Arc::clone(&route.stop),
            keeper: Some(thread::spawn(move || route.keep(hold))),
        }
    }

    /// Why Herdr gave no answer through this link just now.
    pub fn explain_failure(&self) -> MachineFailure {
        let directory = self.socket.parent().expect("a socket in a directory");
        let mut closed = 0;
        while closed < 3 && matches!(ask_herdr(directory), Answer::Closed) {
            closed += 1;
            thread::sleep(2 * POLL);
        }
        // Whoever has the ssh sees a moment later that it ended.
        thread::sleep(4 * POLL);
        read_failure(directory)
            .map(|(failure, _)| failure)
            .or_else(|| check_answers(closed).err())
            .unwrap_or_else(|| {
                MachineFailure::new(MachineState::Offline, "the connection does not answer")
            })
    }

    pub fn socket(&self) -> &Path {
        &self.socket
    }
}

impl Drop for MachineLink {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(keeper) = self.keeper.take() {
            let _ = keeper.join();
        }
    }
}

/// Either one keeps the ssh running.
enum Hold {
    Started(GuardedSsh),
    Joined(#[allow(dead_code)] File),
}

struct Route {
    machine: Machine,
    directory: PathBuf,
    stop: Arc<AtomicBool>,
}

impl Route {
    fn new(machine: &Machine) -> Result<Self, MachineFailure> {
        let offline = |reason| MachineFailure::new(MachineState::Offline, reason);
        if let Some(flaw) = machine.find_flaw() {
            return Err(offline(flaw));
        }
        Ok(Self {
            machine: machine.clone(),
            directory: create_directory(machine).map_err(offline)?,
            stop: Arc::new(AtomicBool::new(false)),
        })
    }

    /// Use the ssh that another process started, or else start one.
    fn join(&self) -> Result<Hold, MachineFailure> {
        let deadline = Instant::now() + CONNECT_LIMIT;
        let mut closed = 0;
        loop {
            if let Some(lock) = self.take_lock()? {
                return self.connect(lock, deadline).map(Hold::Started);
            }
            if let Ok(users) = join_users(&self.directory) {
                match ask_herdr(&self.directory) {
                    Answer::Herdr => return Ok(Hold::Joined(users)),
                    Answer::Closed => closed += 1,
                    Answer::Nothing => {}
                }
            }
            check_answers(closed)?;
            if Instant::now() >= deadline {
                return Err(MachineFailure::new(
                    MachineState::Offline,
                    "another cmux-herdr process tries to connect",
                ));
            }
            self.pause(2 * POLL);
        }
    }

    /// Start the ssh of this machine. The lock goes with it: it is free only when
    /// the old ssh and its sockets are gone.
    fn connect(&self, lock: File, deadline: Instant) -> Result<GuardedSsh, MachineFailure> {
        let result = self.try_to_connect(lock, deadline);
        match &result {
            Ok(_) => {
                let _ = fs::remove_file(self.directory.join(FAILURE));
            }
            Err(failure) => self.note_failure(failure),
        }
        result
    }

    fn note_failure(&self, failure: &MachineFailure) {
        if !self.stop.load(Ordering::Relaxed) {
            let path = self.directory.join(FAILURE);
            let _ = crate::handoff::atomic_write(&path, &json!(failure));
        }
    }

    fn try_to_connect(&self, lock: File, deadline: Instant) -> Result<GuardedSsh, MachineFailure> {
        let remote = self.find_remote_socket(deadline)?;
        let mut options = vec!["-N".to_string()];
        for option in [
            "ExitOnForwardFailure=yes",
            "StreamLocalBindUnlink=yes",
            "StreamLocalBindMask=0177",
        ] {
            options.extend(["-o".into(), option.into()]);
        }
        for name in [API_SOCKET, CLIENT_SOCKET] {
            let (local, remote) = (self.directory.join(name), remote.with_file_name(name));
            let _ = fs::remove_file(&local);
            options.extend([
                "-L".into(),
                format!("{}:{}", local.display(), remote.display()),
            ]);
        }
        let mut ssh = self.start_ssh(&options, None, Some(lock))?;
        let mut closed = 0;
        loop {
            if ssh.find_exit_code().is_some() {
                return Err(explain_ssh(&ssh.read_errors()));
            }
            // ssh opens the sockets one after the other.
            let is_open = self.directory.join(CLIENT_SOCKET).exists();
            if is_open {
                match ask_herdr(&self.directory) {
                    Answer::Herdr => return Ok(ssh),
                    Answer::Closed => closed += 1,
                    Answer::Nothing => {}
                }
                check_answers(closed)?;
            }
            if self.is_over(deadline) {
                return Err(if is_open {
                    MachineFailure::new(
                        MachineState::ServerStopped,
                        "ssh is connected, but Herdr does not answer",
                    )
                } else {
                    self.explain_silence(&mut ssh)
                });
            }
            self.pause(POLL);
        }
    }

    /// Ask the machine itself where the socket of this session is.
    fn find_remote_socket(&self, deadline: Instant) -> Result<PathBuf, MachineFailure> {
        let stopped = |reason| MachineFailure::new(MachineState::ServerStopped, reason);
        let options = ["-o".into(), "ClearAllForwardings=yes".into()];
        let mut ssh = self.start_ssh(&options, Some(LIST_SESSIONS), None)?;
        let code = loop {
            if let Some(code) = ssh.find_exit_code() {
                break code;
            }
            if self.is_over(deadline) {
                return Err(self.explain_silence(&mut ssh));
            }
            self.pause(POLL);
        };
        match code {
            0 => {}
            255 => return Err(explain_ssh(&ssh.read_errors())),
            127 => return Err(stopped("herdr was not found on that machine".into())),
            _ => {
                let errors = ssh.read_errors();
                let reason = summarize(&errors).unwrap_or("no reason given".into());
                return Err(stopped(format!(
                    "herdr session list failed there: {reason}"
                )));
            }
        }
        let list = bridge::parse_json_payload(&ssh.read_output())
            .map_err(|error| stopped(format!("herdr session list there: {error}")))?;
        let name = &self.machine.session;
        let session = list["sessions"]
            .as_array()
            .and_then(|sessions| sessions.iter().find(|session| session["name"] == **name))
            .ok_or_else(|| stopped(format!("that machine has no Herdr session {name:?}")))?;
        if session["running"] != true {
            return Err(stopped(format!(
                "the Herdr session {name:?} is not running"
            )));
        }
        session["socket_path"]
            .as_str()
            .map(PathBuf::from)
            .filter(|path| can_forward(path) && path.ends_with(API_SOCKET))
            .ok_or_else(|| stopped("ssh cannot forward the socket path of that session".into()))
    }

    fn start_ssh(
        &self,
        options: &[String],
        command: Option<&str>,
        output: Option<File>,
    ) -> Result<GuardedSsh, MachineFailure> {
        let target = &self.machine.target;
        GuardedSsh::start(&self.directory, options, target, command, output).map_err(|error| {
            MachineFailure::new(MachineState::Offline, format!("ssh did not start: {error}"))
        })
    }

    fn explain_silence(&self, ssh: &mut GuardedSsh) -> MachineFailure {
        ssh.stop();
        let failure = explain_ssh(&ssh.read_errors());
        if failure.state == MachineState::SignInNeeded {
            return failure;
        }
        let limit = CONNECT_LIMIT.as_secs();
        MachineFailure::new(failure.state, format!("no answer within {limit} seconds"))
    }

    /// Connect again after every loss, with growing pauses.
    fn keep(&self, mut hold: Option<Hold>) {
        let mut pause = FIRST_PAUSE;
        let mut waited = FIRST_PAUSE;
        let mut connected = Instant::now();
        while !self.stop.load(Ordering::Relaxed) {
            if let Some(Hold::Started(ssh)) = hold.as_mut() {
                if ssh.find_exit_code().is_none() {
                    self.pause(2 * POLL);
                    continue;
                }
                self.note_failure(&explain_ssh(&ssh.read_errors()));
                hold = None;
                if connected.elapsed() > LONGEST_PAUSE {
                    pause = FIRST_PAUSE;
                }
            } else if let Ok(lock) = self.take_lock() {
                let Some(lock) = lock else {
                    // Again each time: it may be a new ssh by now.
                    hold = join_users(&self.directory).ok().map(Hold::Joined);
                    self.pause(10 * POLL);
                    continue;
                };
                hold = None;
                // Many viewers of one machine try no more often than one of them.
                if read_failure(&self.directory).is_some_and(|(_, age)| age < waited) {
                    drop(lock);
                } else if let Ok(ssh) = self.connect(lock, Instant::now() + CONNECT_LIMIT) {
                    hold = Some(Hold::Started(ssh));
                    connected = Instant::now();
                    continue;
                }
            }
            self.pause(pause);
            waited = pause;
            pause = (2 * pause).min(LONGEST_PAUSE);
        }
    }

    /// `None` while another ssh of this machine runs.
    fn take_lock(&self) -> Result<Option<File>, MachineFailure> {
        let path = self.directory.join("lock");
        let failed = |error: std::io::Error| {
            let reason = format!("cannot lock {}: {error}", path.display());
            MachineFailure::new(MachineState::Offline, reason)
        };
        let mut options = OpenOptions::new();
        options.create(true).append(true).mode(0o600);
        let file = options.open(&path).map_err(failed)?;
        match flock(&file, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => Ok(Some(file)),
            Err(rustix::io::Errno::WOULDBLOCK) => Ok(None),
            Err(error) => Err(failed(error.into())),
        }
    }

    fn is_over(&self, deadline: Instant) -> bool {
        self.stop.load(Ordering::Relaxed) || Instant::now() >= deadline
    }

    fn pause(&self, duration: Duration) {
        let end = Instant::now() + duration;
        while !self.is_over(end) {
            thread::sleep(POLL.min(end.saturating_duration_since(Instant::now())));
        }
    }
}

enum Answer {
    Herdr,
    /// ssh took the connection, but no server is behind it.
    Closed,
    Nothing,
}

/// The last reason and how long ago it was.
fn read_failure(directory: &Path) -> Option<(MachineFailure, Duration)> {
    let path = directory.join(FAILURE);
    let age = fs::metadata(&path).ok()?.modified().ok()?.elapsed();
    let age = age.unwrap_or_default();
    let failure = serde_json::from_slice(&fs::read(&path).ok()?).ok()?;
    (age < REASON_LIMIT).then_some((failure, age))
}

fn ask_herdr(directory: &Path) -> Answer {
    let socket = directory.join(API_SOCKET);
    let mut client = SocketClient::new(socket.to_string_lossy(), PING_LIMIT);
    if client.connect().is_err() {
        return Answer::Nothing;
    }
    let start = Instant::now();
    match client.request("ping", json!({})) {
        Ok(_) => Answer::Herdr,
        // "server is shutting down"
        Err(error) if error.stage == ErrorStage::Remote => Answer::Closed,
        Err(_) if start.elapsed() < PING_LIMIT => Answer::Closed,
        Err(_) => Answer::Nothing,
    }
}

/// A connection also closes when ssh ends in that moment, so one is no proof.
fn check_answers(closed: u32) -> Result<(), MachineFailure> {
    if closed < 3 {
        return Ok(());
    }
    Err(MachineFailure::new(
        MachineState::ServerStopped,
        "ssh is connected, but no Herdr server answers",
    ))
}

fn explain_ssh(errors: &str) -> MachineFailure {
    let lower = errors.to_lowercase();
    let is_denied = lower.contains("permission denied")
        && [
            "(publickey",
            "(keyboard-interactive",
            "(password",
            "(gssapi",
            "(hostbased",
        ]
        .iter()
        .any(|method| lower.contains(method));
    let needs_person = is_denied
        || [
            "too many authentication failures",
            "host key verification failed",
            "remote host identification has changed",
            // Tailscale SSH waits until somebody opens its link.
            "to authenticate, visit",
            "policy does not permit you",
        ]
        .iter()
        .any(|reason| lower.contains(reason));
    let state = if needs_person {
        MachineState::SignInNeeded
    } else {
        MachineState::Offline
    };
    let reason = summarize(errors).unwrap_or_else(|| "ssh ended without a reason".into());
    MachineFailure::new(state, reason)
}

/// The last two lines that say something, without control characters. ssh often
/// ends with "Connection closed" after the line that says why.
fn summarize(text: &str) -> Option<String> {
    let mut lines: Vec<&str> = text.lines().map(str::trim).collect();
    lines.retain(|line| !line.is_empty() && !line.starts_with("Warning:"));
    let last = lines[lines.len().saturating_sub(2)..].join("; ");
    let is_hidden = |character: char| has_hidden_character(&character.to_string());
    (!last.is_empty()).then(|| last.replace(is_hidden, " "))
}

/// ssh splits a forward at `:` and expands `%` and `${}` in it.
fn can_forward(path: &Path) -> bool {
    let is_plain = |text: &str| {
        !has_hidden_character(text) && !text.contains([':', '%', '$', '\\', '[', ' ', '"', '\''])
    };
    path.is_absolute() && path.to_str().is_some_and(is_plain)
}

/// Where the sockets of a machine are: short, and never in the home directory.
fn choose_directory(
    runtime: Option<&str>,
    temporary: Option<&str>,
    owner: u32,
    name: &str,
) -> PathBuf {
    let shared = format!("cmux-herdr-{owner}");
    let given = |base: Option<&str>, folder: &str| {
        let base = base.filter(|base| !base.is_empty())?;
        let directory = Path::new(base).join(folder).join(name);
        let socket = directory.join(CLIENT_SOCKET);
        let is_usable = can_forward(&socket) && socket.as_os_str().len() <= LONGEST_SOCKET_PATH;
        is_usable.then_some(directory)
    };
    given(runtime, "cmux-herdr")
        .or_else(|| given(temporary, &shared))
        .unwrap_or_else(|| Path::new("/tmp").join(shared).join(name))
}

/// Nobody else may put a socket where the plugin expects its own.
fn create_directory(machine: &Machine) -> Result<PathBuf, String> {
    let identity = format!("{}\n{}\n{}", machine.id, machine.target, machine.session);
    let owner = rustix::process::getuid().as_raw();
    let variable = |name: &str| std::env::var(name).ok();
    let directory = choose_directory(
        variable("XDG_RUNTIME_DIR").as_deref(),
        variable("TMPDIR").as_deref(),
        owner,
        &endpoint_hash(&identity),
    );
    for path in [
        directory.parent().expect("a directory in a directory"),
        &directory,
    ] {
        let failed = |error| format!("cannot create {}: {error}", path.display());
        let mut builder = DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder.create(path).map_err(failed)?;
        let metadata = fs::symlink_metadata(path).map_err(failed)?;
        if !metadata.is_dir() || metadata.uid() != owner || metadata.mode() & 0o077 != 0 {
            return Err(format!(
                "{} is not a private directory of this user",
                path.display()
            ));
        }
    }
    Ok(directory)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn socket_paths_stay_short_enough_for_macos() {
        let name = endpoint_hash("machine");
        // As long as the real one of a macOS user.
        let macos = format!("/var/folders/ab/{}/T/", "x".repeat(30));
        let chosen = choose_directory(None, Some(&macos), 501, &name);
        assert!(chosen.starts_with(&macos), "{chosen:?}");
        assert!(chosen.join(CLIENT_SOCKET).as_os_str().len() <= LONGEST_SOCKET_PATH);
        let long = format!("/{}", "x".repeat(60));
        for unusable in [long.as_str(), "relative", "", "/a:b", "/a%b", "/a b"] {
            let chosen = choose_directory(Some(unusable), None, 501, &name);
            assert_eq!(chosen, Path::new("/tmp/cmux-herdr-501").join(&name));
        }
    }

    #[test]
    fn ssh_errors_say_who_has_to_act() {
        for (errors, state) in [
            (
                "a@b: Permission denied (publickey,password).",
                MachineState::SignInNeeded,
            ),
            (
                "No ED25519 host key is known for b.\r\nHost key verification failed.\r\n",
                MachineState::SignInNeeded,
            ),
            (
                "ssh: connect to host b port 22: Operation timed out",
                MachineState::Offline,
            ),
            ("Permission denied opening /tmp/file", MachineState::Offline),
            ("", MachineState::Offline),
        ] {
            assert_eq!(explain_ssh(errors).state, state, "{errors}");
        }
        assert_eq!(
            explain_ssh("Warning: old\nzero\none\n\u{1b}]0;x\u{7}two\n\n").reason,
            "one;  ]0;x two"
        );
    }
}
