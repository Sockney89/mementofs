//! Layer 2: hybrid lexical + semantic search with header-only projection.
//!
//! The pipeline is exactly the specification's:
//! 1. bitmap/tag + path-prefix + expiry/supersede pre-filter,
//! 2. BM25 + optional cosine scoring combined with effective importance,
//! 3. projection to node headers (never bodies).

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::index::bm25::{Bm25Index, tokenize};
use crate::index::vector::{EmbedError, Embedder, VectorIndex, quantize};
use crate::model::{MemoryNode, NodeId, TtlTier};
use crate::store::MemoryStore;

/// Tool-level search request (`memento_search` inputs).
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SearchQuery {
    pub query: Option<String>,
    pub tags_all: Vec<String>,
    pub tags_any: Vec<String>,
    pub path_prefix: Option<String>,
    pub min_importance: Option<f32>,
    pub include_superseded: bool,
    pub limit: Option<usize>,
}

impl SearchQuery {
    pub fn new(query: impl Into<String>) -> Self {
        Self {
            query: Some(query.into()),
            ..Self::default()
        }
    }

    /// `limit` clamped to the specification's 1..=25, defaulting to 8.
    pub fn effective_limit(&self) -> usize {
        self.limit.unwrap_or(8).clamp(1, 25)
    }
}

/// Component scores of a hit, kept for observability and tests.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SearchScore {
    pub total: f32,
    pub lexical: f32,
    pub semantic: Option<f32>,
    pub importance: f32,
}

/// Header-only search result: deliberately has no `body` field.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SearchHit {
    pub node_id: NodeId,
    pub path: String,
    pub title: String,
    pub summary: String,
    pub tags: Vec<String>,
    pub ttl_tier: TtlTier,
    pub effective_importance: f32,
    pub created_at: i64,
    pub updated_at: i64,
    pub last_accessed_at: i64,
    pub access_count: u32,
    pub ttl_remaining_secs: Option<i64>,
    pub superseded_by: Option<NodeId>,
    pub superseded_by_path: Option<String>,
    pub edge_count: usize,
    pub score: SearchScore,
}

/// Search failure: query embedding or a warming index.
#[derive(Debug, thiserror::Error)]
pub enum SearchError {
    #[error(transparent)]
    Embed(#[from] EmbedError),
    #[error("the search index is still warming up; retry shortly")]
    Warming,
}

/// Owns the lexical index, the vector index and (optionally) an embedder.
pub struct SearchEngine {
    bm25: Bm25Index,
    vectors: VectorIndex,
    embedder: Option<Box<dyn Embedder>>,
}

impl fmt::Debug for SearchEngine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SearchEngine")
            .field("documents", &self.bm25.len())
            .field("vectors", &self.vectors.len())
            .field(
                "embedder_dimensions",
                &self.embedder.as_ref().map(|embedder| embedder.dimensions()),
            )
            .finish()
    }
}

impl SearchEngine {
    /// Create an engine; `embedder` enables semantic scoring.
    pub fn new(embedder: Option<Box<dyn Embedder>>) -> Self {
        Self {
            bm25: Bm25Index::default(),
            vectors: VectorIndex::new(),
            embedder,
        }
    }

    /// Whether semantic scoring is available.
    pub fn semantic_enabled(&self) -> bool {
        self.embedder.is_some()
    }

    /// Embed and quantize text, or `None` when no embedder is configured.
    pub fn embed(&self, text: &str) -> Result<Option<Vec<i8>>, EmbedError> {
        match &self.embedder {
            Some(embedder) => Ok(Some(quantize(&embedder.embed(text)?))),
            None => Ok(None),
        }
    }

    /// Load persisted vectors without rebuilding the lexical index.
    pub fn set_vectors(&mut self, vectors: Vec<(NodeId, Vec<i8>)>) {
        self.vectors = VectorIndex::from_state(vectors);
    }

    /// Swap in a rebuilt lexical index (lazy warm-up).
    pub fn replace_bm25(&mut self, index: Bm25Index) {
        self.bm25 = index;
    }

    /// Rebuild the lexical index from the store and load persisted vectors.
    pub fn rebuild(&mut self, store: &MemoryStore, vectors: Vec<(NodeId, Vec<i8>)>) {
        use rayon::prelude::*;

        let shard_count = rayon::current_num_threads().max(1);
        let mut buckets: Vec<Vec<&MemoryNode>> = vec![Vec::new(); shard_count];
        let mut max_id: NodeId = 0;
        for node in store.iter_nodes() {
            buckets[node.id as usize % shard_count].push(node);
            max_id = max_id.max(node.id);
        }

        let built: Vec<_> = buckets
            .into_par_iter()
            .map(|bucket| crate::index::bm25::build_shard(&bucket))
            .collect();
        self.bm25 = Bm25Index::from_shards(built, max_id);
        self.vectors = VectorIndex::from_state(vectors);
    }

    /// Index a written node and its (optional) embedding.
    pub fn upsert(&mut self, node: &MemoryNode, embedding: Option<Vec<i8>>) {
        self.bm25.upsert(node);
        match embedding {
            Some(vector) => self.vectors.upsert(node.id, vector),
            None => {
                self.vectors.remove(node.id);
            }
        }
    }

    /// Drop a deleted node from both indexes.
    pub fn remove(&mut self, id: NodeId) {
        self.bm25.remove(id);
        self.vectors.remove(id);
    }

    /// Deterministic vector state for snapshots.
    pub fn vector_state(&self) -> Vec<(NodeId, Vec<i8>)> {
        self.vectors.to_state()
    }

    /// Whether a node already has a persisted embedding.
    pub fn has_vector(&self, id: NodeId) -> bool {
        self.vectors.get(id).is_some()
    }

    /// Attach a precomputed embedding (reindex).
    pub fn set_vector(&mut self, id: NodeId, vector: Vec<i8>) {
        self.vectors.upsert(id, vector);
    }

    /// Run a hybrid search and project hits to headers.
    pub fn search(
        &self,
        store: &MemoryStore,
        query: &SearchQuery,
        now: i64,
    ) -> Result<Vec<SearchHit>, SearchError> {
        let limit = query.effective_limit();
        let query_tokens = query.query.as_deref().map(tokenize).unwrap_or_default();
        let semantic_query: Option<Vec<i8>> = match (&self.embedder, query.query.as_deref()) {
            (Some(embedder), Some(text)) if !text.trim().is_empty() => {
                Some(quantize(&embedder.embed(text)?))
            }
            _ => None,
        };
        let semantic_active = semantic_query.is_some();
        let scoped =
            !query.tags_all.is_empty() || !query.tags_any.is_empty() || query.path_prefix.is_some();

        // With no scope filters and no semantic scoring, the postings alone
        // identify every document worth ranking; skip the O(N) candidate scan.
        let candidates: Option<Vec<NodeId>> =
            if semantic_active || query_tokens.is_empty() || scoped {
                Some(candidates(store, query, now))
            } else {
                None
            };
        if candidates.as_ref().is_some_and(Vec::is_empty) {
            return Ok(Vec::new());
        }

        let allowed: Option<HashSet<NodeId>> =
            candidates.as_ref().map(|ids| ids.iter().copied().collect());
        let lexical_scores = self.bm25.score_candidates(&query_tokens, allowed.as_ref());

        let mut heap: BinaryHeap<RankedHit> = BinaryHeap::new();

        match &candidates {
            None => {
                for (id, raw) in &lexical_scores {
                    let Some(node) = store.node_by_id(*id) else {
                        continue;
                    };
                    if !matches(node, query, None, now) {
                        continue;
                    }
                    let lexical = Bm25Index::normalize(*raw);
                    let importance = node.effective_importance(now);
                    let total = 0.75 * lexical + 0.25 * importance;
                    keep_top_k(
                        &mut heap,
                        build_hit(node, store, now, lexical, None, importance, total),
                        limit,
                    );
                }
            }
            Some(ids) => {
                let lexical_scores: HashMap<NodeId, f32> = lexical_scores.into_iter().collect();
                for id in ids {
                    let Some(node) = store.node_by_id(*id) else {
                        continue;
                    };
                    let lexical =
                        Bm25Index::normalize(lexical_scores.get(id).copied().unwrap_or(0.0));
                    let semantic = if semantic_active {
                        Some(
                            semantic_query
                                .as_ref()
                                .and_then(|query_vector| self.vectors.similarity(*id, query_vector))
                                .unwrap_or(0.0),
                        )
                    } else {
                        None
                    };
                    let has_query = !query_tokens.is_empty() || semantic_active;
                    if has_query && lexical == 0.0 && semantic.unwrap_or(0.0) == 0.0 {
                        continue;
                    }

                    let importance = node.effective_importance(now);
                    let total = match semantic {
                        Some(semantic) => 0.45 * semantic + 0.35 * lexical + 0.20 * importance,
                        None if query_tokens.is_empty() => importance,
                        None => 0.75 * lexical + 0.25 * importance,
                    };
                    keep_top_k(
                        &mut heap,
                        build_hit(node, store, now, lexical, semantic, importance, total),
                        limit,
                    );
                }
            }
        }

        Ok(heap
            .into_sorted_vec()
            .into_iter()
            .map(|ranked| ranked.0)
            .collect())
    }
}

/// Reverse-quality ordering: the max-heap keeps the *worst* hit on top, so the
/// bounded heap can evict it in O(log K).
struct RankedHit(SearchHit);

impl Ord for RankedHit {
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .0
            .score
            .total
            .total_cmp(&self.0.score.total)
            .then_with(|| self.0.path.cmp(&other.0.path))
    }
}

impl PartialOrd for RankedHit {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for RankedHit {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for RankedHit {}

fn keep_top_k(heap: &mut BinaryHeap<RankedHit>, hit: SearchHit, limit: usize) {
    heap.push(RankedHit(hit));
    if heap.len() > limit {
        heap.pop();
    }
}

fn build_hit(
    node: &MemoryNode,
    store: &MemoryStore,
    now: i64,
    lexical: f32,
    semantic: Option<f32>,
    importance: f32,
    total: f32,
) -> SearchHit {
    SearchHit {
        node_id: node.id,
        path: node.path.clone(),
        title: node.title.clone(),
        summary: node.summary.clone(),
        tags: node.tags.clone(),
        ttl_tier: node.ttl_tier,
        effective_importance: importance,
        created_at: node.created_at,
        updated_at: node.updated_at,
        last_accessed_at: node.last_accessed_at,
        access_count: node.access_count,
        ttl_remaining_secs: node.ttl_remaining(now),
        superseded_by: node.superseded_by,
        superseded_by_path: node
            .superseded_by
            .and_then(|id| store.node_by_id(id))
            .map(|newer| newer.path.clone()),
        edge_count: store.edge_count(node.id),
        score: SearchScore {
            total,
            lexical,
            semantic,
            importance,
        },
    }
}

fn candidates(store: &MemoryStore, query: &SearchQuery, now: i64) -> Vec<NodeId> {
    let mut tagged: Option<HashSet<NodeId>> = None;

    for tag in &query.tags_all {
        let Some(bitmap) = store.tag_bitmap(tag) else {
            return Vec::new();
        };
        let ids: HashSet<NodeId> = bitmap.iter().collect();
        tagged = Some(match tagged {
            Some(previous) => previous.intersection(&ids).copied().collect(),
            None => ids,
        });
        if tagged.as_ref().is_some_and(HashSet::is_empty) {
            return Vec::new();
        }
    }
    if !query.tags_any.is_empty() {
        let mut any = HashSet::new();
        for tag in &query.tags_any {
            if let Some(bitmap) = store.tag_bitmap(tag) {
                any.extend(bitmap.iter());
            }
        }
        tagged = Some(match tagged {
            Some(previous) => previous.intersection(&any).copied().collect(),
            None => any,
        });
    }

    let prefix_ids: Option<HashSet<NodeId>> = query
        .path_prefix
        .as_deref()
        .map(|prefix| store.nodes_in_prefix(prefix).map(|node| node.id).collect());

    let mut result: Vec<NodeId> = match tagged {
        Some(ids) => ids
            .into_iter()
            .filter(|id| {
                store
                    .node_by_id(*id)
                    .is_some_and(|node| matches(node, query, prefix_ids.as_ref(), now))
            })
            .collect(),
        None => store
            .iter_nodes()
            .filter(|node| matches(node, query, prefix_ids.as_ref(), now))
            .map(|node| node.id)
            .collect(),
    };
    result.sort_unstable();
    result
}

fn matches(
    node: &MemoryNode,
    query: &SearchQuery,
    prefix_ids: Option<&HashSet<NodeId>>,
    now: i64,
) -> bool {
    if prefix_ids.is_some_and(|ids| !ids.contains(&node.id)) {
        return false;
    }
    if node.is_expired(now) {
        return false;
    }
    if node.is_superseded() && !query.include_superseded {
        return false;
    }
    if query
        .min_importance
        .is_some_and(|minimum| node.effective_importance(now) < minimum)
    {
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contract::WriteInput;
    use crate::index::vector::MockEmbedder;

    const NOW: i64 = 1_000_000;

    fn write(
        store: &mut MemoryStore,
        path: &str,
        title: &str,
        body: &str,
        tags: &[&str],
    ) -> NodeId {
        store
            .write(
                WriteInput::new(
                    path,
                    title,
                    "A sufficiently long one-line summary.",
                    body,
                    tags.iter().map(|tag| tag.to_string()).collect(),
                    TtlTier::Architectural,
                ),
                NOW,
            )
            .unwrap()
            .node_id
    }

    fn populated_store() -> MemoryStore {
        let mut store = MemoryStore::new();
        write(
            &mut store,
            "/projects/service-a/auth/jwks",
            "JWKS contract",
            "RS256 public key rotation for JWT validation.",
            &["service-a", "auth", "jwt"],
        );
        write(
            &mut store,
            "/projects/service-b/auth/verifier",
            "JWT verifier",
            "Validates bearer tokens against the JWKS endpoint.",
            &["service-b", "auth", "jwt"],
        );
        write(
            &mut store,
            "/projects/service-b/db/postgres",
            "Postgres pool",
            "Connection pool sizing and migration notes.",
            &["service-b", "db", "postgres"],
        );
        store
    }

    fn bm25_engine(store: &MemoryStore) -> SearchEngine {
        let mut engine = SearchEngine::new(None);
        engine.rebuild(store, Vec::new());
        engine
    }

    #[test]
    fn tag_prefilters() {
        let store = populated_store();
        let engine = bm25_engine(&store);

        let query = SearchQuery {
            tags_all: vec!["auth".to_string()],
            ..SearchQuery::default()
        };
        let hits = engine.search(&store, &query, NOW).unwrap();
        assert_eq!(hits.len(), 2);

        let query = SearchQuery {
            tags_all: vec!["auth".to_string()],
            tags_any: vec!["postgres".to_string()],
            ..SearchQuery::default()
        };
        assert!(engine.search(&store, &query, NOW).unwrap().is_empty());

        let query = SearchQuery {
            tags_any: vec!["postgres".to_string()],
            ..SearchQuery::default()
        };
        let hits = engine.search(&store, &query, NOW).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, "/projects/service-b/db/postgres");

        let query = SearchQuery {
            tags_all: vec!["does-not-exist".to_string()],
            ..SearchQuery::default()
        };
        assert!(engine.search(&store, &query, NOW).unwrap().is_empty());
    }

    #[test]
    fn path_prefix_is_segment_aware() {
        let store = populated_store();
        let engine = bm25_engine(&store);
        let query = SearchQuery {
            path_prefix: Some("/projects/service-b".to_string()),
            ..SearchQuery::default()
        };
        let hits = engine.search(&store, &query, NOW).unwrap();
        assert_eq!(hits.len(), 2);

        let query = SearchQuery {
            path_prefix: Some("/projects/service".to_string()),
            ..SearchQuery::default()
        };
        assert!(engine.search(&store, &query, NOW).unwrap().is_empty());
    }

    #[test]
    fn superseded_and_expired_nodes_are_excluded() {
        let mut store = MemoryStore::new();
        write(
            &mut store,
            "/projects/demo/old",
            "Memory note",
            "same body",
            &["demo", "x"],
        );
        store
            .write(
                WriteInput::new(
                    "/projects/demo/new",
                    "Memory note",
                    "A sufficiently long one-line summary.",
                    "same body",
                    vec!["demo".to_string(), "x".to_string()],
                    TtlTier::Architectural,
                )
                .with_supersedes("/projects/demo/old"),
                NOW,
            )
            .unwrap();
        let engine = bm25_engine(&store);

        let query = SearchQuery::new("memory");
        let hits = engine.search(&store, &query, NOW).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, "/projects/demo/new");

        let mut query = SearchQuery::new("memory");
        query.include_superseded = true;
        assert_eq!(engine.search(&store, &query, NOW).unwrap().len(), 2);

        let mut only_expired = MemoryStore::new();
        only_expired
            .write(
                WriteInput::new(
                    "/projects/demo/short",
                    "Ephemeral note",
                    "A sufficiently long one-line summary.",
                    "body",
                    vec!["demo".to_string(), "x".to_string()],
                    TtlTier::Ephemeral,
                ),
                NOW,
            )
            .unwrap();
        let later = NOW + TtlTier::Ephemeral.base_ttl_secs().unwrap() + 1;
        let expired_engine = bm25_engine(&only_expired);
        assert!(
            expired_engine
                .search(&only_expired, &SearchQuery::new("ephemeral"), later)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn min_importance_filters_candidates() {
        let mut store = MemoryStore::new();
        store
            .write(
                WriteInput::new(
                    "/projects/demo/low",
                    "Low note",
                    "A sufficiently long one-line summary.",
                    "body",
                    vec!["demo".to_string(), "x".to_string()],
                    TtlTier::Architectural,
                )
                .with_importance(0.1),
                NOW,
            )
            .unwrap();
        store
            .write(
                WriteInput::new(
                    "/projects/demo/high",
                    "High note",
                    "A sufficiently long one-line summary.",
                    "body",
                    vec!["demo".to_string(), "x".to_string()],
                    TtlTier::Architectural,
                )
                .with_importance(0.9),
                NOW,
            )
            .unwrap();
        let engine = bm25_engine(&store);
        let mut query = SearchQuery::new("note");
        query.min_importance = Some(0.5);
        let hits = engine.search(&store, &query, NOW).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, "/projects/demo/high");
    }

    #[test]
    fn lexical_only_weights_are_redistributed() {
        let store = populated_store();
        let engine = bm25_engine(&store);
        let hits = engine
            .search(&store, &SearchQuery::new("jwt"), NOW)
            .unwrap();
        let hit = &hits[0];
        assert_eq!(hit.score.semantic, None);
        let expected = 0.75 * hit.score.lexical + 0.25 * hit.score.importance;
        assert!((hit.score.total - expected).abs() < 1e-6);
    }

    #[test]
    fn semantic_ranking_and_weights() {
        let store = populated_store();
        let mock = MockEmbedder::new(64);
        let mut vectors = Vec::new();
        for node in store.iter_nodes() {
            let text = format!("{}\n{}\n{}", node.title, node.summary, node.body);
            vectors.push((node.id, quantize(&mock.embed(&text).unwrap())));
        }
        let mut engine = SearchEngine::new(Some(Box::new(MockEmbedder::new(64))));
        engine.rebuild(&store, vectors);

        let hits = engine
            .search(&store, &SearchQuery::new("postgres migration"), NOW)
            .unwrap();
        assert_eq!(hits[0].path, "/projects/service-b/db/postgres");

        let hit = &hits[0];
        let semantic = hit.score.semantic.expect("semantic score present");
        let expected = 0.45 * semantic + 0.35 * hit.score.lexical + 0.20 * hit.score.importance;
        assert!((hit.score.total - expected).abs() < 1e-6);
    }

    #[test]
    fn text_query_with_no_matches_returns_nothing() {
        let store = populated_store();
        let engine = bm25_engine(&store);
        let hits = engine
            .search(&store, &SearchQuery::new("zzzz-nonexistent"), NOW)
            .unwrap();
        assert!(hits.is_empty());
        assert!(
            !engine
                .search(&store, &SearchQuery::default(), NOW)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn empty_store_returns_no_hits() {
        let store = MemoryStore::new();
        let engine = SearchEngine::new(None);
        assert!(
            engine
                .search(&store, &SearchQuery::new("anything"), NOW)
                .unwrap()
                .is_empty()
        );
        assert!(
            engine
                .search(&store, &SearchQuery::default(), NOW)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn no_query_ranks_by_importance() {
        let store = populated_store();
        let engine = bm25_engine(&store);
        let hits = engine.search(&store, &SearchQuery::default(), NOW).unwrap();
        assert!(
            hits.windows(2)
                .all(|pair| pair[0].score.total >= pair[1].score.total)
        );
    }

    #[test]
    fn limit_is_clamped_and_headers_only() {
        let store = populated_store();
        let engine = bm25_engine(&store);

        let query = SearchQuery {
            limit: Some(0),
            ..SearchQuery::default()
        };
        assert_eq!(engine.search(&store, &query, NOW).unwrap().len(), 1);

        let query = SearchQuery {
            limit: Some(100),
            ..SearchQuery::default()
        };
        assert_eq!(engine.search(&store, &query, NOW).unwrap().len(), 3);

        let hit = engine
            .search(&store, &SearchQuery::default(), NOW)
            .unwrap()
            .remove(0);
        let json = serde_json::to_value(&hit).unwrap();
        assert!(json.get("body").is_none());
        for field in [
            "node_id",
            "path",
            "title",
            "summary",
            "tags",
            "ttl_tier",
            "effective_importance",
            "created_at",
            "updated_at",
            "last_accessed_at",
            "access_count",
            "superseded_by",
            "edge_count",
            "score",
        ] {
            assert!(json.get(field).is_some(), "missing header field {field}");
        }
    }

    #[test]
    fn effective_importance_decay_changes_ranking() {
        let mut store = MemoryStore::new();
        let fresh_id = write(
            &mut store,
            "/projects/demo/fresh",
            "Same title",
            "same body",
            &["demo", "x"],
        );
        let stale_id = write(
            &mut store,
            "/projects/demo/stale",
            "Same title",
            "same body",
            &["demo", "y"],
        );
        // Touch one node 100 days later: it decays less by evaluation time.
        let path = "/projects/demo/fresh".to_string();
        store.read(
            std::slice::from_ref(&path),
            NOW + 100 * crate::model::SECS_PER_DAY,
        );
        let now = NOW + 101 * crate::model::SECS_PER_DAY;
        let fresh = store
            .node_by_id(fresh_id)
            .unwrap()
            .effective_importance(now);
        let stale = store
            .node_by_id(stale_id)
            .unwrap()
            .effective_importance(now);
        assert!(fresh > stale);

        let hits = bm25_engine(&store)
            .search(&store, &SearchQuery::new("same"), now)
            .unwrap();
        assert_eq!(hits[0].path, "/projects/demo/fresh");
    }
}
