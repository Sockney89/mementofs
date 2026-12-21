//! Zoomable, pannable canvas for the aggregate graph.
//!
//! Drawing is bounded by the viewport: nodes and edges outside the visible
//! rectangle are skipped, labels appear only past a zoom threshold, and the
//! caller caps how many groups can be visible at once.

use std::collections::{BTreeMap, HashSet};
use std::time::Instant;

use eframe::egui::{self, Align2, Color32, CornerRadius, FontId, Pos2, Rect, Sense, Stroke, Vec2};
use mementofs::model::EdgeRelation;

use crate::layout::Placement;

pub const MIN_ZOOM: f32 = 0.05;
pub const MAX_ZOOM: f32 = 4.0;
/// Labels are drawn only at or above this zoom.
const LABEL_ZOOM: f32 = 0.4;
/// Counts inside nodes need more room than labels.
const COUNT_ZOOM: f32 = 0.9;
/// At most this many labels per frame, prioritised by subtree size.
const MAX_LABELS: usize = 80;
/// Opacity of branches outside the selected focus.
const DIM_ALPHA: f32 = 0.22;
/// Direction arrowheads need this much zoom to be legible.
const ARROW_ZOOM: f32 = 0.35;
/// Seconds for a new group or edge to fade in.
const FADE_SECS: f32 = 0.25;
/// Time constant of the pan/zoom easing.
const MOTION_TAU: f32 = 0.07;

/// Every typed relation, in legend order.
pub const RELATIONS: [EdgeRelation; 5] = [
    EdgeRelation::RelatesTo,
    EdgeRelation::DependsOn,
    EdgeRelation::Implements,
    EdgeRelation::Calls,
    EdgeRelation::Supersedes,
];

/// A group currently on the canvas.
#[derive(Debug, Clone, PartialEq)]
pub struct VisibleGroup {
    pub path: String,
    pub subtree_nodes: u32,
    pub direct_nodes: u32,
    pub last_updated: i64,
    pub expanded: bool,
    /// Groups dropped from this level because of the group cap.
    pub truncated: usize,
    /// When it entered the frontier, for the fade-in.
    pub appeared: Instant,
}

/// An aggregate edge on the canvas, tagged with the level it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisibleEdge {
    pub source: String,
    pub target: String,
    pub relation: EdgeRelation,
    pub count: u32,
    pub level: String,
    /// When it entered the frontier, for the fade-in.
    pub appeared: Instant,
}

/// Immutable state one canvas frame draws from.
struct View<'a> {
    visible: &'a BTreeMap<String, VisibleGroup>,
    edges: &'a [VisibleEdge],
    placements: &'a BTreeMap<String, Placement>,
    selected: Option<&'a str>,
    hidden_relations: &'a HashSet<EdgeRelation>,
    now: Instant,
}

/// What the canvas wants the app to do after this frame.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct CanvasAction {
    /// Double-clicked group: expand if collapsed, collapse if expanded.
    pub toggle: Option<String>,
    /// Single-clicked group.
    pub select: Option<String>,
    /// Background click: clear the selection.
    pub deselect: bool,
}

/// Pan/zoom transform between graph and screen space.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Transform {
    /// Screen-space offset.
    pub pan: Vec2,
    pub zoom: f32,
}

impl Default for Transform {
    fn default() -> Self {
        Self {
            pan: Vec2::ZERO,
            zoom: 1.0,
        }
    }
}

impl Transform {
    pub fn to_screen(self, point: Pos2) -> Pos2 {
        (point.to_vec2() * self.zoom + self.pan).to_pos2()
    }

    /// Zoom by `factor` while keeping `anchor` (screen space) fixed.
    pub fn zoom_at(&mut self, anchor: Pos2, factor: f32) {
        let new_zoom = (self.zoom * factor).clamp(MIN_ZOOM, MAX_ZOOM);
        let factor = new_zoom / self.zoom;
        self.pan = anchor.to_vec2() + (self.pan - anchor.to_vec2()) * factor;
        self.zoom = new_zoom;
    }
}

/// Persistent canvas state: only the transform survives frames.
#[derive(Debug, Default)]
pub struct Canvas {
    pub transform: Transform,
    fit_requested: bool,
    /// Graph-space region to bring into view on the next frame.
    focus_requested: Option<Rect>,
    /// Where the transform is easing to, if a motion is in flight.
    target: Option<Transform>,
}

impl Canvas {
    /// Fit the whole graph into the viewport on the next frame.
    pub fn request_fit(&mut self) {
        self.fit_requested = true;
    }

    /// Pan (and zoom out if needed) so `bounds` is visible on the next frame.
    pub fn request_focus(&mut self, bounds: Rect) {
        self.focus_requested = Some(bounds);
    }

    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        visible: &BTreeMap<String, VisibleGroup>,
        placements: &BTreeMap<String, Placement>,
        edges: &[VisibleEdge],
        selected: Option<&str>,
        hidden_relations: &HashSet<EdgeRelation>,
    ) -> CanvasAction {
        let (rect, response) = ui.allocate_exact_size(ui.available_size(), Sense::click_and_drag());
        let painter = ui.painter_at(rect);
        painter.rect_filled(
            rect,
            CornerRadius::ZERO,
            Color32::from_rgb(0x14, 0x16, 0x1b),
        );
        if placements.is_empty() {
            painter.text(
                rect.center(),
                Align2::CENTER_CENTER,
                "No groups at this level",
                FontId::proportional(14.0),
                Color32::from_gray(0x88),
            );
        }

        if self.fit_requested && !placements.is_empty() {
            self.fit_requested = false;
            self.target = self.fit_target(placements, rect);
        }
        if let Some(bounds) = self.focus_requested.take() {
            self.target = self.focus_target(bounds, rect);
        }

        // Ease toward the requested view instead of jumping to it. Zoom is
        // interpolated in log space so the perceived speed is uniform.
        if let Some(target) = self.target {
            let dt = ui.input(|input| input.stable_dt).clamp(0.0, 0.1);
            let t = 1.0 - (-dt / MOTION_TAU).exp();
            let zoom_log =
                self.transform.zoom.ln() + (target.zoom.ln() - self.transform.zoom.ln()) * t;
            let pan = self.transform.pan + (target.pan - self.transform.pan) * t;
            self.transform = Transform {
                pan,
                zoom: zoom_log.exp(),
            };
            let settled = (target.pan - pan).length() < 0.5
                && (target.zoom - self.transform.zoom).abs() < 0.002;
            if settled {
                self.transform = target;
                self.target = None;
            } else {
                ui.ctx().request_repaint();
            }
        }

        if response.dragged_by(egui::PointerButton::Primary) {
            self.target = None;
            self.transform.pan += response.drag_delta();
            ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
        }

        if let Some(pointer) = response.hover_pos() {
            let scroll = ui.input(|input| input.smooth_scroll_delta.y);
            if scroll != 0.0 {
                self.target = None;
                self.transform.zoom_at(pointer, (scroll * 0.0015).exp());
            }
        }

        let mut action = CanvasAction::default();
        let pointer = response.interact_pointer_pos();
        if response.double_clicked() {
            action.toggle = pointer.and_then(|pointer| self.hit_test(placements, pointer));
        } else if response.clicked() {
            match pointer.and_then(|pointer| self.hit_test(placements, pointer)) {
                Some(path) => action.select = Some(path),
                None => action.deselect = true,
            }
        }

        let now = Instant::now();
        let fading = visible
            .values()
            .any(|group| fade(group.appeared, now) < 1.0)
            || edges.iter().any(|edge| fade(edge.appeared, now) < 1.0);
        if fading {
            ui.ctx().request_repaint();
        }

        let view = View {
            visible,
            edges,
            placements,
            selected,
            hidden_relations,
            now,
        };
        self.draw_edges(&painter, rect, &view);
        self.draw_groups(&painter, rect, &view);
        self.draw_arrowheads(&painter, rect, &view);
        self.draw_legend(&painter, rect, &view);

        if let Some(pointer) = response.hover_pos()
            && let Some(path) = self.hit_test(placements, pointer)
            && let Some(group) = visible.get(&path)
        {
            self.draw_tooltip(&painter, pointer, group);
        }

        action
    }

    fn fit_target(
        &self,
        placements: &BTreeMap<String, Placement>,
        viewport: Rect,
    ) -> Option<Transform> {
        let mut bounds = Rect::NOTHING;
        for placement in placements.values() {
            bounds.extend_with(placement.pos);
        }
        if !bounds.is_finite() || bounds.width() <= 0.0 && bounds.height() <= 0.0 {
            return None;
        }
        let available = viewport.shrink(80.0);
        let scale_x = available.width() / bounds.width().max(1.0);
        let scale_y = available.height() / bounds.height().max(1.0);
        let zoom = scale_x.min(scale_y).clamp(MIN_ZOOM, MAX_ZOOM);
        Some(Transform {
            zoom,
            pan: viewport.center().to_vec2() - bounds.center().to_vec2() * zoom,
        })
    }

    /// Target view that brings `bounds` into view, zooming out only if needed.
    fn focus_target(&self, bounds: Rect, viewport: Rect) -> Option<Transform> {
        if !bounds.is_finite() {
            return None;
        }
        let padded = viewport.shrink(60.0);
        let screen = Rect::from_min_max(
            self.transform.to_screen(bounds.min),
            self.transform.to_screen(bounds.max),
        );
        if padded.contains_rect(screen) {
            return None;
        }

        let scale_x = padded.width() / bounds.width().max(1.0);
        let scale_y = padded.height() / bounds.height().max(1.0);
        // At most halve the zoom in one step: a huge expansion should pan
        // into view rather than jump to an unreadable scale.
        let zoom = scale_x
            .min(scale_y)
            .min(self.transform.zoom)
            .max(self.transform.zoom * 0.5)
            .clamp(MIN_ZOOM, MAX_ZOOM);
        Some(Transform {
            zoom,
            pan: padded.center().to_vec2() - bounds.center().to_vec2() * zoom,
        })
    }

    fn hit_test(&self, placements: &BTreeMap<String, Placement>, pointer: Pos2) -> Option<String> {
        placements
            .iter()
            .filter_map(|(path, placement)| {
                let center = self.transform.to_screen(placement.pos);
                let distance = center.distance(pointer);
                let reach = placement.radius * self.transform.zoom + 6.0;
                (distance <= reach).then_some((path, distance))
            })
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(path, _)| path.clone())
    }

    fn draw_edges(&self, painter: &egui::Painter, viewport: Rect, view: &View<'_>) {
        // Containment first: a faint line from each group back to its parent
        // makes an expansion legible even when the child sits off-screen.
        for (path, placement) in view.placements {
            let Some(parent) = crate::layout::parent(path) else {
                continue;
            };
            let Some(parent_placement) = view.placements.get(parent) else {
                continue;
            };
            let from = self.transform.to_screen(parent_placement.pos);
            let to = self.transform.to_screen(placement.pos);
            if !Rect::from_two_pos(from, to).intersects(viewport) {
                continue;
            }
            let alpha = group_fade(view.visible, path, view.now) * dim(path, view.selected);
            painter.line_segment(
                [from, to],
                Stroke::new(1.0, Color32::from_white_alpha((30.0 * alpha) as u8)),
            );
        }

        for edge in view.edges {
            let (Some(source), Some(target)) = (
                view.placements.get(&edge.source),
                view.placements.get(&edge.target),
            ) else {
                continue;
            };
            if edge.source == edge.target {
                continue;
            }
            if view.hidden_relations.contains(&edge.relation) {
                continue;
            }
            let from = self.transform.to_screen(source.pos);
            let to = self.transform.to_screen(target.pos);
            if !Rect::from_two_pos(from, to).intersects(viewport) {
                continue;
            }
            let width = (1.0 + (edge.count as f32).ln()) * self.transform.zoom.clamp(0.4, 1.6);
            let alpha = 0.65
                * fade(edge.appeared, view.now)
                * dim(&edge.source, view.selected).min(dim(&edge.target, view.selected));
            let color = relation_color(edge.relation).gamma_multiply(alpha);
            painter.line_segment([from, to], Stroke::new(width, color));
        }
    }

    fn draw_groups(&self, painter: &egui::Painter, viewport: Rect, view: &View<'_>) {
        let zoom = self.transform.zoom;
        let mut labels: Vec<(u32, Pos2, String, f32, f32)> = Vec::new();
        for (path, placement) in view.placements {
            let center = self.transform.to_screen(placement.pos);
            let radius = (placement.radius * zoom).max(2.0);
            if !viewport.expand(radius + 60.0).contains(center) {
                continue;
            }
            let group = view.visible.get(path);
            let alpha = group_fade(view.visible, path, view.now) * dim(path, view.selected);
            let depth = crate::layout::depth(path);
            let fill = group_color(depth).gamma_multiply(alpha);
            painter.circle_filled(center, radius, fill);
            painter.circle_stroke(
                center,
                radius,
                Stroke::new(
                    if view.selected == Some(path.as_str()) {
                        2.5
                    } else {
                        1.0
                    },
                    if view.selected == Some(path.as_str()) {
                        Color32::WHITE.gamma_multiply(alpha)
                    } else {
                        fill.gamma_multiply(0.6)
                    },
                ),
            );

            if group.is_some_and(|group| group.expanded) {
                painter.circle_filled(
                    center,
                    (radius * 0.3).max(1.5),
                    Color32::WHITE.gamma_multiply(alpha),
                );
            }

            if zoom >= LABEL_ZOOM && in_focus(path, view.selected) {
                labels.push((
                    group.map_or(1, |group| group.subtree_nodes),
                    center + Vec2::new(radius + 6.0, 0.0),
                    short_label(path),
                    (12.0 * zoom).clamp(9.0, 16.0),
                    alpha,
                ));
            }
            if zoom >= COUNT_ZOOM
                && radius > 14.0
                && let Some(group) = group
            {
                painter.text(
                    center,
                    Align2::CENTER_CENTER,
                    group.subtree_nodes.to_string(),
                    FontId::proportional((10.0 * zoom).clamp(8.0, 12.0)),
                    Color32::from_black_alpha((255.0 * alpha) as u8),
                );
            }
        }

        // Label the most important nodes first and cap the total: on a dense
        // level every label drawn means no label readable.
        labels.sort_by_key(|(subtree, ..)| std::cmp::Reverse(*subtree));
        for (_, pos, label, size, alpha) in labels.into_iter().take(MAX_LABELS) {
            painter.text(
                pos,
                Align2::LEFT_CENTER,
                label,
                FontId::proportional(size),
                Color32::from_rgb(0xc9, 0xcf, 0xd9).gamma_multiply(alpha),
            );
        }
    }

    /// Relation key in the canvas corner, limited to relations on screen.
    fn draw_legend(&self, painter: &egui::Painter, viewport: Rect, view: &View<'_>) {
        let entries: Vec<(EdgeRelation, String, f32)> = RELATIONS
            .iter()
            .filter(|relation| {
                view.edges
                    .iter()
                    .any(|edge| edge.relation == **relation && edge.source != edge.target)
            })
            .map(|relation| {
                let hidden = view.hidden_relations.contains(relation);
                (
                    *relation,
                    format!(
                        "{}{}",
                        relation.as_str(),
                        if hidden { " (hidden)" } else { "" }
                    ),
                    if hidden { 0.35 } else { 0.9 },
                )
            })
            .collect();
        if entries.is_empty() {
            return;
        }

        let font = FontId::proportional(11.0);
        let row_height = 16.0;
        let padding = 6.0;
        let width = entries
            .iter()
            .map(|(_, label, _)| label.len() as f32 * 6.2 + 24.0)
            .fold(0.0, f32::max);
        let height = entries.len() as f32 * row_height + padding * 2.0;
        let origin = Pos2::new(viewport.left() + 10.0, viewport.bottom() - height - 10.0);
        painter.rect_filled(
            Rect::from_min_size(origin, Vec2::new(width, height)),
            CornerRadius::same(4),
            Color32::from_black_alpha(150),
        );

        for (index, (relation, label, alpha)) in entries.iter().enumerate() {
            let y = origin.y + padding + index as f32 * row_height + row_height / 2.0;
            painter.line_segment(
                [
                    Pos2::new(origin.x + padding, y),
                    Pos2::new(origin.x + padding + 14.0, y),
                ],
                Stroke::new(2.0, relation_color(*relation).gamma_multiply(*alpha)),
            );
            painter.text(
                Pos2::new(origin.x + padding + 20.0, y),
                Align2::LEFT_CENTER,
                label,
                font.clone(),
                Color32::from_gray(0xcf).gamma_multiply(*alpha),
            );
        }
    }

    /// Direction markers, drawn after the nodes so a circle never covers them.
    fn draw_arrowheads(&self, painter: &egui::Painter, viewport: Rect, view: &View<'_>) {
        let zoom = self.transform.zoom;
        if zoom < ARROW_ZOOM {
            return;
        }
        for edge in view.edges {
            if edge.source == edge.target || view.hidden_relations.contains(&edge.relation) {
                continue;
            }
            let (Some(source), Some(target)) = (
                view.placements.get(&edge.source),
                view.placements.get(&edge.target),
            ) else {
                continue;
            };
            let from = self.transform.to_screen(source.pos);
            let to = self.transform.to_screen(target.pos);
            if !Rect::from_two_pos(from, to).intersects(viewport) {
                continue;
            }
            let span = to - from;
            if span.length() < 24.0 {
                continue;
            }

            let direction = span.normalized();
            let tip = to - direction * (target.radius * zoom + 2.0).max(5.0);
            let size = (9.0 * zoom).clamp(6.0, 14.0);
            let side = Vec2::new(-direction.y, direction.x) * size * 0.5;
            let alpha = 0.9
                * fade(edge.appeared, view.now)
                * dim(&edge.source, view.selected).min(dim(&edge.target, view.selected));
            painter.add(egui::Shape::convex_polygon(
                vec![
                    tip,
                    tip - direction * size + side,
                    tip - direction * size - side,
                ],
                relation_color(edge.relation).gamma_multiply(alpha),
                Stroke::NONE,
            ));
        }
    }

    fn draw_tooltip(&self, painter: &egui::Painter, pointer: Pos2, group: &VisibleGroup) {
        let hidden = if group.truncated > 0 {
            format!("\n+{} groups hidden", group.truncated)
        } else {
            String::new()
        };
        let text = format!(
            "{}\n{} in subtree, {} direct{}",
            group.path, group.subtree_nodes, group.direct_nodes, hidden
        );
        let galley = painter.layout_no_wrap(
            text,
            FontId::proportional(12.0),
            Color32::from_rgb(0xe6, 0xe9, 0xef),
        );
        let pos = pointer + Vec2::new(14.0, 14.0);
        let background = Rect::from_min_size(pos, galley.size()).expand(6.0);
        painter.rect_filled(
            background,
            CornerRadius::same(4),
            Color32::from_black_alpha(225),
        );
        painter.galley(pos, galley, Color32::WHITE);
    }
}

/// 0..1 fade-in progress of an item that appeared at `appeared`.
fn fade(appeared: Instant, now: Instant) -> f32 {
    ((now - appeared).as_secs_f32() / FADE_SECS).clamp(0.0, 1.0)
}

/// Whether `path` is inside the selected focus: the selection itself, an
/// ancestor or a descendant. Everything is in focus when nothing is selected.
fn in_focus(path: &str, selected: Option<&str>) -> bool {
    let Some(selected) = selected else {
        return true;
    };
    path == selected
        || crate::layout::is_ancestor(path, selected)
        || crate::layout::is_ancestor(selected, path)
}

/// Opacity multiplier for a path outside the focus.
fn dim(path: &str, selected: Option<&str>) -> f32 {
    if in_focus(path, selected) {
        1.0
    } else {
        DIM_ALPHA
    }
}

/// Fade-in progress of a visible group; fully opaque when unknown.
fn group_fade(visible: &BTreeMap<String, VisibleGroup>, path: &str, now: Instant) -> f32 {
    visible
        .get(path)
        .map_or(1.0, |group| fade(group.appeared, now))
}

/// Last path segment, truncated for the label.
fn short_label(path: &str) -> String {
    let segment = path
        .rsplit('/')
        .find(|segment| !segment.is_empty())
        .unwrap_or(path);
    if segment.chars().count() > 24 {
        format!("{}...", segment.chars().take(21).collect::<String>())
    } else {
        segment.to_string()
    }
}

fn group_color(depth: usize) -> Color32 {
    const PALETTE: [Color32; 6] = [
        Color32::from_rgb(0x5b, 0x8f, 0xd6),
        Color32::from_rgb(0x56, 0xb4, 0x9c),
        Color32::from_rgb(0xc9, 0x94, 0x4c),
        Color32::from_rgb(0x9a, 0x7f, 0xd1),
        Color32::from_rgb(0xcf, 0x6f, 0x8a),
        Color32::from_rgb(0x7d, 0xa8, 0x4f),
    ];
    PALETTE[depth % PALETTE.len()]
}

fn relation_color(relation: EdgeRelation) -> Color32 {
    match relation {
        EdgeRelation::RelatesTo => Color32::from_rgb(0x5b, 0x8f, 0xd6),
        EdgeRelation::DependsOn => Color32::from_rgb(0xd0, 0x8a, 0x45),
        EdgeRelation::Implements => Color32::from_rgb(0x69, 0xb8, 0x7a),
        EdgeRelation::Calls => Color32::from_rgb(0x9a, 0x7f, 0xd1),
        EdgeRelation::Supersedes => Color32::from_rgb(0xd1, 0x5b, 0x5b),
    }
}
