//! In-process benchmarks for the memory store, search and persistence.
//!
//! These measure and report; they never assert the specification's targets.
//! Run with `cargo bench` (or a single group with `cargo bench -- store`).

use std::hint::black_box;

use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};

use mementofs::contract::WriteInput;
use mementofs::index::registry::overview;
use mementofs::index::search::{SearchEngine, SearchQuery};
use mementofs::index::vector::{Embedder, MockEmbedder, quantize};
use mementofs::model::TtlTier;
use mementofs::storage::{PersistentStore, StorageConfig, SyncPolicy};
use mementofs::store::MemoryStore;

const NOW: i64 = 1_700_000_000;

fn write_input(i: usize) -> WriteInput {
    WriteInput::new(
        format!("/projects/bench/topic-{}/node-{i}", i % 20),
        format!("Auth contract {i}"),
        "RS256 token validation and key rotation contract.",
        format!("Service B validates RS256 bearer tokens against the JWKS endpoint. Note {i}."),
        vec!["bench".to_string(), "auth".to_string()],
        TtlTier::Architectural,
    )
}

fn populated(count: usize) -> MemoryStore {
    let mut store = MemoryStore::new();
    for i in 0..count {
        store.write(write_input(i), NOW).unwrap();
    }
    store
}

fn store_benches(c: &mut Criterion) {
    let mut group = c.benchmark_group("store");

    group.bench_function("write_new_node", |b| {
        let mut store = MemoryStore::new();
        let mut i = 0;
        b.iter(|| {
            store.write(write_input(i), NOW).unwrap();
            i += 1;
        });
    });

    group.bench_function("upsert_existing_node", |b| {
        let mut store = populated(1_000);
        let mut i = 0;
        b.iter(|| {
            store.write(write_input(i % 1_000), NOW + i as i64).unwrap();
            i += 1;
        });
    });

    let mut store = populated(1_000);
    let paths: Vec<String> = store
        .paths()
        .take(5)
        .map(|(path, _)| path.to_string())
        .collect();
    group.bench_function("read_5_nodes_with_scent", |b| {
        b.iter(|| black_box(store.read(&paths, NOW)));
    });

    for size in [1_000, 5_000] {
        let store = populated(size);
        group.bench_with_input(BenchmarkId::new("overview", size), &store, |b, store| {
            b.iter(|| black_box(overview(store, None, 30, NOW)))
        });
    }

    group.finish();
}

fn search_benches(c: &mut Criterion) {
    let mut group = c.benchmark_group("search");
    let query = SearchQuery::new("jwt token validation");

    for size in [1_000, 5_000] {
        let store = populated(size);
        let mut engine = SearchEngine::new(None);
        engine.rebuild(&store, Vec::new());
        group.bench_with_input(
            BenchmarkId::new("bm25", size),
            &(store, engine),
            |b, (store, engine)| {
                b.iter(|| black_box(engine.search(store, &query, NOW).unwrap()));
            },
        );
    }

    let store = populated(1_000);
    let mock = MockEmbedder::new(64);
    let vectors = store
        .iter_nodes()
        .map(|node| {
            let text = format!("{} {} {}", node.title, node.summary, node.body);
            (node.id, quantize(&mock.embed(&text).unwrap()))
        })
        .collect();
    let mut engine = SearchEngine::new(Some(Box::new(MockEmbedder::new(64))));
    engine.rebuild(&store, vectors);
    group.bench_function("hybrid_1000", |b| {
        b.iter(|| black_box(engine.search(&store, &query, NOW).unwrap()));
    });

    group.finish();
}

fn persistence_benches(c: &mut Criterion) {
    let mut group = c.benchmark_group("persistence");

    group.bench_function("wal_append", |b| {
        let dir = tempfile::tempdir().unwrap();
        let mut config = StorageConfig::new(dir.path());
        config.sync_policy = SyncPolicy::Never;
        config.snapshot_bytes_threshold = u64::MAX;
        config.snapshot_record_threshold = u64::MAX;
        let (mut store, _) = PersistentStore::open(config).unwrap();
        let mut i = 0;
        b.iter(|| {
            store.write(write_input(i), NOW).unwrap();
            i += 1;
        });
    });

    group.bench_function("reopen_and_replay_1000", |b| {
        let dir = tempfile::tempdir().unwrap();
        let mut config = StorageConfig::new(dir.path());
        config.sync_policy = SyncPolicy::Never;
        config.snapshot_bytes_threshold = u64::MAX;
        config.snapshot_record_threshold = u64::MAX;
        {
            let (mut store, _) = PersistentStore::open(config.clone()).unwrap();
            for i in 0..1_000 {
                store.write(write_input(i), NOW).unwrap();
            }
        }
        b.iter(|| {
            let (store, _) = PersistentStore::open(config.clone()).unwrap();
            black_box(store);
        });
    });

    group.bench_function("snapshot_1000", |b| {
        let dir = tempfile::tempdir().unwrap();
        let (mut store, _) = PersistentStore::open(StorageConfig::new(dir.path())).unwrap();
        for i in 0..1_000 {
            store.write(write_input(i), NOW).unwrap();
        }
        b.iter(|| {
            store.snapshot(NOW).unwrap();
        });
    });

    group.finish();
}

criterion_group!(benches, store_benches, search_benches, persistence_benches);
criterion_main!(benches);
