//! `cmux-herdr machines watch`: keep the opened machines current in cmux.
//!
//! Each machine has a thread of its own that reads its server, so one that is away
//! never delays the others. Only the main thread changes cmux.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::cmux_listing::{supports_groups, CmuxListing};
use crate::machine::{list_machines, Machine, MachineFailure, MachineState};
use crate::machine_commands::TOO_OLD;
use crate::machine_group::MachineGroup;
use crate::machine_record::MachineRecord;
use crate::machine_server::{MachineAnswer, MachineServer};
use crate::mirror::SystemCmuxRunner;

/// How often Herdr is asked for the list of its machines.
const LIST_PAUSE: Duration = Duration::from_secs(10);
/// So long a new link may take before the machine counts as away.
const START_LIMIT: Duration = Duration::from_secs(12);
const POLL: Duration = Duration::from_millis(100);

/// Reads one machine until it is dropped.
struct MachineReader {
    machine: Option<Machine>,
    answer: Arc<Mutex<Option<(i64, MachineAnswer)>>>,
    stop: Arc<AtomicBool>,
}

impl MachineReader {
    /// `None`: the server of this computer at `socket`.
    fn start(machine: Option<Machine>, socket: Option<&str>, interval: Duration) -> Self {
        let reader = Self {
            machine: machine.clone(),
            answer: Arc::default(),
            stop: Arc::default(),
        };
        let (answer, stop) = (Arc::clone(&reader.answer), Arc::clone(&reader.stop));
        let socket = socket.unwrap_or_default().to_string();
        thread::spawn(move || {
            let server = match &machine {
                Some(machine) => MachineServer::start(machine),
                None => Ok(MachineServer::Local(socket)),
            };
            let started = Instant::now();
            while !stop.load(Ordering::Relaxed) {
                let requested_at = crate::handoff::now_ms();
                let read = match &server {
                    Ok(server) => server.read(),
                    Err(failure) => Err(failure.clone()),
                };
                let mut answer = answer.lock().unwrap();
                // The first connection takes a moment, which is no loss.
                let is_early = read.is_err()
                    && answer.is_none()
                    && machine.is_some()
                    && started.elapsed() < START_LIMIT;
                if !is_early {
                    *answer = Some((requested_at, read));
                }
                drop(answer);
                pause(interval, &stop);
            }
        });
        reader
    }
}

impl Drop for MachineReader {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn pause(duration: Duration, stop: &AtomicBool) {
    let end = Instant::now() + duration;
    while !stop.load(Ordering::Relaxed) && Instant::now() < end {
        thread::sleep(POLL.min(end.saturating_duration_since(Instant::now())));
    }
}

/// Runs until `stop`.
pub fn watch_machines(interval: Duration, stop: &AtomicBool) -> Result<(), String> {
    let mut runner = SystemCmuxRunner;
    let mut last_problem = String::new();
    let mut report = move |problem: Option<String>| {
        let problem = problem.unwrap_or_default();
        if problem != last_problem && !problem.is_empty() {
            eprintln!("cmux-herdr: {problem}");
        }
        last_problem = problem;
    };
    loop {
        match supports_groups(&mut runner) {
            Ok(true) => break,
            Ok(false) => return Err(TOO_OLD.into()),
            Err(error) => report(Some(error.0)),
        }
        pause(interval, stop);
        if stop.load(Ordering::Relaxed) {
            return Ok(());
        }
    }
    if MachineRecord::open()?.groups.is_empty() {
        return Err("no machine is open; `cmux-herdr machines open` shows them in cmux".into());
    }
    let mut readers = HashMap::new();
    let mut states = HashMap::new();
    let mut saved: Vec<Machine> = Vec::new();
    let mut listed: Option<Instant> = None;
    while !stop.load(Ordering::Relaxed) {
        let mut problem = None;
        if listed.is_none_or(|listed| listed.elapsed() >= LIST_PAUSE) {
            match list_machines() {
                Ok(machines) => {
                    saved = machines;
                    listed = Some(Instant::now());
                }
                Err(error) => problem = Some(error),
            }
        }
        if listed.is_some() {
            let result = update_groups(&mut runner, &saved, &mut readers, &mut states, interval);
            problem = result.err().or(problem);
        }
        report(problem);
        pause(interval, stop);
    }
    Ok(())
}

/// One look at everything.
fn update_groups(
    runner: &mut SystemCmuxRunner,
    saved: &[Machine],
    readers: &mut HashMap<String, MachineReader>,
    states: &mut HashMap<String, MachineState>,
    interval: Duration,
) -> Result<(), String> {
    let mut record = MachineRecord::open()?;
    readers.retain(|key, _| record.groups.contains_key(key));
    let mut changed = Vec::new();
    let mut has_renamed = false;
    // Herdr can give a machine another address. What was typed for the old one
    // must never run on the new one: the running viewers end because their
    // machine does not exist any more, and the group follows the new address.
    let keys: Vec<String> = record.groups.keys().cloned().collect();
    for key in keys {
        let is_retargeted = {
            let group = &record.groups[&key];
            let machine = saved.iter().find(|machine| group.is_of(machine));
            match machine {
                Some(machine) if group.machine_id.is_some() => {
                    // A group of an older record has no pinned address yet.
                    group.target.is_some()
                        && group.target.as_deref() != Some(machine.target.as_str())
                }
                _ => false,
            }
        };
        if !is_retargeted {
            continue;
        }
        let mut group = record.groups.remove(&key).unwrap();
        let machine = saved
            .iter()
            .find(|machine| group.is_of(machine))
            .unwrap()
            .clone();
        let name = group.name.clone();
        match group.move_to_machine(runner, &machine) {
            Ok(()) => println!("{name}: follows the new address in Herdr"),
            Err(error) => println!("{name}: {error}"),
        }
        record.groups.insert(key, group);
        record.save()?;
    }
    for (key, group) in &mut record.groups {
        if let Some(machine) = saved.iter().find(|machine| group.is_of(machine)) {
            if group.name != machine.name {
                group.name.clone_from(&machine.name);
                has_renamed = true;
            }
            // A group of an older record pins the address it runs with now.
            if group.machine_id.is_some() && group.target.is_none() {
                group.target = Some(machine.target.clone());
                has_renamed = true;
            }
        }
        let machine = match find_machine(group, saved) {
            Ok(machine) => machine,
            Err(failure) => {
                readers.remove(key);
                changed.push((key.clone(), Err(failure)));
                continue;
            }
        };
        // Herdr can give a machine another address.
        if readers
            .get(key)
            .is_none_or(|reader| reader.machine != machine)
        {
            let reader = MachineReader::start(machine, group.socket.as_deref(), interval);
            readers.insert(key.clone(), reader);
        }
        if let Some((requested_at, answer)) = readers[key].answer.lock().unwrap().clone() {
            if requested_at > group.opened_at {
                changed.push((key.clone(), answer));
            }
        }
    }
    if has_renamed {
        // Herdr labels are CLI selectors. Renaming a cmux group would make its
        // generated header behave like a local shell when clicked.
        record.save()?;
    }
    if changed.is_empty() {
        return Ok(());
    }
    let listing = CmuxListing::read(runner).map_err(|error| error.0)?;
    let mut problem = None;
    for (key, answer) in changed {
        let mut group = record.groups[&key].clone();
        let result = group.update(runner, &listing, &answer, false, &mut |group| {
            record.groups.insert(key.clone(), group.clone());
            record.save()
        });
        if let Err(error) = result {
            problem.get_or_insert(format!("{}: {error}", group.name));
        }
        let state = match &answer {
            Ok(_) => MachineState::Online,
            Err(failure) => failure.state,
        };
        if states.insert(key, state) != Some(state) {
            match answer {
                Ok(_) => println!("{}: online", group.name),
                Err(failure) => println!("{}: {failure}", group.name),
            }
        }
    }
    problem.map_or(Ok(()), Err)
}

/// The saved machine of this group. `Ok(None)` is this computer.
fn find_machine(
    group: &MachineGroup,
    saved: &[Machine],
) -> Result<Option<Machine>, MachineFailure> {
    if group.machine_id.is_none() {
        return Ok(None);
    }
    let turned_off = |reason| Err(MachineFailure::new(MachineState::TurnedOff, reason));
    match saved.iter().find(|machine| group.is_of(machine)) {
        Some(machine) if machine.is_enabled && group.matches_machine(machine) => {
            Ok(Some(machine.clone()))
        }
        Some(machine) if machine.is_enabled => {
            turned_off("was given another address in Herdr; close and open it again to use it")
        }
        Some(_) => turned_off("turned off in Herdr"),
        None => turned_off("no longer saved in Herdr"),
    }
}
