# Security policy

## Supported versions

Security fixes land on the latest `0.x` release until 1.0, then on the latest major
version. Old releases are not patched separately; upgrade.

## Reporting a vulnerability

Please use GitHub's private vulnerability reporting:
<https://github.com/Sockney89/mementofs/security/advisories/new>

Do not open a public issue for a suspected vulnerability.

Include: the version, platform, a minimal reproduction, and the impact you believe it
has. You will get an acknowledgement, a triage decision, and credit in the advisory
unless you prefer to stay anonymous.

## In scope

- data corruption or loss (WAL, snapshot, export/import, backup restore)
- a bypass of the per-user IPC boundary (another OS user reaching the daemon)
- path traversal or escaping the virtual path rules
- unbounded resource use from a single request (memory, disk, CPU)
- MCP/JSON parsing bugs that crash, hang or mis-dispatch
- weaknesses in archive encryption (KDF parameters, nonces, key handling)
- scope or read-only policy bypasses that cross the OS-user boundary

## Out of scope

- a malicious process running as the same OS user (it can read the data, the
  tokenless IPC and the key material available to that user)
- administrators, root, or physical access
- prompt injection or an agent writing a bad memory it is allowed to write
- denial of service by the same user (for example filling the disk)
- model quality or embedding accuracy
- vulnerabilities in third-party dependencies (report them upstream; we will
  update once a fix exists)

## What we already document

The [threat model](docs/threat-model.md) and the security section of the
[README](README.md) describe the boundary honestly: local OS permissions, peer checks,
and containment scopes are guardrails, not authentication against the same user.
