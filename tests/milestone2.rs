//! Milestone 2 acceptance tests: WAL durability, recovery and compaction.

use mementofs::contract::WriteInput;
use mementofs::model::{EdgeRelation, TtlTier};
use mementofs::storage::{PersistentStore, StorageConfig, SyncPolicy};
use mementofs::store::ReadOutcome;

fn make_config(dir: &tempfile::TempDir) -> StorageConfig {
    let mut test_config = StorageConfig::new(dir.path());
    test_config.sync_policy = SyncPolicy::Never;
    test_config
}

fn input(path: &str, tags: &[&str]) -> WriteInput {
    WriteInput::new(
        path,
        "A demo memory",
        "A dense one-line summary for the header index.",
        "Body text.",
        tags.iter().map(|tag| tag.to_string()).collect(),
        TtlTier::Sprint,
    )
}

fn wal_len(dir: &tempfile::TempDir) -> u64 {
    std::fs::metadata(dir.path().join("wal.log")).unwrap().len()
}

#[test]
fn ten_thousand_writes_survive_a_cold_reload() {
    let dir = tempfile::tempdir().unwrap();
    let mut test_config = make_config(&dir);
    test_config.snapshot_record_threshold = u64::MAX;
    test_config.snapshot_bytes_threshold = u64::MAX;

    let (mut store, report) = PersistentStore::open(test_config).unwrap();
    assert!(!report.snapshot_loaded);
    assert_eq!(report.records_replayed, 0);

    for i in 0..10_000 {
        let path = format!("/projects/load/node-{i}");
        store
            .write(input(&path, &["load", "bulk"]), 1_000 + i)
            .unwrap();
    }
    assert_eq!(store.store().len(), 10_000);
    store.close(20_000).unwrap();

    let (store, report) = PersistentStore::open(make_config(&dir)).unwrap();
    assert!(report.snapshot_loaded);
    assert_eq!(report.bytes_truncated, 0);
    assert_eq!(store.store().len(), 10_000);
    assert!(store.store().node("/projects/load/node-9999").is_some());
    assert_eq!(store.store().tag_bitmap("load").unwrap().len(), 10_000);
}

#[test]
fn truncated_wal_tail_is_recovered_and_truncated() {
    let dir = tempfile::tempdir().unwrap();
    let mut test_config = make_config(&dir);
    test_config.snapshot_record_threshold = u64::MAX;
    test_config.snapshot_bytes_threshold = u64::MAX;

    let (mut store, _) = PersistentStore::open(test_config.clone()).unwrap();
    for i in 0..5 {
        store
            .write(
                input(&format!("/projects/demo/n{i}"), &["demo", "tail"]),
                1_000 + i,
            )
            .unwrap();
    }
    drop(store); // no snapshot: the WAL is the only copy

    let wal = dir.path().join("wal.log");
    let original_len = std::fs::metadata(&wal).unwrap().len();
    let file = std::fs::OpenOptions::new().write(true).open(&wal).unwrap();
    file.set_len(original_len - 5).unwrap();
    drop(file);

    let (store, report) = PersistentStore::open(test_config).unwrap();
    assert_eq!(store.store().len(), 4);
    assert!(report.bytes_truncated >= 5);
    assert_eq!(
        report.wal_bytes + report.bytes_truncated,
        original_len - 5,
        "recovery must account for every byte of the WAL"
    );
    assert!(std::fs::metadata(&wal).unwrap().len() < original_len);
}

#[test]
fn graph_features_survive_a_reload() {
    let dir = tempfile::tempdir().unwrap();
    let mut test_config = make_config(&dir);
    test_config.snapshot_record_threshold = u64::MAX;
    test_config.snapshot_bytes_threshold = u64::MAX;

    let (mut store, _) = PersistentStore::open(test_config).unwrap();
    store
        .write(input("/projects/demo/a", &["demo", "auth"]), 1_000)
        .unwrap();
    store
        .write(
            input("/projects/demo/b", &["demo", "auth"])
                .with_link("/projects/demo/a", EdgeRelation::DependsOn),
            1_001,
        )
        .unwrap();
    store
        .link(
            "/projects/demo/a",
            "/projects/demo/b",
            EdgeRelation::Calls,
            false,
            1_002,
        )
        .unwrap();
    store
        .write(
            input("/projects/demo/c", &["demo", "design"]).with_supersedes("/projects/demo/b"),
            1_003,
        )
        .unwrap();
    // Revive b: clears its superseded pointer and the stale supersedes edge.
    store
        .write(input("/projects/demo/b", &["demo", "auth"]), 1_004)
        .unwrap();
    store.close(2_000).unwrap();

    let (mut store, _) = PersistentStore::open(make_config(&dir)).unwrap();
    assert!(
        store
            .store()
            .node("/projects/demo/b")
            .unwrap()
            .superseded_by
            .is_none()
    );
    assert!(store.store().node("/projects/demo/c").is_some());

    let path = "/projects/demo/a".to_string();
    let outcomes = store.read(std::slice::from_ref(&path), 2_100).unwrap();
    let ReadOutcome::Found { rendered, .. } = &outcomes[0] else {
        panic!("expected a found node");
    };
    assert!(rendered.contains("- OUT [calls] -> `/projects/demo/b`"));
    assert!(rendered.contains("- IN  [depends_on] <- `/projects/demo/b`"));
}

#[test]
fn compaction_writes_a_snapshot_and_empties_the_wal() {
    let dir = tempfile::tempdir().unwrap();
    let mut test_config = make_config(&dir);
    test_config.snapshot_record_threshold = 3;
    test_config.snapshot_bytes_threshold = u64::MAX;

    let (mut store, _) = PersistentStore::open(test_config).unwrap();
    for i in 0..4 {
        store
            .write(
                input(&format!("/projects/demo/n{i}"), &["demo", "compact"]),
                1_000 + i,
            )
            .unwrap();
    }

    assert!(dir.path().join("snapshot.bin").exists());
    // Header only: all records were folded into the snapshot.
    assert_eq!(wal_len(&dir), 10);

    let (store, report) = PersistentStore::open(make_config(&dir)).unwrap();
    assert!(report.snapshot_loaded);
    assert_eq!(report.records_replayed, 0);
    assert_eq!(store.store().len(), 4);
}

#[test]
fn touch_batches_survive_a_reload() {
    let dir = tempfile::tempdir().unwrap();
    let mut test_config = make_config(&dir);
    test_config.snapshot_record_threshold = u64::MAX;
    test_config.snapshot_bytes_threshold = u64::MAX;

    let (mut store, _) = PersistentStore::open(test_config).unwrap();
    store
        .write(input("/projects/demo/a", &["demo", "touch"]), 1_000)
        .unwrap();
    let path = "/projects/demo/a".to_string();
    store.read(std::slice::from_ref(&path), 2_000).unwrap();
    store.read(std::slice::from_ref(&path), 3_000).unwrap();

    let expected = store.store().node(&path).unwrap().clone();
    assert_eq!(expected.access_count, 2);
    store.flush_touches().unwrap();
    drop(store);

    let (store, _) = PersistentStore::open(make_config(&dir)).unwrap();
    let restored = store.store().node(&path).unwrap();
    assert_eq!(restored.access_count, 2);
    assert_eq!(restored.last_accessed_at, 3_000);
    assert_eq!(restored.expires_at, expected.expires_at);
}

#[test]
fn deletions_survive_a_reload() {
    let dir = tempfile::tempdir().unwrap();
    let mut test_config = make_config(&dir);
    test_config.snapshot_record_threshold = u64::MAX;
    test_config.snapshot_bytes_threshold = u64::MAX;

    let (mut store, _) = PersistentStore::open(test_config).unwrap();
    store
        .write(input("/projects/demo/a", &["demo", "keep"]), 1_000)
        .unwrap();
    store
        .write(input("/projects/demo/b", &["demo", "drop"]), 1_001)
        .unwrap();
    store
        .link(
            "/projects/demo/a",
            "/projects/demo/b",
            EdgeRelation::Calls,
            false,
            1_002,
        )
        .unwrap();
    store.forget("/projects/demo/b", 1_003).unwrap();
    store.close(2_000).unwrap();

    let (mut store, _) = PersistentStore::open(make_config(&dir)).unwrap();
    assert_eq!(store.store().len(), 1);
    assert!(store.store().node("/projects/demo/b").is_none());
    let path = "/projects/demo/a".to_string();
    let outcomes = store.read(std::slice::from_ref(&path), 2_100).unwrap();
    let ReadOutcome::Found { rendered, .. } = &outcomes[0] else {
        panic!("expected a found node");
    };
    assert!(!rendered.contains("/projects/demo/b"));
}

#[test]
fn clean_close_leaves_a_snapshot_and_header_only_wal() {
    let dir = tempfile::tempdir().unwrap();
    let test_config = make_config(&dir);
    let (mut store, _) = PersistentStore::open(test_config.clone()).unwrap();
    store
        .write(input("/projects/demo/a", &["demo", "clean"]), 1_000)
        .unwrap();
    store.close(2_000).unwrap();

    assert!(dir.path().join("snapshot.bin").exists());
    assert_eq!(wal_len(&dir), 10);

    let (_store, report) = PersistentStore::open(test_config).unwrap();
    assert!(report.snapshot_loaded);
    assert_eq!(report.wal_bytes, 10);
}
