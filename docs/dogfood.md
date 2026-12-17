# Dogfood notes

Goal: verify MementoFS inside a real OpenCode V2 client, not just in our own protocol tests.

## Attempt 1 -- 2026-12-17

Environment: OpenCode `v2.4.5`, Windows, MementoFS `0.6.0` debug binary.

Setup:

- Created a scratch project directory with `opencode.json` using the V2 shape
  `mcp.servers.mementofs` (`type: "local"`, command pointing at
  `mementofs --data-dir <scratch>/data mcp`).
- `opencode debug config` confirmed the project document was discovered and merged.
- `opencode mcp list` and `opencode mcp list --standalone` both printed
  "No MCP servers configured".
- `opencode mcp list --standalone --print-logs --log-level debug` showed the private server booting
  in the scratch directory ("location services booted") but still listed no servers.
- Afterwards, a MementoFS daemon was in fact running against the scratch data directory
  (`mementofs status` showed pid, version and uptime). So OpenCode did launch the MCP bridge at
  some point, even though the list command showed nothing.

What this proves: the project config syntax is accepted and the server command is executed.
What it does not prove: that the MCP handshake and tool calls complete from OpenCode's side.
No interactive session was run, because that would require a model prompt.

## Full dogfood checklist for the next pass

1. Open the scratch project in the OpenCode TUI (or `opencode run` with a cheap model and a
   throwaway session).
2. Confirm `/mcps` shows `mementofs` as connected.
3. Ask the agent to call `memento_overview`, `memento_search`, `memento_write`, `memento_read`,
   `memento_link` and `memento_forget`.
4. Inspect `data/daemon.log` and `mementofs status --json` (node count should grow).
5. Restart the daemon and confirm the memories survive.
6. `mementofs daemon --stop` and confirm OpenCode reconnects or reports the server as stopped.

Record latency, token usage of the tool schemas, and any schema/UX friction here.
