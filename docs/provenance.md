# Provenance design note

Status: proposal, not implemented. This note records what we want and why, for a future
storage-format v3.

## Why

Multi-session clients raise a trust question: session A writes a memory, session B later trusts
it. Today a memory carries timestamps, a path, tags and (optionally) a supersede pointer, but not
who wrote it or where it came from. The audit log records client/session ids for tool calls, but
that is a separate file and can rotate away.

## Proposed node fields

```rust
pub struct Provenance {
    /// MCP client name (e.g. "OpenCode").
    pub writer_client: Option<String>,
    /// Client session id when the client provides one.
    pub writer_session: Option<String>,
    /// Origin the agent cites: file path, URL, commit, ticket.
    pub source: Option<String>,
    /// Unix seconds; normally equals the node's updated_at.
    pub written_at: i64,
}
```

`MemoryNode` would gain `provenance: Option<Provenance>`. `None` keeps old memories valid.

## MCP surface

- `memento_write` gains an optional `source` string (the only client-supplied field).
- The server fills `writer_client` and `writer_session` from the request context: `_meta` in the
  2026-07-28 era, `initialize.clientInfo` in the legacy era. Clients cannot spoof these through
  tool arguments.
- `memento_search` hits and `memento_read` headers expose the provenance fields alongside
  `created_at`, `last_accessed_at` and `access_count`.

## Format and migration

- The snapshot/WAL payload is postcard over a fixed struct order, so adding a field is a breaking
  format change: bump to version 3.
- A v3 reader must still accept v2 files (read the old layout, then default provenance to
  `None`), and `export`/`import` should carry provenance.
- Upgrade procedure: stop the daemon, back up the data directory (or `export`), start the new
  binary, and let it rewrite the snapshot. The existing format-version check gives a clear error
  instead of silent corruption.

## Privacy and integrity

- Sources may contain local paths, URLs or ticket ids. They stay on the machine like everything
  else; exports are the only way they leave, and encrypted exports are available.
- Provenance is self-reported by the writing session. It is not authenticated and does not
  protect against a same-user process. Treat it as an audit aid, not a security boundary.

## Interim behavior (already available)

- `audit.log` records client and session ids per tool call, with path-like fields only.
- Search envelopes now expose `node_id`, `created_at`, `last_accessed_at`, `access_count` and
  `superseded_by`, which covers most freshness-policy needs without a format change.

## Open questions

- Per-node provenance vs an append-only revision history (the latter is more useful, more work).
- Whether to redact sources by default or store them verbatim.
- Whether supersede chains should be materialized as an explicit history list.
