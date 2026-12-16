//! Which cmux divider belongs to a mirrored split, and how to move it.

use std::collections::HashMap;

use serde_json::Value;

use crate::layout::{pane_rects_from_dicts, tree_from_rects, LayoutNode, LayoutRect};

/// The divider in front of a mirrored pane.
pub struct Divider {
    /// The panes lie side by side.
    pub is_horizontal: bool,
    /// The panes that touch it on either side.
    before: String,
    after: String,
    position: f64,
    /// Size of the split in points.
    span: f64,
}

impl Divider {
    /// Points to move by and the `resize-pane` call for it, or `None` when the
    /// divider is at `ratio` already.
    pub fn plan_move(&self, ratio: f64) -> Option<(f64, Vec<String>)> {
        let points = ((ratio - self.position) * self.span).round();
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
    /// `list-panes` can be some 100 ms behind an earlier resize. False when the
    /// reply does not tell.
    pub fn note_move(&mut self, points: f64, reply: &Value) -> bool {
        let number = |key: &str| reply.get(key).and_then(Value::as_f64);
        let (Some(old), Some(new)) = (
            number("old_divider_position"),
            number("new_divider_position"),
        ) else {
            return false;
        };
        self.position = new;
        if new != old {
            self.span = points / (new - old);
        }
        new != old
    }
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
        let frame = serde_json::json!({"pane_id": pane_id, "rect": pane.get("pixel_frame")?});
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
    let windows = tree.get("windows")?.as_array()?.iter();
    windows
        .filter_map(|window| window.get("workspaces")?.as_array())
        .flatten()
        .filter_map(|workspace| layout_node(workspace.get("layout")?, rects))
        .find(|root| root.pane_ids_in_order().iter().any(|id| id == pane_id))
}

fn layout_node(raw: &Value, rects: &HashMap<&str, LayoutRect>) -> Option<LayoutNode> {
    if let Some(pane) = raw.get("pane") {
        let pane_id = pane.get("id")?.as_str()?;
        let rect = *rects.get(pane_id)?;
        return Some(LayoutNode::leaf(Some(pane_id.to_string()), rect));
    }
    let [first, second] = raw.get("children")?.as_array()?.as_slice() else {
        return None;
    };
    let children = vec![layout_node(first, rects)?, layout_node(second, rects)?];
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
fn split_before<'a>(node: &'a LayoutNode, pane_id: &str) -> Option<&'a LayoutNode> {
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
