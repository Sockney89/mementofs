# Installing MementoFS

## Prebuilt binaries

Download the archive for your platform from
[GitHub Releases](https://github.com/Sockney89/mementofs/releases):

| Platform | Archive |
|---|---|
| Windows x86_64 | `mementofs-vX.Y.Z-x86_64-pc-windows-msvc.zip` |
| Linux x86_64 | `mementofs-vX.Y.Z-x86_64-unknown-linux-gnu.tar.gz` |
| macOS Apple Silicon | `mementofs-vX.Y.Z-aarch64-apple-darwin.tar.gz` |
| macOS Intel | `mementofs-vX.Y.Z-x86_64-apple-darwin.tar.gz` |

Unpack it and put `mementofs` on your `PATH`.

Prebuilt binaries use the default feature set: lexical search, the daemon, MCP,
CLI, containment and lifecycle tools. Semantic backends are compile-time features,
so build from source if you want ONNX or Ollama embeddings.

## Verify a download

Every release publishes `SHA256SUMS` and a build-provenance attestation:

```sh
# checksum
sha256sum -c SHA256SUMS --ignore-missing      # or: Get-FileHash
# provenance (GitHub CLI)
gh attestation verify mementofs-vX.Y.Z-x86_64-pc-windows-msvc.zip --repo Sockney89/mementofs
```

Binaries are not code-signed. Windows SmartScreen and macOS Gatekeeper may warn on
first run; use "More info -> Run anyway" / `xattr -d com.apple.quarantine` only after
the checks above pass.

## Code signing

The binaries are not code-signed or notarized. This is a deliberate 1.0 decision:
MementoFS is distributed through GitHub with `SHA256SUMS` and build-provenance
attestations, which verify integrity and origin without a paid certificate.
Signing mainly improves OS-level first-run UX, not the actual security guarantee.

Revisit the decision if:

- users report macOS/Windows download friction,
- a free open-source signing route becomes available (for example SignPath), or
- an Apple Developer account or Windows signing certificate is obtained.

A signed release would still keep the checksums and attestations.

## From source

Requires Rust 1.90+.

```sh
git clone https://github.com/Sockney89/mementofs
cd mementofs
cargo install --path .

# Semantic backends (optional):
cargo install --path . --features local-embed   # ONNX, model downloaded on first use
cargo install --path . --features ollama        # Ollama HTTP backend
```

## Package managers (prepared, not yet submitted)

- **Scoop:** [`packaging/scoop/mementofs.json`](../packaging/scoop/mementofs.json)
- **Homebrew:** [`packaging/homebrew/mementofs.rb`](../packaging/homebrew/mementofs.rb)
- **winget:** procedure in [`packaging/winget/README.md`](../packaging/winget/README.md)

These are maintained per release and submitted after 1.0.

## First run

```sh
mementofs status
mementofs service install     # optional always-on daemon (per-user)
mementofs init               # OpenCode + AGENTS.md snippets
```

Data lives in `--data-dir` or `MEMENTOFS_DATA_DIR`, defaulting to the platform local
data directory. See the [README](../README.md) and the
[user guide](user-guide.md).
