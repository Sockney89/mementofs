//! The viewer window: tray integration, graph state and panels.

use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use eframe::egui;
use mementofs::ipc::Endpoint;
use mementofs::store::{GraphLevel, NodePage, NodeSummary};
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

/// Held for the process lifetime: a second viewer exits instead of adding a
/// second window and tray icon.
pub struct InstanceLock {
    _file: std::fs::File,
}

/// Try to become the single UI instance for `data_dir`.
pub fn acquire_instance_lock(data_dir: &std::path::Path) -> Option<InstanceLock> {
    std::fs::create_dir_all(data_dir).ok()?;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(data_dir.join("ui.lock"))
        .ok()?;
    fs4::FileExt::try_lock(&file).ok()?;
    Some(InstanceLock { _file: file })
}

/// What the UI knows about the daemon behind the graph RPCs.
#[derive(Debug, Clone, PartialEq, Eq)]
enum DaemonState {
    Checking,
    Running,
    NotRunning,
    Incompatible(String),
    Unreachable(String),
}

/// Classify a failed graph request from its error text.
fn daemon_state_for_error(error: &str) -> DaemonState {
    if error.contains("Method not found") {
        DaemonState::Incompatible(
            "the running daemon is older than this viewer (graph RPCs missing)".to_string(),
        )
    } else if error.contains("os error 2")
        || error.contains("cannot find the file")
        || error.contains("No such file")
        || error.contains("refused")
    {
        DaemonState::NotRunning
    } else {
        DaemonState::Unreachable(error.to_string())
    }
}

/// Protocol check against the discovery file, before connecting.
fn initial_daemon_state(data_dir: &Path) -> DaemonState {
    match mementofs::daemon::read_discovery(data_dir) {
        Some(discovery) if discovery.protocol != mementofs::daemon::IPC_PROTOCOL_VERSION => {
            DaemonState::Incompatible(format!(
                "daemon protocol {} does not match this viewer ({})",
                discovery.protocol,
                mementofs::daemon::IPC_PROTOCOL_VERSION
            ))
        }
        _ => DaemonState::Checking,
    }
}

/// Locate the MementoFS executable for the daemon launch.
fn daemon_binary() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("MEMENTOFS_BIN") {
        return Some(PathBuf::from(path));
    }
    let exe_name = if cfg!(windows) {
        "mementofs.exe"
    } else {
        "mementofs"
    };
    if let Ok(current) = std::env::current_exe()
        && let Some(sibling) = current.parent().map(|dir| dir.join(exe_name))
        && sibling.is_file()
    {
        return Some(sibling);
    }
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|dir| dir.join(exe_name))
            .find(|candidate| candidate.is_file())
    })
}

/// Spawn the daemon detached, logging to the data directory.
fn start_daemon(data_dir: &Path) -> Result<(), String> {
    let binary = daemon_binary()
        .ok_or_else(|| "cannot find the mementofs executable; set MEMENTOFS_BIN".to_string())?;
    let mut command = std::process::Command::new(binary);
    command
        .arg("daemon")
        .arg("--data-dir")
        .arg(data_dir)
        .arg("--log-file")
        .arg(data_dir.join("daemon.log"))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
        .spawn()
        .map(|_| ())
        .map_err(|error| error.to_string())
}

/// The viewer window and its tray icon.
pub struct ViewerApp {
    /// Kept alive for the lifetime of the app; dropping it removes the icon.
    _tray: Option<TrayIcon>,
    /// Kept alive for the lifetime of the process; a second viewer exits.
    _instance: InstanceLock,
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
    daemon: DaemonState,
    /// Set while a daemon start is being awaited.
    starting_since: Option<Instant>,
    started: Instant,
    log: VecDeque<String>,
    /// Queries queued or in flight, for the loading indicator.
    pending: HashSet<CacheKey>,

    visible: BTreeMap<String, VisibleGroup>,
    placements: BTreeMap<String, layout::Placement>,
    edges: Vec<VisibleEdge>,
    expanded: BTreeSet<String>,
    root_loaded: bool,
    selected: Option<String>,
    page: Option<PageState>,
    detail: Option<DetailState>,
    search: String,
    search_results: Vec<NodeSummary>,
    /// Path the search is trying to reveal by expanding its ancestors.
    reveal: Option<String>,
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
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        data_dir: PathBuf,
        instance: InstanceLock,
    ) -> Self {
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
            .build();
        let tray_error = tray.as_ref().err().map(ToString::to_string);
        let tray = tray.ok();

        let endpoint = Endpoint::for_data_dir(&data_dir);
        let repaint = cc.egui_ctx.clone();
        let client = GraphClient::spawn(IpcTransport::new(endpoint), move || {
            repaint.request_repaint()
        });

        let daemon = initial_daemon_state(&data_dir);
        let mut app = Self {
            _tray: tray,
            _instance: instance,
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
            daemon,
            starting_since: None,
            started: Instant::now(),
            log: VecDeque::new(),
            pending: HashSet::new(),
            visible: BTreeMap::new(),
            placements: BTreeMap::new(),
            edges: Vec::new(),
            expanded: BTreeSet::new(),
            root_loaded: false,
            selected: None,
            page: None,
            detail: None,
            search: String::new(),
            search_results: Vec::new(),
            reveal: None,
            canvas: Canvas::default(),
        };
        if let Some(error) = tray_error {
            app.log(format!("tray icon unavailable: {error}"));
        }
        app.request(GraphQuery::Level { prefix: None });
        app
    }

    fn log(&mut self, message: impl Into<String>) {
        const MAX_LOG: usize = 100;
        if self.log.len() == MAX_LOG {
            self.log.pop_front();
        }
        self.log.push_back(format!(
            "[{:>6.1}s] {}",
            self.started.elapsed().as_secs_f32(),
            message.into()
        ));
    }

    /// Queue a query and remember it for the loading indicator.
    fn request(&mut self, query: GraphQuery) {
        if let Some(key) = CacheKey::for_query(&query) {
            self.pending.insert(key);
        }
        self.client.request(query);
    }

    fn start_daemon(&mut self) {
        match start_daemon(&self.data_dir) {
            Ok(()) => {
                self.log("daemon start requested");
                self.daemon = DaemonState::Checking;
                self.starting_since = Some(Instant::now());
                self.request(GraphQuery::Stats);
            }
            Err(error) => {
                self.log(format!("cannot start daemon: {error}"));
                self.daemon = DaemonState::Unreachable(error);
            }
        }
    }

    fn retry_daemon(&mut self) {
        self.daemon = initial_daemon_state(&self.data_dir);
        if self.daemon == DaemonState::Checking {
            self.request(GraphQuery::Stats);
        }
        if !self.root_loaded {
            self.request(GraphQuery::Level { prefix: None });
        }
    }

    fn invalidate_and_reload(&mut self) {
        self.client.invalidate();
        self.pending.clear();
        self.cache.clear();
        self.edges.clear();
        for prefix in std::mem::take(&mut self.expanded) {
            self.request(GraphQuery::Level {
                prefix: Some(prefix),
            });
        }
        self.request(GraphQuery::Level { prefix: None });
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
            self.request(GraphQuery::Level { prefix: Some(path) });
        }
    }

    fn run_search(&mut self) {
        let text = self.search.trim().to_string();
        if text.is_empty() {
            self.search_results.clear();
            return;
        }
        self.request(GraphQuery::Find { text });
    }

    /// Select `path` in the graph, expanding its ancestors one level at a time.
    fn reveal_path(&mut self, path: String) {
        self.reveal = Some(path);
        self.reveal_step();
    }

    fn reveal_step(&mut self) {
        let Some(target) = self.reveal.clone() else {
            return;
        };

        if self.visible.contains_key(&target) {
            self.selected = Some(target.clone());
            self.page = None;
            self.detail = None;
            if let Some(placement) = self.placements.get(&target) {
                self.canvas.request_focus(egui::Rect::from_center_size(
                    placement.pos,
                    egui::vec2(160.0, 160.0),
                ));
            }
            self.reveal = None;
            return;
        }

        // Deepest visible ancestor decides the next step.
        let mut node = target.as_str();
        while let Some(parent) = layout::parent(node) {
            if self.visible.contains_key(parent) {
                if self.expanded.contains(parent) {
                    self.status = format!("{target} is not in the visible level");
                    self.reveal = None;
                } else if !self
                    .pending
                    .contains(&CacheKey::Level(Some(parent.to_string())))
                {
                    self.toggle(parent.to_string());
                }
                return;
            }
            node = parent;
        }

        if !self.pending.contains(&CacheKey::Level(None)) {
            self.request(GraphQuery::Level { prefix: None });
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
                        truncated: 0,
                        appeared: now,
                    });
                }
            }
        }
        if let Some(prefix) = &prefix {
            self.expanded.insert(prefix.clone());
            if let Some(group) = self.visible.get_mut(prefix) {
                group.expanded = true;
                group.truncated = truncated_groups;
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
        self.reveal_step();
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
            if let Some(key) = reply.cache_key() {
                self.pending.remove(&key);
            }
            // Levels, pages and node details are cached; stats and failures
            // are ignored by the cache itself.
            self.cache.insert(reply.clone());
            match reply {
                GraphReply::Level {
                    prefix,
                    level,
                    truncated_groups,
                } => {
                    self.daemon = DaemonState::Running;
                    self.starting_since = None;
                    self.apply_level(prefix, level, truncated_groups);
                }
                GraphReply::Nodes { prefix, page, .. } => {
                    self.daemon = DaemonState::Running;
                    self.page = Some(PageState { prefix, page });
                }
                GraphReply::Node { path, detail } => {
                    self.daemon = DaemonState::Running;
                    self.detail = Some(DetailState { path, detail });
                }
                GraphReply::Search { nodes, .. } => {
                    self.daemon = DaemonState::Running;
                    self.search_results = nodes;
                }
                GraphReply::Stats {
                    nodes,
                    wal_bytes,
                    pid,
                    ..
                } => {
                    self.daemon = DaemonState::Running;
                    self.starting_since = None;
                    let fingerprint = (pid, nodes, wal_bytes);
                    if self
                        .fingerprint
                        .is_some_and(|previous| previous != fingerprint)
                    {
                        self.log("store changed; refreshing the graph");
                        self.invalidate_and_reload();
                    }
                    self.fingerprint = Some(fingerprint);
                }
                GraphReply::Failed { query, error } => {
                    if let Some(key) = CacheKey::for_query(&query) {
                        self.pending.remove(&key);
                    }
                    self.log(format!("request failed: {error}"));
                    self.daemon = daemon_state_for_error(&error);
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

        // Poll the fingerprint, faster while a daemon start is awaited.
        let interval = if self.starting_since.is_some() {
            Duration::from_millis(500)
        } else {
            POLL_INTERVAL
        };
        if self.last_poll.elapsed() >= interval {
            self.request(GraphQuery::Stats);
            self.last_poll = Instant::now();
        }
        if let Some(since) = self.starting_since
            && since.elapsed() > Duration::from_secs(10)
        {
            self.log("daemon did not answer after start");
            self.daemon = DaemonState::Unreachable("daemon did not answer after start".to_string());
            self.starting_since = None;
        }
    }

    fn toolbar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            match self.daemon.clone() {
                DaemonState::Running => {
                    ui.colored_label(egui::Color32::from_rgb(0x69, 0xb8, 0x7a), "daemon running");
                }
                DaemonState::Checking => {
                    ui.spinner();
                    ui.label("checking daemon...");
                }
                DaemonState::NotRunning => {
                    ui.colored_label(
                        egui::Color32::from_rgb(0xd0, 0x8a, 0x45),
                        "daemon not running",
                    );
                    if ui.button("Start daemon").clicked() {
                        self.start_daemon();
                    }
                }
                DaemonState::Incompatible(message) => {
                    ui.colored_label(egui::Color32::from_rgb(0xd0, 0x8a, 0x45), message);
                }
                DaemonState::Unreachable(message) => {
                    ui.colored_label(egui::Color32::from_rgb(0xd1, 0x5b, 0x5b), message);
                }
            }
            if ui.button("Retry").clicked() {
                self.retry_daemon();
            }
            ui.separator();
            if !self.pending.is_empty() {
                ui.spinner();
            }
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
        self.details_content(ui);
        ui.separator();
        egui::CollapsingHeader::new(format!("Log ({})", self.log.len())).show(ui, |ui| {
            egui::ScrollArea::vertical()
                .max_height(160.0)
                .show(ui, |ui| {
                    for line in &self.log {
                        ui.monospace(line);
                    }
                });
        });
    }

    fn details_content(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            let response = ui.add(
                egui::TextEdit::singleline(&mut self.search)
                    .hint_text("search notes")
                    .desired_width(180.0),
            );
            if response.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter)) {
                self.run_search();
            }
            if ui.button("Search").clicked() {
                self.run_search();
            }
        });
        if !self.search_results.is_empty() {
            let mut reveal = None;
            for result in &self.search_results {
                if ui
                    .selectable_label(false, format!("{}  [{}]", result.title, result.path))
                    .clicked()
                {
                    reveal = Some(result.path.clone());
                }
            }
            if let Some(path) = reveal {
                self.reveal_path(path);
            }
            ui.separator();
        }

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
                self.request(GraphQuery::Nodes {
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
                self.request(GraphQuery::Nodes {
                    prefix: page.prefix.clone(),
                    cursor: Some(cursor.clone()),
                    limit: 100,
                });
            }
            if let Some(path) = open {
                self.request(GraphQuery::Node { path });
            }
        }

        let mut reveal = None;
        if let Some(detail) = &self.detail {
            ui.separator();
            match &detail.detail {
                NodeDetail::Found { node, rendered } => {
                    ui.strong(node.title.clone());
                    ui.monospace(node.path.clone());
                    ui.horizontal_wrapped(|ui| {
                        for tag in &node.tags {
                            ui.small(format!("#{tag}"));
                        }
                    });
                    let now = mementofs::unix_now();
                    let expiry = match node.expires_at {
                        Some(expires) => {
                            format!("expires in {}h", (expires - now).max(0) / 3600)
                        }
                        None => "permanent".to_string(),
                    };
                    ui.small(format!(
                        "tier {} · importance {:.2} · reads {} · {expiry}",
                        node.ttl_tier.as_str(),
                        node.base_importance,
                        node.access_count
                    ));
                    if ui.button("Reveal in graph").clicked() {
                        reveal = Some(node.path.clone());
                    }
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
        if let Some(path) = reveal {
            self.reveal_path(path);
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
        let interval = if self.starting_since.is_some() {
            Duration::from_millis(500)
        } else {
            POLL_INTERVAL
        };
        ctx.request_repaint_after(interval);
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
pub fn resolve_data_dir() -> PathBuf {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instance_lock_is_exclusive() {
        let dir = tempfile::tempdir().unwrap();
        let first = acquire_instance_lock(dir.path()).expect("first instance");
        assert!(acquire_instance_lock(dir.path()).is_none());
        drop(first);
        assert!(acquire_instance_lock(dir.path()).is_some());
    }
}
