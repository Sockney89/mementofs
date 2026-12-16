# MementoFS

Local-only, in-memory semantic graph filesystem for AI coding agents, exposed over MCP. Written in Rust.

MementoFS gives coding agents shared, cross-project long-term memory: atomic notes addressed by virtual POSIX-like paths, discovered through a compact registry and searched by header, without reading whole repositories into context.

## Status

Early development. **Milestone 4 of 4** of the initial roadmap is implemented, plus the **0.2 hardening** pass:

- the domain model (`MemoryNode`, `TtlTier`, `EdgeRelation`)
- strict write-time contract validation with structured error codes
- the in-memory graph: virtual paths, typed edges, wikilink extraction, forward-link resolution, superseding, TTL expiry and sliding TTL
- the tag bitmap registry and prefix overview summarizer
- hydrated "Information Scent" rendering on read
- durability: a CRC-framed append-only WAL, atomic binary snapshots, torn-tail recovery, batched touch flushing and automatic compaction
- search: field-weighted BM25, tag/path/importance pre-filters, an optional i8 vector index, hybrid scoring and header-only projection; embeddings are persisted with the graph
- the shared daemon, local IPC, MCP `stdio` server with the six `memento_*` tools, auto-daemon-spawn, `--standalone` mode and a direct CLI
- hardening: snapshot backups, hard-kill recovery and concurrency stress tests, same-user verification on both Unix and Windows IPC, and a benchmark suite

The API and on-disk formats may still change before 1.0.

## Install and use

```sh
cargo install --path .
```

```sh
mementofs daemon              # start the shared daemon (foreground)
mementofs daemon --stop       # snapshot and stop it
mementofs mcp                 # MCP over stdio; auto-starts the daemon if needed
mementofs mcp --standalone    # single-process MCP server, no daemon
mementofs call memento_search '{"query":"jwt"}'
mementofs status --json
```

The data directory is `--data-dir <DIR>` or `MEMENTOFS_DATA_DIR`, defaulting to the platform local data directory (`%LOCALAPPDATA%\mementofs` on Windows, `~/.local/share/mementofs` on Linux).

`mementofs call` is the no-MCP-registration interface: any agent with a shell can use the memory. `mementofs mcp` gives MCP clients the same six tools over stdio.

## OpenCode setup

Copy [`examples/opencode.json`](examples/opencode.json) into your OpenCode configuration and [`examples/AGENTS.md`](examples/AGENTS.md) into your project's agent instructions. OpenCode V2 expects MCP servers under `mcp.servers`; the example sets `"protocol": "legacy"` because MementoFS speaks the classic `initialize` handshake (the 2026-07-28 `server/discover` probe is not implemented).

## What works today

- `memento_write`-style writes are validated before touching the graph: path shape, body/summary/title lengths, tag normalization, mandatory TTL tier and importance bounds. Every violation is returned at once with a remediation hint.
- `[[/virtual/path]]` wikilinks are extracted from bodies and resolved immediately or when the target appears later.
- Nodes can supersede older nodes; superseded nodes are hidden from the overview and flagged with a banner when read.
- Expired nodes are filtered out; reads reinforce access and extend TTL within the tier's horizon.
- The overview groups active nodes by directory prefix with counts, latest update and top tags.
- Mutations are appended to a WAL as CRC-checked frames and replayed on startup; snapshots compact the WAL atomically.
- Search pre-filters with tag bitmaps and path prefixes, ranks with BM25 (and cosine when an embedder is configured), folds in effective importance, and returns headers only.
- One daemon serves many concurrent MCP sessions; a second daemon on the same data directory is refused by an exclusive lock.

## MCP tools

`memento_overview`, `memento_search`, `memento_read`, `memento_write`, `memento_link`, `memento_forget`; schemas and behavior are defined in [`MEMENTOFS_SPEC.md`](MEMENTOFS_SPEC.md) section 9.

## Search

`SearchEngine` implements the specification's two-stage Layer 2 lookup: a bitmap/tag + path-prefix + expiry/supersede pre-filter, then scoring.

- Lexical: BM25 (`k1 = 1.2`, `b = 0.75`) with field boosts title 3.0, tags 2.5, summary 2.0, body 1.0; raw scores are normalized as `raw / (raw + 1)`.
- Semantic (optional): an `Embedder` produces vectors that are L2-normalized, quantized to i8 and compared by cosine similarity. A deterministic `MockEmbedder` ships for tests; an Ollama backend is available behind the `ollama` feature.
- Ranking: `0.45·semantic + 0.35·lexical + 0.20·importance`, or `0.75·lexical + 0.25·importance` when running lexical-only.
- Results are projected to headers (path, title, summary, tags, TTL, importance, updated_at, edge count) and never include bodies.

## Durability and local security

Every mutation is recorded in `wal.log` as a versioned, CRC32-checked frame (one frame per logical mutation, so multi-record operations are atomic). Snapshots are written to a temporary file, fsynced and atomically renamed over `snapshot.bin`; the WAL is then reset. Compaction runs when the WAL exceeds 16 MiB or 10,000 records, and on clean shutdown. On startup a torn or corrupt WAL tail is truncated to its last valid frame and reported. The WAL and snapshot formats are versioned but may still change before 1.0.

The daemon listens only on a per-user local endpoint: a Unix domain socket (0600, peer uid checked) on Unix, or a named pipe (client SID checked against the daemon's user) on Windows. There is no network listener. Other OS users are kept out by the OS; processes running as the same user are inside the trust boundary. MementoFS does not encrypt data at rest, so rely on OS full-disk encryption if that matters. A same-user rogue process cannot be fully defended against by any local design.

### Backup and recovery

Each compaction keeps the previous snapshots as `snapshot.bin.1`, `snapshot.bin.2`, ... (two by default, `StorageConfig::snapshot_backups`). Backups are for **manual** disaster recovery, not automatic fallback: the WAL is truncated after each new snapshot, so an older snapshot can be behind the current WAL. To restore one: stop the daemon, back up the whole data directory, copy the chosen `snapshot.bin.N` over `snapshot.bin`, and expect to lose memories newer than that backup. A corrupt `snapshot.bin` is a hard error, never a silent reset.

## Benchmarks

```sh
cargo bench                                        # in-process store/search/persistence
cargo test --release --test mcp_e2e ipc_latency -- --ignored --nocapture   # IPC round trips
```

Criterion measures the in-memory store, BM25/hybrid search and WAL/snapshot paths. The ignored latency harness reports median/p95/max for 1 and 4 concurrent MCP clients. Results are hardware-specific and are deliberately not asserted against the specification's targets; the 5 ms figure remains a target to be measured, not a claim.

## What we're aiming for (goals, not promises)

- Long-term cross-project memory for coding agents without cloud databases
- Zero-traversal discovery through a virtual path tree
- Compact, validated atomic notes with annotated graph links
- RAM-speed reads backed by a durable write-ahead log

These are design goals. Nothing here is a guarantee of performance, stability or API shape. The figures in the specification (sub-millisecond reads, ~1.2 GB at 10^6 nodes, overviews under 150 tokens) are **targets to be measured**, not benchmark results.

## Not yet implemented

- ONNX / `fastembed` local embedding backend (the Ollama backend exists behind the `ollama` feature)
- MCP 2026-07-28 discovery (`server/discover`); the classic handshake is used with `protocol: "legacy"`
- Optional per-user background service installation (systemd user unit, launchd agent, Windows logon task)
- App-level encryption at rest

## Architecture

```text
MCP client (agent)  --stdio-->  mementofs mcp  --local IPC-->  mementofs daemon
                                                              |  in-memory graph
                                                              |  tag bitmaps, indexes
                                                              v
                                                         snapshot.bin + wal.log
```

The daemon owns the authoritative in-memory graph and the exclusive data-directory lock; MCP bridge processes multiplex agent sessions into it. `mementofs call` talks to the same daemon. See [`MEMENTOFS_SPEC.md`](MEMENTOFS_SPEC.md) for the full design.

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
