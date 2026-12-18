# Threat model

MementoFS is a local, single-user memory for AI agents. This document states what it
defends against and what it does not. It is a design statement, not a certification.

## Assets

- Memory contents (bodies, summaries, tags, paths) and the graph of links.
- The access metadata (timestamps, read counts) and the audit log.
- The data directory as a whole: WAL, snapshots, backups, exports.
- The user's machine and account, insofar as a compromised memory could influence an
  agent reading it.

## Actors

| Actor | Capability |
|---|---|
| Another OS user | Can run code as themselves; cannot normally read the user's profile |
| Same-user process | Full access to the user's files, memory and environment |
| Malicious MCP client | Can send arbitrary requests to the daemon over the local endpoint |
| Network attacker | Cannot reach the daemon: there is no network listener |
| Administrator / root | Full control of the machine |
| Physical attacker | Can read the disk unless it is encrypted |

## Boundaries

- **OS user boundary (trusted):** the data directory is per user; the IPC endpoint
  is a Unix socket with `0600` and a peer-uid check, or a Windows named pipe with a
  client-SID check. This is the boundary we actually defend.
- **Containment scope (guardrail):** `--scope`, `--read-only` and `--max-writes` limit
  what a well-behaved agent session does. A same-user client can choose different
  values, so they are not an authorization boundary.
- **Same-user processes (inside the boundary):** they can read the data directory,
  connect to the daemon, or attach to the process. No local design can prevent this.
- **Network (closed):** no TCP listener; only the local socket/pipe.

## What we defend against

| Threat | Mitigation |
|---|---|
| Another OS user reading/writing memories | Per-user data dir, `0600`/`0700` files, socket permissions, peer uid/SID checks |
| Remote access | No network listener |
| Torn writes / crashes | CRC-framed WAL, atomic snapshots, recovery, backups |
| Accidental corruption | Checksums, `doctor`, strict snapshot validation, read-only diagnostics |
| Malformed or hostile MCP input | Strict schemas, bounded message/frame sizes, contract validation, no panics on arbitrary bytes (property tests) |
| Runaway agent writes | Explicit contract, optional `max_nodes`/`max_wal_bytes`, read-only sessions, write budgets, scopes |
| Silent policy drift | Audit log with tool, scope, paths, outcome, client/session id |

## What we do not defend against

- A rogue process running as the same user (including a compromised agent).
- Root, administrators, or physical access.
- Disk theft without OS full-disk encryption: the live data directory is not
  encrypted at rest. Encrypted *exports* are available for copies that leave the
  machine.
- Prompt injection: a memory is text that an agent may act on. The server validates
  shape, not trustworthiness. Containment limits the damage a session can do.
- Denial of service by the same user (filling the disk, deleting the data directory).

## Data at rest

The live data directory relies on OS permissions and, optionally, OS full-disk
encryption. `mementofs export --encrypt` protects archives that leave the machine
(Argon2id + XChaCha20-Poly1305). App-level at-rest encryption is not implemented; it
would not stop a same-user process anyway, since the daemon must decrypt on request.

## Reporting

See [SECURITY.md](../SECURITY.md).
