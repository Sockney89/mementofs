//! The viewer window: tray integration, graph state and panels.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use eframe::egui;
use mementofs::ipc::Endpoint;
use mementofs::store::{GraphLevel, NodePage};
use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{TrayIcon, TrayIconBuilder};

use crate::cache::{CacheKey, GraphCache};
use crate::canvas::{Canvas, VisibleEdge, VisibleGroup};
use crate::client::{GraphClient, IpcTransport};
use crate::graph::{GraphQuery, GraphReply, NodeDetail};
use crate::layout;

/// How often the daemon fingerprint is polled for cache invalidation.
const POLL_INTERVAL: Duration = Duration::from_secs(5);
/// Hard cap on the UI-side graph cache.
const CACHE_BUDGET: usize = 64 * 1024 * 1024;
/// Keep the aggregate graph small enough to stay interactive.
const MAX_VISIBLE_GROUPS: usize = 1_000;
const MAX_EDGES: usize = 4_000;

/// The viewer window and its tray icon.
pub struct ViewerApp {
    /// Kept alive for the lifetime of the app; dropping it removes the icon.
    _tray: Option<TrayIcon>,
    menu_events: Receiver<MenuEvent>,
    show_id: MenuId,
    quit_id: MenuId,
    should_quit: bool,

    data_dir: PathBuf,
    client: GraphClient,
    cache: GraphCache,
    status: String,
    /// Daemon identity + size fingerprint; a change clears the cache.
    fingerprint: Option<(u64, u64, u64)>,
    last_poll: Instant,

    visible: BTreeMap<String, VisibleGroup>,
    placements: BTreeMap<String, layout::Placement>,
    edges: Vec<VisibleEdge>,
    expanded: BTreeSet<String>,
    root_loaded: bool,
    selected: Option<String>,
    page: Option<PageState>,
    detail: Option<DetailState>,
    canvas: Canvas,
}

struct PageState {
    prefix: String,
    page: NodePage,
}

struct DetailState {
    path: String,
    detail: NodeDetail,
}

impl ViewerApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let ctx = cc.egui_ctx.clone();
        let (sender, menu_events) = channel();
        // The handler runs on the platform event-loop thread. Waking egui
        // here keeps the tray responsive while the window is hidden.
        MenuEvent::set_event_handler(Some(Arc::new(move |event| {
            let _ = sender.send(event);
            ctx.request_repaint();
        })));

        let menu = Menu::new();
        let show = MenuItem::new("Show graph", true, None);
        let quit = MenuItem::new("Quit", true, None);
        let _ = menu.append_items(&[&show, &PredefinedMenuItem::separator(), &quit]);

        // Created after the event loop starts (eframe calls us from it), which
        // is what the Windows and macOS backends require.
        let tray = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_icon(tray_icon())
            .with_tooltip("MementoFS graph viewer")
            .build()
            .ok();

        let data_dir = resolve_data_dir();
        let endpoint = Endpoint::for_data_dir(&data_dir);
        let repaint = cc.egui_ctx.clone();
        let client = GraphClient::spawn(IpcTransport::new(endpoint), move || {
            repaint.request_repaint()
        });

        let app = Self {
            _tray: tray,
            menu_events,
            show_id: show.id().clone(),
            quit_id: quit.id().clone(),
            should_quit: false,
            data_dir,
            client,
            cache: GraphCache::new(CACHE_BUDGET),
            status: "loading root level".to_string(),
            fingerprint: None,
            last_poll: Instant::now(),
            visible: BTreeMap::new(),
            placements: BTreeMap::new(),
            edges: Vec::new(),
            expanded: BTreeSet::new(),
            root_loaded: false,
            selected: None,
            page: None,
            detail: None,
            canvas: Canvas::default(),
        };
        app.client.request(GraphQuery::Level { prefix: None });
        app
    }

    fn invalidate_and_reload(&mut self) {
        self.client.invalidate();
        self.cache.clear();
        self.edges.clear();
        for prefix in std::mem::take(&mut self.expanded) {
            self.client.request(GraphQuery::Level {
                prefix: Some(prefix),
            });
        }
        self.client.request(GraphQuery::Level { prefix: None });
    }

    /// Expand a group, or collapse it if it is already expanded.
    fn toggle(&mut self, path: String) {
        if self.expanded.contains(&path) {
            self.collapse(&path);
            return;
        }

        let cached = self
            .cache
            .get(&CacheKey::Level(Some(path.clone())))
            .cloned();
        if let Some(GraphReply::Level {
            level,
            truncated_groups,
            ..
        }) = cached
        {
            self.apply_level(Some(path), level, truncated_groups);
        } else {
            self.status = format!("loading {path}");
            self.client.request(GraphQuery::Level { prefix: Some(path) });
        }
    }

    fn apply_level(&mut self, prefix: Option<String>, level: GraphLevel, truncated_groups: usize) {
        let new_groups = level
            .groups
            .iter()
            .filter(|group| !self.visible.contains_key(&group.path))
            .count();
        if self.visible.len() + new_groups > MAX_VISIBLE_GROUPS {
            self.status = format!(
                "too many groups visible (max {MAX_VISIBLE_GROUPS}); collapse something first"
            );
            return;
        }

        let now = Instant::now();
        for group in level.groups {
            let expanded = self.expanded.contains(&group.path);
            match self.visible.entry(group.path.clone()) {
                std::collections::btree_map::Entry::Occupied(mut entry) => {
                    let existing = entry.get_mut();
                    existing.subtree_nodes = group.subtree_nodes;
                    existing.direct_nodes = group.direct_nodes;
                    existing.last_updated = group.last_updated;
                    existing.expanded = expanded;
                }
                std::collections::btree_map::Entry::Vacant(entry) => {
                    entry.insert(VisibleGroup {
                        path: group.path,
                        subtree_nodes: group.subtree_nodes,
                        direct_nodes: group.direct_nodes,
                        last_updated: group.last_updated,
                        expanded,
                        appeared: now,
                    });
                }
            }
        }
        if let Some(prefix) = &prefix {
            self.expanded.insert(prefix.clone());
            if let Some(group) = self.visible.get_mut(prefix) {
                group.expanded = true;
            }
        }

        let level_key = prefix.clone().unwrap_or_else(|| "/".to_string());
        self.edges.retain(|edge| edge.level != level_key);
        for edge in level.edges {
            let Some(target) = edge.target else {
                continue;
            };
            let (Some(source), Some(target)) = (
                self.resolve_visible(&edge.source),
                self.resolve_visible(&target),
            ) else {
                continue;
            };
            self.edges.push(VisibleEdge {
                source,
                target,
                relation: edge.relation,
                count: edge.count,
                level: level_key.clone(),
                appeared: now,
            });
        }
        if self.edges.len() > MAX_EDGES {
            self.edges.sort_by_key(|edge| std::cmp::Reverse(edge.count));
            self.edges.truncate(MAX_EDGES);
        }

        self.relayout();
        // An expansion should be visible: bring the parent and its new
        // children into view instead of leaving them off-screen.
        if let Some(prefix) = &prefix {
            let mut bounds = egui::Rect::NOTHING;
            if let Some(placement) = self.placements.get(prefix) {
                bounds.extend_with(placement.pos);
            }
            for (path, placement) in &self.placements {
                if layout::parent(path) == Some(prefix.as_str()) {
                    bounds.extend_with(placement.pos);
                }
            }
            if bounds.is_finite() {
                self.canvas.request_focus(bounds.expand(60.0));
            }
        }
        let first_load = !self.root_loaded;
        self.root_loaded = true;
        if first_load {
            self.canvas.request_fit();
        }
        self.status = format!(
            "{} groups, {} edges{}",
            self.visible.len(),
            self.edges.len(),
            if truncated_groups > 0 {
                format!(" (+{truncated_groups} groups hidden)")
            } else {
                String::new()
            }
        );
    }

    fn collapse(&mut self, path: &str) {
        self.expanded.remove(path);
        if let Some(group) = self.visible.get_mut(path) {
            group.expanded = false;
        }
        let descendants = format!("{path}/");
        self.visible
            .retain(|candidate, _| candidate == path || !candidate.starts_with(&descendants));

        let visible = &self.visible;
        self.edges.retain(|edge| {
            edge.level != path
                && !edge.level.starts_with(&descendants)
                && visible.contains_key(&edge.source)
                && visible.contains_key(&edge.target)
        });

        if self
            .selected
            .as_deref()
            .is_some_and(|selected| selected != path && selected.starts_with(&descendants))
        {
            self.selected = None;
            self.page = None;
            self.detail = None;
        }
        self.relayout();
        self.status = format!("{} groups, {} edges", self.visible.len(), self.edges.len());
    }

    fn resolve_visible(&self, path: &str) -> Option<String> {
        let mut candidate = path;
        loop {
            if self.visible.contains_key(candidate) {
                return Some(candidate.to_string());
            }
            candidate = layout::parent(candidate)?;
        }
    }

    fn relayout(&mut self) {
        let nodes: BTreeMap<String, u32> = self
            .visible
            .iter()
            .map(|(path, group)| (path.clone(), group.subtree_nodes))
            .collect();
        self.placements = layout::place(&nodes);
    }

    /// Drain worker replies; runs while the window is hidden too.
    fn pump(&mut self) {
        for reply in self.client.poll() {
            // Levels, pages and node details are cached; stats and failures
            // are ignored by the cache itself.
            self.cache.insert(reply.clone());
            match reply {
                GraphReply::Level {
                    prefix,
                    level,
                    truncated_groups,
                } => self.apply_level(prefix, level, truncated_groups),
                GraphReply::Nodes { prefix, page, .. } => {
                    self.page = Some(PageState { prefix, page });
                }
                GraphReply::Node { path, detail } => {
                    self.detail = Some(DetailState { path, detail });
                }
                GraphReply::Stats {
                    nodes,
                    wal_bytes,
                    pid,
                    ..
                } => {
                    let fingerprint = (pid, nodes, wal_bytes);
                    if self
                        .fingerprint
                        .is_some_and(|previous| previous != fingerprint)
                    {
                        self.invalidate_and_reload();
                    }
                    self.fingerprint = Some(fingerprint);
                }
                GraphReply::Failed { query, error } => {
                    self.status = format!("daemon unavailable: {error}");
                    if let GraphQuery::Level {
                        prefix: Some(prefix),
                    } = query
                    {
                        self.expanded.remove(&prefix);
                    }
                }
            }
        }

        if self.last_poll.elapsed() >= POLL_INTERVAL {
            self.client.request(GraphQuery::Stats);
            self.last_poll = Instant::now();
        }
    }

    fn toolbar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            if ui.button("Reload").clicked() {
                self.invalidate_and_reload();
            }
            if ui.button("Fit").clicked() {
                self.canvas.request_fit();
            }
            ui.separator();
            ui.label(&self.status);
        });
        ui.horizontal(|ui| {
            ui.small(format!(
                "data dir: {} · cache: {} entries, {} KiB",
                self.data_dir.display(),
                self.cache.len(),
                self.cache.bytes() / 1024
            ));
        });
    }

    fn details(&mut self, ui: &mut egui::Ui) {
        let Some(selected) = self.selected.clone() else {
            ui.weak("No group selected.");
            return;
        };

        if let Some(group) = self.visible.get(&selected) {
            ui.heading(&group.path);
            ui.label(format!(
                "{} nodes in subtree, {} direct",
                group.subtree_nodes, group.direct_nodes
            ));
            ui.small(format!("last updated {}", group.last_updated));
            ui.separator();
            if group.direct_nodes > 0 && ui.button("List notes").clicked() {
                self.client.request(GraphQuery::Nodes {
                    prefix: selected.clone(),
                    cursor: None,
                    limit: 100,
                });
            }
        }

        if let Some(page) = &self.page {
            ui.separator();
            ui.small(format!("notes under {}", page.prefix));
            let mut open = None;
            for summary in &page.page.nodes {
                if ui
                    .selectable_label(false, format!("{}  [{}]", summary.title, summary.path))
                    .clicked()
                {
                    open = Some(summary.path.clone());
                }
            }
            if let Some(cursor) = &page.page.next_cursor
                && ui.button("Next page").clicked()
            {
                self.client.request(GraphQuery::Nodes {
                    prefix: page.prefix.clone(),
                    cursor: Some(cursor.clone()),
                    limit: 100,
                });
            }
            if let Some(path) = open {
                self.client.request(GraphQuery::Node { path });
            }
        }

        if let Some(detail) = &self.detail {
            ui.separator();
            match &detail.detail {
                NodeDetail::Found { node, rendered } => {
                    ui.strong(format!("{}  [{}]", node.title, detail.path));
                    egui::ScrollArea::vertical().show(ui, |ui| {
                        ui.monospace(rendered);
                    });
                }
                NodeDetail::NotFound => {
                    ui.weak(format!("{}: not found", detail.path));
                }
                NodeDetail::Expired => {
                    ui.weak(format!("{}: expired", detail.path));
                }
            }
        }
    }
}

impl eframe::App for ViewerApp {
    /// Runs even while the window is hidden, so tray events and close-to-tray
    /// keep working when only the tray icon is visible.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        while let Ok(event) = self.menu_events.try_recv() {
            if event.id == self.show_id {
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            } else if event.id == self.quit_id {
                self.should_quit = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }

        if ctx.input(|input| input.viewport().close_requested()) && !self.should_quit {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        }

        self.pump();
        // Keep the fingerprint poll alive while the window is idle.
        ctx.request_repaint_after(POLL_INTERVAL);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        egui::Panel::top("toolbar").show(ui, |ui| self.toolbar(ui));
        egui::Panel::right("details")
            .default_size(340.0)
            .show(ui, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| self.details(ui));
            });
        egui::CentralPanel::default().show(ui, |ui| {
            let action = self.canvas.show(
                ui,
                &self.visible,
                &self.placements,
                &self.edges,
                self.selected.as_deref(),
            );
            if let Some(path) = action.toggle {
                self.toggle(path);
            }
            if let Some(path) = action.select {
                self.selected = Some(path);
                self.page = None;
                self.detail = None;
            } else if action.deselect {
                self.selected = None;
                self.page = None;
                self.detail = None;
            }
        });
    }
}

/// `--data-dir` / `MEMENTOFS_DATA_DIR`, else the platform default.
fn resolve_data_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("MEMENTOFS_DATA_DIR") {
        return PathBuf::from(dir);
    }
    let mut args = std::env::args_os().skip(1);
    while let Some(arg) = args.next() {
        if arg.to_str() == Some("--data-dir")
            && let Some(dir) = args.next()
        {
            return PathBuf::from(dir);
        }
    }
    mementofs::default_data_dir().unwrap_or_default()
}

/// A simple generated tray icon, so the crate needs no binary asset yet.
fn tray_icon() -> tray_icon::Icon {
    const SIZE: u32 = 32;
    let mut rgba = vec![0_u8; (SIZE * SIZE * 4) as usize];
    let center = (SIZE as f32 - 1.0) / 2.0;
    let radius = center - 2.0;
    for y in 0..SIZE {
        for x in 0..SIZE {
            let dx = x as f32 - center;
            let dy = y as f32 - center;
            if dx * dx + dy * dy <= radius * radius {
                let offset = ((y * SIZE + x) * 4) as usize;
                rgba[offset..offset + 4].copy_from_slice(&[0x4f, 0x8f, 0xd8, 0xff]);
            }
        }
    }
    tray_icon::Icon::from_rgba(rgba, SIZE, SIZE).expect("32x32 RGBA is a valid tray icon")
}
