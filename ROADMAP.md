# Roadmap

This is a direction, not a promise. Priorities change with feedback and measurements;
see [CHANGELOG.md](CHANGELOG.md) for what actually shipped.

## Now: 1.0 release candidate

The specification's roadmap is complete and the 0.x line has delivered containment,
memory lifecycle, storage/startup performance, integration, operations, trust and
distribution.

The 1.0 line is a stabilization pass:

- freeze the on-disk and MCP contracts (done: format v2, tool schemas, error catalog),
- validate the 1M scale envelope (open < 10 s, search-ready < 20 s, selective queries fast),
- upgrade drill from 0.12 data, soak and crash-loop testing,
- publish the rc as a GitHub prerelease, then 1.0 after a bake.

## After 1.0

Priorities, in the order we currently intend to explore them:

1. **MCP resources + Markdown vault interop** -- browse memories as resources and
   import/export Obsidian/Basic Memory-style folders.
2. **ANN vector index** -- keep semantic search fast at 1M nodes.
3. **Graph viewer UI** -- the interactive viewer from the separate experimental branch.
4. **Provenance v3 + optional at-rest encryption** -- writer/session/source metadata and
   passphrase-based encryption, both with migration.
5. **Container/server mode** -- run the daemon in Docker or on a home server.
6. **More embedding backends and a semantic-by-default experience.**

## Explicitly not planned

- multi-user or network-shared daemons (one OS user, one data directory),
- cloud sync,
- HTTP transport unless sandboxed/WSL agents make it necessary,
- storing secrets or whole files as memories.

## How to influence it

Open an issue with the use case, or send a memory-shaped example: what you wanted to
recall, what you tried, and what the agent did. Measured reports beat votes.
