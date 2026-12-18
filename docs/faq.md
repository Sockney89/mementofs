# FAQ

## What is MementoFS?

A local-only memory graph for AI coding agents, served over MCP: notes at virtual
paths, typed links, fast discovery and search, shared by every agent session on the
machine through one daemon.

## How is it different from other memory tools?

The comparison that matters is the shape, not the brand:

| Shape | Strength | Weakness |
|---|---|---|
| Flat memory file (`MEMORY.md`, notes folder) | Simple, transparent | No ranking, no graph, grows into an unsearchable pile |
| SQLite-backed memory server | Durable, familiar | Usually one connection model; no virtual namespace or link scent |
| Cloud memory API (mem0, Zep, hosted services) | Cross-device, managed | Data leaves the machine; network dependency; account required |
| **MementoFS** | Local-only, shared daemon, path namespaces, strict write contracts, hybrid search, published scale numbers | Single user; no cloud sync; no at-rest encryption |

Check each project's own documentation for its current features -- this table
describes approaches, not a claim about any specific product.

## Which MCP clients work?

Any client speaking MCP over stdio. The server implements both the legacy
`initialize` handshake and the stateless 2026-07-28 revision. OpenCode is the
dogfooded client; others should work but are not tested in CI.

## Do I need an embedding model?

No. BM25 works with zero configuration. Semantic search is optional: `--embedder
local` (ONNX, `local-embed` feature) or `--embedder ollama` (the `ollama` feature).
`mementofs reindex` embeds notes written before you enabled it.

## Where is my data? Does anything leave the machine?

In your data directory (`%LOCALAPPDATA%\mementofs`, `~/.local/share/mementofs`, or
`~/Library/Application Support/mementofs`). Nothing is sent anywhere. The only way
data leaves is a file you export or copy.

## Can several agents share it?

Yes. One daemon serves every session for the user, across projects. This is the
point: a note written in one repository is recallable in another.

## Is it multi-user?

No. One OS user, one data directory, one daemon. Other OS users are separated by
the OS. Use `--scope` to keep a session in a namespace -- a guardrail, not
authentication.

## Is it encrypted?

The live data directory is not encrypted at rest; use OS full-disk encryption.
`mementofs export --encrypt` produces passphrase-protected archives
(Argon2id + XChaCha20-Poly1305) for copies that leave the machine.

## How do I back it up?

`mementofs export --out backup.jsonl` (optionally `--encrypt`) while the daemon is
stopped, or copy the data directory. Snapshots keep the previous two generations as
`snapshot.bin.1/.2`. See [lifecycle](lifecycle.md) and [troubleshooting](troubleshooting.md).

## How large can it get?

Measured: 1M memories use ~1 GB tracked memory and ~2 GB RSS, open in ~8 s (lazy),
and are searchable ~14 s after a cold start. 100k is the smooth tier. Selective
queries are milliseconds; queries whose terms match every note can take seconds.
See [BENCHMARKS.md](../BENCHMARKS.md).

## Why Rust?

A single fast binary, no runtime dependency, predictable memory, and safe concurrency
for a daemon that many sessions share.

## Why virtual paths instead of a flat list?

Agents reason well over directory trees, prefixes let a session be contained to a
namespace, and paths give stable human-readable identity (`/projects/repo/topic/slug`).

## Is it production-ready?

It is pre-1.0: the interfaces and formats are documented and frozen in the 1.x
promise, but 1.0 has not shipped. For personal and small-team use it is usable today;
treat it accordingly for anything critical, and keep backups.

## Why are some writes rejected?

By design: notes are atomic (max 1200 characters), need a 20-120 character summary,
2-8 kebab-case tags and a TTL tier. The error carries a code and a hint; split large
notes into linked children instead of dumping a whole file.
