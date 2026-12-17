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

## Scale (0.7 baseline -> 0.8 working tree)

Full context and decisions: [`docs/scale-decision.md`](docs/scale-decision.md). Realistic corpus,
Windows, 16 GiB, release, medians.

| Metric | 100k (0.7) | 100k (0.8) | 1M (0.7) | 1M (0.8) |
|---|---:|---:|---:|---:|
| Tracked memory | 143 MB | 102 MB | 1.41 GB | 1.00 GB |
| Process RSS | 246 MB | 182 MB | 2.71 GB | 1.98 GB |
| Overview (root) | 85 us | ~85 us | 85 us | 83 us |
| Search, rare term | 0.21 ms | 0.15 ms | 0.73 ms | 0.74 ms |
| Search, common term | 130 ms | 150 ms | ~1.5-2.0 s | ~1.9 s |
| Snapshot | 626 ms | 1.3 s | 73.6 s | 11-41 s* |
| Reopen | 4.3 s | 3.3 s | 55.5 s | ~42.5 s |

10k was not re-run after 0.8; the 0.7 figures were 17 MB tracked, 43 MB RSS, 96 us overview,
0.09 ms rare search, 12.4 ms common search, 52 ms snapshot, 444 ms reopen.

The adversarial 100k corpus (8 tags, deep paths, every node matching the query) measured 3775 B/node
and 223 ms per common-term search in 0.7; it was not re-run after 0.8.

\* Snapshot variance is high because both 1M runs shared the machine with other work. The 0.8 code
streams the payload and never holds two 386 MB copies; the 100k foreground number (1.3 s vs 0.63 s)
shows the streaming encoder is somewhat slower in CPU but far smaller in peak memory.

0.8 notes: memory per node fell ~29% (1409 -> 1004 B/node at 1M); overview is flat; reopen improved
~23%, still dominated by BM25 rebuild (27.9 s of 43.2 s at 1M). Startup remains above the 10 s
target.

