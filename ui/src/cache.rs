//! Byte-budgeted LRU cache for graph replies.
//!
//! The viewer is a window, not a copy: entries are aggregates, bounded pages
//! and at most one node detail, and the whole cache is capped by an explicit
//! byte budget.

use std::collections::{HashMap, VecDeque};
use std::mem::size_of;

use mementofs::model::MemoryNode;
use mementofs::store::{GraphEdge, GraphGroup, NodeSummary};

use crate::graph::{GraphQuery, GraphReply, NodeDetail};

/// Identity of a cached graph response.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum CacheKey {
    Level(Option<String>),
    Nodes {
        prefix: String,
        cursor: Option<String>,
    },
    Node(String),
    Find {
        text: String,
        tag: Option<String>,
    },
}

impl CacheKey {
    /// Cache identity of a query, or `None` when its replies are not cached.
    pub fn for_query(query: &GraphQuery) -> Option<Self> {
        match query {
            GraphQuery::Level { prefix } => Some(Self::Level(prefix.clone())),
            GraphQuery::Nodes { prefix, cursor, .. } => Some(Self::Nodes {
                prefix: prefix.clone(),
                cursor: cursor.clone(),
            }),
            GraphQuery::Node { path } => Some(Self::Node(path.clone())),
            GraphQuery::Find { text, tag } => Some(Self::Find {
                text: text.clone(),
                tag: tag.clone(),
            }),
            GraphQuery::Fingerprint | GraphQuery::Stats => None,
        }
    }
}

impl GraphReply {
    /// Cache identity, or `None` for replies that must not be cached.
    pub fn cache_key(&self) -> Option<CacheKey> {
        match self {
            Self::Level { prefix, .. } => Some(CacheKey::Level(prefix.clone())),
            Self::Nodes { prefix, cursor, .. } => Some(CacheKey::Nodes {
                prefix: prefix.clone(),
                cursor: cursor.clone(),
            }),
            Self::Node { path, .. } => Some(CacheKey::Node(path.clone())),
            Self::Search { text, tag, .. } => Some(CacheKey::Find {
                text: text.clone(),
                tag: tag.clone(),
            }),
            Self::Stats { .. } | Self::Fingerprint { .. } | Self::Failed { .. } => None,
        }
    }
}

/// Approximate heap footprint of a cached reply.
pub fn reply_bytes(reply: &GraphReply) -> usize {
    fn tags_bytes(tags: &[String]) -> usize {
        tags.iter().map(|tag| tag.len() + size_of::<String>()).sum()
    }
    fn node_bytes(node: &MemoryNode) -> usize {
        size_of::<MemoryNode>()
            + node.path.len()
            + node.title.len()
            + node.summary.len()
            + node.body.len()
            + tags_bytes(&node.tags)
    }

    match reply {
        GraphReply::Level { prefix, level, .. } => {
            prefix.as_ref().map_or(0, String::len)
                + level
                    .groups
                    .iter()
                    .map(|group| size_of::<GraphGroup>() + group.path.len())
                    .sum::<usize>()
                + level
                    .edges
                    .iter()
                    .map(|edge| {
                        size_of::<GraphEdge>()
                            + edge.source.len()
                            + edge.target.as_ref().map_or(0, String::len)
                    })
                    .sum::<usize>()
        }
        GraphReply::Nodes { page, .. } => page
            .nodes
            .iter()
            .map(|summary| {
                size_of::<NodeSummary>()
                    + summary.path.len()
                    + summary.title.len()
                    + tags_bytes(&summary.tags)
            })
            .sum(),
        GraphReply::Node { detail, .. } => match detail {
            NodeDetail::Found { node, rendered } => node_bytes(node) + rendered.len(),
            NodeDetail::NotFound | NodeDetail::Expired => 32,
        },
        GraphReply::Search { nodes, text, .. } => {
            text.len()
                + nodes
                    .iter()
                    .map(|summary| {
                        size_of::<NodeSummary>()
                            + summary.path.len()
                            + summary.title.len()
                            + tags_bytes(&summary.tags)
                    })
                    .sum::<usize>()
        }
        GraphReply::Stats { .. } => 64,
        GraphReply::Fingerprint { .. } => 64,
        GraphReply::Failed { error, .. } => error.len(),
    }
}

/// LRU cache capped by an approximate byte budget.
pub struct GraphCache {
    budget: usize,
    bytes: usize,
    entries: HashMap<CacheKey, GraphReply>,
    /// Least-recently used first. May contain stale duplicates, skipped on
    /// eviction when the key appears again later.
    order: VecDeque<CacheKey>,
}

impl GraphCache {
    pub fn new(byte_budget: usize) -> Self {
        Self {
            budget: byte_budget,
            bytes: 0,
            entries: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    /// Look an entry up, marking it as most recently used.
    #[allow(dead_code)] // used by the canvas milestone
    pub fn get(&mut self, key: &CacheKey) -> Option<&GraphReply> {
        if !self.entries.contains_key(key) {
            return None;
        }
        self.order.push_back(key.clone());
        self.entries.get(key)
    }

    /// Insert a reply. Failures are not cached.
    pub fn insert(&mut self, reply: GraphReply) {
        let Some(key) = reply.cache_key() else {
            return;
        };
        let bytes = reply_bytes(&reply);
        if let Some(previous) = self.entries.insert(key.clone(), reply) {
            self.bytes -= reply_bytes(&previous);
        }
        self.bytes += bytes;
        self.order.push_back(key);
        self.evict();
    }

    fn evict(&mut self) {
        while self.bytes > self.budget {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if self.order.contains(&oldest) {
                continue;
            }
            if let Some(reply) = self.entries.remove(&oldest) {
                self.bytes -= reply_bytes(&reply);
            }
        }
    }

    /// Drop every entry, e.g. after the store changed.
    pub fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.bytes = 0;
    }

    pub fn bytes(&self) -> usize {
        self.bytes
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[allow(dead_code)] // used by the canvas milestone
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use mementofs::store::GraphLevel;

    use super::*;
    use crate::graph::GraphQuery;

    fn level_reply(prefix: &str) -> GraphReply {
        GraphReply::Level {
            prefix: Some(prefix.to_string()),
            level: GraphLevel {
                groups: vec![GraphGroup {
                    path: format!("{prefix}/group"),
                    subtree_nodes: 3,
                    direct_nodes: 1,
                    last_updated: 0,
                }],
                edges: Vec::new(),
            },
            truncated_groups: 0,
        }
    }

    fn key(prefix: &str) -> CacheKey {
        CacheKey::Level(Some(prefix.to_string()))
    }

    #[test]
    fn entries_over_budget_are_evicted_least_recently_used_first() {
        let mut cache = GraphCache::new(usize::MAX);
        cache.insert(level_reply("/a"));
        cache.insert(level_reply("/b"));
        let two_entries = cache.bytes();

        let mut cache = GraphCache::new(two_entries);
        cache.insert(level_reply("/a"));
        cache.insert(level_reply("/b"));
        assert_eq!(cache.len(), 2);

        // Touch /a, then make room for /c: /b is the least recently used.
        assert!(cache.get(&key("/a")).is_some());
        cache.insert(level_reply("/c"));

        assert!(cache.get(&key("/a")).is_some());
        assert!(cache.get(&key("/b")).is_none());
        assert!(cache.get(&key("/c")).is_some());
    }

    #[test]
    fn failures_are_not_cached_and_clear_resets_everything() {
        let mut cache = GraphCache::new(1024);
        cache.insert(GraphReply::Failed {
            query: GraphQuery::Level { prefix: None },
            error: "daemon down".to_string(),
        });
        assert!(cache.is_empty());

        cache.insert(level_reply("/a"));
        assert!(cache.bytes() > 0);
        cache.clear();
        assert!(cache.is_empty());
        assert_eq!(cache.bytes(), 0);
    }
}
