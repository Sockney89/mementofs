# Changelog

All notable changes to this project are documented here.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and the project adheres to [Semantic Versioning](https://semver.org/).

## [Unreleased]

### Added

- MCP tool annotations (`readOnlyHint`, `destructiveHint`, `idempotentHint`,
  `openWorldHint`) on all six tools, so hosts can warn before destructive calls
  and directory validators accept the server.

## [1.0.0-rc.1] - 2026-12-22

First 1.0 release candidate: stabilization, not new memory features.

### Added

- `mementofs setup [opencode|claude|cursor|codex] [--write] [--global]` prints
  client snippets and can write OpenCode/AGENTS configuration (with backups and
  idempotent markers).
- `mementofs review`, a single offline maintenance summary (stats, duplicate
  clusters, never-read notes, integrity, disk).
- `ROADMAP.md` and `SUPPORT.md` project signals.

### Fixed

- The CLI now runs on a dedicated large-stack thread, fixing a debug-build stack
  overflow on Windows while clap built the full command tree.

### Stability

- Supported envelope: up to 1M memories. Measured at 1M on the development
  machine: daemon open ~8 s, search available ~14 s, ~2 GB RSS, overview
  ~0.1 ms, selective queries in milliseconds. Queries matching most memories can
  take seconds. 100k is the smooth tier.
- On-disk formats (WAL/snapshot v2, export v1, encrypted archive v1) are frozen
  for 1.x; pre-1.0 formats migrate with `export`/`import`.

## [0.12.0] - 2026-12-18

### Added

- TOML configuration (`mementofs.toml` or `--config FILE`) covering daemon and
  embedder settings, with `mementofs config [--json]` to inspect the effective
  values and their sources.
- Build-provenance attestations for release archives, `cargo-deny` supply-chain
  checks, Dependabot, and issue/pull-request templates.
- Security policy, threat model, install guide, user guide and FAQ/comparison.
- Prepared Scoop and Homebrew manifests and the winget submission procedure.

### Changed

- Declared MSRV is Rust 1.90, required by `roaring`/`fearless_simd`
  (`local-embed` needs 1.88).

### Security

- Updated `ctutils` to 0.4.9, fixing RUSTSEC-2026-0385 (branch-based mask
  generation in a crypto dependency used by archive encryption).

## [0.11.0] - 2026-12-18

### Added

- Stability promise, on-disk format specification, error-code catalog and upgrade
  guide under `docs/`.
- Frozen format-v2 fixtures (`tests/fixtures/format-v2/`) with a compatibility
  suite covering data-dir load, plain and encrypted import, torn-tail recovery
  and clean rejection of a future version.
- Frozen MCP tool-schema snapshot and JSON output contract tests.
- Property-based tests for the contract validator, scopes, WAL replay, snapshot
  loading and archive import.
- Crash-window tests (snapshot installed without a WAL reset, rotated backups
  before rename, writer errors) and an ignored soak harness.
- The bridge now refuses a daemon whose internal IPC protocol differs.
- Edge tests for empty WAL frames, empty snapshots, duplicate archive nodes,
  modern tool-error envelopes, read limits, registry tag limits and embedding
  backfill.

### Fixed

- Encrypted archives pin their Argon2id parameters explicitly, and a frozen
  encrypted fixture is decrypted in the test suite so a future default change
  cannot silently make old archives unreadable.
- `links[].target_path` and `supersedes_path` are validated by the write
  contract instead of silently becoming unresolvable pending links.
- No-op `memento_link` calls no longer consume the session write budget.

### Changed

- Documentation now states that pre-1.0 on-disk formats are migrated with
  `export`/`import`, not read directly; code still accepts exactly its own
  version and rejects others cleanly.

## [0.10.0] - 2026-12-18

### Added

- Lazy lexical-index warm-up in the daemon for large stores: nodes are indexed
  in a background task, writes and deletes during the build are replayed, and
  `memento_search` returns `ERR_INDEX_WARMING` until it is ready.
  `StorageConfig::lazy_search` / `lazy_search_threshold` control it; the
  library and standalone mode stay eager.
- Startup profile now splits the state rebuild into nodes, tags, edges,
  pending links and registry (`MEMENTOFS_PROFILE_OPEN=1`).

### Changed

- State rebuild pre-sizes its maps and builds tag bitmaps in bulk from sorted
  node ids instead of inserting them one at a time.
- Opening a snapshot moves the decoded state into the store instead of cloning it.
- Measured 1M envelope after this work: lazy open 7.95 s, search-ready ~14.1 s,
  ~2 GB RSS (Windows, 16 GiB machine).

## [0.9.0] - 2026-12-18

### Added

- Optional local ONNX embeddings via the `local-embed` feature
  (`--embedder local`, `--embed-model`, `--model-dir`), plus `--embedder ollama`
  wiring for the existing Ollama backend and `mementofs reindex` to embed
  memories written before an embedder was enabled. `local-embed` requires
  Rust 1.88+; the default build still supports 1.85.
- Duplicate clustering (`mementofs duplicates --clusters`) and
  `mementofs consolidate <PATH>` merge drafts for agent-driven consolidation.
- Read-only sessions (`--read-only`) and per-session write budgets
  (`--max-writes`), enforced by the daemon for `memento_write`,
  `memento_link` and `memento_forget`.
- `mementofs unused` and `compact --purge-unread-older-than` for never-read
  memories.
- Search hits now expose `node_id`, `created_at`, `last_accessed_at`,
  `access_count`, `superseded_by` and the superseding path; read headers show
  creation age and read count.
- Audit entries record the MCP client and client session id when provided.
- Provenance design note for a future storage format v3 (`docs/provenance.md`).

## [0.8.0] - 2026-12-17

### Added

- Scale harness (`tests/scale.rs`) with process RSS, realistic/adversarial corpora and
  persistence timings; findings in `docs/scale-decision.md`.
- Background compaction in the daemon: snapshots are encoded outside the store lock and the
  WAL is checkpointed up to the captured offset, preserving writes that arrive meanwhile.
- Opt-in startup profiling (`MEMENTOFS_PROFILE_OPEN=1`).

### Changed

- Snapshots stream directly to disk in the existing v2 layout instead of cloning the whole
  state and encoding it into one large buffer; backup rotation uses hard links when supported.
- The BM25 index rebuild tokenizes nodes in parallel.
- BM25 postings are sharded across threads for rebuild; IDF and field averages remain global, so
  sharding does not change ranking.
- The directory/tag registry no longer mirrors each node's path and tags and no longer stores
  a timestamp map per directory, cutting tracked memory per node substantially.
- The registry rebuilds from sorted paths with a rollup pass instead of updating every ancestor
  per node.

### Fixed

- BM25 candidate scoring no longer scans the whole dense score buffer for every query;
  selective queries are roughly 22x faster at 1M nodes.

## [0.7.0] - 2026-12-17

### Added

- Opt-in session containment: `--scope <PATH>` (or `MEMENTOFS_SCOPE`) restricts
  every MCP tool to a virtual path prefix. Search and overview default to the
  scope, and cross-scope links, wikilinks and supersedes targets are rejected
  with `ERR_OUT_OF_SCOPE`.
- Scoped reads hide Information Scent outside the scope; a superseded
  replacement outside the scope is announced without its path or summary.
- JSONL audit log (`audit.log`) of tool calls with scope, tool, path-like
  fields and outcome (never bodies or summaries).
- `mementofs stats` for per-namespace node/tag/edge/pending counts, live or
  offline.
- `mementofs duplicates` for exact and near-duplicate memory headers (Jaccard
  similarity, no automatic merging).
- `mementofs audit` to summarize the audit log.
- `mementofs doctor` now also checks graph invariants (path map, edge
  symmetry, supersede targets, tag bitmaps, pending sources, id space) via a
  read-only in-memory recovery path.

### Changed

- `daemon --stop` returns only after the data-directory lock is released.

## [0.6.0] - 2026-12-17

First tagged release. It includes the work of milestones 1-6.

### Added

- Virtual path tree with atomic memory nodes, typed edges, wikilinks,
  forward-link resolution, superseding, TTL tiers and sliding expiry.
- Two-tier discovery and search: incremental directory/tag registry, BM25,
  optional i8 vector index, hybrid ranking and header-only projection.
- Durable storage: CRC-framed WAL, atomic snapshots with rotating backups,
  torn-tail recovery, batched touch flushing and compaction.
- Shared daemon over local IPC (Unix domain socket or Windows named pipe),
  with exclusive data-directory locking, discovery metadata and graceful
  shutdown.
- MCP server speaking both the legacy `initialize` handshake and the stateless
  `2026-07-28` revision (`server/discover`, per-request `_meta`, `resultType`).
- Six tools: `memento_overview`, `memento_search`, `memento_read`,
  `memento_write`, `memento_link`, `memento_forget`.
- CLI: `daemon`, `mcp`, `call`, `status`, `tools`, `init`, `completions`,
  `service`, `export`, `import`, `doctor`, `restore-backup`, `compact`, and
  friendly memory verbs.
- Data protection: poisoned-store safety after storage failures, optional
  node/WAL limits, portable JSONL export/import and passphrase-encrypted
  archives (Argon2id + XChaCha20-Poly1305).
- Optional per-user background service installation (systemd user unit,
  launchd agent, Windows logon task).
- Benchmarks for the store, search and persistence paths, plus an IPC latency
  harness and a memory-footprint harness.

### Security

- Local endpoints are restricted by OS permissions; Unix peers are checked by
  uid and Windows pipe clients by user SID.
- Same-user processes remain inside the trust boundary. The live data
  directory is not encrypted at rest; encrypted exports are available for
  copies that leave the machine.

[1.0.0-rc.1]: https://github.com/Sockney89/mementofs/releases/tag/v1.0.0-rc.1
[0.12.0]: https://github.com/Sockney89/mementofs/releases/tag/v0.12.0
[0.11.0]: https://github.com/Sockney89/mementofs/releases/tag/v0.11.0
[0.10.0]: https://github.com/Sockney89/mementofs/releases/tag/v0.10.0
[0.9.0]: https://github.com/Sockney89/mementofs/releases/tag/v0.9.0
[0.8.0]: https://github.com/Sockney89/mementofs/releases/tag/v0.8.0
[0.7.0]: https://github.com/Sockney89/mementofs/releases/tag/v0.7.0
[0.6.0]: https://github.com/Sockney89/mementofs/releases/tag/v0.6.0
