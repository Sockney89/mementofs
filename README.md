# MementoFS

Local-only, in-memory semantic graph filesystem for AI coding agents, exposed over MCP. Written in Rust.

MementoFS gives coding agents shared, cross-project long-term memory: atomic notes addressed by virtual POSIX-like paths, discovered through a compact registry and searched by header, without reading whole repositories into context.

> **Latest release: v0.9.0** -- local ONNX embeddings, duplicate consolidation and the memory-trust work, on top of the containment/lifecycle and storage/startup passes. Prebuilt binaries for Windows, Linux and macOS are attached to [GitHub Releases](https://github.com/Sockney89/mementofs/releases). The core loop has been verified end to end in OpenCode across two independent project sessions -- see [`docs/dogfood.md`](docs/dogfood.md).

## Status

Early development, but the initial roadmap is complete. **v0.9.0** covers milestones 1-4 of the specification plus the hardening, data-protection, scale, integration, containment, memory-trust and embedding passes:

- the domain model (`MemoryNode`, `TtlTier`, `EdgeRelation`)
- strict write-time contract validation with structured error codes
- the in-memory graph: virtual paths, typed edges, wikilink extraction, forward-link resolution, superseding, TTL expiry and sliding TTL
- the tag bitmap registry and prefix overview summarizer
- hydrated "Information Scent" rendering on read
- durability: a CRC-framed append-only WAL, atomic binary snapshots, torn-tail recovery, batched touch flushing and automatic compaction
- search: field-weighted BM25, tag/path/importance pre-filters, an optional i8 vector index, hybrid scoring and header-only projection; embeddings are persisted with the graph
- the shared daemon, local IPC, MCP `stdio` server with the six `memento_*` tools, auto-daemon-spawn, `--standalone` mode and a direct CLI
- hardening: snapshot backups, hard-kill recovery and concurrency stress tests, same-user verification on both Unix and Windows IPC, and a benchmark suite
- data protection: a poisoned-store safety state after WAL failures, optional node/WAL limits, portable JSONL export/import, passphrase-encrypted archives, `doctor`, `restore-backup` and `compact`
- scale: an incremental directory/tag index (overview no longer scans the corpus), postings-driven BM25 with a bounded top-K heap, 100k-node benchmarks and a memory-footprint harness
- storage performance: streaming snapshots, hard-linked backups, background compaction with WAL checkpointing, parallel sharded index rebuild, bulk registry rebuild, and a ~29% smaller registry footprint at 1M nodes
- integration: dual-era MCP (`server/discover` and stateless 2026-07-28 requests alongside the legacy handshake), CLI argument helpers, tool listing, setup snippets, completions and a per-user service installer
- operations: release packaging, daemon file logging with rotation, service restart/log access, richer status, live doctor mode and friendly memory verbs
- memory trust: read-only and write-budgeted sessions, unused-memory reports with opt-in pruning, lifecycle metadata in search/read envelopes, audit client/session ids, and a provenance design note
- embeddings and consolidation: optional local ONNX embeddings (`local-embed`), Ollama CLI wiring, `reindex`, duplicate clusters and `consolidate` merge drafts

The API and on-disk formats may still change before 1.0.

## Install

### Prebuilt binaries

Download the archive for your platform from
[GitHub Releases](https://github.com/Sockney89/mementofs/releases) -- Windows x86_64,
Linux x86_64, macOS ARM or macOS Intel -- unpack it, and put `mementofs` on your `PATH`.
Each release also publishes `SHA256SUMS`.

### From source

```sh
cargo install --path .
```

## Quick start

```sh
mementofs status                 # is the daemon running?
mementofs write --path /projects/demo/first --title "First memory" \
  --summary "A first note from the quick start." --body "Hello MementoFS." \
  --tags demo,first --ttl-tier sprint
mementofs search first
mementofs read /projects/demo/first
```

For an always-on daemon:

```sh
mementofs service install         # per-user systemd unit / launchd agent / logon task
mementofs service status
mementofs logs --lines 50
```

The data directory is `--data-dir <DIR>` or `MEMENTOFS_DATA_DIR`, defaulting to the platform
local data directory (`%LOCALAPPDATA%\mementofs` on Windows, `~/.local/share/mementofs` on Linux,
`~/Library/Application Support/mementofs` on macOS).

## CLI

```sh
mementofs [--data-dir DIR] [--scope PATH] [--read-only] [--max-writes N] <command>
mementofs daemon [--stop] [--log-file FILE]     # shared daemon
mementofs mcp [--standalone]                    # MCP over stdio (bridge or in-process)
mementofs call <tool> [json] [--arg k=v ...]    # generic tool call; @file or - for stdin
mementofs overview | search | read | write | link | forget
mementofs tools [--json] | init | completions <shell>
mementofs service install|uninstall|restart|status
mementofs status [--json] | logs [--lines N] [--follow]
mementofs stats [--prefix PATH] [--json]
mementofs duplicates [--prefix PATH] [--threshold F] [--clusters] [--json]
mementofs unused [--prefix PATH] [--older-than DAYS] [--json]
mementofs consolidate <PATH> [--json]
mementofs audit [--prefix PATH] [--limit N] [--json]
mementofs reindex [--dry-run] [--embedder local|ollama]
mementofs export | import | doctor | restore-backup | compact
```

`mementofs call` and the friendly verbs are the no-MCP-registration interface: any agent with a
shell can use the memory. `mementofs mcp` gives MCP clients the same six tools over stdio.

## OpenCode setup

Copy [`examples/opencode.json`](examples/opencode.json) into your OpenCode configuration and [`examples/AGENTS.md`](examples/AGENTS.md) into your project's agent instructions. OpenCode V2 expects MCP servers under `mcp.servers`. MementoFS is dual-era: it answers the 2026-07-28 `server/discover` probe and serves stateless modern requests, while older clients keep using the `initialize` handshake.

For an always-on daemon, `mementofs service install` registers a per-user service (systemd user unit, launchd agent, or Windows logon task); `--dry-run` prints exactly what it would write or execute.

## What works today

- `memento_write`-style writes are validated before touching the graph: path shape, body/summary/title lengths, tag normalization, mandatory TTL tier and importance bounds. Every violation is returned at once with a remediation hint.
- `[[/virtual/path]]` wikilinks are extracted from bodies and resolved immediately or when the target appears later.
- Nodes can supersede older nodes; superseded nodes are hidden from the overview and flagged with a banner when read.
- Expired nodes are filtered out; reads reinforce access and extend TTL within the tier's horizon.
- The overview groups active nodes by directory prefix with counts, latest update and top tags, maintained incrementally so its cost does not grow with the corpus.
- Mutations are appended to a WAL as CRC-checked frames and replayed on startup; snapshots compact the WAL atomically.
- Search pre-filters with tag bitmaps and path prefixes, ranks with BM25 (and cosine when an embedder is configured), folds in effective importance, and returns headers only.
- One daemon serves many concurrent MCP sessions; a second daemon on the same data directory is refused by an exclusive lock.
- A storage failure poisons the store: it refuses further operations and the daemon stops, so no write is acknowledged without a durable WAL record.
- Optional `StorageConfig::max_nodes` / `max_wal_bytes` caps reject growth before it exhausts the disk.
- `mementofs export` / `import` move memories as portable JSONL; `--encrypt` uses a passphrase from `MEMENTOFS_PASSPHRASE` (Argon2id + XChaCha20-Poly1305).
- `mementofs doctor` verifies snapshot, WAL and backups; `restore-backup` restores a retained snapshot; `compact` purges selected memories and checkpoints the WAL.

## MCP tools

`memento_overview`, `memento_search`, `memento_read`, `memento_write`, `memento_link`, `memento_forget`; schemas and behavior are defined in [`MEMENTOFS_SPEC.md`](MEMENTOFS_SPEC.md) section 9. The server speaks both MCP eras: the legacy `initialize` handshake and the stateless 2026-07-28 revision (`server/discover`, per-request `_meta`, `resultType`).

## Containment

An opt-in scope keeps an agent session inside one virtual namespace:

```sh
mementofs --scope /projects/purchase-rw mcp
mementofs --scope /projects/purchase-rw search jwt
MEMENTOFS_SCOPE=/projects/purchase-rw mementofs read /projects/purchase-rw/overview
```

- The daemon enforces it per connection: writes, reads, links, forgets, supersedes targets and wikilink targets must be inside; search and overview default to the scope.
- Cross-scope scent links are hidden from reads.
- `audit.log` in the data directory records each tool call (scope, tool, path-like fields, outcome); it never records bodies or summaries.

This is a guardrail, not an authorization boundary: a same-user process can connect without a scope or choose another one. Real isolation means a separate OS user and data directory. The default remains unscoped. `--read-only` rejects every mutating tool, and `--max-writes N` allows N successful mutations per session; both are passed to the daemon as session policy, and neither is authentication.

## Memory lifecycle

```sh
mementofs stats --prefix /projects/purchase-rw --json
mementofs duplicates --threshold 0.8
mementofs duplicates --clusters
mementofs consolidate /projects/purchase-rw/overview/project-overview
mementofs audit --limit 50
mementofs unused --older-than 30
mementofs doctor --json                 # daemon stopped: checks integrity too
mementofs compact --dry-run
mementofs compact --purge-expired --purge-superseded-older-than 90 --purge-unread-older-than 30
```

`stats` reports active/expired/superseded nodes, tags, edges and pending links per namespace.
`duplicates` finds identical and near-duplicate headers (no automatic merging). `unused` lists
never-read memories older than N days, and `compact --purge-unread-older-than` removes them only
when asked. `audit` summarizes the containment audit log. `doctor` now checks graph invariants in
addition to file checksums.
See [`docs/lifecycle.md`](docs/lifecycle.md) for the monthly routine, interpretation and retention
guidance.

## Search

`SearchEngine` implements the specification's two-stage Layer 2 lookup: a bitmap/tag + path-prefix + expiry/supersede pre-filter, then scoring.

- Lexical: BM25 (`k1 = 1.2`, `b = 0.75`) with field boosts title 3.0, tags 2.5, summary 2.0, body 1.0; raw scores are normalized as `raw / (raw + 1)`.
- Semantic (optional): an `Embedder` produces vectors that are L2-normalized, quantized to i8 and compared by cosine similarity. A deterministic `MockEmbedder` ships for tests. Backends: `--embedder local` (ONNX via the `local-embed` feature, default model `all-minilm-l6-v2`) or `--embedder ollama` (the `ollama` feature), configured on the daemon with `--embed-model`, `--model-dir` and `--embed-url` (or the matching `MEMENTOFS_*` environment variables). `mementofs reindex` embeds notes written before the backend was enabled.
- Ranking: `0.45·semantic + 0.35·lexical + 0.20·importance`, or `0.75·lexical + 0.25·importance` when running lexical-only.
- Results are projected to headers (path, title, summary, tags, TTL, importance, updated_at, edge count) and never include bodies.
- Lexical scoring walks only the postings of the query terms and keeps a bounded top-K heap; hybrid mode still visits the candidate set to compute cosine similarity.

## Durability and local security

Every mutation is recorded in `wal.log` as a versioned, CRC32-checked frame (one frame per logical mutation, so multi-record operations are atomic). Snapshots are written to a temporary file, fsynced and atomically renamed over `snapshot.bin`; the WAL is then reset. Compaction runs when the WAL exceeds 16 MiB or 10,000 records, and on clean shutdown. On startup a torn or corrupt WAL tail is truncated to its last valid frame and reported. The WAL and snapshot formats are versioned but may still change before 1.0.

The daemon listens only on a per-user local endpoint: a Unix domain socket (0600, peer uid checked) on Unix, or a named pipe (client SID checked against the daemon's user) on Windows. There is no network listener. Other OS users are kept out by the OS; processes running as the same user are inside the trust boundary. The live data directory is not encrypted at rest (use OS full-disk encryption); encrypted *exports* are available for copies that leave the machine. A same-user rogue process cannot be fully defended against by any local design.

### Backup, export and recovery

- `mementofs export --out <file>` writes a portable JSONL archive (nodes, edges, pending links, vectors) while the daemon is stopped. `--encrypt` protects it with `MEMENTOFS_PASSPHRASE` (Argon2id key derivation, XChaCha20-Poly1305); `mementofs import --in <file>` restores it (add `--force` to overwrite a non-empty data directory).
- Each compaction keeps the previous snapshots as `snapshot.bin.1`, `snapshot.bin.2`, ... (two by default, `StorageConfig::snapshot_backups`). `mementofs restore-backup N --yes` archives the current snapshot/WAL and restores backup N; expect to lose memories newer than that backup.
- `mementofs doctor --json` verifies snapshot, WAL and backup checksums without modifying anything.
- `mementofs compact [--purge-expired] [--purge-superseded-older-than DAYS] [--dry-run]` applies memory hygiene and checkpoints the WAL.

A corrupt `snapshot.bin` is a hard error, never a silent reset. Keep a copy of exports off the machine if the memories matter.

## Benchmarks

```sh
cargo bench                                        # in-process store/search/persistence
cargo test --release --test mcp_e2e ipc_latency -- --ignored --nocapture   # IPC round trips
```

Criterion measures the in-memory store, BM25/hybrid search and WAL/snapshot paths. The ignored latency harness reports median/p95/max for 1 and 4 concurrent MCP clients. Results are hardware-specific and are deliberately not asserted against the specification's targets; the 5 ms figure remains a target to be measured, not a claim. Current numbers and methodology: [`BENCHMARKS.md`](BENCHMARKS.md).

## What we're aiming for (goals, not promises)

- Long-term cross-project memory for coding agents without cloud databases
- Zero-traversal discovery through a virtual path tree
- Compact, validated atomic notes with annotated graph links
- RAM-speed reads backed by a durable write-ahead log

These are design goals. Nothing here is a guarantee of performance, stability or API shape. The figures in the specification (sub-millisecond reads, ~1.2 GB at 10^6 nodes, overviews under 150 tokens) are **targets to be measured**, not benchmark results.

## Not yet implemented

- ONNX / `fastembed` local embedding backend (the Ollama backend exists behind the `ollama` feature)
- App-level encryption at rest
- Body offloading / memory tiering, and WAND-style pruning for queries that match most nodes
- Daemon idle timeout (an auto-started daemon runs until stopped or rebooted)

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

- [`CHANGELOG.md`](CHANGELOG.md) -- release history
- [`BENCHMARKS.md`](BENCHMARKS.md) -- benchmark methodology and results
- [`docs/troubleshooting.md`](docs/troubleshooting.md) -- recovery and diagnostics
- [`docs/lifecycle.md`](docs/lifecycle.md) -- memory hygiene and retention
- [`docs/provenance.md`](docs/provenance.md) -- provenance design note for a future format v3
- [`docs/scale-decision.md`](docs/scale-decision.md) -- 1M-node measurements and next steps
- [`docs/dogfood.md`](docs/dogfood.md) -- OpenCode dogfood notes

## License

Dual-licensed under either of

- Apache License, Version 2.0 ([`LICENSE-APACHE`](LICENSE-APACHE))
- MIT license ([`LICENSE-MIT`](LICENSE-MIT))

at your option.
