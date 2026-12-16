//! Approximate memory accounting at scale.
//!
//! Run the 100k harness with:
//!
//! ```sh
//! cargo test --release --test memory_footprint -- --ignored --nocapture
//! ```

use mementofs::contract::WriteInput;
use mementofs::model::TtlTier;
use mementofs::store::MemoryStore;

fn populate(count: usize) -> MemoryStore {
    let mut store = MemoryStore::new();
    for i in 0..count {
        store
            .write(
                WriteInput::new(
                    format!("/projects/scale/topic-{}/node-{i}", i % 200),
                    format!("Scale node {i}"),
                    "A sufficiently long one-line summary for the scale harness.",
                    format!("Body text for node {i}: RS256 token validation notes."),
                    vec!["scale".to_string(), format!("topic-{}", i % 200)],
                    TtlTier::Architectural,
                ),
                1_000 + i as i64,
            )
            .unwrap();
    }
    store
}

#[test]
fn memory_accounting_is_positive_and_monotonic() {
    let small = populate(10);
    let large = populate(100);
    assert!(small.approximate_memory_bytes() > 0);
    assert!(large.approximate_memory_bytes() > small.approximate_memory_bytes());
}

#[test]
#[ignore = "scale harness; run with --ignored --nocapture"]
fn memory_footprint_100k() {
    const COUNT: usize = 100_000;
    let store = populate(COUNT);
    let bytes = store.approximate_memory_bytes();
    println!("nodes: {COUNT}");
    println!(
        "approximate tracked memory: {:.1} MiB ({:.0} bytes/node)",
        bytes as f64 / (1024.0 * 1024.0),
        bytes as f64 / COUNT as f64
    );
    println!("(estimate: struct and allocation sizes, not allocator overhead)");
}
