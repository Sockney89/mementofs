# MementoFS

[![M8ven Score](https://m8ven.ai/badge/mcp/sockney89/mementofs-7huzjh?v=458a0be7a492a88092895d26096bc6ba)](https://m8ven.ai/mcp/sockney89/mementofs-7huzjh?s=readme)

Local-only memory for AI coding agents: a virtual filesystem of atomic notes, a graph over them, and an MCP server. Written in Rust.

[![CI](https://github.com/Sockney89/mementofs/actions/workflows/ci.yml/badge.svg)](https://github.com/Sockney89/mementofs/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/Sockney89/mementofs)](https://github.com/Sockney89/mementofs/releases)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue)](#license)

MementoFS gives agents shared, cross-project long-term memory without a cloud database. Notes live at POSIX-like virtual paths, discovery uses a compact directory/tag registry, and search returns ranked headers instead of whole repositories. Everything runs on one machine under one user account.

> **Latest release: v1.0.0-rc.1.** Prebuilt binaries for Windows x86_64, Linux x86_64, macOS ARM and macOS Intel are attached to [GitHub Releases](https://github.com/Sockney89/mementofs/releases). The prebuilt binaries are the default feature set (lexical search); semantic embeddings are compile-time optional (see [Install](#install)). The core loop has been verified end to end in OpenCode across two independent project sessions -- see [`docs/dogfood.md`](docs/dogfood.md).

## Status

Pre-1.0. The specification's four-milestone roadmap is complete and **v1.0.0-rc.1** is the latest release. The API and on-disk formats may still change before 1.0.

What is in the box:

- **Memory model:** atomic notes at validated virtual paths, typed graph edges, wikilinks, forward links, supersede chains, TTL tiers and sliding expiry.
- **Discovery and search:** an incremental directory/tag registry for zero-traversal overviews, field-weighted BM25, an optional i8 vector index, hybrid ranking and header-only results.
- **Durability:** a CRC-framed write-ahead log, atomic snapshots with rotating backups, torn-tail recovery, background compaction and a shared daemon over local IPC.
- **Agent interfaces:** a dual-era MCP server (legacy handshake and stateless 2026-07-28) plus a direct CLI.
- **Containment and trust:** opt-in path scopes, read-only sessions, per-session write budgets, an audit log, and read-only/lifecycle-aware result envelopes.
- **Lifecycle:** namespace stats, duplicate clustering, consolidation drafts, unused-memory reports and opt-in pruning.

## Install

### Prebuilt binaries

Download the archive for your platform from [GitHub Releases](https://github.com/Sockney89/mementofs/releases), unpack it, and put `mementofs` on your `PATH`. Each release publishes `SHA256SUMS`.

The release archives use the **default feature set**. Semantic search backends (`local-embed` for ONNX, `ollama`) are compile-time features and are **not** included; build from source if you want them.

### From source

```sh
git clone https://github.com/Sockney89/mementofs
cd mementofs
cargo install --path .

# Optional semantic backends:
cargo install --path . --features local-embed   # ONNX; requires Rust 1.88+
cargo install --path . --features ollama        # Ollama HTTP backend
```

The project requires Rust 1.90+. The `local-embed` feature needs 1.88+ (covered by that minimum).

## Quick start

```sh
mementofs status                 # is the daemon running?
mementofs write --path /projects/demo/first --title "First memory" \
  --summary "A first note from the quick start." --body "Hello MementoFS." \
  --tags demo,first --ttl-tier sprint
mementofs search first
mementofs read /projects/demo/first
```

The first command that needs the shared daemon starts it automatically. For an always-on daemon:

```sh
mementofs service install         # per-user systemd unit / launchd agent / logon task
mementofs service status
mementofs logs --lines 50
```

## Agent interfaces

### MCP

`mementofs mcp` speaks MCP over stdio and bridges to the shared daemon; `mementofs mcp --standalone` runs the server in-process. The server is dual-era: it answers the 2026-07-28 `server/discover` probe and serves stateless modern requests, while older clients use the `initialize` handshake.

For OpenCode, copy [`examples/opencode.json`](examples/opencode.json) into your configuration (`mcp.servers`) and [`examples/AGENTS.md`](examples/AGENTS.md) into your project instructions.

### CLI

`mementofs call` and the friendly verbs let any agent with a shell use the memory without registering an MCP server:

```sh
mementofs call memento_search '{"query":"jwt"}'
mementofs call memento_write --arg path=/projects/demo/a --arg title=Demo \
  --arg summary="A long enough summary." --arg body=body \
  --arg 'tags=["demo","x"]' --arg ttl_tier=sprint
mementofs search jwt --tags-all auth
mementofs write --path /projects/demo/a --title Demo \
  --summary "A long enough summary." --body body --tags demo,auth --ttl-tier sprint
mementofs read /projects/demo/a
```

Global flags (also available as `MEMENTOFS_*` environment variables):

```text
--data-dir DIR     data directory
--config FILE      configuration file (default: <data-dir>/mementofs.toml)
--scope PATH       contain the session to a virtual path prefix
--read-only        reject every mutating tool
--max-writes N     allow N successful mutations per session
```

A one-shot `call` or verb is its own session, so `--max-writes` mainly matters for long-lived MCP sessions.

## CLI reference

```sh
mementofs daemon [--stop] [--log-file FILE] [--embedder ...] [--embed-model NAME] [--model-dir DIR] [--embed-url URL]
mementofs mcp [--standalone] [--embedder ...]      # embedder flags apply to --standalone
mementofs call <tool> [json] [--arg k=v ...] [--pretty]
mementofs overview | search | read | write | link | forget
mementofs tools [--json]
mementofs init
mementofs setup [opencode|claude|cursor|codex] [--write] [--global]
mementofs review [--json]
mementofs completions <shell>
mementofs service install [--dry-run] | uninstall | restart | status
mementofs status [--json]
mementofs config [--json]
mementofs logs [--lines N] [--follow]
mementofs stats [--prefix PATH] [--json]
mementofs duplicates [--prefix PATH] [--threshold F] [--clusters] [--json]
mementofs unused [--prefix PATH] [--older-than DAYS] [--json]
mementofs consolidate <PATH> [--json]
mementofs audit [--prefix PATH] [--limit N] [--json]
mementofs reindex [--dry-run] [--embedder ...]
mementofs export --out FILE [--encrypt]
mementofs import --in FILE [--force]
mementofs doctor [--json]
mementofs restore-backup <N> --yes [--keep-wal]
mementofs compact [--purge-expired] [--purge-superseded-older-than DAYS] [--purge-unread-older-than DAYS] [--dry-run]
```

## How it works

- **Notes:** every memory has a path, title, 1-line summary, body (max 1200 chars), 2-8 tags, a TTL tier and an importance. Writes are validated before they touch the graph, and errors carry stable codes plus a remediation hint.
- **Discovery:** `memento_overview` reads the incremental directory/tag registry, so its cost does not grow with the number of memories.
- **Search:** `memento_search` pre-filters with tag bitmaps and path prefixes, ranks with BM25 (and cosine when an embedder is configured), folds in effective importance, and returns headers only.
- **Graph:** typed edges, `[[/virtual/path]]` wikilinks, forward links that resolve when the target appears, supersede links, and hydrated "Information Scent" (linked paths with importance, TTL and summaries) on read.
- **Durability:** mutations go to a WAL, snapshots compact it, and one daemon owns the data directory under an exclusive lock.

## Search and ranking

`SearchEngine` implements the specification's two-stage Layer 2 lookup: a bitmap/tag + path-prefix + expiry/supersede pre-filter, then scoring.

- Lexical: BM25 (`k1 = 1.2`, `b = 0.75`) with field boosts title 3.0, tags 2.5, summary 2.0, body 1.0; raw scores normalize as `raw / (raw + 1)`.
- Semantic (optional): L2-normalized, i8-quantized vectors compared by cosine; see [Embedders](#embedders-optional).
- Ranking: `0.45·semantic + 0.35·lexical + 0.20·importance`, or `0.75·lexical + 0.25·importance` when running lexical-only.
- Results are header-only envelopes (path, title, summary, tags, TTL, importance, timestamps, read count, supersede pointers) and never include bodies.
- Lexical scoring walks query-term postings and keeps a bounded top-K heap. The daemon warms the index in the background for large stores; search returns `ERR_INDEX_WARMING` until ready (`status --json` shows `index_state`).

## Configuration

The data directory is `--data-dir <DIR>` or `MEMENTOFS_DATA_DIR`, defaulting to the platform local data directory:

- Windows: `%LOCALAPPDATA%\mementofs`
- Linux: `~/.local/share/mementofs`
- macOS: `~/Library/Application Support/mementofs`

### Embedders (optional)

Semantic search needs a backend compiled in and configured on the daemon:

```sh
mementofs daemon --embedder local --model-dir ~/.cache/mementofs/models
mementofs daemon --embedder ollama --embed-url http://127.0.0.1:11434 --embed-model nomic-embed-text
mementofs reindex --embedder local --model-dir ~/.cache/mementofs/models
```

- `local`: ONNX via the `local-embed` feature; default model `all-minilm-l6-v2` (384 dimensions), downloaded on first use.
- `ollama`: the `ollama` feature; `--embed-dimensions` is informational.
- Matching environment variables: `MEMENTOFS_EMBEDDER`, `MEMENTOFS_EMBED_MODEL`, `MEMENTOFS_MODEL_DIR`, `MEMENTOFS_EMBED_URL`, `MEMENTOFS_EMBED_DIMENSIONS`.
- `reindex` embeds memories written before the backend was enabled.

Embedding backends are optional; BM25 works with zero configuration. The Rust crate also exposes `StorageConfig` for embedders that need custom compaction thresholds or node/WAL limits; the CLI uses the defaults.

## Containment and session policy

An opt-in scope keeps an agent session inside one virtual namespace:

```sh
mementofs --scope /projects/purchase-rw mcp
mementofs --scope /projects/purchase-rw search jwt
MEMENTOFS_SCOPE=/projects/purchase-rw mementofs read /projects/purchase-rw/overview
```

- The daemon enforces it per connection: writes, reads, links, forgets, supersede targets and wikilink targets must be inside; search and overview default to the scope.
- Cross-scope scent links are hidden from reads; a superseded replacement outside the scope is announced without its path or summary.
- `--read-only` rejects every mutating tool. `--max-writes N` allows N successful mutations per session.
- `audit.log` in the data directory records each tool call (timestamp, scope, tool, path-like fields, outcome, client/session id) and never bodies or summaries. It rotates at 5 MiB.

This is a guardrail, not an authorization boundary: a same-user process can connect without a scope or choose another one. Real isolation means a separate OS user and data directory. The default is unscoped.

## Memory lifecycle

```sh
mementofs stats --prefix /projects/purchase-rw --json
mementofs duplicates --clusters
mementofs consolidate /projects/purchase-rw/overview/project-overview
mementofs audit --limit 50
mementofs unused --older-than 30
mementofs compact --dry-run
mementofs compact --purge-expired --purge-superseded-older-than 90 --purge-unread-older-than 30
```

- `stats`: active/expired/superseded nodes, tags, edges and pending links per namespace (live or offline).
- `duplicates`: identical and near-duplicate headers, as pairs or clusters. Nothing is merged automatically.
- `consolidate`: for one cluster, prints member bodies and a merge draft (primary path, tags, TTL tier, `supersedes_path`) to save and apply with `mementofs call memento_write @draft.json`.
- `unused`: never-read memories older than N days. Removal only via `compact --purge-unread-older-than`.
- `compact`: purge selected memories and checkpoint the WAL. Every destructive flag is explicit; `--dry-run` shows counts first.

See [`docs/lifecycle.md`](docs/lifecycle.md) for the routine, interpretation and retention guidance.

## Durability, backups and security

Every mutation is a versioned, CRC32-checked WAL frame; a frame carries all records of one logical mutation. Snapshots stream to a temporary file, are fsynced and atomically renamed over `snapshot.bin`, after which the WAL is checkpointed. The daemon compacts in the background when the WAL exceeds 16 MiB or 10,000 records, and on clean shutdown. A torn or corrupt WAL tail is truncated to its last valid frame on startup and reported.

### Backups, export and recovery

- `mementofs export --out <file>` writes a portable JSONL archive (nodes, edges, pending links, vectors) with the daemon stopped. `--encrypt` protects it with `MEMENTOFS_PASSPHRASE` (Argon2id + XChaCha20-Poly1305). `mementofs import --in <file>` restores it (`--force` overwrites a non-empty data directory).
- Each compaction keeps previous snapshots as `snapshot.bin.1`, `snapshot.bin.2`, ... (two by default). `mementofs restore-backup N --yes` archives the current snapshot/WAL and restores backup N; memories newer than that backup are lost.
- `mementofs doctor --json` verifies snapshot, WAL and backup checksums, and checks graph invariants when the daemon is stopped (live mode reports running stats only).
- A corrupt `snapshot.bin` is a hard error, never a silent reset. Keep an export off the machine if the memories matter.

### Security boundary

The daemon listens only on a per-user local endpoint: a Unix domain socket (0600, peer uid checked) on Unix, or a named pipe (client SID checked against the daemon's user) on Windows. There is no network listener. Other OS users are kept out by the OS; same-user processes are inside the trust boundary. The live data directory is not encrypted at rest (use OS full-disk encryption); encrypted exports cover copies that leave the machine. No local design can fully defend against a rogue same-user process.

## Benchmarks

```sh
cargo bench                                        # in-process store/search/persistence
cargo test --release --test mcp_e2e ipc_latency -- --ignored --nocapture   # IPC round trips
```

Results are hardware-specific and deliberately not asserted against the specification's targets. The 5 ms IPC figure is a target that the current harness meets at p95 on one machine -- not a guarantee. Current numbers and methodology: [`BENCHMARKS.md`](BENCHMARKS.md).

Measured scale envelope on the development machine (1M nodes): daemon open ~8-9 s, search-ready ~14-19 s, ~2 GB RSS, overview ~0.1 ms. Selective queries are milliseconds; all-match common-term queries can take seconds. 100k memories is the smooth tier.

## Goals

We are aiming for:

- long-term cross-project memory for coding agents without cloud databases,
- zero-traversal discovery through a virtual path tree,
- compact, validated atomic notes with annotated graph links,
- RAM-speed reads backed by a durable write-ahead log.

These are goals, not promises. The specification's figures (sub-millisecond reads, ~1.2 GB at 10^6 nodes, overviews under 150 tokens) are targets to be measured; the 1M-node measurements are documented in [`docs/scale-decision.md`](docs/scale-decision.md).

Not yet implemented:

- app-level encryption at rest,
- body offloading / memory tiering, and WAND-style pruning for queries that match most nodes,
- a daemon idle timeout (an auto-started daemon runs until stopped or rebooted).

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
cargo test --tests
cargo clippy --all-targets -- -D warnings
cargo fmt --all -- --check
cargo check --features local-embed     # optional semantic backend
```

## Documentation

- [`MEMENTOFS_SPEC.md`](MEMENTOFS_SPEC.md) -- technical specification (source of truth for the design)
- [`docs/install.md`](docs/install.md) -- installing, verifying and packaging
- [`docs/user-guide.md`](docs/user-guide.md) -- practical walkthrough
- [`docs/faq.md`](docs/faq.md) -- common questions and comparison
- [`docs/stability.md`](docs/stability.md) -- what 1.0 keeps stable
- [`docs/storage-format.md`](docs/storage-format.md) -- on-disk and archive formats
- [`docs/upgrade.md`](docs/upgrade.md) -- upgrading, downgrading and the drill record
- [`docs/errors.md`](docs/errors.md) -- error-code catalog
- [`docs/threat-model.md`](docs/threat-model.md) -- what is and is not defended
- [`SECURITY.md`](SECURITY.md) -- reporting a vulnerability
- [`CONTRIBUTING.md`](CONTRIBUTING.md) -- development and pull requests
- [`docs/troubleshooting.md`](docs/troubleshooting.md) -- recovery and diagnostics
- [`docs/lifecycle.md`](docs/lifecycle.md) -- memory hygiene and retention
- [`docs/provenance.md`](docs/provenance.md) -- provenance design note for a future format v3
- [`docs/scale-decision.md`](docs/scale-decision.md) -- 1M-node measurements and next steps
- [`docs/dogfood.md`](docs/dogfood.md) -- OpenCode dogfood notes
- [`CHANGELOG.md`](CHANGELOG.md) -- release history
- [`ROADMAP.md`](ROADMAP.md) -- where the project is going
- [`SUPPORT.md`](SUPPORT.md) -- where to get help
- [`BENCHMARKS.md`](BENCHMARKS.md) -- benchmark methodology and results

## License

Dual-licensed under either of

- Apache License, Version 2.0 ([`LICENSE-APACHE`](LICENSE-APACHE))
- MIT license ([`LICENSE-MIT`](LICENSE-MIT))

at your option.
