# Upgrading

Forward-only upgrades are supported; downgrades are not. The formats and the compatibility rules
are in [`storage-format.md`](storage-format.md); the promise is in [`stability.md`](stability.md).

## Before you upgrade

```sh
mementofs daemon --stop
mementofs status --json          # confirm it is stopped
mementofs doctor --json         # snapshot/WAL/integrity report
mementofs export --out pre-upgrade.jsonl   # optionally --encrypt
# and/or copy the whole data directory somewhere safe
```

## Upgrade

1. Install the new binary (archive or `cargo install`).
2. Start the daemon (or let the first command start it).
3. `mementofs status --json` and `mementofs doctor --json`.
4. Spot-check: overview, a search, a read, a write.
5. The first compaction rewrites the snapshot in the new format; keep the pre-upgrade copy
   until you are satisfied.

If startup reports `UnsupportedVersion`, you are running a binary older than your data. Either
upgrade the binary or restore the backup taken with the matching version.

## Downgrade

Not supported. To move data backwards:

```sh
mementofs export --out data.jsonl         # with the newer binary
# install the older binary
mementofs import --in data.jsonl --force  # into a scratch or restored directory
```

The older binary may reject a newer archive version; then only a backup made by the older
version can be used.

## Upgrade drill record

Performed for 0.11 with the released v0.10.0 Windows binary:

1. `v0.10.0` created a memory in a scratch data directory (auto-started daemon, then stopped).
2. The 0.11 working binary opened the same directory and searched successfully.
3. `v0.10.0` was pointed at the data again and also searched successfully -- expected, because
   0.11 does not change the on-disk format version. This is *not* a downgrade guarantee; it only
   works while the format version is unchanged.
4. A future format bump is covered by the frozen-fixture test: a snapshot header patched to
   `version + 1` is rejected with `UnsupportedVersion`, never misread.

The general policy stays forward-only: back up or export before upgrading.

For the 1.0.0-rc.1 drill with v0.12.0:

1. v0.12.0 created a memory in a scratch data directory.
2. rc1 read it, exported it, and imported it into a fresh directory -- one node each time.
3. v0.12.0 could still read the rc1 data, because the on-disk format version is unchanged.
4. The frozen-format test covers the opposite case: a future version header is rejected with
   `UnsupportedVersion`, never misread.
