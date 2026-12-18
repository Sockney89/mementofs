# Troubleshooting

## Where things live

The data directory is `--data-dir <DIR>` or `MEMENTOFS_DATA_DIR`, defaulting to the platform local
data directory:

- Windows: `%LOCALAPPDATA%\mementofs`
- Linux: `~/.local/share/mementofs`
- macOS: `~/Library/Application Support/mementofs`

```text
LOCK                     exclusive daemon lock
snapshot.bin             latest snapshot
snapshot.bin.1, .2       previous snapshots (manual recovery)
wal.log                  write-ahead log
daemon.json              discovery metadata (pid, endpoint, version, started_at)
daemon.sock              Unix IPC endpoint (Unix only)
daemon.log               daemon log (service and auto-spawned daemons)
mementofs-task.xml       Windows task definition (Windows only)
```

## Collect diagnostics first

```sh
mementofs status --json
mementofs doctor --json
mementofs logs --lines 200
```

`doctor` runs full file checks when the daemon is stopped; while it runs it reports live stats only.

## Common problems

### "another mementofs daemon owns this data directory"

Something holds `LOCK`: a daemon, `mcp --standalone`, or a crashed process that Windows/Linux has not
reaped. Check `mementofs status`; stop it with `mementofs daemon --stop`. If no process exists, the
lock file is stale and the OS lock is already released -- retry.

### `status` shows `discovery_stale: true`

`daemon.json` exists but nothing answers on the endpoint. The daemon crashed or was killed.
Start it again (`mementofs daemon` or any `mcp` client); startup overwrites the discovery file.

### "mementofs storage is poisoned"

A WAL or snapshot write failed, so the daemon refused further operations and stopped. Do not delete
the data directory. Restart it: recovery replays the WAL up to the last valid frame and truncates a
torn tail. Check disk space and `daemon.log` first.

### Corrupt snapshot

`snapshot.bin` is validated strictly and a corrupt file is a hard error, never a silent reset.

1. Stop the daemon.
2. `mementofs doctor --json` to see which files are valid.
3. Back up the whole data directory.
4. `mementofs restore-backup 1 --yes` (or another index) to restore a previous snapshot. This
   archives the current snapshot and WAL next to the data files.
5. `mementofs doctor` again, then start the daemon.

Restoring an older snapshot can lose memories newer than that backup. If you have a recent
`mementofs export`, prefer importing it into a fresh directory.

### Encrypted export/import

`--encrypt` and encrypted imports read the passphrase from `MEMENTOFS_PASSPHRASE`. A wrong
passphrase fails with "cannot decrypt the archive"; the key is derived with Argon2id, so there is
no recovery without the passphrase.

### MCP client does not see the tools

- Check the client config: OpenCode V2 uses `mcp.servers` in `opencode.json(c)`.
- Both MCP eras are supported; older clients use `initialize`, newer ones use `server/discover`.
- Verify the server independently:
  ```sh
  mementofs mcp --standalone
  mementofs call memento_overview '{}'
  ```
- Look at `daemon.log` and the client's own MCP logs.

### Tool errors

`isError: true` responses contain a JSON payload with a stable code:

- `ERR_INVALID_PATH`, `ERR_BODY_TOO_LONG`, `ERR_INVALID_SUMMARY`, ... : fix the arguments; the hint
  field says how.
- `ERR_OUT_OF_SCOPE`: the session was started with `--scope`/`MEMENTOFS_SCOPE` and the path (or a
  link/wikilink/supersedes target) is outside it. Retry inside the scope, or reconnect without it.
- `ERR_INDEX_WARMING`: the daemon is still building the search index after startup. Retry in a
  moment; `mementofs status --json` shows `index_state`.
- `ERR_WRITE`, `ERR_READ`, `ERR_LINK`, `ERR_FORGET`, `ERR_SEARCH`: a storage or graph failure; check
  `daemon.log` and `mementofs doctor`.
