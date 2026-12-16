//! Is a cmux tab free, or does a person use it?
//!
//! After a restart cmux shows a plain shell where a viewer was. A viewer may take
//! the place of that shell only with proof that nothing runs there. Whatever
//! cannot be proven counts as used. What cmux shows as the program or the
//! terminal of a tab can be from before the restart, so the kernel is asked.

use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use rustix::fs::{Mode, OFlags};
use rustix::termios::{tcgetattr, LocalModes};
use serde_json::{json, Value};

use crate::bridge;
use crate::mirror::{parse_cmux_json, CmuxRunner, MirrorError};

/// Shells with a line editor. `dash` has none, so its prompt looks like a program.
const SHELLS: [&str; 8] = ["sh", "bash", "zsh", "fish", "ksh", "tcsh", "csh", "nu"];

#[derive(Debug, Clone)]
struct Process {
    pid: i64,
    parent: i64,
    group: i64,
    /// The process group that has the terminal.
    foreground: i64,
    terminal: String,
    argv: Vec<String>,
}

impl Process {
    fn name(&self) -> &str {
        let program = self.argv.first().map_or("", String::as_str);
        let program = program.rsplit('/').next().unwrap_or_default();
        program.trim_start_matches('-')
    }

    /// An interactive shell, not one that runs a script or a command.
    fn is_shell(&self) -> bool {
        SHELLS.contains(&self.name()) && self.argv.iter().skip(1).all(|arg| arg.starts_with('-'))
    }

    fn is_at(&self, terminal: &str) -> bool {
        terminal.trim_start_matches("/dev/") == self.terminal
    }
}

/// Looks for idle shells. It remembers which tab each shell belongs to.
#[derive(Default)]
pub struct ShellFinder {
    tabs: HashMap<i64, Option<String>>,
}

impl ShellFinder {
    /// `Ok`: no process runs in this cmux tab, or only a shell that waits at its
    /// prompt. `Err` says why the tab counts as used.
    pub fn check_is_free<R: CmuxRunner>(
        &mut self,
        runner: &mut R,
        surface: &str,
    ) -> Result<(), String> {
        let unknown = |error: MirrorError| format!("cmux does not say what runs there ({error})");
        let listing = call_cmux(runner, "debug.terminals", json!({})).map_err(unknown)?;
        let mut rows = listing["terminals"].as_array().into_iter().flatten();
        let row = rows
            .find(|row| is_same(&row["surface_id"], surface))
            .ok_or("cmux does not list its terminal")?;
        if row["runtime_surface_ready"] == json!(false) {
            return Ok(());
        }
        let processes = list_processes()?;
        let mut shells: Vec<&Process> = processes
            .iter()
            .filter(|process| waits_at_prompt(process, &processes))
            .collect();
        // Often right, but it can be from before the restart: only a first guess.
        let terminal = row["tty"].as_str().unwrap_or_default();
        shells.sort_by_key(|shell| !shell.is_at(terminal));
        for shell in shells {
            let owner = self.find_tab(runner, shell.pid).map_err(unknown)?;
            if owner.is_some_and(|owner| owner.eq_ignore_ascii_case(surface)) {
                return Ok(());
            }
        }
        Err("something else than an idle shell runs there".into())
    }

    /// The cmux tab whose live terminal this process has.
    fn find_tab<R: CmuxRunner>(
        &mut self,
        runner: &mut R,
        pid: i64,
    ) -> Result<Option<String>, MirrorError> {
        if let Some(known) = self.tabs.get(&pid) {
            return Ok(known.clone());
        }
        let params = json!({"pid": pid, "pid_resolution": "controlling_tty"});
        let owner = match call_cmux(runner, "agent.resolve_delivery_target", params) {
            Ok(target) => target["surface_id"].as_str().map(str::to_string),
            Err(error)
                if error.0.contains("not_found") && !error.0.contains("method_not_found") =>
            {
                None
            }
            Err(error) => return Err(error),
        };
        self.tabs.insert(pid, owner.clone());
        Ok(owner)
    }
}

fn is_same(id: &Value, surface: &str) -> bool {
    id.as_str()
        .is_some_and(|id| id.eq_ignore_ascii_case(surface))
}

fn call_cmux<R: CmuxRunner>(
    runner: &mut R,
    method: &str,
    params: Value,
) -> Result<Value, MirrorError> {
    let output = runner.run(&["rpc".into(), method.into(), params.to_string()], None)?;
    if output.returncode != 0 {
        let detail = [output.stderr.trim(), output.stdout.trim()].join(" ");
        return Err(MirrorError(detail.trim().to_string()));
    }
    parse_cmux_json(&output.stdout)
        .ok()
        .flatten()
        .ok_or_else(|| MirrorError(format!("{method} gave no JSON")))
}

fn list_processes() -> Result<Vec<Process>, String> {
    let columns = "pid=,ppid=,pgid=,tpgid=,tty=,args=";
    let output = bridge::run_cmd(&["ps", "-axo", columns], Duration::from_secs(10), None)
        .map_err(|error| format!("ps failed: {error}"))?;
    if output.returncode != 0 {
        return Err(format!("ps failed: {}", output.stderr.trim()));
    }
    Ok(output.stdout.lines().filter_map(parse_process).collect())
}

fn parse_process(line: &str) -> Option<Process> {
    let mut words = line.split_whitespace();
    let mut number = || words.next()?.parse().ok();
    let (pid, parent, group, foreground) = (number()?, number()?, number()?, number()?);
    Some(Process {
        pid,
        parent,
        group,
        foreground,
        terminal: words.next()?.to_string(),
        argv: words.map(str::to_string).collect(),
    })
}

fn waits_at_prompt(shell: &Process, processes: &[Process]) -> bool {
    let has_child = |pid: i64| processes.iter().any(|process| process.parent == pid);
    let is_gitstatus = |process: &Process| process.name().starts_with("gitstatusd");
    // Besides the shell: the `login` that started it, and the git helper of a
    // common zsh prompt, which belongs to nobody.
    let belongs_here = |process: &Process| {
        process.pid == shell.pid
            || process.pid == shell.parent
            || is_gitstatus(process)
            || process.is_shell()
                && processes
                    .iter()
                    .any(|child| child.parent == process.pid && is_gitstatus(child))
    };
    shell.is_shell()
        && shell.pid == shell.group
        && shell.pid == shell.foreground
        && !has_child(shell.pid)
        && processes
            .iter()
            .filter(|process| process.terminal == shell.terminal)
            .all(belongs_here)
        && is_line_edited(&shell.terminal)
}

/// A shell takes the terminal out of line mode while it waits at its prompt, and
/// puts it back before anything runs, also one of its own loops.
fn is_line_edited(terminal: &str) -> bool {
    let path = Path::new("/dev").join(terminal);
    let flags = OFlags::RDONLY | OFlags::NOCTTY | OFlags::NONBLOCK | OFlags::CLOEXEC;
    rustix::fs::open(path, flags, Mode::empty())
        .and_then(tcgetattr)
        .is_ok_and(|modes| !modes.local_modes.contains(LocalModes::ICANON))
}
