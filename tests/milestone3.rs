//! Milestone 3 acceptance tests: search plus embedding persistence.

use mementofs::contract::WriteInput;
use mementofs::index::search::SearchQuery;
use mementofs::index::vector::{EmbedError, Embedder, MockEmbedder};
use mementofs::model::TtlTier;
use mementofs::storage::{PersistentStore, StorageConfig, SyncPolicy};

fn config(dir: &tempfile::TempDir) -> StorageConfig {
    let mut config = StorageConfig::new(dir.path());
    config.sync_policy = SyncPolicy::Never;
    config.snapshot_record_threshold = u64::MAX;
    config.snapshot_bytes_threshold = u64::MAX;
    config
}

fn input(path: &str, title: &str, body: &str, tags: &[&str]) -> WriteInput {
    WriteInput::new(
        path,
        title,
        "A dense one-line summary for the header index.",
        body,
        tags.iter().map(|tag| tag.to_string()).collect(),
        TtlTier::Architectural,
    )
}

fn embedder() -> Box<dyn Embedder> {
    Box::new(MockEmbedder::new(64))
}

#[derive(Debug)]
struct FailingEmbedder;

impl Embedder for FailingEmbedder {
    fn dimensions(&self) -> usize {
        8
    }

    fn embed(&self, _text: &str) -> Result<Vec<f32>, EmbedError> {
        Err(EmbedError::Backend("embedding service offline".to_string()))
    }
}

#[test]
fn embeddings_survive_a_snapshot_reload() {
    let dir = tempfile::tempdir().unwrap();
    let (mut store, _) = PersistentStore::open_with_embedder(config(&dir), embedder()).unwrap();
    store
        .write(
            input(
                "/projects/demo/db/postgres",
                "Postgres pool",
                "Connection pool sizing and migration notes.",
                &["demo", "db"],
            ),
            1_000,
        )
        .unwrap();
    store
        .write(
            input(
                "/projects/demo/auth/jwt",
                "JWT contract",
                "RS256 validation and key rotation.",
                &["demo", "auth"],
            ),
            1_001,
        )
        .unwrap();
    let saved = store.vector_state();
    assert_eq!(saved.len(), 2);
    store.close(2_000).unwrap();

    let (store, report) = PersistentStore::open_with_embedder(config(&dir), embedder()).unwrap();
    assert!(report.snapshot_loaded);
    assert_eq!(store.vector_state(), saved);

    let hits = store
        .search(&SearchQuery::new("postgres migration"), 2_100)
        .unwrap();
    assert_eq!(hits[0].path, "/projects/demo/db/postgres");
}

#[test]
fn embeddings_survive_a_wal_only_reload() {
    let dir = tempfile::tempdir().unwrap();
    let (mut store, _) = PersistentStore::open_with_embedder(config(&dir), embedder()).unwrap();
    store
        .write(
            input(
                "/projects/demo/a",
                "Alpha note",
                "alpha body",
                &["demo", "x"],
            ),
            1_000,
        )
        .unwrap();
    store
        .write(
            input("/projects/demo/b", "Beta note", "beta body", &["demo", "y"]),
            1_001,
        )
        .unwrap();
    let saved = store.vector_state();
    drop(store); // no snapshot: vectors must come from the WAL

    let (store, report) = PersistentStore::open_with_embedder(config(&dir), embedder()).unwrap();
    assert!(!report.snapshot_loaded);
    assert_eq!(store.vector_state(), saved);
}

#[test]
fn rewriting_without_an_embedder_clears_the_stale_vector() {
    let dir = tempfile::tempdir().unwrap();
    let (mut store, _) = PersistentStore::open_with_embedder(config(&dir), embedder()).unwrap();
    store
        .write(
            input(
                "/projects/demo/a",
                "Alpha note",
                "alpha body",
                &["demo", "x"],
            ),
            1_000,
        )
        .unwrap();
    drop(store);

    let (mut store, _) = PersistentStore::open(config(&dir)).unwrap();
    store
        .write(
            input(
                "/projects/demo/a",
                "Alpha rewritten",
                "new body",
                &["demo", "x"],
            ),
            1_001,
        )
        .unwrap();
    assert!(store.vector_state().is_empty());
    store.close(2_000).unwrap();

    let (store, _) = PersistentStore::open_with_embedder(config(&dir), embedder()).unwrap();
    assert!(store.vector_state().is_empty());
}

#[test]
fn deleting_a_node_removes_its_vector() {
    let dir = tempfile::tempdir().unwrap();
    let (mut store, _) = PersistentStore::open_with_embedder(config(&dir), embedder()).unwrap();
    store
        .write(
            input(
                "/projects/demo/a",
                "Alpha note",
                "alpha body",
                &["demo", "x"],
            ),
            1_000,
        )
        .unwrap();
    store
        .write(
            input("/projects/demo/b", "Beta note", "beta body", &["demo", "y"]),
            1_001,
        )
        .unwrap();
    assert_eq!(store.vector_state().len(), 2);

    store.forget("/projects/demo/b", 1_002).unwrap();
    assert_eq!(store.vector_state().len(), 1);
    store.close(2_000).unwrap();

    let (store, _) = PersistentStore::open_with_embedder(config(&dir), embedder()).unwrap();
    assert_eq!(store.vector_state().len(), 1);
}

#[test]
fn embedding_failure_does_not_mutate_the_store() {
    let dir = tempfile::tempdir().unwrap();
    let (mut store, _) =
        PersistentStore::open_with_embedder(config(&dir), Box::new(FailingEmbedder)).unwrap();

    let error = store
        .write(
            input(
                "/projects/demo/a",
                "Alpha note",
                "alpha body",
                &["demo", "x"],
            ),
            1_000,
        )
        .unwrap_err();
    assert!(matches!(
        error,
        mementofs::storage::PersistentError::Embed(_)
    ));
    assert!(store.store().is_empty());
    assert!(store.vector_state().is_empty());
    assert_eq!(
        std::fs::metadata(dir.path().join("wal.log")).unwrap().len(),
        10
    );
}

#[test]
fn search_hits_are_header_only_after_reload() {
    let dir = tempfile::tempdir().unwrap();
    let (mut store, _) = PersistentStore::open_with_embedder(config(&dir), embedder()).unwrap();
    store
        .write(
            input(
                "/projects/demo/auth/jwt",
                "JWT contract",
                "RS256 validation and key rotation.",
                &["demo", "auth"],
            ),
            1_000,
        )
        .unwrap();
    store.close(2_000).unwrap();

    let (store, _) = PersistentStore::open_with_embedder(config(&dir), embedder()).unwrap();
    let hits = store.search(&SearchQuery::new("jwt"), 2_100).unwrap();
    assert_eq!(hits.len(), 1);
    let json = serde_json::to_value(&hits[0]).unwrap();
    assert!(json.get("body").is_none());
    assert_eq!(json["path"], "/projects/demo/auth/jwt");
}
