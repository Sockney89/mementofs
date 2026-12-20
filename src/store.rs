//! The in-memory graph: nodes, virtual paths, typed edges, forward links and
//! the hydrated "Information Scent" renderer.
//!
//! Milestone 1 is deliberately single-threaded and synchronous; the daemon's
//! concurrency and persistence layers arrive in later milestones.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Bound;

use roaring::RoaringBitmap;
use serde::{Deserialize, Serialize};
use smallvec::SmallVec;

use crate::contract::{ContractError, WriteInput, extract_wikilinks, validate};
use crate::index::registry::{Overview, RegistryIndex};
use crate::model::{EdgeRelation, MemoryNode, NodeId, SECS_PER_DAY, TtlTier};
use crate::scope::Scope;

/// Where an edge came from, so a body rewrite only removes wikilink edges.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum EdgeOrigin {
    Explicit,
    Wikilink,
}

#[derive(Debug, Clone)]
struct TrackedEdge {
    target: NodeId,
    relation: EdgeRelation,
    origin: EdgeOrigin,
}

#[derive(Debug, Clone)]
struct Backlink {
    source: NodeId,
    relation: EdgeRelation,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct PendingLink {
    pub source: NodeId,
    pub relation: EdgeRelation,
    pub origin: EdgeOrigin,
}

/// An outbound edge in the authoritative snapshot state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct StateEdge {
    pub source: NodeId,
    pub target: NodeId,
    pub relation: EdgeRelation,
    pub origin: EdgeOrigin,
}

/// A forward link waiting for its target path in the authoritative snapshot state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct StatePending {
    pub path: String,
    pub source: NodeId,
    pub relation: EdgeRelation,
    pub origin: EdgeOrigin,
}

/// Authoritative store data. Derived structures (path map, tag bitmaps,
/// inbound and outbound adjacency) are rebuilt on import.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct StoreState {
    pub next_id: NodeId,
    pub nodes: Vec<MemoryNode>,
    pub edges: Vec<StateEdge>,
    pub pending: Vec<StatePending>,
}

/// Errors raised by graph operations (as opposed to contract violations).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StoreError {
    #[error("no memory node exists at path `{0}`")]
    NotFound(String),
    #[error("link target `{0}` does not exist")]
    LinkTargetNotFound(String),
    #[error("cannot link `{0}` to itself")]
    SelfLink(String),
    #[error("superseded target `{0}` does not exist")]
    SupersededTargetNotFound(String),
    #[error("a node cannot supersede itself: `{0}`")]
    SupersedeSelf(String),
}

/// A failed write: either contract violations or a graph error.
#[derive(Debug, thiserror::Error)]
pub enum WriteError {
    #[error("write contract validation failed with {} error(s)", .0.len())]
    Contract(Vec<ContractError>),
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// Result of a successful write.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WriteReceipt {
    pub node_id: NodeId,
    pub path: String,
    pub expires_at: Option<i64>,
    pub resolved_links: Vec<(String, EdgeRelation)>,
    pub unresolved_links: Vec<String>,
    pub ignored_wikilinks: Vec<String>,
    pub superseded: Option<String>,
}

/// Per-path outcome of a batched read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadOutcome {
    Found {
        path: String,
        node_id: NodeId,
        rendered: String,
    },
    NotFound {
        path: String,
    },
    Expired {
        path: String,
    },
}

/// One group (directory) at a level of the graph view.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraphGroup {
    /// Virtual path prefix this group aggregates.
    pub path: String,
    /// Nodes in the whole subtree.
    pub subtree_nodes: u32,
    /// Nodes whose path is exactly this group, not in a child group.
    pub direct_nodes: u32,
    /// Newest `updated_at` in the subtree.
    pub last_updated: i64,
}

/// Typed edges folded between visible groups at one graph level.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraphEdge {
    pub source: String,
    /// `None` when the target lies outside the visible frontier.
    pub target: Option<String>,
    pub relation: EdgeRelation,
    pub count: u32,
}

/// One aggregate level of the graph view: groups plus folded edges.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraphLevel {
    pub groups: Vec<GraphGroup>,
    pub edges: Vec<GraphEdge>,
}

/// Lightweight node projection for the graph viewer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NodeSummary {
    pub id: NodeId,
    pub path: String,
    pub title: String,
    pub tags: Vec<String>,
    pub ttl_tier: TtlTier,
    /// Importance adjusted for access reinforcement and age at request time.
    pub importance: f32,
    pub updated_at: i64,
    pub expires_at: Option<i64>,
    pub superseded: bool,
}

/// One page of node summaries, ordered by path.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct NodePage {
    pub nodes: Vec<NodeSummary>,
    /// Cursor for the next page, absent when the prefix is exhausted.
    pub next_cursor: Option<String>,
}

/// Namespace-level counts for `mementofs stats`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct StoreStats {
    pub path_prefix: Option<String>,
    pub total_nodes: usize,
    /// Neither expired nor superseded.
    pub active_nodes: usize,
    /// TTL elapsed (may overlap with superseded).
    pub expired_nodes: usize,
    /// Replaced by a newer node (may overlap with expired).
    pub superseded_nodes: usize,
    pub tags: usize,
    /// Outbound edges of nodes under the prefix.
    pub edges: usize,
    /// Unresolved target paths under the prefix.
    pub pending_links: usize,
}

/// Never-read memory header for `mementofs unused`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct UnusedNode {
    pub node_id: NodeId,
    pub path: String,
    pub title: String,
    pub ttl_tier: TtlTier,
    pub created_at: i64,
    pub last_accessed_at: i64,
    pub access_count: u32,
    pub effective_importance: f32,
}

/// A structural inconsistency found by [`MemoryStore::integrity_issues`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum IntegrityIssue {
    PathMapMismatch {
        node_id: NodeId,
        path: String,
        node_path: String,
    },
    DanglingPath {
        path: String,
        node_id: NodeId,
    },
    MissingNodePath {
        node_id: NodeId,
        path: String,
    },
    MissingEdgeTarget {
        source: NodeId,
        target: NodeId,
        relation: EdgeRelation,
    },
    MissingBacklink {
        source: NodeId,
        target: NodeId,
        relation: EdgeRelation,
    },
    OrphanBacklink {
        source: NodeId,
        target: NodeId,
        relation: EdgeRelation,
    },
    MissingSupersededTarget {
        node_id: NodeId,
        target: NodeId,
    },
    SelfSuperseded {
        node_id: NodeId,
    },
    TagBitmapMismatch {
        tag: String,
        node_id: NodeId,
    },
    PendingSourceMissing {
        path: String,
        source: NodeId,
    },
    NextIdTooSmall {
        next_id: NodeId,
        max_node_id: NodeId,
    },
}

/// Upper bound on issues reported for a badly corrupted store.
const MAX_INTEGRITY_ISSUES: usize = 1_000;

/// The authoritative in-memory graph.
#[derive(Debug, Default)]
pub struct MemoryStore {
    nodes: HashMap<NodeId, MemoryNode>,
    /// Ordered by path so prefix queries are a `BTreeMap::range`.
    paths: BTreeMap<String, NodeId>,
    tags: HashMap<String, RoaringBitmap>,
    outbound: HashMap<NodeId, Vec<TrackedEdge>>,
    inbound: HashMap<NodeId, SmallVec<[Backlink; 4]>>,
    /// Forward links waiting for their target path to be created.
    unresolved: HashMap<String, SmallVec<[PendingLink; 4]>>,
    next_id: NodeId,
    /// Derived Layer 1 index, kept in sync with every mutation.
    registry: RegistryIndex,
}

impl MemoryStore {
    pub fn new() -> Self {
        Self::default()
    }

    // ------------------------------------------------------------------
    // Mutations
    // ------------------------------------------------------------------

    /// Validate and upsert a node, resolving links and superseding as needed.
    pub fn write(&mut self, input: WriteInput, now: i64) -> Result<WriteReceipt, WriteError> {
        let validated = validate(&input).map_err(WriteError::Contract)?;

        if let Some(old_path) = &validated.supersedes_path {
            if old_path == &validated.path {
                return Err(StoreError::SupersedeSelf(old_path.clone()).into());
            }
            if !self.paths.contains_key(old_path) {
                return Err(StoreError::SupersededTargetNotFound(old_path.clone()).into());
            }
        }

        let expires_at = validated
            .ttl_tier
            .base_ttl_secs()
            .map(|ttl| now.saturating_add(ttl));

        let node_id = match self.paths.get(&validated.path).copied() {
            Some(id) => {
                if let Some(old) = self.nodes.get(&id) {
                    self.registry.remove(old);
                }
                let old_tags = self
                    .nodes
                    .get(&id)
                    .map(|node| node.tags.clone())
                    .unwrap_or_default();
                for tag in &old_tags {
                    if let Some(bitmap) = self.tags.get_mut(tag) {
                        bitmap.remove(id);
                    }
                }
                self.tags.retain(|_, bitmap| !bitmap.is_empty());

                // A rewrite replaces this node's wikilink edges and pending
                // links; explicit edges and explicit pending links are
                // re-declared from the new payload below.
                self.remove_outbound_by_origin(id, EdgeOrigin::Wikilink);
                self.remove_pending_for_source(id);

                let node = self
                    .nodes
                    .get_mut(&id)
                    .expect("path map and node map must stay in sync");
                node.title = validated.title.clone();
                node.summary = validated.summary.clone();
                node.body = validated.body.clone();
                node.tags = validated.tags.clone();
                node.ttl_tier = validated.ttl_tier;
                node.base_importance = validated.importance;
                node.updated_at = now;
                node.expires_at = expires_at;
                id
            }
            None => {
                let id = self.next_id;
                self.next_id = self
                    .next_id
                    .checked_add(1)
                    .expect("node id space exhausted");
                let node = MemoryNode {
                    id,
                    path: validated.path.clone(),
                    title: validated.title.clone(),
                    summary: validated.summary.clone(),
                    body: validated.body.clone(),
                    tags: validated.tags.clone(),
                    ttl_tier: validated.ttl_tier,
                    base_importance: validated.importance,
                    created_at: now,
                    updated_at: now,
                    last_accessed_at: now,
                    access_count: 0,
                    expires_at,
                    superseded_by: None,
                };
                self.nodes.insert(id, node);
                self.paths.insert(validated.path.clone(), id);
                id
            }
        };

        for tag in &validated.tags {
            self.tags.entry(tag.clone()).or_default().insert(node_id);
        }

        // Connect any forward links that were waiting for this path.
        if let Some(pending) = self.unresolved.remove(&validated.path) {
            for link in pending {
                if link.source != node_id && self.nodes.contains_key(&link.source) {
                    self.add_edge(link.source, node_id, link.relation, link.origin);
                }
            }
        }

        let mut resolved_links = Vec::new();
        let mut unresolved_links = Vec::new();

        for (target_path, relation) in &validated.links {
            match self.paths.get(target_path).copied() {
                Some(target) if target == node_id => {}
                Some(target) => {
                    self.add_edge(node_id, target, *relation, EdgeOrigin::Explicit);
                    resolved_links.push((target_path.clone(), *relation));
                }
                None => {
                    self.unresolved
                        .entry(target_path.clone())
                        .or_default()
                        .push(PendingLink {
                            source: node_id,
                            relation: *relation,
                            origin: EdgeOrigin::Explicit,
                        });
                    if !unresolved_links.contains(target_path) {
                        unresolved_links.push(target_path.clone());
                    }
                }
            }
        }

        for target_path in &validated.wikilinks {
            match self.paths.get(target_path).copied() {
                Some(target) if target == node_id => {}
                Some(target) => {
                    self.add_edge(
                        node_id,
                        target,
                        EdgeRelation::RelatesTo,
                        EdgeOrigin::Wikilink,
                    );
                    resolved_links.push((target_path.clone(), EdgeRelation::RelatesTo));
                }
                None => {
                    self.unresolved
                        .entry(target_path.clone())
                        .or_default()
                        .push(PendingLink {
                            source: node_id,
                            relation: EdgeRelation::RelatesTo,
                            origin: EdgeOrigin::Wikilink,
                        });
                    if !unresolved_links.contains(target_path) {
                        unresolved_links.push(target_path.clone());
                    }
                }
            }
        }

        // Rewriting a path revives it if it had been superseded.
        self.revive(node_id);

        let mut superseded = None;
        if let Some(old_path) = &validated.supersedes_path {
            let old_id = self.paths[old_path];
            self.add_edge(
                node_id,
                old_id,
                EdgeRelation::Supersedes,
                EdgeOrigin::Explicit,
            );
            if let Some(old) = self.nodes.get_mut(&old_id) {
                old.superseded_by = Some(node_id);
            }
            superseded = Some(old_path.clone());
        }

        if let Some(old_path) = &superseded
            && let Some(old) = self.paths.get(old_path).and_then(|id| self.nodes.get(id))
        {
            self.registry.remove(old);
        }
        if let Some(node) = self.nodes.get(&node_id) {
            self.registry.add(node);
        }

        Ok(WriteReceipt {
            node_id,
            path: validated.path,
            expires_at,
            resolved_links,
            unresolved_links,
            ignored_wikilinks: validated.ignored_wikilinks,
            superseded,
        })
    }

    /// Add or remove a typed edge between two existing paths.
    ///
    /// Returns whether the edge state changed.
    pub fn link(
        &mut self,
        source_path: &str,
        target_path: &str,
        relation: EdgeRelation,
        remove: bool,
    ) -> Result<bool, StoreError> {
        let source = self
            .paths
            .get(source_path)
            .copied()
            .ok_or_else(|| StoreError::NotFound(source_path.to_string()))?;
        let target = self
            .paths
            .get(target_path)
            .copied()
            .ok_or_else(|| StoreError::LinkTargetNotFound(target_path.to_string()))?;
        if source == target {
            return Err(StoreError::SelfLink(source_path.to_string()));
        }

        let exists = self.outbound.get(&source).is_some_and(|edges| {
            edges
                .iter()
                .any(|edge| edge.target == target && edge.relation == relation)
        });

        if remove {
            if exists {
                self.remove_edge(source, target, relation);
            }
            Ok(exists)
        } else {
            self.add_edge(source, target, relation, EdgeOrigin::Explicit);
            Ok(!exists)
        }
    }

    /// Delete a node and every edge, tag entry and pending link that refers to it.
    pub fn forget(&mut self, path: &str) -> Result<(), StoreError> {
        let id = self
            .paths
            .remove(path)
            .ok_or_else(|| StoreError::NotFound(path.to_string()))?;
        self.remove_node_by_id(id);
        Ok(())
    }

    fn remove_node_by_id(&mut self, id: NodeId) -> Option<MemoryNode> {
        let node = self.nodes.remove(&id)?;
        self.registry.remove(&node);
        self.paths.retain(|_, mapped| *mapped != id);

        for edge in self.outbound.remove(&id).unwrap_or_default() {
            if let Some(backlinks) = self.inbound.get_mut(&edge.target) {
                backlinks.retain(|backlink| backlink.source != id);
            }
        }
        for backlink in self.inbound.remove(&id).unwrap_or_default() {
            if let Some(edges) = self.outbound.get_mut(&backlink.source) {
                edges.retain(|edge| edge.target != id);
            }
        }
        self.outbound.retain(|_, edges| !edges.is_empty());
        self.inbound.retain(|_, backlinks| !backlinks.is_empty());

        for tag in &node.tags {
            if let Some(bitmap) = self.tags.get_mut(tag) {
                bitmap.remove(id);
            }
        }
        self.tags.retain(|_, bitmap| !bitmap.is_empty());

        self.remove_pending_for_source(id);
        Some(node)
    }

    /// Read 1..N paths in one call, touching each found node.
    ///
    /// The 1..=5 bound from the MCP specification is enforced at the tool
    /// boundary; the store accepts any number and skips duplicate paths.
    pub fn read(&mut self, paths: &[String], now: i64) -> Vec<ReadOutcome> {
        self.read_scoped(paths, now, None)
    }

    /// Read paths, hiding scent links whose other endpoint is outside `scope`.
    pub fn read_scoped(
        &mut self,
        paths: &[String],
        now: i64,
        scope: Option<&Scope>,
    ) -> Vec<ReadOutcome> {
        let mut seen = HashSet::new();
        let mut outcomes = Vec::new();

        for path in paths {
            if !seen.insert(path.clone()) {
                continue;
            }
            match self.resolve_read(path, now) {
                Ok(id) => {
                    self.touch(id, now);
                    outcomes.push(ReadOutcome::Found {
                        path: path.clone(),
                        node_id: id,
                        rendered: self.render(id, now, scope),
                    });
                }
                Err(outcome) => outcomes.push(outcome),
            }
        }

        outcomes
    }

    /// Read paths without touching access metrics or the TTL.
    ///
    /// Same lookup, dedupe and expiry semantics as [`Self::read_scoped`], but a
    /// pure observation: `access_count`, `last_accessed_at` and `expires_at`
    /// are unchanged and nothing is queued for the WAL. The graph viewer uses
    /// this so that human browsing never reinforces a memory's importance or
    /// extends its lifetime -- touching is a signal from agents, not a UI.
    pub fn peek(&self, paths: &[String], now: i64) -> Vec<ReadOutcome> {
        self.peek_scoped(paths, now, None)
    }

    /// [`Self::peek`] with scent links filtered to `scope`.
    pub fn peek_scoped(
        &self,
        paths: &[String],
        now: i64,
        scope: Option<&Scope>,
    ) -> Vec<ReadOutcome> {
        let mut seen = HashSet::new();
        let mut outcomes = Vec::new();

        for path in paths {
            if !seen.insert(path.clone()) {
                continue;
            }
            match self.resolve_read(path, now) {
                Ok(id) => outcomes.push(ReadOutcome::Found {
                    path: path.clone(),
                    node_id: id,
                    rendered: self.render(id, now, scope),
                }),
                Err(outcome) => outcomes.push(outcome),
            }
        }

        outcomes
    }

    /// Resolve one path for a read or peek, without mutating anything.
    fn resolve_read(&self, path: &str, now: i64) -> Result<NodeId, ReadOutcome> {
        let Some(id) = self.paths.get(path).copied() else {
            return Err(ReadOutcome::NotFound {
                path: path.to_string(),
            });
        };
        if self.nodes.get(&id).is_some_and(|node| node.is_expired(now)) {
            return Err(ReadOutcome::Expired {
                path: path.to_string(),
            });
        }
        Ok(id)
    }

    /// Aggregate one level of the graph view, rooted at `prefix`.
    ///
    /// Returns the immediate child groups with subtree/direct counts and the
    /// typed edges between them folded into counts (`target: None` when an
    /// edge leaves the visible frontier). Nothing is materialized: the scan
    /// streams over nodes already in memory and the result is bounded by the
    /// number of groups and group pairs. Nodes are never touched -- access
    /// counts and TTLs are unchanged; only expired registry entries may be
    /// evicted, as with any overview query.
    ///
    /// The cost is O(nodes in the visible subtrees + their edges) per level.
    /// Callers cache levels and drop them when a group collapses.
    pub fn graph_level(&mut self, prefix: Option<&str>, now: i64) -> GraphLevel {
        let overview = self.registry.overview(&self.nodes, prefix, 0, now);
        let groups: Vec<GraphGroup> = overview
            .directories
            .into_iter()
            .map(|directory| GraphGroup {
                direct_nodes: self.registry.direct_count(&directory.path),
                path: directory.path,
                subtree_nodes: directory.node_count,
                last_updated: directory.last_updated,
            })
            .collect();

        let by_path: HashMap<&str, usize> = groups
            .iter()
            .enumerate()
            .map(|(index, group)| (group.path.as_str(), index))
            .collect();

        let mut folded: HashMap<(&str, Option<&str>, EdgeRelation), u32> = HashMap::new();
        for group in &groups {
            for node in self.nodes_in_prefix(&group.path) {
                if node.is_expired(now) || node.is_superseded() {
                    continue;
                }
                let Some(edges) = self.outbound.get(&node.id) else {
                    continue;
                };
                for edge in edges {
                    let Some(target) = self.nodes.get(&edge.target) else {
                        continue;
                    };
                    if target.is_expired(now) || target.is_superseded() {
                        continue;
                    }
                    let target_group = longest_group_prefix(&by_path, &target.path);
                    *folded
                        .entry((group.path.as_str(), target_group, edge.relation))
                        .or_default() += 1;
                }
            }
        }

        let mut edges: Vec<GraphEdge> = folded
            .into_iter()
            .map(|((source, target, relation), count)| GraphEdge {
                source: source.to_string(),
                target: target.map(str::to_string),
                relation,
                count,
            })
            .collect();
        edges.sort_by(|a, b| {
            (a.source.as_str(), a.target.as_deref(), a.relation.as_str()).cmp(&(
                b.source.as_str(),
                b.target.as_deref(),
                b.relation.as_str(),
            ))
        });

        GraphLevel { groups, edges }
    }

    /// One page of active node summaries under `prefix`, ordered by path.
    ///
    /// Keyset pagination: pass the previous page's `next_cursor` as `after`.
    /// Only a projection of at most `limit` nodes is copied out; the store is
    /// iterated by reference. Expired and superseded nodes are skipped, like
    /// the group aggregates. Never touches access counts or TTLs.
    pub fn nodes_page(
        &self,
        prefix: &str,
        after: Option<&str>,
        limit: usize,
        now: i64,
    ) -> NodePage {
        let limit = limit.max(1);
        let mut prefix = prefix.trim_end_matches('/').to_string();
        if prefix.is_empty() {
            prefix.push('/');
        }
        let start = match after {
            Some(after) => Bound::Excluded(after.to_string()),
            None => Bound::Included(prefix.clone()),
        };

        let mut nodes = Vec::new();
        let mut next_cursor = None;
        for (path, id) in self.paths.range((start, Bound::Unbounded)) {
            if !path.starts_with(&prefix) {
                break;
            }
            if prefix != "/" && path != &prefix && !path[prefix.len()..].starts_with('/') {
                continue;
            }
            let Some(node) = self.nodes.get(id) else {
                continue;
            };
            if node.is_expired(now) || node.is_superseded() {
                continue;
            }
            if nodes.len() == limit {
                next_cursor = nodes
                    .last()
                    .map(|summary: &NodeSummary| summary.path.clone());
                break;
            }
            nodes.push(NodeSummary {
                id: node.id,
                path: node.path.clone(),
                title: node.title.clone(),
                tags: node.tags.clone(),
                ttl_tier: node.ttl_tier,
                importance: node.effective_importance(now),
                updated_at: node.updated_at,
                expires_at: node.expires_at,
                superseded: node.is_superseded(),
            });
        }

        NodePage { nodes, next_cursor }
    }

    // ------------------------------------------------------------------
    // Persistence support (used by the storage layer for replay)
    // ------------------------------------------------------------------
    pub(crate) fn next_id(&self) -> NodeId {
        self.next_id
    }

    pub(crate) fn iter_nodes_by_path(&self) -> impl Iterator<Item = &MemoryNode> {
        self.paths.values().filter_map(|id| self.nodes.get(id))
    }

    pub(crate) fn outbound_edge_count(&self) -> usize {
        self.outbound.values().map(Vec::len).sum()
    }

    pub(crate) fn iter_outbound_edges(
        &self,
    ) -> impl Iterator<Item = (NodeId, NodeId, EdgeRelation, EdgeOrigin)> + '_ {
        self.outbound.iter().flat_map(|(source, edges)| {
            edges
                .iter()
                .map(move |edge| (*source, edge.target, edge.relation, edge.origin))
        })
    }

    pub(crate) fn pending_count(&self) -> usize {
        self.unresolved.values().map(SmallVec::len).sum()
    }

    pub(crate) fn iter_pending_links(
        &self,
    ) -> impl Iterator<Item = (&str, NodeId, EdgeRelation, EdgeOrigin)> + '_ {
        self.unresolved.iter().flat_map(|(path, links)| {
            links
                .iter()
                .map(move |link| (path.as_str(), link.source, link.relation, link.origin))
        })
    }

    /// Export authoritative state. Derived indexes are rebuilt on import.
    pub(crate) fn export_state(&self) -> StoreState {
        let mut nodes: Vec<MemoryNode> = self.nodes.values().cloned().collect();
        nodes.sort_by_key(|node| node.id);

        let mut edges: Vec<StateEdge> = self
            .outbound
            .iter()
            .flat_map(|(source, edges)| {
                edges.iter().map(move |edge| StateEdge {
                    source: *source,
                    target: edge.target,
                    relation: edge.relation,
                    origin: edge.origin,
                })
            })
            .collect();
        edges.sort_by(|a, b| {
            (a.source, a.target, a.relation.as_str()).cmp(&(
                b.source,
                b.target,
                b.relation.as_str(),
            ))
        });

        let mut pending: Vec<StatePending> = self
            .unresolved
            .iter()
            .flat_map(|(path, links)| {
                links.iter().map(move |link| StatePending {
                    path: path.clone(),
                    source: link.source,
                    relation: link.relation,
                    origin: link.origin,
                })
            })
            .collect();
        pending.sort_by(|a, b| {
            (a.path.as_str(), a.source, a.relation.as_str()).cmp(&(
                b.path.as_str(),
                b.source,
                b.relation.as_str(),
            ))
        });

        StoreState {
            next_id: self.next_id,
            nodes,
            edges,
            pending,
        }
    }

    /// Rebuild a store from authoritative state.
    pub(crate) fn from_state(state: StoreState) -> Self {
        let profiling = std::env::var("MEMENTOFS_PROFILE_OPEN").ok().as_deref() == Some("1");
        let total_start = std::time::Instant::now();
        let node_count = state.nodes.len();
        let edge_count = state.edges.len();
        let pending_count = state.pending.len();

        let stage = std::time::Instant::now();
        let mut store = Self {
            next_id: state.next_id,
            nodes: HashMap::with_capacity(node_count),
            outbound: HashMap::with_capacity(edge_count.min(node_count.max(1))),
            inbound: HashMap::with_capacity(edge_count.min(node_count.max(1))),
            unresolved: HashMap::with_capacity(pending_count),
            ..Self::default()
        };
        for node in state.nodes {
            store.paths.insert(node.path.clone(), node.id);
            store.next_id = store.next_id.max(node.id.saturating_add(1));
            store.nodes.insert(node.id, node);
        }
        let nodes_elapsed = stage.elapsed();

        // Bulk tag bitmaps: one sorted insert per tag instead of one per node.
        let stage = std::time::Instant::now();
        let mut tag_ids: HashMap<String, Vec<NodeId>> = HashMap::new();
        for node in store.nodes.values() {
            for tag in &node.tags {
                tag_ids.entry(tag.clone()).or_default().push(node.id);
            }
        }
        store.tags = HashMap::with_capacity(tag_ids.len());
        for (tag, mut ids) in tag_ids {
            ids.sort_unstable();
            ids.dedup();
            store.tags.insert(
                tag,
                RoaringBitmap::from_sorted_iter(ids).expect("sorted, deduplicated node ids"),
            );
        }
        let tags_elapsed = stage.elapsed();

        let stage = std::time::Instant::now();
        for edge in state.edges {
            store
                .outbound
                .entry(edge.source)
                .or_default()
                .push(TrackedEdge {
                    target: edge.target,
                    relation: edge.relation,
                    origin: edge.origin,
                });
            store
                .inbound
                .entry(edge.target)
                .or_default()
                .push(Backlink {
                    source: edge.source,
                    relation: edge.relation,
                });
        }
        let edges_elapsed = stage.elapsed();

        let stage = std::time::Instant::now();
        for pending in state.pending {
            store
                .unresolved
                .entry(pending.path)
                .or_default()
                .push(PendingLink {
                    source: pending.source,
                    relation: pending.relation,
                    origin: pending.origin,
                });
        }
        let pending_elapsed = stage.elapsed();

        let stage = std::time::Instant::now();
        let mut registry = RegistryIndex::default();
        registry.rebuild_sorted(store.paths.values().filter_map(|id| store.nodes.get(id)));
        store.registry = registry;
        let registry_elapsed = stage.elapsed();

        if profiling {
            eprintln!(
                "mementofs from_state profile: nodes={nodes_elapsed:?} tags={tags_elapsed:?} \
                 edges={edges_elapsed:?} pending={pending_elapsed:?} registry={registry_elapsed:?} \
                 total={:?}",
                total_start.elapsed()
            );
        }
        store
    }

    /// Apply a recorded upsert exactly, without re-running the contract validator.
    pub(crate) fn replay_upsert(
        &mut self,
        node: MemoryNode,
        explicit_edges: Vec<(String, EdgeRelation)>,
    ) {
        let id = node.id;

        if let Some(existing) = self.paths.get(&node.path).copied()
            && existing != id
        {
            self.remove_node_by_id(existing);
        }
        if let Some(old) = self.nodes.get(&id) {
            self.registry.remove(old);
        }
        if self.nodes.contains_key(&id) {
            let old_tags = self
                .nodes
                .get(&id)
                .map(|node| node.tags.clone())
                .unwrap_or_default();
            for tag in &old_tags {
                if let Some(bitmap) = self.tags.get_mut(tag) {
                    bitmap.remove(id);
                }
            }
            self.tags.retain(|_, bitmap| !bitmap.is_empty());
            self.remove_outbound_by_origin(id, EdgeOrigin::Wikilink);
            self.remove_pending_for_source(id);
        }

        let path = node.path.clone();
        let body = node.body.clone();
        for tag in &node.tags {
            self.tags.entry(tag.clone()).or_default().insert(id);
        }
        self.paths.insert(path.clone(), id);
        self.nodes.insert(id, node);
        self.next_id = self.next_id.max(id.saturating_add(1));

        if let Some(pending) = self.unresolved.remove(&path) {
            for link in pending {
                if link.source != id && self.nodes.contains_key(&link.source) {
                    self.add_edge(link.source, id, link.relation, link.origin);
                }
            }
        }

        for (target_path, relation) in explicit_edges {
            match self.paths.get(&target_path).copied() {
                Some(target) if target == id => {}
                Some(target) => self.add_edge(id, target, relation, EdgeOrigin::Explicit),
                None => self
                    .unresolved
                    .entry(target_path)
                    .or_default()
                    .push(PendingLink {
                        source: id,
                        relation,
                        origin: EdgeOrigin::Explicit,
                    }),
            }
        }

        for target_path in extract_wikilinks(&body).0 {
            match self.paths.get(&target_path).copied() {
                Some(target) if target == id => {}
                Some(target) => {
                    self.add_edge(id, target, EdgeRelation::RelatesTo, EdgeOrigin::Wikilink);
                }
                None => self
                    .unresolved
                    .entry(target_path)
                    .or_default()
                    .push(PendingLink {
                        source: id,
                        relation: EdgeRelation::RelatesTo,
                        origin: EdgeOrigin::Wikilink,
                    }),
            }
        }

        if let Some(indexed) = self.nodes.get(&id) {
            self.registry.add(indexed);
        }
    }

    /// Apply a recorded deletion, including its cascading edge cleanup.
    pub(crate) fn replay_delete(&mut self, id: NodeId) {
        self.remove_node_by_id(id);
    }

    /// Apply a recorded explicit edge addition.
    pub(crate) fn replay_link(&mut self, source: NodeId, target: NodeId, relation: EdgeRelation) {
        if source != target && self.nodes.contains_key(&source) && self.nodes.contains_key(&target)
        {
            self.add_edge(source, target, relation, EdgeOrigin::Explicit);
        }
    }

    /// Remove every edge between a pair of nodes (the spec's `UnlinkNodes`).
    pub(crate) fn replay_unlink(&mut self, source: NodeId, target: NodeId) {
        let relations: Vec<EdgeRelation> = self
            .outbound
            .get(&source)
            .map(|edges| {
                edges
                    .iter()
                    .filter(|edge| edge.target == target)
                    .map(|edge| edge.relation)
                    .collect()
            })
            .unwrap_or_default();
        for relation in relations {
            self.remove_edge(source, target, relation);
        }
    }

    /// Remove a single typed edge between two nodes.
    pub(crate) fn replay_unlink_relation(
        &mut self,
        source: NodeId,
        target: NodeId,
        relation: EdgeRelation,
    ) {
        self.remove_edge(source, target, relation);
    }

    /// Apply a recorded supersede marker.
    pub(crate) fn replay_mark_superseded(&mut self, old_id: NodeId, new_id: NodeId) {
        if self.nodes.contains_key(&old_id) && self.nodes.contains_key(&new_id) {
            self.add_edge(
                new_id,
                old_id,
                EdgeRelation::Supersedes,
                EdgeOrigin::Explicit,
            );
            if let Some(old) = self.nodes.get_mut(&old_id) {
                old.superseded_by = Some(new_id);
            }
            if let Some(old) = self.nodes.get(&old_id) {
                self.registry.remove(old);
            }
        }
    }

    /// Apply absolute access/TTL values from a recorded touch batch.
    pub(crate) fn replay_touch(
        &mut self,
        id: NodeId,
        access_count: u32,
        accessed_at: i64,
        expires_at: Option<i64>,
    ) {
        if let Some(node) = self.nodes.get_mut(&id) {
            node.access_count = access_count;
            node.last_accessed_at = accessed_at;
            node.expires_at = expires_at;
        }
        self.registry.touch(id, expires_at);
    }

    /// Remove nodes whose TTL expired more than `grace_secs` ago.
    pub fn purge_expired(&mut self, now: i64, grace_secs: i64) -> usize {
        let horizon = now.saturating_sub(grace_secs);
        let ids: Vec<NodeId> = self
            .nodes
            .values()
            .filter(|node| node.expires_at.is_some_and(|expires| expires < horizon))
            .map(|node| node.id)
            .collect();
        for id in &ids {
            self.remove_node_by_id(*id);
        }
        ids.len()
    }

    /// Count nodes whose TTL elapsed at `now`.
    pub fn count_expired(&self, now: i64) -> usize {
        self.nodes
            .values()
            .filter(|node| node.is_expired(now))
            .count()
    }

    /// Count superseded nodes last updated before `cutoff`.
    pub fn count_superseded_older_than(&self, cutoff: i64) -> usize {
        self.nodes
            .values()
            .filter(|node| node.is_superseded() && node.updated_at < cutoff)
            .count()
    }

    /// Remove superseded nodes last updated before `cutoff`.
    pub fn purge_superseded_older_than(&mut self, cutoff: i64) -> usize {
        let ids: Vec<NodeId> = self
            .nodes
            .values()
            .filter(|node| node.is_superseded() && node.updated_at < cutoff)
            .map(|node| node.id)
            .collect();
        for id in &ids {
            self.remove_node_by_id(*id);
        }
        ids.len()
    }

    /// Layer 1 overview for a prefix, evicting lazily expired nodes.
    pub fn overview(&mut self, prefix: Option<&str>, max_tags: usize, now: i64) -> Overview {
        self.registry.overview(&self.nodes, prefix, max_tags, now)
    }

    /// Namespace-level counts for diagnostics.
    pub fn stats(&self, prefix: Option<&str>, now: i64) -> StoreStats {
        let mut stats = StoreStats {
            path_prefix: prefix.map(str::to_string),
            ..StoreStats::default()
        };
        let mut tags = HashSet::new();

        for node in self.nodes_in_prefix(prefix.unwrap_or("/")) {
            stats.total_nodes += 1;
            let expired = node.is_expired(now);
            let superseded = node.is_superseded();
            if expired {
                stats.expired_nodes += 1;
            }
            if superseded {
                stats.superseded_nodes += 1;
            }
            if !expired && !superseded {
                stats.active_nodes += 1;
            }
            tags.extend(node.tags.iter().cloned());
            stats.edges += self.outbound.get(&node.id).map_or(0, Vec::len);
        }

        stats.tags = tags.len();
        stats.pending_links = self
            .unresolved
            .keys()
            .filter(|path| path_under_prefix(path, prefix))
            .count();
        stats
    }

    /// Never-read, non-expired, non-superseded nodes older than `older_than_days`.
    pub fn unused_nodes(
        &self,
        prefix: Option<&str>,
        older_than_days: i64,
        now: i64,
    ) -> Vec<UnusedNode> {
        let cutoff = now.saturating_sub(older_than_days.saturating_mul(SECS_PER_DAY));
        let mut nodes: Vec<UnusedNode> = self
            .nodes_in_prefix(prefix.unwrap_or("/"))
            .filter(|node| {
                node.access_count == 0
                    && node.created_at < cutoff
                    && !node.is_expired(now)
                    && !node.is_superseded()
            })
            .map(|node| UnusedNode {
                node_id: node.id,
                path: node.path.clone(),
                title: node.title.clone(),
                ttl_tier: node.ttl_tier,
                created_at: node.created_at,
                last_accessed_at: node.last_accessed_at,
                access_count: node.access_count,
                effective_importance: node.effective_importance(now),
            })
            .collect();
        nodes.sort_by(|a, b| {
            a.created_at
                .cmp(&b.created_at)
                .then_with(|| a.path.cmp(&b.path))
        });
        nodes
    }

    /// Remove never-read nodes older than `older_than_days`.
    pub fn purge_unread_older_than(&mut self, older_than_days: i64, now: i64) -> usize {
        let ids: Vec<NodeId> = self
            .unused_nodes(None, older_than_days, now)
            .into_iter()
            .map(|node| node.node_id)
            .collect();
        for id in &ids {
            self.remove_node_by_id(*id);
        }
        ids.len()
    }

    /// Check the graph's internal invariants (used by `mementofs doctor`).
    pub fn integrity_issues(&self) -> Vec<IntegrityIssue> {
        let mut issues = Vec::new();

        for (path, id) in &self.paths {
            match self.nodes.get(id) {
                Some(node) if &node.path == path => {}
                Some(node) => push_issue(
                    &mut issues,
                    IntegrityIssue::PathMapMismatch {
                        node_id: *id,
                        path: path.clone(),
                        node_path: node.path.clone(),
                    },
                ),
                None => push_issue(
                    &mut issues,
                    IntegrityIssue::DanglingPath {
                        path: path.clone(),
                        node_id: *id,
                    },
                ),
            }
            if issues.len() >= MAX_INTEGRITY_ISSUES {
                return issues;
            }
        }

        for (id, node) in &self.nodes {
            if self.paths.get(&node.path) != Some(id) {
                push_issue(
                    &mut issues,
                    IntegrityIssue::MissingNodePath {
                        node_id: *id,
                        path: node.path.clone(),
                    },
                );
            }
            if let Some(target) = node.superseded_by {
                if target == *id {
                    push_issue(&mut issues, IntegrityIssue::SelfSuperseded { node_id: *id });
                } else if !self.nodes.contains_key(&target) {
                    push_issue(
                        &mut issues,
                        IntegrityIssue::MissingSupersededTarget {
                            node_id: *id,
                            target,
                        },
                    );
                }
            }
            if issues.len() >= MAX_INTEGRITY_ISSUES {
                return issues;
            }
        }

        for (source, edges) in &self.outbound {
            for edge in edges {
                if !self.nodes.contains_key(&edge.target) {
                    push_issue(
                        &mut issues,
                        IntegrityIssue::MissingEdgeTarget {
                            source: *source,
                            target: edge.target,
                            relation: edge.relation,
                        },
                    );
                }
                let has_backlink = self.inbound.get(&edge.target).is_some_and(|backlinks| {
                    backlinks.iter().any(|backlink| {
                        backlink.source == *source && backlink.relation == edge.relation
                    })
                });
                if !has_backlink {
                    push_issue(
                        &mut issues,
                        IntegrityIssue::MissingBacklink {
                            source: *source,
                            target: edge.target,
                            relation: edge.relation,
                        },
                    );
                }
            }
            if issues.len() >= MAX_INTEGRITY_ISSUES {
                return issues;
            }
        }

        for (target, backlinks) in &self.inbound {
            for backlink in backlinks {
                let has_edge = self.outbound.get(&backlink.source).is_some_and(|edges| {
                    edges
                        .iter()
                        .any(|edge| edge.target == *target && edge.relation == backlink.relation)
                });
                if !has_edge {
                    push_issue(
                        &mut issues,
                        IntegrityIssue::OrphanBacklink {
                            source: backlink.source,
                            target: *target,
                            relation: backlink.relation,
                        },
                    );
                }
            }
            if issues.len() >= MAX_INTEGRITY_ISSUES {
                return issues;
            }
        }

        for (tag, bitmap) in &self.tags {
            for id in bitmap {
                let present = self
                    .nodes
                    .get(&id)
                    .is_some_and(|node| node.tags.iter().any(|node_tag| node_tag == tag));
                if !present {
                    push_issue(
                        &mut issues,
                        IntegrityIssue::TagBitmapMismatch {
                            tag: tag.clone(),
                            node_id: id,
                        },
                    );
                }
                if issues.len() >= MAX_INTEGRITY_ISSUES {
                    return issues;
                }
            }
        }

        for node in self.nodes.values() {
            for tag in &node.tags {
                let indexed = self
                    .tags
                    .get(tag)
                    .is_some_and(|bitmap| bitmap.contains(node.id));
                if !indexed {
                    push_issue(
                        &mut issues,
                        IntegrityIssue::TagBitmapMismatch {
                            tag: tag.clone(),
                            node_id: node.id,
                        },
                    );
                }
            }
            if issues.len() >= MAX_INTEGRITY_ISSUES {
                return issues;
            }
        }

        for (path, links) in &self.unresolved {
            for link in links {
                if !self.nodes.contains_key(&link.source) {
                    push_issue(
                        &mut issues,
                        IntegrityIssue::PendingSourceMissing {
                            path: path.clone(),
                            source: link.source,
                        },
                    );
                }
            }
        }

        if let Some(max_node_id) = self.nodes.keys().copied().max()
            && self.next_id <= max_node_id
        {
            push_issue(
                &mut issues,
                IntegrityIssue::NextIdTooSmall {
                    next_id: self.next_id,
                    max_node_id,
                },
            );
        }

        issues
    }

    // ------------------------------------------------------------------
    // Read-only accessors
    // ------------------------------------------------------------------

    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    pub fn node(&self, path: &str) -> Option<&MemoryNode> {
        self.paths.get(path).and_then(|id| self.nodes.get(id))
    }

    pub fn node_by_id(&self, id: NodeId) -> Option<&MemoryNode> {
        self.nodes.get(&id)
    }

    /// Dense node table, used by the registry tests for lazy expiry.
    #[cfg(test)]
    pub(crate) fn node_map(&self) -> &HashMap<NodeId, MemoryNode> {
        &self.nodes
    }

    /// Iterate every node, in unspecified order.
    pub fn iter_nodes(&self) -> impl Iterator<Item = &MemoryNode> {
        self.nodes.values()
    }

    /// Number of graph edges touching a node (outbound + inbound).
    pub fn edge_count(&self, id: NodeId) -> usize {
        self.outbound.get(&id).map_or(0, Vec::len) + self.inbound.get(&id).map_or(0, SmallVec::len)
    }

    /// Rough in-memory footprint of the graph and its derived indexes.
    ///
    /// Approximate by design: it sums known struct and allocation sizes, not
    /// allocator or hash-table overhead. Useful for scale comparisons.
    pub fn approximate_memory_bytes(&self) -> usize {
        let mut total = 0;
        for node in self.nodes.values() {
            total += std::mem::size_of::<MemoryNode>();
            total += node.path.capacity()
                + node.title.capacity()
                + node.summary.capacity()
                + node.body.capacity();
            total += node.tags.capacity() * std::mem::size_of::<String>();
            total += node.tags.iter().map(String::capacity).sum::<usize>();
        }
        for path in self.paths.keys() {
            total += path.capacity() + std::mem::size_of::<(String, NodeId)>() + 24;
        }
        for edges in self.outbound.values() {
            total += edges.capacity() * std::mem::size_of::<TrackedEdge>();
        }
        for backlinks in self.inbound.values() {
            total += backlinks.capacity() * std::mem::size_of::<Backlink>();
        }
        for (path, pending) in &self.unresolved {
            total += path.capacity() + pending.capacity() * std::mem::size_of::<PendingLink>();
        }
        for (tag, bitmap) in &self.tags {
            total += tag.capacity() + bitmap.serialized_size();
        }
        total += self.registry.approximate_memory_bytes();
        total
    }

    pub fn paths(&self) -> impl Iterator<Item = (&str, NodeId)> {
        self.paths.iter().map(|(path, id)| (path.as_str(), *id))
    }

    pub fn tag_bitmap(&self, tag: &str) -> Option<&RoaringBitmap> {
        self.tags.get(tag)
    }

    /// Iterate nodes whose virtual path falls under `prefix`.
    ///
    /// `"/"` (or an empty prefix) yields every node.
    pub fn nodes_in_prefix<'a>(
        &'a self,
        prefix: &str,
    ) -> impl Iterator<Item = &'a MemoryNode> + 'a {
        let mut prefix = prefix.trim_end_matches('/').to_string();
        if prefix.is_empty() {
            prefix.push('/');
        }
        let range_prefix = prefix.clone();
        self.paths
            .range(range_prefix.clone()..)
            .take_while(move |(path, _)| path.starts_with(&range_prefix))
            .filter_map(move |(path, id)| {
                let within =
                    prefix == "/" || path == &prefix || path[prefix.len()..].starts_with('/');
                within.then(|| self.nodes.get(id)).flatten()
            })
    }

    // ------------------------------------------------------------------
    // Internals
    // ------------------------------------------------------------------

    fn touch(&mut self, id: NodeId, now: i64) {
        let expires = {
            let Some(node) = self.nodes.get_mut(&id) else {
                return;
            };
            node.access_count = node.access_count.saturating_add(1);
            node.last_accessed_at = now;
            if let (Some(expires), Some(base)) = (node.expires_at, node.ttl_tier.base_ttl_secs()) {
                // Sliding TTL: extend by 25% of the base lifetime, never beyond
                // one full base lifetime from now.
                node.expires_at = Some((expires + base / 4).min(now.saturating_add(base)));
            }
            node.expires_at
        };
        self.registry.touch(id, expires);
    }

    fn add_edge(
        &mut self,
        source: NodeId,
        target: NodeId,
        relation: EdgeRelation,
        origin: EdgeOrigin,
    ) {
        if let Some(edge) = self.outbound.get_mut(&source).and_then(|edges| {
            edges
                .iter_mut()
                .find(|edge| edge.target == target && edge.relation == relation)
        }) {
            // An explicit declaration wins over an auto-extracted wikilink.
            if origin == EdgeOrigin::Explicit {
                edge.origin = EdgeOrigin::Explicit;
            }
            return;
        }
        self.outbound.entry(source).or_default().push(TrackedEdge {
            target,
            relation,
            origin,
        });
        self.inbound
            .entry(target)
            .or_default()
            .push(Backlink { source, relation });
    }

    fn remove_edge(&mut self, source: NodeId, target: NodeId, relation: EdgeRelation) {
        let empty = if let Some(edges) = self.outbound.get_mut(&source) {
            edges.retain(|edge| !(edge.target == target && edge.relation == relation));
            edges.is_empty()
        } else {
            false
        };
        if empty {
            self.outbound.remove(&source);
        }

        let empty = if let Some(backlinks) = self.inbound.get_mut(&target) {
            backlinks
                .retain(|backlink| !(backlink.source == source && backlink.relation == relation));
            backlinks.is_empty()
        } else {
            false
        };
        if empty {
            self.inbound.remove(&target);
        }
    }

    fn remove_outbound_by_origin(&mut self, source: NodeId, origin: EdgeOrigin) {
        let removed: Vec<(NodeId, EdgeRelation)> = self
            .outbound
            .get(&source)
            .map(|edges| {
                edges
                    .iter()
                    .filter(|edge| edge.origin == origin)
                    .map(|edge| (edge.target, edge.relation))
                    .collect()
            })
            .unwrap_or_default();
        for (target, relation) in removed {
            self.remove_edge(source, target, relation);
        }
    }

    fn remove_pending_for_source(&mut self, source: NodeId) {
        self.unresolved.retain(|_, pending| {
            pending.retain(|link| link.source != source);
            !pending.is_empty()
        });
    }

    fn revive(&mut self, id: NodeId) {
        if let Some(node) = self.nodes.get_mut(&id) {
            node.superseded_by = None;
        }
        let sources: Vec<NodeId> = self
            .inbound
            .get(&id)
            .map(|backlinks| {
                backlinks
                    .iter()
                    .filter(|backlink| backlink.relation == EdgeRelation::Supersedes)
                    .map(|backlink| backlink.source)
                    .collect()
            })
            .unwrap_or_default();
        for source in sources {
            self.remove_edge(source, id, EdgeRelation::Supersedes);
        }
    }

    fn render(&self, id: NodeId, now: i64, scope: Option<&Scope>) -> String {
        let node = &self.nodes[&id];
        let mut out = String::new();

        if let Some(newer) = node.superseded_by.and_then(|newer| self.nodes.get(&newer)) {
            if scope.is_none_or(|scope| scope.contains(&newer.path)) {
                out.push_str(&format!(
                    "> **SUPERSEDED** by `{}` (imp: {:.2}): {}\n>\n",
                    newer.path,
                    newer.effective_importance(now),
                    escape_summary(&newer.summary)
                ));
            } else {
                out.push_str("> **SUPERSEDED** by a memory outside this scope.\n>\n");
            }
        }

        out.push_str(&format!(
            "# [ {} | imp: {:.2} | ttl: {} | updated: {} | created: {} | reads: {} ]\n",
            node.ttl_tier.as_str(),
            node.effective_importance(now),
            format_ttl(node.expires_at, now),
            format_age(now - node.updated_at),
            format_age(now - node.created_at),
            node.access_count
        ));
        out.push_str(&format!("Path: {}\n", node.path));
        out.push_str(&format!("Title: {}\n", node.title));
        out.push_str(&format!("Tags: {}\n", node.tags.join(", ")));
        out.push_str(&format!("Summary: {}\n", node.summary));
        out.push_str("\n---\n");
        out.push_str(&node.body);
        out.push('\n');

        let mut outbound: Vec<(&TrackedEdge, &MemoryNode)> = self
            .outbound
            .get(&id)
            .map(|edges| {
                edges
                    .iter()
                    .filter_map(|edge| self.nodes.get(&edge.target).map(|node| (edge, node)))
                    .collect()
            })
            .unwrap_or_default();
        outbound.retain(|(_, node)| scope.is_none_or(|scope| scope.contains(&node.path)));
        outbound.sort_by(|a, b| {
            b.1.effective_importance(now)
                .total_cmp(&a.1.effective_importance(now))
                .then_with(|| a.1.path.cmp(&b.1.path))
        });

        let mut inbound: Vec<(&Backlink, &MemoryNode)> = self
            .inbound
            .get(&id)
            .map(|backlinks| {
                backlinks
                    .iter()
                    .filter_map(|backlink| {
                        self.nodes
                            .get(&backlink.source)
                            .map(|node| (backlink, node))
                    })
                    .collect()
            })
            .unwrap_or_default();
        inbound.retain(|(_, node)| scope.is_none_or(|scope| scope.contains(&node.path)));
        inbound.sort_by(|a, b| {
            b.1.effective_importance(now)
                .total_cmp(&a.1.effective_importance(now))
                .then_with(|| a.1.path.cmp(&b.1.path))
        });

        if outbound.is_empty() && inbound.is_empty() {
            return out;
        }

        out.push_str("\n---\n### Linked Memories (Information Scent)\n");
        for (edge, target) in outbound {
            out.push_str(&format!(
                "- OUT [{}] -> `{}` | imp: {:.2} | ttl: {} | status: {} | summary: \"{}\"\n",
                edge.relation.as_str(),
                target.path,
                target.effective_importance(now),
                format_ttl(target.expires_at, now),
                node_status(target, now),
                escape_summary(&target.summary)
            ));
        }
        for (backlink, source) in inbound {
            out.push_str(&format!(
                "- IN  [{}] <- `{}` | imp: {:.2} | ttl: {} | status: {} | summary: \"{}\"\n",
                backlink.relation.as_str(),
                source.path,
                source.effective_importance(now),
                format_ttl(source.expires_at, now),
                node_status(source, now),
                escape_summary(&source.summary)
            ));
        }

        out
    }
}

fn push_issue(issues: &mut Vec<IntegrityIssue>, issue: IntegrityIssue) {
    if issues.len() < MAX_INTEGRITY_ISSUES {
        issues.push(issue);
    }
}

fn path_under_prefix(path: &str, prefix: Option<&str>) -> bool {
    match prefix {
        None | Some("/") => true,
        Some(prefix) => {
            let prefix = prefix.trim_end_matches('/');
            path == prefix
                || path
                    .strip_prefix(prefix)
                    .is_some_and(|rest| rest.starts_with('/'))
        }
    }
}

fn node_status(node: &MemoryNode, now: i64) -> &'static str {
    if node.is_superseded() {
        "superseded"
    } else if node.is_expired(now) {
        "expired"
    } else {
        "active"
    }
}

fn escape_summary(summary: &str) -> String {
    summary.replace('"', "'").replace(['\n', '\r'], " ")
}

fn format_ttl(expires_at: Option<i64>, now: i64) -> String {
    match expires_at {
        None => "permanent".to_string(),
        Some(expires) => {
            let remaining = expires - now;
            if remaining <= 0 {
                "expired".to_string()
            } else if remaining >= SECS_PER_DAY {
                format!("{}d_left", remaining / SECS_PER_DAY)
            } else if remaining >= 3_600 {
                format!("{}h_left", remaining / 3_600)
            } else {
                format!("{}m_left", (remaining / 60).max(1))
            }
        }
    }
}

fn format_age(seconds: i64) -> String {
    let seconds = seconds.max(0);
    if seconds < 60 {
        format!("{seconds}s_ago")
    } else if seconds < 3_600 {
        format!("{}m_ago", seconds / 60)
    } else if seconds < SECS_PER_DAY {
        format!("{}h_ago", seconds / 3_600)
    } else {
        format!("{}d_ago", seconds / SECS_PER_DAY)
    }
}

/// Longest visible group that contains `path`, if any.
///
/// Groups are directory prefixes, so walking up the path segment by segment
/// finds the most specific one; `None` means the path is outside the frontier.
fn longest_group_prefix<'a>(groups: &HashMap<&'a str, usize>, path: &str) -> Option<&'a str> {
    let mut end = path.len();
    while end > 0 {
        if let Some((group, _)) = groups.get_key_value(&path[..end]) {
            return Some(group);
        }
        match path[..end].rfind('/') {
            Some(0) | None => return groups.get_key_value("/").map(|(group, _)| *group),
            Some(index) => end = index,
        }
    }
    groups.get_key_value("/").map(|(group, _)| *group)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::TtlTier;

    const NOW: i64 = 1_000_000;

    fn input(path: &str) -> WriteInput {
        WriteInput::new(
            path,
            "Demo title",
            "A sufficiently long one-line summary.",
            "Body text.",
            vec!["demo".to_string(), "test".to_string()],
            TtlTier::Architectural,
        )
    }

    fn write(store: &mut MemoryStore, path: &str) -> WriteReceipt {
        store.write(input(path), NOW).expect("write should succeed")
    }

    /// Access/TTL state of every node, sorted for stable comparison.
    fn lifecycle(store: &MemoryStore) -> Vec<(String, u32, i64, Option<i64>)> {
        let mut rows: Vec<_> = store
            .iter_nodes()
            .map(|node| {
                (
                    node.path.clone(),
                    node.access_count,
                    node.last_accessed_at,
                    node.expires_at,
                )
            })
            .collect();
        rows.sort();
        rows
    }

    #[test]
    fn write_creates_node_and_indexes_tags() {
        let mut store = MemoryStore::new();
        let receipt = write(&mut store, "/projects/demo/a");
        assert_eq!(receipt.node_id, 0);
        assert_eq!(
            receipt.expires_at,
            Some(NOW + TtlTier::Architectural.base_ttl_secs().unwrap())
        );
        assert_eq!(store.len(), 1);
        assert!(store.node("/projects/demo/a").is_some());
        assert_eq!(store.tag_bitmap("demo").unwrap().len(), 1);
        assert_eq!(store.tag_bitmap("test").unwrap().len(), 1);
    }

    #[test]
    fn upsert_preserves_identity_and_created_at() {
        let mut store = MemoryStore::new();
        let first = write(&mut store, "/projects/demo/a");
        let second = store
            .write(input("/projects/demo/a").with_importance(0.9), NOW + 100)
            .unwrap();
        assert_eq!(first.node_id, second.node_id);
        let node = store.node("/projects/demo/a").unwrap();
        assert_eq!(node.created_at, NOW);
        assert_eq!(node.updated_at, NOW + 100);
        assert_eq!(node.base_importance, 0.9);
    }

    #[test]
    fn rewrite_updates_tag_bitmaps() {
        let mut store = MemoryStore::new();
        write(&mut store, "/projects/demo/a");
        let mut next = input("/projects/demo/a");
        next.tags = vec!["other".to_string(), "tags".to_string()];
        store.write(next, NOW + 1).unwrap();
        assert!(store.tag_bitmap("demo").is_none());
        assert!(store.tag_bitmap("test").is_none());
        assert_eq!(store.tag_bitmap("other").unwrap().len(), 1);
    }

    #[test]
    fn forward_wikilink_resolves_when_target_arrives() {
        let mut store = MemoryStore::new();
        let mut source = input("/projects/demo/source");
        source.body = "See [[/projects/demo/target]].".to_string();
        let receipt = store.write(source, NOW).unwrap();
        assert_eq!(
            receipt.unresolved_links,
            vec!["/projects/demo/target".to_string()]
        );

        write(&mut store, "/projects/demo/target");
        let target_id = store.node("/projects/demo/target").unwrap().id;
        let source_id = store.node("/projects/demo/source").unwrap().id;
        assert!(
            store
                .inbound
                .get(&target_id)
                .unwrap()
                .iter()
                .any(|b| b.source == source_id),
            "forward link should connect once the target exists"
        );
    }

    #[test]
    fn duplicate_wikilinks_produce_one_edge() {
        let mut store = MemoryStore::new();
        write(&mut store, "/projects/demo/target");
        let mut source = input("/projects/demo/source");
        source.body = "[[/projects/demo/target]] and again [[/projects/demo/target]]".to_string();
        store.write(source, NOW).unwrap();
        let source_id = store.node("/projects/demo/source").unwrap().id;
        assert_eq!(store.outbound.get(&source_id).unwrap().len(), 1);
    }

    #[test]
    fn explicit_link_to_missing_target_resolves_later() {
        let mut store = MemoryStore::new();
        let source = input("/projects/demo/source")
            .with_link("/projects/demo/target", EdgeRelation::DependsOn);
        let receipt = store.write(source, NOW).unwrap();
        assert_eq!(
            receipt.unresolved_links,
            vec!["/projects/demo/target".to_string()]
        );

        write(&mut store, "/projects/demo/target");
        let source_id = store.node("/projects/demo/source").unwrap().id;
        let target_id = store.node("/projects/demo/target").unwrap().id;
        assert!(
            store
                .outbound
                .get(&source_id)
                .unwrap()
                .iter()
                .any(|edge| edge.target == target_id && edge.relation == EdgeRelation::DependsOn)
        );
    }

    #[test]
    fn superseding_hides_old_node_and_points_to_new() {
        let mut store = MemoryStore::new();
        write(&mut store, "/projects/demo/old");
        let receipt = store
            .write(
                input("/projects/demo/new").with_supersedes("/projects/demo/old"),
                NOW + 1,
            )
            .unwrap();
        assert_eq!(receipt.superseded, Some("/projects/demo/old".to_string()));
        let old = store.node("/projects/demo/old").unwrap();
        assert_eq!(old.superseded_by, Some(receipt.node_id));

        let new_id = receipt.node_id;
        let old_id = old.id;
        assert!(
            store
                .outbound
                .get(&new_id)
                .unwrap()
                .iter()
                .any(|edge| edge.target == old_id && edge.relation == EdgeRelation::Supersedes)
        );
    }

    #[test]
    fn superseding_a_missing_target_fails() {
        let mut store = MemoryStore::new();
        let error = store
            .write(
                input("/projects/demo/new").with_supersedes("/projects/demo/ghost"),
                NOW,
            )
            .unwrap_err();
        assert!(matches!(
            error,
            WriteError::Store(StoreError::SupersededTargetNotFound(_))
        ));
    }

    #[test]
    fn rewriting_a_superseded_path_revives_it() {
        let mut store = MemoryStore::new();
        write(&mut store, "/projects/demo/old");
        let new_id = store
            .write(
                input("/projects/demo/new").with_supersedes("/projects/demo/old"),
                NOW + 1,
            )
            .unwrap()
            .node_id;
        store.write(input("/projects/demo/old"), NOW + 2).unwrap();
        assert!(
            store
                .node("/projects/demo/old")
                .unwrap()
                .superseded_by
                .is_none()
        );
        assert!(
            store
                .outbound
                .get(&new_id)
                .is_none_or(|edges| !edges.iter().any(|e| e.relation == EdgeRelation::Supersedes)),
            "reviving should remove the stale supersedes edge"
        );
    }

    #[test]
    fn expired_nodes_are_not_readable() {
        let mut store = MemoryStore::new();
        let mut short = input("/projects/demo/short");
        short.ttl_tier = Some(TtlTier::Ephemeral);
        store.write(short, NOW).unwrap();
        let path = "/projects/demo/short".to_string();

        let outcomes = store.read(std::slice::from_ref(&path), NOW + 1);
        assert!(matches!(outcomes[0], ReadOutcome::Found { .. }));

        let outcomes = store.read(
            &[path],
            NOW + TtlTier::Ephemeral.base_ttl_secs().unwrap() + 1,
        );
        assert!(matches!(outcomes[0], ReadOutcome::Expired { .. }));
    }

    #[test]
    fn read_touches_and_extends_ttl_with_a_cap() {
        let mut store = MemoryStore::new();
        write(&mut store, "/projects/demo/a");
        let path = "/projects/demo/a".to_string();
        let base = TtlTier::Architectural.base_ttl_secs().unwrap();

        store.read(std::slice::from_ref(&path), NOW + 100);
        let node = store.node(&path).unwrap();
        assert_eq!(node.access_count, 1);
        assert_eq!(node.last_accessed_at, NOW + 100);
        assert_eq!(
            node.expires_at,
            Some(NOW + base + base / 4).map(|e| e.min(NOW + 100 + base))
        );
    }

    #[test]
    fn read_reports_missing_paths_and_dedupes() {
        let mut store = MemoryStore::new();
        write(&mut store, "/projects/demo/a");
        let outcomes = store.read(
            &[
                "/projects/demo/a".to_string(),
                "/projects/demo/a".to_string(),
                "/projects/demo/missing".to_string(),
            ],
            NOW,
        );
        assert_eq!(outcomes.len(), 2);
        assert!(matches!(outcomes[1], ReadOutcome::NotFound { .. }));
    }

    #[test]
    fn peek_does_not_touch_or_extend_ttl() {
        let mut store = MemoryStore::new();
        write(&mut store, "/projects/demo/a");
        let path = "/projects/demo/a".to_string();
        let before = store.node("/projects/demo/a").unwrap().clone();

        let outcomes = store.peek(std::slice::from_ref(&path), NOW + 100);

        let after = store.node("/projects/demo/a").unwrap();
        assert!(matches!(outcomes[0], ReadOutcome::Found { .. }));
        assert_eq!(after.access_count, before.access_count);
        assert_eq!(after.last_accessed_at, before.last_accessed_at);
        assert_eq!(after.expires_at, before.expires_at);
        assert_eq!(
            after.effective_importance(NOW + 100),
            before.effective_importance(NOW + 100)
        );
    }

    #[test]
    fn peek_matches_read_lookup_semantics_without_touching() {
        let mut store = MemoryStore::new();
        write(&mut store, "/projects/demo/a");
        let mut short = input("/projects/demo/short");
        short.ttl_tier = Some(TtlTier::Ephemeral);
        store.write(short, NOW).unwrap();

        let peeked = store.peek(
            &[
                "/projects/demo/a".to_string(),
                "/projects/demo/a".to_string(),
                "/projects/demo/missing".to_string(),
            ],
            NOW + 1,
        );
        assert_eq!(peeked.len(), 2);
        assert!(matches!(
            &peeked[0],
            ReadOutcome::Found { rendered, .. } if rendered.contains("reads: 0")
        ));
        assert!(matches!(peeked[1], ReadOutcome::NotFound { .. }));

        let expired = store.peek(
            &["/projects/demo/short".to_string()],
            NOW + TtlTier::Ephemeral.base_ttl_secs().unwrap() + 1,
        );
        assert!(matches!(expired[0], ReadOutcome::Expired { .. }));

        // None of the peeks above changed the access metrics or TTL.
        let node = store.node("/projects/demo/a").unwrap();
        assert_eq!(node.access_count, 0);
        assert_eq!(node.last_accessed_at, NOW);
        assert_eq!(
            node.expires_at,
            Some(NOW + TtlTier::Architectural.base_ttl_secs().unwrap())
        );
    }

    #[test]
    fn graph_level_aggregates_groups_and_edges_without_touching() {
        let mut store = MemoryStore::new();
        write(&mut store, "/projects/alpha");
        write(&mut store, "/projects/alpha/one");
        write(&mut store, "/projects/alpha/two");
        write(&mut store, "/projects/beta/one");
        store
            .link(
                "/projects/alpha/one",
                "/projects/beta/one",
                EdgeRelation::RelatesTo,
                false,
            )
            .unwrap();
        store
            .link(
                "/projects/alpha/two",
                "/projects/alpha/one",
                EdgeRelation::DependsOn,
                false,
            )
            .unwrap();

        let before = lifecycle(&store);
        let level = store.graph_level(Some("/projects"), NOW);

        let alpha = level
            .groups
            .iter()
            .find(|group| group.path == "/projects/alpha")
            .unwrap();
        assert_eq!(alpha.subtree_nodes, 3);
        assert_eq!(alpha.direct_nodes, 1);
        assert_eq!(
            level
                .groups
                .iter()
                .find(|group| group.path == "/projects/beta")
                .unwrap()
                .subtree_nodes,
            1
        );
        assert_eq!(
            level.edges,
            vec![
                GraphEdge {
                    source: "/projects/alpha".to_string(),
                    target: Some("/projects/alpha".to_string()),
                    relation: EdgeRelation::DependsOn,
                    count: 1,
                },
                GraphEdge {
                    source: "/projects/alpha".to_string(),
                    target: Some("/projects/beta".to_string()),
                    relation: EdgeRelation::RelatesTo,
                    count: 1,
                },
            ]
        );
        assert_eq!(lifecycle(&store), before);
    }

    #[test]
    fn graph_level_buckets_edges_leaving_the_frontier() {
        let mut store = MemoryStore::new();
        write(&mut store, "/projects/alpha/one");
        write(&mut store, "/projects/alpha/two");
        write(&mut store, "/projects/beta/one");
        store
            .link(
                "/projects/alpha/one",
                "/projects/beta/one",
                EdgeRelation::Calls,
                false,
            )
            .unwrap();

        let level = store.graph_level(Some("/projects/alpha"), NOW);

        assert_eq!(
            level
                .groups
                .iter()
                .map(|group| group.path.as_str())
                .collect::<Vec<_>>(),
            vec!["/projects/alpha/one", "/projects/alpha/two"]
        );
        assert_eq!(
            level.edges,
            vec![GraphEdge {
                source: "/projects/alpha/one".to_string(),
                target: None,
                relation: EdgeRelation::Calls,
                count: 1,
            }]
        );
    }

    #[test]
    fn nodes_page_walks_every_active_node_once() {
        let mut store = MemoryStore::new();
        for path in [
            "/projects/a",
            "/projects/a/one",
            "/projects/a/two",
            "/projects/a/three",
            "/projects/ab/four",
        ] {
            write(&mut store, path);
        }

        let before = lifecycle(&store);
        let first = store.nodes_page("/projects/a", None, 2, NOW);
        assert_eq!(
            first
                .nodes
                .iter()
                .map(|node| node.path.as_str())
                .collect::<Vec<_>>(),
            vec!["/projects/a", "/projects/a/one"]
        );

        let cursor = first.next_cursor.expect("a second page exists");
        let second = store.nodes_page("/projects/a", Some(&cursor), 2, NOW);
        assert_eq!(
            second
                .nodes
                .iter()
                .map(|node| node.path.as_str())
                .collect::<Vec<_>>(),
            vec!["/projects/a/three", "/projects/a/two"]
        );
        assert!(second.next_cursor.is_none());
        assert_eq!(lifecycle(&store), before);
    }

    #[test]
    fn link_add_and_remove() {
        let mut store = MemoryStore::new();
        write(&mut store, "/projects/demo/a");
        write(&mut store, "/projects/demo/b");

        assert!(
            store
                .link(
                    "/projects/demo/a",
                    "/projects/demo/b",
                    EdgeRelation::Calls,
                    false
                )
                .unwrap()
        );
        // Idempotent add reports no change the second time.
        assert!(
            !store
                .link(
                    "/projects/demo/a",
                    "/projects/demo/b",
                    EdgeRelation::Calls,
                    false
                )
                .unwrap()
        );
        assert!(
            store
                .link(
                    "/projects/demo/a",
                    "/projects/demo/b",
                    EdgeRelation::Calls,
                    true
                )
                .unwrap()
        );
        assert!(
            !store
                .link(
                    "/projects/demo/a",
                    "/projects/demo/b",
                    EdgeRelation::Calls,
                    true
                )
                .unwrap()
        );
    }

    #[test]
    fn link_rejects_self_and_missing_paths() {
        let mut store = MemoryStore::new();
        write(&mut store, "/projects/demo/a");
        assert!(matches!(
            store.link(
                "/projects/demo/a",
                "/projects/demo/a",
                EdgeRelation::Calls,
                false
            ),
            Err(StoreError::SelfLink(_))
        ));
        assert!(matches!(
            store.link(
                "/projects/demo/a",
                "/projects/demo/ghost",
                EdgeRelation::Calls,
                false
            ),
            Err(StoreError::LinkTargetNotFound(_))
        ));
    }

    #[test]
    fn forget_removes_everything_that_referenced_the_node() {
        let mut store = MemoryStore::new();
        write(&mut store, "/projects/demo/a");
        write(&mut store, "/projects/demo/b");
        store
            .link(
                "/projects/demo/a",
                "/projects/demo/b",
                EdgeRelation::Calls,
                false,
            )
            .unwrap();

        store.forget("/projects/demo/b").unwrap();
        assert_eq!(store.len(), 1);
        assert!(store.node("/projects/demo/b").is_none());
        assert!(store.tag_bitmap("demo").unwrap().len() == 1);
        let a_id = store.node("/projects/demo/a").unwrap().id;
        assert!(
            store
                .outbound
                .get(&a_id)
                .is_none_or(|edges| edges.is_empty())
        );

        assert!(matches!(
            store.forget("/projects/demo/b"),
            Err(StoreError::NotFound(_))
        ));
    }

    #[test]
    fn read_renders_outbound_and_inbound_scent() {
        let mut store = MemoryStore::new();
        write(&mut store, "/projects/demo/a");
        write(&mut store, "/projects/demo/b");
        store
            .link(
                "/projects/demo/a",
                "/projects/demo/b",
                EdgeRelation::DependsOn,
                false,
            )
            .unwrap();

        let outcomes = store.read(&["/projects/demo/a".to_string()], NOW);
        let ReadOutcome::Found { rendered, .. } = &outcomes[0] else {
            panic!("expected found");
        };
        assert!(rendered.contains("# [ architectural |"));
        assert!(rendered.contains("Linked Memories (Information Scent)"));
        assert!(rendered.contains("- OUT [depends_on] -> `/projects/demo/b`"));

        let outcomes = store.read(&["/projects/demo/b".to_string()], NOW);
        let ReadOutcome::Found { rendered, .. } = &outcomes[0] else {
            panic!("expected found");
        };
        assert!(rendered.contains("- IN  [depends_on] <- `/projects/demo/a`"));
    }

    #[test]
    fn superseded_read_shows_warning_banner() {
        let mut store = MemoryStore::new();
        write(&mut store, "/projects/demo/old");
        store
            .write(
                input("/projects/demo/new").with_supersedes("/projects/demo/old"),
                NOW + 1,
            )
            .unwrap();
        let outcomes = store.read(&["/projects/demo/old".to_string()], NOW + 2);
        let ReadOutcome::Found { rendered, .. } = &outcomes[0] else {
            panic!("expected found");
        };
        assert!(rendered.contains("**SUPERSEDED** by `/projects/demo/new`"));
    }

    #[test]
    fn root_prefix_yields_everything() {
        let mut store = MemoryStore::new();
        write(&mut store, "/projects/demo/a");
        let all: Vec<&str> = store
            .nodes_in_prefix("/")
            .map(|n| n.path.as_str())
            .collect();
        assert_eq!(all, vec!["/projects/demo/a"]);
    }

    #[test]
    fn scoped_read_hides_cross_scope_scent_and_supersede_details() {
        use crate::scope::Scope;

        let mut store = MemoryStore::new();
        write(&mut store, "/projects/allowed/a");
        write(&mut store, "/projects/other/b");
        store
            .link(
                "/projects/allowed/a",
                "/projects/other/b",
                EdgeRelation::Calls,
                false,
            )
            .unwrap();
        store
            .link(
                "/projects/other/b",
                "/projects/allowed/a",
                EdgeRelation::DependsOn,
                false,
            )
            .unwrap();

        let scope = Scope::parse("/projects/allowed").unwrap();
        let path = "/projects/allowed/a".to_string();

        let outcomes = store.read_scoped(std::slice::from_ref(&path), NOW, Some(&scope));
        let ReadOutcome::Found { rendered, .. } = &outcomes[0] else {
            panic!("expected found");
        };
        assert!(!rendered.contains("/projects/other/b"), "{rendered}");

        let outcomes = store.read(std::slice::from_ref(&path), NOW);
        let ReadOutcome::Found { rendered, .. } = &outcomes[0] else {
            panic!("expected found");
        };
        assert!(rendered.contains("/projects/other/b"), "{rendered}");

        // The replacement is out of scope: the banner must stay generic.
        store
            .write(
                input("/projects/other/c").with_supersedes("/projects/allowed/a"),
                NOW + 1,
            )
            .unwrap();
        let outcomes = store.read_scoped(std::slice::from_ref(&path), NOW + 2, Some(&scope));
        let ReadOutcome::Found { rendered, .. } = &outcomes[0] else {
            panic!("expected found");
        };
        assert!(
            rendered.contains("by a memory outside this scope"),
            "{rendered}"
        );
        assert!(!rendered.contains("/projects/other/c"), "{rendered}");
    }

    #[test]
    fn stats_classify_nodes_and_scope_counts() {
        let mut store = MemoryStore::new();
        write(&mut store, "/projects/a/active");
        write(&mut store, "/projects/a/old");
        store
            .write(
                input("/projects/a/new").with_supersedes("/projects/a/old"),
                NOW + 1,
            )
            .unwrap();
        let mut short = input("/projects/a/short");
        short.ttl_tier = Some(TtlTier::Ephemeral);
        store.write(short, NOW).unwrap();

        let later = NOW + TtlTier::Ephemeral.base_ttl_secs().unwrap() + 2;
        let stats = store.stats(Some("/projects/a"), later);
        assert_eq!(stats.total_nodes, 4);
        assert_eq!(stats.superseded_nodes, 1);
        assert_eq!(stats.expired_nodes, 1);
        assert_eq!(stats.active_nodes, 2);
        assert_eq!(stats.tags, 2);
        assert_eq!(stats.edges, 1, "the supersedes edge");
        assert_eq!(stats.pending_links, 0);

        assert_eq!(store.stats(Some("/projects/b"), later).total_nodes, 0);
        assert_eq!(store.stats(None, later).total_nodes, 4);
    }

    #[test]
    fn unused_nodes_exclude_read_superseded_and_expired() {
        let mut store = MemoryStore::new();
        write(&mut store, "/projects/demo/never");
        write(&mut store, "/projects/demo/read");
        write(&mut store, "/projects/demo/old");
        store
            .write(
                input("/projects/demo/new").with_supersedes("/projects/demo/old"),
                NOW + 1,
            )
            .unwrap();

        let read_path = "/projects/demo/read".to_string();
        store.read(std::slice::from_ref(&read_path), NOW + 2);

        let later = NOW + 31 * crate::model::SECS_PER_DAY;
        let unused = store.unused_nodes(Some("/projects/demo"), 30, later);
        let paths: Vec<&str> = unused.iter().map(|node| node.path.as_str()).collect();
        assert!(paths.contains(&"/projects/demo/never"));
        assert!(!paths.contains(&"/projects/demo/read"));
        assert!(!paths.contains(&"/projects/demo/old"));
        // The new superseder is also never-read, so it is listed.
        assert!(paths.contains(&"/projects/demo/new"));

        let expected = unused.len();
        assert_eq!(store.purge_unread_older_than(30, later), expected);
        assert!(store.node("/projects/demo/never").is_none());
        assert!(store.node("/projects/demo/read").is_some());
    }

    #[test]
    fn integrity_is_clean_then_reports_corruption() {
        let mut store = MemoryStore::new();
        let id = write(&mut store, "/projects/demo/a").node_id;
        assert!(store.integrity_issues().is_empty());

        store.nodes.get_mut(&id).unwrap().superseded_by = Some(999);
        store.tags.get_mut("demo").unwrap().remove(id);
        store.paths.insert("/ghost".to_string(), 999);

        let issues = store.integrity_issues();
        assert!(issues.iter().any(|issue| matches!(
            issue,
            IntegrityIssue::MissingSupersededTarget { target: 999, .. }
        )));
        assert!(issues.iter().any(|issue| matches!(
            issue,
            IntegrityIssue::TagBitmapMismatch { tag, .. } if tag == "demo"
        )));
        assert!(issues.iter().any(|issue| matches!(
            issue,
            IntegrityIssue::DanglingPath { path, .. } if path == "/ghost"
        )));
    }

    #[test]
    fn prefix_iteration_respects_segment_boundaries() {
        let mut store = MemoryStore::new();
        write(&mut store, "/projects/demo/a");
        write(&mut store, "/projects/demo-other/b");
        let paths: Vec<&str> = store
            .nodes_in_prefix("/projects/demo")
            .map(|node| node.path.as_str())
            .collect();
        assert_eq!(paths, vec!["/projects/demo/a"]);
    }
}
