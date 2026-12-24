//! Fakes that refuse what the real tools refuse.
//!
//! [`FakeHerdr`] follows Herdr 0.9.5: it checks every request against the
//! official request schema (`tests/herdr_0_9_5_requests.json`), answers one
//! request per connection and sends global events with underscore names. It is
//! stricter than Herdr on one point: Herdr ignores an unknown field, the fake
//! rejects it, because an ignored field is how a wrong parameter stays hidden.
//! [`install_fake_cmux`] writes a stateful cmux 0.65.2 (`tests/fake_cmux.py`).
#![allow(dead_code)]

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt as _;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

const REQUESTS: &str = include_str!("../herdr_0_9_5_requests.json");

struct Subscriber {
    stream: UnixStream,
    kinds: HashSet<String>,
    /// Panes with a scoped `pane.agent_status_changed` subscription.
    status_panes: HashSet<String>,
}

struct HerdrState {
    snapshot: Value,
    requests: Vec<Value>,
    subscribers: Vec<Subscriber>,
    subscription_error: Option<(String, String)>,
    /// A pane that closed after `pane.list` and before `events.subscribe`.
    forgotten_pane: Option<String>,
    reply_delay: Duration,
    /// Methods with a delay of their own.
    slow_replies: HashMap<String, Duration>,
    /// Herdr 0.8.x answers an unreadable request with an empty id.
    empty_error_ids: bool,
    /// What `pane.read` returns.
    pane_text: String,
    /// Methods that Herdr carries out without an answer.
    lost_replies: HashSet<String>,
    /// Methods that never reach Herdr: the connection drops before it can act.
    dropped: HashSet<String>,
    /// Requests that arrived while their method was dropped, for test counting.
    dropped_requests: Vec<Value>,
    /// Methods that Herdr refuses, with code and message.
    refusals: HashMap<String, (String, String)>,
}

/// A Unix socket that behaves like the Herdr 0.9.5 API.
pub struct FakeHerdr {
    state: Arc<Mutex<HerdrState>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl FakeHerdr {
    /// Start at `path`, also when a killed server left its socket file there.
    pub fn start(path: &Path, snapshot: Value) -> Self {
        let listener = listen(path);
        let state = Arc::new(Mutex::new(HerdrState {
            snapshot,
            requests: Vec::new(),
            subscribers: Vec::new(),
            subscription_error: None,
            forgotten_pane: None,
            reply_delay: Duration::ZERO,
            slow_replies: HashMap::new(),
            empty_error_ids: false,
            pane_text: "watch frame".into(),
            lost_replies: HashSet::new(),
            dropped: HashSet::new(),
            dropped_requests: Vec::new(),
            refusals: HashMap::new(),
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let (state, stop) = (Arc::clone(&state), Arc::clone(&stop));
            thread::spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let state = Arc::clone(&state);
                            thread::spawn(move || answer_one_request(stream, &state));
                        }
                        Err(_) => thread::sleep(Duration::from_millis(5)),
                    }
                }
            })
        };
        Self {
            state,
            stop,
            thread: Some(thread),
        }
    }

    /// End like a killed Herdr: every stream ends and the socket file stays.
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        self.disconnect();
    }

    fn state(&self) -> MutexGuard<'_, HerdrState> {
        self.state.lock().unwrap()
    }

    pub fn set_snapshot(&self, snapshot: Value) {
        self.state().snapshot = snapshot;
    }

    pub fn reject_subscriptions(&self, error: Option<(&str, &str)>) {
        self.state().subscription_error = error.map(|(code, text)| (code.into(), text.into()));
    }

    pub fn forget_pane_in_subscriptions(&self, pane_id: &str) {
        self.state().forgotten_pane = Some(pane_id.to_string());
    }

    pub fn delay_replies(&self, delay: Duration) {
        self.state().reply_delay = delay;
    }

    pub fn delay_reply(&self, method: &str, delay: Duration) {
        self.state().slow_replies.insert(method.to_string(), delay);
    }

    pub fn use_empty_error_ids(&self) {
        self.state().empty_error_ids = true;
    }

    pub fn set_pane_text(&self, text: &str) {
        self.state().pane_text = text.to_string();
    }

    /// Carry `method` out, but close the connection instead of the answer.
    pub fn lose_replies(&self, method: &str) {
        self.state().lost_replies.insert(method.to_string());
    }

    /// Close the connection before `method` reaches Herdr: it never runs.
    pub fn drop_requests(&self, method: &str) {
        self.state().dropped.insert(method.to_string());
    }

    /// Let `method` reach Herdr again after `drop_requests`.
    pub fn pass_requests(&self, method: &str) {
        self.state().dropped.remove(method);
    }

    pub fn refuse(&self, method: &str, code: &str, message: &str) {
        let error = (code.to_string(), message.to_string());
        self.state().refusals.insert(method.to_string(), error);
    }

    /// Answer `method` again after `refuse`.
    pub fn accept(&self, method: &str) {
        self.state().refusals.remove(method);
    }

    /// Every request, in order, as its method name.
    pub fn methods(&self) -> Vec<String> {
        let state = self.state();
        let names = state
            .requests
            .iter()
            .map(|request| text(&request["method"]));
        names.collect()
    }

    /// Params of every request for `method`, rejected ones included.
    pub fn requests(&self, method: &str) -> Vec<Value> {
        self.state()
            .requests
            .iter()
            .filter(|request| request["method"] == method)
            .map(|request| request["params"].clone())
            .collect()
    }

    /// Requests that arrived but never reached Herdr, newest last.
    pub fn dropped_requests(&self, method: &str) -> Vec<Value> {
        self.state()
            .dropped_requests
            .iter()
            .filter(|request| request["method"] == method)
            .map(|request| request["params"].clone())
            .collect()
    }

    /// Open event streams that the plugin still reads.
    pub fn subscriber_count(&self) -> usize {
        self.state().subscribers.len()
    }

    /// Panes that the newest stream watches for an agent status.
    pub fn status_panes(&self) -> HashSet<String> {
        self.state()
            .subscribers
            .last()
            .map(|subscriber| subscriber.status_panes.clone())
            .unwrap_or_default()
    }

    /// What a person does who drags a divider: the ratio changes and an event follows.
    pub fn drag(&self, tab_id: &str, path: &[bool], ratio: f64) {
        let layout = set_ratio(&mut self.state().snapshot, tab_id, path, ratio).unwrap();
        self.publish("layout.updated", json!({ "layout": layout }));
    }

    /// The ratio of this split, as a reader of the snapshot sees it.
    pub fn ratio(&self, tab_id: &str, path: &[bool]) -> f64 {
        let mut state = self.state();
        let split = find_split(&mut state.snapshot, tab_id, path).unwrap();
        split["ratio"].as_f64().unwrap()
    }

    /// Current tab ids in order.
    pub fn tab_order(&self) -> Vec<String> {
        self.state().snapshot["tabs"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|tab| tab["tab_id"].as_str().map(str::to_string))
            .collect()
    }

    /// Current pane ids in snapshot order.
    pub fn pane_ids(&self) -> Vec<String> {
        self.state().snapshot["panes"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|pane| pane["pane_id"].as_str().map(str::to_string))
            .collect()
    }

    /// Move a tab on the Herdr side and emit `tab.moved` when the order changes.
    pub fn move_tab(&self, tab_id: &str, insert_index: usize) {
        let _ = move_tab(
            &json!({"tab_id": tab_id, "insert_index": insert_index}),
            &mut self.state(),
        )
        .unwrap();
    }

    /// Send a global event. `kind` is the dotted subscription name.
    pub fn publish(&self, kind: &str, mut data: Value) -> usize {
        let wire_name = kind.replace('.', "_");
        data["type"] = json!(wire_name);
        let frame = json!({"event": wire_name, "data": data});
        send(&mut self.state(), &frame, |subscriber| {
            subscriber.kinds.contains(kind)
        })
    }

    /// Send an agent status to the streams that asked for this pane.
    pub fn publish_status(&self, pane_id: &str, workspace_id: &str, status: &str) -> usize {
        let frame = json!({
            "event": "pane.agent_status_changed",
            "data": {"agent": "pi", "agent_status": status, "pane_id": pane_id, "workspace_id": workspace_id}
        });
        send(&mut self.state(), &frame, |subscriber| {
            subscriber.status_panes.contains(pane_id)
        })
    }

    /// Tell every stream that it fell behind, then close it.
    pub fn lose_events(&self) {
        for mut subscriber in self.state().subscribers.drain(..) {
            let _ = writeln!(
                subscriber.stream,
                "{}",
                json!({"id": "plugin-1", "error": {"code": "events_lost", "message": "event subscription fell behind retained history; resubscribe and resync with session.snapshot"}})
            );
        }
    }

    /// Close every stream without a word.
    pub fn disconnect(&self) {
        self.state().subscribers.clear();
    }
}

impl Drop for FakeHerdr {
    fn drop(&mut self) {
        self.stop();
    }
}

fn send(state: &mut HerdrState, frame: &Value, wants: impl Fn(&Subscriber) -> bool) -> usize {
    let mut sent = 0;
    state.subscribers.retain_mut(|subscriber| {
        if !wants(subscriber) {
            return true;
        }
        // One write for each frame. A write for each piece of it fills the socket
        // after a few events, and this thread then holds the lock for seconds.
        let line = format!("{frame}\n");
        let delivered = subscriber.stream.write_all(line.as_bytes()).is_ok();
        sent += usize::from(delivered);
        delivered
    });
    sent
}

fn find_split<'a>(snapshot: &'a mut Value, tab_id: &str, path: &[bool]) -> Option<&'a mut Value> {
    let hops: String = path
        .iter()
        .map(|hop| if *hop { '1' } else { '0' })
        .collect();
    let suffix = format!("_{}", if hops.is_empty() { "root" } else { &hops });
    let mut layouts = snapshot["layouts"].as_array_mut()?.iter_mut();
    let layout = layouts.find(|layout| layout["tab_id"] == tab_id)?;
    let mut splits = layout["splits"].as_array_mut()?.iter_mut();
    splits.find(|split| split["id"].as_str().unwrap().ends_with(&suffix))
}

/// Move a divider like Herdr: bounded, kept as f32. Returns the new layout.
fn set_ratio(snapshot: &mut Value, tab_id: &str, path: &[bool], ratio: f64) -> Option<Value> {
    let ratio = f64::from(ratio.clamp(0.1, 0.9) as f32);
    find_split(snapshot, tab_id, path)?["ratio"] = json!(ratio);
    let mut layouts = snapshot["layouts"].as_array()?.iter();
    layouts.find(|layout| layout["tab_id"] == tab_id).cloned()
}

/// Listen at `path`. The file appears there with its final mode: the plugin refuses a
/// socket that others can open, and would ask the `herdr` command in between.
fn listen(path: &Path) -> UnixListener {
    let new = path.with_extension("new");
    let listener = UnixListener::bind(&new).unwrap();
    fs::set_permissions(&new, fs::Permissions::from_mode(0o600)).unwrap();
    fs::rename(&new, path).unwrap();
    listener.set_nonblocking(true).unwrap();
    listener
}

/// A forwarded socket whose server is gone: it accepts a connection and then
/// closes it without a word, or never says anything.
pub struct DeadForward {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl DeadForward {
    pub fn start(path: &Path, is_silent: bool) -> Self {
        let listener = listen(path);
        let stop = Arc::new(AtomicBool::new(false));
        let is_stopped = Arc::clone(&stop);
        let thread = thread::spawn(move || {
            let mut held = Vec::new();
            while !is_stopped.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) if is_silent => held.push(stream),
                    Ok(_) => {}
                    Err(_) => thread::sleep(Duration::from_millis(5)),
                }
            }
        });
        Self {
            stop,
            thread: Some(thread),
        }
    }
}

impl Drop for DeadForward {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn answer_one_request(mut stream: UnixStream, state: &Mutex<HerdrState>) {
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut line = String::new();
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    if !matches!(reader.read_line(&mut line), Ok(size) if size > 0) {
        return;
    }
    let request: Value = serde_json::from_str(&line).unwrap();
    let method = request["method"].as_str().unwrap_or_default().to_string();
    {
        // The connection dies before Herdr can act: the write never happens.
        let mut state = state.lock().unwrap();
        if state.dropped.contains(&method) {
            state.dropped_requests.push(request.clone());
            return;
        }
    }
    let delay = {
        let mut state = state.lock().unwrap();
        state.requests.push(request.clone());
        let method = request["method"].as_str().unwrap_or_default();
        let own = state.slow_replies.get(method).copied();
        own.unwrap_or(state.reply_delay)
    };
    thread::sleep(delay);
    let params = &request["params"];
    let mut state = state.lock().unwrap();
    let reply = match check_request(&method, params) {
        Err(message) => Err((
            "invalid_request".to_string(),
            format!("invalid request: {message}"),
        )),
        Ok(()) => match state.refusals.get(&method) {
            Some(error) => Err(error.clone()),
            None if method == "layout.set_split_ratio" => move_divider(params, &mut state),
            None if method == "tab.move" => move_tab(params, &mut state),
            None if method == "pane.split" => split_pane(params, &mut state),
            None if method == "pane.close" => close_pane(params, &mut state),
            None => reply_to(&method, params, &state),
        },
    };
    if state.lost_replies.contains(&method) {
        return;
    }
    let frame = match reply {
        Ok(result) => json!({"id": request["id"], "result": result}),
        Err((code, message)) => {
            let id = if state.empty_error_ids {
                json!("")
            } else {
                request["id"].clone()
            };
            json!({"id": id, "error": {"code": code, "message": message}})
        }
    };
    let subscribed = method == "events.subscribe" && frame.get("result").is_some();
    if writeln!(stream, "{frame}").is_ok() && subscribed {
        let (mut kinds, mut status_panes) = (HashSet::new(), HashSet::new());
        for entry in params["subscriptions"].as_array().unwrap() {
            let kind = entry["type"].as_str().unwrap();
            if kind == "pane.agent_status_changed" {
                status_panes.insert(entry["pane_id"].as_str().unwrap().to_string());
            } else {
                kinds.insert(kind.to_string());
            }
        }
        state.subscribers.push(Subscriber {
            stream,
            kinds,
            status_panes,
        });
    }
    // Any other connection closes here: one request, one reply.
}

type Reply = Result<Value, (String, String)>;

fn find_pane<'a>(state: &'a HerdrState, pane_id: &str) -> Option<&'a Value> {
    state.snapshot["panes"]
        .as_array()?
        .iter()
        .find(|pane| pane["pane_id"] == pane_id)
}

/// Herdr sends the event also when the ratio stays the same.
fn move_divider(params: &Value, state: &mut HerdrState) -> Reply {
    let path: Vec<bool> = serde_json::from_value(params["path"].clone()).unwrap_or_default();
    // Without a target it is the tab in front.
    let target = [&params["tab_id"], &state.snapshot["layouts"][0]["tab_id"]];
    let tab_id = target.iter().find_map(|id| id.as_str()).unwrap_or_default();
    let tab_id = tab_id.to_string();
    let ratio = params["ratio"].as_f64().unwrap();
    let layout = set_ratio(&mut state.snapshot, &tab_id, &path, ratio)
        .ok_or_else(|| ("split_not_found".to_string(), "split not found".to_string()))?;
    let data = json!({"type": "layout_updated", "layout": layout});
    let frame = json!({"event": "layout_updated", "data": data});
    send(state, &frame, |subscriber| {
        subscriber.kinds.contains("layout.updated")
    });
    Ok(json!({"type": "layout_split_ratio_set", "layout": layout}))
}

fn move_tab(params: &Value, state: &mut HerdrState) -> Reply {
    let tab_id = params["tab_id"].as_str().unwrap_or_default().to_string();
    let insert_index = params["insert_index"].as_u64().unwrap_or(0) as usize;
    let tabs = state.snapshot["tabs"].as_array_mut().unwrap();
    let Some(current) = tabs.iter().position(|tab| tab["tab_id"] == tab_id) else {
        return Err(("tab_not_found".into(), format!("tab {tab_id} not found")));
    };
    let workspace_id = tabs[current]["workspace_id"]
        .as_str()
        .unwrap_or("w1")
        .to_string();
    let before: Vec<String> = tabs
        .iter()
        .filter_map(|tab| tab["tab_id"].as_str().map(str::to_string))
        .collect();
    let target = insert_index.min(tabs.len());
    let dest = if target > current { target - 1 } else { target };
    let moved = tabs.remove(current);
    tabs.insert(dest, moved);
    let after: Vec<String> = tabs
        .iter()
        .filter_map(|tab| tab["tab_id"].as_str().map(str::to_string))
        .collect();
    let reply_tabs = tabs.clone();
    if after != before {
        let data = json!({
            "type": "tab_moved",
            "insert_index": target,
            "tab_id": tab_id,
            "tabs": after,
            "workspace_id": workspace_id,
        });
        let frame = json!({"event": "tab_moved", "data": data});
        send(state, &frame, |subscriber| {
            subscriber.kinds.contains("tab.moved")
        });
    }
    Ok(json!({"type": "tab_list", "tabs": reply_tabs}))
}

fn layout_to_tree(layout: &Value) -> Value {
    let splits = layout["splits"].as_array().unwrap();
    let panes: Vec<String> = layout["panes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|pane| pane["pane_id"].as_str().unwrap().to_string())
        .collect();
    let mut by_path = HashMap::new();
    for split in splits {
        let path = split["id"].as_str().unwrap().splitn(3, '_').nth(2).unwrap();
        by_path.insert(if path == "root" { "" } else { path }, split);
    }
    fn build(
        path: &str,
        by_path: &HashMap<&str, &Value>,
        leaves: &mut impl Iterator<Item = String>,
    ) -> Value {
        let Some(split) = by_path.get(path) else {
            return json!(leaves.next().unwrap());
        };
        json!([
            split["direction"],
            split["ratio"],
            build(&format!("{path}0"), by_path, leaves),
            build(&format!("{path}1"), by_path, leaves),
        ])
    }
    let mut leaves = panes.into_iter();
    build("", &by_path, &mut leaves)
}

fn replace_leaf_in_tree(tree: &Value, target: &str, replacement: &Value) -> Option<Value> {
    if let Some(leaf) = tree.as_str() {
        return (leaf == target).then(|| replacement.clone());
    }
    let arr = tree.as_array()?;
    if let Some(first) = replace_leaf_in_tree(&arr[2], target, replacement) {
        return Some(json!([arr[0], arr[1], first, arr[3]]));
    }
    if let Some(second) = replace_leaf_in_tree(&arr[3], target, replacement) {
        return Some(json!([arr[0], arr[1], arr[2], second]));
    }
    None
}

/// Drop a leaf from a layout tree: the parent split collapses into the sibling.
/// Outer None: the leaf is not in this tree. Inner None: this whole tree is the leaf.
fn remove_leaf_from_tree(tree: &Value, target: &str) -> Option<Option<Value>> {
    if tree.as_str() == Some(target) {
        return Some(None);
    }
    let arr = tree.as_array()?;
    for (child, other) in [(2usize, 3usize), (3, 2)] {
        if let Some(inner) = remove_leaf_from_tree(&arr[child], target) {
            return Some(Some(match inner {
                // The child split collapsed into its own sibling.
                None => arr[other].clone(),
                Some(rebuilt) => {
                    if child == 2 {
                        json!([arr[0], arr[1], rebuilt, arr[3]])
                    } else {
                        json!([arr[0], arr[1], arr[2], rebuilt])
                    }
                }
            }));
        }
    }
    None
}

fn close_pane(params: &Value, state: &mut HerdrState) -> Reply {
    let pane_id = params["pane_id"].as_str().unwrap_or_default().to_string();
    let Some(pane) = find_pane(state, &pane_id).cloned() else {
        return Err(("pane_not_found".into(), format!("pane {pane_id} not found")));
    };
    let tab_id = pane["tab_id"].as_str().unwrap_or_default().to_string();
    let panes_in_tab: Vec<String> = state.snapshot["panes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|pane| pane["tab_id"] == tab_id)
        .filter_map(|pane| pane["pane_id"].as_str().map(str::to_string))
        .collect();
    if panes_in_tab.len() < 2 {
        return Err((
            "invalid_request".into(),
            format!("pane {pane_id} is the last pane of its tab"),
        ));
    }
    let layouts = state.snapshot["layouts"].as_array_mut().unwrap();
    if let Some(layout_pos) = layouts.iter().position(|layout| layout["tab_id"] == tab_id) {
        let has_tree = layouts[layout_pos]["panes"].as_array().is_some()
            && layouts[layout_pos]["splits"]
                .as_array()
                .is_some_and(|splits| {
                    !splits.is_empty() && splits.iter().all(|split| split["direction"].is_string())
                });
        if has_tree {
            let tree = layout_to_tree(&layouts[layout_pos]);
            if let Some(Some(new_tree)) = remove_leaf_from_tree(&tree, &pane_id) {
                let mut rebuilt = tab_layout(&tab_id, &new_tree);
                rebuilt["workspace_id"] = layouts[layout_pos]["workspace_id"].clone();
                if layouts[layout_pos]["focused_pane_id"] == json!(pane_id) {
                    if let Some(first) = new_tree_leaf(&new_tree) {
                        rebuilt["focused_pane_id"] = json!(first);
                    }
                }
                layouts[layout_pos] = rebuilt;
            }
        }
    }
    let panes = state.snapshot["panes"].as_array_mut().unwrap();
    if let Some(pos) = panes.iter().position(|pane| pane["pane_id"] == pane_id) {
        panes.remove(pos);
    }
    if let Some(tabs) = state.snapshot["tabs"].as_array_mut() {
        if let Some(tab) = tabs.iter_mut().find(|tab| tab["tab_id"] == tab_id) {
            let count = tab["pane_count"].as_i64().unwrap_or(2);
            tab["pane_count"] = json!(count - 1);
        }
    }
    Ok(json!({"type": "ok"}))
}

fn new_tree_leaf(tree: &Value) -> Option<String> {
    if let Some(leaf) = tree.as_str() {
        return Some(leaf.to_string());
    }
    tree.as_array()
        .and_then(|arr| new_tree_leaf(&arr[2]).or_else(|| new_tree_leaf(&arr[3])))
}

fn split_pane(params: &Value, state: &mut HerdrState) -> Reply {
    // Herdr splits the focused pane when the request does not name one. Fixtures
    // without layout focus still mark a pane as focused, or carry one pane only.
    let focused_in_layout = state.snapshot["layouts"][0]["focused_pane_id"].as_str();
    let focused_in_panes = || {
        state.snapshot["panes"]
            .as_array()?
            .iter()
            .find(|pane| pane["focused"] == json!(true))?
            .get("pane_id")?
            .as_str()
    };
    let first_pane = || {
        state.snapshot["panes"]
            .as_array()?
            .first()?
            .get("pane_id")?
            .as_str()
    };
    let target = params["target_pane_id"]
        .as_str()
        .or(focused_in_layout)
        .or_else(focused_in_panes)
        .or_else(first_pane)
        .unwrap_or_default()
        .to_string();
    let Some(source) = find_pane(state, &target).cloned() else {
        return Err(("pane_not_found".into(), format!("pane {target} not found")));
    };
    let tab_id = source["tab_id"].as_str().unwrap().to_string();
    let workspace_id = source["workspace_id"].as_str().unwrap_or("w1").to_string();
    let direction = params["direction"].as_str().unwrap_or("right");
    let ratio = params["ratio"].as_f64().unwrap_or(0.5).clamp(0.1, 0.9);
    let focus = params["focus"].as_bool().unwrap_or(false);
    let next_index = state.snapshot["panes"].as_array().unwrap().len() + 1;
    let new_pane_id = format!("p_split_{next_index}");
    let terminal_id = format!("term_split_{next_index}");
    let replacement = match direction {
        "left" => json!(["right", ratio, new_pane_id, target]),
        "right" => json!(["right", ratio, target, new_pane_id]),
        "up" => json!(["down", ratio, new_pane_id, target]),
        "down" => json!(["down", ratio, target, new_pane_id]),
        other => {
            return Err((
                "invalid_request".into(),
                format!("unknown direction {other}"),
            ))
        }
    };
    let layouts = state.snapshot["layouts"].as_array_mut().unwrap();
    let Some(layout_pos) = layouts.iter().position(|layout| layout["tab_id"] == tab_id) else {
        return Err(("layout_not_found".into(), "layout target not found".into()));
    };
    // A fixture without a full split tree cannot be split geometrically. Real Herdr
    // always has one; accept the write without changing the layout there.
    let has_tree = layouts[layout_pos]["panes"].as_array().is_some()
        && layouts[layout_pos]["splits"]
            .as_array()
            .is_some_and(|splits| {
                !splits.is_empty() && splits.iter().all(|split| split["direction"].is_string())
            });
    if !has_tree {
        let pane_info = json!({
            "pane_id": new_pane_id,
            "terminal_id": terminal_id,
            "tab_id": tab_id,
            "workspace_id": workspace_id,
            "focused": focus,
            "agent_status": "unknown",
        });
        state.snapshot["panes"]
            .as_array_mut()
            .unwrap()
            .push(pane_info.clone());
        return Ok(json!({"type": "pane_info", "pane": pane_info}));
    }
    let old_focused = layouts[layout_pos]["focused_pane_id"].clone();
    let tree = layout_to_tree(&layouts[layout_pos]);
    let new_tree = replace_leaf_in_tree(&tree, &target, &replacement).ok_or_else(|| {
        (
            "pane_not_found".into(),
            format!("pane {target} not in layout"),
        )
    })?;
    let mut rebuilt = tab_layout(&tab_id, &new_tree);
    rebuilt["workspace_id"] = json!(workspace_id);
    rebuilt["focused_pane_id"] = if focus {
        json!(new_pane_id)
    } else {
        old_focused
    };
    let focused_id = rebuilt["focused_pane_id"].clone();
    if let Some(panes) = rebuilt["panes"].as_array_mut() {
        for pane in panes {
            pane["focused"] = json!(pane["pane_id"] == focused_id);
        }
    }
    layouts[layout_pos] = rebuilt.clone();
    if focus {
        for pane in state.snapshot["panes"].as_array_mut().unwrap() {
            pane["focused"] = json!(false);
        }
    }
    let pane_info = json!({
        "pane_id": new_pane_id,
        "terminal_id": terminal_id,
        "tab_id": tab_id,
        "workspace_id": workspace_id,
        "focused": focus,
        "agent_status": "unknown",
    });
    state.snapshot["panes"]
        .as_array_mut()
        .unwrap()
        .push(pane_info.clone());
    if let Some(tabs) = state.snapshot["tabs"].as_array_mut() {
        if let Some(tab) = tabs.iter_mut().find(|tab| tab["tab_id"] == tab_id) {
            let count = tab["pane_count"].as_i64().unwrap_or(1);
            tab["pane_count"] = json!(count + 1);
        }
    }
    let created_frame = json!({
        "event": "pane_created",
        "data": {"type": "pane_created", "pane": pane_info}
    });
    send(state, &created_frame, |subscriber| {
        subscriber.kinds.contains("pane.created")
    });
    let layout_frame = json!({
        "event": "layout_updated",
        "data": {"type": "layout_updated", "layout": rebuilt}
    });
    send(state, &layout_frame, |subscriber| {
        subscriber.kinds.contains("layout.updated")
    });
    Ok(json!({"type": "pane_info", "pane": pane_info}))
}

fn reply_to(method: &str, params: &Value, state: &HerdrState) -> Reply {
    let pane_id = params["pane_id"].as_str().unwrap_or_default();
    let missing = |id: &str| ("pane_not_found".to_string(), format!("pane {id} not found"));
    match method {
        "events.subscribe" => {
            if let Some(error) = &state.subscription_error {
                return Err(error.clone());
            }
            for entry in params["subscriptions"].as_array().unwrap() {
                if let Some(id) = entry["pane_id"].as_str() {
                    find_pane(state, id)
                        .filter(|_| state.forgotten_pane.as_deref() != Some(id))
                        .ok_or_else(|| missing(id))?;
                }
            }
            Ok(json!({"type": "subscription_started"}))
        }
        "session.snapshot" => {
            Ok(json!({"type": "session_snapshot", "snapshot": state.snapshot.clone()}))
        }
        "pane.list" => Ok(json!({"type": "pane_list", "panes": state.snapshot["panes"]})),
        "tab.list" => Ok(json!({"type": "tab_list", "tabs": state.snapshot["tabs"]})),
        "workspace.list" => {
            Ok(json!({"type": "workspace_list", "workspaces": state.snapshot["workspaces"]}))
        }
        "worktree.list" => {
            Ok(json!({"type": "worktree_list", "worktrees": state.snapshot["worktrees"]}))
        }
        "pane.get" | "pane.focus" => find_pane(state, pane_id)
            .map(|pane| json!({"type": "pane_info", "pane": pane}))
            .ok_or_else(|| missing(pane_id)),
        "pane.read" => {
            find_pane(state, pane_id).ok_or_else(|| missing(pane_id))?;
            Ok(json!({"type": "pane_read", "read": {
                "pane_id": pane_id, "source": params["source"], "format": params["format"],
                "text": state.pane_text, "revision": 0, "truncated": false
            }}))
        }
        "agent.focus" | "agent.prompt" | "agent.wait" | "agent.rename" | "agent.get" => {
            let target = params["target"].as_str().unwrap();
            find_pane(state, target)
                .filter(|pane| pane["agent"].is_string())
                .map(|pane| json!({"type": "agent_info", "agent": pane}))
                .ok_or_else(|| {
                    (
                        "agent_not_found".to_string(),
                        format!("agent target {target} not found"),
                    )
                })
        }
        _ => Ok(json!({"type": "ok"})),
    }
}

/// Check `params` the way Herdr 0.9.5 reads them.
pub fn check_request(method: &str, params: &Value) -> Result<(), String> {
    let schema: Value = serde_json::from_str(REQUESTS).unwrap();
    let name = schema["methods"][method]
        .as_str()
        .ok_or_else(|| format!("unknown variant `{method}`, expected one of ..."))?;
    check_value(&json!({"$ref": name}), params, &schema["types"])
}

fn tag_of(variant: &Value) -> Option<(&String, &Value)> {
    variant["properties"]
        .as_object()?
        .iter()
        .find_map(|(key, rule)| rule.get("const").map(|tag| (key, tag)))
}

fn check_value(rule: &Value, value: &Value, types: &Value) -> Result<(), String> {
    if let Some(name) = rule["$ref"].as_str() {
        return check_value(&types[name], value, types);
    }
    if let Some(expected) = rule.get("const") {
        return (expected == value)
            .then_some(())
            .ok_or_else(|| format!("unknown variant `{value}`"));
    }
    if let Some(names) = rule["enum"].as_array() {
        return names.contains(value).then_some(()).ok_or_else(|| {
            let expected: Vec<_> = names
                .iter()
                .map(|name| format!("`{}`", text(name)))
                .collect();
            format!(
                "unknown variant `{}`, expected one of {}",
                text(value),
                expected.join(", ")
            )
        });
    }
    if let Some(variants) = rule["oneOf"]
        .as_array()
        .or_else(|| rule["anyOf"].as_array())
    {
        let tagged: Vec<_> = variants
            .iter()
            .filter_map(|variant| tag_of(variant).map(|(key, tag)| (variant, key, tag)))
            .collect();
        if let Some((_, key, _)) = tagged.first().filter(|_| tagged.len() == variants.len()) {
            let Some(given) = value.get(key.as_str()) else {
                return Err(format!("missing field `{key}`"));
            };
            let Some((variant, _, _)) = tagged.iter().find(|(_, _, tag)| *tag == given) else {
                let expected: Vec<_> = tagged
                    .iter()
                    .map(|(_, _, tag)| format!("`{}`", text(tag)))
                    .collect();
                return Err(format!(
                    "unknown variant `{}`, expected one of {}",
                    text(given),
                    expected.join(", ")
                ));
            };
            return check_value(variant, value, types);
        }
        let mut last = String::new();
        for variant in variants {
            match check_value(variant, value, types) {
                Ok(()) => return Ok(()),
                Err(error) if variant["type"] != "null" => last = error,
                Err(_) => {}
            }
        }
        return Err(last);
    }
    let kinds: Vec<&str> = match &rule["type"] {
        Value::String(kind) => vec![kind],
        Value::Array(kinds) => kinds.iter().filter_map(Value::as_str).collect(),
        _ => return Ok(()),
    };
    let matches_kind = |kind: &&str| match *kind {
        "null" => value.is_null(),
        "string" => value.is_string(),
        "boolean" => value.is_boolean(),
        "integer" => value.is_i64() || value.is_u64(),
        "number" => value.is_number(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        other => panic!("schema type {other}"),
    };
    if !kinds.iter().any(matches_kind) {
        return Err(format!(
            "invalid type: {value}, expected {}",
            kinds.join(" or ")
        ));
    }
    if let (Some(minimum), Some(number)) = (rule["minimum"].as_f64(), value.as_f64()) {
        if number < minimum {
            return Err(format!(
                "invalid value: {value}, expected at least {minimum}"
            ));
        }
    }
    if let Some(items) = value.as_array().filter(|_| rule["items"].is_object()) {
        items
            .iter()
            .try_for_each(|item| check_value(&rule["items"], item, types))?;
    }
    let Some(fields) = value.as_object() else {
        return Ok(());
    };
    for name in rule["required"].as_array().into_iter().flatten() {
        if !fields.contains_key(name.as_str().unwrap()) {
            return Err(format!("missing field `{}`", text(name)));
        }
    }
    let empty = Map::new();
    let properties = rule["properties"].as_object().unwrap_or(&empty);
    for (key, field) in fields {
        match properties.get(key) {
            Some(rule) => check_value(rule, field, types)?,
            None if rule["additionalProperties"].is_object() => {}
            None => return Err(format!("unknown field `{key}` (Herdr would ignore it)")),
        }
    }
    Ok(())
}

fn text(value: &Value) -> String {
    value
        .as_str()
        .map_or_else(|| value.to_string(), str::to_string)
}

/// Write an executable file atomically. The write itself must not happen in this
/// process: the tests run in parallel threads and a thread that forks for a
/// `Command` in the same moment inherits every open descriptor, so the child
/// would hold the half-written file open for writing until its exec. Any exec of
/// the file in that window is refused with ETXTBSY ("Text file busy"). A helper
/// process writes the file instead: it is single-threaded, never forks after
/// opening it, and closes it before the rename, so no process ever holds the
/// file open for writing.
pub fn write_executable(path: &Path, body: &str) {
    let temp = path.with_extension("exec.tmp");
    let mut child = Command::new("/bin/sh")
        .args(["-c", "cat > \"$1\" && chmod 0755 \"$1\"", "sh"])
        .arg(&temp)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(body.as_bytes())
        .unwrap();
    assert!(child.wait().unwrap().success());
    fs::rename(&temp, path).unwrap();
}

/// Put a strict cmux 0.65.2 on `directory`. Its state and its call log live in
/// the files named by `FAKE_CMUX_STATE` and `FAKE_CMUX_LOG`.
pub fn install_fake_cmux(directory: &Path) {
    write_executable(&directory.join("cmux"), include_str!("../fake_cmux.py"));
}

/// Put a `herdr` command in `directory` that asks the fake server behind the socket.
pub fn install_fake_herdr(directory: &Path) {
    write_executable(&directory.join("herdr"), include_str!("../fake_herdr.py"));
}

/// The two ends of a pseudo terminal: where a person types, and where a program runs.
pub fn open_terminal() -> (File, File) {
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

/// Start a program as the first one in this terminal.
pub fn spawn_in_terminal(command: &mut Command, terminal: &File) -> Child {
    command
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
    command.spawn().unwrap()
}

/// End a helper process so that nothing it started outlives the test. Killing
/// only the child is not enough: an interactive shell puts every job in a
/// process group of its own, so a `sleep` the test typed survives the death of
/// the shell in its session and is reparented to init — a leftover once held a
/// lock on a shared build host for ten minutes. The child's own group is ended
/// first for the simple case, then every other member of its session. Only a
/// child that is a leader of its own is ended this way: a plain `spawn` shares
/// the group and session of the test binary itself, and ending those would end
/// the whole run in the middle of it — the run once died in silence halfway
/// through a suite.
pub fn kill_whole_tree(child: &mut Child) {
    let pid = rustix::process::Pid::from_child(child);
    let own_group = rustix::process::getpgid(None).ok();
    if let Ok(group) = rustix::process::getpgid(Some(pid)) {
        if Some(group) != own_group {
            let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
        }
    }
    let own_session = rustix::process::getsid(None).ok();
    if let Ok(session) = rustix::process::getsid(Some(pid)) {
        if Some(session) == own_session {
            // The child shares the session of the test binary itself: only it
            // may be ended, never the session around it.
            let _ = child.kill();
            let _ = child.wait();
            return;
        }
        let session = session.as_raw_pid();
        for shot in [rustix::process::Signal::TERM, rustix::process::Signal::KILL] {
            // Not `ps -eo sid=`: macOS has no `sid` keyword, so the listing
            // fails and every session member would survive the test. Ask for
            // pids and let the kernel say which session each belongs to. Not
            // `rustix::process::getsid` either: the kernel reports the session
            // of a process in another pid namespace as 0, and rustix turns
            // that 0 into a panic in a debug build. The raw call answers -1
            // for a dead process and 0 for a foreign one; neither is this
            // session.
            let Ok(listing) = Command::new("ps").args(["-eo", "pid="]).output() else {
                break;
            };
            let text = String::from_utf8_lossy(&listing.stdout).into_owned();
            for line in text.lines() {
                let Some(member) = line
                    .split_whitespace()
                    .next()
                    .and_then(|word| word.parse::<i32>().ok())
                    .filter(|raw| *raw > 0 && *raw as u32 != child.id())
                else {
                    continue;
                };
                if unsafe { libc::getsid(member) } != session {
                    continue;
                }
                if let Some(member) = rustix::process::Pid::from_raw(member) {
                    let _ = rustix::process::kill_process(member, shot);
                }
            }
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

pub fn wait_until(timeout: Duration, mut condition: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if condition() {
            return true;
        }
        thread::sleep(Duration::from_millis(10));
    }
    condition()
}

/// The cmux split tree with Herdr pane ids as leaves and tabs joined by "+":
/// "V0.30(H0.50(a,b+d),c)".
pub fn describe(cmux: &Value, node: &Value) -> String {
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
pub fn viewer(surface: &Value) -> Option<String> {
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
pub fn snapshot(tabs: &[(&str, Value)]) -> Value {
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
                    let raw_id = id.as_str().unwrap_or("p");
                    json!({"pane_id": id, "terminal_id": format!("term_{raw_id}"), "tab_id": layout["tab_id"], "workspace_id": "w1",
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
