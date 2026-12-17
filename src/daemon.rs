//! Daemon lifecycle: exclusive data-directory lock, IPC accept loop, discovery
//! file and graceful shutdown.
//!
//! `serve_session` is transport-agnostic and is reused by `mcp --standalone`:
//! the daemon and standalone mode run exactly the same MCP handler.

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

use crate::ipc::{self, Endpoint, IpcListener, IpcStream};
use crate::logging;
use crate::mcp::{self, Session, SharedStore};
use crate::storage::{PersistentStore, SNAPSHOT_FILE, StorageConfig};

type BoxError = Box<dyn std::error::Error + Send + Sync>;

const DISCOVERY_FILE: &str = "daemon.json";
const LOCK_FILE: &str = "LOCK";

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
pub async fn run(data_dir: PathBuf, log_file: Option<PathBuf>) -> Result<(), BoxError> {
    match &log_file {
        Some(path) => logging::init_file(path)?,
        None => logging::init_stderr(),
    }
    ensure_data_dir(&data_dir)?;
    let _lock = DataDirLock::acquire(&data_dir)?;

    let endpoint = Endpoint::for_data_dir(&data_dir);
    let mut listener = IpcListener::bind(&endpoint).await?;
    let (store, report) = PersistentStore::open(StorageConfig::new(&data_dir))?;
    logging::log(format!(
        "mementofs daemon: listening on {} (snapshot: {}, replayed records: {}, truncated: {} bytes)",
        endpoint.describe(),
        report.snapshot_loaded,
        report.records_replayed,
        report.bytes_truncated
    ));

    let shared: SharedStore = Arc::new(Mutex::new(store));
    let shutdown = Arc::new(Notify::new());
    write_discovery(
        &data_dir,
        &Discovery {
            app: "mementofs".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            protocol: 1,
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
    let stats =
        match tokio::time::timeout(Duration::from_millis(250), request_stats(&endpoint)).await {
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

async fn request_stats(endpoint: &Endpoint) -> io::Result<Value> {
    let mut stream = ipc::connect(endpoint).await?;
    let request = json!({ "jsonrpc": "2.0", "id": 1, "method": "mementofs/stats" });
    ipc::write_message(&mut stream, &request.to_string()).await?;
    let mut reader = BufReader::new(stream);
    let line = ipc::read_message(&mut reader)
        .await?
        .ok_or_else(|| io::Error::other("daemon closed the connection"))?;
    let response: Value = serde_json::from_str(&line).map_err(io::Error::other)?;
    Ok(response.get("result").cloned().unwrap_or(Value::Null))
}

async fn handle_connection(
    stream: IpcStream,
    shared: SharedStore,
    shutdown: Arc<Notify>,
) -> io::Result<()> {
    let (reader, writer) = tokio::io::split(stream);
    serve_session(reader, writer, shared, Some(shutdown)).await
}

/// Serve one MCP session over a reader/writer pair.
///
/// Used by the daemon (over IPC) and by `mcp --standalone` (over stdio).
pub async fn serve_session<R, W>(
    reader: R,
    writer: W,
    shared: SharedStore,
    shutdown: Option<Arc<Notify>>,
) -> io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut reader = BufReader::new(reader);
    let mut writer = BufWriter::new(writer);
    let mut session = Session::default();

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
                            }
                        })
                    };
                    ipc::write_message(&mut writer, &reply.to_string()).await?;
                    continue;
                }
                _ => {}
            }
        }

        if let Some(reply) = mcp::handle_message(&mut session, &shared, message, crate::unix_now())
        {
            ipc::write_message(&mut writer, &reply.to_string()).await?;
            if shared.lock().is_poisoned() {
                if let Some(shutdown) = &shutdown {
                    shutdown.notify_one();
                }
                return Err(io::Error::other(
                    "memory store is poisoned after a storage failure",
                ));
            }
        }
    }

    Ok(())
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
            protocol: 1,
            pid: 42,
            endpoint: "unix:/tmp/x.sock".to_string(),
            started_at: 7,
        };
        write_discovery(dir.path(), &discovery).unwrap();
        assert_eq!(read_discovery(dir.path()), Some(discovery.clone()));
        remove_discovery(dir.path());
        assert!(read_discovery(dir.path()).is_none());
    }

    #[tokio::test]
    async fn stale_discovery_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        write_discovery(
            dir.path(),
            &Discovery {
                app: "mementofs".to_string(),
                version: "0.1.0".to_string(),
                protocol: 1,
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
}
