//! Seed a data directory with a synthetic graph for UI load tests.
//!
//! ```sh
//! cargo run --release --example seed-scale -- --data-dir DIR --nodes 100000
//! ```
//!
//! The corpus mirrors `tests/scale.rs`: hierarchical project/topic paths,
//! varied tags and TTL tiers, and one typed link every 25th node so the
//! aggregate edge folding has real work to do.

use std::path::PathBuf;
use std::time::Instant;

use mementofs::contract::WriteInput;
use mementofs::model::{EdgeRelation, TtlTier};
use mementofs::storage::{PersistentStore, StorageConfig, SyncPolicy};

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

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut data_dir: Option<PathBuf> = None;
    let mut nodes = 100_000usize;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--data-dir" => {
                data_dir = Some(PathBuf::from(
                    args.next().ok_or("--data-dir needs a value")?,
                ));
            }
            "--nodes" => nodes = args.next().ok_or("--nodes needs a value")?.parse()?,
            other => return Err(format!("unknown argument {other}").into()),
        }
    }
    let data_dir = data_dir.ok_or("--data-dir is required")?;

    let mut config = StorageConfig::new(&data_dir);
    config.sync_policy = SyncPolicy::Never;
    let (mut store, report) = PersistentStore::open(config)?;
    let now = mementofs::unix_now();
    let start = Instant::now();

    for i in 0..nodes {
        store.write(input_for(i), now + i as i64)?;
        if i % 25 == 24 {
            let source = path_for(i);
            let target = path_for(i - 1);
            store.link(
                source.as_str(),
                target.as_str(),
                EdgeRelation::RelatesTo,
                false,
                now + i as i64,
            )?;
        }
        if i > 0 && i % 10_000 == 0 {
            eprintln!("seeded {i} nodes ({:.1}s)", start.elapsed().as_secs_f64());
        }
    }

    // A snapshot makes the first daemon open fast.
    store.snapshot(now + nodes as i64)?;
    println!(
        "{}",
        serde_json::json!({
            "data_dir": data_dir.display().to_string(),
            "nodes": nodes,
            "replayed": report.records_replayed,
            "seed_ms": start.elapsed().as_secs_f64() * 1000.0,
        })
    );
    Ok(())
}

fn path_for(i: usize) -> String {
    format!(
        "/projects/project-{}/topic-{}/node-{i}",
        i % 200,
        (i / 200) % 50
    )
}

fn input_for(i: usize) -> WriteInput {
    let tier = match i % 4 {
        0 => TtlTier::Sprint,
        1 => TtlTier::Architectural,
        2 => TtlTier::Permanent,
        _ => TtlTier::Ephemeral,
    };
    let body = (0..24)
        .map(|k| VOCAB[i.wrapping_mul(31).wrapping_add(k * 17) % VOCAB.len()])
        .collect::<Vec<_>>()
        .join(" ")
        + &format!(" note-{i}");

    WriteInput::new(
        path_for(i),
        format!("Scale note {i}"),
        format!(
            "Scale summary {i} for project {}: token validation, storage and retrieval notes.",
            i % 200
        ),
        body,
        vec![
            format!("project-{}", i % 200),
            format!("topic-{}", (i / 200) % 50),
            format!("tag-{}", i % 20),
            "scale".to_string(),
        ],
        tier,
    )
}
