//! Soak harness: mixed operations, periodic snapshots and reopen checks.
//!
//! ```sh
//! MEMENTOFS_SOAK_SECONDS=600 cargo test --release --test soak -- --ignored --nocapture
//! ```

use std::collections::HashSet;
use std::time::{Duration, Instant};

use mementofs::contract::WriteInput;
use mementofs::index::search::SearchQuery;
use mementofs::model::TtlTier;
use mementofs::storage::{PersistentStore, StorageConfig, SyncPolicy};

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 33
    }
}

fn note(path: &str) -> WriteInput {
    WriteInput::new(
        path,
        "Soak note",
        "A sufficiently long soak summary for the harness.",
        format!("Body for {path}: token cache migration notes."),
        vec!["soak".to_string(), format!("bucket-{}", path.len() % 7)],
        TtlTier::Sprint,
    )
}

#[test]
#[ignore = "soak harness; set MEMENTOFS_SOAK_SECONDS (default 600)"]
fn soak() {
    let seconds: u64 = std::env::var("MEMENTOFS_SOAK_SECONDS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(600);

    let dir = tempfile::tempdir().unwrap();
    let mut config = StorageConfig::new(dir.path());
    config.sync_policy = SyncPolicy::Never;
    config.snapshot_record_threshold = 200;

    let (mut store, _) = PersistentStore::open(config.clone()).unwrap();
    let mut rng = Rng(0x5eed);
    let mut model: HashSet<String> = HashSet::new();
    let mut counter = 0usize;
    let mut operations = 0u64;
    let deadline = Instant::now() + Duration::from_secs(seconds);

    while Instant::now() < deadline {
        match rng.next() % 10 {
            0..=3 => {
                let path = format!("/projects/soak/node-{counter}");
                counter += 1;
                store.write(note(&path), mementofs::unix_now()).unwrap();
                model.insert(path);
            }
            4 => {
                if let Some(path) = model.iter().next().cloned() {
                    store.write(note(&path), mementofs::unix_now()).unwrap();
                }
            }
            5 => {
                let paths: Vec<String> = model.iter().take(3).cloned().collect();
                if !paths.is_empty() {
                    store.read(&paths, mementofs::unix_now()).unwrap();
                }
            }
            6 => {
                if let Some(path) = model.iter().next().cloned() {
                    store.forget(&path, mementofs::unix_now()).unwrap();
                    model.remove(&path);
                }
            }
            7 => {
                let _ = store.search(&SearchQuery::new("token"), mementofs::unix_now());
            }
            8 => {
                store.snapshot(mementofs::unix_now()).unwrap();
            }
            _ => {
                store.snapshot(mementofs::unix_now()).unwrap();
                drop(store);
                store = PersistentStore::open(config.clone()).unwrap().0;
                assert_eq!(store.store().len(), model.len(), "reopen lost nodes");
                assert!(
                    store.store().integrity_issues().is_empty(),
                    "reopen found integrity issues"
                );
            }
        }
        operations += 1;
    }

    store.snapshot(mementofs::unix_now()).unwrap();
    assert_eq!(store.store().len(), model.len());
    assert!(store.store().integrity_issues().is_empty());
    println!(
        "soak: {operations} operations, {} nodes, {seconds}s",
        model.len()
    );
}
