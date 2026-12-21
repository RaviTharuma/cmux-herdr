//! An `ssh` that ends together with the processes that use it.

use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

/// macOS cannot end a child with its parent, and a killed parent cleans up
/// nothing. So a shell waits for the end of its input, which is the end of this
/// process. A shared ssh also waits until every other process has closed the pipe
/// `users`. Then the shell stops ssh and removes its files. Its output stays open
/// until that is done: there the caller passes a file with a lock.
const GUARD: &str = r#"
directory=$1
is_shared=$2
shift 2
if [ "$is_shared" = true ]; then
  rm -f "$directory/users"
  mkfifo -m 600 "$directory/users" || exit 1
  # Open for both first: for reading alone it would wait for a writer.
  exec 4<>"$directory/users" 5<"$directory/users" 4>&-
else
  exec 5</dev/null
fi
exec 3<&0
"$@" </dev/null 3<&- 5<&- &
ssh=$!
# From here on nobody may read what the shell itself says.
exec 2>/dev/null
{
  trap 'timer=$!; if [ -n "$timer" ] && [ "$timer" != "$ssh" ]; then kill "$timer"; wait "$timer"; fi; exit 0' TERM
  read -r _ <&3
  read -r _ <&5
  kill "$ssh" || exit 0
  sleep 2 &
  timer=$!
  wait "$timer"
  kill -9 "$ssh"
} >/dev/null &
guard=$!
exec 3<&- 5<&-
wait "$ssh"
status=$?
kill "$guard"
wait "$guard"
if [ "$is_shared" = true ]; then
  rm -f "$directory/users" "$directory/herdr.sock" "$directory/herdr-client.sock"
fi
exit "$status"
"#;

/// Never ask anything, use no shared connection of the user, and end within 6 to
/// 8 seconds after the other side went silent.
const OPTIONS: [&str; 11] = [
    "BatchMode=yes",
    "StrictHostKeyChecking=yes",
    "ConnectTimeout=8",
    "ConnectionAttempts=1",
    "ServerAliveInterval=2",
    "ServerAliveCountMax=3",
    "ControlMaster=no",
    "ControlPath=none",
    "RemoteCommand=none",
    "PermitLocalCommand=no",
    "ForkAfterAuthentication=no",
];

/// How long to wait for a stopped ssh. One that others still use goes later.
const STOP_LIMIT: Duration = Duration::from_millis(250);
/// More than any answer; the rest of a chatty machine is thrown away.
const TEXT_LIMIT: u64 = 1024 * 1024;

pub struct GuardedSsh {
    guard: Child,
    /// Closing it stops ssh.
    lifeline: Option<ChildStdin>,
    output: Option<Receiver<String>>,
    errors: Receiver<String>,
}

impl GuardedSsh {
    /// Start `ssh <options> -- <target> <command>`. With a `lock` other processes
    /// can share it through `directory`, and the lock is held until it is gone.
    pub fn start(
        directory: &Path,
        options: &[String],
        target: &str,
        command: Option<&str>,
        lock: Option<File>,
    ) -> io::Result<Self> {
        let is_shared = lock.is_some().to_string();
        let mut shell = Command::new("/bin/sh");
        shell.args(["-c", GUARD, "cmux-herdr-ssh"]).arg(directory);
        shell.args([&is_shared, "ssh", "-T", "-a", "-x"]);
        for option in OPTIONS {
            shell.args(["-o", option]);
        }
        // Nothing after `--` is an option.
        shell.args(options).args(["--", target]).args(command);
        let mut guard = shell
            .stdin(Stdio::piped())
            .stdout(lock.map_or_else(Stdio::piped, Stdio::from))
            .stderr(Stdio::piped())
            // Ctrl-C in the terminal is for this process.
            .process_group(0)
            .spawn()?;
        Ok(Self {
            lifeline: guard.stdin.take(),
            output: guard.stdout.take().map(collect),
            errors: collect(guard.stderr.take().expect("piped stderr")),
            guard,
        })
    }

    /// The exit code, once ssh has ended.
    pub fn find_exit_code(&mut self) -> Option<i32> {
        let status = self.guard.try_wait().ok()??;
        Some(status.code().unwrap_or(-1))
    }

    /// What ssh wrote, after it ended.
    pub fn read_output(&self) -> String {
        self.output.as_ref().map(receive).unwrap_or_default()
    }

    /// What ssh complained about, after it ended.
    pub fn read_errors(&self) -> String {
        receive(&self.errors)
    }

    pub fn stop(&mut self) {
        drop(self.lifeline.take());
        let deadline = Instant::now() + STOP_LIMIT;
        while self.find_exit_code().is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for GuardedSsh {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Use the ssh that another process started. It stays until the file is closed.
pub fn join_users(directory: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true);
    // Without this it would wait for a shell that is gone.
    options.custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32);
    options.open(directory.join("users"))
}

fn collect(mut stream: impl Read + Send + 'static) -> Receiver<String> {
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let mut text = Vec::new();
        let _ = stream.by_ref().take(TEXT_LIMIT).read_to_end(&mut text);
        let _ = sender.send(String::from_utf8_lossy(&text).into_owned());
        let _ = io::copy(&mut stream, &mut io::sink());
    });
    receiver
}

/// A program that ssh started may keep the stream open, so do not wait for it.
fn receive(text: &Receiver<String>) -> String {
    text.recv_timeout(Duration::from_secs(1))
        .unwrap_or_default()
}
