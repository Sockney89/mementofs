# Storage formats

Frozen at 1.0. All multi-byte integers are little-endian where they are not postcard-encoded.
Payloads use [postcard](https://docs.rs/postcard) 1.x: structs are their fields in order, sequences
and strings are a varint length followed by the items/bytes, enums are a varint variant index
followed by fields, and `Option<T>` is `0` for `None` or `1` followed by `T`.

Reordering struct fields or enum variants is a breaking change. Adding fields or variants is also
breaking for readers of the same version; it requires a version bump.

## Versions

```text
WAL_VERSION      = 2
SNAPSHOT_VERSION = 2
EXPORT_VERSION   = 1   (JSONL archive)
ARCHIVE_VERSION  = 1   (encrypted archive magic)
```

From 1.0 on, readers accept every known 1.x version. Pre-1.0 formats are not migrated -- the v1
WAL layout predates the current record set -- so use `export`/`import` instead. Writers emit the
newest version. An unknown version is an `UnsupportedVersion` error; nothing is reset or guessed.

## WAL (`wal.log`)

```text
header: magic b"MEMFSWAL" (8 bytes) + version u16 LE
frame:  crc32 u32 LE   -- over the payload
        length u32 LE  -- payload bytes, at most 16 MiB
        payload        -- postcard(WalFrame)
```

`WalFrame { records: Vec<WalRecord> }`. One frame holds all records of one logical mutation, so a
frame is atomic under its checksum. A torn tail is truncated to the last valid frame.

`WalRecord` variants, in declaration order (indices are part of the format):

```rust
UpsertNode     { node: Box<MemoryNode>, explicit_edges: Vec<(String, EdgeRelation)>,
                 embedding: Option<Vec<i8>> }
DeleteNode     { id: NodeId, timestamp: i64 }
LinkNodes      { source: NodeId, target: NodeId, relation: EdgeRelation }
UnlinkNodes    { source: NodeId, target: NodeId }
UnlinkRelation { source: NodeId, target: NodeId, relation: EdgeRelation }
MarkSuperseded { old_id: NodeId, new_id: NodeId, timestamp: i64 }
TouchBatch     { touches: Vec<(NodeId, u32, i64, Option<i64>)> }
```

`UnlinkRelation` is an extension: the specification's `UnlinkNodes` cannot distinguish parallel
edges between the same pair.

## Snapshot (`snapshot.bin`)

```text
magic b"MEMFSNAP" (8) + version u16 LE + crc32 u32 LE + payload length u64 LE + payload
payload = postcard(SnapshotState)
```

```rust
SnapshotState {
    format_version: u16,
    saved_at: i64,
    store: StoreState,
    vectors: Vec<(NodeId, Vec<i8>)>,
}
StoreState {
    next_id: NodeId,
    nodes: Vec<MemoryNode>,
    edges: Vec<StateEdge>,
    pending: Vec<StatePending>,
}
StateEdge    { source: NodeId, target: NodeId, relation: EdgeRelation, origin: EdgeOrigin }
StatePending { path: String, source: NodeId, relation: EdgeRelation, origin: EdgeOrigin }
```

`EdgeOrigin` is `Explicit` (index 0) or `Wikilink` (index 1).

`MemoryNode` fields in order:

```rust
id: NodeId, path: String, title: String, summary: String, body: String,
tags: Vec<String>, ttl_tier: TtlTier, base_importance: f32,
created_at: i64, updated_at: i64, last_accessed_at: i64, access_count: u32,
expires_at: Option<i64>, superseded_by: Option<NodeId>
```

`TtlTier`: `Ephemeral` (0), `Sprint` (1), `Architectural` (2), `Permanent` (3).
`EdgeRelation`: `RelatesTo` (0), `DependsOn` (1), `Implements` (2), `Calls` (3), `Supersedes` (4).

Snapshots are written to a temporary file, fsynced and renamed. Previous generations are kept as
`snapshot.bin.1`, `.2`, ... (hard links when supported).

## JSONL export

One JSON object per line, tagged by `kind`:

```json
{"kind":"meta","format":"mementofs-export","version":1,"exported_at":0,"next_id":3}
{"kind":"node","node":{...MemoryNode as JSON...}}
{"kind":"edge","source":0,"target":1,"relation":"calls","origin":"explicit"}
{"kind":"pending","path":"/projects/a/b","source":0,"relation":"relates_to","origin":"wikilink"}
{"kind":"vector","node_id":0,"vector":[1,-2,3]}
```

JSON uses the serde names (`"sprint"`, `"depends_on"`, `"explicit"`), not the postcard indices.

## Encrypted archive

```text
magic b"MEMENTOFS-ENC-1\n" (17 bytes)
salt  16 bytes
nonce 24 bytes
ciphertext = XChaCha20-Poly1305(key, nonce, plaintext)   -- plaintext is the JSONL archive
```

The key is 32 bytes from Argon2id (default parameters) over the passphrase and salt. Losing the
passphrase loses the archive.

## Compatibility rules

- Never change the meaning of an existing field or variant index.
- Add a new version constant value for any layout change; keep a reader for old versions.
- A downgrade is not supported: export with the newer binary and import with the older one, or
  restore a backup.
- Golden fixtures live in `tests/fixtures/format-v2/` and are never regenerated casually.

## IPC (internal)

The bridge and daemon speak newline-delimited JSON-RPC over a Unix socket or Windows named pipe.
The discovery file (`daemon.json`) carries `protocol: 1`; a mismatch is reported to the client
instead of being ignored.
