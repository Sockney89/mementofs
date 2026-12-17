//! Semantic retrieval: embedder abstraction, i8 scalar quantization and the
//! in-memory vector index.
//!
//! Vectors are L2-normalized before quantization, so the i8 dot product is a
//! good approximation of cosine similarity. Negative similarity is treated as
//! zero, keeping `S_sem` in `[0, 1]`.

use std::collections::HashMap;

use crate::index::bm25::tokenize;
use crate::model::NodeId;

/// Failure of an embedding backend.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EmbedError {
    #[error("embedding backend error: {0}")]
    Backend(String),
    #[error("embedding dimensions mismatch: expected {expected}, got {got}")]
    Dimensions { expected: usize, got: usize },
}

/// Pluggable text embedder.
pub trait Embedder: Send + Sync {
    /// Vector length produced by this embedder.
    fn dimensions(&self) -> usize;
    /// Embed one piece of text.
    fn embed(&self, text: &str) -> Result<Vec<f32>, EmbedError>;
}

/// Quantize an f32 vector to i8 after L2 normalization.
pub fn quantize(vector: &[f32]) -> Vec<i8> {
    let norm = vector.iter().map(|value| value * value).sum::<f32>().sqrt();
    if norm == 0.0 || !norm.is_finite() {
        return vec![0; vector.len()];
    }
    vector
        .iter()
        .map(|value| ((value / norm) * 127.0).round().clamp(-127.0, 127.0) as i8)
        .collect()
}

/// Cosine similarity of two quantized vectors, clamped to `[0, 1]`.
///
/// Mismatched or empty vectors score `0.0`.
pub fn cosine_i8(a: &[i8], b: &[i8]) -> f32 {
    if a.is_empty() || a.len() != b.len() {
        return 0.0;
    }
    let mut dot = 0i32;
    let mut norm_a = 0i32;
    let mut norm_b = 0i32;
    for (x, y) in a.iter().zip(b) {
        let x = i32::from(*x);
        let y = i32::from(*y);
        dot += x * y;
        norm_a += x * x;
        norm_b += y * y;
    }
    if norm_a == 0 || norm_b == 0 {
        return 0.0;
    }
    let cosine = dot as f32 / ((norm_a as f32).sqrt() * (norm_b as f32).sqrt());
    cosine.clamp(0.0, 1.0)
}

/// Quantized vectors keyed by node id.
#[derive(Debug, Clone, Default)]
pub struct VectorIndex {
    vectors: HashMap<NodeId, Vec<i8>>,
}

impl VectorIndex {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn upsert(&mut self, id: NodeId, vector: Vec<i8>) {
        self.vectors.insert(id, vector);
    }

    pub fn remove(&mut self, id: NodeId) -> Option<Vec<i8>> {
        self.vectors.remove(&id)
    }

    pub fn get(&self, id: NodeId) -> Option<&[i8]> {
        self.vectors.get(&id).map(Vec::as_slice)
    }

    /// Similarity of a stored vector to `query`, or `None` when absent.
    pub fn similarity(&self, id: NodeId, query: &[i8]) -> Option<f32> {
        self.get(id).map(|vector| cosine_i8(vector, query))
    }

    pub fn len(&self) -> usize {
        self.vectors.len()
    }

    pub fn is_empty(&self) -> bool {
        self.vectors.is_empty()
    }

    /// Deterministic serializable state, sorted by node id.
    pub fn to_state(&self) -> Vec<(NodeId, Vec<i8>)> {
        let mut state: Vec<(NodeId, Vec<i8>)> = self
            .vectors
            .iter()
            .map(|(id, vector)| (*id, vector.clone()))
            .collect();
        state.sort_by_key(|(id, _)| *id);
        state
    }

    pub fn from_state(state: Vec<(NodeId, Vec<i8>)>) -> Self {
        Self {
            vectors: state.into_iter().collect(),
        }
    }
}

/// Deterministic test embedder: bag of tokens hashed into `dims` buckets.
///
/// Shared tokens yield smaller angles, so it behaves like a (very small)
/// semantic model for ranking tests without a network or a model file.
#[derive(Debug, Clone)]
pub struct MockEmbedder {
    dims: usize,
}

impl MockEmbedder {
    pub fn new(dims: usize) -> Self {
        Self { dims: dims.max(1) }
    }
}

impl Embedder for MockEmbedder {
    fn dimensions(&self) -> usize {
        self.dims
    }

    fn embed(&self, text: &str) -> Result<Vec<f32>, EmbedError> {
        let mut vector = vec![0f32; self.dims];
        for token in tokenize(text) {
            let hash = fnv1a(token.as_bytes());
            let bucket = (hash as usize) % self.dims;
            let sign = if hash & 1 == 0 { 1.0 } else { -1.0 };
            vector[bucket] += sign;
        }
        Ok(vector)
    }
}

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Ollama embeddings over the local HTTP API (`/api/embeddings`).
#[cfg(feature = "ollama")]
#[derive(Debug, Clone)]
pub struct OllamaEmbedder {
    base_url: String,
    model: String,
    dimensions: usize,
}

#[cfg(feature = "ollama")]
impl OllamaEmbedder {
    pub fn new(base_url: impl Into<String>, model: impl Into<String>, dimensions: usize) -> Self {
        Self {
            base_url: base_url.into(),
            model: model.into(),
            dimensions,
        }
    }
}

#[cfg(feature = "ollama")]
impl Embedder for OllamaEmbedder {
    fn dimensions(&self) -> usize {
        self.dimensions
    }

    fn embed(&self, text: &str) -> Result<Vec<f32>, EmbedError> {
        #[derive(serde::Serialize)]
        struct Request<'a> {
            model: &'a str,
            prompt: &'a str,
        }
        #[derive(serde::Deserialize)]
        struct Response {
            embedding: Vec<f32>,
        }

        let url = format!("{}/api/embeddings", self.base_url.trim_end_matches('/'));
        let mut response = ureq::post(&url)
            .send_json(&Request {
                model: &self.model,
                prompt: text,
            })
            .map_err(|error| EmbedError::Backend(error.to_string()))?;
        let parsed: Response = response
            .body_mut()
            .read_json()
            .map_err(|error| EmbedError::Backend(error.to_string()))?;
        if parsed.embedding.len() != self.dimensions {
            return Err(EmbedError::Dimensions {
                expected: self.dimensions,
                got: parsed.embedding.len(),
            });
        }
        Ok(parsed.embedding)
    }
}

/// Local ONNX embeddings via fastembed.
///
/// The underlying model needs `&mut` for inference, so it lives behind a mutex.
#[cfg(feature = "local-embed")]
pub struct FastEmbedder {
    model: std::sync::Mutex<fastembed::TextEmbedding>,
    dimensions: usize,
    model_name: String,
}

/// Default local model (384 dimensions).
#[cfg(feature = "local-embed")]
pub const DEFAULT_LOCAL_MODEL: &str = "all-minilm-l6-v2";

#[cfg(feature = "local-embed")]
impl FastEmbedder {
    /// Load (and download on first use) a local ONNX model.
    pub fn new(
        model_name: &str,
        cache_dir: Option<std::path::PathBuf>,
    ) -> Result<Self, EmbedError> {
        let model = local_model(model_name)?;
        let dimensions = fastembed::TextEmbedding::get_model_info(&model)
            .map_err(|error| EmbedError::Backend(error.to_string()))?
            .dim;
        let mut options = fastembed::TextInitOptions::new(model);
        options.show_download_progress = false;
        if let Some(cache_dir) = cache_dir {
            options.cache_dir = cache_dir;
        }
        let embedding = fastembed::TextEmbedding::try_new(options)
            .map_err(|error| EmbedError::Backend(error.to_string()))?;
        Ok(Self {
            model: std::sync::Mutex::new(embedding),
            dimensions,
            model_name: model_name.to_string(),
        })
    }

    pub fn model_name(&self) -> &str {
        &self.model_name
    }
}

#[cfg(feature = "local-embed")]
impl Embedder for FastEmbedder {
    fn dimensions(&self) -> usize {
        self.dimensions
    }

    fn embed(&self, text: &str) -> Result<Vec<f32>, EmbedError> {
        let mut model = self.model.lock().map_err(|_| {
            EmbedError::Backend("local embedding model lock is poisoned".to_string())
        })?;
        let mut embeddings = model
            .embed([text], None)
            .map_err(|error| EmbedError::Backend(error.to_string()))?;
        let embedding = embeddings.pop().ok_or_else(|| {
            EmbedError::Backend("the local model returned no embedding".to_string())
        })?;
        if embedding.len() != self.dimensions {
            return Err(EmbedError::Dimensions {
                expected: self.dimensions,
                got: embedding.len(),
            });
        }
        Ok(embedding)
    }
}

#[cfg(feature = "local-embed")]
fn local_model(value: &str) -> Result<fastembed::EmbeddingModel, EmbedError> {
    match value {
        "all-minilm-l6-v2" | "AllMiniLML6V2" => Ok(fastembed::EmbeddingModel::AllMiniLML6V2),
        "bge-small-en-v15" | "BGESmallENV15" => Ok(fastembed::EmbeddingModel::BGESmallENV15),
        other => Err(EmbedError::Backend(format!(
            "unsupported local embedding model `{other}` (all-minilm-l6-v2, bge-small-en-v15)"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quantization_preserves_direction() {
        let a = quantize(&[0.1, 0.2, 0.3]);
        let b = quantize(&[0.1, 0.2, 0.3]);
        let c = quantize(&[-0.1, -0.2, -0.3]);
        assert!((cosine_i8(&a, &b) - 1.0).abs() < 1e-6);
        assert_eq!(cosine_i8(&a, &c), 0.0, "negative similarity clamps to zero");
    }

    #[test]
    fn cosine_handles_edge_cases() {
        assert_eq!(cosine_i8(&[], &[]), 0.0);
        assert_eq!(cosine_i8(&[1, 2], &[1, 2, 3]), 0.0);
        assert_eq!(cosine_i8(&[0, 0], &[1, 2]), 0.0);
        let orthogonal = cosine_i8(&[1, 0], &[0, 1]);
        assert_eq!(orthogonal, 0.0);
    }

    #[test]
    fn zero_vector_quantizes_to_zeros() {
        assert_eq!(quantize(&[0.0, 0.0]), vec![0, 0]);
        assert_eq!(quantize(&[]), Vec::<i8>::new());
    }

    #[test]
    fn vector_index_round_trips_state() {
        let mut index = VectorIndex::new();
        index.upsert(7, vec![1, 2, 3]);
        index.upsert(2, vec![4, 5, 6]);
        assert_eq!(index.len(), 2);
        assert!((index.similarity(7, &[1, 2, 3]).unwrap() - 1.0).abs() < 1e-6);
        assert_eq!(index.similarity(9, &[1, 2, 3]), None);

        let state = index.to_state();
        assert_eq!(state[0].0, 2);
        let restored = VectorIndex::from_state(state);
        assert_eq!(restored.get(7), Some(&[1, 2, 3][..]));

        assert_eq!(index.remove(7), Some(vec![1, 2, 3]));
        assert_eq!(index.len(), 1);
    }

    #[test]
    fn mock_embedder_is_deterministic_and_token_sensitive() {
        let embedder = MockEmbedder::new(64);
        let a = embedder.embed("jwt token validation").unwrap();
        let b = embedder.embed("jwt token validation").unwrap();
        let c = embedder.embed("database migration notes").unwrap();
        assert_eq!(a, b);

        let qa = quantize(&a);
        let qb = quantize(&b);
        let qc = quantize(&c);
        assert!((cosine_i8(&qa, &qb) - 1.0).abs() < 1e-6);
        assert!(cosine_i8(&qa, &qc) < cosine_i8(&qa, &qb));
        assert_eq!(embedder.dimensions(), 64);
    }

    #[cfg(feature = "local-embed")]
    #[test]
    fn local_model_names_are_validated() {
        assert!(local_model("all-minilm-l6-v2").is_ok());
        assert!(local_model("bge-small-en-v15").is_ok());
        assert!(local_model("nope").is_err());
    }
}
