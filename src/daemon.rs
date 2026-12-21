//! Daemon lifecycle: exclusive data-directory lock, IPC accept loop, discovery
//! file and graceful shutdown.
//!
//! `serve_session` is transport-agnostic and is reused by `mcp --standalone`:
//! the daemon and standalone mode run exactly the same MCP handler.

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite, BufReader, BufWriter};
use tokio::sync::Notify;

use crate::index::search::SearchQuery;
use crate::index::vector::Embedder;
use crate::ipc::{self, Endpoint, IpcListener, IpcStream};
use crate::logging;
use crate::mcp::{self, SessionPolicy, SharedStore};
use crate::scope::Scope;
use crate::storage::{PersistentStore, SNAPSHOT_FILE, StorageConfig};
use crate::store::ReadOutcome;

type BoxError = Box<dyn std::error::Error + Send + Sync>;

const DISCOVERY_FILE: &str = "daemon.json";
const LOCK_FILE: &str = "LOCK";
/// Budget for the diagnostic stats call: the full walk costs hundreds of ms
/// at 100k+ nodes, so a tight timeout would misreport a healthy daemon.
const STATS_TIMEOUT: Duration = Duration::from_secs(2);

/// Version of the internal bridge/daemon IPC protocol.
pub const IPC_PROTOCOL_VERSION: u16 = 1;

/// Metadata for clients that want to discover the daemon without running it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Discovery {
    pub app: String,
    pub version: String,
    pub protocol: u16,
    pub pid: u32,
    pub endpoint: String,
    pub started_at: i64,
}

/// Exclusive advisory lock on a data directory, held for the process lifetime.
pub struct DataDirLock {
    _file: File,
}

impl DataDirLock {
    pub fn acquire(data_dir: &Path) -> io::Result<Self> {
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(data_dir.join(LOCK_FILE))?;
        fs4::FileExt::try_lock(&file).map_err(|_| {
            io::Error::new(
                io::ErrorKind::WouldBlock,
                "another mementofs daemon owns this data directory",
            )
        })?;
        Ok(Self { _file: file })
    }
}

/// Create the data directory with user-only permissions when it is new.
pub fn ensure_data_dir(data_dir: &Path) -> io::Result<()> {
    if !data_dir.exists() {
        fs::create_dir_all(data_dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(data_dir, fs::Permissions::from_mode(0o700))?;
        }
    }
    Ok(())
}

/// Read the discovery file, if the daemon wrote one.
pub fn read_discovery(data_dir: &Path) -> Option<Discovery> {
    let bytes = fs::read(data_dir.join(DISCOVERY_FILE)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn write_discovery(data_dir: &Path, discovery: &Discovery) -> io::Result<()> {
    let path = data_dir.join(DISCOVERY_FILE);
    let tmp = data_dir.join("daemon.json.tmp");
    let bytes = serde_json::to_vec_pretty(discovery).map_err(io::Error::other)?;

    let mut options = OpenOptions::new();
    options.create(true).write(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&tmp)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    fs::rename(&tmp, &path)?;
    Ok(())
}

fn remove_discovery(data_dir: &Path) {
    let _ = fs::remove_file(data_dir.join(DISCOVERY_FILE));
}

/// Run the daemon until SIGINT/SIGTERM or a `mementofs/shutdown` request.
pub(crate) async fn run(
    data_dir: PathBuf,
    log_file: Option<PathBuf>,
    embedder: Option<Box<dyn Embedder>>,
    file_config: crate::config::FileConfig,
) -> Result<(), BoxError> {
    match &log_file {
        Some(path) => logging::init_file(path)?,
        None => logging::init_stderr(),
    }
    ensure_data_dir(&data_dir)?;
    let _lock = DataDirLock::acquire(&data_dir)?;

    let endpoint = Endpoint::for_data_dir(&data_dir);
    let mut listener = IpcListener::bind(&endpoint).await?;
    logging::init_audit(&data_dir.join("audit.log"))?;
    let mut config = StorageConfig::new(&data_dir);
    file_config.apply(&mut config)?;
    // The daemon compacts in the background instead of inside requests.
    config.auto_compact = false;
    // And builds the lexical index in the background so startup stays fast,
    // unless the config file explicitly asks for eager indexing.
    if file_config.daemon.lazy_search.is_none() {
        config.lazy_search = true;
    }
    let (store, report) = match embedder {
        Some(embedder) => PersistentStore::open_with_embedder(config, embedder)?,
        None => PersistentStore::open(config)?,
    };
    logging::log(format!(
        "mementofs daemon: listening on {} (snapshot: {}, replayed records: {}, truncated: {} bytes)",
        endpoint.describe(),
        report.snapshot_loaded,
        report.records_replayed,
        report.bytes_truncated
    ));

    let shared: SharedStore = Arc::new(Mutex::new(store));
    let shutdown = Arc::new(Notify::new());
    spawn_index_build_if_needed(&shared);
    write_discovery(
        &data_dir,
        &Discovery {
            app: "mementofs".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            protocol: IPC_PROTOCOL_VERSION,
            pid: std::process::id(),
            endpoint: endpoint.describe(),
            started_at: crate::unix_now(),
        },
    )?;

    {
        let shutdown = shutdown.clone();
        tokio::spawn(async move {
            wait_for_shutdown_signal().await;
            shutdown.notify_one();
        });
    }

    loop {
        tokio::select! {
            _ = shutdown.notified() => break,
            accepted = listener.accept() => {
                match accepted {
                    Ok(stream) => {
                        let shared = shared.clone();
                        let shutdown = shutdown.clone();
                        tokio::spawn(async move {
                            let _ = handle_connection(stream, shared, shutdown).await;
                        });
                    }
                    Err(error) => {
                        logging::log(format!("mementofs daemon: accept failed: {error}"));
                        break;
                    }
                }
            }
        }
    }

    drop(listener);
    {
        let mut store = shared.lock();
        store.cancel_index_build();
        if let Err(error) = store.snapshot(crate::unix_now()) {
            logging::log(format!("mementofs daemon: final snapshot failed: {error}"));
        }
    }
    remove_discovery(&data_dir);
    #[cfg(unix)]
    {
        let Endpoint::Unix(path) = &endpoint;
        let _ = fs::remove_file(path);
    }
    logging::log("mementofs daemon: stopped");
    Ok(())
}

/// Ask a running daemon to snapshot and exit.
///
/// Returns only once the daemon has released the data-directory lock, so
/// maintenance commands can run immediately afterwards.
pub async fn stop(data_dir: &Path) -> Result<(), BoxError> {
    let endpoint = Endpoint::for_data_dir(data_dir);
    let mut stream = ipc::connect(&endpoint).await?;
    let request = json!({ "jsonrpc": "2.0", "id": 1, "method": "mementofs/shutdown" });
    ipc::write_message(&mut stream, &request.to_string()).await?;
    let mut reader = BufReader::new(stream);
    if let Some(line) = ipc::read_message(&mut reader).await? {
        println!("{line}");
    }

    // The reply is sent before the final snapshot; wait for the LOCK itself.
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        match DataDirLock::acquire(data_dir) {
            Ok(lock) => {
                drop(lock);
                return Ok(());
            }
            Err(_) if Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            Err(error) => return Err(error.into()),
        }
    }
}

/// Snapshot of daemon state for `mementofs status`.
pub async fn status(data_dir: &Path) -> Value {
    let endpoint = Endpoint::for_data_dir(data_dir);
    let discovery = read_discovery(data_dir);
    let stats = match tokio::time::timeout(STATS_TIMEOUT, request_stats(&endpoint, None)).await {
        Ok(Ok(stats)) => Some(stats),
        _ => None,
    };
    let uptime_secs = discovery
        .as_ref()
        .map(|discovery| crate::unix_now().saturating_sub(discovery.started_at));
    let snapshot_bytes = std::fs::metadata(data_dir.join(SNAPSHOT_FILE))
        .map(|metadata| metadata.len())
        .unwrap_or(0);
    let log_path = data_dir.join("daemon.log");

    json!({
        "running": stats.is_some(),
        "data_dir": data_dir.display().to_string(),
        "endpoint": endpoint.describe(),
        "uptime_secs": uptime_secs,
        "snapshot_bytes": snapshot_bytes,
        "data_dir_bytes": directory_bytes(data_dir),
        "log_path": log_path.display().to_string(),
        "discovery": discovery,
        "discovery_stale": discovery.is_some() && stats.is_none(),
        "stats": stats,
    })
}

/// Namespace statistics: live when the daemon answers, offline otherwise.
pub async fn stats(data_dir: &Path, prefix: Option<&str>) -> Value {
    let endpoint = Endpoint::for_data_dir(data_dir);
    let mut value =
        match tokio::time::timeout(STATS_TIMEOUT, request_stats(&endpoint, prefix)).await {
            Ok(Ok(stats)) => stats,
            _ => offline_stats(data_dir, prefix),
        };
    value["data_dir"] = json!(data_dir.display().to_string());
    value["snapshot_bytes"] = json!(
        std::fs::metadata(data_dir.join(SNAPSHOT_FILE))
            .map(|metadata| metadata.len())
            .unwrap_or(0)
    );
    value["data_dir_bytes"] = json!(directory_bytes(data_dir));
    value
}

fn offline_stats(data_dir: &Path, prefix: Option<&str>) -> Value {
    let now = crate::unix_now();
    match crate::storage::persistent::recover_in_memory(data_dir) {
        Ok(recovered) => json!({
            "running": false,
            "pid": null,
            "version": env!("CARGO_PKG_VERSION"),
            "poisoned": false,
            "wal_bytes": recovered.replay.file_len,
            "nodes": recovered.store.len(),
            "namespace": recovered.store.stats(prefix, now),
        }),
        Err(error) => json!({ "running": false, "error": error.to_string() }),
    }
}

fn directory_bytes(data_dir: &Path) -> u64 {
    std::fs::read_dir(data_dir)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .filter_map(|entry| entry.metadata().ok())
                .filter(|metadata| metadata.is_file())
                .map(|metadata| metadata.len())
                .sum()
        })
        .unwrap_or(0)
}

async fn request_stats(endpoint: &Endpoint, prefix: Option<&str>) -> io::Result<Value> {
    let mut stream = ipc::connect(endpoint).await?;
    let request = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "mementofs/stats",
        "params": { "path_prefix": prefix }
    });
    ipc::write_message(&mut stream, &request.to_string()).await?;
    let mut reader = BufReader::new(stream);
    let line = ipc::read_message(&mut reader)
        .await?
        .ok_or_else(|| io::Error::other("daemon closed the connection"))?;
    let response: Value = serde_json::from_str(&line).map_err(io::Error::other)?;
    Ok(response.get("result").cloned().unwrap_or(Value::Null))
}

/// Error returned by a graph RPC, mapped to a JSON-RPC error code.
#[derive(Debug)]
enum GraphRpcError {
    InvalidParams(String),
    Internal(String),
}

/// Handle one read-only graph RPC against the store.
///
/// This is the UI's only window into the graph: aggregates, one bounded page
/// or one node at a time, all through non-touching reads. Access counts, TTLs
/// and the WAL are never changed here.
fn graph_result(
    store: &mut PersistentStore,
    method: &str,
    params: &Value,
    now: i64,
) -> Result<Value, GraphRpcError> {
    match method {
        "mementofs/graph/level" => {
            let prefix = match params.get("path_prefix") {
                None | Some(Value::Null) => None,
                Some(Value::String(prefix)) if prefix.starts_with('/') => Some(prefix.as_str()),
                Some(_) => {
                    return Err(GraphRpcError::InvalidParams(
                        "path_prefix must be a string starting with '/'".to_string(),
                    ));
                }
            };
            let max_groups = params
                .get("max_groups")
                .and_then(Value::as_u64)
                .map_or(512, |value| value.clamp(1, 2048)) as usize;

            let mut level = store.graph_level_cached(prefix, now);
            let total = level.groups.len();
            let truncated = total.saturating_sub(max_groups);
            if truncated > 0 {
                level.groups.truncate(max_groups);
                let kept: HashSet<&str> = level
                    .groups
                    .iter()
                    .map(|group| group.path.as_str())
                    .collect();
                level
                    .edges
                    .retain(|edge| kept.contains(edge.source.as_str()));
                for edge in &mut level.edges {
                    if edge
                        .target
                        .as_deref()
                        .is_some_and(|target| !kept.contains(target))
                    {
                        edge.target = None;
                    }
                }
            }

            let mut value = serde_json::to_value(&level)
                .map_err(|error| GraphRpcError::Internal(error.to_string()))?;
            value["truncated_groups"] = json!(truncated);
            Ok(value)
        }
        "mementofs/graph/nodes" => {
            let prefix = params
                .get("path_prefix")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    GraphRpcError::InvalidParams("path_prefix is required".to_string())
                })?;
            if !prefix.starts_with('/') {
                return Err(GraphRpcError::InvalidParams(
                    "path_prefix must start with '/'".to_string(),
                ));
            }
            let limit = params
                .get("limit")
                .and_then(Value::as_u64)
                .map_or(100, |value| value.clamp(1, 500)) as usize;
            let cursor = match params.get("cursor") {
                None | Some(Value::Null) => None,
                Some(Value::String(cursor)) => Some(cursor.as_str()),
                Some(_) => {
                    return Err(GraphRpcError::InvalidParams(
                        "cursor must be a string".to_string(),
                    ));
                }
            };

            let page = store.nodes_page(prefix, cursor, limit, now);
            serde_json::to_value(&page).map_err(|error| GraphRpcError::Internal(error.to_string()))
        }
        "mementofs/graph/node" => {
            let path = params
                .get("path")
                .and_then(Value::as_str)
                .ok_or_else(|| GraphRpcError::InvalidParams("path is required".to_string()))?;

            // `peek` renders the note without touching it: no access count,
            // no TTL extension and no WAL frame.
            let outcome = store
                .peek_scoped(&[path.to_string()], now, None)
                .into_iter()
                .next();
            match outcome {
                Some(ReadOutcome::Found {
                    node_id, rendered, ..
                }) => Ok(json!({
                    "status": "found",
                    "node": store.store().node_by_id(node_id),
                    "rendered": rendered,
                })),
                Some(ReadOutcome::Expired { .. }) => Ok(json!({ "status": "expired" })),
                _ => Ok(json!({ "status": "not_found" })),
            }
        }
        "mementofs/graph/find" => {
            let text = match params.get("query") {
                None | Some(Value::Null) => None,
                Some(Value::String(text)) => Some(text.clone()),
                Some(_) => {
                    return Err(GraphRpcError::InvalidParams(
                        "query must be a string".to_string(),
                    ));
                }
            };
            let tag = match params.get("tag") {
                None | Some(Value::Null) => None,
                Some(Value::String(tag)) => Some(tag.clone()),
                Some(_) => {
                    return Err(GraphRpcError::InvalidParams(
                        "tag must be a string".to_string(),
                    ));
                }
            };
            let prefix = match params.get("path_prefix") {
                None | Some(Value::Null) => None,
                Some(Value::String(prefix)) if prefix.starts_with('/') => Some(prefix.clone()),
                Some(_) => {
                    return Err(GraphRpcError::InvalidParams(
                        "path_prefix must be a string starting with '/'".to_string(),
                    ));
                }
            };
            if text.is_none() && tag.is_none() && prefix.is_none() {
                return Err(GraphRpcError::InvalidParams(
                    "query, tag or path_prefix is required".to_string(),
                ));
            }
            let limit = params
                .get("limit")
                .and_then(Value::as_u64)
                .map_or(25, |value| value.clamp(1, 25)) as usize;

            let query = SearchQuery {
                query: text,
                tags_all: tag.into_iter().collect(),
                path_prefix: prefix,
                limit: Some(limit),
                ..SearchQuery::default()
            };
            // Search is a read-only index lookup: no node is touched.
            let hits = store
                .search(&query, now)
                .map_err(|error| GraphRpcError::Internal(error.to_string()))?;
            let nodes: Vec<Value> = hits
                .iter()
                .map(|hit| {
                    json!({
                        "id": hit.node_id,
                        "path": hit.path,
                        "title": hit.title,
                        "tags": hit.tags,
                        "ttl_tier": hit.ttl_tier,
                        "importance": hit.effective_importance,
                        "updated_at": hit.updated_at,
                        "expires_at": hit.ttl_remaining_secs
                            .map(|remaining| now.saturating_add(remaining)),
                        "superseded": hit.superseded_by.is_some(),
                    })
                })
                .collect();
            Ok(json!({ "nodes": nodes }))
        }
        _ => unreachable!("only mementofs/graph/* methods are dispatched here"),
    }
}

async fn handle_connection(
    stream: IpcStream,
    shared: SharedStore,
    shutdown: Arc<Notify>,
) -> io::Result<()> {
    let (reader, writer) = tokio::io::split(stream);
    serve_session(
        reader,
        writer,
        shared,
        Some(shutdown),
        SessionPolicy::default(),
    )
    .await
}

/// Serve one MCP session over a reader/writer pair.
///
/// Used by the daemon (over IPC) and by `mcp --standalone` (over stdio).
pub async fn serve_session<R, W>(
    reader: R,
    writer: W,
    shared: SharedStore,
    shutdown: Option<Arc<Notify>>,
    initial: SessionPolicy,
) -> io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut reader = BufReader::new(reader);
    let mut writer = BufWriter::new(writer);
    let mut session = initial.into_session();

    while let Some(line) = ipc::read_message(&mut reader).await? {
        let message: Value = match serde_json::from_str(&line) {
            Ok(message) => message,
            Err(_) => {
                let reply = json!({
                    "jsonrpc": "2.0",
                    "id": null,
                    "error": { "code": -32700, "message": "Parse error" }
                });
                ipc::write_message(&mut writer, &reply.to_string()).await?;
                continue;
            }
        };

        if let Some(method) = message.get("method").and_then(Value::as_str) {
            match method {
                "mementofs/scope" => {
                    let params = message.get("params").cloned().unwrap_or_else(|| json!({}));
                    session.apply_policy(&params).map_err(|error| {
                        io::Error::new(io::ErrorKind::InvalidInput, error.to_string())
                    })?;
                    continue;
                }
                "mementofs/shutdown" => {
                    let id = message.get("id").cloned().unwrap_or(Value::Null);
                    let reply = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": { "ok": true }
                    });
                    ipc::write_message(&mut writer, &reply.to_string()).await?;
                    if let Some(shutdown) = &shutdown {
                        shutdown.notify_one();
                    }
                    return Ok(());
                }
                "mementofs/stats" => {
                    let id = message.get("id").cloned().unwrap_or(Value::Null);
                    let prefix = message
                        .get("params")
                        .and_then(|params| params.get("path_prefix"))
                        .and_then(Value::as_str);
                    let reply = {
                        let store = shared.lock();
                        let namespace = store.store().stats(prefix, crate::unix_now());
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "running": true,
                                "pid": std::process::id(),
                                "version": env!("CARGO_PKG_VERSION"),
                                "nodes": store.store().len(),
                                "namespace": namespace,
                                "wal_bytes": store.wal_bytes(),
                                "poisoned": store.is_poisoned(),
                                "index_state": store.index_state(),
                            }
                        })
                    };
                    ipc::write_message(&mut writer, &reply.to_string()).await?;
                    continue;
                }
                "mementofs/fingerprint" => {
                    // O(1): what the viewer needs to notice a change, without
                    // the full namespace walk that stats performs.
                    let id = message.get("id").cloned().unwrap_or(Value::Null);
                    let reply = {
                        let store = shared.lock();
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "running": true,
                                "pid": std::process::id(),
                                "version": env!("CARGO_PKG_VERSION"),
                                "nodes": store.store().len(),
                                "wal_bytes": store.wal_bytes(),
                                "poisoned": store.is_poisoned(),
                                "index_state": store.index_state(),
                            }
                        })
                    };
                    ipc::write_message(&mut writer, &reply.to_string()).await?;
                    continue;
                }
                method if method.starts_with("mementofs/graph/") => {
                    let id = message.get("id").cloned().unwrap_or(Value::Null);
                    let params = message.get("params").cloned().unwrap_or_else(|| json!({}));
                    // One lock for the whole query: the fold streams over the
                    // store instead of copying it out.
                    let reply = {
                        let mut store = shared.lock();
                        match graph_result(&mut store, method, &params, crate::unix_now()) {
                            Ok(result) => {
                                json!({ "jsonrpc": "2.0", "id": id, "result": result })
                            }
                            Err(GraphRpcError::InvalidParams(message)) => json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "error": { "code": -32602, "message": message }
                            }),
                            Err(GraphRpcError::Internal(message)) => json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "error": { "code": -32000, "message": message }
                            }),
                        }
                    };
                    ipc::write_message(&mut writer, &reply.to_string()).await?;
                    continue;
                }
                _ => {}
            }
        }

        let audit = audit_target(&message);
        if let Some(reply) = mcp::handle_message(&mut session, &shared, message, crate::unix_now())
        {
            if let Some(audit) = &audit {
                let outcome = if reply.get("error").is_some() {
                    "protocol_error"
                } else if reply["result"]["isError"].as_bool() == Some(true) {
                    "tool_error"
                } else {
                    "ok"
                };
                logging::audit_tool_call(
                    session.scope.as_ref().map(Scope::as_str),
                    &audit.tool,
                    &audit.paths,
                    outcome,
                    audit.client.as_deref().or(session.client.as_deref()),
                    audit.client_session.as_deref(),
                );
            }
            ipc::write_message(&mut writer, &reply.to_string()).await?;
            if shared.lock().is_poisoned() {
                if let Some(shutdown) = &shutdown {
                    shutdown.notify_one();
                }
                return Err(io::Error::other(
                    "memory store is poisoned after a storage failure",
                ));
            }
            // Only the daemon compacts in the background; standalone keeps the
            // inline path from PersistentStore.
            if shutdown.is_some() && audit.is_some() {
                spawn_compaction_if_due(&shared, crate::unix_now());
            }
        }
    }

    Ok(())
}

struct AuditTarget {
    tool: String,
    paths: Vec<String>,
    client: Option<String>,
    client_session: Option<String>,
}

fn audit_target(message: &Value) -> Option<AuditTarget> {
    if message.get("method").and_then(Value::as_str) != Some("tools/call") {
        return None;
    }
    let params = message.get("params")?;
    let tool = params.get("name")?.as_str()?.to_string();
    let arguments = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let paths = audit_paths(&tool, &arguments);
    let meta = params.get("_meta");
    let client = meta
        .and_then(|meta| meta.get("io.modelcontextprotocol/clientInfo"))
        .and_then(|info| info.get("name"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let client_session = meta
        .and_then(|meta| meta.get("ai.opencode/sessionID"))
        .and_then(Value::as_str)
        .map(str::to_string);
    Some(AuditTarget {
        tool,
        paths,
        client,
        client_session,
    })
}

/// Path-like fields only: bodies, summaries and tags never reach the audit log.
fn audit_paths(tool: &str, arguments: &Value) -> Vec<String> {
    fn push(paths: &mut Vec<String>, value: Option<&Value>) {
        if let Some(text) = value.and_then(Value::as_str) {
            paths.push(text.to_string());
        }
    }
    fn push_list(paths: &mut Vec<String>, value: Option<&Value>) {
        if let Some(items) = value.and_then(Value::as_array) {
            for item in items {
                if let Some(text) = item.as_str() {
                    paths.push(text.to_string());
                }
            }
        }
    }

    let mut paths = Vec::new();
    match tool {
        "memento_write" => {
            push(&mut paths, arguments.get("path"));
            push(&mut paths, arguments.get("supersedes_path"));
            if let Some(links) = arguments.get("links").and_then(Value::as_array) {
                for link in links {
                    push(&mut paths, link.get("target_path"));
                }
            }
        }
        "memento_read" => push_list(&mut paths, arguments.get("paths")),
        "memento_link" => {
            push(&mut paths, arguments.get("source_path"));
            push(&mut paths, arguments.get("target_path"));
        }
        "memento_forget" => push(&mut paths, arguments.get("path")),
        "memento_search" | "memento_overview" => push(&mut paths, arguments.get("path_prefix")),
        _ => {}
    }
    paths
}

/// Kick off the background lexical-index build when the store opened lazily.
fn spawn_index_build_if_needed(shared: &SharedStore) {
    let job = { shared.lock().prepare_index_build() };
    let Some(job) = job else {
        return;
    };
    let shared = shared.clone();
    tokio::task::spawn_blocking(move || {
        let built = job.build();
        shared.lock().finish_index_build(job, built);
    });
}

/// Kick off a background compaction when thresholds are crossed.
fn spawn_compaction_if_due(shared: &SharedStore, now: i64) {
    if !shared.lock().compaction_due() {
        return;
    }
    let shared = shared.clone();
    tokio::task::spawn_blocking(move || {
        let job = { shared.lock().prepare_compaction(now) };
        let Some(job) = job else {
            return;
        };
        let result = job.write();
        let mut store = shared.lock();
        let _ = store.finish_compaction(job, result);
    });
}

async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};

        let mut terminate = signal(SignalKind::terminate()).expect("install SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = terminate.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lock_is_exclusive() {
        let dir = tempfile::tempdir().unwrap();
        let _first = DataDirLock::acquire(dir.path()).unwrap();
        let second = DataDirLock::acquire(dir.path());
        assert!(second.is_err());
    }

    #[test]
    fn discovery_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        assert!(read_discovery(dir.path()).is_none());
        let discovery = Discovery {
            app: "mementofs".to_string(),
            version: "0.1.0".to_string(),
            protocol: IPC_PROTOCOL_VERSION,
            pid: 42,
            endpoint: "unix:/tmp/x.sock".to_string(),
            started_at: 7,
        };
        write_discovery(dir.path(), &discovery).unwrap();
        assert_eq!(read_discovery(dir.path()), Some(discovery.clone()));
        remove_discovery(dir.path());
        assert!(read_discovery(dir.path()).is_none());
    }

    #[test]
    fn audit_target_extracts_client_and_session() {
        let message = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "memento_read",
                "arguments": { "paths": ["/projects/demo/a"] },
                "_meta": {
                    "io.modelcontextprotocol/clientInfo": { "name": "OpenCode", "version": "2" },
                    "ai.opencode/sessionID": "ses_123"
                }
            }
        });
        let target = audit_target(&message).unwrap();
        assert_eq!(target.tool, "memento_read");
        assert_eq!(target.paths, vec!["/projects/demo/a"]);
        assert_eq!(target.client.as_deref(), Some("OpenCode"));
        assert_eq!(target.client_session.as_deref(), Some("ses_123"));
    }

    #[tokio::test]
    async fn stale_discovery_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        write_discovery(
            dir.path(),
            &Discovery {
                app: "mementofs".to_string(),
                version: "0.1.0".to_string(),
                protocol: IPC_PROTOCOL_VERSION,
                pid: 999_999,
                endpoint: "pipe:\\\\.\\pipe\\mementofs-does-not-exist".to_string(),
                started_at: 1,
            },
        )
        .unwrap();

        let status = status(dir.path()).await;
        assert_eq!(status["running"], false);
        assert_eq!(status["discovery_stale"], true);
    }

    #[test]
    fn graph_rpcs_are_read_only() {
        use crate::contract::WriteInput;
        use crate::model::{EdgeRelation, TtlTier};

        let dir = tempfile::tempdir().unwrap();
        let (mut store, _) = PersistentStore::open(StorageConfig::new(dir.path())).unwrap();
        let now = 1_000_000;
        let input = |path: &str| {
            WriteInput::new(
                path,
                "Demo title",
                "A sufficiently long one-line summary.",
                "Body text.",
                vec!["demo".to_string(), "test".to_string()],
                TtlTier::Architectural,
            )
        };
        for path in ["/projects/a/one", "/projects/a/two", "/projects/b/one"] {
            store.write(input(path), now).unwrap();
        }
        store
            .link(
                "/projects/a/one",
                "/projects/b/one",
                EdgeRelation::RelatesTo,
                false,
                now,
            )
            .unwrap();

        let lifecycle = |store: &PersistentStore| {
            let mut rows: Vec<_> = store
                .store()
                .iter_nodes()
                .map(|node| {
                    (
                        node.path.clone(),
                        node.access_count,
                        node.last_accessed_at,
                        node.expires_at,
                    )
                })
                .collect();
            rows.sort();
            rows
        };
        let before = lifecycle(&store);
        let wal_before = store.wal_bytes();

        let level = graph_result(
            &mut store,
            "mementofs/graph/level",
            &json!({ "path_prefix": "/projects" }),
            now,
        )
        .unwrap();
        assert_eq!(level["groups"].as_array().unwrap().len(), 2);
        assert_eq!(level["edges"].as_array().unwrap().len(), 1);
        assert_eq!(level["truncated_groups"], 0);

        let page = graph_result(
            &mut store,
            "mementofs/graph/nodes",
            &json!({ "path_prefix": "/projects/a", "limit": 1 }),
            now,
        )
        .unwrap();
        assert_eq!(page["nodes"].as_array().unwrap().len(), 1);
        assert!(page["next_cursor"].is_string());

        let detail = graph_result(
            &mut store,
            "mementofs/graph/node",
            &json!({ "path": "/projects/a/one" }),
            now,
        )
        .unwrap();
        assert_eq!(detail["status"], "found");
        assert_eq!(detail["node"]["access_count"], 0);

        let missing = graph_result(
            &mut store,
            "mementofs/graph/node",
            &json!({ "path": "/projects/missing" }),
            now,
        )
        .unwrap();
        assert_eq!(missing["status"], "not_found");

        let found = graph_result(
            &mut store,
            "mementofs/graph/find",
            &json!({ "query": "demo" }),
            now,
        )
        .unwrap();
        assert!(
            !found["nodes"].as_array().unwrap().is_empty(),
            "search should find the seeded notes"
        );
        let invalid = graph_result(&mut store, "mementofs/graph/find", &json!({}), now);
        assert!(matches!(invalid, Err(GraphRpcError::InvalidParams(_))));

        // Human browsing must not move access counts, TTLs or the WAL.
        assert_eq!(lifecycle(&store), before);
        assert_eq!(store.wal_bytes(), wal_before);
    }

    #[tokio::test]
    async fn graph_rpc_round_trips_over_ipc() {
        use crate::contract::WriteInput;
        use crate::model::TtlTier;

        let dir = tempfile::tempdir().unwrap();
        let (store, _) = PersistentStore::open(StorageConfig::new(dir.path())).unwrap();
        let shared: SharedStore = Arc::new(Mutex::new(store));
        shared
            .lock()
            .write(
                WriteInput::new(
                    "/projects/a/one",
                    "Demo title",
                    "A sufficiently long one-line summary.",
                    "Body text.",
                    vec!["demo".to_string(), "test".to_string()],
                    TtlTier::Architectural,
                ),
                crate::unix_now(),
            )
            .unwrap();

        let endpoint = Endpoint::for_data_dir(dir.path());
        let mut listener = IpcListener::bind(&endpoint).await.unwrap();
        let server = tokio::spawn(async move {
            let stream = listener.accept().await.unwrap();
            handle_connection(stream, shared, Arc::new(Notify::new())).await
        });

        let mut stream = ipc::connect(&endpoint).await.unwrap();
        let request = json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "mementofs/graph/level",
            "params": { "path_prefix": "/projects" }
        });
        ipc::write_message(&mut stream, &request.to_string())
            .await
            .unwrap();
        let mut reader = BufReader::new(stream);
        let line = ipc::read_message(&mut reader).await.unwrap().unwrap();
        let reply: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(reply["id"], 7);
        assert_eq!(reply["result"]["groups"][0]["path"], "/projects/a");

        // The O(1) fingerprint the viewer polls shares the same connection.
        let request = json!({
            "jsonrpc": "2.0",
            "id": 8,
            "method": "mementofs/fingerprint",
            "params": {}
        });
        ipc::write_message(&mut reader.get_mut(), &request.to_string())
            .await
            .unwrap();
        let line = ipc::read_message(&mut reader).await.unwrap().unwrap();
        let reply: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(reply["id"], 8);
        assert_eq!(reply["result"]["nodes"], 1);
        assert!(reply["result"]["pid"].is_u64());

        // Closing the client ends the session.
        drop(reader);
        let _ = server.await.expect("server task should not panic");
    }
}
