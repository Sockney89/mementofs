# MementoFS — Technical Specification (v0.1)

## 1. Executive Summary & Core Thesis

**MementoFS** (`mementofs`) is a high-performance, local-only **Virtual In-Memory Semantic Graph Filesystem** exposed over the **Model Context Protocol (MCP)** and implemented in **Rust**.

It is purpose-built to give local AI coding agents (such as OpenCode, IDE agents, and OS-level assistants) shared, cross-project long-term memory without reading entire repositories into context or relying on cloud databases.

### Core Design Pillars
1. **Virtual Filesystem Topology:** Knowledge is addressed via normalized POSIX-like virtual paths (e.g., `/projects/service-a/auth/jwt-contract.md`), leveraging LLMs' native strength at reasoning over directory hierarchies without polluting host repositories.
2. **Strict Write-Time Contracts:** The MCP boundary enforces compaction (hard character limits), mandatory longevity classification (`ttl_tier`), and normalized tags. Verbose dumps are rejected with structured, self-correcting validation errors.
3. **Two-Tier Layered Indexing (Zero-Traversal Lookup):**
   - **Layer 1 (Registry):** Instant in-memory tag bitmaps and path-prefix trees so agents discover what exists in 50 to 150 tokens.
   - **Layer 2 (Headers & Hybrid Search):** Lexical BM25 + quantized vector search returning *only* ranked node headers and 1-line summaries (approx. 30 tokens per hit), eliminating wasteful directory walks.
4. **Annotated Graph Links ("Information Scent"):** Nodes connect via typed edges and inline `[[/virtual/path]]` wikilinks. When an agent reads a node, outbound and inbound links are dynamically hydrated from RAM with live importance scores, remaining TTL, freshness, and summaries so the agent knows whether following an edge is worth the token cost.
5. **RAM Speed + WAL Durability:** The entire graph, tag bitmaps, inverted index, and vectors live in RAM for sub-millisecond reads, backed by an append-only Write-Ahead Log (WAL) and periodic binary snapshots on disk.

---

## 2. System & Concurrency Architecture

Because a developer often runs multiple simultaneous agent sessions across different repositories (e.g., Project A and Project B open in separate OpenCode instances), MementoFS must share a single live in-memory graph safely without corrupting the WAL.

### Single-Binary, Dual-Mode Execution
`mementofs` compiles to a single Rust binary supporting two runtime modes:

1. **Daemon Mode (`mementofs daemon`):**
   - Owns the authoritative in-memory store, background embedding worker, TTL garbage collector, and exclusive file lock on the WAL/snapshot directory (`~/.local/share/mementofs/` by default, configurable via `MEMENTOFS_DATA_DIR`).
   - Listens on a local IPC endpoint (Unix Domain Socket on Linux/macOS; Named Pipe or `127.0.0.1` loopback port with local token on Windows).
2. **MCP Bridge Mode (`mementofs mcp`):**
   - Spawned directly by MCP clients (like OpenCode) over `stdio`.
   - Checks if the local daemon socket is alive; if not, spawns `mementofs daemon` in the background and waits for readiness.
   - Multiplexes MCP JSON-RPC 2.0 requests over the local IPC socket to the shared daemon.
   - Supports a `--standalone` flag for isolated single-process unit/integration testing without spawning a background daemon.

```text
+---------------------+       +---------------------+
| OpenCode (Proj A)   |       | OpenCode (Proj B)   |
+----------+----------+       +----------+----------+
           | MCP (stdio)                 | MCP (stdio)
           v                             v
+----------+----------+       +----------+----------+
|  mementofs mcp      |       |  mementofs mcp      |
+----------+----------+       +----------+----------+
           \                             /
            \   Local IPC (UDS / Pipe)  /
             v                         v
      +---------------------------------------+
      |           mementofs daemon            |
      |---------------------------------------|
      |  In-Memory Graph + Tag Bitmaps        |
      |  BM25 Inverted Index + Vector Index   |
      |  Contract Validator + Scent Hydrator  |
      +-------------------+-------------------+
                          | Sequential Append / Snapshot
                          v
      +---------------------------------------+
      |   Disk: snapshot.bin + wal.log        |
      +---------------------------------------+
```

---

## 3. Recommended Rust Crate Stack

- **Edition:** Rust 2021 or 2024 (`tokio` async runtime for IPC/MCP I/O; `parking_lot::RwLock` for fast synchronous in-memory read paths).
- **CLI & Config:** `clap` (derive), `serde`, `serde_json`, `dirs`.
- **MCP Protocol:** `rmcp` (official Rust MCP SDK) or a clean JSON-RPC 2.0 `stdio` transport layer strictly conforming to the MCP tool specification.
- **Binary Serialization & Integrity:** `postcard` or `bincode` for compact WAL/snapshot encoding + `crc32fast` for WAL frame checksums + `fs4` (or `fd-lock`) for exclusive data-dir locking.
- **Indexing & Search:**
  - `roaring` (`RoaringBitmap`) for $O(1)$ tag-set intersections.
  - Custom lightweight in-memory **BM25** inverted index (atomic notes are $\le 1200$ chars, keeping the posting lists tiny and eliminating disk-based search overhead).
  - Pluggable `Embedder` trait:
    - **Default Zero-Config Fallback:** Lexical BM25-only mode if no local embedding model is configured.
    - **Local ONNX / FastEmbed (Optional Feature `local-embed`):** `fastembed` or `ort` running a quantized 384-dimension model (e.g., `AllMiniLML6V2` or `BGESmallENV15`) quantized to `i8` vectors in RAM.
    - **Ollama Provider:** Optional local HTTP client calling `http://127.0.0.1:11434/api/embeddings` (e.g., `nomic-embed-text`).

---

## 4. Core Domain Data Structures

```rust
use serde::{Deserialize, Serialize};

pub type NodeId = u32;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TtlTier {
    /// Auto-expires after 24 hours (debugging context, active scratchpad)
    Ephemeral,
    /// Auto-expires after 14 days (current feature/sprint context)
    Sprint,
    /// Auto-expires after 180 days unless accessed (API contracts, module designs)
    Architectural,
    /// Never expires automatically (core invariants, cross-repo conventions)
    Permanent,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EdgeRelation {
    RelatesTo,
    DependsOn,
    Implements,
    Calls,
    Supersedes,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Edge {
    pub target: NodeId,
    pub relation: EdgeRelation,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryNode {
    pub id: NodeId,
    /// Normalized virtual path, e.g., "/projects/auth-svc/grpc-jwt-contract"
    pub path: String,
    /// Concise title (max 80 chars)
    pub title: String,
    /// Mandatory 1-line abstract (20..=120 chars) used in Layer 2 index & link scent
    pub summary: String,
    /// Atomic markdown content (max 1200 chars)
    pub body: String,
    /// 2..=8 normalized lowercase kebab-case tags
    pub tags: Vec<String>,
    pub ttl_tier: TtlTier,
    /// Agent-assigned base importance in [0.0, 1.0]
    pub base_importance: f32,
    pub created_at: i64,
    pub updated_at: i64,
    pub last_accessed_at: i64,
    pub access_count: u32,
    /// Unix timestamp in seconds; None if Permanent
    pub expires_at: Option<i64>,
    /// Set when a newer node supersedes this node
    pub superseded_by: Option<NodeId>,
}
```

### Memory Footprint Target
At $10^6$ nodes averaging 800 bytes of text + metadata + 384-byte `i8` quantized embedding vector, raw node storage requires approximately $1.2\text{ GB}$ of RAM, enabling sub-millisecond reads on standard developer workstations.

---

## 5. Write-Time Contracts & Validation Engine

Every call to `memento_write` MUST pass synchronous validation before mutating RAM or writing to the WAL. When validation fails, return `isError: true` in the MCP tool response with a structured error code and an explicit remediation directive so the LLM compacts its output immediately.

| Rule | Constraint | Error Code | Agent Remediation Hint |
| :--- | :--- | :--- | :--- |
| **Virtual Path** | Starts with `/`, ASCII lowercase `[a-z0-9-_./]`, depth $2 \dots 8$, max 160 chars, no trailing `/` | `ERR_INVALID_PATH` | Format path like `/projects/<repo>/<topic>/<node-slug>`. |
| **Body Length** | $1 \le \text{chars} \le 1200$ | `ERR_BODY_TOO_LONG` | Distill into atomic facts ($\le 1200$ chars) or split into 2--3 linked child nodes. |
| **Summary Length** | $20 \le \text{chars} \le 120$, single line (no `\n`) | `ERR_INVALID_SUMMARY` | Provide a dense 1-line abstract between 20 and 120 characters for index previews. |
| **Title Length** | $3 \le \text{chars} \le 80$, single line | `ERR_INVALID_TITLE` | Provide a concise title up to 80 characters. |
| **Tag Bounds** | $2 \le \text{count} \le 8$; each tag `[a-z0-9-]`, max 32 chars | `ERR_INVALID_TAGS` | Supply 2 to 8 normalized lowercase kebab-case tags (include project name tag). |
| **TTL Tier** | Required enum (`ephemeral`, `sprint`, `architectural`, `permanent`) | `ERR_MISSING_TTL` | Classify longevity explicitly using one of the four allowed `ttl_tier` values. |
| **Importance** | Optional `f32` in $[0.0, 1.0]$ (defaults by tier: `0.25`, `0.50`, `0.75`, `0.90`) | `ERR_INVALID_IMPORTANCE` | Provide a float between `0.0` and `1.0`. |

### Automatic Wikilink Extraction & Superseding
- **Inline Wikilinks:** On `memento_write`, parse `body` for `[[/path/to/target]]` patterns. If the target path exists, automatically register an outbound `EdgeRelation::RelatesTo` edge. (If the target does not exist yet, store it in an `unresolved_links: HashMap<String, SmallVec<[NodeId; 4]>>` table so the edge connects automatically when the target node is created later.)
- **Superseding Old Memories:** If `supersedes_path` is provided on `memento_write`, create an `EdgeRelation::Supersedes` edge and set `old_node.superseded_by = Some(new_node.id)`. Superseded nodes are hidden from default search results unless `include_superseded: true` is passed.

---

## 6. Two-Tier Layered Index & Scoring Formulas

### Layer 1: Registry & Topology Index (`memento_overview`)
Maintains:
1. **Tag Inverted Map:** `HashMap<String, RoaringBitmap>` mapping each tag to active `NodeId` bitmaps.
2. **Namespace Trie / Prefix Tree:** Counts active nodes and tracks latest `updated_at` per top-level and second-level directory prefix (e.g., `/projects/project-a` $\rightarrow$ 34 nodes, top tags: `["grpc", "auth", "postgres"]`).

Agents call `memento_overview` at session start (or with an optional `path_prefix`) to get a bird's-eye map in under 150 tokens without reading a single file.

### Layer 2: Hybrid Header Index (`memento_search`)
Executes in three stages:
1. **Pre-Filter ($O(1)$ Bitmap Ops):**
   - Intersect `RoaringBitmap` sets for any required `tags`.
   - Filter by `path_prefix` (via `BTreeMap::range` over `path -> NodeId`).
   - Exclude expired nodes (`expires_at <= now`) and superseded nodes (unless requested).
2. **Candidate Scoring:**
   - Compute normalized lexical BM25 score $S_{\text{lex}} \in [0, 1]$ across `title` (boost $3.0$), `tags` (boost $2.5$), `summary` (boost $2.0$), and `body` (boost $1.0$).
   - If semantic embeddings are active, compute quantized cosine similarity $S_{\text{sem}} \in [0, 1]$.
   - Compute **Effective Importance** $I_{\text{eff}}$ incorporating access reinforcement and age decay:
     $$I_{\text{eff}} = \operatorname{clamp}\left(I_{\text{base}} + 0.05 \ln(1 + C_{\text{access}}) - \lambda \Delta t_{\text{days}}, 0.0, 1.0\right)$$
     where $\lambda$ depends on `TtlTier` (`Ephemeral`: $0.15$, `Sprint`: $0.03$, `Architectural`: $0.003$, `Permanent`: $0.0$).
   - Combine into final ranking score:
     $$S_{\text{total}} = 0.45 S_{\text{sem}} + 0.35 S_{\text{lex}} + 0.20 I_{\text{eff}}$$
     *(When running in lexical-only fallback mode, redistribute weights to $0.75 S_{\text{lex}} + 0.25 I_{\text{eff}}$.)*
3. **Header-Only Projection:**
   - Return top $K$ (`default: 8`, `max: 25`) results containing **only**: `path`, `title`, `summary`, `tags`, `ttl_tier`, `effective_importance`, `updated_at`, and `edge_count`. **Never** return `body` in search results.

---

## 7. Annotated Graph Links ("Information Scent")

When an agent calls `memento_read`, MementoFS increments `access_count`, refreshes sliding TTL (extending `expires_at` by 25% of the tier's base duration up to the tier's maximum horizon), and renders the node alongside dynamically hydrated **Outbound** and **Inbound (Backlink)** edges from RAM.

### Hydrated Read Response Format
Return structured JSON or clean compact Markdown optimized for minimal token overhead:

```markdown
# [ architectural | imp: 0.91 | ttl: 178d_left | updated: 2h_ago ]
Path: /projects/service-b/auth/token-verifier
Title: Service B JWT Verification Middleware
Tags: service-b, auth, jwt, middleware
Summary: Validates incoming RS256 bearer tokens against Service A JWKS endpoint.

---
Service B verifies user tokens locally using cached RS256 public keys fetched from
[[/projects/service-a/auth/jwks-contract]]. Key rotation occurs every 12h; unknown `kid`
triggers a debounced refresh (max 1 req / 30s).

---
### Linked Memories (Information Scent)
- OUT [depends_on] -> `/projects/service-a/auth/jwks-contract` | imp: 0.95 | ttl: permanent | status: active | summary: "RS256 JWKS JSON schema, rotation schedule, and custom claims contract"
- OUT [relates_to] -> `/projects/service-b/debug/redis-key-cache-bug` | imp: 0.18 | ttl: 3h_left | status: active | summary: "Staging workaround for stale JWKS cache key prefix"
- IN  [calls]      <- `/projects/api-gateway/routing/protected-routes` | imp: 0.82 | ttl: 160d_left | status: active | summary: "Gateway header forwarding rules for Service B auth middleware"
```

If a node has `superseded_by = Some(newer_id)`, prepend a prominent warning banner pointing directly to the replacement node's path and summary.

---

## 8. Persistence Engine: Append-Only WAL + Snapshots

### Storage Directory Layout
```text
~/.local/share/mementofs/
  ├── LOCK            # Advisory OS file lock held exclusively by daemon
  ├── snapshot.bin    # Compact point-in-time binary image of Graph + Metadata + Vectors
  └── wal.log         # Append-only mutation log since last snapshot
```

### WAL Frame Format
Each WAL entry is written sequentially as a binary frame:
```text
+----------------+----------------+-------------------------------+
| crc32 (u32 LE) | len (u32 LE)   | payload (postcardWalRecord)   |
+----------------+----------------+-------------------------------+
```

### `WalRecord` Variants
```rust
#[derive(Debug, Serialize, Deserialize)]
pub enum WalRecord {
    UpsertNode {
        node: MemoryNode,
        explicit_edges: Vec<(String, EdgeRelation)>,
        embedding: Option<Vec<i8>>,
    },
    DeleteNode {
        id: NodeId,
        timestamp: i64,
    },
    LinkNodes {
        source: NodeId,
        target: NodeId,
        relation: EdgeRelation,
    },
    UnlinkNodes {
        source: NodeId,
        target: NodeId,
    },
    MarkSuperseded {
        old_id: NodeId,
        new_id: NodeId,
        timestamp: i64,
    },
    /// Flushed lazily/batched (e.g., every 30s) so reads stay lock-free and never block on disk I/O
    TouchBatch {
        touches: Vec<(NodeId, u32, i64, Option<i64>)>, // (id, new_count, accessed_at, new_expires_at)
    },
}
```

### Crash Recovery & Compaction Rules
1. **Cold Startup:**
   - Load `snapshot.bin` into RAM (if present), rebuilding BM25 and tag `RoaringBitmap` structures in memory.
   - Replay `wal.log` frame by frame, verifying `crc32`. If the final frame has a truncated length or CRC mismatch (due to an OS crash mid-write), truncate `wal.log` at the last valid offset and log a warning.
2. **Compaction Trigger:**
   - Trigger background snapshot compaction when `wal.log` exceeds $16\text{ MB}$ or $10,000$ records, and on graceful `SIGTERM`/`SIGINT` shutdown.
   - Purge any hard-expired nodes (`expires_at < now - grace_period`) during compaction.
   - Write full state to `snapshot.bin.tmp`, call `sync_all()`, atomically `rename()` over `snapshot.bin`, and truncate `wal.log` to zero bytes.

---

## 9. MCP Tool Definitions

Keep the MCP tool surface small (6 focused tools) so tool definitions consume minimal system-prompt tokens.

### 1. `memento_overview`
- **Purpose:** Layer 1 zero-traversal discovery of virtual directories, tag counts, and memory stats.
- **Inputs:**
  - `path_prefix` (`Option<String>`): Filter directory tree and tag cloud to a namespace (e.g., `"/projects/service-a"`).
  - `max_tags` (`Option<usize>`, default `30`).
- **Returns:** Directory tree summary (node counts + last updated) and top tags with document counts.

### 2. `memento_search`
- **Purpose:** Layer 2 hybrid semantic + lexical + tag search returning **headers and 1-line summaries only**.
- **Inputs:**
  - `query` (`Option<String>`): Natural language or keyword search query.
  - `tags_all` (`Option<Vec<String>>`): Must match all listed tags.
  - `tags_any` (`Option<Vec<String>>`): Must match at least one tag.
  - `path_prefix` (`Option<String>`): Restrict to virtual path prefix.
  - `min_importance` (`Option<f32>`): Filter out low-importance scratch notes.
  - `include_superseded` (`Option<bool>`, default `false`).
  - `limit` (`Option<usize>`, default `8`, max `25`).
- **Returns:** Ranked list of node headers (path, title, summary, tags, effective importance, remaining TTL, link count).

### 3. `memento_read`
- **Purpose:** Read full atomic bodies + hydrated "Information Scent" links for 1 to 5 virtual paths in a single round-trip.
- **Inputs:**
  - `paths` (`Vec<String>`, length $1 \dots 5$).
- **Returns:** Full node markdown + hydrated outbound and inbound edge metadata for each requested path.

### 4. `memento_write`
- **Purpose:** Contract-validated upsert of an atomic memory node.
- **Inputs:**
  - `path` (`String`, required)
  - `title` (`String`, required, $\le 80$ chars)
  - `summary` (`String`, required, $20 \dots 120$ chars, single line)
  - `body` (`String`, required, $\le 1200$ chars)
  - `tags` (`Vec<String>`, required, $2 \dots 8$ tags)
  - `ttl_tier` (`"ephemeral" | "sprint" | "architectural" | "permanent"`, required)
  - `importance` (`Option<f32>`, $0.0 \dots 1.0$)
  - `links` (`Option<Vec<{ target_path: String, relation: EdgeRelation }>>`)
  - `supersedes_path` (`Option<String>`): Marks an outdated node as superseded by this node.
- **Returns:** Confirmation with assigned `NodeId`, effective expiration, resolved link count, and any unresolved wikilink placeholders.

### 5. `memento_link`
- **Purpose:** Add or remove typed graph edges between existing virtual paths without rewriting node bodies.
- **Inputs:**
  - `source_path` (`String`), `target_path` (`String`), `relation` (`EdgeRelation`), `remove` (`Option<bool>`, default `false`).

### 6. `memento_forget`
- **Purpose:** Explicitly delete or expire obsolete scratchpad nodes.
- **Inputs:**
  - `path` (`String`), `reason` (`Option<String>`).

---

## 10. Phased Implementation Roadmap (For the Coding Agent)

Execute the implementation in four testable milestones, ensuring `cargo test` passes completely at the end of each phase before moving to the next.

### Milestone 1: Core Domain, Contract Validator & In-Memory Graph
- Set up Cargo project structure (`src/model.rs`, `src/contract.rs`, `src/store.rs`, `src/index/registry.rs`).
- Implement `MemoryNode`, `TtlTier`, `EdgeRelation`, wikilink parser (`[[/...]]`), and strict write-time contract validator with all structured error codes.
- Implement in-memory `MemoryStore` with virtual path mapping, unresolved forward-link table, `RoaringBitmap` tag registry, prefix directory summarizer, and hydrated "Information Scent" renderer.
- **Verification:** Unit tests covering every validation failure mode, forward-link resolution when target nodes arrive out of order, superseding behavior, and TTL expiration filtering.

### Milestone 2: WAL & Atomic Snapshot Persistence
- Implement `src/storage/wal.rs` and `src/storage/snapshot.rs` using `postcard` + `crc32fast`.
- Implement batched `TouchBatch` flushing, atomic temp-file snapshot compaction, and corrupted-tail WAL recovery.
- **Verification:** Integration tests simulating 10,000 writes, forced truncated trailing bytes in `wal.log`, cold reload verification, and snapshot compaction shrinking `wal.log` to 0 bytes.

### Milestone 3: Layer 2 Lexical BM25 & Pluggable Vector Index
- Implement `src/index/bm25.rs` (tokenizer, field-weighted term frequencies, incremental add/remove on node upsert/delete).
- Implement `src/index/vector.rs` (`Embedder` trait, `i8` scalar quantization, cosine similarity scoring, deterministic mock embedder for tests, plus optional Ollama / `fastembed` backend).
- Implement hybrid scoring formula and `memento_search` header projection.
- **Verification:** Search relevance tests verifying tag bitmap pre-filtering, field boosting, superseded node exclusion, and effective importance decay math.

### Milestone 4: Daemon IPC + MCP `stdio` Server & OpenCode Setup
- Implement `src/ipc.rs` (local Unix Domain Socket / loopback RPC) and `src/mcp.rs` exposing the 6 MCP tools with strict JSON Schemas.
- Implement auto-daemon-spawn in `mementofs mcp` plus `--standalone` mode.
- Generate sample `opencode.json` MCP server configuration and an `AGENTS.md` prompt snippet instructing agents to check `memento_overview` / `memento_search` before cross-project tasks and record architectural decisions via `memento_write`.
- **Verification:** End-to-end multi-client test spawning two concurrent `mementofs mcp` clients writing and reading cross-project linked nodes through the shared daemon in under $5\text{ ms}$.