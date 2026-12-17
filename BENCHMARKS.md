# Benchmarks

These are measurements, not promises. Every number is machine- and workload-specific; the
specification's targets are only meaningful when checked against a stated corpus and hardware.

## How to run

```sh
cargo bench
cargo test --release --test mcp_e2e ipc_latency -- --ignored --nocapture
cargo test --release --test memory_footprint -- --ignored --nocapture
```

Criterion writes HTML/JSON reports under `target/criterion/`. Use a saved baseline to compare
changes:

```sh
cargo bench -- --save-baseline before
# ...change the code...
cargo bench -- --baseline before
```

## Environment of this run

- Windows, release profile, `cargo 1.98`, criterion 0.7
- Synthetic corpus: notes at `/projects/bench/topic-N/node-I`, each with the same shared
  summary/body vocabulary, so query terms match a large share of documents. This is closer to a
  worst case than to a typical personal graph.

## In-process (criterion, median estimate)

| Benchmark | 0.2 baseline | 0.4 current |
|---|---:|---:|
| `store/write_new_node` | 4.8 µs | 9.2 µs |
| `store/overview/1000` | 0.93 ms | 0.68 µs |
| `store/overview/5000` | 6.48 ms | 0.73 µs |
| `store/overview/100000` | — | 0.69 µs |
| `search/bm25/1000` | 2.51 ms | 0.60 ms |
| `search/bm25/5000` | 8.53 ms | 3.69 ms |
| `search/bm25/100000` | — | 98.9 ms |
| `search/hybrid/1000` | 1.26 ms | (not re-run) |

Reading of the numbers:

- **Overview is now flat**: it walks only the directories below the requested prefix, so 100k
  nodes cost the same as 1k (~0.7 µs).
- **Search improved 3–4×** at 1k/5k. At 100k it is still dominated by matching documents:
  when a term appears in every node, any scorer must touch every posting. The next lever for
  that case is WAND/block-max pruning, not micro-optimization.
- **Writes got slower** (~4.8 µs → ~9.2 µs) because every write now maintains the incremental
  directory/tag index. That is a deliberate trade: single-digit microseconds per write for an
  overview that no longer scans the corpus.

## Memory

`cargo test --release --test memory_footprint -- --ignored --nocapture` at 100,000 nodes:

```text
nodes: 100000
approximate tracked memory: 101.2 MiB (1062 bytes/node)
```

The figure sums known struct and allocation sizes (nodes, paths, edges, tag bitmaps, directory
index); it excludes allocator and hash-table overhead. Extrapolating linearly, 10^6 nodes is
roughly 1 GiB, which is consistent with the specification's ~1.2 GB estimate. That extrapolation
is an estimate, not a measurement.

## IPC round trips

`ipc_latency` measures `tools/call` round trips through a real `mementofs mcp` bridge and daemon:

| Scenario | median | p95 | max |
|---|---:|---:|---:|
| 1 client, 200 calls | 239.5 µs | 292.6 µs | 360.9 µs |
| 4 clients, 400 calls | 283.0 µs | 349.7 µs | 465.1 µs |

The specification's 5 ms round-trip target is met at p95 in both cases. This is a single-machine
measurement, not a guarantee.

## Scale spike (0.7/0.8)

Full context and decisions: [`docs/scale-decision.md`](docs/scale-decision.md). Summary on the
realistic corpus (Windows, 16 GiB, release, medians):

| Metric | 10k | 100k | 1M |
|---|---:|---:|---:|
| Tracked memory | 17 MB | 143 MB | 1.41 GB |
| Process RSS | 43 MB | 246 MB | 2.71 GB |
| Overview (root) | 96 us | 85 us | 85 us |
| Search, rare term | 0.09 ms | 0.21 ms | 0.73 ms |
| Search, common term | 12.4 ms | 130 ms | ~1.5-2.0 s |
| Snapshot | 52 ms | 626 ms | 73.6 s |
| Reopen | 444 ms | 4.3 s | 55.5 s |

The adversarial 100k corpus (8 tags, deep paths, every node matching the query) costs 3775 B/node
and 223 ms per common-term search. Overview is flat with size; startup and exhaustive search are
the remaining scale problems. Body tiering is deferred: a realistic 1M graph fits in RAM.

