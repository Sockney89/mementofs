# User guide

A practical walkthrough. The [README](../README.md) is the reference; this is the
"what do I actually do" version.

## 1. Install and start

Install a binary (see [install](install.md)), then:

```sh
mementofs status                 # is the shared daemon running?
mementofs service install        # optional: start it at logon and keep it alive
```

Any command that needs the daemon starts it automatically if it is not running.

## 2. Connect your agent

For OpenCode, copy [`examples/opencode.json`](../examples/opencode.json) into your
configuration (`mcp.servers`) and [`examples/AGENTS.md`](../examples/AGENTS.md) into
the project's agent instructions. Other MCP clients point at:

```text
command: mementofs mcp
```

Prefer no MCP at all? Any agent with a shell can use `mementofs call` and the verbs.

## 3. Write your first memories

```sh
mementofs write \
  --path /projects/shop/api/checkout-contract \
  --title "Checkout API contract" \
  --summary "How the checkout service signs and validates payment callbacks." \
  --body "Callbacks are signed with HMAC-SHA256 over the raw body. The secret is rotated quarterly; old and new keys are accepted for 24h." \
  --tags shop,api,payments \
  --ttl-tier architectural
```

Rules that matter: paths are lowercase `/`-separated (`/projects/<repo>/<topic>/<slug>`),
the body is at most 1200 characters, the summary is 20-120 characters, tags are 2-8
kebab-case words, and `ttl_tier` is required (`ephemeral`, `sprint`, `architectural`,
`permanent`). Errors tell you exactly what to fix.

Use `ephemeral` for scratch context, `sprint` for the current task,
`architectural` for module/API knowledge, `permanent` for invariants.

## 4. Find things again

```sh
mementofs overview                       # directory tree + tags, no bodies
mementofs overview --prefix /projects/shop
mementofs search "payment callback" --tags-all shop
mementofs read /projects/shop/api/checkout-contract
```

Search returns headers only. Reading a memory shows its body plus the linked
memories ("scent") with their summaries, so you can decide whether to follow a link.
Agents do the same through `memento_overview`, `memento_search`, `memento_read`.

Link related memories explicitly when the relationship is real:

```sh
mementofs link /projects/shop/api/checkout-contract /projects/shop/deploy/payments --relation depends_on
```

## 5. Keep a session contained

```sh
mementofs --scope /projects/shop mcp
mementofs --scope /projects/shop search callback
mementofs --read-only call memento_overview '{}'
mementofs --max-writes 10 mcp
```

Scope limits paths; `--read-only` rejects writes; `--max-writes` caps successful
mutations per session. They are guardrails for well-behaved agents, not
authentication. The audit log records what happened.

## 6. Tidy up over time

```sh
mementofs stats --json
mementofs duplicates --clusters
mementofs unused --older-than 30
mementofs daemon --stop
mementofs doctor --json
mementofs compact --dry-run
mementofs compact --purge-expired --purge-superseded-older-than 90
```

`consolidate <path>` prints a cluster's bodies and a merge draft when duplicates exist.
Apply the draft with `mementofs call memento_write @draft.json`.

## 7. Back up and recover

```sh
mementofs daemon --stop
mementofs export --out backup.jsonl             # add --encrypt for MEMENTOFS_PASSPHRASE
mementofs import --in backup.jsonl --force      # restore into a data dir
mementofs restore-backup 1 --yes                # previous snapshot generation
```

Keep an export off the machine. See [troubleshooting](troubleshooting.md) if a
snapshot is corrupt or the store is poisoned.

## 8. Configure the daemon

Create `mementofs.toml` in the data directory (or pass `--config FILE`):

```toml
[daemon]
snapshot_backups = 3
expiry_grace_secs = 86400

[embedder]
backend = "local"
model = "all-minilm-l6-v2"
```

Inspect the effective values with `mementofs config --json`. Precedence is
CLI flag > environment > file > default.

## 9. When something is wrong

- `mementofs status --json` -- running, versions, sizes, stale discovery.
- `mementofs logs --lines 200` -- daemon log.
- `mementofs doctor --json` -- checksums and graph integrity (full checks when stopped).
- `mementofs audit` -- what the agents actually called.
- [Troubleshooting](troubleshooting.md) for recovery procedures.
