//! Layer 1: the registry and topology index.
//!
//! [`RegistryIndex`] keeps the directory tree and tag counts incrementally, so
//! [`RegistryIndex::overview`] is proportional to the number of directories
//! under the requested prefix, not to the number of memory nodes. Expired
//! nodes are evicted lazily from an expiry-ordered queue on each query.

use std::collections::{BTreeMap, BTreeSet, HashMap};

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
    /// Timestamp -> how many nodes have it, so removals can restore the max.
    updated: BTreeMap<i64, u32>,
    tags: HashMap<String, u32>,
}

impl DirectoryAggregate {
    fn last_updated(&self) -> i64 {
        self.updated.keys().next_back().copied().unwrap_or(0)
    }

    fn add(&mut self, node: &MemoryNode) {
        self.count += 1;
        *self.updated.entry(node.updated_at).or_default() += 1;
        for tag in &node.tags {
            *self.tags.entry(tag.clone()).or_default() += 1;
        }
    }

    fn remove(&mut self, node: &NodeContribution) {
        self.count = self.count.saturating_sub(1);
        if let Some(count) = self.updated.get_mut(&node.updated_at) {
            *count -= 1;
            if *count == 0 {
                self.updated.remove(&node.updated_at);
            }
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

#[derive(Debug)]
struct NodeContribution {
    path: String,
    tags: Vec<String>,
    updated_at: i64,
    expires_at: Option<i64>,
}

/// Incremental directory/tag index over active memory nodes.
#[derive(Debug)]
pub struct RegistryIndex {
    /// Every path prefix of an indexed node, plus the root.
    directories: HashMap<String, DirectoryAggregate>,
    /// Parent directory -> immediate child directories.
    children: HashMap<String, BTreeSet<String>>,
    nodes: HashMap<NodeId, NodeContribution>,
    /// Expiry timestamp -> nodes, for lazy eviction.
    expiries: BTreeMap<i64, SmallVec<[NodeId; 4]>>,
}

impl Default for RegistryIndex {
    fn default() -> Self {
        let mut index = Self {
            directories: HashMap::new(),
            children: HashMap::new(),
            nodes: HashMap::new(),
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
        self.nodes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// Discard everything and index the given nodes.
    pub fn rebuild<'a>(&mut self, nodes: impl Iterator<Item = &'a MemoryNode>) {
        *self = Self::default();
        for node in nodes {
            self.upsert(node);
        }
    }

    /// Insert or replace a node. Superseded nodes are not indexed.
    pub fn upsert(&mut self, node: &MemoryNode) {
        self.remove(node.id);
        if node.is_superseded() {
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
        self.nodes.insert(
            node.id,
            NodeContribution {
                path: node.path.clone(),
                tags: node.tags.clone(),
                updated_at: node.updated_at,
                expires_at: node.expires_at,
            },
        );
    }

    /// Remove a node and prune directories that became empty.
    pub fn remove(&mut self, id: NodeId) {
        let Some(contribution) = self.nodes.remove(&id) else {
            return;
        };

        if let Some(expires) = contribution.expires_at {
            let empty = if let Some(ids) = self.expiries.get_mut(&expires) {
                ids.retain(|pending| *pending != id);
                ids.is_empty()
            } else {
                false
            };
            if empty {
                self.expiries.remove(&expires);
            }
        }

        let chain = directory_chain(&contribution.path);
        for directory in chain.iter().rev() {
            let prune = if let Some(aggregate) = self.directories.get_mut(directory) {
                aggregate.remove(&contribution);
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
    pub fn touch(&mut self, id: NodeId, expires_at: Option<i64>) {
        let Some(old) = self.nodes.get(&id).map(|node| node.expires_at) else {
            return;
        };
        if old == expires_at {
            return;
        }
        if let Some(old) = old {
            let empty = if let Some(ids) = self.expiries.get_mut(&old) {
                ids.retain(|pending| *pending != id);
                ids.is_empty()
            } else {
                false
            };
            if empty {
                self.expiries.remove(&old);
            }
        }
        if let Some(expires) = expires_at {
            self.expiries.entry(expires).or_default().push(id);
        }
        if let Some(node) = self.nodes.get_mut(&id) {
            node.expires_at = expires_at;
        }
    }

    /// Build the Layer 1 view for a prefix, evicting expired nodes first.
    pub fn overview(&mut self, prefix: Option<&str>, max_tags: usize, now: i64) -> Overview {
        self.evict_expired(now);
        let prefix = normalize_prefix(prefix);

        let (total_nodes, tags) = match self.directories.get(&prefix) {
            Some(aggregate) => (aggregate.count, top_tags(&aggregate.tags, max_tags)),
            None => (0, Vec::new()),
        };
        let directories = self
            .children
            .get(&prefix)
            .map(|children| {
                children
                    .iter()
                    .filter_map(|path| {
                        self.directories
                            .get(path)
                            .map(|aggregate| DirectorySummary {
                                path: path.clone(),
                                node_count: aggregate.count,
                                last_updated: aggregate.last_updated(),
                                top_tags: top_tags(&aggregate.tags, TOP_DIRECTORY_TAGS),
                            })
                    })
                    .collect()
            })
            .unwrap_or_default();

        Overview {
            directories,
            tags,
            total_nodes,
        }
    }

    /// Rough footprint of the index: structs, keys, tag maps and node mirrors.
    ///
    /// Deliberately approximate -- it accounts for known allocations, not the
    /// hash-table load factors of the standard collections.
    pub fn approximate_memory_bytes(&self) -> usize {
        let mut total = 0;
        for (path, aggregate) in &self.directories {
            total += path.capacity() + std::mem::size_of::<DirectoryAggregate>();
            total += aggregate.updated.len() * (std::mem::size_of::<(i64, u32)>() + 16);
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
        for node in self.nodes.values() {
            total += std::mem::size_of::<NodeContribution>();
            total += node.path.capacity();
            total += node.tags.capacity() * std::mem::size_of::<String>();
            total += node.tags.iter().map(String::capacity).sum::<usize>();
        }
        for ids in self.expiries.values() {
            total += ids.capacity() * std::mem::size_of::<NodeId>();
        }
        total
    }

    fn evict_expired(&mut self, now: i64) {
        while let Some((&expires, _)) = self.expiries.iter().next() {
            if expires > now {
                break;
            }
            let ids = self.expiries.remove(&expires).unwrap_or_default();
            for id in ids {
                if self
                    .nodes
                    .get(&id)
                    .is_some_and(|node| node.expires_at == Some(expires))
                {
                    self.remove(id);
                }
            }
        }
    }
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
        let view = index.overview(Some("/projects/a"), 30, NOW);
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
        let view = index.overview(None, 2, NOW);
        assert_eq!(view.tags.len(), 2);
        assert_eq!(view.tags[0].tag, "one");
        assert_eq!(view.tags[0].count, 2);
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
        let view = index.overview(None, 30, later);
        assert_eq!(view.total_nodes, 1);
        assert_eq!(view.directories[0].path, "/a");
        assert_eq!(view.directories[0].node_count, 1);
        assert_eq!(view.tags[0].count, 1);
    }

    #[test]
    fn tracks_latest_update_per_directory() {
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
        let mut index = index_of(&store);
        let view = index.overview(Some("/a"), 30, NOW + 500);
        assert_eq!(view.directories[0].last_updated, NOW + 500);
    }

    #[test]
    fn root_prefix_includes_everything() {
        let mut store = MemoryStore::new();
        write(&mut store, "/projects/x", &["x", "y"], TtlTier::Sprint);
        write(&mut store, "/scratch/y", &["x", "y"], TtlTier::Sprint);
        let mut index = index_of(&store);
        let view = index.overview(Some("/"), 30, NOW);
        assert_eq!(view.total_nodes, 2);
        assert_eq!(view.directories.len(), 2);
    }

    #[test]
    fn incremental_remove_prunes_empty_directories() {
        let mut store = MemoryStore::new();
        let id = write(
            &mut store,
            "/projects/a/auth/x",
            &["auth", "jwt"],
            TtlTier::Sprint,
        );
        let mut index = index_of(&store);
        assert_eq!(index.overview(None, 30, NOW).total_nodes, 1);

        index.remove(id);
        assert!(index.is_empty());
        let view = index.overview(None, 30, NOW);
        assert_eq!(view.total_nodes, 0);
        assert!(view.directories.is_empty());
        assert!(view.tags.is_empty());
    }

    #[test]
    fn touch_keeps_a_node_past_its_original_expiry() {
        let mut store = MemoryStore::new();
        let id = write(&mut store, "/a/b", &["x", "y"], TtlTier::Ephemeral);
        let mut index = index_of(&store);
        let after_original = NOW + TtlTier::Ephemeral.base_ttl_secs().unwrap() + 1;

        // Without a touch the node is evicted lazily.
        assert_eq!(index.overview(None, 30, after_original).total_nodes, 0);

        let mut index = index_of(&store);
        index.touch(id, Some(after_original + 10_000));
        assert_eq!(index.overview(None, 30, after_original).total_nodes, 1);
    }

    #[test]
    fn upsert_replaces_previous_contribution() {
        let mut store = MemoryStore::new();
        write(&mut store, "/a/b", &["old", "tag"], TtlTier::Sprint);
        let mut index = index_of(&store);

        let mut updated = store.node("/a/b").unwrap().clone();
        updated.tags = vec!["new".to_string(), "tag".to_string()];
        updated.updated_at = NOW + 1;
        index.upsert(&updated);

        assert_eq!(index.len(), 1);
        let view = index.overview(None, 30, NOW + 1);
        assert_eq!(view.total_nodes, 1);
        assert!(view.tags.iter().any(|tag| tag.tag == "new"));
        assert!(!view.tags.iter().any(|tag| tag.tag == "old"));
        assert_eq!(view.directories[0].last_updated, NOW + 1);
    }
}
