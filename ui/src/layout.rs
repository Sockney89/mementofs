//! Deterministic layout for the visible aggregate graph.
//!
//! The frontier is a tree of expanded path prefixes, so positions are derived
//! from it directly: depth drives x, a depth-first leaf order drives y, and a
//! parent is centered on its children. There is no simulation state to persist
//! and the whole layout is O(visible groups), recomputed on each change.

use std::collections::BTreeMap;

use eframe::egui::Pos2;

/// Horizontal distance between two path depths.
pub const X_SPACING: f32 = 260.0;
/// Vertical slot per leaf.
pub const Y_SPACING: f32 = 44.0;

/// One placed group on the canvas, in graph coordinates.
#[derive(Debug, Clone, PartialEq)]
pub struct Placement {
    pub pos: Pos2,
    pub radius: f32,
}

/// Node radius from the subtree size, capped for very large groups.
pub fn radius(subtree_nodes: u32) -> f32 {
    (6.0 + 2.5 * (subtree_nodes.max(1) as f32).sqrt()).min(36.0)
}

/// Number of path segments below the root (`/projects/a` -> 2).
pub fn depth(path: &str) -> usize {
    path.split('/').filter(|segment| !segment.is_empty()).count()
}

/// Parent directory of a path, if any.
pub fn parent(path: &str) -> Option<&str> {
    let index = path.rfind('/')?;
    (index > 0).then(|| &path[..index])
}

/// Lay out `nodes` (path -> subtree size) as a tidy tree.
///
/// A group hangs under its parent prefix when that parent is visible, else
/// under a virtual root. Groups are processed in path order so the result is
/// stable across runs.
pub fn place(nodes: &BTreeMap<String, u32>) -> BTreeMap<String, Placement> {
    let mut children: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for path in nodes.keys() {
        let parent = parent(path).map(str::to_string).unwrap_or_default();
        children.entry(parent).or_default().push(path.clone());
    }

    let mut out = BTreeMap::new();
    let mut next_leaf = 0.0_f32;
    place_children(
        "",
        &children,
        nodes,
        &mut next_leaf,
        &mut out,
    );
    out
}

/// Place every descendant of `parent`; returns the subtree's center y.
fn place_children(
    parent: &str,
    children: &BTreeMap<String, Vec<String>>,
    nodes: &BTreeMap<String, u32>,
    next_leaf: &mut f32,
    out: &mut BTreeMap<String, Placement>,
) -> Option<f32> {
    let paths = children.get(parent)?;
    let mut first = None;
    let mut last = None;

    for path in paths {
        let center = match place_children(path, children, nodes, next_leaf, out) {
            Some(center) => center,
            None => {
                let y = *next_leaf;
                *next_leaf += Y_SPACING;
                y
            }
        };
        first.get_or_insert(center);
        last = Some(center);
        let x = depth(path).saturating_sub(1) as f32 * X_SPACING;
        out.insert(
            path.clone(),
            Placement {
                pos: Pos2::new(x, center),
                radius: radius(nodes.get(path).copied().unwrap_or(1)),
            },
        );
    }

    match (first, last) {
        (Some(first), Some(last)) => Some((first + last) / 2.0),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(entries: &[(&str, u32)]) -> BTreeMap<String, u32> {
        entries
            .iter()
            .map(|(path, count)| (path.to_string(), *count))
            .collect()
    }

    #[test]
    fn children_stack_and_parents_center() {
        let placements = place(&tree(&[
            ("/a", 10),
            ("/a/x", 4),
            ("/a/y", 6),
            ("/b", 2),
        ]));

        let a = &placements["/a"];
        let b = &placements["/b"];
        assert_eq!(a.pos.y, Y_SPACING / 2.0);
        assert_eq!(b.pos.y, 2.0 * Y_SPACING);
        assert_eq!(a.pos.x, 0.0);
        assert_eq!(placements["/a/x"].pos.x, X_SPACING);
        assert!(a.radius > b.radius, "bigger subtree draws bigger");
    }

    #[test]
    fn breadth_first_paths_are_stable() {
        let nodes = tree(&[("/z", 1), ("/a", 1), ("/m", 1)]);
        let placements = place(&nodes);
        let ordered: Vec<f32> = placements.values().map(|placement| placement.pos.y).collect();
        assert_eq!(ordered, vec![0.0, Y_SPACING, 2.0 * Y_SPACING]);
        assert_eq!(placements["/a"].pos.y, 0.0);
        assert_eq!(placements["/z"].pos.y, 2.0 * Y_SPACING);
    }

    #[test]
    fn parent_helpers_respect_segment_boundaries() {
        assert_eq!(parent("/projects/a"), Some("/projects"));
        assert_eq!(parent("/projects"), None);
        assert_eq!(depth("/projects/a"), 2);
        assert_eq!(depth("/"), 0);
    }
}
