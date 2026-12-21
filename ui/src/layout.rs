//! Deterministic radial layout for the visible aggregate graph.
//!
//! Children are distributed around their parent: a symmetric ring for small
//! sets and a sunflower (phyllotaxis) spiral for large ones, which keeps an
//! equal area per node regardless of how many siblings there are. The order is
//! derived from the sorted path set, so the layout is stable across runs and
//! has no simulation state to persist.

use std::collections::BTreeMap;

use eframe::egui::{Pos2, Vec2};

/// Distance between neighbouring nodes in a disc.
const SPACING: f32 = 64.0;
/// Minimum distance from a parent to its children.
const MIN_RADIUS: f32 = 64.0;
/// Ring layout is used up to this many children, sunflower beyond.
const RING_MAX: usize = 12;
/// Golden angle, radians.
const GOLDEN_ANGLE: f32 = 2.399_963_2;

/// One placed group on the canvas, in graph coordinates.
#[derive(Debug, Clone, PartialEq)]
pub struct Placement {
    pub pos: Pos2,
    pub radius: f32,
}

/// Node radius from the subtree size, capped for very large groups.
pub fn radius(subtree_nodes: u32) -> f32 {
    (5.0 + 1.2 * (subtree_nodes.max(1) as f32).sqrt()).min(22.0)
}

/// Number of path segments below the root (`/projects/a` -> 2).
pub fn depth(path: &str) -> usize {
    path.split('/')
        .filter(|segment| !segment.is_empty())
        .count()
}

/// Parent directory of a path, if any.
pub fn parent(path: &str) -> Option<&str> {
    let index = path.rfind('/')?;
    (index > 0).then(|| &path[..index])
}

/// Whether `candidate` is a strict path ancestor of `path`.
pub fn is_ancestor(candidate: &str, path: &str) -> bool {
    path.len() > candidate.len()
        && path.starts_with(candidate)
        && path[candidate.len()..].starts_with('/')
}

/// Lay out `nodes` (path -> subtree size) around their nearest visible parents.
pub fn place(nodes: &BTreeMap<String, u32>) -> BTreeMap<String, Placement> {
    let mut children: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for path in nodes.keys() {
        let parent = visible_parent(path, nodes)
            .map(str::to_string)
            .unwrap_or_default();
        children.entry(parent).or_default().push(path.clone());
    }

    let mut out = BTreeMap::new();
    if let Some(roots) = children.get("") {
        let count = roots.len();
        for (index, path) in roots.iter().enumerate() {
            place_subtree(path, child_offset(index, count), &children, nodes, &mut out);
        }
    }
    out
}

/// Nearest ancestor of `path` that is present in the visible set.
fn visible_parent<'a>(path: &'a str, nodes: &BTreeMap<String, u32>) -> Option<&'a str> {
    let mut candidate = parent(path);
    while let Some(prefix) = candidate {
        if nodes.contains_key(prefix) {
            return Some(prefix);
        }
        candidate = parent(prefix);
    }
    None
}

fn place_subtree(
    path: &str,
    offset: Vec2,
    children: &BTreeMap<String, Vec<String>>,
    nodes: &BTreeMap<String, u32>,
    out: &mut BTreeMap<String, Placement>,
) {
    out.insert(
        path.to_string(),
        Placement {
            pos: offset.to_pos2(),
            radius: radius(nodes.get(path).copied().unwrap_or(1)),
        },
    );

    let Some(subtree) = children.get(path) else {
        return;
    };
    let count = subtree.len();
    for (index, child) in subtree.iter().enumerate() {
        place_subtree(
            child,
            offset + child_offset(index, count),
            children,
            nodes,
            out,
        );
    }
}

/// Offset of child `index` of `count`, starting at the top and going around.
fn child_offset(index: usize, count: usize) -> Vec2 {
    let start = -std::f32::consts::FRAC_PI_2;
    if count <= RING_MAX {
        // Symmetric ring: radius grows with the circumference needed.
        let angle = start + index as f32 * std::f32::consts::TAU / count as f32;
        let radius = (SPACING * count as f32 / std::f32::consts::TAU).max(MIN_RADIUS);
        Vec2::angled(angle) * radius
    } else {
        // Sunflower: equal area per child, stable and organic-looking.
        let angle = start + index as f32 * GOLDEN_ANGLE;
        let radius = (SPACING * (index as f32 + 1.0).sqrt()).max(MIN_RADIUS);
        Vec2::angled(angle) * radius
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
    fn few_children_form_a_ring_starting_at_the_top() {
        let placements = place(&tree(&[("/a", 1), ("/b", 1), ("/c", 1), ("/d", 1)]));

        let radius = MIN_RADIUS;
        assert!(placements["/a"].pos.x.abs() < 0.01);
        assert!((placements["/a"].pos.y + radius).abs() < 0.01);
        assert!((placements["/b"].pos.x - radius).abs() < 0.01);
        assert!(placements["/b"].pos.y.abs() < 0.01);
        assert!((placements["/c"].pos.y - radius).abs() < 0.01);
        assert!((placements["/d"].pos.x + radius).abs() < 0.01);
    }

    #[test]
    fn many_children_spread_in_a_disc_not_a_column() {
        let entries: Vec<(String, u32)> = (0..200)
            .map(|i| (format!("/projects/project-{i}"), 500))
            .collect();
        let nodes: BTreeMap<String, u32> = entries.into_iter().collect();
        let placements = place(&nodes);

        let ys: Vec<f32> = placements.values().map(|p| p.pos.y).collect();
        let xs: Vec<f32> = placements.values().map(|p| p.pos.x).collect();
        let height = ys.iter().cloned().fold(f32::MIN, f32::max)
            - ys.iter().cloned().fold(f32::MAX, f32::min);
        let width = xs.iter().cloned().fold(f32::MIN, f32::max)
            - xs.iter().cloned().fold(f32::MAX, f32::min);
        // A compact disc, not a 200 * 44 px column.
        assert!(
            height < 2000.0 && width < 2000.0,
            "height {height} width {width}"
        );
        assert!(
            height > 800.0 && width > 800.0,
            "spread in both axes: height {height} width {width}"
        );
    }

    #[test]
    fn orphans_attach_to_the_nearest_visible_ancestor() {
        // /a/x is not visible, so /a owns /a/x/y directly.
        let placements = place(&tree(&[("/a", 2), ("/a/x/y", 1), ("/a/z", 1)]));
        let a = placements["/a"].pos;
        for child in ["/a/x/y", "/a/z"] {
            let distance = placements[child].pos.distance(a);
            assert!(
                (distance - MIN_RADIUS).abs() < 0.01,
                "{child} is {distance} px from /a"
            );
        }
    }

    #[test]
    fn children_are_placed_around_their_parent() {
        let placements = place(&tree(&[("/a", 10), ("/a/x", 4), ("/a/y", 6)]));
        let a = placements["/a"].pos;
        let midpoint = Pos2::new(
            (placements["/a/x"].pos.x + placements["/a/y"].pos.x) / 2.0,
            (placements["/a/x"].pos.y + placements["/a/y"].pos.y) / 2.0,
        );
        assert!(midpoint.distance(a) < 0.01);
    }

    #[test]
    fn layout_is_deterministic() {
        let nodes = tree(&[("/a", 3), ("/a/x", 2), ("/b", 1)]);
        assert_eq!(place(&nodes), place(&nodes));
    }

    #[test]
    fn parent_helpers_respect_segment_boundaries() {
        assert_eq!(parent("/projects/a"), Some("/projects"));
        assert_eq!(parent("/projects"), None);
        assert_eq!(depth("/projects/a"), 2);
        assert_eq!(depth("/"), 0);
        assert!(is_ancestor("/projects", "/projects/a/b"));
        assert!(!is_ancestor("/projects", "/projects-other"));
        assert!(!is_ancestor("/projects", "/projects"));
    }
}
