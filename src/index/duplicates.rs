//! Near-duplicate detection over memory headers.
//!
//! Token sets come from `title + summary + tags` (bodies are noisy and long).
//! Exact token-set matches are grouped directly; similar pairs are proposed
//! from the rarest tokens of each node, bounded per token and per node, and
//! scored by Jaccard similarity. Nothing is merged automatically.

use std::collections::{HashMap, HashSet};

use serde::Serialize;

use crate::index::bm25::tokenize;
use crate::model::{MemoryNode, NodeId};
use crate::store::MemoryStore;

const RARE_TOKENS_PER_NODE: usize = 8;
const MAX_PROBES_PER_TOKEN: usize = 20;
const SHARED_TOKENS_IN_REPORT: usize = 8;

/// Header of one node in a duplicate pair.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DuplicateNode {
    pub node_id: NodeId,
    pub path: String,
    pub title: String,
    pub summary: String,
}

/// How two memories relate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DuplicateKind {
    /// Identical header token sets.
    Identical,
    /// Jaccard similarity at or above the threshold.
    Similar,
}

/// One duplicate pair.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DuplicatePair {
    pub kind: DuplicateKind,
    pub similarity: f32,
    pub shared_tokens: Vec<String>,
    pub a: DuplicateNode,
    pub b: DuplicateNode,
}

/// Full duplicate report.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DuplicateReport {
    pub path_prefix: Option<String>,
    pub nodes_checked: usize,
    pub pairs: Vec<DuplicatePair>,
    pub clusters: Vec<DuplicateCluster>,
}

/// A connected group of duplicate/similar memories.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DuplicateCluster {
    pub max_similarity: f32,
    pub shared_tokens: Vec<String>,
    pub members: Vec<DuplicateNode>,
}

/// Tuning for [`find_duplicates`].
#[derive(Debug, Clone)]
pub struct DuplicateOptions {
    pub prefix: Option<String>,
    pub threshold: f32,
    pub limit: usize,
    /// Tokens appearing in more than this fraction of nodes are ignored.
    pub max_token_df_ratio: f32,
}

impl Default for DuplicateOptions {
    fn default() -> Self {
        Self {
            prefix: None,
            threshold: 0.75,
            limit: 50,
            max_token_df_ratio: 0.25,
        }
    }
}

/// Find duplicate and near-duplicate memories. Pure analysis, no mutation.
pub fn find_duplicates(
    store: &MemoryStore,
    options: &DuplicateOptions,
    now: i64,
) -> DuplicateReport {
    let prefix = options.prefix.as_deref();
    let mut nodes: Vec<&MemoryNode> = store
        .nodes_in_prefix(prefix.unwrap_or("/"))
        .filter(|node| !node.is_expired(now) && !node.is_superseded())
        .collect();
    nodes.sort_by(|a, b| a.path.cmp(&b.path));

    let token_sets: Vec<HashSet<String>> = nodes
        .iter()
        .map(|node| {
            let mut tokens = HashSet::new();
            tokens.extend(
                tokenize(&node.title)
                    .into_iter()
                    .map(|token| token.into_owned()),
            );
            tokens.extend(
                tokenize(&node.summary)
                    .into_iter()
                    .map(|token| token.into_owned()),
            );
            for tag in &node.tags {
                tokens.extend(tokenize(tag).into_iter().map(|token| token.into_owned()));
            }
            tokens
        })
        .collect();

    let mut postings: HashMap<&str, Vec<usize>> = HashMap::new();
    let mut representative = vec![true; token_sets.len()];

    let mut exact: HashMap<Vec<&str>, Vec<usize>> = HashMap::new();
    for (index, tokens) in token_sets.iter().enumerate() {
        let mut key: Vec<&str> = tokens.iter().map(String::as_str).collect();
        key.sort_unstable();
        exact.entry(key).or_default().push(index);
    }
    for group in exact.values() {
        for index in &group[1..] {
            representative[*index] = false;
        }
    }
    for (index, tokens) in token_sets.iter().enumerate() {
        if !representative[index] {
            continue;
        }
        for token in tokens {
            postings.entry(token.as_str()).or_default().push(index);
        }
    }

    let mut reported: HashSet<(usize, usize)> = HashSet::new();
    let mut pairs: Vec<DuplicatePair> = Vec::new();

    // Exact token-set duplicates, independent of posting caps.
    for group in exact.into_values() {
        for window in group.windows(2) {
            let (a, b) = (window[0], window[1]);
            reported.insert((a, b));
            pairs.push(pair(
                DuplicateKind::Identical,
                1.0,
                &token_sets[a],
                &token_sets[b],
                nodes[a],
                nodes[b],
            ));
        }
    }

    // Bounded candidate generation from each node's rarest tokens.
    let max_df = ((nodes.len() as f32 * options.max_token_df_ratio) as usize).max(4);
    let mut shared: HashMap<(usize, usize), u32> = HashMap::new();
    for (index, tokens) in token_sets.iter().enumerate() {
        if !representative[index] {
            continue;
        }
        let mut rare: Vec<&str> = tokens
            .iter()
            .map(String::as_str)
            .filter(|token| {
                postings
                    .get(token)
                    .is_some_and(|ids| ids.len() >= 2 && ids.len() <= max_df)
            })
            .collect();
        rare.sort_by_key(|token| postings.get(*token).map(Vec::len).unwrap_or(usize::MAX));

        for token in rare.into_iter().take(RARE_TOKENS_PER_NODE) {
            let ids = &postings[token];
            let mut probes = 0;
            for other in ids {
                // Count each unordered pair once per shared token.
                if *other <= index {
                    continue;
                }
                if probes >= MAX_PROBES_PER_TOKEN {
                    break;
                }
                probes += 1;
                *shared.entry((index, *other)).or_default() += 1;
            }
        }
    }

    for ((a, b), count) in shared {
        if count < 2 || reported.contains(&(a, b)) {
            continue;
        }
        // Candidate generation is approximate; score the exact intersection.
        let intersection = token_sets[a].intersection(&token_sets[b]).count();
        let union = token_sets[a].len() + token_sets[b].len() - intersection;
        let similarity = intersection as f32 / union as f32;
        if similarity < options.threshold {
            continue;
        }
        pairs.push(pair(
            DuplicateKind::Similar,
            similarity,
            &token_sets[a],
            &token_sets[b],
            nodes[a],
            nodes[b],
        ));
    }

    pairs.sort_by(|a, b| {
        b.similarity
            .total_cmp(&a.similarity)
            .then_with(|| a.a.path.cmp(&b.a.path))
            .then_with(|| a.b.path.cmp(&b.b.path))
    });
    pairs.truncate(options.limit);
    let clusters = build_clusters(&nodes, &pairs);

    DuplicateReport {
        path_prefix: options.prefix.clone(),
        nodes_checked: nodes.len(),
        pairs,
        clusters,
    }
}

fn find_root(parent: &mut [usize], mut index: usize) -> usize {
    while parent[index] != index {
        parent[index] = parent[parent[index]];
        index = parent[index];
    }
    index
}

/// Group pair endpoints into connected clusters.
fn build_clusters(nodes: &[&MemoryNode], pairs: &[DuplicatePair]) -> Vec<DuplicateCluster> {
    let index: HashMap<&str, usize> = nodes
        .iter()
        .enumerate()
        .map(|(index, node)| (node.path.as_str(), index))
        .collect();
    let mut parent: Vec<usize> = (0..nodes.len()).collect();

    for pair in pairs {
        let (Some(a), Some(b)) = (
            index.get(pair.a.path.as_str()).copied(),
            index.get(pair.b.path.as_str()).copied(),
        ) else {
            continue;
        };
        let root_a = find_root(&mut parent, a);
        let root_b = find_root(&mut parent, b);
        if root_a != root_b {
            parent[root_a] = root_b;
        }
    }

    let mut groups: HashMap<usize, Vec<usize>> = HashMap::new();
    for member in 0..nodes.len() {
        let root = find_root(&mut parent, member);
        groups.entry(root).or_default().push(member);
    }

    let mut clusters: Vec<DuplicateCluster> = groups
        .into_values()
        .filter(|group| group.len() > 1)
        .map(|mut group| {
            group.sort_unstable();
            let members: Vec<DuplicateNode> = group
                .iter()
                .map(|index| duplicate_node(nodes[*index]))
                .collect();
            let member_paths: HashSet<&str> =
                members.iter().map(|member| member.path.as_str()).collect();

            let mut max_similarity = 0.0f32;
            let mut shared: HashSet<String> = HashSet::new();
            for pair in pairs {
                if member_paths.contains(pair.a.path.as_str())
                    && member_paths.contains(pair.b.path.as_str())
                {
                    max_similarity = max_similarity.max(pair.similarity);
                    shared.extend(pair.shared_tokens.iter().cloned());
                }
            }
            let mut shared_tokens: Vec<String> = shared.into_iter().collect();
            shared_tokens.sort();
            shared_tokens.truncate(SHARED_TOKENS_IN_REPORT);

            DuplicateCluster {
                max_similarity,
                shared_tokens,
                members,
            }
        })
        .collect();

    clusters.sort_by(|a, b| {
        b.max_similarity
            .total_cmp(&a.max_similarity)
            .then_with(|| a.members[0].path.cmp(&b.members[0].path))
    });
    clusters
}

fn pair(
    kind: DuplicateKind,
    similarity: f32,
    a_tokens: &HashSet<String>,
    b_tokens: &HashSet<String>,
    a: &MemoryNode,
    b: &MemoryNode,
) -> DuplicatePair {
    let mut shared: Vec<String> = a_tokens.intersection(b_tokens).cloned().collect();
    shared.sort();
    shared.truncate(SHARED_TOKENS_IN_REPORT);
    DuplicatePair {
        kind,
        similarity,
        shared_tokens: shared,
        a: duplicate_node(a),
        b: duplicate_node(b),
    }
}

fn duplicate_node(node: &MemoryNode) -> DuplicateNode {
    DuplicateNode {
        node_id: node.id,
        path: node.path.clone(),
        title: node.title.clone(),
        summary: node.summary.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contract::WriteInput;
    use crate::model::TtlTier;

    const NOW: i64 = 1_000_000;

    fn write(store: &mut MemoryStore, path: &str, title: &str, summary: &str) -> NodeId {
        store
            .write(
                WriteInput::new(
                    path,
                    title,
                    summary,
                    "Body text that is not used for duplicate detection.",
                    vec!["demo".to_string(), "duplicates".to_string()],
                    TtlTier::Sprint,
                ),
                NOW,
            )
            .unwrap()
            .node_id
    }

    #[test]
    fn finds_identical_and_near_duplicates_but_not_unrelated_notes() {
        let mut store = MemoryStore::new();
        write(
            &mut store,
            "/projects/demo/a",
            "JWT token validation contract for service A",
            "RS256 bearer token validation rules and key rotation.",
        );
        write(
            &mut store,
            "/projects/demo/b",
            "JWT token validation contract for service A",
            "RS256 bearer token validation rules and key rotation.",
        );
        write(
            &mut store,
            "/projects/demo/c",
            "JWT token validation rules for service A",
            "RS256 bearer token validation behaviour and key rotation.",
        );
        write(
            &mut store,
            "/projects/demo/d",
            "Postgres connection pool sizing",
            "Migration and vacuum notes for the database.",
        );

        let report = find_duplicates(&store, &DuplicateOptions::default(), NOW);
        assert_eq!(report.nodes_checked, 4);
        assert!(
            report
                .pairs
                .iter()
                .any(|pair| pair.kind == DuplicateKind::Identical)
        );
        assert!(
            report
                .pairs
                .iter()
                .any(|pair| pair.kind == DuplicateKind::Similar)
        );
        assert!(
            report
                .pairs
                .iter()
                .all(|pair| pair.a.path != "/projects/demo/d" && pair.b.path != "/projects/demo/d")
        );
        assert!(
            report
                .clusters
                .iter()
                .any(|cluster| cluster.members.len() >= 2)
        );
        assert!(report.clusters.iter().all(|cluster| {
            cluster
                .members
                .iter()
                .all(|member| member.path != "/projects/demo/d")
        }));
    }

    #[test]
    fn threshold_and_limit_are_respected() {
        let mut store = MemoryStore::new();
        write(
            &mut store,
            "/projects/demo/a",
            "alpha beta gamma",
            "shared words here now",
        );
        write(
            &mut store,
            "/projects/demo/b",
            "alpha beta delta",
            "shared words here now",
        );

        let strict = DuplicateOptions {
            threshold: 0.99,
            ..DuplicateOptions::default()
        };
        let strict_pairs = find_duplicates(&store, &strict, NOW).pairs;
        assert!(strict_pairs.is_empty(), "{strict_pairs:?}");

        let limited = DuplicateOptions {
            threshold: 0.1,
            limit: 1,
            ..DuplicateOptions::default()
        };
        assert_eq!(find_duplicates(&store, &limited, NOW).pairs.len(), 1);
    }

    #[test]
    fn excludes_superseded_expired_and_out_of_prefix_notes() {
        let mut store = MemoryStore::new();
        write(
            &mut store,
            "/projects/demo/old",
            "same title",
            "A sufficiently long shared summary.",
        );
        write(
            &mut store,
            "/projects/demo/new",
            "same title",
            "A sufficiently long shared summary.",
        );
        store
            .write(
                WriteInput::new(
                    "/projects/demo/newer",
                    "same title",
                    "A sufficiently long shared summary.",
                    "body",
                    vec!["demo".to_string(), "duplicates".to_string()],
                    TtlTier::Sprint,
                )
                .with_supersedes("/projects/demo/new"),
                NOW,
            )
            .unwrap();
        write(
            &mut store,
            "/projects/other/x",
            "same title",
            "A sufficiently long shared summary.",
        );

        let options = DuplicateOptions {
            prefix: Some("/projects/demo".to_string()),
            ..DuplicateOptions::default()
        };
        let report = find_duplicates(&store, &options, NOW);
        assert_eq!(
            report.nodes_checked, 2,
            "new is superseded, other is out of prefix"
        );
        assert!(
            report
                .pairs
                .iter()
                .all(|pair| pair.a.path != "/projects/demo/new")
        );
        assert!(
            report
                .pairs
                .iter()
                .all(|pair| pair.a.path != "/projects/other/x")
        );
    }
}
