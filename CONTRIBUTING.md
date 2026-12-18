# Contributing

Thanks for helping. This project values small, tested, honest changes.

## Setup

Requires Rust 1.90+.

```sh
git clone https://github.com/Sockney89/mementofs
cd mementofs
cargo build
```

## Before you send a change

```sh
cargo fmt --all
cargo clippy --all-targets -- -D warnings
cargo test --tests          # not --all-targets: that also runs the benchmark harness
```

Optional:

```sh
cargo check --features local-embed   # ONNX backend (needs Rust 1.88+ deps)
cargo check --features ollama
```

Windows and Linux are both supported; macOS is covered by CI. If your change touches
IPC, check both a Unix and a Windows build if you can.

## Heavy harnesses

`tests/scale.rs` (1M-node measurements) and `tests/soak.rs` are `#[ignore]`d because
they take minutes and saturate the machine. Do not run them in normal CI. Their module
docs show the commands if a change genuinely needs them.

## Frozen fixtures

`tests/fixtures/format-v2/` and `tests/fixtures/mcp-tools.json` are compatibility
guarantees. Do not regenerate them unless you are changing the format or the tool
schema on purpose, and say so in the PR:

```sh
MEMENTOFS_WRITE_FIXTURES=1 cargo test --release --test format_compat generate_format_fixtures -- --ignored --nocapture
MEMENTOFS_WRITE_FIXTURES=1 cargo test --test contract_surface mcp_tool_schemas_are_frozen
```

Review the resulting binary/text diff carefully.

## Style

- `rustfmt` defaults; no custom style.
- Keep modules focused, prefer plain data and small functions.
- Comments explain *why*, not *what*.
- No new dependency without a reason in the PR description.
- Errors are typed (`thiserror`) and user-facing messages carry a code and a hint.

## Pull requests

- One logical change per commit; imperative commit messages (`feat: ...`, `fix: ...`,
  `docs: ...`, `test: ...`, `perf: ...`, `chore: ...`).
- Update the changelog under `[Unreleased]` for user-visible changes.
- Update the README when a command or claim changes; a test enforces its links,
  subcommand coverage and release version.
- Add tests for new behavior and for fixed bugs.
- Describe the measurements, not adjectives, for performance changes.

## Security

Do not open a public issue for a vulnerability. See [SECURITY.md](SECURITY.md).

## License

Contributions are dual-licensed under MIT or Apache-2.0, matching the project.
