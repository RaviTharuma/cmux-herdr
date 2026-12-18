//! `cmux-herdr machines open|close|go`.

use std::path::Path;

use serde_json::json;

use crate::cmux_listing::{supports_groups, CmuxListing};
use crate::machine::{find_machine, list_machines, Machine};
use crate::machine_group::{MachineGroup, MachineWorkspace};
use crate::machine_list::THIS_COMPUTER;
use crate::machine_record::MachineRecord;
use crate::machine_server::{MachineAnswer, MachineServer};
use crate::mirror::SystemCmuxRunner;
use crate::plain_shell::call_cmux;
use crate::viewers::is_not_found;

pub const TOO_OLD: &str =
    "machines as workspace groups need cmux 0.64.23 or newer. Nothing was changed.";
const NAME_OR_ALL: &str = "name a machine, or pass --all; `cmux-herdr machines` lists them";

/// Show machines in cmux. `Ok(false)`: at least one of them did not answer.
pub fn open_machines(names: &[String], is_all: bool) -> Result<bool, String> {
    let mut runner = SystemCmuxRunner;
    if !supports_groups(&mut runner).map_err(|error| error.0)? {
        return Err(TOO_OLD.into());
    }
    let chosen = choose_machines(names, is_all)?;
    let answers = read_machines(&chosen);
    let mut is_complete = true;
    for (machine, answer) in chosen.iter().zip(answers) {
        // Again for each one: the one before it changed cmux.
        let mut record = MachineRecord::open()?;
        let listing = CmuxListing::read(&mut runner).map_err(|error| error.0)?;
        let mut group = match machine {
            Some(machine) => MachineGroup::of_machine(machine),
            None => MachineGroup::of_this_computer(THIS_COMPUTER, find_local_socket()?),
        };
        let key = group.key();
        if let Some(known) = record.groups.remove(&key) {
            let name = std::mem::replace(&mut group, known).name;
            group.name = name;
        }
        group.opened_at = crate::handoff::now_ms();
        let result = group.update(&mut runner, &listing, &answer, true, &mut |group| {
            record.groups.insert(key.clone(), group.clone());
            record.save()
        });
        if let Err(error) = result {
            eprintln!("cmux-herdr: {}: {error}", group.name);
            is_complete = false;
        }
        match &answer {
            Ok(_) => println!("{}: online", group.name),
            Err(failure) => {
                println!("{}: {failure}", group.name);
                is_complete = false;
            }
        }
        for row in group.workspaces.values() {
            println!("  {}", row.title);
        }
    }
    Ok(is_complete)
}

/// `None` is this computer. Every name is certain before anything is created.
fn choose_machines(names: &[String], is_all: bool) -> Result<Vec<Option<Machine>>, String> {
    if is_all {
        let saved = list_machines()?.into_iter();
        let others = saved.filter(|machine| machine.is_enabled && machine.find_flaw().is_none());
        let has_server = find_local_socket().is_ok_and(|socket| Path::new(&socket).exists());
        let this_computer = has_server.then_some(None);
        return Ok(this_computer.into_iter().chain(others.map(Some)).collect());
    }
    if names.is_empty() {
        return Err(NAME_OR_ALL.into());
    }
    let choose = |name: &String| match name.as_str() {
        THIS_COMPUTER => Ok(None),
        name => find_machine(name).map(Some),
    };
    names.iter().map(choose).collect()
}

fn find_local_socket() -> Result<String, String> {
    crate::live::resolve_socket_path().ok_or("HERDR_SOCKET_PATH is not an absolute path".into())
}

/// Ask all of them at the same time.
fn read_machines(chosen: &[Option<Machine>]) -> Vec<MachineAnswer> {
    let read = |machine: &Option<Machine>| match machine {
        Some(machine) => MachineServer::open(machine)?.read(),
        None => MachineServer::Local(find_local_socket().unwrap_or_default()).read(),
    };
    std::thread::scope(|scope| {
        let spawn = |machine| scope.spawn(move || read(machine));
        let readers: Vec<_> = chosen.iter().map(spawn).collect();
        let join = |reader: std::thread::ScopedJoinHandle<'_, _>| reader.join().unwrap();
        readers.into_iter().map(join).collect()
    })
}

/// Remove machines from cmux. Works without the machine.
pub fn close_machines(names: &[String], is_all: bool) -> Result<(), String> {
    let mut record = MachineRecord::open()?;
    let keys: Vec<String> = if is_all {
        record.groups.keys().cloned().collect()
    } else if names.is_empty() {
        return Err(NAME_OR_ALL.into());
    } else {
        let find = |name: &String| find_open_machine(&record, name);
        names.iter().map(find).collect::<Result<_, _>>()?
    };
    for key in keys {
        let Some(mut group) = record.groups.remove(&key) else {
            continue;
        };
        let notes = group
            .close(&mut SystemCmuxRunner, &mut |group| {
                record.groups.insert(key.clone(), group.clone());
                record.save()
            })
            .map_err(|error| format!("{}: {error}", group.name))?;
        record.groups.remove(&key);
        record.save()?;
        println!("{}: closed", group.name);
        for note in notes {
            println!("  {note}");
        }
    }
    Ok(())
}

fn find_open_machine(record: &MachineRecord, name: &str) -> Result<String, String> {
    if record.groups.contains_key(name) {
        return Ok(name.into());
    }
    let mut groups = record.groups.iter();
    let is_named = |group: &MachineGroup| {
        group.name == name || group.machine_id.as_deref().is_some_and(|id| id == name)
    };
    let matched = groups.by_ref().filter(|(_, group)| is_named(group));
    let keys: Vec<&String> = matched.map(|(key, _)| key).collect();
    match keys[..] {
        [] => Err(format!(
            "machine {name:?} is not open; `cmux-herdr machines open` shows it in cmux"
        )),
        [key] => Ok(key.clone()),
        _ => {
            let ids: Vec<_> = keys.iter().map(|key| key.as_str()).collect();
            Err(format!(
                "machine {name:?} is ambiguous; use its id: {}",
                ids.join(", ")
            ))
        }
    }
}

/// Show one workspace of one machine.
pub fn go_to_workspace(machine: &str, workspace: &str) -> Result<(), String> {
    let mut runner = SystemCmuxRunner;
    let record = MachineRecord::open()?;
    let group = &record.groups[&find_open_machine(&record, machine)?];
    // The record keeps the title Herdr gave; a rename a person made in cmux is
    // what they see and type. Read what cmux shows now before matching.
    let listing = CmuxListing::read(&mut runner).map_err(|error| error.0)?;
    let row = find_workspace(group, &listing, workspace)?;
    let params = json!({"workspace_id": row.workspace_id});
    match call_cmux(&mut runner, "workspace.select", params) {
        Err(error) if is_not_found(&error) => Err(format!(
            "workspace {workspace:?} was closed in cmux; `cmux-herdr machines open` brings it back"
        )),
        Err(error) => Err(error.0),
        Ok(_) => Ok(()),
    }
}

/// By the id in Herdr, the recorded title, or the title cmux shows now. Never a guess.
fn find_workspace<'a>(
    group: &'a MachineGroup,
    listing: &CmuxListing,
    wanted: &str,
) -> Result<&'a MachineWorkspace, String> {
    if let Some(row) = group.workspaces.get(wanted) {
        return Ok(row);
    }
    let visible_title = |row: &MachineWorkspace| {
        listing
            .workspaces
            .get(&row.workspace_id)
            .map(|workspace| workspace.title.as_str())
    };
    let rows = group.workspaces.iter();
    let matched: Vec<_> = rows
        .filter(|(_, row)| row.title == wanted || visible_title(row) == Some(wanted))
        .collect();
    match matched[..] {
        [] => Err(format!("{} has no workspace {wanted:?}", group.name)),
        [(_, row)] => Ok(row),
        _ => {
            let ids: Vec<_> = matched.iter().map(|(id, _)| id.as_str()).collect();
            let ids = ids.join(", ");
            Err(format!(
                "workspace {wanted:?} is ambiguous; use its id: {ids}"
            ))
        }
    }
}
