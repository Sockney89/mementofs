# Stability promise

This document states what MementoFS will keep stable. It is the contract behind a 1.0 release;
until 1.0, the `0.x` series may still change things listed here, with a changelog entry.

## Stable at 1.0

- **CLI:** every command, subcommand and flag documented in the README and in `mementofs --help`.
  Removing or renaming one requires a deprecation notice in a previous minor release.
- **MCP tools:** the six tool names (`memento_overview`, `memento_search`, `memento_read`,
  `memento_write`, `memento_link`, `memento_forget`), their input schemas and their error payloads.
- **Error codes:** the `ERR_*` codes and the JSON-RPC codes catalogued in [`errors.md`](errors.md).
- **On-disk data:** WAL, snapshot, JSONL export and encrypted archive formats, as described in
  [`storage-format.md`](storage-format.md). From 1.0 on, readers accept every known 1.x version;
  pre-1.0 formats are migrated with `export`/`import`, not read directly. Unknown versions fail
  with `UnsupportedVersion`, never corrupt data.
- **Environment variables:** `MEMENTOFS_DATA_DIR`, `MEMENTOFS_SCOPE`, `MEMENTOFS_READ_ONLY`,
  `MEMENTOFS_MAX_WRITES`, `MEMENTOFS_EMBEDDER`, `MEMENTOFS_EMBED_MODEL`, `MEMENTOFS_MODEL_DIR`,
  `MEMENTOFS_EMBED_URL`, `MEMENTOFS_EMBED_DIMENSIONS`, `MEMENTOFS_PASSPHRASE`.
- **MCP revisions:** the current revision (`2026-07-28`) and the legacy handshake through
  `2025-11-25`. Supporting a new revision or dropping one is announced in the changelog.

## Not stable

- **The Rust library API.** The crate is usable as a library, but 1.0 does not promise semver
  compatibility for Rust types or functions. The binary, MCP tools and formats are the product.
- **Internal IPC** between `mementofs mcp` and the daemon. It is versioned by the discovery
  `protocol` field; a mismatch fails with a clear message rather than half-working.
- **Log text and human-readable output.** `--json` shapes are covered by tests where documented,
  but prose can change.
- **Performance numbers.** [`BENCHMARKS.md`](../BENCHMARKS.md) records measurements, not promises.

## MSRV

- Default build: Rust 1.90.
- `local-embed`: Rust 1.88 (pulled in by `ort`; covered by the 1.90 minimum).
- Future MSRV increases happen only in minor releases, with a changelog notice.

## Upgrades and downgrades

- Upgrading is forward-only and supported: back up or export first, then start the new binary.
  See [`upgrade.md`](upgrade.md).
- Downgrades are not supported. Moving data back means `export` with the newer binary and
  `import` with the older one, or restoring a backup.

## Deprecation

A feature marked deprecated keeps working for at least one minor release. Removals are listed in
the changelog under "Removed".
