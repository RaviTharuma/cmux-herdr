//! Is a cmux tab free, or does a person use it?
//!
//! After a restart cmux shows a plain shell where a viewer was. A viewer may take
//! the place of that shell only with proof that nothing runs there. Whatever
//! cannot be proven leaves the tab alone. What cmux shows as the program or the
//! terminal of a tab can be from before the restart, so the kernel is asked.

use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use rustix::fs::{Mode, OFlags};
use rustix::termios::{tcgetattr, LocalModes};
use serde_json::{json, Value};

use crate::bridge;
use crate::mirror::{parse_cmux_json, CmuxRunner, MirrorError};

/// While it starts, a shell may itself ask the terminal something.
const START_SECONDS: i64 = 10;

/// The longest one look at the shells of a computer may take. One question to
/// cmux is one call, so on a loaded host not every shell is asked; what stays
/// unproven is unknown, and the next turn asks again.
const SCAN_BUDGET: Duration = Duration::from_secs(4);

/// How the prompts of common shells end.
const PROMPT_ENDS: [char; 8] = ['$', '%', '#', '>', '❯', '➜', 'λ', '»'];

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
    /// When it started, in seconds.
    started: i64,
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

    /// False when nothing was typed since this shell started. True proves nothing:
    /// macOS also notes a new window size as reading.
    fn has_read_keys(&self) -> bool {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(Path::new("/dev").join(&self.terminal)).map_or(true, |terminal| {
            terminal.atime() > self.started + START_SECONDS
        })
    }

    fn is_at(&self, terminal: &str) -> bool {
        terminal.trim_start_matches("/dev/") == self.terminal
    }
}

/// Why a viewer may not have a tab.
pub struct Refusal {
    pub reason: String,
    /// A program runs there. It may end soon, or it is what a person does now.
    pub is_program: bool,
    /// An error of cmux or of `ps` said nothing about the tab: a later look may
    /// find it free.
    pub is_unsure: bool,
}

impl Refusal {
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            is_program: false,
            is_unsure: false,
        }
    }

    /// Nothing is known about the tab, only that the look failed.
    pub fn unsure(reason: impl Into<String>) -> Self {
        Self {
            is_unsure: true,
            ..Self::new(reason)
        }
    }
}

/// Looks for idle shells. It remembers which tab each shell belongs to.
#[derive(Default)]
pub struct ShellFinder {
    tabs: HashMap<i64, Option<String>>,
}

impl ShellFinder {
    /// `Ok`: no process runs in this cmux tab, or only a shell that waits at its
    /// prompt. `keeps_typed`: not with an unfinished command at that prompt.
    pub fn check_is_free<R: CmuxRunner>(
        &mut self,
        runner: &mut R,
        surface: &str,
        keeps_typed: bool,
    ) -> Result<(), Refusal> {
        let unknown = |error: MirrorError| {
            Refusal::unsure(format!("cmux does not say what runs there ({error})"))
        };
        let listing = call_cmux(runner, "debug.terminals", json!({})).map_err(unknown)?;
        let rows: Vec<&Value> = listing["terminals"]
            .as_array()
            .into_iter()
            .flatten()
            .collect();
        let row = rows
            .iter()
            .find(|row| is_same(&row["surface_id"], surface))
            .ok_or_else(|| Refusal::unsure("cmux does not list its terminal"))?;
        if row["runtime_surface_ready"] == json!(false) {
            return Ok(());
        }
        let processes = list_processes().map_err(Refusal::unsure)?;
        let mut shells: Vec<&Process> = processes
            .iter()
            .filter(|process| waits_at_prompt(process, &processes))
            .collect();
        // Often right, but it can be from before the restart: only a first guess.
        let terminal = row["tty"].as_str().unwrap_or_default();
        // Only a shell at the live terminal of this tab can ever resolve to it —
        // cmux compares kernel terminals — but after a restart the tty that cmux
        // lists can be the one from before it, so every shell at a prompt is a
        // candidate. Asking cmux about one shell is one call, and on a computer
        // full of foreign shells one call per shell runs a `restore` out of
        // time. The likely few come first: this terminal, then the terminals of
        // the other tabs, then the rest with the youngest first — a shell that
        // cmux started in a restored tab is young. What the budget leaves
        // unasked only delays the answer: the next turn asks again.
        let known_terminals: Vec<&str> =
            rows.iter().filter_map(|row| row["tty"].as_str()).collect();
        let rank = |shell: &Process| {
            if shell.is_at(terminal) {
                (0, 0)
            } else if known_terminals.iter().any(|known| shell.is_at(known)) {
                (1, -shell.started)
            } else {
                (2, -shell.started)
            }
        };
        shells.sort_by_key(|shell| rank(shell));
        let budget = std::time::Instant::now() + SCAN_BUDGET;
        let mut has_run_out = false;
        for shell in shells {
            // The budget is for the crowd of foreign shells. A shell on this
            // terminal or on a tty of another tab is always asked, however full
            // the computer is: it is the few that cmux can know, and only they
            // can resolve to this tab while its own tty is up to date.
            if rank(shell).0 == 2 && std::time::Instant::now() >= budget {
                has_run_out = true;
                break;
            }
            let owner = self.find_tab(runner, shell.pid).map_err(unknown)?;
            if owner.is_some_and(|owner| owner.eq_ignore_ascii_case(surface)) {
                if keeps_typed && shell.has_read_keys() {
                    // With "lines" it is the end of the text, also after scrolling up.
                    let params = json!({"surface_id": surface, "lines": 500});
                    let screen = call_cmux(runner, "surface.read_text", params).map_err(unknown)?;
                    let user = std::env::var("USER").unwrap_or_default();
                    if !ends_with_empty_prompt(screen["text"].as_str().unwrap_or_default(), &user) {
                        return Err(Refusal::new(
                            "something typed may wait there for Enter; `cmux-herdr restore` drops it and brings the viewer back",
                        ));
                    }
                }
                return Ok(());
            }
        }
        // Nothing proved the tab free, so no viewer takes it. A shell that only
        // the budget hid sits on a terminal cmux does not list — the tty cmux
        // shows is fresh within a turn after a restart — so the next turn that
        // reads the fresh tty asks it first. That says nothing about the tab:
        // an asked look that ran out of time is tried again, it does not count
        // as a program that runs there.
        if has_run_out {
            return Err(Refusal::unsure(
                "the look at the shells of this computer ran out of time",
            ));
        }
        Err(Refusal {
            is_program: true,
            ..Refusal::new("something else than an idle shell runs there")
        })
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

pub(crate) fn call_cmux<R: CmuxRunner>(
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
    // Before `ps`, so that no waiting makes a shell look younger than it is.
    let now = crate::handoff::now_ms() / 1000;
    let columns = "pid=,ppid=,pgid=,tpgid=,tty=,etime=,args=";
    let output = bridge::run_cmd(&["ps", "-axo", columns], Duration::from_secs(10), None)
        .map_err(|error| format!("ps failed: {error}"))?;
    if output.returncode != 0 {
        return Err(format!("ps failed: {}", output.stderr.trim()));
    }
    let lines = output.stdout.lines();
    Ok(lines.filter_map(|line| parse_process(line, now)).collect())
}

fn parse_process(line: &str, now: i64) -> Option<Process> {
    let mut words = line.split_whitespace();
    let mut number = || words.next()?.parse().ok();
    let (pid, parent, group, foreground) = (number()?, number()?, number()?, number()?);
    Some(Process {
        pid,
        parent,
        group,
        foreground,
        terminal: words.next()?.to_string(),
        started: now - parse_age(words.next()?)?,
        argv: words.map(str::to_string).collect(),
    })
}

/// Seconds in `[[days-]hours:]minutes:seconds`.
fn parse_age(text: &str) -> Option<i64> {
    let (days, clock) = text.split_once('-').unwrap_or(("0", text));
    let seconds = clock
        .split(':')
        .try_fold(0, |sum, part| Some(sum * 60 + part.parse::<i64>().ok()?));
    Some(days.parse::<i64>().ok()? * 86_400 + seconds?)
}

/// True when the last line is a whole prompt with nothing behind it. A shell that waits
/// for the rest of a quote, a loop or a heredoc shows a sign too, and typed text can end
/// with one, so only the usual shapes of a prompt count.
fn ends_with_empty_prompt(screen: &str, user: &str) -> bool {
    let line = screen.trim_end().lines().last().unwrap_or_default();
    let Some(before) = line.strip_suffix(PROMPT_ENDS) else {
        return false;
    };
    let words: Vec<&str> = before
        .split_whitespace()
        // The name of a Python environment can stand in front.
        .skip_while(|word| word.starts_with('('))
        .collect();
    // The end of the line is the one sign of a prompt. Another one anywhere in
    // front of it is typed text — also when a custom prompt has no trailing space
    // and what was typed starts right behind the sign instead of after a bare one.
    if before.chars().any(|char| PROMPT_ENDS.contains(&char)) {
        return false;
    }
    let names_shell = |word: &str| {
        let mut versions = SHELLS.iter().filter_map(|shell| word.strip_prefix(shell));
        versions.any(|version| version.starts_with('-'))
    };
    match words[..] {
        // Most shells continue an open command with a bare `>`.
        [] => !line.ends_with('>'),
        [word] if names_shell(word) => true,
        // `user@host`, or `host:directory user` of bash on macOS.
        [first, ..] => {
            first
                .trim_start_matches('[')
                .starts_with(&format!("{user}@"))
                || first.contains(':') && words.last() == Some(&user)
        }
    }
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
