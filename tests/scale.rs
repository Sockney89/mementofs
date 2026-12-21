//! Scale harness: memory, discovery, search, reads and persistence at size.
//!
//! Run (release profile, ignored test):
//!
//! ```sh
//! MEMENTOFS_SCALE_SIZES=10000,100000,1000000 \
//!   cargo test --release --test scale -- --ignored --nocapture
//! MEMENTOFS_SCALE_ADVERSARIAL=1 ... # adds the 100k worst-case corpus
//! MEMENTOFS_SCALE_PERSIST=1 ...     # persistence at every size (slow at 1M)
//! ```
//!
//! It prints one `SCALE {json}` line per corpus/size. Timings are medians.

use std::hint::black_box;
use std::time::Instant;

use mementofs::contract::WriteInput;
use mementofs::index::search::{SearchEngine, SearchQuery};
use mementofs::model::TtlTier;
use mementofs::storage::{PersistentStore, StorageConfig, SyncPolicy};
use mementofs::store::MemoryStore;
use serde_json::json;

const NOW: i64 = 1_700_000_000;
const VOCAB: [&str; 20] = [
    "auth",
    "token",
    "jwt",
    "rs256",
    "jwks",
    "postgres",
    "migration",
    "pool",
    "gateway",
    "routing",
    "cache",
    "redis",
    "session",
    "login",
    "billing",
    "invoice",
    "shipment",
    "supplier",
    "order",
    "stock",
];

struct Corpus {
    store: MemoryStore,
    paths: Vec<String>,
    project_prefix: String,
    topic_prefix: String,
    tag_query: Vec<String>,
}

fn make_body(i: usize, count: usize, adversarial: bool) -> String {
    let rare_stride = (count / 100).max(1);
    let mut body = String::new();
    if adversarial {
        body.push_str("jwt token validation ");
    }
    for k in 0..24 {
        if k > 0 {
            body.push(' ');
        }
        body.push_str(VOCAB[i.wrapping_mul(31).wrapping_add(k * 17) % VOCAB.len()]);
    }
    body.push_str(&format!(" note-{i}"));
    if i.is_multiple_of(rare_stride) {
        body.push_str(" raretoken");
    }
    body
}

fn input_for(i: usize, count: usize, adversarial: bool) -> WriteInput {
    let project = i % 200;
    let topic = (i / 200) % 50;
    let path = if adversarial {
        format!(
            "/projects/p-{project}/topic-{topic}/sub-{}/area-{}/module-{}/unit-{}/node-{i}",
            i % 7,
            i % 11,
            i % 13,
            i % 17
        )
    } else {
        format!("/projects/project-{project}/topic-{topic}/node-{i}")
    };

    let tags = if adversarial {
        vec![
            format!("project-{project}"),
            format!("topic-{topic}"),
            format!("sub-{}", i % 7),
            format!("area-{}", i % 11),
            format!("module-{}", i % 13),
            format!("unit-{}", i % 17),
            format!("tag-{}", i % 20),
            "scale".to_string(),
        ]
    } else {
        vec![
            format!("project-{project}"),
            format!("topic-{topic}"),
            format!("tag-{}", i % 20),
            "scale".to_string(),
        ]
    };

    let tier = match i % 4 {
        0 => TtlTier::Sprint,
        1 => TtlTier::Architectural,
        2 => TtlTier::Permanent,
        _ => TtlTier::Ephemeral,
    };

    WriteInput::new(
        &path,
        format!("Scale note {i}"),
        format!(
            "Scale summary {i} for project {project}: token validation, storage and retrieval notes."
        ),
        make_body(i, count, adversarial),
        tags,
        tier,
    )
}

fn build_corpus(count: usize, adversarial: bool) -> Corpus {
    let mut store = MemoryStore::new();
    let mut paths = Vec::with_capacity(count);
    let mut previous: Option<String> = None;

    for i in 0..count {
        let mut input = input_for(i, count, adversarial);
        // A little churn: every 50th node supersedes the previous one.
        if !adversarial
            && i % 50 == 49
            && let Some(previous) = &previous
        {
            input = input.with_supersedes(previous.clone());
        }
        let path = input.path.clone();
        store.write(input, NOW + i as i64).unwrap();
        previous = Some(path.clone());
        paths.push(path);
    }

    Corpus {
        store,
        paths,
        project_prefix: "/projects/project-0".to_string(),
        topic_prefix: "/projects/project-0/topic-0".to_string(),
        tag_query: vec!["project-0".to_string()],
    }
}

fn measure_us<T>(runs: usize, mut f: impl FnMut() -> T) -> f64 {
    let mut samples = Vec::with_capacity(runs);
    for _ in 0..runs {
        let start = Instant::now();
        let value = f();
        samples.push(start.elapsed().as_secs_f64() * 1e6);
        black_box(value);
    }
    samples.sort_by(|a, b| a.total_cmp(b));
    samples[samples.len() / 2]
}

fn run_size(count: usize, adversarial: bool, persist: bool) {
    let build_start = Instant::now();
    let mut corpus = build_corpus(count, adversarial);
    let build_ms = build_start.elapsed().as_secs_f64() * 1000.0;

    let tracked = corpus.store.approximate_memory_bytes();
    let rss = rss_bytes();

    let overview_root = measure_us(5, || corpus.store.overview(None, 30, NOW));
    let overview_project = measure_us(5, || {
        corpus.store.overview(Some(&corpus.project_prefix), 30, NOW)
    });
    let overview_topic = measure_us(5, || {
        corpus.store.overview(Some(&corpus.topic_prefix), 30, NOW)
    });

    // Graph viewer levels: aggregates plus folded edges. The root level is
    // the worst case (whole store), the project level is what an expansion
    // costs, and paging bounds leaf reads.
    let graph_root = measure_us(3, || corpus.store.graph_level(None, NOW));
    let graph_project = measure_us(3, || {
        corpus.store.graph_level(Some(&corpus.project_prefix), NOW)
    });
    let graph_topic = measure_us(3, || {
        corpus.store.graph_level(Some(&corpus.topic_prefix), NOW)
    });
    let graph_page = measure_us(5, || {
        corpus
            .store
            .nodes_page(&corpus.project_prefix, None, 100, NOW)
    });
    let page_cursor = corpus
        .store
        .nodes_page(&corpus.project_prefix, None, 100, NOW)
        .next_cursor;
    let graph_page_next = measure_us(5, || {
        corpus
            .store
            .nodes_page(&corpus.project_prefix, page_cursor.as_deref(), 100, NOW)
    });

    let mut engine = SearchEngine::new(None);
    engine.rebuild(&corpus.store, Vec::new());

    let search_rare = measure_us(3, || {
        engine
            .search(&corpus.store, &SearchQuery::new("raretoken"), NOW)
            .unwrap()
    });
    let search_common = measure_us(3, || {
        engine
            .search(&corpus.store, &SearchQuery::new("token"), NOW)
            .unwrap()
    });
    let search_multi = measure_us(3, || {
        engine
            .search(
                &corpus.store,
                &SearchQuery::new("jwt token validation"),
                NOW,
            )
            .unwrap()
    });
    let tag_query = SearchQuery {
        tags_all: corpus.tag_query.clone(),
        ..SearchQuery::default()
    };
    let search_tagged = measure_us(3, || engine.search(&corpus.store, &tag_query, NOW).unwrap());

    let read_paths: Vec<String> = corpus.paths.iter().take(5).cloned().collect();
    let read_one = {
        let path = read_paths[0].clone();
        measure_us(3, || corpus.store.read(std::slice::from_ref(&path), NOW))
    };
    let read_five = measure_us(3, || corpus.store.read(&read_paths, NOW));

    let mut extra = 0;
    let write_new = measure_us(5, || {
        extra += 1;
        corpus
            .store
            .write(
                input_for(count + extra, count, false),
                NOW + count as i64 + extra as i64,
            )
            .unwrap()
    });
    let upsert_path = corpus.paths[0].clone();
    let mut revision = 0;
    let write_upsert = measure_us(5, || {
        revision += 1;
        let mut input = input_for(0, count, false);
        input.path = upsert_path.clone();
        input.title = format!("Scale note upsert {revision}");
        corpus.store.write(input, NOW + revision).unwrap()
    });

    let mut record = json!({
        "corpus": if adversarial { "adversarial" } else { "realistic" },
        "nodes": count,
        "build_ms": build_ms,
        "tracked_bytes": tracked,
        "rss_bytes": rss,
        "bytes_per_node": tracked as f64 / count as f64,
        "overview_root_us": overview_root,
        "overview_project_us": overview_project,
        "overview_topic_us": overview_topic,
        "graph_root_ms": graph_root / 1000.0,
        "graph_project_ms": graph_project / 1000.0,
        "graph_topic_ms": graph_topic / 1000.0,
        "graph_page_us": graph_page,
        "graph_page_next_us": graph_page_next,
        "search_rare_ms": search_rare / 1000.0,
        "search_common_ms": search_common / 1000.0,
        "search_multi_ms": search_multi / 1000.0,
        "search_tagged_ms": search_tagged / 1000.0,
        "read_one_us": read_one,
        "read_five_us": read_five,
        "write_new_us": write_new,
        "write_upsert_us": write_upsert,
    });

    if persist {
        let dir = tempfile::tempdir().unwrap();
        let mut config = StorageConfig::new(dir.path());
        config.sync_policy = SyncPolicy::Never;
        config.snapshot_bytes_threshold = u64::MAX;
        config.snapshot_record_threshold = u64::MAX;
        let (mut durable, _) = PersistentStore::open(config.clone()).unwrap();

        let write_start = Instant::now();
        for i in 0..count {
            durable
                .write(input_for(i, count, adversarial), NOW + i as i64)
                .unwrap();
        }
        let durable_write_ms = write_start.elapsed().as_secs_f64() * 1000.0;
        let wal_bytes = durable.wal_bytes();

        let snapshot_start = Instant::now();
        durable.snapshot(NOW).unwrap();
        let snapshot_ms = snapshot_start.elapsed().as_secs_f64() * 1000.0;
        let snapshot_bytes = std::fs::metadata(dir.path().join("snapshot.bin"))
            .map(|meta| meta.len())
            .unwrap_or(0);
        drop(durable);

        let reopen_start = Instant::now();
        let (reopened, _) = PersistentStore::open(config.clone()).unwrap();
        let reopen_ms = reopen_start.elapsed().as_secs_f64() * 1000.0;
        let eager_search_start = Instant::now();
        let _ = reopened.search(&SearchQuery::new("token"), NOW).unwrap();
        let eager_search_ms = eager_search_start.elapsed().as_secs_f64() * 1000.0;
        drop(reopened);

        // Lazy-open path: measure open, then the warm-up build, then a search.
        let mut lazy_config = config;
        lazy_config.lazy_search = true;
        lazy_config.lazy_search_threshold = 0;
        let lazy_open_start = Instant::now();
        let (mut lazy, _) = PersistentStore::open(lazy_config).unwrap();
        let lazy_open_ms = lazy_open_start.elapsed().as_secs_f64() * 1000.0;
        let job = lazy.prepare_index_build().expect("lazy index job");
        let build_start = Instant::now();
        let built = job.build().expect("index built");
        let lazy_search_build_ms = build_start.elapsed().as_secs_f64() * 1000.0;
        lazy.finish_index_build(job, Some(built));
        let search_start = Instant::now();
        let warm_hits = lazy.search(&SearchQuery::new("token"), NOW).unwrap();
        let lazy_search_after_ms = search_start.elapsed().as_secs_f64() * 1000.0;
        drop(lazy);

        record["persistence"] = json!({
            "durable_write_ms": durable_write_ms,
            "wal_bytes": wal_bytes,
            "snapshot_ms": snapshot_ms,
            "snapshot_bytes": snapshot_bytes,
            "reopen_ms": reopen_ms,
            "eager_search_ms": eager_search_ms,
            "lazy_open_ms": lazy_open_ms,
            "lazy_search_build_ms": lazy_search_build_ms,
            "lazy_search_after_ms": lazy_search_after_ms,
            "lazy_hits": warm_hits.len(),
        });
    }

    println!("SCALE {record}");
}

#[cfg(windows)]
fn rss_bytes() -> Option<u64> {
    use windows_sys::Win32::System::ProcessStatus::{
        GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    let mut counters = PROCESS_MEMORY_COUNTERS {
        cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        ..PROCESS_MEMORY_COUNTERS::default()
    };
    let ok = unsafe { GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, counters.cb) };
    (ok != 0).then_some(counters.WorkingSetSize as u64)
}

#[cfg(unix)]
fn rss_bytes() -> Option<u64> {
    if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("VmRSS:")
                && let Some(kb) = rest
                    .split_whitespace()
                    .next()
                    .and_then(|value| value.parse::<u64>().ok())
            {
                return Some(kb * 1024);
            }
        }
    }
    let output = std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &std::process::id().to_string()])
        .output()
        .ok()?;
    String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse::<u64>()
        .ok()
        .map(|kb| kb * 1024)
}

#[cfg(not(any(windows, unix)))]
fn rss_bytes() -> Option<u64> {
    None
}

#[test]
#[ignore = "scale harness; see the module docs for the command"]
fn scale_report() {
    let sizes =
        std::env::var("MEMENTOFS_SCALE_SIZES").unwrap_or_else(|_| "10000,100000".to_string());
    let persist_all = std::env::var("MEMENTOFS_SCALE_PERSIST").ok().as_deref() == Some("1");
    let adversarial = std::env::var("MEMENTOFS_SCALE_ADVERSARIAL").ok().as_deref() == Some("1");

    println!(
        "SCALE-HEADER {}",
        json!({
            "version": env!("CARGO_PKG_VERSION"),
            "platform": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
            "sizes": sizes,
            "persist_all": persist_all,
            "adversarial": adversarial,
        })
    );

    for size in sizes
        .split(',')
        .filter_map(|value| value.trim().parse::<usize>().ok())
    {
        run_size(size, false, persist_all || size <= 100_000);
    }
    if adversarial {
        run_size(100_000, true, true);
    }
}
