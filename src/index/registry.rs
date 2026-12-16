//! Layer 1: the registry and topology index.
//!
//! [`overview`] provides zero-traversal discovery: a compact map of the virtual
//! directory tree plus a tag cloud, without reading a single node body.
//!
//! Milestone 1 computes the summary on demand from the path `BTreeMap`. An
//! incremental prefix trie is a later optimization, not a current claim.

use std::collections::HashMap;

use serde::Serialize;

use crate::store::MemoryStore;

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

/// Build a bird's-eye view of the store.
///
/// Expired and superseded nodes are excluded. `prefix` restricts the view to a
/// namespace; `max_tags` truncates the tag cloud.
pub fn overview(store: &MemoryStore, prefix: Option<&str>, max_tags: usize, now: i64) -> Overview {
    let base = match prefix {
        Some(prefix) if !prefix.is_empty() && prefix != "/" => {
            prefix.trim_end_matches('/').to_string()
        }
        _ => String::new(),
    };

    #[derive(Default)]
    struct DirectoryAggregate {
        count: u32,
        last_updated: i64,
        tags: HashMap<String, u32>,
    }

    let mut directories: HashMap<String, DirectoryAggregate> = HashMap::new();
    let mut tag_counts: HashMap<String, u32> = HashMap::new();
    let mut total_nodes = 0;

    for node in store.nodes_in_prefix(if base.is_empty() { "/" } else { &base }) {
        if node.is_expired(now) || node.is_superseded() {
            continue;
        }
        total_nodes += 1;
        for tag in &node.tags {
            *tag_counts.entry(tag.clone()).or_default() += 1;
        }

        let relative = if base.is_empty() {
            node.path.as_str()
        } else {
            &node.path[base.len()..]
        };
        let relative = relative.trim_start_matches('/');
        let Some(first) = relative
            .split('/')
            .next()
            .filter(|segment| !segment.is_empty())
        else {
            continue;
        };
        let directory_path = if base.is_empty() {
            format!("/{first}")
        } else {
            format!("{base}/{first}")
        };

        let aggregate = directories.entry(directory_path).or_default();
        aggregate.count += 1;
        aggregate.last_updated = aggregate.last_updated.max(node.updated_at);
        for tag in &node.tags {
            *aggregate.tags.entry(tag.clone()).or_default() += 1;
        }
    }

    let mut tags: Vec<TagCount> = tag_counts
        .into_iter()
        .map(|(tag, count)| TagCount { tag, count })
        .collect();
    sort_tag_counts(&mut tags);
    tags.truncate(max_tags);

    let mut directories: Vec<DirectorySummary> = directories
        .into_iter()
        .map(|(path, aggregate)| {
            let mut top_tags: Vec<TagCount> = aggregate
                .tags
                .into_iter()
                .map(|(tag, count)| TagCount { tag, count })
                .collect();
            sort_tag_counts(&mut top_tags);
            top_tags.truncate(5);
            DirectorySummary {
                path,
                node_count: aggregate.count,
                last_updated: aggregate.last_updated,
                top_tags,
            }
        })
        .collect();
    directories.sort_by(|a, b| a.path.cmp(&b.path));

    Overview {
        directories,
        tags,
        total_nodes,
    }
}

fn sort_tag_counts(tags: &mut [TagCount]) {
    tags.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.tag.cmp(&b.tag)));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contract::WriteInput;
    use crate::model::TtlTier;

    const NOW: i64 = 1_000_000;

    fn write(store: &mut MemoryStore, path: &str, tags: &[&str], tier: TtlTier) -> u32 {
        let receipt = store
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
            .unwrap();
        receipt.node_id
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

        let view = overview(&store, Some("/projects/a"), 30, NOW);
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

        let view = overview(&store, None, 2, NOW);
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
        let view = overview(&store, None, 30, later);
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
        let view = overview(&store, Some("/a"), 30, NOW + 500);
        assert_eq!(view.directories[0].last_updated, NOW + 500);
    }

    #[test]
    fn root_prefix_includes_everything() {
        let mut store = MemoryStore::new();
        write(&mut store, "/projects/x", &["x", "y"], TtlTier::Sprint);
        write(&mut store, "/scratch/y", &["x", "y"], TtlTier::Sprint);
        let view = overview(&store, Some("/"), 30, NOW);
        assert_eq!(view.total_nodes, 2);
        assert_eq!(view.directories.len(), 2);
    }
}
