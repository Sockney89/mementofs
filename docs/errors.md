# Error codes

Frozen at 1.0. Tool failures return `isError: true` with a JSON text payload containing `code`
and a human-readable `message` (contract errors add `field` and `hint`). Protocol failures use
standard JSON-RPC errors.

## Contract errors (`memento_write`)

| Code | Meaning |
|---|---|
| `ERR_INVALID_PATH` | Path missing `/`, too long, wrong depth, illegal characters or segments |
| `ERR_BODY_TOO_LONG` | Body is empty or over 1200 characters |
| `ERR_INVALID_SUMMARY` | Summary is outside 20-120 characters or not single-line |
| `ERR_INVALID_TITLE` | Title is outside 3-80 characters or not single-line |
| `ERR_INVALID_TAGS` | Tag count not 2-8, bad characters/length, or duplicates |
| `ERR_MISSING_TTL` | `ttl_tier` was not provided |
| `ERR_INVALID_IMPORTANCE` | Importance is not a finite number in `[0, 1]` |

## Policy errors

| Code | Meaning |
|---|---|
| `ERR_OUT_OF_SCOPE` | A path, link target, wikilink target or supersede target is outside the session scope |
| `ERR_READ_ONLY` | The session is read-only and the tool mutates the graph |
| `ERR_WRITE_BUDGET_EXHAUSTED` | The session's `--max-writes` budget is used up |
| `ERR_INDEX_WARMING` | The daemon is still building the search index after startup |

## Execution errors

| Code | Meaning |
|---|---|
| `ERR_SEARCH` | Search failed (for example an embedder error) |
| `ERR_WRITE` | The write reached storage and failed |
| `ERR_READ` | The read failed |
| `ERR_LINK` | Link creation/removal failed |
| `ERR_FORGET` | Deletion failed |

## JSON-RPC protocol errors

| Code | Meaning |
|---|---|
| `-32700` | Parse error: the line was not JSON |
| `-32600` | Invalid Request: wrong envelope or missing method |
| `-32601` | Method not found (or an `initialize`/`ping` in the modern era) |
| `-32602` | Invalid params: malformed tool arguments or unknown tool |
| `-32002` | Server not initialized (legacy era, before `initialize`) |
| `-32022` | Unsupported protocol version (modern era); `data.supported` lists what the server speaks |

The source tree is scanned by a test to ensure every `ERR_*` literal appears in this document.
