//! Lexical retrieval: tokenizer, field-weighted inverted index and BM25.
//!
//! Atomic notes are small (<= 1200 chars), so a lightweight in-memory index is
//! enough; there is no disk-backed search layer. BM25 parameters follow the
//! common defaults (`k1 = 1.2`, `b = 0.75`) and field boosts come from the
//! specification (title 3.0, tags 2.5, summary 2.0, body 1.0).

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use crate::model::{MemoryNode, NodeId};

const K1: f32 = 1.2;
const B: f32 = 0.75;
const MAX_TOKEN_CHARS: usize = 64;

/// Tokenize text: lowercase alphanumeric runs, capped at 64 characters.
///
/// Tokens that are already lowercase borrow from the input instead of
/// allocating a new string.
pub fn tokenize(text: &str) -> Vec<Cow<'_, str>> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|token| !token.is_empty())
        .filter(|token| token.chars().count() <= MAX_TOKEN_CHARS)
        .map(|token| {
            if token.chars().any(|c| c.is_uppercase()) {
                Cow::Owned(token.to_lowercase())
            } else {
                Cow::Borrowed(token)
            }
        })
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Field {
    Title,
    Tags,
    Summary,
    Body,
}

impl Field {
    const ALL: [Field; 4] = [Field::Title, Field::Tags, Field::Summary, Field::Body];

    fn index(self) -> usize {
        self as usize
    }

    fn boost(self) -> f32 {
        match self {
            Self::Title => 3.0,
            Self::Tags => 2.5,
            Self::Summary => 2.0,
            Self::Body => 1.0,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct DocStats {
    lens: [u32; 4],
    terms: HashSet<String>,
}

/// One shard of the inverted index. Documents are assigned by `id % shards`.
#[derive(Debug, Default)]
pub(crate) struct Bm25Shard {
    postings: HashMap<String, HashMap<NodeId, [u32; 4]>>,
}

/// One shard's parallel build output: postings, doc stats, field totals, count.
pub(crate) type ShardBuild = (Bm25Shard, Vec<(NodeId, DocStats)>, [u64; 4], u64);

/// Field-weighted inverted index with incremental maintenance.
///
/// The postings are sharded so a rebuild can run on all cores; IDF and field
/// averages are always computed from the global totals, so sharding does not
/// change scores.
#[derive(Debug)]
pub struct Bm25Index {
    shards: Vec<Bm25Shard>,
    /// Node id -> stats. A dense slot table keeps scoring lookups O(1).
    docs: Vec<Option<DocStats>>,
    total_len: [u64; 4],
    doc_count: u64,
}

impl Default for Bm25Index {
    fn default() -> Self {
        Self {
            shards: vec![Bm25Shard::default()],
            docs: Vec::new(),
            total_len: [0; 4],
            doc_count: 0,
        }
    }
}

impl Bm25Index {
    fn shard_index(&self, id: NodeId) -> usize {
        id as usize % self.shards.len()
    }

    fn document_frequency(&self, term: &str) -> usize {
        self.shards
            .iter()
            .map(|shard| shard.postings.get(term).map_or(0, |posting| posting.len()))
            .sum()
    }

    /// Assemble an index from parallel-built shards.
    pub(crate) fn from_shards(built: Vec<ShardBuild>, max_id: NodeId) -> Self {
        let mut docs = vec![None; max_id as usize + 1];
        let mut total_len = [0u64; 4];
        let mut doc_count = 0;
        let mut shards = Vec::with_capacity(built.len());
        for (shard, shard_docs, shard_len, shard_count) in built {
            for (id, doc) in shard_docs {
                docs[id as usize] = Some(doc);
            }
            for field in Field::ALL {
                total_len[field.index()] += shard_len[field.index()];
            }
            doc_count += shard_count;
            shards.push(shard);
        }
        if shards.is_empty() {
            shards.push(Bm25Shard::default());
        }
        Self {
            shards,
            docs,
            total_len,
            doc_count,
        }
    }

    /// Number of indexed documents.
    pub fn len(&self) -> u64 {
        self.doc_count
    }

    pub fn is_empty(&self) -> bool {
        self.doc_count == 0
    }

    /// Insert or replace a document.
    pub fn upsert(&mut self, node: &MemoryNode) {
        self.remove(node.id);
        self.add(node);
    }

    /// Remove a document, pruning empty postings.
    pub fn remove(&mut self, id: NodeId) {
        let doc = self.docs.get_mut(id as usize).and_then(Option::take);
        let Some(doc) = doc else {
            return;
        };
        for term in doc.terms {
            let index = self.shard_index(id);
            let shard = &mut self.shards[index];
            let mut empty = false;
            if let Some(posting) = shard.postings.get_mut(&term) {
                posting.remove(&id);
                empty = posting.is_empty();
            }
            if empty {
                shard.postings.remove(&term);
            }
        }
        for field in Field::ALL {
            self.total_len[field.index()] =
                self.total_len[field.index()].saturating_sub(doc.lens[field.index()] as u64);
        }
        self.doc_count = self.doc_count.saturating_sub(1);
    }

    /// Raw BM25 score of one document for already-tokenized query terms.
    pub fn score(&self, id: NodeId, query_terms: &[Cow<'_, str>]) -> f32 {
        let Some(doc) = self.docs.get(id as usize).and_then(Option::as_ref) else {
            return 0.0;
        };
        let avgs = self.averages();
        let shard = &self.shards[self.shard_index(id)];
        let n = self.doc_count as f32;
        let mut raw = 0.0;
        for term in query_terms {
            let df = self.document_frequency(term.as_ref());
            if df == 0 {
                continue;
            }
            let Some(tfs) = shard
                .postings
                .get(term.as_ref())
                .and_then(|posting| posting.get(&id))
            else {
                continue;
            };
            let weights = term_weights(idf(n, df as f32));
            raw += Self::score_document(doc, tfs, &weights, &avgs);
        }
        raw
    }

    /// Score every document containing at least one query term.
    ///
    /// `allowed` restricts scoring to a pre-filtered candidate set. Unlike
    /// [`Bm25Index::score`] this never visits documents with no term overlap,
    /// which is what keeps search proportional to posting-list size.
    pub fn score_candidates(
        &self,
        query_terms: &[Cow<'_, str>],
        allowed: Option<&HashSet<NodeId>>,
    ) -> Vec<(NodeId, f32)> {
        let avgs = self.averages();
        let mut scores = vec![0f32; self.docs.len()];
        let mut touched: Vec<NodeId> = Vec::new();
        let n = self.doc_count as f32;
        let mask: Option<Vec<bool>> = allowed.map(|allowed| {
            let mut mask = vec![false; self.docs.len()];
            for id in allowed {
                if let Some(slot) = mask.get_mut(*id as usize) {
                    *slot = true;
                }
            }
            mask
        });

        for term in query_terms {
            let df = self.document_frequency(term.as_ref());
            if df == 0 {
                continue;
            }
            let weights = term_weights(idf(n, df as f32));
            for shard in &self.shards {
                let Some(posting) = shard.postings.get(term.as_ref()) else {
                    continue;
                };
                for (id, tfs) in posting {
                    let index = *id as usize;
                    if mask
                        .as_ref()
                        .is_some_and(|mask| !mask.get(index).copied().unwrap_or(false))
                    {
                        continue;
                    }
                    let Some(Some(doc)) = self.docs.get(index) else {
                        continue;
                    };
                    if scores[index] == 0.0 {
                        touched.push(*id);
                    }
                    scores[index] += Self::score_document(doc, tfs, &weights, &avgs);
                }
            }
        }

        touched
            .into_iter()
            .map(|id| (id, scores[id as usize]))
            .filter(|(_, score)| *score > 0.0)
            .collect()
    }

    fn score_document(
        doc: &DocStats,
        tfs: &[u32; 4],
        term_weights: &[f32; 4],
        averages: &[f32; 4],
    ) -> f32 {
        let mut raw = 0.0;
        for field in Field::ALL {
            let tf = tfs[field.index()] as f32;
            if tf == 0.0 {
                continue;
            }
            let len = doc.lens[field.index()] as f32;
            let denominator =
                tf + K1 * (1.0 - B + B * len / averages[field.index()].max(f32::EPSILON));
            raw += term_weights[field.index()] * tf / denominator;
        }
        raw
    }

    /// Normalize a raw BM25 score into `[0, 1)`.
    pub fn normalize(raw: f32) -> f32 {
        if raw <= 0.0 { 0.0 } else { raw / (raw + 1.0) }
    }

    fn avg_len(&self, field: Field) -> f32 {
        if self.doc_count == 0 {
            0.0
        } else {
            self.total_len[field.index()] as f32 / self.doc_count as f32
        }
    }

    fn add(&mut self, node: &MemoryNode) {
        self.add_tokenized(node.id, tokenize_fields(node));
    }

    /// Insert a document whose fields are already tokenized (parallel rebuild).
    pub(crate) fn add_tokenized(&mut self, id: NodeId, fields: [Vec<Cow<'_, str>>; 4]) {
        let index = self.shard_index(id);
        let shard = &mut self.shards[index];
        let (doc, lens) = index_document(&mut shard.postings, id, fields);
        for field in Field::ALL {
            self.total_len[field.index()] += lens[field.index()];
        }
        self.doc_count += 1;
        if self.docs.len() <= id as usize {
            self.docs.resize(id as usize + 1, None);
        }
        self.docs[id as usize] = Some(doc);
    }

    fn averages(&self) -> [f32; 4] {
        let mut averages = [0f32; 4];
        for field in Field::ALL {
            averages[field.index()] = self.avg_len(field).max(f32::EPSILON);
        }
        averages
    }
}

/// Insert one document into a posting map.
fn index_document(
    postings: &mut HashMap<String, HashMap<NodeId, [u32; 4]>>,
    id: NodeId,
    fields: [Vec<Cow<'_, str>>; 4],
) -> (DocStats, [u64; 4]) {
    let mut doc = DocStats::default();
    let mut lens = [0u64; 4];
    for (field, tokens) in Field::ALL.into_iter().zip(fields) {
        doc.lens[field.index()] = tokens.len() as u32;
        lens[field.index()] = tokens.len() as u64;
        for token in tokens {
            if let Some(posting) = postings.get_mut(token.as_ref()) {
                posting.entry(id).or_default()[field.index()] += 1;
            } else {
                let mut frequencies = [0u32; 4];
                frequencies[field.index()] = 1;
                let mut posting = HashMap::new();
                posting.insert(id, frequencies);
                postings.insert(token.to_string(), posting);
            }
            if !doc.terms.contains(token.as_ref()) {
                doc.terms.insert(token.into_owned());
            }
        }
    }
    (doc, lens)
}

/// Build a sharded index from an owned node slice, honouring cancellation.
pub(crate) fn build_from_nodes(
    nodes: &[MemoryNode],
    cancel: &std::sync::atomic::AtomicBool,
) -> Option<Bm25Index> {
    use rayon::prelude::*;
    use std::sync::atomic::Ordering;

    let shard_count = rayon::current_num_threads().max(1);
    let mut buckets: Vec<Vec<&MemoryNode>> = vec![Vec::new(); shard_count];
    let mut max_id = 0;
    for node in nodes {
        buckets[node.id as usize % shard_count].push(node);
        max_id = max_id.max(node.id);
    }

    let built: Vec<Option<ShardBuild>> = buckets
        .into_par_iter()
        .map(|bucket| {
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            Some(build_shard(&bucket))
        })
        .collect();

    let mut shards = Vec::with_capacity(built.len());
    for build in built {
        shards.push(build?);
    }
    Some(Bm25Index::from_shards(shards, max_id))
}

/// Build one shard's postings and document stats (runs in a rayon task).
pub(crate) fn build_shard(nodes: &[&MemoryNode]) -> ShardBuild {
    let mut shard = Bm25Shard::default();
    let mut docs = Vec::with_capacity(nodes.len());
    let mut total_len = [0u64; 4];
    for node in nodes {
        let (doc, lens) = index_document(&mut shard.postings, node.id, tokenize_fields(node));
        for field in Field::ALL {
            total_len[field.index()] += lens[field.index()];
        }
        docs.push((node.id, doc));
    }
    (shard, docs, total_len, nodes.len() as u64)
}

/// Tokenize every BM25 field of a node.
pub(crate) fn tokenize_fields(node: &MemoryNode) -> [Vec<Cow<'_, str>>; 4] {
    let tags: Vec<Cow<'_, str>> = node.tags.iter().flat_map(|tag| tokenize(tag)).collect();
    [
        tokenize(&node.title),
        tags,
        tokenize(&node.summary),
        tokenize(&node.body),
    ]
}

fn term_weights(idf: f32) -> [f32; 4] {
    let mut weights = [0f32; 4];
    for field in Field::ALL {
        weights[field.index()] = idf * field.boost() * (K1 + 1.0);
    }
    weights
}

fn idf(n: f32, df: f32) -> f32 {
    (1.0 + (n - df + 0.5) / (df + 0.5)).ln()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::TtlTier;

    fn node(id: NodeId, title: &str, summary: &str, body: &str, tags: &[&str]) -> MemoryNode {
        MemoryNode {
            id,
            path: format!("/projects/demo/node-{id}"),
            title: title.to_string(),
            summary: summary.to_string(),
            body: body.to_string(),
            tags: tags.iter().map(|tag| tag.to_string()).collect(),
            ttl_tier: TtlTier::Sprint,
            base_importance: 0.5,
            created_at: 0,
            updated_at: 0,
            last_accessed_at: 0,
            access_count: 0,
            expires_at: None,
            superseded_by: None,
        }
    }

    #[test]
    fn tokenizer_lowercases_and_splits_on_punctuation() {
        assert_eq!(
            tokenize("JWT auth-service: RS256, 12h!"),
            vec!["jwt", "auth", "service", "rs256", "12h"]
        );
        assert_eq!(tokenize("..."), Vec::<String>::new());
        assert_eq!(tokenize("café_über"), vec!["café", "über"]);
        assert!(tokenize(&"x".repeat(65)).is_empty());
    }

    #[test]
    fn title_matches_outrank_body_matches() {
        let mut index = Bm25Index::default();
        index.upsert(&node(
            1,
            "jwt",
            "A summary about tokens.",
            "filler text",
            &["auth", "x"],
        ));
        index.upsert(&node(
            2,
            "filler",
            "A summary about tokens.",
            "jwt",
            &["auth", "y"],
        ));

        let query = tokenize("jwt");
        assert!(index.score(1, &query) > index.score(2, &query));
    }

    #[test]
    fn rarer_terms_have_higher_idf() {
        let mut index = Bm25Index::default();
        index.upsert(&node(1, "t", "s", "common rare", &["a", "b"]));
        index.upsert(&node(2, "t", "s", "common", &["a", "b"]));

        let rare = index.score(1, &tokenize("rare"));
        let common = index.score(1, &tokenize("common"));
        assert!(rare > common, "rare={rare} common={common}");
    }

    #[test]
    fn field_boosts_are_ordered_tags_title_summary_body() {
        let mut index = Bm25Index::default();
        for (id, title, summary, body, tags) in [
            (1, "jwt", "s", "b", &["a", "b"][..]),
            (2, "t", "jwt", "b", &["a", "b"][..]),
            (3, "t", "s", "jwt", &["a", "b"][..]),
            (4, "t", "s", "b", &["jwt", "b"][..]),
        ] {
            index.upsert(&node(id, title, summary, body, tags));
        }
        let query = tokenize("jwt");
        let title = index.score(1, &query);
        let summary = index.score(2, &query);
        let body = index.score(3, &query);
        let tags = index.score(4, &query);
        assert!(title > tags && tags > summary && summary > body);
    }

    #[test]
    fn multiple_query_terms_accumulate() {
        let mut index = Bm25Index::default();
        index.upsert(&node(1, "t", "s", "alpha beta", &["a", "b"]));
        let one = index.score(1, &tokenize("alpha"));
        let two = index.score(1, &tokenize("alpha beta"));
        assert!(two > one);
    }

    #[test]
    fn upsert_replaces_and_remove_cleans_up() {
        let mut index = Bm25Index::default();
        index.upsert(&node(1, "t", "s", "alpha", &["a", "b"]));
        assert!(index.score(1, &tokenize("alpha")) > 0.0);

        index.upsert(&node(1, "t", "s", "beta", &["a", "b"]));
        assert_eq!(index.score(1, &tokenize("alpha")), 0.0);
        assert!(index.score(1, &tokenize("beta")) > 0.0);
        assert_eq!(index.len(), 1);

        index.remove(1);
        assert!(index.is_empty());
        assert_eq!(index.score(1, &tokenize("beta")), 0.0);
    }

    #[test]
    fn candidate_scoring_matches_per_document_scoring() {
        let mut index = Bm25Index::default();
        index.upsert(&node(1, "jwt", "s", "token validation", &["a", "b"]));
        index.upsert(&node(2, "other", "s", "jwt notes", &["a", "b"]));
        let terms = tokenize("jwt validation");

        let scores = index.score_candidates(&terms, None);
        assert_eq!(scores.len(), 2);
        for (id, score) in &scores {
            assert!((index.score(*id, &terms) - score).abs() < 1e-6);
        }

        let allowed: HashSet<NodeId> = [1].into_iter().collect();
        let filtered = index.score_candidates(&terms, Some(&allowed));
        assert!(filtered.iter().all(|(id, _)| *id == 1));
    }

    #[test]
    fn sharded_scoring_matches_a_single_shard() {
        let nodes: Vec<MemoryNode> = (0..20)
            .map(|i| {
                node(
                    i,
                    &format!("title {i} jwt"),
                    "A summary about tokens.",
                    &format!("body {} token validation", i % 3),
                    &["auth", "x"],
                )
            })
            .collect();

        let mut single = Bm25Index::default();
        for node in &nodes {
            single.upsert(node);
        }

        let shard_count = 4usize;
        let mut buckets: Vec<Vec<&MemoryNode>> = vec![Vec::new(); shard_count];
        let mut max_id = 0;
        for node in &nodes {
            buckets[node.id as usize % shard_count].push(node);
            max_id = max_id.max(node.id);
        }
        let built: Vec<_> = buckets.iter().map(|bucket| build_shard(bucket)).collect();
        let sharded = Bm25Index::from_shards(built, max_id);
        assert_eq!(sharded.len(), single.len());

        for query in ["jwt", "token validation", "auth", "missing"] {
            let terms = tokenize(query);
            for node in &nodes {
                let a = single.score(node.id, &terms);
                let b = sharded.score(node.id, &terms);
                assert!((a - b).abs() < 1e-5, "{query} node {}: {a} vs {b}", node.id);
            }

            let mut a = single.score_candidates(&terms, None);
            a.sort_by_key(|(id, _)| *id);
            let mut b = sharded.score_candidates(&terms, None);
            b.sort_by_key(|(id, _)| *id);
            assert_eq!(a.len(), b.len());
            for ((id_a, score_a), (id_b, score_b)) in a.iter().zip(&b) {
                assert_eq!(id_a, id_b);
                assert!((score_a - score_b).abs() < 1e-4);
            }
        }
    }

    #[test]
    fn normalization_is_bounded_and_monotonic() {
        assert_eq!(Bm25Index::normalize(0.0), 0.0);
        assert_eq!(Bm25Index::normalize(-1.0), 0.0);
        let a = Bm25Index::normalize(1.0);
        let b = Bm25Index::normalize(5.0);
        assert!(a > 0.0 && a < 1.0);
        assert!(b > a && b < 1.0);
    }
}
