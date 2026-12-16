//! Which cmux divider belongs to a mirrored split, and how to move it.

use std::collections::HashMap;

use serde_json::Value;

use crate::layout::{pane_rects_from_dicts, tree_from_rects, LayoutNode, LayoutRect};

/// The `resize-pane` call that brings the divider in front of `surface` to
/// `ratio`. Empty when it is already there, `None` when cmux cannot tell where
/// it is, as for a workspace that was never shown and has no size yet.
///
/// `tree` and `listing` are the replies to `tree` and `list-panes`, both with
/// `--id-format both`.
pub fn plan_divider_move(
    tree: &Value,
    listing: &Value,
    surface: &str,
    ratio: f64,
) -> Option<Vec<String>> {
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
    // cmux leaves the layout out while a Dock has panes, and before 0.64.25.
    let root = find_layout(tree, &rect_by_pane, own).or_else(|| tree_from_rects(&rects))?;
    let split = split_before(&root, own)?;

    let horizontal = split.kind == "horizontal";
    let span = if horizontal {
        split.rect.width
    } else {
        split.rect.height
    };
    let points = ((ratio - split.first_child_ratio()?) * span as f64).round() as i64;
    if points == 0 {
        return Some(Vec::new());
    }
    // cmux moves the nearest divider on that side of the pane, so the pane has
    // to touch this divider.
    let (pane, direction) = match (points > 0, horizontal) {
        (true, true) => (edge_pane(&split.children[0], &split.kind, true), "-R"),
        (true, false) => (edge_pane(&split.children[0], &split.kind, true), "-D"),
        (false, true) => (edge_pane(&split.children[1], &split.kind, false), "-L"),
        (false, false) => (edge_pane(&split.children[1], &split.kind, false), "-U"),
    };
    Some(vec![
        "resize-pane".into(),
        "--pane".into(),
        pane?,
        direction.into(),
        "--amount".into(),
        points.abs().to_string(),
    ])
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
