//! Layer 1: the registry and topology index.
//!
//! [`RegistryIndex`] keeps the directory tree and tag counts incrementally, so
//! [`RegistryIndex::overview`] is proportional to the number of directories
//! under the requested prefix, not to the number of memory nodes. It stores no
//! per-node copy of paths or tags: removals receive the node from the store,
//! and membership is a compact roaring bitmap. Expired nodes are evicted
//! lazily from an expiry-ordered queue on each query.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use roaring::RoaringBitmap;
use serde::Serialize;
use smallvec::SmallVec;

use crate::model::{MemoryNode, NodeId};

const ROOT: &str = "/";
const TOP_DIRECTORY_TAGS: usize = 5;

/// A tag and how many active nodes carry it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TagCount {
    pub tag: String,
    pub count: u32,
}

/// Aggregate for one immediate child directory of the requested prefix.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DirectorySummary {
    pub path: String,
    pub node_count: u32,
    pub last_updated: i64,
    pub top_tags: Vec<TagCount>,
}

/// Layer 1 response payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Overview {
    pub directories: Vec<DirectorySummary>,
    pub tags: Vec<TagCount>,
    pub total_nodes: u32,
}

#[derive(Debug, Default)]
struct DirectoryAggregate {
    count: u32,
    max_updated: i64,
    /// Set when the newest node leaves and the max must be recomputed lazily.
    needs_recompute: bool,
    tags: HashMap<String, u32>,
}

impl DirectoryAggregate {
    fn add(&mut self, node: &MemoryNode) {
        self.count += 1;
        self.max_updated = self.max_updated.max(node.updated_at);
        for tag in &node.tags {
            *self.tags.entry(tag.clone()).or_default() += 1;
        }
    }

    fn remove(&mut self, node: &MemoryNode) {
        self.count = self.count.saturating_sub(1);
        if node.updated_at == self.max_updated {
            self.needs_recompute = true;
        }
        for tag in &node.tags {
            if let Some(count) = self.tags.get_mut(tag) {
                *count -= 1;
                if *count == 0 {
                    self.tags.remove(tag);
                }
            }
        }
    }
}

/// Incremental directory/tag index over active memory nodes.
#[derive(Debug)]
pub struct RegistryIndex {
    /// Every path prefix of an indexed node, plus the root.
    directories: HashMap<String, DirectoryAggregate>,
    /// Parent directory -> immediate child directories.
    children: HashMap<String, BTreeSet<String>>,
    /// Ids currently represented in the directory aggregates.
    indexed: RoaringBitmap,
    /// Expiry timestamp -> nodes, for lazy eviction (may contain stale entries).
    expiries: BTreeMap<i64, SmallVec<[NodeId; 4]>>,
}

impl Default for RegistryIndex {
    fn default() -> Self {
        let mut index = Self {
            directories: HashMap::new(),
            children: HashMap::new(),
            indexed: RoaringBitmap::new(),
            expiries: BTreeMap::new(),
        };
        index
            .directories
            .insert(ROOT.to_string(), DirectoryAggregate::default());
        index
    }
}

impl RegistryIndex {
    /// Number of indexed (non-superseded) nodes.
    pub fn len(&self) -> usize {
        self.indexed.len() as usize
    }

    pub fn is_empty(&self) -> bool {
        self.indexed.is_empty()
    }

    /// Discard everything and index the given nodes.
    pub fn rebuild<'a>(&mut self, nodes: impl Iterator<Item = &'a MemoryNode>) {
        let mut sorted: Vec<&MemoryNode> = nodes.collect();
        sorted.sort_by(|a, b| a.path.cmp(&b.path));
        self.rebuild_sorted(sorted.into_iter());
    }

    /// Rebuild from nodes already sorted by path (the store's path map order).
    ///
    /// A stack of open directories rolls child aggregates into their parent
    /// once, instead of incrementing every ancestor for every node.
    pub fn rebuild_sorted<'a>(&mut self, nodes: impl Iterator<Item = &'a MemoryNode>) {
        *self = Self::default();
        let mut stack: Vec<(String, DirectoryAggregate)> =
            vec![(ROOT.to_string(), DirectoryAggregate::default())];

        for node in nodes {
            if node.is_superseded() {
                continue;
            }
            let chain = directory_chain(&node.path);
            let mut common = 0;
            while common < stack.len() && common < chain.len() && stack[common].0 == chain[common] {
                common += 1;
            }
            while stack.len() > common {
                self.close_directory(&mut stack);
            }
            for directory in &chain[common..] {
                stack.push((directory.clone(), DirectoryAggregate::default()));
            }

            if let Some((_, leaf)) = stack.last_mut() {
                leaf.count += 1;
                leaf.max_updated = leaf.max_updated.max(node.updated_at);
                for tag in &node.tags {
                    *leaf.tags.entry(tag.clone()).or_default() += 1;
                }
            }
            if let Some(expires) = node.expires_at {
                self.expiries.entry(expires).or_default().push(node.id);
            }
            self.indexed.insert(node.id);
        }

        while stack.len() > 1 {
            self.close_directory(&mut stack);
        }
        if let Some((path, aggregate)) = stack.pop() {
            self.directories.insert(path, aggregate);
        }
    }

    /// Pop the deepest open directory and merge it into its parent.
    fn close_directory(&mut self, stack: &mut Vec<(String, DirectoryAggregate)>) {
        let Some((path, aggregate)) = stack.pop() else {
            return;
        };
        if let Some((parent_path, parent)) = stack.last_mut() {
            parent.count += aggregate.count;
            parent.max_updated = parent.max_updated.max(aggregate.max_updated);
            for (tag, count) in &aggregate.tags {
                *parent.tags.entry(tag.clone()).or_default() += count;
            }
            self.children
                .entry(parent_path.clone())
                .or_default()
                .insert(path.clone());
        }
        self.directories.insert(path, aggregate);
    }

    /// Insert a node. Superseded nodes are not indexed.
    pub fn add(&mut self, node: &MemoryNode) {
        if node.is_superseded() || !self.indexed.insert(node.id) {
            return;
        }
        let chain = directory_chain(&node.path);
        for directory in &chain {
            self.directories
                .entry(directory.clone())
                .or_default()
                .add(node);
        }
        for pair in chain.windows(2) {
            self.children
                .entry(pair[0].clone())
                .or_default()
                .insert(pair[1].clone());
        }
        if let Some(expires) = node.expires_at {
            self.expiries.entry(expires).or_default().push(node.id);
        }
    }

    /// Remove a node and prune directories that became empty.
    ///
    /// The node is required so no per-node mirror has to be stored. Removing a
    /// node that is not indexed is a no-op.
    pub fn remove(&mut self, node: &MemoryNode) {
        if !self.indexed.remove(node.id) {
            return;
        }

        let chain = directory_chain(&node.path);
        for directory in chain.iter().rev() {
            let prune = if let Some(aggregate) = self.directories.get_mut(directory) {
                aggregate.remove(node);
                aggregate.count == 0 && directory != ROOT
            } else {
                false
            };
            if !prune {
                continue;
            }
            self.directories.remove(directory);
            self.children.remove(directory);
            if let Some((parent, _)) = directory.rsplit_once('/') {
                let parent = if parent.is_empty() { ROOT } else { parent };
                let empty = if let Some(children) = self.children.get_mut(parent) {
                    children.remove(directory);
                    children.is_empty()
                } else {
                    false
                };
                if empty {
                    self.children.remove(parent);
                }
            }
        }
    }

    /// Record a changed expiry (sliding TTL on read).
    ///
    /// Old expiry entries become stale and are skipped when they surface.
    pub fn touch(&mut self, id: NodeId, expires_at: Option<i64>) {
        if let Some(expires) = expires_at {
            self.expiries.entry(expires).or_default().push(id);
        }
    }

    /// Nodes stored exactly at `path`, excluding everything in its subtree.
    ///
    /// Every node adds itself to each path prefix, so a directory's count is
    /// its whole subtree; subtracting the immediate children leaves the nodes
    /// whose path is exactly `path`.
    pub fn direct_count(&self, path: &str) -> u32 {
        let Some(aggregate) = self.directories.get(path) else {
            return 0;
        };
        let children: u32 = self
            .children
            .get(path)
            .map(|children| {
                children
                    .iter()
                    .filter_map(|child| self.directories.get(child))
                    .map(|child| child.count)
                    .sum()
            })
            .unwrap_or(0);
        aggregate.count.saturating_sub(children)
    }

    /// Build the Layer 1 view for a prefix, evicting expired nodes first.
    pub fn overview(
        &mut self,
        nodes: &HashMap<NodeId, MemoryNode>,
        prefix: Option<&str>,
        max_tags: usize,
        now: i64,
    ) -> Overview {
        self.evict_expired(nodes, now);
        let prefix = normalize_prefix(prefix);

        self.ensure_updated(&prefix, nodes, now);
        let (total_nodes, tags) = match self.directories.get(&prefix) {
            Some(aggregate) => (aggregate.count, top_tags(&aggregate.tags, max_tags)),
            None => (0, Vec::new()),
        };

        let child_paths: Vec<String> = self
            .children
            .get(&prefix)
            .map(|children| children.iter().cloned().collect())
            .unwrap_or_default();
        let mut directories = Vec::with_capacity(child_paths.len());
        for path in child_paths {
            self.ensure_updated(&path, nodes, now);
            if let Some(aggregate) = self.directories.get(&path) {
                directories.push(DirectorySummary {
                    path,
                    node_count: aggregate.count,
                    last_updated: aggregate.max_updated,
                    top_tags: top_tags(&aggregate.tags, TOP_DIRECTORY_TAGS),
                });
            }
        }

        Overview {
            directories,
            tags,
            total_nodes,
        }
    }

    /// Approximate footprint: structs, keys, tag maps, bitmap and expiry queue.
    pub fn approximate_memory_bytes(&self) -> usize {
        let mut total = 0;
        for (path, aggregate) in &self.directories {
            total += path.capacity() + std::mem::size_of::<DirectoryAggregate>();
            for tag in aggregate.tags.keys() {
                total += tag.capacity() + std::mem::size_of::<u32>() + 16;
            }
        }
        for (parent, children) in &self.children {
            total += parent.capacity();
            for child in children {
                total += child.capacity() + std::mem::size_of::<usize>();
            }
        }
        for ids in self.expiries.values() {
            total += ids.capacity() * std::mem::size_of::<NodeId>();
        }
        total += self.indexed.serialized_size();
        total
    }

    fn ensure_updated(&mut self, directory: &str, nodes: &HashMap<NodeId, MemoryNode>, now: i64) {
        let dirty = self
            .directories
            .get(directory)
            .is_some_and(|aggregate| aggregate.needs_recompute);
        if !dirty {
            return;
        }
        let max_updated = nodes
            .values()
            .filter(|node| {
                !node.is_superseded()
                    && !node.is_expired(now)
                    && under_prefix(&node.path, directory)
            })
            .map(|node| node.updated_at)
            .max()
            .unwrap_or(0);
        if let Some(aggregate) = self.directories.get_mut(directory) {
            aggregate.max_updated = max_updated;
            aggregate.needs_recompute = false;
        }
    }

    fn evict_expired(&mut self, nodes: &HashMap<NodeId, MemoryNode>, now: i64) {
        while let Some((&expires, _)) = self.expiries.iter().next() {
            if expires > now {
                break;
            }
            let ids = self.expiries.remove(&expires).unwrap_or_default();
            for id in ids {
                let Some(node) = nodes.get(&id) else {
                    continue;
                };
                if node.expires_at == Some(expires) && !node.is_superseded() {
                    self.remove(node);
                }
            }
        }

        // Touches can leave stale entries; rebuild occasionally.
        if self.expiries.len() > (self.indexed.len() as usize).saturating_mul(2).max(1024) {
            self.rebuild_expiries(nodes);
        }
    }

    fn rebuild_expiries(&mut self, nodes: &HashMap<NodeId, MemoryNode>) {
        self.expiries.clear();
        for id in &self.indexed {
            if let Some(node) = nodes.get(&id)
                && let Some(expires) = node.expires_at
            {
                self.expiries.entry(expires).or_default().push(id);
            }
        }
    }
}

fn under_prefix(path: &str, prefix: &str) -> bool {
    if prefix == ROOT {
        return path.starts_with('/');
    }
    path == prefix
        || path
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('/'))
}

fn normalize_prefix(prefix: Option<&str>) -> String {
    let trimmed = prefix.unwrap_or(ROOT).trim_end_matches('/');
    if trimmed.is_empty() {
        ROOT.to_string()
    } else {
        trimmed.to_string()
    }
}

fn top_tags(tags: &HashMap<String, u32>, max: usize) -> Vec<TagCount> {
    let mut counts: Vec<TagCount> = tags
        .iter()
        .map(|(tag, count)| TagCount {
            tag: tag.clone(),
            count: *count,
        })
        .collect();
    counts.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.tag.cmp(&b.tag)));
    counts.truncate(max);
    counts
}

/// `"/"`, `"/a"`, `"/a/b"`, ... for a node path starting with `/`.
fn directory_chain(path: &str) -> Vec<String> {
    let mut chain = vec![ROOT.to_string()];
    let mut current = String::new();
    for segment in path
        .trim_start_matches('/')
        .split('/')
        .filter(|segment| !segment.is_empty())
    {
        current.push('/');
        current.push_str(segment);
        chain.push(current.clone());
    }
    chain
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contract::WriteInput;
    use crate::model::TtlTier;
    use crate::store::MemoryStore;

    const NOW: i64 = 1_000_000;

    fn write(store: &mut MemoryStore, path: &str, tags: &[&str], tier: TtlTier) -> NodeId {
        store
            .write(
                WriteInput::new(
                    path,
                    "Demo title",
                    "A sufficiently long one-line summary.",
                    "Body text.",
                    tags.iter().map(|tag| tag.to_string()).collect(),
                    tier,
                ),
                NOW,
            )
            .unwrap()
            .node_id
    }

    fn index_of(store: &MemoryStore) -> RegistryIndex {
        let mut index = RegistryIndex::default();
        index.rebuild(store.iter_nodes());
        index
    }

    fn overview(
        index: &mut RegistryIndex,
        store: &MemoryStore,
        prefix: Option<&str>,
        now: i64,
    ) -> Overview {
        index.overview(store.node_map(), prefix, 30, now)
    }

    #[test]
    fn groups_by_immediate_child_directory() {
        let mut store = MemoryStore::new();
        write(
            &mut store,
            "/projects/a/auth/x",
            &["auth", "jwt"],
            TtlTier::Sprint,
        );
        write(
            &mut store,
            "/projects/a/auth/y",
            &["auth", "jwt"],
            TtlTier::Sprint,
        );
        write(
            &mut store,
            "/projects/a/db/z",
            &["db", "postgres"],
            TtlTier::Sprint,
        );
        write(
            &mut store,
            "/projects/b/q",
            &["other", "misc"],
            TtlTier::Sprint,
        );

        let mut index = index_of(&store);
        let view = overview(&mut index, &store, Some("/projects/a"), NOW);
        assert_eq!(view.total_nodes, 3);
        assert_eq!(view.directories.len(), 2);
        assert_eq!(view.directories[0].path, "/projects/a/auth");
        assert_eq!(view.directories[0].node_count, 2);
        assert_eq!(view.directories[0].top_tags[0].tag, "auth");
        assert_eq!(view.directories[1].path, "/projects/a/db");
    }

    #[test]
    fn tag_cloud_is_truncated() {
        let mut store = MemoryStore::new();
        write(&mut store, "/a/b", &["one", "two"], TtlTier::Sprint);
        write(&mut store, "/a/c", &["one", "three"], TtlTier::Sprint);

        let mut index = index_of(&store);
        let view = index.overview(store.node_map(), None, 2, NOW);
        assert_eq!(view.tags.len(), 2);
        assert_eq!(view.tags[0].tag, "one");
        assert_eq!(view.tags[0].count, 2);

        let view = index.overview(store.node_map(), None, 0, NOW);
        assert!(view.tags.is_empty());
    }

    #[test]
    fn expired_and_superseded_nodes_are_excluded() {
        let mut store = MemoryStore::new();
        write(&mut store, "/a/ephemeral", &["x", "y"], TtlTier::Ephemeral);
        write(&mut store, "/a/old", &["x", "y"], TtlTier::Sprint);
        store
            .write(
                WriteInput::new(
                    "/a/new",
                    "Demo title",
                    "A sufficiently long one-line summary.",
                    "Body text.",
                    vec!["x".to_string(), "y".to_string()],
                    TtlTier::Sprint,
                )
                .with_supersedes("/a/old"),
                NOW,
            )
            .unwrap();

        let later = NOW + TtlTier::Ephemeral.base_ttl_secs().unwrap() + 1;
        let mut index = index_of(&store);
        let view = overview(&mut index, &store, None, later);
        assert_eq!(view.total_nodes, 1);
        assert_eq!(view.directories[0].path, "/a");
        assert_eq!(view.directories[0].node_count, 1);
        assert_eq!(view.tags[0].count, 1);
    }

    #[test]
    fn tracks_latest_update_and_recomputes_after_removal() {
        let mut store = MemoryStore::new();
        write(&mut store, "/a/b/one", &["x", "y"], TtlTier::Sprint);
        store
            .write(
                WriteInput::new(
                    "/a/b/two",
                    "Demo title",
                    "A sufficiently long one-line summary.",
                    "Body text.",
                    vec!["x".to_string(), "y".to_string()],
                    TtlTier::Sprint,
                ),
                NOW + 500,
            )
            .unwrap();

        assert_eq!(
            store.overview(Some("/a"), 30, NOW).directories[0].last_updated,
            NOW + 500
        );

        store.forget("/a/b/two").unwrap();
        assert_eq!(
            store.overview(Some("/a"), 30, NOW).directories[0].last_updated,
            NOW
        );
    }

    #[test]
    fn root_prefix_includes_everything() {
        let mut store = MemoryStore::new();
        write(&mut store, "/projects/x", &["x", "y"], TtlTier::Sprint);
        write(&mut store, "/scratch/y", &["x", "y"], TtlTier::Sprint);
        let mut index = index_of(&store);
        let view = overview(&mut index, &store, Some("/"), NOW);
        assert_eq!(view.total_nodes, 2);
        assert_eq!(view.directories.len(), 2);
    }

    #[test]
    fn removing_prunes_empty_directories() {
        let mut store = MemoryStore::new();
        write(
            &mut store,
            "/projects/a/auth/x",
            &["auth", "jwt"],
            TtlTier::Sprint,
        );
        let mut index = index_of(&store);
        assert_eq!(overview(&mut index, &store, None, NOW).total_nodes, 1);

        let node = store.node("/projects/a/auth/x").unwrap();
        index.remove(node);
        assert!(index.is_empty());
        let view = overview(&mut index, &store, None, NOW);
        assert_eq!(view.total_nodes, 0);
        assert!(view.directories.is_empty());
        assert!(view.tags.is_empty());
    }

    #[test]
    fn stale_expiry_entries_do_not_evict_touched_nodes() {
        let mut store = MemoryStore::new();
        write(&mut store, "/a/b", &["x", "y"], TtlTier::Ephemeral);
        let original = store.node("/a/b").unwrap().expires_at.unwrap();

        // Sliding TTL updates the node and pushes a newer expiry entry; the
        // original entry becomes stale.
        let path = "/a/b".to_string();
        store.read(std::slice::from_ref(&path), NOW + 1_000);

        assert_eq!(store.overview(None, 30, original + 1).total_nodes, 1);
    }

    #[test]
    fn bulk_rebuild_matches_incremental() {
        let mut store = MemoryStore::new();
        for i in 0..80 {
            let path = format!("/projects/p{}/t{}/n{i}", i % 5, i % 7);
            let tags = [format!("tag{}", i % 3), "common".to_string()];
            let tag_refs: Vec<&str> = tags.iter().map(String::as_str).collect();
            write(&mut store, &path, &tag_refs, TtlTier::Sprint);
        }

        let mut incremental = RegistryIndex::default();
        for node in store.iter_nodes() {
            incremental.add(node);
        }
        let mut bulk = RegistryIndex::default();
        bulk.rebuild(store.iter_nodes());

        assert_eq!(bulk.len(), incremental.len());
        for prefix in [
            None,
            Some("/projects"),
            Some("/projects/p1"),
            Some("/projects/p1/t1"),
        ] {
            assert_eq!(
                bulk.overview(store.node_map(), prefix, 30, NOW),
                incremental.overview(store.node_map(), prefix, 30, NOW)
            );
        }
    }

    #[test]
    fn adding_a_superseded_node_is_a_no_op() {
        let mut store = MemoryStore::new();
        write(&mut store, "/a/b", &["x", "y"], TtlTier::Sprint);
        write(&mut store, "/a/c", &["x", "y"], TtlTier::Sprint);
        store
            .write(
                WriteInput::new(
                    "/a/d",
                    "Demo title",
                    "A sufficiently long one-line summary.",
                    "Body text.",
                    vec!["x".to_string(), "y".to_string()],
                    TtlTier::Sprint,
                )
                .with_supersedes("/a/c"),
                NOW,
            )
            .unwrap();

        let mut index = index_of(&store);
        let superseded = store.node("/a/c").unwrap();
        index.add(superseded);
        assert_eq!(index.len(), 2);
    }
}
