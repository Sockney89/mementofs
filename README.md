# MementoFS

Local-only, in-memory semantic graph filesystem for AI coding agents, exposed over MCP. Written in Rust.

MementoFS gives coding agents shared, cross-project long-term memory: atomic notes addressed by virtual POSIX-like paths, discovered through a compact registry and searched by header, without reading whole repositories into context.

## Status

Early development. **Milestone 3 of 4** is implemented:

- the domain model (`MemoryNode`, `TtlTier`, `EdgeRelation`)
- strict write-time contract validation with structured error codes
- the in-memory graph: virtual paths, typed edges, wikilink extraction, forward-link resolution, superseding, TTL expiry and sliding TTL
- the tag bitmap registry and prefix overview summarizer
- hydrated "Information Scent" rendering on read
- durability: a CRC-framed append-only WAL, atomic binary snapshots, torn-tail recovery, batched touch flushing and automatic compaction
- search: field-weighted BM25, tag/path/importance pre-filters, an optional i8 vector index, hybrid scoring and header-only projection; embeddings are persisted with the graph

There is **no daemon and no MCP server yet**, so this is not usable as an agent memory server today. The binary is a placeholder that prints its version.

## What works today

- `memento_write`-style writes are validated before touching the graph: path shape, body/summary/title lengths, tag normalization, mandatory TTL tier and importance bounds. Every violation is returned at once with a remediation hint.
- `[[/virtual/path]]` wikilinks are extracted from bodies and resolved immediately or when the target appears later.
- Nodes can supersede older nodes; superseded nodes are hidden from the overview and flagged with a banner when read.
- Expired nodes are filtered out; reads reinforce access and extend TTL within the tier's horizon.
- The overview groups active nodes by directory prefix with counts, latest update and top tags.
- Mutations are appended to a WAL as CRC-checked frames and replayed on startup; snapshots compact the WAL atomically.
- Search pre-filters with tag bitmaps and path prefixes, ranks with BM25 (and cosine when an embedder is configured), folds in effective importance, and returns headers only.

## Search

`SearchEngine` implements the specification's two-stage Layer 2 lookup: a bitmap/tag + path-prefix + expiry/supersede pre-filter, then scoring.

- Lexical: BM25 (`k1 = 1.2`, `b = 0.75`) with field boosts title 3.0, tags 2.5, summary 2.0, body 1.0; raw scores are normalized as `raw / (raw + 1)`.
- Semantic (optional): an `Embedder` produces vectors that are L2-normalized, quantized to i8 and compared by cosine similarity. A deterministic `MockEmbedder` ships for tests; an Ollama backend is available behind the `ollama` feature.
- Ranking: `0.45·semantic + 0.35·lexical + 0.20·importance`, or `0.75·lexical + 0.25·importance` when running lexical-only.
- Results are projected to headers (path, title, summary, tags, TTL, importance, updated_at, edge count) and never include bodies.

## Durability

Every mutation is recorded in `wal.log` as a versioned, CRC32-checked frame (one frame per logical mutation, so multi-record operations are atomic). Snapshots are written to a temporary file, fsynced and atomically renamed over `snapshot.bin`; the WAL is then reset. Compaction runs when the WAL exceeds 16 MiB or 10,000 records, and on clean shutdown. On startup a torn or corrupt WAL tail is truncated to its last valid frame and reported. The WAL and snapshot formats are versioned but may still change before 1.0.

## What we're aiming for (goals, not promises)

- Long-term cross-project memory for coding agents without cloud databases
- Zero-traversal discovery through a virtual path tree
- Compact, validated atomic notes with annotated graph links
- RAM-speed reads backed by a durable write-ahead log

These are design goals. Nothing here is a guarantee of performance, stability or API shape. The figures in the specification (sub-millisecond reads, ~1.2 GB at 10^6 nodes, overviews under 150 tokens) are **targets to be measured**, not benchmark results.

## Not yet implemented

- Daemon IPC and the MCP `stdio` server (Milestone 4)
- ONNX / `fastembed` local embedding backend (the Ollama backend exists behind the `ollama` feature)

## How it is meant to work

```text
MCP client (agent)  --stdio-->  mementofs mcp  --local IPC-->  mementofs daemon
                                                              |  in-memory graph
                                                              |  tag bitmaps, indexes
                                                              v
                                                         snapshot.bin + wal.log
```

The daemon will own the authoritative in-memory graph; MCP bridge processes multiplex agent sessions into it. See [`MEMENTOFS_SPEC.md`](MEMENTOFS_SPEC.md) for the full design.

## Development

```sh
cargo build
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt --all -- --check
```

## Documentation

The technical specification is the source of truth for the design: [`MEMENTOFS_SPEC.md`](MEMENTOFS_SPEC.md).

## License

Dual-licensed under either of

- Apache License, Version 2.0 ([`LICENSE-APACHE`](LICENSE-APACHE))
- MIT license ([`LICENSE-MIT`](LICENSE-MIT))

at your option.
