# Dogfood notes

Goal: verify MementoFS inside a real OpenCode V2 client, not just in our own protocol tests.

## Successful run -- 2026-12-17

Environment: OpenCode `v2.4.5`, Windows, MementoFS `0.6.0`.

Two independent OpenCode sessions, in different project folders:

1. **Write session** (`saved_with_memento.md`): the agent was pointed at
   `D:\opencode\purchase-rw`, a project it had never seen. It discovered the tools through Code
   Mode (`search({ namespace: "mementofs" })`), checked the store with `memento_overview`
   (`path_prefix: "/projects"`) and `memento_search` (empty at that point), read the project docs,
   then wrote **8 atomic notes** under `/projects/purchase-rw/` in one batched execute call and
   connected them with **7 typed links** (`relates_to`, `depends_on`). All writes and links
   succeeded.
2. **Read session** (`read_from_memento.md`): a completely new session in a different folder was
   asked "what do you know about the purchase-rw project?". Its first action was tool discovery,
   then `memento_search({ query: "purchase-rw", limit: 25 })`, which returned all 8 notes with
   hydrated headers and scores. It read three of them with `memento_read` and produced an accurate
   summary -- without touching the original repository.

What this validates:

- OpenCode V2 connects through `mcp.servers` and the MCP handshake works in both eras.
- The daemon really is cross-project and cross-process.
- Agents can discover the tools through Code Mode and use them without special prompting.
- The write contract produced notes good enough to summarize a project later.
- No tool errors or timeouts appeared in either transcript.

The one remaining gap is a release artifact: the run used a locally built binary.

## Earlier attempt -- OpenCode CLI listing quirk

`opencode mcp list` (shared and `--standalone`) printed "No MCP servers configured" from a scratch
project even though `opencode debug config` showed the project config loaded and a MementoFS daemon
was running afterwards. This looks like a CLI display quirk before a session starts; the
interactive run above is authoritative. Worth re-checking after an OpenCode upgrade.

## Follow-ups

- Repeat the run with a released binary (after `v0.7.0` is tagged).
- Record latency and tool-schema token usage from a longer session.
- Try a graph large enough (10k+ notes) to exercise overview/search at scale in a real agent.
