//! Herdr topology projection and idempotent cmux mirror planning.
//!
//! Behavioral port of `bridge/cmux_herdr_mirror.py`: desired projection,
//! reconcile planning, cmux execution, state persistence, attach-pane I/O, and
//! live host coordination.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rustix::termios::{
    tcflush, tcgetattr, tcsetattr, InputModes, LocalModes, OptionalActions, QueueSelector,
    SpecialCodeIndex, Termios,
};
use serde_json::{json, Map, Value};

use crate::api::{extract_read_text, HerdrApi};
use crate::bridge::{self, CmdOutput};
use crate::divider::find_divider;
use crate::engine::{self, HerdrWindow, WindowMirrorState};
use crate::handoff;
use crate::impose::specs_with_impose_fractions;
use crate::layout::{
    layouts_by_tab_id, pane_is_zoomed, pane_rects_from_dicts, parse_layout, tree_from_rects,
    LayoutNode, SplitSpec,
};
use crate::model::{Pane, Snapshot, Tab};
use crate::plain_shell::{Refusal, ShellFinder};
use crate::socket::{
    is_refused, request_once, ErrorStage, SocketError, ANSWER_TIMEOUT, OVERSIZED_LINE,
};
use crate::state::{self, SystemEnv, EMPTY_SINCE};
use crate::viewer_writer::{self, ViewerWriter};
use crate::viewers::{self, shows_pane, viewer_surface};

pub const ATTACH_ENV: &str = "CMUX_HERDR_ATTACH_PANE";
pub const SIZE_AUTHORITY_ENV: &str = "CMUX_HERDR_SIZE_AUTHORITY";
pub const MIRROR_KEY_PREFIX: &str = "herdr-mirror:";
pub const DEFAULT_ATTACH_INTERVAL: f64 = 0.25;

/// How often a viewer looks for a Herdr that does not answer.
const FIRST_RETRY: Duration = Duration::from_millis(250);
const LAST_RETRY: Duration = Duration::from_secs(5);
/// After a pause this long, the user has stopped the typing that went nowhere.
const KEY_PAUSE: Duration = Duration::from_millis(300);
/// What was typed after a longer time without an answer of Herdr was typed blind.
const LATE_ANSWER: Duration = Duration::from_secs(2);
const LATE_NOTICE: &str = "! Herdr answered late. What was typed meanwhile was not sent.\n";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MirrorError(pub String);

impl std::fmt::Display for MirrorError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for MirrorError {}

/// One Herdr pane that should exist as a cmux surface (`DesiredMirror`).
#[derive(Debug, Clone, PartialEq)]
pub struct DesiredMirror {
    pub pane_id: String,
    pub tab_id: String,
    pub workspace_id: String,
    pub title: String,
    pub role: String,
    pub split_direction: String,
    pub agent: Option<String>,
    pub agent_status: String,
    pub split_ratio: Option<f64>,
    pub split_from_pane_id: Option<String>,
    pub tab_number: Option<Value>,
    pub tab_index: Option<i64>,
    pub focused: bool,
    pub zoomed: bool,
    pub visible: bool,
}

impl DesiredMirror {
    pub fn key(&self) -> String {
        mirror_key_for_pane(&self.pane_id)
    }
}

/// One mirror reconcile step (`MirrorAction`).
#[derive(Debug, Clone, PartialEq)]
pub struct MirrorAction {
    pub op: String,
    pub pane_id: String,
    pub title: String,
    pub tab_id: String,
    pub role: String,
    pub split_direction: String,
    pub key: String,
    pub surface_id: Option<String>,
    pub split_from_surface_id: Option<String>,
    pub split_from_pane_id: Option<String>,
    pub ratio: Option<f64>,
    pub tab_index: Option<i64>,
    pub reason: String,
}

/// Ordered mirror reconcile plan (`MirrorPlan`).
#[derive(Debug, Clone, PartialEq)]
pub struct MirrorPlan {
    pub actions: Vec<MirrorAction>,
    pub scope: String,
    pub desired_count: usize,
}

impl Default for MirrorPlan {
    fn default() -> Self {
        Self {
            actions: Vec::new(),
            scope: "current-tab".to_string(),
            desired_count: 0,
        }
    }
}

impl MirrorPlan {
    fn matching(&self, operation: &str) -> Vec<&MirrorAction> {
        self.actions
            .iter()
            .filter(|action| action.op == operation)
            .collect()
    }

    pub fn creates(&self) -> Vec<&MirrorAction> {
        self.actions
            .iter()
            .filter(|action| matches!(action.op.as_str(), "create_tab" | "create_split"))
            .collect()
    }

    pub fn renames(&self) -> Vec<&MirrorAction> {
        self.matching("rename")
    }

    pub fn prunes(&self) -> Vec<&MirrorAction> {
        self.matching("prune")
    }

    pub fn keeps(&self) -> Vec<&MirrorAction> {
        self.matching("keep")
    }

    pub fn ratio_updates(&self) -> Vec<&MirrorAction> {
        self.matching("set_ratio")
    }

    pub fn moves(&self) -> Vec<&MirrorAction> {
        self.matching("move_tab")
    }

    pub fn focuses(&self) -> Vec<&MirrorAction> {
        self.matching("focus")
    }
}

pub fn mirror_key_for_pane(pane_id: &str) -> String {
    format!("{MIRROR_KEY_PREFIX}{pane_id}")
}

pub fn is_attach_process() -> bool {
    env::var_os(ATTACH_ENV).is_some_and(|value| !value.is_empty())
}

fn tab_label(tab: Option<&Tab>) -> Option<String> {
    let tab = tab?;
    if let Some(raw) = tab.raw.get("label") {
        return truthy(Some(raw)).then(|| python_str(Some(raw)));
    }
    tab.label
        .as_deref()
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn pane_title(pane: &Pane, tab: Option<&Tab>, role: &str) -> String {
    if role == "tab-root" {
        if let Some(label) = tab_label(tab) {
            return label;
        }
    }
    let name = pane.display_name();
    if !name.is_empty() && name != pane.pane_id {
        return name;
    }
    if let Some(agent) = pane.agent.as_deref().filter(|value| !value.is_empty()) {
        return format!("{agent}@{}", pane.pane_id);
    }
    if let Some(label) = tab_label(tab) {
        return label;
    }
    pane.pane_id.clone()
}

fn split_direction_for_index(index: usize) -> &'static str {
    if index % 2 == 1 {
        "right"
    } else {
        "down"
    }
}

fn tab_layout_node(snapshot: &Snapshot, tab_id: &str, members: &[&Pane]) -> Option<LayoutNode> {
    if let Some(node) = layouts_by_tab_id(&snapshot.layouts).remove(tab_id) {
        return Some(node);
    }
    let raw_panes: Vec<Value> = members.iter().map(|pane| pane.raw.clone()).collect();
    let rects = pane_rects_from_dicts(&raw_panes);
    match rects.len() {
        0 => None,
        1 => {
            let (pane_id, rect) = &rects[0];
            parse_layout(&json!({
                "pane_id": pane_id,
                "x": rect.x,
                "y": rect.y,
                "width": rect.width,
                "height": rect.height,
            }))
        }
        _ => tree_from_rects(&rects),
    }
}

fn truncate_chars(value: String, limit: usize) -> String {
    value.chars().take(limit).collect()
}

/// Build the desired cmux projection from a Herdr snapshot (`desired_mirrors`).
pub fn desired_mirrors(
    snapshot: &Snapshot,
    scope: &str,
    current_tab_id: Option<&str>,
    current_workspace_id: Option<&str>,
    use_layout: bool,
) -> Result<Vec<DesiredMirror>, MirrorError> {
    if !matches!(scope, "current-tab" | "workspace" | "all") {
        return Err(MirrorError(
            "scope must be current-tab, workspace, or all".to_string(),
        ));
    }

    let tabs_by_id: HashMap<&str, &Tab> = snapshot
        .tabs
        .iter()
        .filter(|tab| !tab.tab_id.is_empty())
        .map(|tab| (tab.tab_id.as_str(), tab))
        .collect();
    let mut panes: Vec<&Pane> = snapshot
        .panes
        .iter()
        .filter(|pane| !pane.pane_id.is_empty())
        .collect();

    if scope == "current-tab" {
        let environment = env::var("HERDR_TAB_ID").ok();
        let tab_id = current_tab_id
            .filter(|value| !value.is_empty())
            .or_else(|| environment.as_deref().filter(|value| !value.is_empty()))
            .ok_or_else(|| MirrorError(
                "scope current-tab needs HERDR_TAB_ID or --tab (or pass --all / --herdr-workspace)".to_string(),
            ))?;
        panes.retain(|pane| pane.tab_id == tab_id);
    } else if scope == "workspace" {
        let environment = env::var("HERDR_WORKSPACE_ID").ok();
        let workspace_id = current_workspace_id
            .filter(|value| !value.is_empty())
            .or_else(|| environment.as_deref().filter(|value| !value.is_empty()))
            .ok_or_else(|| {
                MirrorError(
                    "scope workspace needs HERDR_WORKSPACE_ID or --herdr-workspace".to_string(),
                )
            })?;
        panes.retain(|pane| pane.workspace_id == workspace_id);
    }

    let mut grouped: HashMap<String, Vec<&Pane>> = HashMap::new();
    for pane in panes {
        let tab_id = if pane.tab_id.is_empty() {
            &pane.pane_id
        } else {
            &pane.tab_id
        };
        grouped.entry(tab_id.clone()).or_default().push(pane);
    }

    let mut ordered_tab_ids: Vec<String> = grouped.keys().cloned().collect();
    // Herdr lists tabs in the order it shows them. A tab keeps its `number` when
    // it moves, so the number does not tell the order.
    let position_by_tab: HashMap<&str, usize> = snapshot
        .tabs
        .iter()
        .enumerate()
        .map(|(position, tab)| (tab.tab_id.as_str(), position))
        .collect();
    ordered_tab_ids.sort_by_key(|tab_id| {
        let position = position_by_tab.get(tab_id.as_str()).copied();
        (position.unwrap_or(usize::MAX), tab_id.clone())
    });

    let mut desired = Vec::new();
    for (tab_index, tab_id) in ordered_tab_ids.iter().enumerate() {
        let mut members = grouped.remove(tab_id).unwrap_or_default();
        let tab = tabs_by_id.get(tab_id.as_str()).copied();
        let mut spec_by_id: HashMap<String, SplitSpec> = HashMap::new();
        let mut order: Vec<String> = Vec::new();
        if use_layout {
            if let Some(node) = tab_layout_node(snapshot, tab_id, &members) {
                let specs = specs_with_impose_fractions(&node);
                order = node.pane_ids_in_order().into_iter().take(1).collect();
                order.extend(specs.iter().map(|spec| spec.pane_id.clone()));
                spec_by_id = specs
                    .into_iter()
                    .map(|spec| (spec.pane_id.clone(), spec))
                    .collect();
            }
        }
        let order_index: HashMap<&str, usize> = order
            .iter()
            .enumerate()
            .map(|(index, pane_id)| (pane_id.as_str(), index))
            .collect();
        members.sort_by(|left, right| {
            match (
                order_index.get(left.pane_id.as_str()),
                order_index.get(right.pane_id.as_str()),
            ) {
                (Some(left_index), Some(right_index)) => left_index
                    .cmp(right_index)
                    .then_with(|| left.pane_id.cmp(&right.pane_id)),
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (None, None) => (!left.focused)
                    .cmp(&!right.focused)
                    .then_with(|| left.pane_id.cmp(&right.pane_id)),
            }
        });

        let zoomed_id = members
            .iter()
            .find(|pane| pane.focused && pane_is_zoomed(&pane.raw))
            .or_else(|| members.iter().find(|pane| pane_is_zoomed(&pane.raw)))
            .map(|pane| pane.pane_id.as_str());

        for (index, pane) in members.into_iter().enumerate() {
            let spec = spec_by_id.get(&pane.pane_id);
            let role = if index == 0 { "tab-root" } else { "split" };
            desired.push(DesiredMirror {
                pane_id: pane.pane_id.clone(),
                tab_id: tab_id.clone(),
                workspace_id: pane.workspace_id.clone(),
                title: truncate_chars(pane_title(pane, tab, role), 80),
                role: role.to_string(),
                split_direction: spec
                    .map(|value| value.direction.clone())
                    .unwrap_or_else(|| split_direction_for_index(index).to_string()),
                agent: pane.agent.clone(),
                agent_status: if pane.agent_status.is_empty() {
                    "unknown".to_string()
                } else {
                    pane.agent_status.clone()
                },
                split_ratio: spec.and_then(|value| value.ratio),
                split_from_pane_id: spec.map(|value| value.split_from_pane_id.clone()),
                tab_number: tab.and_then(|value| {
                    value
                        .raw
                        .get("number")
                        .cloned()
                        .filter(|raw| !raw.is_null())
                        .or_else(|| value.number.map(|number| json!(number)))
                }),
                tab_index: Some(tab_index as i64),
                focused: pane.focused,
                zoomed: zoomed_id == Some(pane.pane_id.as_str()),
                visible: zoomed_id.is_none() || zoomed_id == Some(pane.pane_id.as_str()),
            });
        }
    }
    Ok(desired)
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(value)) => *value,
        Some(Value::Number(value)) => value.as_f64().is_some_and(|value| value != 0.0),
        Some(Value::String(value)) => !value.is_empty(),
        Some(Value::Array(value)) => !value.is_empty(),
        Some(Value::Object(value)) => !value.is_empty(),
    }
}

fn python_repr_string(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut output = String::with_capacity(text.len() + 2);
    output.push(quote);
    for character in text.chars() {
        match character {
            '\\' => output.push_str("\\\\"),
            '\n' => output.push_str("\\n"),
            '\r' => output.push_str("\\r"),
            '\t' => output.push_str("\\t"),
            value if value == quote => {
                output.push('\\');
                output.push(value);
            }
            value if value.is_control() => {
                let code = value as u32;
                if code <= 0xff {
                    output.push_str(&format!("\\x{code:02x}"));
                } else if code <= 0xffff {
                    output.push_str(&format!("\\u{code:04x}"));
                } else {
                    output.push_str(&format!("\\U{code:08x}"));
                }
            }
            value => output.push(value),
        }
    }
    output.push(quote);
    output
}

fn python_repr(value: &Value) -> String {
    match value {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Number(value) => value.to_string(),
        Value::String(value) => python_repr_string(value),
        Value::Array(values) => format!(
            "[{}]",
            values
                .iter()
                .map(python_repr)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Value::Object(values) => format!(
            "{{{}}}",
            values
                .iter()
                .map(|(key, value)| format!("{}: {}", python_repr_string(key), python_repr(value)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

fn python_str(value: Option<&Value>) -> String {
    match value {
        None => "None".to_string(),
        Some(Value::String(value)) => value.clone(),
        Some(value) => python_repr(value),
    }
}

fn value_or_default_string(value: Option<&Value>, default: &str) -> String {
    if truthy(value) {
        python_str(value)
    } else {
        default.to_string()
    }
}

fn string_set(value: Option<&Value>) -> HashSet<String> {
    value
        .and_then(Value::as_array)
        .map(|values| {
            values
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn base_action(
    item: &DesiredMirror,
    op: &str,
    surface: Option<String>,
    reason: &str,
) -> MirrorAction {
    MirrorAction {
        op: op.to_string(),
        pane_id: item.pane_id.clone(),
        title: item.title.clone(),
        tab_id: item.tab_id.clone(),
        role: item.role.clone(),
        split_direction: item.split_direction.clone(),
        key: item.key(),
        surface_id: surface,
        split_from_surface_id: None,
        split_from_pane_id: item.split_from_pane_id.clone(),
        ratio: item.split_ratio,
        tab_index: item.tab_index,
        reason: reason.to_string(),
    }
}

fn python_numeric_equals(value: Option<&Value>, expected: f64) -> bool {
    match value {
        Some(Value::Bool(value)) => (if *value { 1.0 } else { 0.0 }) == expected,
        Some(Value::Number(value)) => value.as_f64() == Some(expected),
        _ => false,
    }
}

fn python_int(value: Option<&Value>) -> Option<i64> {
    match value {
        Some(Value::Bool(value)) => Some(i64::from(*value)),
        Some(Value::Number(value)) if value.is_i64() || value.is_u64() => value
            .as_i64()
            .or_else(|| value.as_u64().and_then(|raw| i64::try_from(raw).ok())),
        _ => None,
    }
}

/// Diff desired panes against the persisted mirror map (`plan_mirror`).
#[allow(clippy::too_many_arguments)]
pub fn plan_mirror(
    desired: &[DesiredMirror],
    existing: &Value,
    live_surface_ids: Option<&HashSet<String>>,
    prune: bool,
    sync_focus: bool,
    sync_order: bool,
    sync_ratios: bool,
    engine: Option<&Value>,
) -> MirrorPlan {
    let existing_mirrors = existing.as_object();
    let desired_ids: HashSet<&str> = desired.iter().map(|item| item.pane_id.as_str()).collect();
    let mut tab_root_surface: HashMap<String, String> = HashMap::new();
    let mut actions = Vec::new();
    let engine_hints = engine
        .and_then(Value::as_object)
        .filter(|value| !value.is_empty());
    let protected = string_set(engine_hints.and_then(|value| value.get("protected_pane_ids")));
    let engine_closed = string_set(engine_hints.and_then(|value| value.get("closed_pane_ids")));
    let engine_created = engine_hints.map(|value| string_set(value.get("created_pane_ids")));

    let mapped_surface = |pane_id: &str| -> Option<String> {
        let surface = viewer_surface(existing_mirrors?.get(pane_id)?)?;
        if live_surface_ids.is_some_and(|live| !live.contains(surface)) {
            None
        } else {
            Some(surface.to_string())
        }
    };

    let is_left = |pane_id: &str| existing_mirrors.is_some_and(|all| is_left(all.get(pane_id)));

    for item in desired {
        let surface = mapped_surface(&item.pane_id);
        let entry = existing_mirrors
            .and_then(|values| values.get(&item.pane_id))
            .and_then(Value::as_object);
        let prior_title = value_or_default_string(entry.and_then(|value| value.get("title")), "");
        let title_locked = truthy(entry.and_then(|value| value.get("title_lock")));
        if item.role == "tab-root" {
            if let Some(value) = surface.as_ref() {
                tab_root_surface.insert(item.tab_id.clone(), value.clone());
            }
        }
        if entry.is_some_and(|value| value.get("hidden") == Some(&json!(true))) {
            continue;
        }
        if let Some(surface) = surface {
            let is_renamed = !prior_title.is_empty() && prior_title != item.title;
            if is_renamed && !title_locked && !is_left(&item.pane_id) {
                actions.push(base_action(item, "rename", Some(surface), "title changed"));
            } else {
                actions.push(base_action(item, "keep", Some(surface), ""));
            }
            continue;
        }

        if let Some(created) = engine_created.as_ref() {
            if !created.contains(&item.pane_id) && !protected.contains(&item.pane_id) {
                continue;
            }
        }
        if item.role == "tab-root" {
            actions.push(base_action(
                item,
                "create_tab",
                None,
                "missing tab-root surface",
            ));
        } else {
            let mut action = base_action(item, "create_split", None, "missing split surface");
            action.split_from_surface_id = tab_root_surface.get(&item.tab_id).cloned();
            actions.push(action);
        }
    }

    if prune {
        let mut pane_ids: Vec<&String> = existing_mirrors
            .map(|values| values.keys().collect())
            .unwrap_or_default();
        pane_ids.sort();
        for pane_id in pane_ids {
            if desired_ids.contains(pane_id.as_str()) || protected.contains(pane_id) {
                continue;
            }
            let Some(entry) = existing_mirrors
                .and_then(|values| values.get(pane_id))
                .and_then(Value::as_object)
            else {
                continue;
            };
            if engine_hints.is_some() && !engine_closed.contains(pane_id) {
                continue;
            }
            actions.push(MirrorAction {
                op: "prune".to_string(),
                pane_id: pane_id.clone(),
                title: value_or_default_string(entry.get("title"), pane_id),
                tab_id: value_or_default_string(entry.get("tab_id"), ""),
                role: value_or_default_string(entry.get("role"), "split"),
                split_direction: "right".to_string(),
                key: value_or_default_string(entry.get("key"), &mirror_key_for_pane(pane_id)),
                // A surface that is gone can come back as the ref of a new one.
                surface_id: mapped_surface(pane_id),
                split_from_surface_id: None,
                split_from_pane_id: None,
                ratio: None,
                tab_index: None,
                reason: "herdr pane gone".to_string(),
            });
        }
    }

    let is_hidden_pane = |pane_id: &str| {
        existing_mirrors
            .and_then(|all| all.get(pane_id))
            .is_some_and(crate::layout_sync::is_hidden)
    };
    let ours = || {
        desired
            .iter()
            .filter(|item| !is_left(&item.pane_id) && !is_hidden_pane(&item.pane_id))
    };
    if sync_ratios {
        for item in ours() {
            let Some(ratio) = item.split_ratio.filter(|_| item.role == "split") else {
                continue;
            };
            let Some(surface) = mapped_surface(&item.pane_id) else {
                continue;
            };
            let prior = existing_mirrors
                .and_then(|values| values.get(&item.pane_id))
                .and_then(Value::as_object)
                .and_then(|value| value.get("split_ratio"));
            if !python_numeric_equals(prior, ratio) {
                actions.push(base_action(
                    item,
                    "set_ratio",
                    Some(surface),
                    "layout ratio",
                ));
            }
        }
    }

    if sync_order {
        for item in ours() {
            let Some(tab_index) = item.tab_index.filter(|_| item.role == "tab-root") else {
                continue;
            };
            let surface = mapped_surface(&item.pane_id);
            let prior = existing_mirrors
                .and_then(|values| values.get(&item.pane_id))
                .and_then(Value::as_object)
                .and_then(|value| python_int(value.get("tab_index")));
            if surface.is_some() && prior == Some(tab_index) {
                continue;
            }
            actions.push(base_action(item, "move_tab", surface, "herdr tab order"));
        }
    }

    if sync_focus {
        let focused = desired
            .iter()
            .find(|item| item.focused)
            .or_else(|| desired.iter().find(|item| item.zoomed));
        let prior_focused = existing_mirrors.and_then(|values| {
            values.iter().find_map(|(pane_id, entry)| {
                truthy(entry.as_object().and_then(|value| value.get("focused")))
                    .then_some(pane_id.as_str())
            })
        });
        let is_new = |item: &&DesiredMirror| {
            prior_focused != Some(item.pane_id.as_str())
                && !is_left(&item.pane_id)
                && !is_hidden_pane(&item.pane_id)
        };
        if let Some(item) = focused.filter(is_new) {
            actions.push(base_action(
                item,
                "focus",
                mapped_surface(&item.pane_id),
                "herdr focused pane",
            ));
        }
    }

    MirrorPlan {
        actions,
        scope: "current-tab".to_string(),
        desired_count: desired.len(),
    }
}

/// Parse cmux CLI JSON, tolerating a leading `OK` or other non-JSON lines.
pub fn parse_cmux_json(stdout: &str) -> Result<Option<Value>, serde_json::Error> {
    let text = stdout.trim();
    if text.is_empty() {
        return Ok(None);
    }
    match serde_json::from_str(text) {
        Ok(value) => Ok(Some(value)),
        Err(_) => {
            for line in text.lines().map(str::trim) {
                if line.starts_with('{') || line.starts_with('[') {
                    return serde_json::from_str(line).map(Some);
                }
            }
            Ok(None)
        }
    }
}

fn object_or_empty(value: Option<&Value>) -> Option<&Map<String, Value>> {
    value.and_then(Value::as_object)
}

fn sequence_len(value: Option<&Value>) -> usize {
    if !truthy(value) {
        return 0;
    }
    match value.unwrap() {
        Value::Array(values) => values.len(),
        Value::Object(values) => values.len(),
        Value::String(value) => value.chars().count(),
        _ => 0,
    }
}

fn string_sequence(value: Option<&Value>) -> Vec<String> {
    if !truthy(value) {
        return Vec::new();
    }
    value
        .and_then(Value::as_array)
        .map(|values| {
            values
                .iter()
                .map(|value| value.as_str().unwrap_or("").to_string())
                .collect()
        })
        .unwrap_or_default()
}

/// Says for every tab that stays without its viewer why.
pub fn list_left_tabs(left: Option<&Value>) -> Vec<String> {
    let tabs = left.and_then(Value::as_array).into_iter().flatten();
    tabs.map(|tab| {
        let (pane, reason) = (tab.get("pane_id"), tab.get("reason"));
        format!(
            "left as it is: the tab of {}: {}",
            python_str(pane),
            python_str(reason)
        )
    })
    .collect()
}

/// Render the human-readable mirror reconcile summary (`format_mirror_plan`).
pub fn format_mirror_plan(result: &Value) -> String {
    let result = result.as_object();
    let get = |key: &str| result.and_then(|value| value.get(key));
    if truthy(get("native_live"))
        || get("skipped_reason").and_then(Value::as_str) == Some("native_live")
    {
        let writer = value_or_default_string(get("writer"), "native");
        return format!(
            "herdr → cmux mirror  SKIPPED (native attachment live; writer={writer})  set CMUX_HERDR_FORCE_PLUGIN=1 to force plugin projection"
        );
    }

    if let Some(pid) = get("waits_for_pid").and_then(Value::as_i64) {
        return format!(
            "herdr → cmux mirror  SKIPPED (another cmux-herdr, process {pid}, writes to this workspace)"
        );
    }

    let plan = object_or_empty(get("plan"));
    let plan_get = |key: &str| plan.and_then(|value| value.get(key));
    let scope = python_str(get("scope"));
    let desired_count = get("desired_count")
        .map(|value| python_str(Some(value)))
        .unwrap_or_else(|| "0".to_string());
    let workspace = value_or_default_string(get("workspace"), "-");
    let mut first =
        format!("herdr → cmux mirror  scope={scope}  desired={desired_count}  cmux_ws={workspace}");
    if truthy(plan_get("dry_run")) {
        first.push_str("  DRY-RUN");
    }
    let created = string_sequence(plan_get("created"));
    let renamed = string_sequence(plan_get("renamed"));
    let pruned = string_sequence(plan_get("pruned"));
    let mut lines = vec![
        first,
        format!("  created {}: {}", created.len(), created.join(", ")),
        format!("  renamed {}: {}", renamed.len(), renamed.join(", ")),
        format!("  kept    {}", sequence_len(plan_get("kept"))),
        format!("  pruned  {}: {}", pruned.len(), pruned.join(", ")),
        format!("  ratios  {}", sequence_len(plan_get("ratios"))),
        format!("  moved   {}", sequence_len(plan_get("moved"))),
        format!("  focused {}", sequence_len(plan_get("focused"))),
    ];
    let restored = string_sequence(plan_get("restored"));
    if !restored.is_empty() {
        lines.push(format!(
            "  restored {}: {}",
            restored.len(),
            restored.join(", ")
        ));
    }
    let left = list_left_tabs(plan_get("left"));
    lines.extend(left.iter().map(|note| format!("  {note}")));
    if truthy(get("tmux_parity")) {
        lines[0].push_str("  tmux-parity");
    }
    if let Some(live) = get("live")
        .and_then(Value::as_object)
        .filter(|value| !value.is_empty())
    {
        lines.push(format!(
            "  live    panels={} tabs={}",
            sequence_len(live.get("make_panel")),
            sequence_len(live.get("tabs")),
        ));
    }
    if let Some(engine) = get("engine").and_then(Value::as_object) {
        if engine
            .get("structure_changed_tabs")
            .is_some_and(|value| !value.is_null())
        {
            let changed = engine
                .get("structure_changed_tabs")
                .filter(|value| truthy(Some(value)));
            lines.push(format!(
                "  engine  structure_changed_tabs={} order_changed={}",
                changed.map_or_else(|| "[]".to_string(), |value| python_str(Some(value))),
                python_str(engine.get("order_changed")),
            ));
        }
    }
    let errors = plan_get("errors")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if !errors.is_empty() {
        lines.push(format!("  errors  {}", errors.len()));
        for error in errors.iter().take(12) {
            lines.push(format!("    {}", python_str(Some(error))));
        }
    }
    let actions = plan_get("actions")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if !actions.is_empty() {
        lines.push("  actions:".to_string());
        for action in actions.iter().take(40) {
            let action = action.as_object();
            let op = python_str(action.and_then(|value| value.get("op")));
            let pane_id = python_str(action.and_then(|value| value.get("pane_id")));
            let title = value_or_default_string(action.and_then(|value| value.get("title")), "");
            let reason = value_or_default_string(action.and_then(|value| value.get("reason")), "");
            lines.push(
                format!("    {op:<12} {pane_id}  {title}  {reason}")
                    .trim_end()
                    .to_string(),
            );
        }
    }
    lines.join("\n")
}

/// Engine reconciliation details consumed by mirror planning and apply.
#[derive(Debug, Clone)]
pub struct EngineReconcile {
    pub created_pane_ids: Vec<String>,
    pub closed_pane_ids: Vec<String>,
    pub protected_pane_ids: Vec<String>,
    pub structure_changed_tabs: Vec<String>,
    pub ordered_tab_ids: Vec<String>,
    pub order_changed: bool,
    pub states: HashMap<String, WindowMirrorState>,
    pub windows: Vec<HerdrWindow>,
}

impl EngineReconcile {
    pub fn planner_hints(&self) -> Value {
        json!({
            "created_pane_ids": self.created_pane_ids,
            "closed_pane_ids": self.closed_pane_ids,
            "protected_pane_ids": self.protected_pane_ids,
            "structure_changed_tabs": self.structure_changed_tabs,
            "ordered_tab_ids": self.ordered_tab_ids,
            "order_changed": self.order_changed,
        })
    }
}

/// Convert a desired projection into engine windows (`build_herdr_windows`).
pub fn build_herdr_windows(snapshot: &Snapshot, desired: &[DesiredMirror]) -> Vec<HerdrWindow> {
    let mut by_tab: HashMap<&str, Vec<&DesiredMirror>> = HashMap::new();
    for item in desired {
        by_tab.entry(&item.tab_id).or_default().push(item);
    }
    let panes_by_id: HashMap<&str, &Pane> = snapshot
        .panes
        .iter()
        .filter(|pane| !pane.pane_id.is_empty())
        .map(|pane| (pane.pane_id.as_str(), pane))
        .collect();
    let mut windows = Vec::new();
    for (tab_id, items) in by_tab {
        let members: Vec<&Pane> = items
            .iter()
            .filter_map(|item| panes_by_id.get(item.pane_id.as_str()).copied())
            .collect();
        let node = tab_layout_node(snapshot, tab_id, &members).or_else(|| {
            let ordered: Vec<&str> = items.iter().map(|item| item.pane_id.as_str()).collect();
            match ordered.as_slice() {
                [] => None,
                [pane_id] => parse_layout(&json!({"pane_id": pane_id})),
                _ => parse_layout(&json!({
                    "horizontal": ordered.iter().map(|pane_id| json!({"pane_id": pane_id})).collect::<Vec<_>>()
                })),
            }
        });
        let Some(node) = node else { continue };
        let root = items
            .iter()
            .find(|item| item.role == "tab-root")
            .copied()
            .unwrap_or(items[0]);
        let zoomed = items.iter().find(|item| item.zoomed).copied();
        let active = items
            .iter()
            .find(|item| item.focused)
            .map(|item| item.pane_id.clone())
            .or_else(|| zoomed.map(|item| item.pane_id.clone()))
            .unwrap_or_else(|| root.pane_id.clone());
        let visible = zoomed.and_then(|item| parse_layout(&json!({"pane_id": item.pane_id})));
        windows.push(HerdrWindow::new(
            tab_id,
            &root.title,
            root.tab_index.unwrap_or(0),
            node,
            visible,
            zoomed.is_some(),
            Some(active),
        ));
    }
    windows
}

fn window_state_from_mirrors(
    tab_id: &str,
    window: &HerdrWindow,
    existing: &Value,
) -> Option<WindowMirrorState> {
    let mut surfaces = HashMap::new();
    let mut version = 0;
    for (pane_id, entry) in existing.as_object().into_iter().flatten() {
        let Some(entry) = entry.as_object() else {
            continue;
        };
        if value_or_default_string(entry.get("tab_id"), "") != tab_id {
            continue;
        }
        if let Some(surface) = entry
            .get("cmux_surface_id")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
        {
            surfaces.insert(pane_id.clone(), surface.to_string());
        }
        if let Some(raw_version) = python_int(entry.get("layout_structure_version")) {
            version = version.max(raw_version);
        }
    }
    if surfaces.is_empty() && version == 0 {
        return None;
    }
    Some(WindowMirrorState {
        tab_id: tab_id.to_string(),
        title: window.title.clone(),
        layout: window.layout.clone(),
        visible_layout: window.visible_layout.clone(),
        zoomed: window.zoomed,
        active_pane_id: window.active_pane_id.clone(),
        pane_ids: if surfaces.is_empty() {
            window.base_pane_ids()
        } else {
            surfaces.keys().cloned().collect()
        },
        layout_structure_version: version,
        surface_id_by_pane_id: surfaces,
    })
}

/// Run the pure engine for the desired projection (`reconcile_engine_for_desired`).
pub fn reconcile_engine_for_desired(
    snapshot: &Snapshot,
    desired: &[DesiredMirror],
    existing: &Value,
) -> EngineReconcile {
    let windows = build_herdr_windows(snapshot, desired);
    let mut created = Vec::new();
    let mut closed = Vec::new();
    let mut protected = HashSet::new();
    let mut changed = HashSet::new();
    let mut states = HashMap::new();
    for window in &windows {
        protected.extend(window.base_pane_ids());
        let previous = window_state_from_mirrors(&window.tab_id, window, existing);
        let (state, result) = engine::apply_window(window, previous.as_ref());
        created.extend(result.created_pane_ids);
        closed.extend(result.closed_pane_ids);
        if result.structure_changed {
            changed.insert(window.tab_id.clone());
        }
        states.insert(window.tab_id.clone(), state);
    }
    let mut previous_tabs: Vec<String> = existing
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(_, entry)| entry.as_object())
        .filter_map(|entry| entry.get("tab_id"))
        .filter(|value| truthy(Some(value)))
        .map(|value| python_str(Some(value)))
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    previous_tabs.sort();
    let session = engine::reconcile_session(&windows, &previous_tabs);
    let closed_tabs: HashSet<&str> = session.closed_tab_ids.iter().map(String::as_str).collect();
    for (pane_id, entry) in existing.as_object().into_iter().flatten() {
        let Some(entry) = entry.as_object() else {
            continue;
        };
        let tab_id = value_or_default_string(entry.get("tab_id"), "");
        if closed_tabs.contains(tab_id.as_str()) {
            closed.push(pane_id.clone());
        }
    }
    closed.sort();
    closed.dedup();
    let mut protected_pane_ids: Vec<String> = protected.into_iter().collect();
    protected_pane_ids.sort();
    let mut structure_changed_tabs: Vec<String> = changed.into_iter().collect();
    structure_changed_tabs.sort();
    EngineReconcile {
        created_pane_ids: created,
        closed_pane_ids: closed,
        protected_pane_ids,
        structure_changed_tabs,
        ordered_tab_ids: session.ordered_tab_ids,
        order_changed: session.order_changed,
        states,
        windows,
    }
}

/// Injectable cmux command seam used by the executor and focused tests.
pub trait CmuxRunner {
    fn run(&mut self, args: &[String], workspace: Option<&str>) -> Result<CmdOutput, MirrorError>;
}

pub struct SystemCmuxRunner;

impl CmuxRunner for SystemCmuxRunner {
    fn run(&mut self, args: &[String], workspace: Option<&str>) -> Result<CmdOutput, MirrorError> {
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        bridge::cmux_cmd(&refs, workspace).map_err(|error| MirrorError(error.to_string()))
    }
}

fn command_error(args: &[String], output: &CmdOutput) -> MirrorError {
    let detail = if !output.stderr.trim().is_empty() {
        output.stderr.trim().to_string()
    } else if !output.stdout.trim().is_empty() {
        output.stdout.trim().to_string()
    } else {
        output.returncode.to_string()
    };
    MirrorError(format!("cmux {} failed: {detail}", args.join(" ")))
}

/// Ask for UUIDs and refs. The option stands before the command: before 0.64.5 cmux
/// knew it only there.
pub(crate) fn with_both_ids(command: &str) -> [String; 3] {
    ["--id-format".into(), "both".into(), command.into()]
}

pub fn cmux_json_with<R: CmuxRunner>(
    runner: &mut R,
    args: &[String],
    workspace: Option<&str>,
) -> Result<Value, MirrorError> {
    let mut with_json = args.to_vec();
    if !with_json.iter().any(|arg| arg == "--json") {
        with_json.push("--json".to_string());
    }
    let output = runner.run(&with_json, workspace)?;
    if output.returncode == 0 {
        return read_reply(&output);
    }
    // Only a read may run again: it changes nothing, so a second one is safe.
    // A mutation whose answer was lost may already have run — respawn-pane that
    // timed out can still have started its viewer, and a second run would kill
    // it. What changes cmux is tried once; the error says the outcome is unknown.
    if !is_cmux_read(args) {
        return Err(command_error(&with_json, &output));
    }
    let output = runner.run(args, workspace)?;
    if output.returncode != 0 {
        return Err(command_error(args, &output));
    }
    read_reply(&output)
}

/// Run a command once. After a failure cmux may have carried it out all the same.
pub(crate) fn cmux_json_once<R: CmuxRunner>(
    runner: &mut R,
    args: &[String],
    workspace: Option<&str>,
) -> Result<Value, MirrorError> {
    let args = [args, &["--json".to_string()]].concat();
    let output = runner.run(&args, workspace)?;
    if output.returncode != 0 {
        return Err(command_error(&args, &output));
    }
    read_reply(&output)
}

fn read_reply(output: &CmdOutput) -> Result<Value, MirrorError> {
    match parse_cmux_json(&output.stdout).map_err(|error| MirrorError(error.to_string()))? {
        Some(parsed) => Ok(parsed),
        None => Ok(json!({"ok": true, "stdout": output.stdout.trim()})),
    }
}

/// The command only reads cmux. Everything that creates, changes or closes
/// something is a mutation whose repetition is not safe.
fn is_cmux_read(args: &[String]) -> bool {
    const READS: [&str; 7] = [
        "tree",
        "identify",
        "list-panes",
        "list-panels",
        "capabilities",
        "events",
        "ping",
    ];
    // rpc is never a pure read here: close and group changes go through it.
    args.iter().any(|arg| READS.contains(&arg.as_str())) && !args.iter().any(|arg| arg == "rpc")
}

pub fn cmux_json(args: &[String], workspace: Option<&str>) -> Result<Value, MirrorError> {
    cmux_json_with(&mut SystemCmuxRunner, args, workspace)
}

fn extract_cmux_id(payload: &Value, keys: &[&str]) -> Option<String> {
    if let Some(text) = payload
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        return Some(text.to_string());
    }
    let object = payload.as_object()?;
    for key in keys {
        if let Some(text) = object
            .get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
        {
            return Some(text.to_string());
        }
    }
    // Prefer caller / focused (cmux identify --json) before generic nests so a
    // nested shell never borrows unrelated global focus the way ssh-tmux /
    // TmuxCompatLaunchContext refuse to.
    for key in [
        "caller", "focused", "result", "payload", "surface", "pane", "terminal",
    ] {
        if let Some(found) = object
            .get(key)
            .and_then(|value| extract_cmux_id(value, keys))
        {
            return Some(found);
        }
    }
    None
}

/// Workspace ref from `cmux identify --json`, preferring caller then focused.
fn extract_identify_workspace(payload: &Value) -> Option<String> {
    const KEYS: &[&str] = &["workspace_ref", "workspace_id", "workspace"];
    let object = payload.as_object()?;
    if let Some(caller) = object.get("caller") {
        // Null: cmux does not know the surface. The focused workspace is no answer.
        return extract_cmux_id(caller, KEYS);
    }
    extract_cmux_id(payload, KEYS)
}

/// Resolve outer cmux workspace the way PLUGIN_DESIGN / AGENTS.md require:
/// explicit override → complete host fingerprint → parent binding →
/// `cmux identify --surface <CMUX_SURFACE_ID> --json` → validated env id.
/// Never probes bare focused workspace / random host when fingerprint pieces
/// are missing (matches cmux ssh-tmux launch-context fail-closed).
///
/// Does not persist bindings; callers that actually write as the plugin should
/// call [`remember_parent_workspace`] after the writer lease is claimed.
pub fn resolve_cmux_workspace_with<R: CmuxRunner>(
    runner: &mut R,
    env: &dyn state::HostEnv,
    explicit: Option<&str>,
) -> Option<String> {
    if let Some(workspace) = explicit.filter(|value| !value.is_empty()) {
        let fingerprint = state::collect_host_fingerprint(env);
        if !state::fingerprint_missing_fields(&fingerprint).is_empty() {
            eprintln!(
                "cmux-herdr: warning: incomplete host fingerprint with --workspace {}; association keys may collide across hosts",
                workspace
            );
        }
        return Some(workspace.to_string());
    }

    let fingerprint = state::collect_host_fingerprint(env);
    let missing = state::fingerprint_missing_fields(&fingerprint);
    if !missing.is_empty() {
        return None;
    }

    let stored = state::load_parent_binding(env, &fingerprint).or_else(|| {
        let association = state::load_association_map(env, &fingerprint);
        let workspace = association["cmux_workspace"].as_str();
        workspace.filter(|id| !id.is_empty()).map(str::to_string)
    });
    if stored.as_deref().is_some_and(viewers::is_uuid) {
        return stored;
    }
    // A stored ref can be from before a restart of cmux and name another workspace
    // now, so it is never used.
    let found = identify_workspace_with(runner, fingerprint.cmux_surface_id.as_deref()?);
    found.or_else(|| {
        // Validated env fallback: only after a complete fingerprint pins this host.
        // Never used alone — that was the stale nested-shell thrash class.
        env.var("CMUX_WORKSPACE_ID")
            .filter(|value| viewers::is_uuid(value))
    })
}

/// The workspace that this cmux surface is in now.
fn identify_workspace_with<R: CmuxRunner>(runner: &mut R, surface: &str) -> Option<String> {
    for args in [
        vec![
            "identify".to_string(),
            "--surface".into(),
            surface.into(),
            "--json".into(),
        ],
        vec!["identify".to_string(), "--surface".into(), surface.into()],
    ] {
        if let Ok(payload) = cmux_json_with(runner, &args, None) {
            if let Some(workspace) = extract_identify_workspace(&payload) {
                return Some(workspace);
            }
        }
    }
    None
}

/// Persist the resolved outer workspace for this host fingerprint. A short ref does not
/// replace a known UUID.
pub fn remember_parent_workspace(env: &dyn state::HostEnv, workspace: &str, uuid: Option<&str>) {
    let fingerprint = state::collect_host_fingerprint(env);
    let known = state::load_parent_binding(env, &fingerprint);
    if uuid.is_none() && known.as_deref().is_some_and(viewers::is_uuid) {
        return;
    }
    if state::fingerprint_missing_fields(&fingerprint).is_empty() {
        if let Err(error) = state::save_parent_binding(env, workspace, uuid, &fingerprint) {
            eprintln!("cmux-herdr: warning: could not persist parent binding: {error}");
        }
    }
}

fn create_terminal_with<R: CmuxRunner>(
    runner: &mut R,
    key: &str,
    name: &str,
    command: &str,
    workspace: Option<&str>,
    pane: Option<&str>,
) -> Result<Value, MirrorError> {
    let mut args = vec![
        "new-surface".to_string(),
        "--type".into(),
        "terminal".into(),
    ];
    if let Some(pane) = pane {
        args.extend(["--pane".into(), pane.into()]);
    }
    let payload = cmux_json_with(runner, &args, workspace)?;
    let surface = extract_cmux_id(&payload, &["surface_id", "surface_ref"]).ok_or_else(|| {
        MirrorError(format!(
            "new-surface returned no surface identity for {key}"
        ))
    })?;
    if let Err(error) = launch_surface_with(runner, &surface, name, command, workspace) {
        return match close_surface_with(runner, &surface, None, workspace) {
            Ok(_) => Err(error),
            Err(rollback) => Err(MirrorError(format!(
                "{error}; surface rollback failed: {rollback}"
            ))),
        };
    }
    Ok(json!({
        "cmux_surface_id": surface,
        "cmux_pane_id": extract_cmux_id(&payload, &["pane_id", "pane_ref"]),
        "payload": payload,
        "args": args,
    }))
}

pub(crate) fn launch_surface_with<R: CmuxRunner>(
    runner: &mut R,
    surface: &str,
    name: &str,
    command: &str,
    workspace: Option<&str>,
) -> Result<(), MirrorError> {
    rename_surface_with(runner, surface, name, workspace)?;
    cmux_json_with(
        runner,
        &[
            "respawn-pane".into(),
            "--surface".into(),
            surface.into(),
            "--command".into(),
            command.into(),
        ],
        workspace,
    )?;
    Ok(())
}

pub fn create_terminal(
    key: &str,
    name: &str,
    command: &str,
    workspace: Option<&str>,
    pane: Option<&str>,
) -> Result<Value, MirrorError> {
    create_terminal_with(&mut SystemCmuxRunner, key, name, command, workspace, pane)
}

fn split_pane_with<R: CmuxRunner>(
    runner: &mut R,
    from_surface: &str,
    direction: &str,
    workspace: Option<&str>,
) -> Result<Value, MirrorError> {
    if !matches!(direction, "left" | "right" | "up" | "down") {
        return Err(MirrorError(format!("invalid split direction: {direction}")));
    }
    let args = vec![
        "new-split".into(),
        direction.into(),
        "--surface".into(),
        from_surface.into(),
    ];
    let payload = cmux_json_with(runner, &args, workspace)?;
    Ok(json!({
        "cmux_surface_id": extract_cmux_id(&payload, &["surface_id", "surface_ref"]),
        "cmux_pane_id": extract_cmux_id(&payload, &["pane_id", "pane_ref"]),
        "payload": payload,
        "args": args,
    }))
}

pub fn split_pane(
    from_surface: &str,
    direction: &str,
    workspace: Option<&str>,
) -> Result<Value, MirrorError> {
    split_pane_with(&mut SystemCmuxRunner, from_surface, direction, workspace)
}

/// True when this cmux does not have the command at all, as opposed to a command
/// that ran and failed.
fn is_unknown_command(error: &MirrorError) -> bool {
    error.0.contains("Unknown command") || error.0.contains("unknown command")
}

fn rename_surface_with<R: CmuxRunner>(
    runner: &mut R,
    surface: &str,
    title: &str,
    workspace: Option<&str>,
) -> Result<(), MirrorError> {
    cmux_json_with(
        runner,
        &[
            "rename-tab".into(),
            "--surface".into(),
            surface.into(),
            format!("--title={title}"),
        ],
        workspace,
    )
    .map(drop)
}

pub fn rename_surface(
    surface: &str,
    title: &str,
    workspace: Option<&str>,
) -> Result<(), MirrorError> {
    rename_surface_with(&mut SystemCmuxRunner, surface, title, workspace)
}

/// Close a surface. With `viewer_of` only when it is still the viewer of that
/// Herdr pane: false when something else runs there, which stays open.
fn close_surface_with<R: CmuxRunner>(
    runner: &mut R,
    surface: &str,
    viewer_of: Option<&str>,
    workspace: Option<&str>,
) -> Result<bool, MirrorError> {
    // cmux closes an idle shell without asking, so look before the first call.
    if let Some(pane_id) = viewer_of {
        if !runs_viewer(runner, surface, pane_id, workspace)? {
            return Ok(false);
        }
    }
    let mut args = vec!["close-surface".into(), "--surface".into(), surface.into()];
    match cmux_json_with(runner, &args, workspace) {
        Err(error) if error.0.contains("confirmation_required") => {
            args.push("--force".into());
            cmux_json_with(runner, &args, workspace).map(|_| true)
        }
        result => result.map(|_| true),
    }
}

/// True when cmux started this surface as the viewer of that Herdr pane.
fn runs_viewer<R: CmuxRunner>(
    runner: &mut R,
    surface: &str,
    pane_id: &str,
    workspace: Option<&str>,
) -> Result<bool, MirrorError> {
    let args = with_both_ids("list-panels");
    let listing = cmux_json_with(runner, &args, workspace)?;
    let mut surfaces = listing["surfaces"].as_array().into_iter().flatten();
    Ok(surfaces
        .find(|row| has_cmux_id(row, surface))
        .and_then(|row| row["tmux_start_command"].as_str())
        .is_some_and(|command| shows_pane(command, pane_id)))
}

/// Bring the divider in front of `surface` to `ratio` and note that in its `viewer`.
/// False when cmux cannot place it yet or has another divider there, so that a later
/// run tries again.
fn set_split_ratio_with<R: CmuxRunner>(
    runner: &mut R,
    viewer: &mut Value,
    pane_id: &str,
    surface: &str,
    direction: &str,
    ratio: f64,
    workspace: Option<&str>,
) -> Result<bool, MirrorError> {
    // Herdr and cmux both stop a divider at these bounds.
    let mut target = ratio.clamp(0.1, 0.9);
    let read =
        |runner: &mut R, command: &str| cmux_json_with(runner, &with_both_ids(command), workspace);
    let listing = read(runner, "list-panes")?;
    let tree = read(runner, "tree")?;
    let is_horizontal = matches!(direction, "left" | "right");
    let Some(mut divider) = find_divider(&tree, &listing, surface)
        .filter(|divider| divider.is_horizontal == is_horizontal)
    else {
        return Ok(false);
    };
    divider.recall_move(viewer);
    for _ in 0..3 {
        // The snapshot this projection runs on can be old by now. The live
        // read is what keeps the write honest, so when it fails there is no
        // target the write may use: a failed read is no answer and no change.
        // False lets a later run try again.
        let Some(newest) = live_ratio(viewer, pane_id) else {
            return Ok(false);
        };
        target = newest.clamp(0.1, 0.9);
        let Some((points, args)) = divider.plan_move(target) else {
            break;
        };
        let reply = cmux_json_once(runner, &args, workspace)?;
        match divider.note_move(points, &reply) {
            Some(true) => {}
            Some(false) => break,
            // cmux applies a resize before it answers, so a reply without a
            // position is the answer that got lost, not a move that did not
            // happen. Take the target as where the divider is: a relative
            // resize is never sent again on a guess, because a second one
            // moves it twice as far.
            None => {
                divider.note_unconfirmed(viewer, target);
                return Ok(true);
            }
        }
    }
    divider.note_moved(viewer, target);
    Ok(true)
}

/// The ratio Herdr reports for the divider in front of `pane_id` right now,
/// or `None` when it cannot be read. A failed or empty read is no answer, not a
/// change.
fn live_ratio(viewer: &Value, pane_id: &str) -> Option<f64> {
    let tab_id = viewer["tab_id"].as_str()?;
    let snapshot = crate::bridge::fetch_snapshot(&mut crate::bridge::herdr_api()).ok()?;
    let tabs = layouts_by_tab_id(&snapshot.layouts);
    let tab = tabs.get(tab_id)?;
    crate::divider::split_before(tab, pane_id)?.ratio
}

/// Put the cmux tabs of the Herdr tabs in this order. A tab that a person moved
/// to another cmux pane stays there.
fn order_tabs_with<R: CmuxRunner>(
    runner: &mut R,
    surfaces: &[String],
    workspace: Option<&str>,
) -> Result<(), MirrorError> {
    let tree = cmux_json_with(runner, &with_both_ids("tree"), workspace)?;
    let mut panes = Vec::new();
    collect_cmux_panes(&tree, &mut panes);
    // cmux selects every tab it moves, so note what to select again afterwards.
    let mut selected = Vec::new();
    for pane in panes {
        let tabs: Vec<&Value> = pane.iter().collect();
        let wanted: Vec<&String> = surfaces
            .iter()
            .filter(|surface| tabs.iter().any(|tab| has_cmux_id(tab, surface)))
            .collect();
        let mut current = wanted.clone();
        current.sort_by_key(|surface| tabs.iter().position(|tab| has_cmux_id(tab, surface)));
        if current == wanted {
            continue;
        }
        for pair in wanted.windows(2) {
            let args = [
                "reorder-surface".into(),
                "--surface".into(),
                pair[1].clone(),
                "--after".into(),
                pair[0].clone(),
            ];
            cmux_json_with(runner, &args, workspace)?;
        }
        let chosen = tabs.iter().find(|tab| tab["selected"] == json!(true));
        selected.extend(chosen.and_then(|tab| tab["id"].as_str()));
    }
    if selected.is_empty() {
        return Ok(());
    }
    selected.extend(tree["active"]["surface_id"].as_str());
    for surface in selected {
        focus_surface_with(runner, surface, workspace)?;
    }
    Ok(())
}

/// The tabs of every cmux pane in a `tree` reply.
pub(crate) fn collect_cmux_panes<'a>(node: &'a Value, panes: &mut Vec<&'a Vec<Value>>) {
    match node {
        Value::Object(object) => {
            for (key, value) in object {
                match value.as_array() {
                    Some(surfaces) if key == "surfaces" => panes.push(surfaces),
                    _ => collect_cmux_panes(value, panes),
                }
            }
        }
        Value::Array(values) => values
            .iter()
            .for_each(|value| collect_cmux_panes(value, panes)),
        _ => {}
    }
}

fn has_cmux_id(node: &Value, id: &str) -> bool {
    ["id", "ref"]
        .iter()
        .any(|key| node.get(key).and_then(Value::as_str) == Some(id))
}

/// True when a person looks at this workspace, or cmux cannot tell. Choosing a tab
/// in another workspace would pull them over to it, so a failed call means no.
fn is_workspace_shown<R: CmuxRunner>(runner: &mut R, workspace: Option<&str>) -> bool {
    let args = with_both_ids("identify");
    let payload = match cmux_json_with(runner, &args, workspace) {
        Ok(payload) => payload,
        Err(error) => return is_unknown_command(&error),
    };
    // An index cannot be compared, so it counts as shown.
    let Some(workspace) = workspace.filter(|handle| handle.parse::<u64>().is_err()) else {
        return true;
    };
    let mut shown = ["workspace_id", "workspace_ref"]
        .iter()
        .filter_map(|key| payload["focused"][key].as_str())
        .peekable();
    shown.peek().is_none() || shown.any(|handle| handle.eq_ignore_ascii_case(workspace))
}

fn focus_surface_with<R: CmuxRunner>(
    runner: &mut R,
    surface: &str,
    workspace: Option<&str>,
) -> Result<(), MirrorError> {
    let args = ["focus-panel".into(), "--panel".into(), surface.into()];
    cmux_json_with(runner, &args, workspace).map(drop)
}

/// Give a person their place back after a command started in `surface`, which
/// cmux then focuses. `tab` is the tab that its pane showed before.
pub(crate) fn restore_focus_with<R: CmuxRunner>(
    runner: &mut R,
    surface: &str,
    focus_before: &HashSet<String>,
    tab: Option<&str>,
    workspace: Option<&str>,
) {
    let Some(previous) = focus_before.iter().next() else {
        return;
    };
    if focus_before.contains(surface) || !focused_surface_ids(runner, workspace).contains(surface) {
        return;
    }
    for surface in tab.into_iter().chain([previous.as_str()]) {
        // The viewer runs; a failure here must not lose track of it.
        let _ = focus_surface_with(runner, surface, workspace);
    }
}

pub(crate) fn collect_ids(node: &Value, found: &mut HashSet<String>) {
    match node {
        Value::Object(object) => {
            for (key, value) in object {
                if matches!(
                    key.as_str(),
                    "surface_id" | "surface_ref" | "id" | "ref" | "terminal_id" | "pane_id"
                ) {
                    if let Some(text) = value.as_str().filter(|text| !text.is_empty()) {
                        found.insert(text.to_string());
                    }
                } else {
                    collect_ids(value, found);
                }
            }
        }
        Value::Array(values) => values.iter().for_each(|value| collect_ids(value, found)),
        _ => {}
    }
}

pub fn load_mirrors() -> Value {
    let fingerprint = state::collect_host_fingerprint(&SystemEnv);
    state::load_association_map(&SystemEnv, &fingerprint)
        .get("mirrors")
        .filter(|value| value.is_object())
        .cloned()
        .unwrap_or_else(|| json!({}))
}

pub fn save_mirrors(mirrors: &Value, workspace: Option<&str>) -> Result<(), MirrorError> {
    let fingerprint = state::collect_host_fingerprint(&SystemEnv);
    let mut association = state::load_association_map(&SystemEnv, &fingerprint);
    association["mirrors"] = mirrors
        .as_object()
        .cloned()
        .map(Value::Object)
        .unwrap_or_else(|| json!({}));
    if let Some(fields) = association.as_object_mut() {
        fields.remove(EMPTY_SINCE);
    }
    if let Some(workspace) = workspace.filter(|value| !value.is_empty()) {
        let is_uuid = viewers::is_uuid(workspace);
        association[if is_uuid {
            "cmux_workspace_uuid"
        } else {
            "cmux_workspace"
        }] = json!(workspace);
    }
    state::save_association_map(&SystemEnv, &association, &fingerprint)
        .map_err(|error| MirrorError(error.to_string()))
}

pub fn size_authority_path() -> PathBuf {
    let fingerprint = state::collect_host_fingerprint(&SystemEnv);
    state::state_dir(&SystemEnv).join(format!(
        "size-authority-{}",
        state::parent_key(&fingerprint)
    ))
}

pub fn write_size_authority(pane_id: Option<&str>) -> Result<(), MirrorError> {
    let path = size_authority_path();
    if pane_id.is_none_or(|value| value.is_empty()) {
        return match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(MirrorError(error.to_string())),
        };
    }
    let directory = state::state_dir(&SystemEnv);
    fs::create_dir_all(&directory).map_err(|error| MirrorError(error.to_string()))?;
    let temporary = path.with_extension("tmp");
    fs::write(&temporary, format!("{}\n", pane_id.unwrap().trim()))
        .map_err(|error| MirrorError(error.to_string()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&temporary, fs::Permissions::from_mode(0o600))
            .map_err(|error| MirrorError(error.to_string()))?;
    }
    fs::rename(temporary, path).map_err(|error| MirrorError(error.to_string()))
}

pub fn read_size_authority() -> Option<String> {
    fs::read_to_string(size_authority_path())
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

pub(crate) fn attach_command(pane_id: &str) -> String {
    attach_argv(pane_id)
        .iter()
        .map(|arg| bridge::shell_quote(arg))
        .collect::<Vec<_>>()
        .join(" ")
}

/// A cmux surface has no Herdr environment, so the viewer brings its server and a
/// PATH with `herdr` along. `env` instead of `--socket`, because the `cmux-herdr` on
/// PATH can be older than this one.
fn attach_argv(pane_id: &str) -> Vec<String> {
    let executable = bridge::which("cmux-herdr")
        .or_else(|| {
            std::env::current_exe()
                .ok()
                .map(|path| path.to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| "cmux-herdr".to_string());
    let mut argv = vec![
        "/usr/bin/env".to_string(),
        format!("PATH={}", bridge::shorten_path()),
    ];
    if let Some(socket) = viewer_socket() {
        argv.push(format!("HERDR_SOCKET_PATH={}", socket.display()));
    }
    argv.extend([executable, "attach-pane".to_string(), pane_id.to_string()]);
    argv
}

/// The server that a viewer gets along, or `None` for Herdr's default server.
pub(crate) fn viewer_socket() -> Option<PathBuf> {
    let socket = env::var_os("HERDR_SOCKET_PATH").filter(|path| !path.is_empty())?;
    Some(std::path::absolute(&socket).unwrap_or(socket.into()))
}

/// True when cmux shows something else in this tab than our viewer. The tab stays in
/// the record, but the plugin does not touch it.
fn is_left(entry: Option<&Value>) -> bool {
    entry.is_some_and(|entry| entry["is_left"] == true)
}

/// Viewers of 0.8.0 were started without their server and show the default one.
fn lacks_server(entry: Option<&Value>) -> bool {
    entry.is_some_and(|entry| entry["herdr_socket"].is_null())
        && viewer_socket().is_some_and(|socket| socket != crate::live::default_socket_path())
}

fn action_json(action: &MirrorAction) -> Value {
    json!({
        "op": action.op,
        "pane_id": action.pane_id,
        "title": action.title,
        "tab_id": action.tab_id,
        "role": action.role,
        "reason": action.reason,
        "split_direction": action.split_direction,
        "ratio": action.ratio,
        "tab_index": action.tab_index,
    })
}

fn now_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0)
}

/// The cmux pane that holds the mirrored tabs now, and the tab it shows. Stored
/// pane ids can be from before a restart of cmux, which then quietly uses the
/// focused pane.
fn find_tab_pane<R: CmuxRunner>(
    runner: &mut R,
    mirrors: &Map<String, Value>,
    workspace: Option<&str>,
) -> Option<(String, Option<String>)> {
    let roots: Vec<&str> = mirrors
        .values()
        .filter(|entry| entry["role"] == "tab-root")
        .filter_map(viewer_surface)
        .collect();
    if roots.is_empty() {
        return None;
    }
    let args = with_both_ids("tree");
    let tree = cmux_json_with(runner, &args, workspace).ok()?;
    let mut panes = Vec::new();
    collect_cmux_panes(&tree, &mut panes);
    let tabs = panes.into_iter().find(|tabs| {
        tabs.iter()
            .any(|tab| roots.iter().any(|root| has_cmux_id(tab, root)))
    })?;
    let shown = tabs.iter().find(|tab| tab["selected"] == json!(true));
    let shown = shown.and_then(|tab| tab["id"].as_str());
    Some((
        tabs[0]["pane_id"].as_str()?.to_string(),
        shown.map(str::to_string),
    ))
}

/// The surfaces of the planned tab roots in Herdr's tab order.
fn root_surfaces(plan: &MirrorPlan, mirrors: &Map<String, Value>) -> Vec<String> {
    let mut roots: Vec<&MirrorAction> = plan
        .actions
        .iter()
        .filter(|action| {
            action.role == "tab-root"
                && !is_left(mirrors.get(&action.pane_id))
                && !mirrors
                    .get(&action.pane_id)
                    .is_some_and(crate::layout_sync::is_hidden)
        })
        .filter(|action| matches!(action.op.as_str(), "keep" | "rename" | "create_tab"))
        .collect();
    roots.sort_by_key(|action| action.tab_index);
    roots
        .iter()
        .filter_map(|action| viewer_surface(mirrors.get(&action.pane_id)?))
        .map(str::to_string)
        .collect()
}

/// Note which viewer has the focus, so that a later click on another one counts.
fn note_focus(mirrors: &mut Map<String, Value>, focused: Option<&str>) {
    for (pane_id, entry) in mirrors {
        if let Some(entry) = entry.as_object_mut() {
            entry.insert("focused".into(), json!(Some(pane_id.as_str()) == focused));
        }
    }
}

/// Start the viewer in this surface again, now with its server.
fn restart_viewer_with<R: CmuxRunner>(
    runner: &mut R,
    surface: &str,
    action: &MirrorAction,
    workspace: Option<&str>,
) -> Result<(), MirrorError> {
    if !runs_viewer(runner, surface, &action.pane_id, workspace)? {
        return Err(MirrorError(
            "this viewer does not know its Herdr server; close its cmux tab to get a new one"
                .into(),
        ));
    }
    let focus_before = focused_surface_ids(runner, workspace);
    let command = attach_command(&action.pane_id);
    launch_surface_with(runner, surface, &action.title, &command, workspace)?;
    restore_focus_with(runner, surface, &focus_before, None, workspace);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn apply_mirror_plan_with<R: CmuxRunner>(
    plan: &MirrorPlan,
    existing: &Value,
    workspace: Option<&str>,
    dry_run: bool,
    log: bool,
    mut engine_states: Option<&mut HashMap<String, WindowMirrorState>>,
    runner: &mut R,
    persist: bool,
) -> Result<Value, MirrorError> {
    let mut mirrors = Map::new();
    for (pane_id, entry) in existing.as_object().into_iter().flatten() {
        if let Some(entry) = entry.as_object() {
            mirrors.insert(pane_id.clone(), Value::Object(entry.clone()));
        }
    }
    let mut created = Vec::new();
    let mut renamed = Vec::new();
    let mut pruned = Vec::new();
    let mut kept = Vec::new();
    let mut ratios = Vec::new();
    let mut moved = Vec::new();
    let mut focused = Vec::new();
    let mut errors = Vec::new();
    let mut is_shown = None;
    let mut tab_order: Option<Result<(), MirrorError>> = None;
    let mut tab_root_surface = HashMap::new();
    for entry in mirrors.values() {
        if entry.get("role").and_then(Value::as_str) == Some("tab-root") {
            if let Some(surface) = viewer_surface(entry) {
                tab_root_surface.insert(
                    value_or_default_string(entry.get("tab_id"), ""),
                    surface.to_string(),
                );
            }
        }
    }

    // A person in a terminal of their own keeps the focus there. Ask now: closing
    // the viewer of a gone pane can leave the focus anywhere.
    let is_in_viewer = !dry_run && plan.actions.iter().any(|action| action.op == "focus") && {
        let ids = focused_surface_ids(runner, workspace);
        let ours = mirrors.values().filter(|entry| !is_left(Some(entry)));
        let mut surfaces = ours.filter_map(viewer_surface);
        surfaces.any(|surface| ids.contains(surface))
    };

    for action in &plan.actions {
        if !dry_run && matches!(action.op.as_str(), "keep" | "rename") {
            if let Some(entry) = mirrors.get_mut(&action.pane_id) {
                // The next pane takes over when Herdr closes the first one of a tab.
                entry["role"] = json!(action.role);
                entry["tab_id"] = json!(action.tab_id);
            }
            if let (Some(surface), true) = (
                &action.surface_id,
                lacks_server(mirrors.get(&action.pane_id)),
            ) {
                let restarted = restart_viewer_with(runner, surface, action, workspace);
                match restarted {
                    Ok(()) => {
                        mirrors[&action.pane_id]["herdr_socket"] = json!(viewer_socket());
                        // As for a new viewer: cmux moved the focus in a hidden workspace.
                        if !*is_shown.get_or_insert_with(|| is_workspace_shown(runner, workspace)) {
                            note_focus(&mut mirrors, None);
                        }
                    }
                    Err(error) => errors.push(format!("restart {}: {error}", action.pane_id)),
                }
            }
        }
        if action.op == "keep" {
            kept.push(action.pane_id.clone());
            if action.role == "tab-root" {
                if let Some(surface) = &action.surface_id {
                    tab_root_surface.insert(action.tab_id.clone(), surface.clone());
                }
            }
            continue;
        }
        if dry_run {
            continue;
        }
        // Wait with these until the workspace is in front; the next run plans them again.
        if matches!(action.op.as_str(), "move_tab" | "focus")
            && !*is_shown.get_or_insert_with(|| is_workspace_shown(runner, workspace))
        {
            continue;
        }
        let outcome: Result<(), MirrorError> = (|| {
            match action.op.as_str() {
                "rename" => {
                    if let Some(surface) = action.surface_id.as_deref() {
                        rename_surface_with(runner, surface, &action.title, workspace)?;
                        mirrors
                            .entry(action.pane_id.clone())
                            .or_insert_with(|| json!({}))["title"] = json!(action.title);
                        renamed.push(action.pane_id.clone());
                    }
                }
                "prune" => {
                    let is_closed = match action.surface_id.as_deref() {
                        Some(surface) => {
                            close_surface_with(runner, surface, Some(&action.pane_id), workspace)?
                        }
                        None => true,
                    };
                    mirrors.remove(&action.pane_id);
                    if !is_closed {
                        return Err(MirrorError(
                            "its cmux tab no longer runs the viewer and stays open".into(),
                        ));
                    }
                    pruned.push(action.pane_id.clone());
                }
                "set_ratio" => {
                    if let (Some(surface), Some(ratio)) =
                        (action.surface_id.as_deref(), action.ratio)
                    {
                        let direction = &action.split_direction;
                        let viewer = mirrors
                            .entry(action.pane_id.clone())
                            .or_insert_with(|| json!({}));
                        if set_split_ratio_with(
                            runner,
                            viewer,
                            &action.pane_id,
                            surface,
                            direction,
                            ratio,
                            workspace,
                        )? {
                            ratios.push(action.pane_id.clone());
                        }
                    }
                }
                "move_tab" => {
                    if let Some(index) = action.tab_index {
                        let surface = action.surface_id.clone().or_else(|| {
                            let entry = mirrors.get(&action.pane_id)?;
                            viewer_surface(entry).map(str::to_string)
                        });
                        if surface.is_some() {
                            // One pass sorts every tab, also the ones that kept their index.
                            let order = tab_order.get_or_insert_with(|| {
                                let surfaces = root_surfaces(plan, &mirrors);
                                order_tabs_with(runner, &surfaces, workspace)
                            });
                            order.clone()?;
                            mirrors
                                .entry(action.pane_id.clone())
                                .or_insert_with(|| json!({}))["tab_index"] = json!(index);
                            moved.push(action.pane_id.clone());
                        }
                    }
                }
                "focus" => {
                    let surface = action.surface_id.clone().or_else(|| {
                        let entry = mirrors.get(&action.pane_id)?;
                        viewer_surface(entry).map(str::to_string)
                    });
                    let Some(surface) = surface else {
                        return Ok(());
                    };
                    if is_in_viewer {
                        focus_surface_with(runner, &surface, workspace)?;
                        focused.push(action.pane_id.clone());
                    }
                    note_focus(&mut mirrors, Some(&action.pane_id));
                }
                "create_tab" | "create_split" => {
                    let command = attach_command(&action.pane_id);
                    let focus_before = focused_surface_ids(runner, workspace);
                    let mut shown_tab = None;
                    let mut created_info = if action.op == "create_split" {
                        let split_from = action
                            .split_from_pane_id
                            .as_ref()
                            .and_then(|pane_id| viewer_surface(mirrors.get(pane_id)?))
                            .map(str::to_string)
                            .or_else(|| action.split_from_surface_id.clone())
                            .or_else(|| tab_root_surface.get(&action.tab_id).cloned());
                        let Some(split_from) = split_from else {
                            return Err(MirrorError(
                                "no split-from surface (refusing orphan-tab fallback)".to_string(),
                            ));
                        };
                        let split = split_pane_with(
                            runner,
                            &split_from,
                            &action.split_direction,
                            workspace,
                        )
                        .map_err(|error| {
                            MirrorError(format!("{error} (refusing orphan-tab fallback)"))
                        })?;
                        // new-split already creates a terminal surface. Launch there rather
                        // than leaking an empty surface and adding another tab to its pane.
                        let surface = split.get("cmux_surface_id").and_then(Value::as_str)
                            .filter(|surface| !surface.is_empty() && *surface != split_from)
                            .ok_or_else(|| MirrorError("split returned no distinct surface; refusing untargeted launch".into()))?;
                        if let Err(error) =
                            launch_surface_with(runner, surface, &action.title, &command, workspace)
                        {
                            if let Err(rollback) =
                                close_surface_with(runner, surface, None, workspace)
                            {
                                return Err(MirrorError(format!(
                                    "{error}; split rollback failed: {rollback}"
                                )));
                            }
                            return Err(error);
                        }
                        split
                    } else {
                        // Next to the other tabs, not in whatever pane has the focus.
                        let pane = find_tab_pane(runner, &mirrors, workspace);
                        let (pane, tab) = pane.unzip();
                        shown_tab = tab.flatten();
                        create_terminal_with(
                            runner,
                            &action.key,
                            &action.title,
                            &command,
                            workspace,
                            pane.as_deref(),
                        )?
                    };
                    let surface = created_info
                        .get_mut("cmux_surface_id")
                        .and_then(|value| value.as_str())
                        .map(str::to_string);
                    if *is_shown.get_or_insert_with(|| is_workspace_shown(runner, workspace)) {
                        if let Some(surface) = surface.as_deref() {
                            let tab = shown_tab.as_deref();
                            restore_focus_with(runner, surface, &focus_before, tab, workspace);
                        }
                    } else {
                        // Choosing a tab here would pull a person over, so a later run
                        // brings the focus back to the right viewer.
                        note_focus(&mut mirrors, None);
                    }
                    if action.role == "tab-root" {
                        if let Some(surface) = surface.as_deref() {
                            tab_root_surface.insert(action.tab_id.clone(), surface.to_string());
                        }
                    }
                    mirrors.insert(action.pane_id.clone(), json!({
                        "pane_id": action.pane_id,
                        "tab_id": action.tab_id,
                        "role": action.role,
                        "title": action.title,
                        "key": action.key,
                        "cmux_surface_id": surface,
                        "cmux_pane_id": created_info.get("cmux_pane_id").cloned().unwrap_or(Value::Null),
                        "split_direction": action.split_direction,
                        "split_ratio": Value::Null,
                        "split_from_pane_id": action.split_from_pane_id,
                        // Only `move_tab` knows that cmux has the order; it waits in a hidden workspace.
                        "tab_index": Value::Null,
                        "focused": false,
                        "herdr_socket": viewer_socket(),
                        "updated_at": now_seconds(),
                    }));
                    if let Some(states) = engine_states.as_deref_mut() {
                        if let Some(state) = states.get_mut(&action.tab_id) {
                            mirrors.get_mut(&action.pane_id).unwrap()["layout_structure_version"] =
                                json!(state.layout_structure_version);
                            if let Some(surface) = surface.as_deref() {
                                state
                                    .surface_id_by_pane_id
                                    .insert(action.pane_id.clone(), surface.to_string());
                            }
                        }
                    }
                    if action.op == "create_split" {
                        if let (Some(surface), Some(ratio)) = (surface.as_deref(), action.ratio) {
                            let direction = &action.split_direction;
                            let viewer = mirrors.get_mut(&action.pane_id).unwrap();
                            match set_split_ratio_with(
                                runner,
                                viewer,
                                &action.pane_id,
                                surface,
                                direction,
                                ratio,
                                workspace,
                            ) {
                                Ok(true) => ratios.push(action.pane_id.clone()),
                                Ok(false) => {}
                                Err(error) => {
                                    errors.push(format!("set_ratio {}: {error}", action.pane_id))
                                }
                            }
                        }
                    }
                    created.push(action.pane_id.clone());
                }
                _ => {}
            }
            Ok(())
        })();
        if let Err(error) = outcome {
            errors.push(format!("{} {}: {error}", action.op, action.pane_id));
        }
    }

    if !dry_run {
        if let Some(states) = engine_states {
            for (pane_id, entry) in &mut mirrors {
                let Some(entry) = entry.as_object_mut() else {
                    continue;
                };
                let tab_id = value_or_default_string(entry.get("tab_id"), "");
                let Some(state) = states.get_mut(&tab_id) else {
                    continue;
                };
                entry.insert(
                    "layout_structure_version".into(),
                    json!(state.layout_structure_version),
                );
                if let Some(surface) = entry
                    .get("cmux_surface_id")
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
                {
                    state
                        .surface_id_by_pane_id
                        .insert(pane_id.clone(), surface.to_string());
                }
            }
        }
        if persist {
            save_mirrors(&Value::Object(mirrors.clone()), workspace)?;
        }
        if log {
            let summary = format!(
                "herdr mirror: created={} renamed={} kept={} pruned={} ratios={} moved={} focused={} errors={}",
                created.len(), renamed.len(), kept.len(), pruned.len(), ratios.len(), moved.len(), focused.len(), errors.len()
            );
            let _ = runner.run(&["log".to_string(), summary], workspace);
        }
    }
    Ok(json!({
        "created": created,
        "renamed": renamed,
        "kept": kept,
        "pruned": pruned,
        "ratios": ratios,
        "moved": moved,
        "focused": focused,
        "errors": errors,
        "dry_run": dry_run,
        "mirrors": mirrors,
        "actions": plan.actions.iter().map(action_json).collect::<Vec<_>>(),
    }))
}

fn fingerprint_json() -> Value {
    let fingerprint = state::collect_host_fingerprint(&SystemEnv);
    json!({
        "cmux_surface_id": fingerprint.cmux_surface_id,
        "herdr_socket_path": fingerprint.herdr_socket_path,
        "herdr_server_pid": fingerprint.herdr_server_pid,
        "herdr_workspace_id": fingerprint.herdr_workspace_id,
    })
}

pub fn resolve_cmux_workspace(explicit: Option<&str>) -> Option<String> {
    resolve_cmux_workspace_with(&mut SystemCmuxRunner, &SystemEnv, explicit)
}

/// Every id of the surface that has the focus in cmux, as UUID and as ref.
pub(crate) fn focused_surface_ids<R: CmuxRunner>(
    runner: &mut R,
    workspace: Option<&str>,
) -> HashSet<String> {
    let mut found = HashSet::new();
    for args in [vec!["--id-format", "both", "identify"], vec!["identify"]] {
        let args: Vec<String> = args.into_iter().map(str::to_string).collect();
        if let Ok(payload) = cmux_json_with(runner, &args, workspace) {
            // `caller` is the surface this command runs in, not the focused one.
            let focused = payload.get("focused").unwrap_or(&payload);
            for key in ["surface_id", "surface_ref", "focused_surface_id", "id"] {
                let id = focused.get(key).and_then(Value::as_str);
                found.extend(id.filter(|id| !id.is_empty()).map(str::to_string));
            }
            if !found.is_empty() {
                break;
            }
        }
    }
    found
}

fn sync_focus_from_cmux<R: CmuxRunner>(
    runner: &mut R,
    mirrors: &mut Value,
    workspace: Option<&str>,
) -> Result<(), MirrorError> {
    let focused = focused_surface_ids(runner, workspace);
    let Some(entries) = mirrors.as_object_mut() else {
        return Ok(());
    };
    let selected = entries.iter().find_map(|(pane_id, entry)| {
        viewer_surface(entry)
            .is_some_and(|surface| focused.contains(surface) && !is_left(Some(entry)))
            .then(|| (pane_id.clone(), truthy(entry.get("focused"))))
    });
    let Some((pane_id, already_focused)) = selected else {
        return Ok(());
    };
    if already_focused {
        return Ok(());
    }
    let mut api = bridge::herdr_api();
    bridge::herdr_rpc(&mut api, "pane.focus", json!({"pane_id": pane_id}))
        .map_err(|error| MirrorError(error.to_string()))?;
    for (other_id, entry) in entries.iter_mut() {
        if let Some(entry) = entry.as_object_mut() {
            entry.insert("focused".into(), json!(other_id == &pane_id));
        }
    }
    save_mirrors(mirrors, workspace)
}

fn status_keys_with<R: CmuxRunner>(runner: &mut R, workspace: &str) -> Vec<String> {
    let Ok(output) = runner.run(&["list-status".to_string()], Some(workspace)) else {
        return Vec::new();
    };
    if output.returncode != 0 {
        return Vec::new();
    }
    output
        .stdout
        .lines()
        .filter_map(|line| {
            line.split_once('=')
                .map(|(key, _)| key.trim())
                .filter(|key| key.starts_with("herdr:"))
                .map(str::to_string)
        })
        .collect()
}

fn sync_status_to_cmux<R: CmuxRunner>(
    runner: &mut R,
    snapshot: &Snapshot,
    workspace: &str,
    log: bool,
) -> Value {
    let tabs: HashMap<String, Tab> = snapshot
        .tabs
        .iter()
        .map(|tab| (tab.tab_id.clone(), tab.clone()))
        .collect();
    let fingerprint = state::collect_host_fingerprint(&SystemEnv);
    let prior_state = state::load_association_map(&SystemEnv, &fingerprint);
    let previous = prior_state.get("panes").unwrap_or(&Value::Null);
    let mut panes: Vec<&Pane> = snapshot
        .panes
        .iter()
        .filter(|pane| pane.agent.as_ref().is_some_and(|agent| !agent.is_empty()))
        .collect();
    if panes.is_empty() {
        panes = snapshot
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
    let mut applied = Vec::new();
    let mut errors = Vec::new();
    let mut desired = HashSet::new();
    let mut write_meta = Map::new();
    for pane in &panes {
        let key = pane.status_key();
        desired.insert(key.clone());
        let prior = state::prior_for_pane(pane, previous);
        let payload = crate::status::status_write_payload(pane, Some(&tabs), Some(prior));
        let args = vec![
            "set-status".to_string(),
            key.clone(),
            payload["value"].as_str().unwrap_or("").to_string(),
            "--icon".to_string(),
            payload["icon"].as_str().unwrap_or("").to_string(),
            "--priority".to_string(),
            payload["priority"].as_i64().unwrap_or(0).to_string(),
        ];
        match runner.run(&args, Some(workspace)) {
            Ok(output) if output.returncode == 0 => {
                applied.push(key);
                write_meta.insert(
                    pane.pane_id.clone(),
                    json!({
                        "last_status_value": payload["value"],
                        "last_icon": payload["icon"],
                        "last_color": null,
                        "last_priority": payload["priority"],
                    }),
                );
            }
            Ok(output) => errors.push(command_error(&args, &output).to_string()),
            Err(error) => errors.push(error.to_string()),
        }
    }
    let mut stale = Vec::new();
    for key in status_keys_with(runner, workspace) {
        if desired.contains(&key) || snapshot.panes.is_empty() {
            continue;
        }
        if runner
            .run(&["clear-status".to_string(), key.clone()], Some(workspace))
            .is_ok_and(|output| output.returncode == 0)
        {
            stale.push(key);
        }
    }
    let associations =
        state::update_association_map(&SystemEnv, snapshot, None, Some(&Value::Object(write_meta)))
            .unwrap_or(Value::Null);
    let summary = format!("herdr sync: {} panes → cmux ws={workspace}", applied.len());
    if log {
        let _ = runner.run(&["log".to_string(), summary.clone()], Some(workspace));
    }
    json!({
        "workspace": workspace,
        "applied": applied,
        "skipped_unchanged": [],
        "stale_cleared": stale,
        "errors": errors,
        "summary": summary,
        "pane_count": snapshot.panes.len(),
        "agent_count": panes.len(),
        "associations": associations,
        "host_fingerprint_key": state::parent_key(&fingerprint),
        "writer": "plugin",
        "native_live": false,
    })
}

fn live_report(windows: &[HerdrWindow]) -> Result<Value, MirrorError> {
    let host = crate::live::apply_live_windows(windows, None, true).map_err(MirrorError)?;
    let tabs: Vec<String> = host.windows.keys().cloned().collect();
    let make_panel: Vec<String> = host
        .windows
        .values()
        .flat_map(|window| window.surfaces.keys().cloned())
        .collect();
    Ok(json!({
        "tabs": tabs,
        "make_panel": make_panel,
        "pane_surfaces": host.pane_surfaces(),
        "pane_grids": host.pane_grids(),
        "defaults_open": host.defaults_open,
        "ops": host.log,
    }))
}

pub fn plugin_command_compatibility() -> Result<(), MirrorError> {
    for (command, required) in [
        ("new-split", "--surface"),
        ("new-surface", "--pane"),
        ("respawn-pane", "--command"),
        ("rename-tab", "--surface"),
    ] {
        let output = bridge::run_cmd(&["cmux", command, "--help"], Duration::from_secs(5), None)
            .map_err(|error| {
                MirrorError(format!("cmux compat: unsupported ({command}: {error})"))
            })?;
        if output.returncode != 0
            || !output.stdout.contains(&format!("Usage: cmux {command}"))
            || !output.stdout.contains(required)
        {
            return Err(MirrorError(format!(
                "cmux compat: unsupported (requires {command} {required})"
            )));
        }
    }
    Ok(())
}

/// Every Herdr tab has a pane, so an answer without panes is a failed read unless
/// it lists no tabs and no workspaces either. Even then Herdr may not have its
/// session back yet: viewers close only when a later run reads the same again,
/// with no pane seen in between.
fn confirm_empty_herdr() -> Result<(), MirrorError> {
    let fingerprint = state::collect_host_fingerprint(&SystemEnv);
    let mut association = state::load_association_map(&SystemEnv, &fingerprint);
    if association["mirrors"] == json!({}) {
        return Ok(());
    }
    let answer = bridge::herdr_api()
        .call("session.snapshot", json!({}), true)
        .map_err(|error| MirrorError(error.to_string()))?
        .result;
    let lists = answer.get("snapshot").unwrap_or(&answer);
    if ["panes", "tabs", "workspaces"]
        .iter()
        .any(|key| lists[key] != json!([]))
    {
        return Err(MirrorError(
            "Herdr gave no usable list of its panes; no viewer was closed".into(),
        ));
    }
    let now = now_seconds();
    let age = now - association[EMPTY_SINCE].as_f64().unwrap_or(0.0);
    if (1.0..=600.0).contains(&age) {
        return Ok(());
    }
    if !(0.0..1.0).contains(&age) {
        association[EMPTY_SINCE] = json!(now);
        state::save_association_map(&SystemEnv, &association, &fingerprint)
            .map_err(|error| MirrorError(error.to_string()))?;
    }
    Err(MirrorError(
        "Herdr has no panes; the viewers close when the next run finds the same".into(),
    ))
}

/// Only the panes whose viewer the plugin knows, for `restore`.
pub const RECORDED_SCOPE: &str = "recorded";
const TAB_RETURN_PAUSE: Duration = Duration::from_secs(2);

/// Read the workspace that `resolve_cmux_workspace` found. What is stored can be
/// from before a restart of cmux, or name a workspace that was closed since.
fn open_workspace<R: CmuxRunner>(
    runner: &mut R,
    explicit: Option<&str>,
    stored: Option<String>,
) -> Result<(String, viewers::Listing), MirrorError> {
    let stored = stored.unwrap_or_default();
    let error = match viewers::read_listing(runner, Some(&stored)) {
        Ok(listing) => return Ok((stored, listing)),
        Err(error) => error,
    };
    let other = explicit
        .map(str::to_string)
        .or_else(|| identify_host_workspace(runner))
        .filter(|other| *other != stored && viewers::is_not_found(&error))
        .ok_or(error)?;
    let listing = viewers::read_listing(runner, Some(&other))?;
    Ok((other, listing))
}

fn identify_host_workspace<R: CmuxRunner>(runner: &mut R) -> Option<String> {
    let fingerprint = state::collect_host_fingerprint(&SystemEnv);
    identify_workspace_with(runner, fingerprint.cmux_surface_id.as_deref()?)
}

fn remember_workspace(
    explicit: Option<&str>,
    listing: &viewers::Listing,
) -> Result<(), MirrorError> {
    let fingerprint = state::collect_host_fingerprint(&SystemEnv);
    let (uuid, reference) = (&listing.workspace_uuid, &listing.workspace_ref);
    remember_parent_workspace(&SystemEnv, reference, Some(uuid));
    let mut association = state::load_association_map(&SystemEnv, &fingerprint);
    association["cmux_workspace"] = json!(reference);
    association["cmux_workspace_uuid"] = json!(uuid);
    association["requested_workspace"] = json!(explicit);
    state::save_association_map(&SystemEnv, &association, &fingerprint)
        .map_err(|error| MirrorError(error.to_string()))
}

/// What happened to the tabs that came back from a restart of cmux as plain shells.
#[derive(Default)]
struct RestoredViewers {
    pane_ids: Vec<String>,
    /// Tabs that stay as they are, each with the reason.
    left: Vec<Value>,
    /// A program runs in one of them and may end soon.
    has_waiting: bool,
    /// The Herdr panes of tabs where an error said nothing about the tab.
    unsure_pane_ids: Vec<String>,
}

impl RestoredViewers {
    fn report(self, applied: &mut Value) {
        if !self.pane_ids.is_empty() {
            applied["restored"] = json!(self.pane_ids);
        }
        if !self.left.is_empty() {
            applied["left"] = json!(self.left);
        }
    }
}

/// Start the viewers again in the tabs that the plugin created, where cmux shows
/// nothing but an idle shell after a restart.
fn restore_viewers_with<R: CmuxRunner>(
    runner: &mut R,
    emptied: &[viewers::EmptiedTab],
    entries: &mut Map<String, Value>,
    others: &[Value],
    is_asked_for: bool,
    retried: &[String],
    workspace: Option<&str>,
) -> RestoredViewers {
    let mut result = RestoredViewers::default();
    if emptied.is_empty() {
        return result;
    }
    let boot_id = viewers::read_boot_id(runner);
    let is_shown = is_workspace_shown(runner, workspace);
    let mut finder = ShellFinder::default();
    for tab in emptied {
        let (item, surface) = (tab.item, &tab.uuid);
        let entry = entries.get_mut(&item.pane_id).expect("it was found there");
        if let Ok(Some(boot_id)) = &boot_id {
            viewers::share_notes(entry, item, others, boot_id);
        }
        // A tab tried again after an error counts as asked for, but what a person
        // typed there since is kept: the request was minutes ago.
        let is_asked = is_asked_for || retried.contains(&item.pane_id);
        let outcome = find_obstacle(
            runner,
            &mut finder,
            tab,
            entry,
            &boot_id,
            is_asked,
            !is_asked_for,
        );
        if let (Err(refusal), Ok(Some(boot_id))) = (&outcome, &boot_id) {
            if refusal.is_program {
                viewers::note_refusal(entry, boot_id, handoff::now_ms());
                result.has_waiting = true;
            }
        }
        let outcome = outcome.and_then(|()| {
            let title = if truthy(entry.get("title_lock")) {
                value_or_default_string(entry.get("title"), &item.title)
            } else {
                item.title.clone()
            };
            let focus_before = focused_surface_ids(runner, workspace);
            let command = attach_command(&item.pane_id);
            launch_surface_with(runner, surface, &title, &command, workspace)
                .map_err(|error| Refusal::unsure(error.to_string()))?;
            entry["title"] = json!(title);
            if is_shown {
                restore_focus_with(runner, surface, &focus_before, None, workspace);
            }
            Ok(())
        });
        match outcome {
            Ok(()) => {
                entry["cmux_boot_id"] = json!(boot_id.as_ref().ok());
                entry["herdr_socket"] = json!(viewer_socket());
                entry["refused"] = Value::Null;
                entry["is_left"] = json!(false);
                if !is_shown {
                    // As for a new viewer: cmux moved the focus in a hidden workspace.
                    note_focus(entries, None);
                }
                result.pane_ids.push(item.pane_id.clone());
            }
            Err(refusal) => {
                if refusal.is_unsure {
                    result.unsure_pane_ids.push(item.pane_id.clone());
                }
                result.left.push(json!({
                    "pane_id": item.pane_id, "cmux_surface_uuid": surface, "reason": refusal.reason,
                }));
            }
        }
    }
    result
}

/// `Err` says why the viewer of this tab does not start again.
fn find_obstacle<R: CmuxRunner>(
    runner: &mut R,
    finder: &mut ShellFinder,
    tab: &viewers::EmptiedTab,
    entry: &Value,
    boot_id: &Result<Option<String>, MirrorError>,
    is_asked_for: bool,
    keeps_typed: bool,
) -> Result<(), Refusal> {
    let refuse = |reason: &str| Err(Refusal::new(reason));
    let boot_id = boot_id.as_ref().map_err(|error| {
        Refusal::unsure(format!(
            "cmux does not say whether it was restarted ({error})"
        ))
    })?;
    match (entry["cmux_boot_id"].as_str(), boot_id.as_deref()) {
        (Some(before), Some(now)) if before == now => {
            return refuse(
                "the viewer there ended while cmux ran on; close the tab to get a new one",
            );
        }
        (Some(_), Some(now)) => {
            if !is_asked_for && viewers::is_given_up(entry, now) {
                return refuse("it was in use for too long; `cmux-herdr restore` tries again");
            }
        }
        _ if !is_asked_for => {
            return refuse("nothing proves that a restart of cmux ended its viewer; `cmux-herdr restore` starts it again");
        }
        _ => {}
    }
    if !tab.has_shell {
        return refuse("cmux started a program of its own there");
    }
    finder.check_is_free(runner, &tab.uuid, keeps_typed)
}

/// Write the record, also the UUID of every viewer and the start of cmux that it
/// belongs to.
fn save_viewers(
    cmux: &mut ViewerWriter,
    mirrors: &mut Value,
    workspace: Option<&str>,
) -> Result<(), MirrorError> {
    // Without the lease this would overwrite what another process wrote.
    cmux.renew()?;
    save_mirrors(mirrors, workspace)?;
    let Some(entries) = mirrors.as_object_mut() else {
        return Ok(());
    };
    let is_noted = |entry: &Value| {
        entry["cmux_surface_uuid"].is_string() && entry.get("cmux_boot_id").is_some()
    };
    if entries.values().all(is_noted) {
        return Ok(());
    }
    let listing = viewers::read_listing(cmux, workspace)?;
    listing.refresh(entries);
    if listing.has_unstamped(entries) {
        // Without an answer the next run asks again.
        if let Ok(boot_id) = viewers::read_boot_id(cmux) {
            listing.stamp(entries, boot_id.as_deref());
        }
    }
    cmux.renew()?;
    save_mirrors(mirrors, workspace)
}

/// Bring the viewers of the recorded panes back into cmux. `None`: no record.
pub fn restore_viewers(snapshot: &Snapshot) -> Result<Option<Value>, MirrorError> {
    let fingerprint = state::collect_host_fingerprint(&SystemEnv);
    if load_mirrors().as_object().is_none_or(Map::is_empty)
        && state::load_other_mirrors(&SystemEnv, &fingerprint, None).is_empty()
    {
        return Ok(None);
    }
    let record = state::load_association_map(&SystemEnv, &fingerprint);
    let mut cmux = ViewerWriter::default();
    cmux.workspace_uuid = record["cmux_workspace_uuid"].as_str().map(str::to_string);
    let report = mirror_to_cmux_with_snapshot(
        snapshot,
        RECORDED_SCOPE,
        None,
        None,
        None,
        false,
        false,
        true,
        false,
        false,
        false,
        false,
        false,
        false,
        &mut cmux,
    )?;
    if !report["waits_for_pid"].is_null() {
        viewer_writer::request_restore(cmux.workspace_uuid.as_deref())
            .map_err(|error| MirrorError(format!("cannot ask the other cmux-herdr: {error}")))?;
    }
    let mut viewers = json!({"waits_for_pid": report["waits_for_pid"]});
    for key in ["restored", "created", "left", "errors"] {
        viewers[key] = report["plan"].get(key).cloned().unwrap_or(json!([]));
    }
    Ok(Some(viewers))
}

#[allow(clippy::too_many_arguments)]
pub fn mirror_to_cmux_with_snapshot(
    snapshot: &Snapshot,
    scope: &str,
    workspace: Option<&str>,
    herdr_workspace: Option<&str>,
    tab: Option<&str>,
    prune: bool,
    sync_status: bool,
    use_layout: bool,
    sync_focus: bool,
    sync_order: bool,
    sync_ratios: bool,
    tmux_parity: bool,
    dry_run: bool,
    log: bool,
    cmux: &mut ViewerWriter,
) -> Result<Value, MirrorError> {
    if is_attach_process() {
        return Err(MirrorError(format!(
            "refusing to nest mirror inside attach-pane ({ATTACH_ENV}={})",
            env::var(ATTACH_ENV).unwrap_or_default()
        )));
    }
    let fingerprint = state::collect_host_fingerprint(&SystemEnv);
    let key = state::parent_key(&fingerprint);
    let writer = handoff::writer_status(&key);
    let skip = |cmux: &ViewerWriter, workspace: Option<&str>| {
        let mirrors = load_mirrors();
        json!({
            "scope": scope,
            "workspace": workspace,
            "desired_count": 0,
            "tmux_parity": tmux_parity,
            "sync_focus": sync_focus,
            "sync_order": sync_order,
            "sync_ratios": sync_ratios,
            "plan": {
                "created": [], "renamed": [], "kept": [], "pruned": [], "ratios": [], "moved": [], "focused": [],
                "errors": [], "dry_run": dry_run, "mirrors": mirrors, "actions": []
            },
            "status_sync": Value::Null,
            "host_fingerprint": fingerprint_json(),
            "writer": writer["writer"],
            "native_live": writer["native_live"],
            "skipped_reason": "foreign_writer",
            "waits_for_pid": cmux.waits_for(),
        })
    };
    cmux.start_run();
    if writer["yields"].as_bool() == Some(true) {
        cmux.wait_for(&key);
        return Ok(skip(cmux, workspace));
    }
    if !dry_run {
        plugin_command_compatibility()?;
    }
    let (scope, prune, use_layout, sync_focus, sync_order, sync_ratios) = if tmux_parity {
        ("all", true, true, true, true, true)
    } else {
        (
            scope,
            prune,
            use_layout,
            sync_focus,
            sync_order,
            sync_ratios,
        )
    };
    if prune && !dry_run && snapshot.panes.is_empty() {
        confirm_empty_herdr()?;
    }
    let is_restore = scope == RECORDED_SCOPE;
    let wanted = if is_restore { "all" } else { scope };
    let mut desired = desired_mirrors(snapshot, wanted, tab, herdr_workspace, use_layout)?;
    let resolved_workspace = match &cmux.workspace_uuid {
        _ if dry_run => workspace.map(str::to_string),
        Some(uuid) => Some(uuid.clone()),
        None => resolve_cmux_workspace_with(cmux, &SystemEnv, workspace),
    };
    if !dry_run && resolved_workspace.is_none() {
        return Err(MirrorError(
            "could not resolve cmux workspace for mirror. Need CMUX_SURFACE_ID + HERDR_SOCKET_PATH (or --workspace); will not borrow bare focused workspace".to_string(),
        ));
    }
    let (resolved_workspace, listing) = if dry_run {
        (resolved_workspace, None)
    } else {
        let (found, listing) = open_workspace(cmux, workspace, resolved_workspace)?;
        cmux.workspace_uuid = Some(listing.workspace_uuid.clone());
        if !cmux.claim(&listing.workspace_uuid)? {
            return Ok(skip(cmux, Some(&found)));
        }
        (Some(found), Some(listing))
    };
    // Commands name the workspace by UUID: a ref can change under a slow run.
    let target = listing
        .as_ref()
        .map(|listing| listing.workspace_uuid.clone())
        .or_else(|| resolved_workspace.clone());
    let mut existing = load_mirrors();
    let mut restored = RestoredViewers::default();
    let mut live_ids = None;
    if let Some(mut listing) = listing {
        let others =
            state::load_other_mirrors(&SystemEnv, &fingerprint, Some(&listing.workspace_uuid));
        remember_workspace(workspace, &listing)?;
        let records: Vec<&Value> = std::iter::once(&existing).chain(&others).collect();
        if listing.misses_any(&records, &desired) {
            // Right after its start cmux may not have every tab back yet.
            std::thread::sleep(TAB_RETURN_PAUSE);
            listing = viewers::read_listing(cmux, target.as_deref())?;
        }
        let entries = existing
            .as_object_mut()
            .expect("load_mirrors gives an object");
        if is_restore {
            listing.recall(entries, &desired, &others);
            desired.retain(|item| {
                let entry = entries.get(&item.pane_id);
                entry.and_then(viewer_surface).is_some()
            });
        }
        listing.refresh(entries);
        listing.adopt(entries, &desired);
        listing.recall(entries, &desired, &others);
        listing.refresh(entries);
        if cmux.is_watch {
            // Under load one projection takes many seconds: a request that came
            // while it ran is carried out now, not by the next whole one.
            cmux.read_request();
        }
        let is_asked_for = is_restore || cmux.restore_asked_ms.is_some();
        let asked_ms = cmux.restore_asked_ms;
        let retried = cmux.retried_panes().to_vec();
        restored = restore_viewers_with(
            cmux,
            &listing.find_emptied(entries, &desired),
            entries,
            &others,
            is_asked_for,
            &retried,
            target.as_deref(),
        );
        if is_asked_for {
            cmux.finish_request();
        }
        // Only the tabs where an error said nothing are tried again, at the next
        // full look: the others got their answer.
        cmux.note_unsure(&restored.unsure_pane_ids, asked_ms);
        if !dry_run && prune && !is_restore {
            // `watch` hides a viewer that was closed by hand instead of recreating it;
            // explicit `mirror` (without `watch`) or `watch --restore-hidden` clears `hidden`.
            let restore_hidden = cmux.restore_hidden || !cmux.is_watch;
            let boot_id = viewers::read_boot_id(cmux).ok().flatten();
            // The listing knows one workspace only, so a missing surface is a close
            // only when the whole of cmux does not have it either. That second read
            // runs just then, not in every round.
            let desired_ids: std::collections::HashSet<&str> =
                desired.iter().map(|item| item.pane_id.as_str()).collect();
            let misses = entries.iter().any(|(pane_id, entry)| {
                desired_ids.contains(pane_id.as_str())
                    && !crate::layout_sync::is_hidden(entry)
                    && entry["is_left"] != json!(true)
                    && viewer_surface(entry)
                        .is_some_and(|surface| !listing.live_ids.contains(surface))
            });
            let global_ids = misses
                .then(|| viewers::read_global_surface_ids(cmux).ok())
                .flatten()
                .unwrap_or_else(|| listing.live_ids.clone());
            crate::layout_sync::mark_hand_closed(
                entries,
                &desired,
                &listing,
                &global_ids,
                boot_id.as_deref(),
                restore_hidden,
            );
            cmux.restore_hidden = false;
        } else if !dry_run && (cmux.restore_hidden || !cmux.is_watch) {
            crate::layout_sync::clear_hidden(entries);
            cmux.restore_hidden = false;
        }
        for item in &desired {
            if let Some(entry) = entries.get_mut(&item.pane_id) {
                if let Some(pane) = snapshot.panes.iter().find(|p| p.pane_id == item.pane_id) {
                    if let Some(tid) = crate::layout_sync::pane_terminal_id(pane) {
                        if entry["terminal_id"].as_str() != Some(tid) {
                            // Herdr restarted / reused pane id, or an older version noted an
                            // order that cmux may not have: clear baseline tab_index so
                            // `plan_mirror` re-syncs Herdr's layout to cmux instead of treating
                            // stale cmux state as authoritative.
                            entry["tab_index"] = Value::Null;
                        }
                        entry["terminal_id"] = json!(tid);
                    }
                }
            }
        }
        cmux.has_left_tabs = restored.has_waiting;
        live_ids = Some(listing.live_ids);
    }
    let mut engine = reconcile_engine_for_desired(snapshot, &desired, &existing);
    let hints = engine.planner_hints();
    let mut plan = plan_mirror(
        &desired,
        &existing,
        live_ids.as_ref(),
        prune,
        sync_focus,
        sync_order,
        sync_ratios,
        Some(&hints),
    );
    plan.scope = scope.to_string();
    let mut applied = apply_mirror_plan_with(
        &plan,
        &existing,
        target.as_deref(),
        dry_run,
        log,
        Some(&mut engine.states),
        cmux,
        false,
    )?;
    if !dry_run {
        // Only what this run looked at: `mirror` may cover one tab, and an entry of another
        // tab must stay recognizable as noted by an older version or for a reused pane id.
        for item in &desired {
            let Some(pane) = snapshot.panes.iter().find(|p| p.pane_id == item.pane_id) else {
                continue;
            };
            let terminal_id = crate::layout_sync::pane_terminal_id(pane);
            let viewer = applied["mirrors"].get_mut(&pane.pane_id);
            if let (Some(terminal_id), Some(viewer)) = (terminal_id, viewer) {
                viewer["terminal_id"] = json!(terminal_id);
            }
        }
        save_viewers(cmux, &mut applied["mirrors"], target.as_deref())?;
        restored.report(&mut applied);
    }
    if sync_focus && !dry_run {
        // As long as cmux does not show the new Herdr focus, the old one there must
        // not undo it.
        let is_behind = plan.actions.iter().any(|action| action.op == "focus")
            && applied["focused"] == json!([]);
        if !is_behind {
            let synced = sync_focus_from_cmux(cmux, &mut applied["mirrors"], target.as_deref());
            if let (Err(error), Some(errors)) = (synced, applied["errors"].as_array_mut()) {
                errors.push(json!(format!("focus reverse: {error}")));
            }
        }
        let focused = applied["mirrors"]
            .as_object()
            .and_then(|mirrors| {
                mirrors.iter().find_map(|(pane_id, entry)| {
                    truthy(entry.get("focused")).then(|| pane_id.clone())
                })
            })
            .or_else(|| {
                desired
                    .iter()
                    .find(|item| item.focused)
                    .or_else(|| desired.first())
                    .map(|item| item.pane_id.clone())
            });
        write_size_authority(focused.as_deref())?;
    }
    let live = if tmux_parity {
        live_report(&engine.windows)?
    } else {
        Value::Null
    };
    let status_summary = if sync_status && !dry_run {
        target
            .as_deref()
            .map(|workspace| sync_status_to_cmux(cmux, snapshot, workspace, log))
            .unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    Ok(json!({
        "scope": scope,
        "workspace": resolved_workspace,
        "workspace_uuid": target.filter(|target| viewers::is_uuid(target)),
        "desired_count": desired.len(),
        "tmux_parity": tmux_parity,
        "sync_focus": sync_focus,
        "sync_order": sync_order,
        "sync_ratios": sync_ratios,
        "plan": applied,
        "status_sync": status_summary,
        "host_fingerprint": fingerprint_json(),
        "writer": writer["writer"],
        "native_live": false,
        "live": live,
        "engine": {
            "created_pane_ids": engine.created_pane_ids,
            "closed_pane_ids": engine.closed_pane_ids,
            "structure_changed_tabs": engine.structure_changed_tabs,
            "order_changed": engine.order_changed,
        },
    }))
}

#[allow(clippy::too_many_arguments)]
pub fn mirror_to_cmux(
    scope: &str,
    workspace: Option<&str>,
    herdr_workspace: Option<&str>,
    tab: Option<&str>,
    prune: bool,
    sync_status: bool,
    use_layout: bool,
    sync_focus: bool,
    sync_order: bool,
    sync_ratios: bool,
    tmux_parity: bool,
    dry_run: bool,
    log: bool,
    cmux: &mut ViewerWriter,
) -> Result<Value, MirrorError> {
    let mut api = bridge::herdr_api();
    let snapshot =
        bridge::fetch_snapshot(&mut api).map_err(|error| MirrorError(error.to_string()))?;
    mirror_to_cmux_with_snapshot(
        &snapshot,
        scope,
        workspace,
        herdr_workspace,
        tab,
        prune,
        sync_status,
        use_layout,
        sync_focus,
        sync_order,
        sync_ratios,
        tmux_parity,
        dry_run,
        log,
        cmux,
    )
}

/// What a viewer shows of its pane.
struct PaneView {
    /// Herdr gives every program a new terminal, also after a restart.
    terminal_id: Option<String>,
    text: String,
}

/// Look the pane up and read it. `None`: Herdr lists other panes, but not this
/// one. An error proves nothing about the pane.
fn view_pane(
    socket: &str,
    pane_id: &str,
    lines: i64,
    ansi: bool,
) -> Result<Option<PaneView>, String> {
    let Some(terminal_id) = find_terminal(socket, pane_id)? else {
        return Ok(None);
    };
    let text = read_pane_text(socket, pane_id, lines, ansi).map_err(|error| error.message)?;
    Ok(Some(PaneView { terminal_id, text }))
}

/// The API for this socket. When the plugin refuses the socket itself, the `herdr`
/// command asks the server.
fn viewer_api(socket: &str) -> HerdrApi<'static> {
    let api = HerdrApi::new(Some(socket.to_string()), ANSWER_TIMEOUT);
    if is_refused(socket) {
        api.with_cli_runner(&bridge::ProcessCliRunner)
    } else {
        api
    }
}

fn ask_herdr(socket: &str, method: &str, params: Value) -> Result<Value, SocketError> {
    if !is_refused(socket) {
        return request_once(socket, method, params);
    }
    let answer = viewer_api(socket).call(method, params, false);
    // The command prints the whole reply, also what is around the result.
    let result = |mut reply: Value| match reply.get_mut("result") {
        Some(result) => result.take(),
        None => reply,
    };
    let answer = answer.map(|outcome| result(outcome.result));
    answer.map_err(|error| {
        let mut refusal = SocketError::before_send(error.message);
        let is_gone = refusal.message.contains("pane_not_found");
        refusal.code = is_gone.then(|| "pane_not_found".to_string());
        refusal
    })
}

/// The terminal that runs in the pane now. The outer `None`: the pane is gone.
fn find_terminal(socket: &str, pane_id: &str) -> Result<Option<Option<String>>, String> {
    let refusal = match ask_herdr(socket, "pane.get", json!({"pane_id": pane_id})) {
        Ok(reply) => {
            return Ok(Some(
                reply["pane"]["terminal_id"].as_str().map(str::to_string),
            ))
        }
        Err(error) if error.code.as_deref() == Some("pane_not_found") => error.message,
        Err(error) => return Err(error.message),
    };
    let reply = ask_herdr(socket, "pane.list", json!({})).map_err(|error| error.message)?;
    let panes = reply["panes"].as_array().map_or(&[][..], Vec::as_slice);
    // A Herdr without any pane may have lost its session, or not loaded it yet.
    let is_proof = !panes.is_empty()
        && panes
            .iter()
            .all(|pane| pane["pane_id"].as_str().is_some_and(|id| id != pane_id));
    if is_proof {
        Ok(None)
    } else {
        Err(refusal)
    }
}

fn send_pane_text(socket: &str, pane_id: &str, text: &str) -> Result<(), MirrorError> {
    bridge::herdr_rpc(
        &mut viewer_api(socket),
        "pane.send_text",
        json!({"pane_id": pane_id, "text": text}),
    )
    .map(|_| ())
    .map_err(|error| MirrorError(error.to_string()))
}

fn read_pane_text(
    socket: &str,
    pane_id: &str,
    lines: i64,
    ansi: bool,
) -> Result<String, SocketError> {
    let params = json!({"pane_id": pane_id, "source": "recent", "lines": lines,
        "format": if ansi { "ansi" } else { "text" }});
    let by_command = |error| read_pane_text_by_command(pane_id, lines, ansi).map_err(|_| error);
    match request_once(socket, "pane.read", params) {
        // An empty text is a blank pane, not a failed read.
        Ok(payload) => Ok(extract_read_text(&payload)),
        // Herdr is there, but not with this answer: another version, or a text
        // that is too long for one line.
        Err(error)
            if error.message == OVERSIZED_LINE
                || error.stage == ErrorStage::Remote
                    && error.code.as_deref() != Some("pane_not_found") =>
        {
            by_command(error)
        }
        Err(error) if is_refused(socket) => by_command(error),
        Err(error) => Err(error),
    }
}

fn read_pane_text_by_command(pane_id: &str, lines: i64, ansi: bool) -> Result<String, MirrorError> {
    let lines_text = lines.to_string();
    let mut attempts = Vec::new();
    if ansi {
        attempts.push(vec![
            "pane",
            "read",
            pane_id,
            "--source",
            "recent-unwrapped",
            "--lines",
            &lines_text,
            "--ansi",
        ]);
        attempts.push(vec![
            "pane",
            "read",
            pane_id,
            "--source",
            "recent",
            "--lines",
            &lines_text,
            "--raw",
        ]);
    }
    attempts.push(vec![
        "pane",
        "read",
        pane_id,
        "--source",
        "recent-unwrapped",
        "--lines",
        &lines_text,
    ]);
    let mut last_error = None;
    for args in attempts {
        match bridge::herdr_json(&args) {
            Ok(payload) => {
                let text = extract_read_text(&payload);
                return if text.is_empty() {
                    serde_json::to_string_pretty(&payload)
                        .map_err(|error| MirrorError(error.to_string()))
                } else {
                    Ok(text)
                };
            }
            Err(error) => last_error = Some(error.to_string()),
        }
    }
    let output = bridge::run_cmd(
        &[
            "herdr",
            "pane",
            "read",
            pane_id,
            "--source",
            "recent-unwrapped",
            "--lines",
            &lines_text,
        ],
        Duration::from_secs(8),
        None,
    )
    .map_err(|error| MirrorError(error.to_string()))?;
    if output.returncode != 0 {
        let detail = if !output.stderr.trim().is_empty() {
            output.stderr.trim().to_string()
        } else if !output.stdout.trim().is_empty() {
            output.stdout.trim().to_string()
        } else {
            last_error.unwrap_or_else(|| format!("pane read failed for {pane_id}"))
        };
        return Err(MirrorError(detail));
    }
    Ok(output.stdout)
}

/// Wait up to `pause` for keys and add them to `typed`. False: the terminal is
/// gone.
fn read_typed_bytes(typed: &mut Vec<u8>, pause: Duration) -> io::Result<bool> {
    use rustix::event::{poll, PollFd, PollFlags};
    let stdin = io::stdin();
    let pause = pause.try_into().ok();
    let mut buffer = [0_u8; 16 * 1024];
    let read = match poll(&mut [PollFd::new(&stdin, PollFlags::IN)], pause.as_ref()) {
        Ok(0) => return Ok(true),
        Ok(_) => rustix::io::read(&stdin, &mut buffer),
        Err(error) => Err(error),
    };
    match read {
        Ok(size) => {
            typed.extend_from_slice(&buffer[..size]);
            Ok(size > 0)
        }
        Err(rustix::io::Errno::INTR) => Ok(true),
        Err(error) => Err(error.into()),
    }
}

/// Take the text out of `typed`. A character that arrived only in part stays
/// for the next read.
fn take_complete_text(typed: &mut Vec<u8>) -> String {
    let held = typed.utf8_chunks().last().map_or(0, |chunk| {
        let is_partial =
            std::str::from_utf8(chunk.invalid()).is_err_and(|error| error.error_len().is_none());
        if is_partial {
            chunk.invalid().len()
        } else {
            0
        }
    });
    let rest = typed.split_off(typed.len() - held);
    let text = String::from_utf8_lossy(typed).into_owned();
    *typed = rest;
    text
}

/// The terminal mode to go back to, for the signal handler.
static LINE_MODE: OnceLock<Termios> = OnceLock::new();

/// Ctrl-C ends the viewer at once, also while it waits for Herdr.
extern "C" fn leave_terminal(signal: i32) {
    unsafe extern "C" {
        fn _exit(code: i32) -> !;
    }
    // SAFETY: descriptor 0 stays open, and both calls are async-signal-safe.
    unsafe {
        if let Some(mode) = LINE_MODE.get() {
            let stdin = std::os::fd::BorrowedFd::borrow_raw(0);
            let _ = tcsetattr(stdin, OptionalActions::Now, mode);
        }
        _exit(128 + signal)
    }
}

/// Hands every key to the viewer at once, until it is dropped.
struct KeyMode;

impl KeyMode {
    fn enter() -> io::Result<Self> {
        unsafe extern "C" {
            fn signal(signal: i32, handler: extern "C" fn(i32)) -> usize;
        }
        let mut mode = tcgetattr(io::stdin())?;
        let _ = LINE_MODE.set(mode.clone());
        // Ctrl-C stays a signal. Enter stays a carriage return, as a program
        // in the pane expects it.
        mode.local_modes
            .remove(LocalModes::ICANON | LocalModes::ECHO | LocalModes::IEXTEN);
        mode.input_modes
            .remove(InputModes::ICRNL | InputModes::IXON);
        mode.special_codes[SpecialCodeIndex::VMIN] = 1;
        mode.special_codes[SpecialCodeIndex::VTIME] = 0;
        // SAFETY: the handler only makes async-signal-safe calls.
        unsafe {
            signal(2, leave_terminal);
            signal(15, leave_terminal);
        }
        tcsetattr(io::stdin(), OptionalActions::Now, &mode)?;
        Ok(Self)
    }
}

impl Drop for KeyMode {
    fn drop(&mut self) {
        if let Some(mode) = LINE_MODE.get() {
            let _ = tcsetattr(io::stdin(), OptionalActions::Now, mode);
        }
    }
}

/// Read and throw away every key until nobody types for a moment. What comes
/// after that was typed by a user who saw the pane. False: the terminal is gone.
fn discard_typed_bytes() -> io::Result<bool> {
    let mut typed = Vec::new();
    loop {
        if !read_typed_bytes(&mut typed, KEY_PAUSE)? {
            return Ok(false);
        }
        if typed.is_empty() {
            return Ok(true);
        }
        typed.clear();
    }
}

/// Note that an answer arrived just now. True when the one before it is so old that
/// the screen showed nothing of what happened since. The time between the requests
/// counts in the same 2 seconds: the computer can be too busy or asleep. The cutoff
/// is exactly 2 seconds from the last answer — it must never grow with the polling
/// interval, or keys typed blind would run long after what CHANGELOG promises.
fn note_answer(heard: &mut Instant) -> bool {
    let is_late = heard.elapsed() >= LATE_ANSWER;
    *heard = Instant::now();
    is_late
}

/// Look for the pane until Herdr gives an answer about it, and throw away every
/// key meanwhile. The outer `None`: the terminal of the viewer is gone.
fn wait_for_pane(
    socket: &str,
    pane_id: &str,
    lines: i64,
    ansi: bool,
    reads_keys: bool,
) -> io::Result<Option<Option<PaneView>>> {
    let (tell, told) = std::sync::mpsc::channel();
    let (socket, pane_id) = (socket.to_string(), pane_id.to_string());
    // Herdr can keep a request waiting, and the keys must not wait with it.
    std::thread::spawn(move || {
        let mut pause = FIRST_RETRY;
        loop {
            std::thread::sleep(pause);
            if let Ok(view) = view_pane(&socket, &pane_id, lines, ansi) {
                let _ = tell.send(view);
                return;
            }
            pause = (pause * 2).min(LAST_RETRY);
        }
    });
    let lost = |_| io::Error::other("the search for the pane ended");
    if !reads_keys {
        return told.recv().map(Some).map_err(lost);
    }
    loop {
        if !read_typed_bytes(&mut Vec::new(), KEY_PAUSE)? {
            return Ok(None);
        }
        match told.try_recv() {
            Ok(view) => return Ok(discard_typed_bytes()?.then_some(view)),
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                return Err(lost(std::sync::mpsc::RecvError))
            }
        }
    }
}

/// A workspace must not lose its last terminal if the viewer cannot start yet.
pub(crate) fn wait_for_machine<T, M>(
    mut connect: impl FnMut() -> Result<T, String>,
    mut machine: impl FnMut() -> Result<Option<M>, String>,
) -> Result<Option<T>, String> {
    use std::io::IsTerminal;
    let reads_keys = io::stdin().is_terminal();
    let _mode = reads_keys
        .then(KeyMode::enter)
        .transpose()
        .map_err(|error| error.to_string())?;
    let mut last = None;
    loop {
        match connect() {
            Ok(link) => return Ok(Some(link)),
            Err(reason) if last.as_ref() != Some(&reason) => {
                eprintln!("cmux-herdr: {reason} Typing is ignored. Trying again.");
                last = Some(reason);
            }
            Err(_) => {}
        }
        // A viewer ends when its machine is gone — never when it is away, and
        // never while the machine list itself cannot be read: a Herdr that
        // does not answer proves nothing about the machine behind it.
        match machine() {
            Ok(Some(_)) | Ok(None) => {}
            Err(_) => return Ok(None),
        }
        let until = Instant::now() + Duration::from_secs(1);
        if !reads_keys {
            std::thread::sleep(Duration::from_secs(1));
            continue;
        }
        while Instant::now() < until {
            if !read_typed_bytes(&mut Vec::new(), KEY_PAUSE).map_err(|error| error.to_string())? {
                return Ok(None);
            }
        }
    }
}

/// Show one pane and send it what the user types, until Herdr says that the pane
/// is gone or the user leaves. A Herdr that does not answer is waited for.
pub fn attach_pane_loop(
    socket: &str,
    pane_id: &str,
    interval: f64,
    lines: i64,
    send_input: bool,
    raw_tty: bool,
    ansi: bool,
) -> Result<i32, MirrorError> {
    use std::io::IsTerminal;
    env::set_var(ATTACH_ENV, pane_id);
    let failed = |error: io::Error| MirrorError(error.to_string());
    let reads_keys = send_input && io::stdin().is_terminal();
    let _mode = (raw_tty && reads_keys)
        .then(KeyMode::enter)
        .transpose()
        .map_err(failed)?;
    let pause = Duration::from_secs_f64(interval.max(0.05));
    let header = format!("cmux-herdr attach-pane {pane_id}  (Ctrl-C to detach this viewer; Herdr pane stays alive)\n");
    let mut stdout = io::stdout();
    let mut last: Option<String> = None;
    let mut typed = Vec::new();
    let mut notice = String::new();
    let mut terminal_id = None;
    // What waits here was typed for the shell that ran in this terminal before.
    if reads_keys && !discard_typed_bytes().map_err(failed)? {
        return Ok(0);
    }
    let mut heard = Instant::now();
    let mut answer = view_pane(socket, pane_id, lines, ansi);
    loop {
        let is_late = note_answer(&mut heard);
        if let Err(reason) = &answer {
            let ignored = if reads_keys {
                " Typing is ignored."
            } else {
                ""
            };
            writeln!(
                stdout,
                "\ncmux-herdr: offline, Herdr does not answer ({reason}).{ignored} Trying again until it is back."
            )
            .map_err(failed)?;
            typed.clear();
            let Some(view) =
                wait_for_pane(socket, pane_id, lines, ansi, reads_keys).map_err(failed)?
            else {
                return Ok(0);
            };
            notice = "Herdr answers again.\n".to_string();
            last = None;
            answer = Ok(view);
            heard = Instant::now();
        } else if is_late && reads_keys {
            typed.clear();
            if !discard_typed_bytes().map_err(failed)? {
                return Ok(0);
            }
            heard = Instant::now();
            // An error of Herdr stays on the screen.
            if !notice.starts_with('!') {
                notice = LATE_NOTICE.to_string();
                last = None;
            }
        }
        let Ok(Some(view)) = answer else {
            if reads_keys {
                // Keys meant for the pane must not reach the local shell.
                let _ = tcflush(io::stdin(), QueueSelector::IFlush);
            }
            writeln!(stdout, "\ncmux-herdr: pane {pane_id} is gone").map_err(failed)?;
            if env::var("CMUX_HERDR_KEEP_VIEWER").as_deref() == Ok("1") {
                // cmux closes the workspace when its last terminal exits. Keep
                // this terminal until machines watch can replace its viewer.
                stdout.flush().map_err(failed)?;
                if reads_keys {
                    while read_typed_bytes(&mut Vec::new(), KEY_PAUSE).map_err(failed)? {}
                } else {
                    loop {
                        std::thread::park();
                    }
                }
                return Ok(0);
            }
            return Ok(1);
        };
        if terminal_id.is_some() && terminal_id != view.terminal_id {
            notice = "Herdr was restarted: a new program runs in this pane.\n".to_string();
            last = None;
        }
        terminal_id = view.terminal_id;
        let text = view.text;
        let (chunk, full_redraw) = engine::output_delta(last.as_deref(), &text);
        if last.is_none() || full_redraw {
            let end = if text.ends_with('\n') { "" } else { "\n" };
            write!(stdout, "\x1b[H\x1b[2J{header}{notice}{text}{end}").map_err(failed)?;
        } else {
            write!(stdout, "{chunk}").map_err(failed)?;
        }
        stdout.flush().map_err(failed)?;
        last = Some(text);
        if !reads_keys {
            std::thread::sleep(pause);
        } else if !read_typed_bytes(&mut typed, pause).map_err(failed)? {
            return Ok(0);
        }
        let text = take_complete_text(&mut typed);
        if !text.is_empty() {
            // Herdr restarts faster than this loop turns, and gives the id of a
            // lost pane to another one.
            let found = find_terminal(socket, pane_id);
            let is_late = note_answer(&mut heard);
            match found {
                Ok(Some(found)) if found == terminal_id && !is_late => {}
                found => {
                    if is_late {
                        notice = LATE_NOTICE.to_string();
                        last = None;
                    }
                    typed.clear();
                    if found.is_ok() && !discard_typed_bytes().map_err(failed)? {
                        return Ok(0);
                    }
                    heard = Instant::now();
                    answer = match found {
                        Err(reason) => Err(reason),
                        Ok(_) => view_pane(socket, pane_id, lines, ansi),
                    };
                    continue;
                }
            }
            let sent = send_pane_text(socket, pane_id, &text);
            let is_late = note_answer(&mut heard);
            let outcome = match sent {
                Ok(()) if !is_late => String::new(),
                sent => {
                    // What was typed while Herdr did not answer was typed blind.
                    typed.clear();
                    if !discard_typed_bytes().map_err(failed)? {
                        return Ok(0);
                    }
                    heard = Instant::now();
                    sent.map_or_else(|error| format!("! {error}\n"), |()| LATE_NOTICE.to_string())
                }
            };
            if outcome != notice {
                notice = outcome;
                last = None;
            }
        }
        answer = match read_pane_text(socket, pane_id, lines, ansi) {
            Ok(text) => Ok(Some(PaneView {
                terminal_id: terminal_id.clone(),
                text,
            })),
            Err(error) if error.stage == ErrorStage::Remote => {
                view_pane(socket, pane_id, lines, ansi)
            }
            Err(error) => Err(error.message),
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::snapshot_from_session_payload;

    #[test]
    fn plan_views_preserve_action_order() {
        let plan = MirrorPlan {
            actions: vec![
                MirrorAction {
                    op: "create_tab".into(),
                    pane_id: "p1".into(),
                    title: "one".into(),
                    tab_id: "t".into(),
                    role: "tab-root".into(),
                    split_direction: "right".into(),
                    key: "k1".into(),
                    surface_id: None,
                    split_from_surface_id: None,
                    split_from_pane_id: None,
                    ratio: None,
                    tab_index: None,
                    reason: String::new(),
                },
                MirrorAction {
                    op: "create_split".into(),
                    pane_id: "p2".into(),
                    title: "two".into(),
                    tab_id: "t".into(),
                    role: "split".into(),
                    split_direction: "right".into(),
                    key: "k2".into(),
                    surface_id: None,
                    split_from_surface_id: None,
                    split_from_pane_id: None,
                    ratio: None,
                    tab_index: None,
                    reason: String::new(),
                },
            ],
            ..MirrorPlan::default()
        };
        assert_eq!(
            plan.creates()
                .iter()
                .map(|action| action.pane_id.as_str())
                .collect::<Vec<_>>(),
            vec!["p1", "p2"]
        );
    }

    #[test]
    fn desired_titles_truncate_by_unicode_scalar() {
        let title = "é".repeat(81);
        let snapshot = snapshot_from_session_payload(&json!({
            "panes": [{"pane_id": "p", "tab_id": "t", "workspace_id": "w"}],
            "tabs": [{"tab_id": "t", "workspace_id": "w", "label": title}],
        }))
        .unwrap();
        let desired = desired_mirrors(&snapshot, "all", None, None, false).unwrap();
        assert_eq!(desired[0].title.chars().count(), 80);
        assert!(desired[0].title.chars().all(|character| character == 'é'));
    }

    #[test]
    fn prune_order_is_sorted_not_map_insertion_order() {
        let plan = plan_mirror(
            &[],
            &json!({"z": {"cmux_surface_id": "sz"}, "a": {"cmux_surface_id": "sa"}}),
            None,
            true,
            false,
            false,
            false,
            None,
        );
        assert_eq!(
            plan.prunes()
                .iter()
                .map(|action| action.pane_id.as_str())
                .collect::<Vec<_>>(),
            vec!["a", "z"]
        );
    }

    #[test]
    fn malformed_json_candidate_propagates_decode_error() {
        assert!(parse_cmux_json("OK\n{broken").is_err());
        assert_eq!(parse_cmux_json("OK\nnoise").unwrap(), None);
    }
    #[derive(Default)]
    struct FakeCmuxRunner {
        replies: std::collections::VecDeque<Result<crate::bridge::CmdOutput, MirrorError>>,
        calls: Vec<Vec<String>>,
    }

    impl CmuxRunner for FakeCmuxRunner {
        fn run(
            &mut self,
            args: &[String],
            _workspace: Option<&str>,
        ) -> Result<crate::bridge::CmdOutput, MirrorError> {
            self.calls.push(args.to_vec());
            self.replies.pop_front().expect("fake cmux reply")
        }
    }

    fn command_output(code: i32, stdout: &str, stderr: &str) -> crate::bridge::CmdOutput {
        crate::bridge::CmdOutput {
            returncode: code,
            stdout: stdout.to_string(),
            stderr: stderr.to_string(),
        }
    }

    #[test]
    fn cmux_json_retries_without_json_flag() {
        let mut runner = FakeCmuxRunner::default();
        runner
            .replies
            .push_back(Ok(command_output(2, "", "unknown flag --json")));
        runner
            .replies
            .push_back(Ok(command_output(0, "OK\n{\"surface_id\":\"s1\"}\n", "")));
        let result =
            cmux_json_with(&mut runner, &["tree".to_string()], Some("workspace:1")).unwrap();
        assert_eq!(result["surface_id"], "s1");
        assert_eq!(
            runner.calls,
            vec![
                vec!["tree".to_string(), "--json".to_string()],
                vec!["tree".to_string()]
            ]
        );
    }

    #[test]
    fn cmux_json_propagates_malformed_json_candidate() {
        let mut runner = FakeCmuxRunner::default();
        runner
            .replies
            .push_back(Ok(command_output(0, "OK\n{broken", "")));
        assert!(cmux_json_with(&mut runner, &["tree".to_string()], None).is_err());
    }

    #[test]
    fn live_surface_collection_ignores_empty_identifiers() {
        let mut found = HashSet::new();
        collect_ids(
            &json!({"pane_id":"", "nested":[{"surface_id":""}]}),
            &mut found,
        );
        assert!(found.is_empty());
    }

    #[test]
    fn apply_split_failure_refuses_orphan_tab_fallback() {
        let desired = DesiredMirror {
            pane_id: "p2".into(),
            tab_id: "t".into(),
            workspace_id: "w".into(),
            title: "Child".into(),
            role: "split".into(),
            split_direction: "right".into(),
            agent: None,
            agent_status: "unknown".into(),
            split_ratio: None,
            split_from_pane_id: Some("p1".into()),
            tab_number: None,
            tab_index: Some(0),
            focused: false,
            zoomed: false,
            visible: true,
        };
        let plan = plan_mirror(
            &[desired],
            &json!({"p1": {"pane_id":"p1", "tab_id":"t", "role":"tab-root", "cmux_surface_id":"s1"}}),
            None,
            false,
            false,
            false,
            false,
            None,
        );
        let mut runner = FakeCmuxRunner::default();
        let focus = r#"{"focused":{"surface_id":"s1"}}"#;
        runner.replies.push_back(Ok(command_output(0, focus, "")));
        for _ in 0..2 {
            runner
                .replies
                .push_back(Ok(command_output(1, "", "split denied")));
        }
        let result = apply_mirror_plan_with(
            &plan,
            &json!({"p1": {"pane_id":"p1", "tab_id":"t", "role":"tab-root", "cmux_surface_id":"s1"}}),
            Some("workspace:1"), false, false, None, &mut runner, false,
        ).unwrap();
        assert_eq!(result["created"], json!([]));
        assert!(result["errors"][0]
            .as_str()
            .unwrap()
            .contains("refusing orphan-tab fallback"));
        assert!(runner.calls.iter().all(|args| args
            .iter()
            .any(|arg| arg == "identify" || arg == "new-split")));
    }

    fn two_pane_listing() -> &'static str {
        r#"{"workspace_id": "10000000-0000-4000-8000-000000000001", "workspace_ref": "workspace:1", "panes": [{"id": "20000000-0000-4000-8000-000000000001", "ref": "pane:1", "surface_ids": ["30000000-0000-4000-8000-000000000001"], "surface_refs": ["surface:1"], "pixel_frame": {"x": 0.0, "y": 0.0, "width": 600.0, "height": 800.0}}, {"id": "20000000-0000-4000-8000-000000000003", "ref": "pane:3", "surface_ids": ["30000000-0000-4000-8000-000000000003"], "surface_refs": ["surface:3"], "pixel_frame": {"x": 600.0, "y": 0.0, "width": 600.0, "height": 800.0}}], "container_frame": {"width": 1200.0, "height": 800.0}}"#
    }

    fn two_pane_tree() -> &'static str {
        r#"{"windows": [{"id": "00000000-0000-4000-8000-000000000001", "ref": "window:1", "workspaces": [{"id": "10000000-0000-4000-8000-000000000001", "ref": "workspace:1", "title": "test", "selected": true, "layout": {"direction": "horizontal", "split": 0.5, "children": [{"pane": {"id": "20000000-0000-4000-8000-000000000001", "ref": "pane:1"}}, {"pane": {"id": "20000000-0000-4000-8000-000000000003", "ref": "pane:3"}}]}, "panes": [{"id": "20000000-0000-4000-8000-000000000001", "ref": "pane:1", "surfaces": [{"id": "30000000-0000-4000-8000-000000000001", "ref": "surface:1", "title": "host", "type": "terminal", "selected": true, "pane_id": "20000000-0000-4000-8000-000000000001", "pane_ref": "pane:1"}]}, {"id": "20000000-0000-4000-8000-000000000003", "ref": "pane:3", "surfaces": [{"id": "30000000-0000-4000-8000-000000000003", "ref": "surface:3", "title": "w1:t1", "type": "terminal", "selected": true, "pane_id": "20000000-0000-4000-8000-000000000003", "pane_ref": "pane:3"}]}]}]}]}"#
    }

    #[test]
    fn a_move_inside_the_tolerance_is_not_planned() {
        // 0.005 on 1,200 points is six of them and still inside the
        // tolerance the design gives the divider: it is no change.
        let listing: Value = serde_json::from_str(two_pane_listing()).unwrap();
        let tree: Value = serde_json::from_str(two_pane_tree()).unwrap();
        let divider =
            crate::divider::find_divider(&tree, &listing, "surface:3").expect("a divider");
        assert!(divider.plan_move(0.5).is_none());
        assert!(divider.plan_move(0.505).is_none());
        assert!(divider.plan_move(0.495).is_none());
        assert!(divider.plan_move(0.52).is_some());
    }

    #[test]
    fn a_failed_live_read_aborts_the_resize() {
        // The projection starts with a ratio from before, and the live read
        // cannot confirm it: a failed read is no answer and no change, so the
        // resize must not run.
        let socket = std::env::temp_dir().join("cmux-herdr-no-such-herdr.sock");
        let _ = std::fs::remove_file(&socket);
        std::env::set_var("HERDR_SOCKET_PATH", &socket);
        let mut runner = FakeCmuxRunner::default();
        runner
            .replies
            .push_back(Ok(command_output(0, two_pane_listing(), "")));
        runner
            .replies
            .push_back(Ok(command_output(0, two_pane_tree(), "")));
        // What a resize would be answered with, so the write can run its
        // course and the assertion catches it.
        runner.replies.push_back(Ok(command_output(
            0,
            r#"{"old_divider_position": 0.5, "new_divider_position": 0.7}"#,
            "",
        )));
        let mut viewer = json!({"tab_id": "w1:t1"});
        let written = set_split_ratio_with(
            &mut runner,
            &mut viewer,
            "p2",
            "surface:3",
            "right",
            0.7,
            Some("workspace:1"),
        );
        assert_eq!(written.ok(), Some(false));
        assert!(
            runner
                .calls
                .iter()
                .all(|args| !args.iter().any(|arg| arg == "resize-pane")),
            "a resize ran on a failed read: {:?}",
            runner.calls
        );
        std::env::remove_var("HERDR_SOCKET_PATH");
    }

    // Swift CLI 829c6a: reject aliases/flags absent from actual dispatch.
    struct PinnedCmuxRunner {
        launched: Vec<String>,
        titles: Vec<String>,
    }
    impl CmuxRunner for PinnedCmuxRunner {
        fn run(
            &mut self,
            args: &[String],
            workspace: Option<&str>,
        ) -> Result<CmdOutput, MirrorError> {
            assert_eq!(workspace, Some("workspace:1"));
            let args: Vec<&str> = args
                .iter()
                .map(String::as_str)
                .filter(|arg| *arg != "--json")
                .collect();
            let payload = match args.as_slice() {
                ["new-split", "down", "--surface", "surface:1"] => {
                    json!({"surface_ref":"surface:2", "pane_id":null, "pane_ref":"pane:2"})
                }
                ["new-surface", "--type", "terminal", "--pane", "pane:2"] => {
                    json!({"surface_ref":"surface:3", "pane_ref":"pane:2"})
                }
                ["respawn-pane", "--surface", surface, "--command", command]
                    if surface.starts_with("surface:") =>
                {
                    self.launched.push(format!("{surface} {command}"));
                    json!({"ok":true})
                }
                ["rename-tab", "--surface", surface, title]
                    if surface.starts_with("surface:") && title.starts_with("--title=") =>
                {
                    self.titles.push(format!(
                        "{surface} {}",
                        title.strip_prefix("--title=").unwrap()
                    ));
                    json!({"ok":true})
                }
                _ => {
                    return Ok(command_output(
                        1,
                        "",
                        "unsupported pinned cmux command or flags",
                    ))
                }
            };
            Ok(command_output(0, &payload.to_string(), ""))
        }
    }

    #[test]
    fn pinned_cli_splits_and_launches_in_returned_pane_ref() {
        let mut runner = PinnedCmuxRunner {
            launched: vec![],
            titles: vec![],
        };
        let split = split_pane_with(&mut runner, "surface:1", "down", Some("workspace:1")).unwrap();
        assert_eq!(split["cmux_pane_id"], "pane:2");
        let created = create_terminal_with(
            &mut runner,
            "key",
            "Agent",
            "exec 'herdr attach'",
            Some("workspace:1"),
            split["cmux_pane_id"].as_str(),
        )
        .unwrap();
        assert_eq!(created["cmux_surface_id"], "surface:3");
        assert_eq!(created["cmux_pane_id"], "pane:2");
        assert_eq!(runner.launched, ["surface:3 exec 'herdr attach'"]);
        assert_eq!(runner.titles, ["surface:3 Agent"]);
    }

    #[test]
    fn rename_binds_flag_shaped_title_before_target_option_scan() {
        let mut runner = FakeCmuxRunner::default();
        runner.replies.push_back(Ok(command_output(0, "{}", "")));
        rename_surface_with(
            &mut runner,
            "surface:1",
            "--workspace=workspace:other",
            Some("workspace:1"),
        )
        .unwrap();
        let args = &runner.calls[0];
        // cmux parseOption scans each token for target-option prefixes before titles.
        assert!(!args
            .iter()
            .any(|arg| arg.starts_with("--workspace=workspace:other")));
        assert_eq!(
            args.iter().find_map(|arg| arg.strip_prefix("--title=")),
            Some("--workspace=workspace:other")
        );
    }

    #[test]
    fn targeted_terminal_failure_never_creates_untargeted_tab() {
        let mut runner = FakeCmuxRunner::default();
        runner
            .replies
            .push_back(Ok(command_output(1, "", "target denied")));
        runner
            .replies
            .push_back(Ok(command_output(1, "", "target denied")));
        assert!(create_terminal_with(
            &mut runner,
            "key",
            "name",
            "command",
            None,
            Some("pane-new")
        )
        .is_err());
        assert!(runner
            .calls
            .iter()
            .all(|args| args.windows(2).any(|pair| pair == ["--pane", "pane-new"])));
    }

    #[test]
    fn attach_command_preserves_shell_metacharacters() {
        let pane = "pane with 'quote'; $(printf injected) *";
        let command = attach_command(pane);
        let output = std::process::Command::new("sh")
            .args([
                "-c",
                &format!("for last in {command}; do :; done; printf '%s' \"$last\""),
            ])
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(String::from_utf8(output.stdout).unwrap(), pane);
    }

    #[test]
    fn terminal_failure_rolls_back_only_created_split() {
        let plan = MirrorPlan {
            actions: vec![MirrorAction {
                op: "create_split".into(),
                pane_id: "p2".into(),
                title: "child".into(),
                tab_id: "t".into(),
                role: "split".into(),
                split_direction: "right".into(),
                key: "key".into(),
                surface_id: None,
                split_from_surface_id: Some("source".into()),
                split_from_pane_id: None,
                ratio: None,
                tab_index: None,
                reason: String::new(),
            }],
            ..MirrorPlan::default()
        };
        let mut runner = FakeCmuxRunner::default();
        let focus = r#"{"focused":{"surface_id":"source"}}"#;
        runner.replies.push_back(Ok(command_output(0, focus, "")));
        runner
            .replies
            .push_back(Ok(command_output(0, r#"{"surface_id":"new-surface"}"#, "")));
        runner.replies.push_back(Ok(command_output(0, "{}", "")));
        runner
            .replies
            .push_back(Ok(command_output(1, "", "terminal denied")));
        runner
            .replies
            .push_back(Ok(command_output(1, "", "terminal denied")));
        runner.replies.push_back(Ok(command_output(0, "{}", "")));
        let result = apply_mirror_plan_with(
            &plan,
            &json!({}),
            None,
            false,
            false,
            None,
            &mut runner,
            false,
        )
        .unwrap();
        assert_eq!(result["created"], json!([]));
        assert!(runner.calls.iter().any(|args| args.starts_with(&[
            "close-surface".into(),
            "--surface".into(),
            "new-surface".into()
        ])));
        assert!(!runner.calls.iter().any(|args| args
            .first()
            .is_some_and(|arg| arg.starts_with("close"))
            && args.iter().any(|arg| arg == "source")));
    }

    #[test]
    fn engine_reconcile_protects_zoom_hidden_base_panes() {
        let snapshot = snapshot_from_session_payload(&json!({
            "panes": [
                {"pane_id":"p1", "tab_id":"t", "workspace_id":"w", "focused":true, "zoomed":true},
                {"pane_id":"p2", "tab_id":"t", "workspace_id":"w"}
            ],
            "tabs": [{"tab_id":"t", "workspace_id":"w", "label":"Agents", "number":1}],
            "layouts": {"t": {"horizontal":[{"pane_id":"p1"},{"pane_id":"p2"}]}}
        }))
        .unwrap();
        let desired = desired_mirrors(&snapshot, "all", None, None, true).unwrap();
        let result = reconcile_engine_for_desired(&snapshot, &desired, &json!({}));
        assert_eq!(result.protected_pane_ids, vec!["p1", "p2"]);
        assert_eq!(result.created_pane_ids, vec!["p1", "p2"]);
    }

    struct ResolveEnv {
        vars: std::collections::HashMap<String, String>,
    }

    impl ResolveEnv {
        fn new(xdg: &std::path::Path) -> Self {
            let mut vars = std::collections::HashMap::new();
            vars.insert("XDG_STATE_HOME".into(), xdg.to_string_lossy().into_owned());
            vars.insert("HOME".into(), xdg.to_string_lossy().into_owned());
            Self { vars }
        }

        fn with(mut self, key: &str, value: &str) -> Self {
            self.vars.insert(key.into(), value.into());
            self
        }
    }

    impl state::HostEnv for ResolveEnv {
        fn var(&self, name: &str) -> Option<String> {
            self.vars.get(name).cloned()
        }
        fn now(&self) -> f64 {
            1.0
        }
        fn read_file(&self, path: &str) -> Option<String> {
            std::fs::read_to_string(path).ok()
        }
    }

    #[test]
    fn extract_identify_workspace_prefers_caller_over_focused() {
        let payload = json!({
            "caller": {"workspace_ref": "workspace:caller"},
            "focused": {"workspace_ref": "workspace:focused"},
            "workspace_ref": "workspace:top"
        });
        assert_eq!(
            extract_identify_workspace(&payload).as_deref(),
            Some("workspace:caller")
        );
    }

    #[test]
    fn resolve_workspace_fails_closed_without_fingerprint() {
        let temp = tempfile::tempdir().unwrap();
        let env = ResolveEnv::new(temp.path()).with("CMUX_WORKSPACE_ID", "workspace:stale");
        let mut runner = FakeCmuxRunner::default();
        runner.replies.push_back(Ok(command_output(
            0,
            "{\"focused\":{\"workspace_ref\":\"workspace:focus\"}}\n",
            "",
        )));
        assert_eq!(
            resolve_cmux_workspace_with(&mut runner, &env, None),
            None,
            "must not trust stale CMUX_WORKSPACE_ID or bare focus without fingerprint"
        );
        assert!(
            runner.calls.is_empty(),
            "must not probe cmux when fingerprint is incomplete"
        );
    }

    #[test]
    fn resolve_workspace_uses_identify_surface_without_persisting() {
        let temp = tempfile::tempdir().unwrap();
        let sock = temp.path().join("herdr.sock");
        std::fs::write(&sock, "").unwrap();
        let env = ResolveEnv::new(temp.path())
            .with("CMUX_SURFACE_ID", "surface-1")
            .with("HERDR_SOCKET_PATH", sock.to_str().unwrap())
            .with("CMUX_WORKSPACE_ID", "workspace:stale");
        let mut runner = FakeCmuxRunner::default();
        runner.replies.push_back(Ok(command_output(
            0,
            "{\"caller\":{\"workspace_ref\":\"workspace:pinned\"},\"focused\":{\"workspace_ref\":\"workspace:other\"}}\n",
            "",
        )));
        assert_eq!(
            resolve_cmux_workspace_with(&mut runner, &env, None).as_deref(),
            Some("workspace:pinned")
        );
        assert_eq!(
            runner.calls[0],
            vec![
                "identify".to_string(),
                "--surface".into(),
                "surface-1".into(),
                "--json".into()
            ]
        );
        let fingerprint = state::collect_host_fingerprint(&env);
        assert!(
            state::load_parent_binding(&env, &fingerprint).is_none(),
            "resolve must not persist until the plugin writer claims the host"
        );
        remember_parent_workspace(&env, "workspace:pinned", None);
        assert_eq!(
            state::load_parent_binding(&env, &fingerprint).as_deref(),
            Some("workspace:pinned")
        );
    }

    #[test]
    fn resolve_workspace_believes_a_stored_uuid_but_never_a_stored_ref() {
        let temp = tempfile::tempdir().unwrap();
        let sock = temp.path().join("herdr.sock");
        std::fs::write(&sock, "").unwrap();
        let env = ResolveEnv::new(temp.path())
            .with("CMUX_SURFACE_ID", "surface-2")
            .with("HERDR_SOCKET_PATH", sock.to_str().unwrap());
        let fingerprint = state::collect_host_fingerprint(&env);
        let uuid = "10000000-0000-4000-8000-000000000001";
        let mut runner = FakeCmuxRunner::default();
        state::save_parent_binding(&env, "workspace:bound", Some(uuid), &fingerprint).unwrap();
        let found = resolve_cmux_workspace_with(&mut runner, &env, None);
        assert_eq!(found.as_deref(), Some(uuid));
        assert!(runner.calls.is_empty());

        state::save_parent_binding(&env, "workspace:bound", None, &fingerprint).unwrap();
        for (caller, expected) in [
            (
                json!({"workspace_ref": "workspace:now"}),
                Some("workspace:now"),
            ),
            // cmux does not know the surface and only names what a person looks at.
            (Value::Null, None),
        ] {
            let reply = json!({"caller": caller, "focused": {"workspace_ref": "workspace:other"}});
            for _ in 0..2 {
                let reply = command_output(0, &reply.to_string(), "");
                runner.replies.push_back(Ok(reply));
            }
            let found = resolve_cmux_workspace_with(&mut runner, &env, None);
            assert_eq!(found.as_deref(), expected);
            runner.replies.clear();
        }
    }

    #[test]
    fn resolve_workspace_explicit_override_wins() {
        let temp = tempfile::tempdir().unwrap();
        let env = ResolveEnv::new(temp.path()).with("CMUX_WORKSPACE_ID", "workspace:env");
        let mut runner = FakeCmuxRunner::default();
        assert_eq!(
            resolve_cmux_workspace_with(&mut runner, &env, Some("workspace:explicit")).as_deref(),
            Some("workspace:explicit")
        );
        assert!(runner.calls.is_empty());
    }
}
