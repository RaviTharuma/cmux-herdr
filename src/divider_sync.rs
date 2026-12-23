//! Dividers that a person moves in cmux, taken over in Herdr while `watch` runs.
//!
//! The projection already moves a cmux divider when Herdr reports another ratio. cmux
//! sends no event for a drag, so this looks at its layout. Both sides are compared with
//! what they last agreed on, which is kept with the viewer behind the divider:
//! `split_ratio` as Herdr said it and `cmux_ratio` as cmux said it. An echo is therefore no
//! change. Only this file writes to Herdr, and only the projection writes to cmux.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use crate::bridge;
use crate::divider::{note_agreement, read_layout, split_before, LATE_MS};
use crate::event_stream::{find_socket_file, read_record, SocketFile};
use crate::handoff::{now_ms, pid_alive};
use crate::layout::{layouts_by_tab_id, LayoutNode};
use crate::mirror::{cmux_json_once, load_mirrors, save_mirrors, with_both_ids, MirrorError};
use crate::viewer_writer::ViewerWriter;
use crate::viewers::viewer_surface;

/// Less than this is rounding: cmux moves a divider by whole points.
const TOLERANCE: f64 = 0.01;
/// After a move cmux shows older positions, the last one within 0.9 s.
const SETTLE_MS: i64 = 1000;
const PAUSE: Duration = Duration::from_secs(1);
/// Nothing has changed for `IDLE_AFTER`.
const IDLE_PAUSE: Duration = Duration::from_secs(3);
const IDLE_AFTER: Duration = Duration::from_secs(60);
/// Nobody sees the workspace, or there is nothing to compare.
const SLOW_PAUSE: Duration = Duration::from_secs(5);

pub struct DividerSync {
    is_enabled: bool,
    next_look: Instant,
    last_change: Instant,
    /// The workspace at the last look, unless that left something open.
    last_seen: Option<Value>,
    /// Another file means that Herdr was restarted.
    herdr_file: Option<SocketFile>,
    /// This Herdr has no request for it.
    is_refused: bool,
    /// The last look asked for a projection too.
    has_asked: bool,
    /// For `doctor`.
    pub report: Value,
}

/// What one look found.
#[derive(Default)]
struct Findings {
    both_ways: usize,
    one_way: usize,
    /// cmux has not placed these yet.
    waiting: usize,
    /// cmux has to follow Herdr.
    needs_projection: bool,
    /// Look again, also when cmux shows the same.
    is_open: bool,
    has_changed: bool,
}

impl DividerSync {
    pub fn new(is_enabled: bool) -> Self {
        let now = Instant::now();
        let report = if is_enabled {
            Value::Null
        } else {
            describe_one_way(true, "--no-cmux-ratios")
        };
        Self {
            is_enabled,
            next_look: now,
            last_change: now,
            last_seen: None,
            herdr_file: None,
            is_refused: false,
            has_asked: false,
            report,
        }
    }

    /// Whether a look is due right now, for sharing one `tree` read in a turn.
    pub fn is_due(&self) -> bool {
        self.is_enabled && Instant::now() >= self.next_look
    }

    /// Whether this sync runs at all (`--no-cmux-ratios` turns only it off).
    pub fn is_enabled(&self) -> bool {
        self.is_enabled
    }

    /// How long `watch` may wait for events. A look that is overdue does not count: this
    /// `watch` may not look now.
    pub fn limit_wait(&self, wait: Duration) -> Duration {
        let rest = self.next_look.checked_duration_since(Instant::now());
        rest.filter(|rest| self.is_enabled && !rest.is_zero())
            .map_or(wait, |rest| wait.min(rest))
    }

    /// Herdr changed, or cmux was brought up to date.
    pub fn note_projection(&mut self) {
        self.last_seen = None;
        self.last_change = Instant::now();
    }

    /// Compare both sides when it is time to. True when cmux has to follow Herdr: the
    /// caller then runs the projection.
    pub fn look(&mut self, cmux: &mut ViewerWriter) -> bool {
        self.look_inner(cmux, None)
    }

    /// The same look with a tree the caller already read in this turn, so one turn
    /// of `watch` costs cmux one `tree` read and not one for each sync.
    pub fn look_with_tree(&mut self, cmux: &mut ViewerWriter, tree: &Value) -> bool {
        self.look_inner(cmux, Some(tree))
    }

    fn look_inner(&mut self, cmux: &mut ViewerWriter, shared_tree: Option<&Value>) -> bool {
        if !self.is_enabled || Instant::now() < self.next_look {
            return false;
        }
        let (pause, needs_projection) = match self.compare(cmux, shared_tree) {
            Ok(found) => found,
            Err(error) => {
                self.last_seen = None;
                self.report = json!({"state": "paused", "reason": error.0});
                (SLOW_PAUSE, false)
            }
        };
        // A projection that does not help is not repeated at full speed.
        let is_repeated = needs_projection && self.has_asked;
        self.has_asked = needs_projection;
        self.next_look = Instant::now() + if is_repeated { SLOW_PAUSE } else { pause };
        needs_projection
    }

    fn compare(
        &mut self,
        cmux: &mut ViewerWriter,
        shared_tree: Option<&Value>,
    ) -> Result<(Duration, bool), MirrorError> {
        let nothing = Ok((SLOW_PAUSE, false));
        let herdr_file = find_socket_file();
        let is_new_herdr = self.herdr_file.is_some() && self.herdr_file != herdr_file;
        if self.is_refused && !is_new_herdr {
            return nothing;
        }
        self.is_refused = false;
        let Some(uuid) = cmux.workspace_uuid.clone() else {
            return nothing;
        };
        let owned_tree;
        let tree = match shared_tree {
            Some(tree) => tree,
            None => {
                owned_tree = cmux_json_once(cmux, &with_both_ids("tree"), Some(&uuid))?;
                &owned_tree
            }
        };
        let windows = tree["windows"].as_array().into_iter().flatten();
        let mut workspaces = windows
            .filter_map(|window| window["workspaces"].as_array())
            .flatten();
        let Some(workspace) = workspaces.find(|workspace| workspace["id"] == *uuid) else {
            return nothing;
        };
        let pause = if workspace["selected"] == false {
            SLOW_PAUSE
        } else if self.last_change.elapsed() > IDLE_AFTER {
            IDLE_PAUSE
        } else {
            PAUSE
        };
        if self.last_seen.as_ref() == Some(workspace) && !is_new_herdr {
            return Ok((pause, false));
        }
        self.last_seen = None;
        let Some(layout) = workspace.get("layout") else {
            let reason = "this cmux does not report its layout (0.64.23 and later do)";
            self.report = describe_one_way(false, reason);
            return nothing;
        };
        let Some(layout) = read_layout(layout) else {
            return Err(MirrorError(
                "cmux does not report the layout while a Dock is open".into(),
            ));
        };

        let snapshot = bridge::fetch_snapshot(&mut bridge::herdr_api())
            .map_err(|error| MirrorError(error.to_string()))?;
        let mut mirrors = load_mirrors();
        let viewers = mirrors
            .as_object_mut()
            .expect("load_mirrors gives an object");
        let before = viewers.clone();
        let sides = Sides {
            herdr: layouts_by_tab_id(&snapshot.layouts),
            cmux: layout,
            cmux_panes: find_cmux_panes(workspace, viewers),
        };
        let found = self.compare_dividers(&sides, viewers, is_new_herdr);
        if *viewers != before {
            save_mirrors(&mirrors, None)?;
        }
        let found = found?;
        self.herdr_file = herdr_file;
        if found.has_changed || found.needs_projection {
            self.last_change = Instant::now();
        }
        if !found.is_open && !found.needs_projection {
            self.last_seen = Some(workspace.clone());
        }
        if !self.is_refused {
            self.report = json!({"state": "both_ways", "both_ways": found.both_ways,
                "one_way": found.one_way, "waiting": found.waiting});
        }
        let is_idle = found.both_ways == 0;
        Ok((
            if is_idle { SLOW_PAUSE } else { pause },
            found.needs_projection,
        ))
    }

    fn compare_dividers(
        &mut self,
        sides: &Sides,
        viewers: &mut Map<String, Value>,
        is_new_herdr: bool,
    ) -> Result<Findings, MirrorError> {
        let mut found = Findings::default();
        let mut failure = None;
        for (pane_id, viewer) in viewers {
            let tab_id = viewer["tab_id"].as_str().unwrap_or_default().to_string();
            let Some(tab) = sides.herdr.get(&tab_id) else {
                continue;
            };
            // Without a ratio from Herdr itself there is only a quotient of cells.
            let Some((split, herdr)) =
                split_before(tab, pane_id).and_then(|split| Some((split, split.ratio?)))
            else {
                continue;
            };
            let Some(agreed) = viewer["split_ratio"].as_f64() else {
                found.waiting += 1;
                continue;
            };
            let Some((cmux_pane, position)) = sides.find_partner(pane_id, split) else {
                found.one_way += 1;
                continue;
            };
            found.both_ways += 1;
            let (herdr, agreed) = (herdr.clamp(0.1, 0.9), agreed.clamp(0.1, 0.9));
            // cmux gives its panes new ids when it starts.
            let known = viewer["cmux_ratio"]
                .as_f64()
                .filter(|_| viewer["cmux_ratio_pane"] == cmux_pane && !is_new_herdr);
            if known.is_some() && is_late(viewer, position) {
                found.is_open = true;
                continue;
            }
            // A write with an unknown outcome is never sent again. What Herdr
            // shows now is what became of it: the attempted ratio when it landed,
            // the old one when it did not. Adopt Herdr as the agreement and let
            // cmux follow it, as when both sides moved the same divider.
            if let Some(attempted) = viewer["uncertain_ratio"].as_f64() {
                let dragged_to = viewer["uncertain_cmux"].as_f64();
                viewer["uncertain_ratio"] = Value::Null;
                viewer["uncertain_cmux"] = Value::Null;
                if dragged_to.is_some_and(|at| !differs(position, at)) {
                    // cmux still shows the drag that caused the uncertain write.
                    // Landed: both sides already agree. Not landed: cmux has to
                    // follow Herdr back, because Herdr owns the panes.
                    note_agreement(viewer, herdr, cmux_pane, position);
                    if differs(attempted, herdr) && differs(position, herdr) {
                        found.needs_projection = true;
                    }
                    found.has_changed = true;
                    continue;
                }
                // cmux moved on: the new position is a new drag, not a replay.
                // Treat Herdr as agreed, remember where cmux was, and let the
                // normal path judge the new drag as the new write that it is.
                let before = dragged_to.unwrap_or(position);
                viewer["split_ratio"] = json!(herdr);
                viewer["cmux_ratio"] = json!(before);
                viewer["cmux_ratio_pane"] = json!(cmux_pane);
                found.has_changed = true;
            }
            let has_moved = known.is_none_or(|known| differs(position, known));
            if !differs(position, herdr) {
                if has_moved {
                    note_agreement(viewer, herdr, cmux_pane, position);
                    found.has_changed = true;
                }
            } else if known.is_none() {
                // After a restart of either side the ratio of Herdr counts.
                viewer["split_ratio"] = Value::Null;
                found.needs_projection = true;
            } else if differs(herdr, agreed) {
                found.needs_projection = true;
            } else if has_moved {
                // Rounded like a ratio that the projection reads, so that the echo is equal.
                let ratio = (position.clamp(0.1, 0.9) * 10_000.0).round() / 10_000.0;
                let params = json!({"tab_id": tab_id, "ratio": ratio,
                    "path": find_path(tab, pane_id).unwrap_or_default()});
                let sent = bridge::herdr_api().call("layout.set_split_ratio", params, true);
                match sent {
                    Ok(_) => {
                        note_agreement(viewer, ratio, cmux_pane, position);
                        found.has_changed = true;
                    }
                    // The next look reads what became of it. Remember the attempt:
                    // this write is never sent again, also not by another path.
                    Err(error) if error.is_uncertain => {
                        viewer["uncertain_ratio"] = json!(ratio);
                        viewer["uncertain_cmux"] = json!(position);
                        found.is_open = true;
                        found.has_changed = true;
                    }
                    Err(error) if error.message.contains("unknown variant") => {
                        let reason = "this Herdr cannot move a divider on request";
                        eprintln!("cmux-herdr watch: {reason}; a divider that you move in cmux stays different there");
                        self.report = describe_one_way(false, reason);
                        self.is_refused = true;
                        return Ok(found);
                    }
                    Err(error) => failure = Some(MirrorError(error.message)),
                }
            }
        }
        failure.map_or(Ok(found), Err)
    }
}

/// True while the position can be one from before the last move: an unknown, not a
/// change.
fn is_late(viewer: &Value, position: f64) -> bool {
    let Some(moved_ms) = viewer["cmux_ratio_ms"].as_i64() else {
        return false;
    };
    let age = now_ms() - moved_ms;
    // Every position a chain of fast moves left behind is one cmux can still
    // show: an unknown, not a change, for as long as cmux may be that slow.
    let is_old = || {
        viewer["cmux_ratio_chain"].as_array().is_some_and(|chain| {
            chain
                .iter()
                .any(|at| at.as_f64().is_some_and(|at| !differs(position, at)))
        })
    };
    (0..SETTLE_MS).contains(&age) || (0..LATE_MS).contains(&age) && is_old()
}

/// The splits on both sides.
struct Sides {
    herdr: HashMap<String, LayoutNode>,
    cmux: LayoutNode,
    /// The cmux pane of every viewer.
    cmux_panes: HashMap<String, String>,
}

impl Sides {
    /// The cmux pane behind the divider and its position, when the divider separates the
    /// same panes as this Herdr split.
    fn find_partner(&self, pane_id: &str, split: &LayoutNode) -> Option<(&str, f64)> {
        let cmux_pane = self.cmux_panes.get(pane_id)?;
        let partner = split_before(&self.cmux, cmux_pane)?;
        let is_same = |(ours, theirs): (&LayoutNode, &LayoutNode)| {
            let panes = ours.pane_ids_in_order();
            let viewers: Option<HashSet<&String>> =
                panes.iter().map(|pane| self.cmux_panes.get(pane)).collect();
            let theirs = theirs.pane_ids_in_order();
            viewers == Some(theirs.iter().collect())
        };
        let mut pairs = split.children.iter().zip(&partner.children);
        (partner.kind == split.kind && pairs.all(is_same)).then_some((cmux_pane, partner.ratio?))
    }
}

fn differs(one: f64, other: f64) -> bool {
    (one - other).abs() > TOLERANCE
}

fn find_cmux_panes(workspace: &Value, viewers: &Map<String, Value>) -> HashMap<String, String> {
    let mut found = HashMap::new();
    for pane in workspace["panes"].as_array().into_iter().flatten() {
        let surfaces = || pane["surfaces"].as_array().into_iter().flatten();
        for (pane_id, viewer) in viewers {
            let is_here = viewer_surface(viewer).is_some_and(|surface| {
                surfaces().any(|row| row["id"] == surface || row["ref"] == surface)
            });
            if let Some(id) = pane["id"].as_str().filter(|_| is_here) {
                if viewer["is_left"] != true {
                    found.insert(pane_id.clone(), id.to_string());
                }
            }
        }
    }
    found
}

/// The way from the root to the split in front of this pane, as Herdr counts it.
fn find_path(node: &LayoutNode, pane_id: &str) -> Option<Vec<bool>> {
    let [first, second] = node.children.as_slice() else {
        return None;
    };
    if second.pane_ids_in_order().first().map(String::as_str) == Some(pane_id) {
        return Some(Vec::new());
    }
    [(false, first), (true, second)]
        .into_iter()
        .find_map(|(hop, child)| Some([vec![hop], find_path(child, pane_id)?].concat()))
}

fn describe_one_way(is_wanted: bool, reason: &str) -> Value {
    json!({"state": "one_way", "is_wanted": is_wanted, "reason": reason})
}

/// The `doctor` check for what a running `watch` noted at `path`.
pub fn check_dividers(path: &Path) -> Value {
    let record = read_record(path)
        .filter(|record| pid_alive(record["pid"].as_i64().unwrap_or(0)))
        .unwrap_or_default();
    let report = &record["dividers"];
    let count = |key: &str| report[key].as_u64().unwrap_or(0);
    let reason = report["reason"].as_str().unwrap_or_default();
    let detail = match report["state"].as_str() {
        Some("both_ways") => {
            let mut detail = format!("{} follow in both directions", count("both_ways"));
            match count("one_way") {
                0 => {}
                number => {
                    let verb = if number == 1 { "goes" } else { "go" };
                    detail += &format!("; {number} {verb} only from Herdr to cmux, because other panes lie next to it in cmux (several Herdr tabs with splits, or a pane of your own)");
                }
            }
            if count("waiting") > 0 {
                detail += &format!("; {} wait until cmux shows them", count("waiting"));
            }
            detail
        }
        Some("one_way") => format!("only from Herdr to cmux: {reason}"),
        Some(_) => format!("from cmux to Herdr paused: {reason}"),
        None => "no running watch has compared them".into(),
    };
    let is_ok = match report["state"].as_str() {
        Some("one_way") => report["is_wanted"] == true,
        Some("paused") => false,
        _ => true,
    };
    let mut check = json!({"name": "dividers", "ok": is_ok, "hard": false, "state": null});
    for (key, value) in report.as_object().into_iter().flatten() {
        check[key] = value.clone();
    }
    check["detail"] = json!(detail);
    check
}
