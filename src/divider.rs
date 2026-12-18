//! Which cmux divider belongs to a mirrored split, and how to move it.

use std::collections::HashMap;

use serde_json::{json, Value};

use crate::handoff::now_ms;
use crate::layout::{pane_rects_from_dicts, tree_from_rects, LayoutNode, LayoutRect};

/// So long cmux may show the position from before a move. Most are there within 0.2 s;
/// one took more than 5 s.
pub const LATE_MS: i64 = 10_000;

/// The divider in front of a mirrored pane.
pub struct Divider {
    /// The cmux pane behind it.
    pub pane_id: String,
    /// The panes lie side by side.
    pub is_horizontal: bool,
    /// The panes that touch it on either side.
    before: String,
    after: String,
    pub position: f64,
    /// When the plugin moved it, and every position it left in this chain of
    /// moves: cmux can show any of them for some seconds, and each is an
    /// unknown, not a change.
    moved_ms: Option<i64>,
    moved_from: Option<f64>,
    chain: Vec<f64>,
    /// Size of the split in points.
    span: f64,
}

impl Divider {
    /// Points to move by and the `resize-pane` call for it, or `None` when the
    /// divider is at `ratio` already. Inside the tolerance the design gives a
    /// divider there is no change, however many points it rounds to.
    pub fn plan_move(&self, ratio: f64) -> Option<(f64, Vec<String>)> {
        let difference = ratio - self.position;
        if difference.abs() <= 0.01 {
            return None;
        }
        let points = (difference * self.span).round();
        if points == 0.0 {
            return None;
        }
        // cmux moves the nearest divider on that side of the pane.
        let (pane, direction) = match (points > 0.0, self.is_horizontal) {
            (true, true) => (&self.before, "-R"),
            (true, false) => (&self.before, "-D"),
            (false, true) => (&self.after, "-L"),
            (false, false) => (&self.after, "-U"),
        };
        let args = vec![
            "resize-pane".into(),
            "--pane".into(),
            pane.clone(),
            direction.into(),
            "--amount".into(),
            points.abs().to_string(),
        ];
        Some((points, args))
    }

    /// Take over what cmux did with a move. Its reply is exact, while `tree` and
    /// `list-panes` can be some 100 ms behind an earlier resize. `None` means the
    /// reply did not confirm a position; `Some(false)` is a confirmed no-op.
    pub fn note_move(&mut self, points: f64, reply: &Value) -> Option<bool> {
        let number = |key: &str| reply.get(key).and_then(Value::as_f64);
        let old = number("old_divider_position")?;
        let new = number("new_divider_position")?;
        // Where the chain of moves began is kept while it is still fresh: cmux
        // can show any position of it for some seconds, also one from before
        // the first move, and every one of them is an unknown, not a change.
        // Once the chain is older than that window the last position is the
        // truth, and the next move begins a new chain.
        let chained = self
            .moved_ms
            .is_some_and(|at| (0..LATE_MS).contains(&(now_ms() - at)));
        if !chained {
            self.chain.clear();
            self.moved_from = None;
        }
        self.chain.push(old);
        self.chain.push(new);
        self.position = new;
        self.moved_ms = Some(now_ms());
        if self.moved_from.is_none() {
            self.moved_from = Some(old);
        }
        if new != old {
            self.span = points / (new - old);
        }
        Some(new != old)
    }

    /// True while `position` can be one this chain of moves left behind: an
    /// unknown, not a change.
    pub fn is_chain_position(&self, position: f64, tolerance: f64) -> bool {
        self.moved_ms
            .is_some_and(|at| (0..LATE_MS).contains(&(now_ms() - at)))
            && self
                .chain
                .iter()
                .any(|at| (position - at).abs() <= tolerance)
    }

    /// Start from the last move instead of what cmux shows, which can be older.
    pub fn recall_move(&mut self, viewer: &Value) {
        let moved_ms = viewer["cmux_ratio_ms"].as_i64();
        let is_recent = |at: &i64| (0..LATE_MS).contains(&(now_ms() - at));
        let Some(position) = viewer["cmux_ratio"].as_f64() else {
            return;
        };
        if viewer["cmux_ratio_pane"] == self.pane_id.as_str()
            && moved_ms.is_some_and(|at| is_recent(&at))
        {
            self.position = position;
            self.moved_ms = moved_ms;
            self.moved_from = viewer["cmux_ratio_before"].as_f64();
            self.chain = viewer["cmux_ratio_chain"]
                .as_array()
                .map(|chain| chain.iter().filter_map(Value::as_f64).collect())
                .unwrap_or_default();
        }
    }

    /// Keep the result of a move with the viewer.
    pub fn note_moved(&self, viewer: &mut Value, ratio: f64) {
        note_agreement(viewer, ratio, &self.pane_id, self.position);
        viewer["cmux_ratio_ms"] = json!(self.moved_ms);
        viewer["cmux_ratio_before"] = json!(self.moved_from);
        viewer["cmux_ratio_chain"] = json!(self.chain);
    }

    /// Keep a move whose answer cmux lost. cmux applies a resize before it
    /// answers, so the divider stands where the move was planned to put it.
    /// What cmux shows in the next seconds is the position from before the
    /// move and is no change.
    pub fn note_unconfirmed(&mut self, viewer: &mut Value, ratio: f64) {
        let chained = self
            .moved_ms
            .is_some_and(|at| (0..LATE_MS).contains(&(now_ms() - at)));
        if !chained {
            self.chain.clear();
            self.moved_from = None;
        }
        self.chain.push(self.position);
        self.chain.push(ratio);
        if self.moved_from.is_none() {
            self.moved_from = Some(self.position);
        }
        self.position = ratio;
        self.moved_ms = Some(now_ms());
        self.note_moved(viewer, ratio);
    }
}

/// Keep with the viewer behind a divider what both sides agree on: the ratio of Herdr,
/// and where cmux says that the divider in front of this pane is.
pub fn note_agreement(viewer: &mut Value, ratio: f64, cmux_pane: &str, position: f64) {
    viewer["split_ratio"] = json!(ratio);
    viewer["cmux_ratio"] = json!(position);
    viewer["cmux_ratio_pane"] = json!(cmux_pane);
    viewer["cmux_ratio_ms"] = Value::Null;
}

/// Find the divider in front of `surface`, or `None` when cmux cannot tell where
/// it is, as for a workspace that was never shown and has no size yet.
///
/// `tree` and `listing` are the replies to `tree` and `list-panes`, both with
/// `--id-format both`.
pub fn find_divider(tree: &Value, listing: &Value, surface: &str) -> Option<Divider> {
    let mut own = None;
    let mut rects = Vec::new();
    for pane in listing.get("panes")?.as_array()? {
        if pane.get("dock_scope").is_some_and(|scope| !scope.is_null()) {
            continue;
        }
        let pane_id = pane.get("id")?.as_str()?;
        let frame = json!({"pane_id": pane_id, "rect": pane.get("pixel_frame")?});
        rects.extend(pane_rects_from_dicts(&[frame]));
        if has_surface(pane, surface) {
            own = Some(pane_id);
        }
    }
    let own = own?;
    let rect_by_pane: HashMap<&str, LayoutRect> = rects
        .iter()
        .map(|(pane_id, rect)| (pane_id.as_str(), *rect))
        .collect();
    // cmux leaves the layout out while a Dock has panes, and before 0.64.23.
    let root = find_layout(tree, &rect_by_pane, own).or_else(|| tree_from_rects(&rects))?;
    let split = split_before(&root, own)?;
    let is_horizontal = split.kind == "horizontal";
    let span = if is_horizontal {
        split.rect.width
    } else {
        split.rect.height
    };
    Some(Divider {
        pane_id: own.to_string(),
        moved_ms: None,
        moved_from: None,
        chain: Vec::new(),
        is_horizontal,
        before: edge_pane(&split.children[0], &split.kind, true)?,
        after: edge_pane(&split.children[1], &split.kind, false)?,
        position: split.first_child_ratio()?,
        span: span as f64,
    })
}

fn has_surface(pane: &Value, surface: &str) -> bool {
    ["surface_ids", "surface_refs"]
        .iter()
        .filter_map(|key| pane.get(key)?.as_array())
        .flatten()
        .any(|id| id.as_str() == Some(surface))
}

/// The `layout` of the workspace that has this pane.
fn find_layout(
    tree: &Value,
    rects: &HashMap<&str, LayoutRect>,
    pane_id: &str,
) -> Option<LayoutNode> {
    let rect_of = |pane_id: &str| rects.get(pane_id).copied();
    let windows = tree.get("windows")?.as_array()?.iter();
    windows
        .filter_map(|window| window.get("workspaces")?.as_array())
        .flatten()
        .filter_map(|workspace| layout_node(workspace.get("layout")?, &rect_of))
        .find(|root| root.pane_ids_in_order().iter().any(|id| id == pane_id))
}

/// The `layout` of a workspace without sizes, which a hidden one does not have.
pub fn read_layout(raw: &Value) -> Option<LayoutNode> {
    layout_node(raw, &|_| Some(LayoutRect::default()))
}

fn layout_node(raw: &Value, rect_of: &dyn Fn(&str) -> Option<LayoutRect>) -> Option<LayoutNode> {
    if let Some(pane) = raw.get("pane") {
        let pane_id = pane.get("id")?.as_str()?;
        let rect = rect_of(pane_id)?;
        return Some(LayoutNode::leaf(Some(pane_id.to_string()), rect));
    }
    let [first, second] = raw.get("children")?.as_array()?.as_slice() else {
        return None;
    };
    let children = vec![layout_node(first, rect_of)?, layout_node(second, rect_of)?];
    Some(LayoutNode {
        kind: raw.get("direction")?.as_str()?.to_string(),
        pane_id: None,
        rect: children[0].rect.union(&children[1].rect),
        children,
        ratio: raw.get("split")?.as_f64(),
    })
}

/// The split whose second child starts with this pane: the one that was made
/// when the pane was split off.
pub fn split_before<'a>(node: &'a LayoutNode, pane_id: &str) -> Option<&'a LayoutNode> {
    let second = node.children.get(1)?;
    if second.pane_ids_in_order().first().map(String::as_str) == Some(pane_id) {
        return Some(node);
    }
    node.children
        .iter()
        .find_map(|child| split_before(child, pane_id))
}

/// A pane at the end (`last`) or the start of `node` along `axis`.
fn edge_pane(node: &LayoutNode, axis: &str, last: bool) -> Option<String> {
    if node.kind == "pane" {
        return node.pane_id.clone();
    }
    let child = if last && node.kind == axis {
        node.children.last()
    } else {
        node.children.first()
    };
    edge_pane(child?, axis, last)
}
