//! MCP server over JSON-RPC 2.0: handshake, tool catalog and the six
//! `memento_*` tools.
//!
//! The same handler serves the daemon (over IPC) and `--standalone` mode
//! (over stdio). Messages are handled synchronously against a shared
//! [`PersistentStore`]; the transport loop lives in `daemon.rs` / `cli.rs`.

use std::sync::Arc;

use parking_lot::Mutex;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::contract::{WriteInput, extract_wikilinks};
use crate::index::search::SearchQuery;
use crate::model::{EdgeRelation, TtlTier};
use crate::scope::Scope;
use crate::storage::{PersistentError, PersistentStore};
use crate::store::{ReadOutcome, WriteError};

/// The daemon's authoritative store, shared by every IPC session.
pub type SharedStore = Arc<Mutex<PersistentStore>>;

const SUPPORTED_PROTOCOL_VERSIONS: [&str; 4] =
    ["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"];
const LATEST_PROTOCOL_VERSION: &str = "2025-11-25";

/// Stateless MCP revision (no initialize handshake, per-request `_meta`).
const MODERN_PROTOCOL_VERSION: &str = "2026-07-28";
const META_PROTOCOL_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
const META_SERVER_INFO: &str = "io.modelcontextprotocol/serverInfo";
const CACHE_TTL_MS: u64 = 60_000;
const CACHE_SCOPE: &str = "private";

const INSTRUCTIONS: &str = "MementoFS is a shared cross-project memory. \
Call memento_overview or memento_search before re-reading repositories, follow scent links \
with memento_read, and record durable decisions with memento_write.";

/// Per-connection MCP session state.
#[derive(Debug, Default)]
pub struct Session {
    pub initialized: bool,
    /// Optional containment prefix for this connection.
    pub scope: Option<Scope>,
    /// Reject all mutating tools.
    pub read_only: bool,
    /// Optional remaining write allowance for this connection.
    pub write_budget: Option<WriteBudget>,
    /// Client name reported by the initialize handshake (legacy era).
    pub client: Option<String>,
}

/// Successful mutating calls still allowed in a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WriteBudget {
    pub limit: u32,
    pub remaining: u32,
}

/// Initial policy for a new connection.
#[derive(Debug, Clone, Default)]
pub struct SessionPolicy {
    pub scope: Option<Scope>,
    pub read_only: bool,
    pub max_writes: Option<u32>,
}

impl SessionPolicy {
    pub fn into_session(self) -> Session {
        let write_budget = self.max_writes.map(|limit| WriteBudget {
            limit,
            remaining: limit,
        });
        Session {
            initialized: false,
            scope: self.scope,
            read_only: self.read_only,
            write_budget,
            client: None,
        }
    }
}

impl Session {
    /// Spend one unit of the write budget, if any.
    fn consume_write(&mut self) {
        if let Some(budget) = &mut self.write_budget {
            budget.remaining = budget.remaining.saturating_sub(1);
        }
    }

    /// Apply a `mementofs/scope` policy message.
    pub fn apply_policy(&mut self, params: &Value) -> Result<(), crate::scope::ScopeError> {
        self.scope = match params.get("scope").and_then(Value::as_str) {
            Some(value) => Some(Scope::parse(value)?),
            None => None,
        };
        self.read_only = params
            .get("read_only")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        self.write_budget = params
            .get("max_writes")
            .and_then(Value::as_u64)
            .map(|limit| {
                let limit = limit.min(u32::MAX as u64) as u32;
                WriteBudget {
                    limit,
                    remaining: limit,
                }
            });
        Ok(())
    }
}

/// Handle one JSON-RPC message. Returns the reply, or `None` for notifications.
pub fn handle_message(
    session: &mut Session,
    store: &SharedStore,
    message: Value,
    now: i64,
) -> Option<Value> {
    let Some(object) = message.as_object() else {
        return Some(error_reply(Value::Null, -32600, "Invalid Request"));
    };
    if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Some(error_reply(Value::Null, -32600, "Invalid Request"));
    }
    let id = object.get("id").cloned();
    let Some(method) = object.get("method").and_then(Value::as_str) else {
        return Some(error_reply(Value::Null, -32600, "Invalid Request"));
    };

    // Notifications never receive a response.
    let id = id?;
    let params = object.get("params").cloned().unwrap_or(Value::Null);

    // Discovery is modern-only but answered leniently: a stdio probe without
    // `_meta` must still learn whether this server speaks the modern era.
    if method == "server/discover" {
        return Some(reply(id, discover_result()));
    }

    if let Some(version) = modern_version(&params) {
        if version != MODERN_PROTOCOL_VERSION {
            return Some(unsupported_version_error(id, version));
        }
        return Some(match method {
            "tools/list" => reply(
                id,
                complete(json!({
                    "tools": tool_definitions(),
                    "ttlMs": CACHE_TTL_MS,
                    "cacheScope": CACHE_SCOPE
                })),
            ),
            "tools/call" => call_tool_message(store, id, &params, now, true, session),
            _ => error_reply(id, -32601, "Method not found"),
        });
    }

    // Legacy era: initialize handshake, then session-scoped calls.
    match method {
        "initialize" => {
            session.initialized = true;
            session.client = params
                .get("clientInfo")
                .and_then(|info| info.get("name"))
                .and_then(Value::as_str)
                .map(str::to_string);
            Some(reply(id, initialize_result(&params)))
        }
        "ping" => Some(reply(id, json!({}))),
        "tools/list" => {
            if !session.initialized {
                return Some(error_reply(id, -32002, "Server not initialized"));
            }
            Some(reply(id, json!({ "tools": tool_definitions() })))
        }
        "tools/call" => {
            if !session.initialized {
                return Some(error_reply(id, -32002, "Server not initialized"));
            }
            Some(call_tool_message(store, id, &params, now, false, session))
        }
        _ => Some(error_reply(id, -32601, "Method not found")),
    }
}

fn modern_version(params: &Value) -> Option<&str> {
    params.get("_meta")?.get(META_PROTOCOL_VERSION)?.as_str()
}

fn server_meta() -> Value {
    json!({
        META_SERVER_INFO: { "name": "mementofs", "version": env!("CARGO_PKG_VERSION") }
    })
}

/// Add the fields every modern (2026-07-28) result must carry.
fn complete(mut result: Value) -> Value {
    result["resultType"] = json!("complete");
    result["_meta"] = server_meta();
    result
}

fn discover_result() -> Value {
    complete(json!({
        "supportedVersions": [MODERN_PROTOCOL_VERSION],
        "capabilities": { "tools": {} },
        "instructions": INSTRUCTIONS,
        "ttlMs": CACHE_TTL_MS,
        "cacheScope": CACHE_SCOPE
    }))
}

fn unsupported_version_error(id: Value, requested: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": -32022,
            "message": "Unsupported protocol version",
            "data": { "supported": [MODERN_PROTOCOL_VERSION], "requested": requested }
        }
    })
}

fn initialize_result(params: &Value) -> Value {
    let requested = params
        .get("protocolVersion")
        .and_then(Value::as_str)
        .unwrap_or("");
    let version = if SUPPORTED_PROTOCOL_VERSIONS.contains(&requested) {
        requested
    } else {
        LATEST_PROTOCOL_VERSION
    };
    json!({
        "protocolVersion": version,
        "capabilities": { "tools": {} },
        "serverInfo": { "name": "mementofs", "version": env!("CARGO_PKG_VERSION") },
        "instructions": INSTRUCTIONS
    })
}

fn call_tool_message(
    store: &SharedStore,
    id: Value,
    params: &Value,
    now: i64,
    modern: bool,
    session: &mut Session,
) -> Value {
    let Some(name) = params.get("name").and_then(Value::as_str) else {
        return error_reply(id, -32602, "Invalid params: missing tool name");
    };
    let arguments = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));

    let finish = |result: Value| if modern { complete(result) } else { result };

    match call_tool(store, name, &arguments, now, session) {
        Ok(text) => reply(
            id,
            finish(json!({ "content": [{ "type": "text", "text": text }] })),
        ),
        Err(ToolFailure::Params(message)) => error_reply(id, -32602, &message),
        Err(ToolFailure::Tool(text)) => reply(
            id,
            finish(json!({
                "content": [{ "type": "text", "text": text }],
                "isError": true
            })),
        ),
    }
}

enum ToolFailure {
    /// Malformed tool arguments or unknown tool: JSON-RPC invalid params.
    Params(String),
    /// The tool ran and failed: MCP `isError: true` result.
    Tool(String),
}

fn call_tool(
    store: &SharedStore,
    name: &str,
    arguments: &Value,
    now: i64,
    session: &mut Session,
) -> Result<String, ToolFailure> {
    let scope = session.scope.clone();
    let scope = scope.as_ref();
    let mutating = matches!(name, "memento_write" | "memento_link" | "memento_forget");
    if mutating {
        if session.read_only {
            return Err(ToolFailure::Tool(
                json!({
                    "code": "ERR_READ_ONLY",
                    "message": "this session is read-only"
                })
                .to_string(),
            ));
        }
        if let Some(budget) = &session.write_budget
            && budget.remaining == 0
        {
            return Err(ToolFailure::Tool(
                json!({
                    "code": "ERR_WRITE_BUDGET_EXHAUSTED",
                    "message": "the session write budget is exhausted",
                    "limit": budget.limit,
                    "remaining": 0
                })
                .to_string(),
            ));
        }
    }

    match name {
        "memento_overview" => {
            #[derive(Deserialize, Default)]
            #[serde(default, deny_unknown_fields)]
            struct Args {
                path_prefix: Option<String>,
                max_tags: Option<usize>,
            }
            let args: Args = parse_arguments(arguments)?;
            let prefix = resolve_prefix(scope, args.path_prefix.as_deref())?;
            let mut guard = store.lock();
            let overview = guard.overview(prefix.as_deref(), args.max_tags.unwrap_or(30), now);
            Ok(to_json(&overview))
        }
        "memento_search" => {
            let mut query: SearchQuery = parse_arguments(arguments)?;
            query.path_prefix = resolve_prefix(scope, query.path_prefix.as_deref())?;
            let guard = store.lock();
            let hits = guard.search(&query, now).map_err(|error| {
                let code = match error {
                    crate::index::search::SearchError::Warming => "ERR_INDEX_WARMING",
                    _ => "ERR_SEARCH",
                };
                ToolFailure::Tool(json!({ "code": code, "message": error.to_string() }).to_string())
            })?;
            Ok(to_json(&hits))
        }
        "memento_read" => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Args {
                paths: Vec<String>,
            }
            let args: Args = parse_arguments(arguments)?;
            if args.paths.is_empty() || args.paths.len() > 5 {
                return Err(ToolFailure::Params(
                    "paths must contain between 1 and 5 entries".to_string(),
                ));
            }
            let path_refs: Vec<&str> = args.paths.iter().map(String::as_str).collect();
            require_paths(scope, &path_refs)?;
            let mut guard = store.lock();
            let outcomes = guard
                .read_scoped(&args.paths, now, scope)
                .map_err(|error| {
                    ToolFailure::Tool(
                        json!({ "code": "ERR_READ", "message": error.to_string() }).to_string(),
                    )
                })?;
            Ok(outcomes
                .iter()
                .map(render_read_outcome)
                .collect::<Vec<_>>()
                .join("\n\n---\n\n"))
        }
        "memento_write" => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct LinkArg {
                target_path: String,
                relation: EdgeRelation,
            }
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Args {
                path: String,
                title: String,
                summary: String,
                body: String,
                tags: Vec<String>,
                ttl_tier: Option<TtlTier>,
                importance: Option<f32>,
                links: Option<Vec<LinkArg>>,
                supersedes_path: Option<String>,
            }
            let args: Args = parse_arguments(arguments)?;
            let input = WriteInput {
                path: args.path,
                title: args.title,
                summary: args.summary,
                body: args.body,
                tags: args.tags,
                ttl_tier: args.ttl_tier,
                importance: args.importance,
                links: args
                    .links
                    .unwrap_or_default()
                    .into_iter()
                    .map(|link| (link.target_path, link.relation))
                    .collect(),
                supersedes_path: args.supersedes_path,
            };
            {
                let mut paths = vec![input.path.as_str()];
                if let Some(supersedes) = &input.supersedes_path {
                    paths.push(supersedes);
                }
                for (target, _) in &input.links {
                    paths.push(target);
                }
                let (wikilinks, _) = extract_wikilinks(&input.body);
                for link in &wikilinks {
                    paths.push(link);
                }
                require_paths(scope, &paths)?;
            }
            let mut guard = store.lock();
            match guard.write(input, now) {
                Ok(receipt) => {
                    session.consume_write();
                    Ok(to_json(&receipt))
                }
                Err(PersistentError::Write(WriteError::Contract(errors))) => {
                    Err(ToolFailure::Tool(json!({ "errors": errors }).to_string()))
                }
                Err(error) => Err(ToolFailure::Tool(
                    json!({ "code": "ERR_WRITE", "message": error.to_string() }).to_string(),
                )),
            }
        }
        "memento_link" => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Args {
                source_path: String,
                target_path: String,
                relation: EdgeRelation,
                #[serde(default)]
                remove: bool,
            }
            let args: Args = parse_arguments(arguments)?;
            require_paths(scope, &[&args.source_path, &args.target_path])?;
            let mut guard = store.lock();
            let changed = guard
                .link(
                    &args.source_path,
                    &args.target_path,
                    args.relation,
                    args.remove,
                    now,
                )
                .map_err(|error| {
                    ToolFailure::Tool(
                        json!({ "code": "ERR_LINK", "message": error.to_string() }).to_string(),
                    )
                })?;
            if changed {
                session.consume_write();
            }
            Ok(json!({ "changed": changed }).to_string())
        }
        "memento_forget" => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Args {
                path: String,
                reason: Option<String>,
            }
            let args: Args = parse_arguments(arguments)?;
            require_paths(scope, &[&args.path])?;
            let mut guard = store.lock();
            guard.forget(&args.path, now).map_err(|error| {
                ToolFailure::Tool(
                    json!({ "code": "ERR_FORGET", "message": error.to_string() }).to_string(),
                )
            })?;
            session.consume_write();
            Ok(json!({ "forgotten": args.path, "reason": args.reason }).to_string())
        }
        other => Err(ToolFailure::Params(format!("unknown tool `{other}`"))),
    }
}

fn out_of_scope(scope: &Scope, paths: &[&str]) -> ToolFailure {
    let offending: Vec<&str> = paths
        .iter()
        .copied()
        .filter(|path| !scope.contains(path))
        .collect();
    ToolFailure::Tool(
        json!({
            "code": "ERR_OUT_OF_SCOPE",
            "message": "path is outside the session scope",
            "scope": scope.as_str(),
            "paths": offending,
        })
        .to_string(),
    )
}

fn require_paths(scope: Option<&Scope>, paths: &[&str]) -> Result<(), ToolFailure> {
    match scope {
        Some(scope) if paths.iter().any(|path| !scope.contains(path)) => {
            Err(out_of_scope(scope, paths))
        }
        _ => Ok(()),
    }
}

fn resolve_prefix(
    scope: Option<&Scope>,
    requested: Option<&str>,
) -> Result<Option<String>, ToolFailure> {
    match scope {
        Some(scope) => scope.resolve_prefix(requested).map(Some).map_err(|error| {
            ToolFailure::Tool(
                json!({
                    "code": "ERR_OUT_OF_SCOPE",
                    "message": error.to_string(),
                    "scope": scope.as_str(),
                })
                .to_string(),
            )
        }),
        None => Ok(requested.map(str::to_string)),
    }
}

fn parse_arguments<T: DeserializeOwned>(arguments: &Value) -> Result<T, ToolFailure> {
    serde_json::from_value(arguments.clone())
        .map_err(|error| ToolFailure::Params(format!("invalid arguments: {error}")))
}

fn to_json<T: serde::Serialize>(value: &T) -> String {
    serde_json::to_string(value).expect("MCP payloads must serialize")
}

fn render_read_outcome(outcome: &ReadOutcome) -> String {
    match outcome {
        ReadOutcome::Found { rendered, .. } => rendered.clone(),
        ReadOutcome::NotFound { path } => format!("Path not found: `{path}`"),
        ReadOutcome::Expired { path } => format!("Path expired: `{path}`"),
    }
}

fn reply(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn error_reply(id: Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message }
    })
}

/// The six-tool MCP catalog with strict input schemas.
pub fn tool_definitions() -> Value {
    json!([
        {
            "name": "memento_overview",
            "description": "Layer 1 discovery: virtual directory tree with node counts, latest update and top tags. Does not read bodies.",
            "annotations": {
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path_prefix": { "type": "string", "maxLength": 160, "description": "Restrict the view to a virtual path namespace." },
                    "max_tags": { "type": "integer", "minimum": 0, "maximum": 100, "description": "Maximum tags in the tag cloud (default 30)." }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "memento_search",
            "description": "Layer 2 hybrid search returning ranked node headers and one-line summaries only, never bodies.",
            "annotations": {
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string" },
                    "tags_all": { "type": "array", "items": { "type": "string" } },
                    "tags_any": { "type": "array", "items": { "type": "string" } },
                    "path_prefix": { "type": "string", "maxLength": 160 },
                    "min_importance": { "type": "number", "minimum": 0, "maximum": 1 },
                    "include_superseded": { "type": "boolean" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 25 }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "memento_read",
            "description": "Read 1 to 5 atomic memory bodies with hydrated outbound and inbound Information Scent links.",
            "annotations": {
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "paths": { "type": "array", "items": { "type": "string" }, "minItems": 1, "maxItems": 5 }
                },
                "required": ["paths"],
                "additionalProperties": false
            }
        },
        {
            "name": "memento_write",
            "description": "Contract-validated upsert of one atomic memory (max 1200 characters) with tags, TTL tier and optional links.",
            "annotations": {
                "readOnlyHint": false,
                "destructiveHint": true,
                "idempotentHint": false,
                "openWorldHint": false
            },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "maxLength": 160, "description": "e.g. /projects/<repo>/<topic>/<slug>" },
                    "title": { "type": "string", "minLength": 3, "maxLength": 80 },
                    "summary": { "type": "string", "minLength": 20, "maxLength": 120 },
                    "body": { "type": "string", "minLength": 1, "maxLength": 1200 },
                    "tags": { "type": "array", "items": { "type": "string", "maxLength": 32 }, "minItems": 2, "maxItems": 8 },
                    "ttl_tier": { "type": "string", "enum": ["ephemeral", "sprint", "architectural", "permanent"] },
                    "importance": { "type": "number", "minimum": 0, "maximum": 1 },
                    "links": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "target_path": { "type": "string" },
                                "relation": { "type": "string", "enum": ["relates_to", "depends_on", "implements", "calls", "supersedes"] }
                            },
                            "required": ["target_path", "relation"],
                            "additionalProperties": false
                        }
                    },
                    "supersedes_path": { "type": "string" }
                },
                "required": ["path", "title", "summary", "body", "tags", "ttl_tier"],
                "additionalProperties": false
            }
        },
        {
            "name": "memento_link",
            "description": "Add or remove a typed graph edge between two existing virtual paths without rewriting bodies.",
            "annotations": {
                "readOnlyHint": false,
                "destructiveHint": true,
                "idempotentHint": true,
                "openWorldHint": false
            },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "source_path": { "type": "string" },
                    "target_path": { "type": "string" },
                    "relation": { "type": "string", "enum": ["relates_to", "depends_on", "implements", "calls", "supersedes"] },
                    "remove": { "type": "boolean" }
                },
                "required": ["source_path", "target_path", "relation"],
                "additionalProperties": false
            }
        },
        {
            "name": "memento_forget",
            "description": "Delete an obsolete or scratch memory by virtual path.",
            "annotations": {
                "readOnlyHint": false,
                "destructiveHint": true,
                "idempotentHint": true,
                "openWorldHint": false
            },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "reason": { "type": "string" }
                },
                "required": ["path"],
                "additionalProperties": false
            }
        }
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::StorageConfig;

    fn test_store() -> (SharedStore, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let (store, _) = PersistentStore::open(StorageConfig::new(dir.path())).unwrap();
        (Arc::new(Mutex::new(store)), dir)
    }

    fn request(id: u64, method: &str, params: Value) -> Value {
        json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
    }

    fn call(session: &mut Session, store: &SharedStore, name: &str, arguments: Value) -> Value {
        handle_message(
            session,
            store,
            request(
                10,
                "tools/call",
                json!({ "name": name, "arguments": arguments }),
            ),
            1_000,
        )
        .unwrap()
    }

    fn scoped_session(prefix: &str) -> Session {
        Session {
            initialized: true,
            scope: Some(crate::scope::Scope::parse(prefix).unwrap()),
            ..Session::default()
        }
    }

    fn note(path: &str) -> Value {
        json!({
            "path": path,
            "title": "Shared note",
            "summary": "A sufficiently long one-line summary.",
            "body": "Shared body.",
            "tags": ["demo", "scope"],
            "ttl_tier": "sprint"
        })
    }

    #[test]
    fn scope_contains_every_tool() {
        let (store, _dir) = test_store();
        let mut unscoped = Session {
            initialized: true,
            ..Session::default()
        };
        call(
            &mut unscoped,
            &store,
            "memento_write",
            note("/projects/other/x"),
        );

        let mut scoped = scoped_session("/projects/allowed");
        let allowed = call(
            &mut scoped,
            &store,
            "memento_write",
            note("/projects/allowed/a"),
        );
        assert!(allowed["result"]["isError"].is_null(), "{allowed}");

        for (tool, arguments) in [
            ("memento_write", note("/projects/other/y")),
            ("memento_read", json!({ "paths": ["/projects/other/x"] })),
            (
                "memento_link",
                json!({ "source_path": "/projects/allowed/a", "target_path": "/projects/other/x", "relation": "calls" }),
            ),
            ("memento_forget", json!({ "path": "/projects/other/x" })),
            (
                "memento_overview",
                json!({ "path_prefix": "/projects/other" }),
            ),
        ] {
            let denied = call(&mut scoped, &store, tool, arguments);
            assert_eq!(denied["result"]["isError"], true, "{tool}: {denied}");
            let text = denied["result"]["content"][0]["text"].as_str().unwrap();
            assert!(text.contains("ERR_OUT_OF_SCOPE"), "{tool}: {text}");
        }

        // Search without a prefix defaults to the scope.
        let found = call(
            &mut scoped,
            &store,
            "memento_search",
            json!({ "query": "shared" }),
        );
        let hits: Value =
            serde_json::from_str(found["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(hits.as_array().unwrap().len(), 1);
        assert_eq!(hits[0]["path"], "/projects/allowed/a");
    }

    #[test]
    fn scope_rejects_cross_scope_links_and_supersedes() {
        let (store, _dir) = test_store();
        let mut scoped = scoped_session("/projects/allowed");

        let mut body_link = note("/projects/allowed/body");
        body_link["body"] = json!("See [[/projects/other/target]].");
        let denied = call(&mut scoped, &store, "memento_write", body_link);
        assert_eq!(denied["result"]["isError"], true);
        assert!(
            denied["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("ERR_OUT_OF_SCOPE")
        );

        let mut explicit = note("/projects/allowed/explicit");
        explicit["links"] =
            json!([{ "target_path": "/projects/other/target", "relation": "calls" }]);
        let denied = call(&mut scoped, &store, "memento_write", explicit);
        assert_eq!(denied["result"]["isError"], true);

        let mut supersede = note("/projects/allowed/supersede");
        supersede["supersedes_path"] = json!("/projects/other/target");
        let denied = call(&mut scoped, &store, "memento_write", supersede);
        assert_eq!(denied["result"]["isError"], true);
    }

    #[test]
    fn initialize_negotiates_a_supported_version() {
        let (store, _dir) = test_store();
        let mut session = Session::default();
        let response = handle_message(
            &mut session,
            &store,
            request(
                1,
                "initialize",
                json!({ "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "test", "version": "0" } }),
            ),
            0,
        )
        .unwrap();
        assert_eq!(response["result"]["protocolVersion"], "2025-06-18");
        assert!(response["result"]["capabilities"]["tools"].is_object());
        assert_eq!(response["result"]["serverInfo"]["name"], "mementofs");
        assert!(session.initialized);
    }

    #[test]
    fn unknown_version_falls_back_to_latest() {
        let (store, _dir) = test_store();
        let mut session = Session::default();
        let response = handle_message(
            &mut session,
            &store,
            request(1, "initialize", json!({ "protocolVersion": "1999-01-01" })),
            0,
        )
        .unwrap();
        assert_eq!(
            response["result"]["protocolVersion"],
            LATEST_PROTOCOL_VERSION
        );
    }

    #[test]
    fn tools_are_listed_with_strict_schemas() {
        let (store, _dir) = test_store();
        let mut session = Session::default();
        handle_message(&mut session, &store, request(1, "initialize", json!({})), 0);
        let response =
            handle_message(&mut session, &store, request(2, "tools/list", json!({})), 0).unwrap();
        let tools = response["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 6);
        for tool in tools {
            assert_eq!(tool["inputSchema"]["additionalProperties"], false);
            assert!(tool["inputSchema"]["type"] == "object");
            let annotations = &tool["annotations"];
            for hint in [
                "readOnlyHint",
                "destructiveHint",
                "idempotentHint",
                "openWorldHint",
            ] {
                assert!(
                    annotations[hint].is_boolean(),
                    "{} is missing a boolean {hint}",
                    tool["name"]
                );
            }
            if annotations["readOnlyHint"] == true {
                assert_eq!(
                    annotations["destructiveHint"], false,
                    "{} is read-only but marked destructive",
                    tool["name"]
                );
            }
            // The store is local-only: no tool reaches an open world.
            assert_eq!(
                annotations["openWorldHint"], false,
                "{} must not claim an open world",
                tool["name"]
            );
        }
    }

    #[test]
    fn notifications_get_no_reply() {
        let (store, _dir) = test_store();
        let mut session = Session::default();
        let reply = handle_message(
            &mut session,
            &store,
            json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
            0,
        );
        assert!(reply.is_none());
    }

    #[test]
    fn tools_require_initialize() {
        let (store, _dir) = test_store();
        let mut session = Session::default();
        let response =
            handle_message(&mut session, &store, request(1, "tools/list", json!({})), 0).unwrap();
        assert_eq!(response["error"]["code"], -32002);
    }

    #[test]
    fn write_search_read_round_trip() {
        let (store, _dir) = test_store();
        let mut session = Session::default();
        handle_message(&mut session, &store, request(1, "initialize", json!({})), 0);

        let written = call(
            &mut session,
            &store,
            "memento_write",
            json!({
                "path": "/projects/demo/auth/jwt",
                "title": "JWT contract",
                "summary": "RS256 token contract between service A and service B.",
                "body": "Validated against [[/projects/demo/auth/jwks]].",
                "tags": ["demo", "auth"],
                "ttl_tier": "architectural"
            }),
        );
        assert!(written["result"]["isError"].is_null());
        let receipt: Value =
            serde_json::from_str(written["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(receipt["path"], "/projects/demo/auth/jwt");

        let found = call(
            &mut session,
            &store,
            "memento_search",
            json!({ "query": "jwt contract", "tags_all": ["auth"] }),
        );
        let hits: Value =
            serde_json::from_str(found["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(hits[0]["path"], "/projects/demo/auth/jwt");
        assert!(hits[0].get("body").is_none());

        let read = call(
            &mut session,
            &store,
            "memento_read",
            json!({ "paths": ["/projects/demo/auth/jwt"] }),
        );
        let text = read["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("Title: JWT contract"));
    }

    #[test]
    fn contract_errors_are_tool_errors() {
        let (store, _dir) = test_store();
        let mut session = Session::default();
        handle_message(&mut session, &store, request(1, "initialize", json!({})), 0);

        let response = call(
            &mut session,
            &store,
            "memento_write",
            json!({
                "path": "bad",
                "title": "x",
                "summary": "short",
                "body": "",
                "tags": [],
                "ttl_tier": "sprint"
            }),
        );
        assert_eq!(response["result"]["isError"], true);
        let text = response["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("ERR_INVALID_PATH"));
        assert!(text.contains("ERR_INVALID_TAGS"));
    }

    #[test]
    fn malformed_arguments_are_protocol_errors() {
        let (store, _dir) = test_store();
        let mut session = Session::default();
        handle_message(&mut session, &store, request(1, "initialize", json!({})), 0);
        let response = call(
            &mut session,
            &store,
            "memento_read",
            json!({ "paths": "not-an-array" }),
        );
        assert_eq!(response["error"]["code"], -32602);
    }

    #[test]
    fn unknown_method_and_tool_are_reported() {
        let (store, _dir) = test_store();
        let mut session = Session::default();
        handle_message(&mut session, &store, request(1, "initialize", json!({})), 0);
        let response =
            handle_message(&mut session, &store, request(2, "nope", json!({})), 0).unwrap();
        assert_eq!(response["error"]["code"], -32601);

        let response = call(&mut session, &store, "nope", json!({}));
        assert_eq!(response["error"]["code"], -32602);
    }

    fn modern_params() -> Value {
        json!({
            "_meta": {
                META_PROTOCOL_VERSION: MODERN_PROTOCOL_VERSION,
                "io.modelcontextprotocol/clientInfo": { "name": "test", "version": "0" },
                "io.modelcontextprotocol/clientCapabilities": {}
            }
        })
    }

    #[test]
    fn modern_discover_and_stateless_tools() {
        let (store, _dir) = test_store();
        let mut session = Session::default();

        let discover = handle_message(
            &mut session,
            &store,
            request(1, "server/discover", modern_params()),
            0,
        )
        .unwrap();
        assert_eq!(discover["result"]["resultType"], "complete");
        assert_eq!(
            discover["result"]["supportedVersions"][0],
            MODERN_PROTOCOL_VERSION
        );
        assert!(discover["result"]["_meta"][META_SERVER_INFO].is_object());
        assert_eq!(discover["result"]["capabilities"]["tools"], json!({}));
        assert!(discover["result"]["ttlMs"].is_number());
        assert_eq!(discover["result"]["cacheScope"], "private");

        // No initialize: modern requests are stateless.
        let list = handle_message(
            &mut session,
            &store,
            request(2, "tools/list", modern_params()),
            0,
        )
        .unwrap();
        assert_eq!(list["result"]["resultType"], "complete");
        assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 6);
        assert_eq!(list["result"]["cacheScope"], "private");
        assert!(!session.initialized);

        let mut params = modern_params();
        params["name"] = json!("memento_write");
        params["arguments"] = json!({
            "path": "/projects/demo/modern",
            "title": "Modern note",
            "summary": "A sufficiently long one-line summary.",
            "body": "body",
            "tags": ["demo", "modern"],
            "ttl_tier": "sprint"
        });
        let written =
            handle_message(&mut session, &store, request(3, "tools/call", params), 0).unwrap();
        assert_eq!(written["result"]["resultType"], "complete");
        assert!(written["result"]["isError"].is_null());
    }

    #[test]
    fn modern_unsupported_version_is_reported() {
        let (store, _dir) = test_store();
        let mut session = Session::default();
        let params = json!({ "_meta": { META_PROTOCOL_VERSION: "1900-01-01" } });
        let response =
            handle_message(&mut session, &store, request(1, "tools/list", params), 0).unwrap();
        assert_eq!(response["error"]["code"], -32022);
        assert_eq!(response["error"]["data"]["requested"], "1900-01-01");
        assert_eq!(
            response["error"]["data"]["supported"][0],
            MODERN_PROTOCOL_VERSION
        );
    }

    #[test]
    fn mixed_era_requests_coexist() {
        let (store, _dir) = test_store();
        let mut session = Session::default();
        handle_message(&mut session, &store, request(1, "initialize", json!({})), 0).unwrap();

        let modern = handle_message(
            &mut session,
            &store,
            request(2, "tools/list", modern_params()),
            0,
        )
        .unwrap();
        assert_eq!(modern["result"]["resultType"], "complete");

        let legacy =
            handle_message(&mut session, &store, request(3, "tools/list", json!({})), 0).unwrap();
        assert!(legacy["result"].get("resultType").is_none());
    }

    #[test]
    fn read_only_sessions_cannot_mutate() {
        let (store, _dir) = test_store();
        let mut session = Session {
            initialized: true,
            read_only: true,
            ..Session::default()
        };

        let denied = call(
            &mut session,
            &store,
            "memento_write",
            note("/projects/demo/a"),
        );
        assert_eq!(denied["result"]["isError"], true);
        assert!(
            denied["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("ERR_READ_ONLY")
        );

        let allowed = call(&mut session, &store, "memento_overview", json!({}));
        assert!(allowed["result"]["isError"].is_null(), "{allowed}");
    }

    #[test]
    fn write_budget_counts_only_successful_mutations() {
        let (store, _dir) = test_store();
        let mut session = Session {
            initialized: true,
            write_budget: Some(WriteBudget {
                limit: 1,
                remaining: 1,
            }),
            ..Session::default()
        };

        // A failed write does not consume the budget.
        let failed = call(&mut session, &store, "memento_write", note("bad"));
        assert_eq!(failed["result"]["isError"], true);
        assert_eq!(session.write_budget.unwrap().remaining, 1);

        let first = call(
            &mut session,
            &store,
            "memento_write",
            note("/projects/demo/a"),
        );
        assert!(first["result"]["isError"].is_null(), "{first}");
        assert_eq!(session.write_budget.unwrap().remaining, 0);

        let second = call(
            &mut session,
            &store,
            "memento_write",
            note("/projects/demo/b"),
        );
        assert_eq!(second["result"]["isError"], true);
        assert!(
            second["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("ERR_WRITE_BUDGET_EXHAUSTED")
        );
    }

    #[test]
    fn no_op_links_do_not_consume_the_write_budget() {
        let (store, _dir) = test_store();
        let mut session = Session {
            initialized: true,
            write_budget: Some(WriteBudget {
                limit: 5,
                remaining: 5,
            }),
            ..Session::default()
        };

        call(
            &mut session,
            &store,
            "memento_write",
            note("/projects/demo/a"),
        );
        call(
            &mut session,
            &store,
            "memento_write",
            note("/projects/demo/b"),
        );
        assert_eq!(session.write_budget.unwrap().remaining, 3);

        let link = json!({
            "source_path": "/projects/demo/a",
            "target_path": "/projects/demo/b",
            "relation": "calls"
        });
        call(&mut session, &store, "memento_link", link.clone());
        assert_eq!(session.write_budget.unwrap().remaining, 2);

        let repeat = call(&mut session, &store, "memento_link", link);
        assert_eq!(
            repeat["result"]["content"][0]["text"],
            r#"{"changed":false}"#
        );
        assert_eq!(
            session.write_budget.unwrap().remaining,
            2,
            "a no-op link does not spend budget"
        );
    }

    #[test]
    fn modern_tool_errors_keep_the_result_envelope() {
        let (store, _dir) = test_store();
        let mut session = Session::default();
        let mut params = modern_params();
        params["name"] = json!("memento_write");
        params["arguments"] = json!({
            "path": "bad",
            "title": "Demo",
            "summary": "A sufficiently long summary.",
            "body": "body",
            "tags": ["a", "b"],
            "ttl_tier": "sprint"
        });
        let response =
            handle_message(&mut session, &store, request(1, "tools/call", params), 0).unwrap();
        assert_eq!(response["result"]["resultType"], "complete");
        assert_eq!(response["result"]["isError"], true);
    }

    #[test]
    fn read_rejects_more_than_five_paths() {
        let (store, _dir) = test_store();
        let mut session = Session {
            initialized: true,
            ..Session::default()
        };
        let paths: Vec<String> = (0..6).map(|i| format!("/projects/demo/{i}")).collect();
        let response = call(
            &mut session,
            &store,
            "memento_read",
            json!({ "paths": paths }),
        );
        assert_eq!(response["error"]["code"], -32602);
    }

    #[test]
    fn overview_tool_returns_directories() {
        let (store, _dir) = test_store();
        let mut session = Session::default();
        handle_message(&mut session, &store, request(1, "initialize", json!({})), 0);
        call(
            &mut session,
            &store,
            "memento_write",
            json!({
                "path": "/projects/demo/a",
                "title": "Demo",
                "summary": "A sufficiently long one-line summary.",
                "body": "body",
                "tags": ["demo", "x"],
                "ttl_tier": "sprint"
            }),
        );
        let overview = call(&mut session, &store, "memento_overview", json!({}));
        let view: Value =
            serde_json::from_str(overview["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(view["total_nodes"], 1);
        assert_eq!(view["directories"][0]["path"], "/projects");
    }
}
