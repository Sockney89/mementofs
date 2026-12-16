# MementoFS

Local-only, in-memory semantic graph filesystem for AI coding agents, exposed over MCP. Written in Rust.

MementoFS gives coding agents shared, cross-project long-term memory: atomic notes addressed by virtual POSIX-like paths, discovered through a compact registry and searched by header, without reading whole repositories into context.

## Status

Early development. **Milestone 2 of 4** is implemented:

- the domain model (`MemoryNode`, `TtlTier`, `EdgeRelation`)
- strict write-time contract validation with structured error codes
- the in-memory graph: virtual paths, typed edges, wikilink extraction, forward-link resolution, superseding, TTL expiry and sliding TTL
- the tag bitmap registry and prefix overview summarizer
- hydrated "Information Scent" rendering on read
- durability: a CRC-framed append-only WAL, atomic binary snapshots, torn-tail recovery, batched touch flushing and automatic compaction

There is **no daemon and no MCP server yet**, so this is not usable as an agent memory server today. The binary is a placeholder that prints its version.

## What works today

- `memento_write`-style writes are validated before touching the graph: path shape, body/summary/title lengths, tag normalization, mandatory TTL tier and importance bounds. Every violation is returned at once with a remediation hint.
- `[[/virtual/path]]` wikilinks are extracted from bodies and resolved immediately or when the target appears later.
- Nodes can supersede older nodes; superseded nodes are hidden from the overview and flagged with a banner when read.
- Expired nodes are filtered out; reads reinforce access and extend TTL within the tier's horizon.
- The overview groups active nodes by directory prefix with counts, latest update and top tags.
- Mutations are appended to a WAL as CRC-checked frames and replayed on startup; snapshots compact the WAL atomically.

## Durability

Every mutation is recorded in `wal.log` as a versioned, CRC32-checked frame (one frame per logical mutation, so multi-record operations are atomic). Snapshots are written to a temporary file, fsynced and atomically renamed over `snapshot.bin`; the WAL is then reset. Compaction runs when the WAL exceeds 16 MiB or 10,000 records, and on clean shutdown. On startup a torn or corrupt WAL tail is truncated to its last valid frame and reported. The WAL and snapshot formats are versioned but may still change before 1.0.

## What we're aiming for (goals, not promises)

- Long-term cross-project memory for coding agents without cloud databases
- Zero-traversal discovery through a virtual path tree
- Compact, validated atomic notes with annotated graph links
- RAM-speed reads backed by a durable write-ahead log

These are design goals. Nothing here is a guarantee of performance, stability or API shape. The figures in the specification (sub-millisecond reads, ~1.2 GB at 10^6 nodes, overviews under 150 tokens) are **targets to be measured**, not benchmark results.

## Not yet implemented

- BM25 and vector search, hybrid scoring (Milestone 3)
- Daemon IPC and the MCP `stdio` server (Milestone 4)
- Embedding backends (Ollama / ONNX)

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
