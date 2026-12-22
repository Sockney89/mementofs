# Support

MementoFS is a small open-source project: support is best effort, with no SLA and no
commercial support offering.

## Where to get help

- **Docs first:** [README](README.md), [user guide](docs/user-guide.md),
  [FAQ](docs/faq.md), [troubleshooting](docs/troubleshooting.md).
- **Bug or confusing behavior:** open a GitHub issue using the bug template. Include
  `mementofs --version`, your OS, the client (OpenCode, Claude Code, ...), and
  `mementofs status --json`, `mementofs doctor --json` and the relevant
  `mementofs logs` lines.
- **Feature idea:** use the feature-request template and describe the use case, not
  just the feature.
- **Security issue:** do **not** open an issue. See [SECURITY.md](SECURITY.md).

## Before reporting

1. `mementofs status --json` -- is the daemon running, which version, any stale discovery?
2. `mementofs doctor --json` -- stop the daemon first for full integrity checks.
3. `mementofs logs --lines 100` -- the daemon log.
4. Search existing issues and the [CHANGELOG](CHANGELOG.md): it may already be fixed on
   `main`.

Redact paths, tokens and anything private from pasted output.
