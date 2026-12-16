//! Command-line entry point and the MCP stdio bridge / standalone server.
//!
//! ```text
//! mementofs daemon [--stop]      shared background memory daemon
//! mementofs mcp [--standalone]   MCP over stdio (bridge to the daemon, or in-process)
//! mementofs call <tool> [json]   call one MCP tool without registering a server
//! mementofs status [--json]      is the daemon running, and with what stats
//! mementofs export --out FILE    portable (optionally encrypted) JSONL archive
//! mementofs import --in FILE     import an archive into a data directory
//! mementofs doctor [--json]      verify snapshot, WAL and backups
//! mementofs restore-backup N    restore snapshot.bin.N (daemon stopped)
//! mementofs compact             purge selected memories and checkpoint the WAL
//! ```

use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command as ProcessCommand, Stdio};
use std::time::{Duration, Instant};

use clap::{Parser, Subcommand};
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};

use crate::daemon::{self, DataDirLock};
use crate::ipc::{self, Endpoint, IpcStream};
use crate::storage::{PersistentStore, StorageConfig};
use crate::{archive, maintenance};

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// Local-only in-memory semantic graph filesystem for AI agents.
#[derive(Debug, Parser)]
#[command(name = "mementofs", version, about)]
pub struct Cli {
    /// Data directory (default: platform local data dir, or MEMENTOFS_DATA_DIR).
    #[arg(long, global = true, env = "MEMENTOFS_DATA_DIR", value_name = "DIR")]
    data_dir: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run the shared memory daemon (or stop a running one).
    Daemon {
        /// Stop the running daemon instead of starting one.
        #[arg(long)]
        stop: bool,
    },
    /// Speak MCP over stdio.
    Mcp {
        /// Run in-process instead of bridging to the shared daemon.
        #[arg(long)]
        standalone: bool,
    },
    /// Call one MCP tool directly, e.g. `mementofs call memento_search '{"query":"jwt"}'`.
    Call {
        /// MCP tool name, e.g. memento_search.
        tool: String,
        /// Tool arguments as a JSON object.
        #[arg(default_value = "{}")]
        arguments: String,
    },
    /// Show whether the daemon is running and its basic stats.
    Status {
        /// Machine-readable output.
        #[arg(long)]
        json: bool,
    },
    /// Export memories to a portable JSONL archive (daemon must be stopped).
    Export {
        /// Destination file.
        #[arg(long, value_name = "FILE")]
        out: PathBuf,
        /// Encrypt with MEMENTOFS_PASSPHRASE.
        #[arg(long)]
        encrypt: bool,
    },
    /// Import a JSONL archive into a data directory.
    Import {
        /// Source archive.
        #[arg(long = "in", value_name = "FILE")]
        input: PathBuf,
        /// Overwrite a non-empty data directory.
        #[arg(long)]
        force: bool,
    },
    /// Verify snapshot, WAL and backups without modifying them.
    Doctor {
        /// Machine-readable output.
        #[arg(long)]
        json: bool,
    },
    /// Restore `snapshot.bin.<N>` (daemon must be stopped).
    RestoreBackup {
        /// Backup index: 1 is the most recent.
        index: usize,
        /// Keep the current WAL instead of archiving it.
        #[arg(long)]
        keep_wal: bool,
        /// Confirm the restore (older data may be lost).
        #[arg(long)]
        yes: bool,
    },
    /// Purge selected memories and checkpoint the WAL into a snapshot.
    Compact {
        /// Purge nodes whose TTL has elapsed.
        #[arg(long)]
        purge_expired: bool,
        /// Purge superseded nodes last updated more than DAYS ago.
        #[arg(long, value_name = "DAYS")]
        purge_superseded_older_than: Option<i64>,
        /// Show what would be purged without changing anything.
        #[arg(long)]
        dry_run: bool,
    },
}

/// Parse the CLI and run the requested command.
pub async fn run() -> Result<(), BoxError> {
    #[cfg(windows)]
    make_std_handles_non_inheritable();

    let cli = Cli::parse();
    let data_dir = resolve_data_dir(cli.data_dir)?;

    match cli.command {
        Command::Daemon { stop } => {
            if stop {
                daemon::stop(&data_dir).await?;
            } else {
                daemon::run(data_dir).await?;
            }
        }
        Command::Mcp { standalone } => {
            if standalone {
                run_standalone(data_dir).await?;
            } else {
                run_bridge(data_dir).await?;
            }
        }
        Command::Call { tool, arguments } => {
            run_call(&data_dir, &tool, &arguments).await?;
        }
        Command::Status { json } => {
            let status = daemon::status(&data_dir).await;
            print_status(&status, json);
        }
        Command::Export { out, encrypt } => run_export(&data_dir, &out, encrypt)?,
        Command::Import { input, force } => run_import(&data_dir, &input, force)?,
        Command::Doctor { json } => run_doctor(&data_dir, json).await?,
        Command::RestoreBackup {
            index,
            keep_wal,
            yes,
        } => run_restore_backup(&data_dir, index, keep_wal, yes)?,
        Command::Compact {
            purge_expired,
            purge_superseded_older_than,
            dry_run,
        } => run_compact(
            &data_dir,
            purge_expired,
            purge_superseded_older_than,
            dry_run,
        )?,
    }
    Ok(())
}

/// Windows: stop our own stdio handles from leaking into the detached daemon.
///
/// `CreateProcess` inherits every inheritable handle in the parent, including
/// the stdout pipe a caller gave us. If the daemon kept that write end open,
/// the caller would never see EOF when this process exits.
#[cfg(windows)]
fn make_std_handles_non_inheritable() {
    use std::ffi::c_void;

    unsafe extern "system" {
        fn GetStdHandle(n_std_handle: u32) -> *mut c_void;
        fn SetHandleInformation(h_object: *mut c_void, dw_mask: u32, dw_flags: u32) -> i32;
    }

    const STD_INPUT_HANDLE: u32 = 0xFFFF_FFF6; // -10
    const STD_OUTPUT_HANDLE: u32 = 0xFFFF_FFF5; // -11
    const STD_ERROR_HANDLE: u32 = 0xFFFF_FFF4; // -12
    const HANDLE_FLAG_INHERIT: u32 = 0x1;
    let invalid = usize::MAX as *mut c_void;

    for which in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        let handle = unsafe { GetStdHandle(which) };
        if handle.is_null() || handle == invalid {
            continue;
        }
        unsafe {
            SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0);
        }
    }
}

fn resolve_data_dir(flag: Option<PathBuf>) -> io::Result<PathBuf> {
    if let Some(dir) = flag {
        return Ok(dir);
    }
    dirs::data_local_dir()
        .map(|dir| dir.join("mementofs"))
        .ok_or_else(|| io::Error::other("cannot determine a local data directory; pass --data-dir"))
}

async fn run_standalone(data_dir: PathBuf) -> io::Result<()> {
    daemon::ensure_data_dir(&data_dir)?;
    let _lock = DataDirLock::acquire(&data_dir)?;
    let (store, report) =
        PersistentStore::open(StorageConfig::new(&data_dir)).map_err(io::Error::other)?;
    eprintln!(
        "mementofs mcp: standalone mode (snapshot: {}, replayed records: {})",
        report.snapshot_loaded, report.records_replayed
    );
    let shared = std::sync::Arc::new(Mutex::new(store));
    let result = daemon::serve_session(
        tokio::io::stdin(),
        tokio::io::stdout(),
        shared.clone(),
        None,
    )
    .await;
    {
        let mut store = shared.lock();
        if let Err(error) = store.snapshot(crate::unix_now()) {
            eprintln!("mementofs mcp: final snapshot failed: {error}");
        }
    }
    result
}

async fn run_bridge(data_dir: PathBuf) -> io::Result<()> {
    daemon::ensure_data_dir(&data_dir)?;
    let endpoint = Endpoint::for_data_dir(&data_dir);
    let stream = ensure_daemon(&endpoint, &data_dir).await?;
    let (reader, writer) = tokio::io::split(stream);

    let inbound = forward(tokio::io::stdin(), writer);
    let outbound = forward(reader, tokio::io::stdout());
    let mut inbound = std::pin::pin!(inbound);
    let mut outbound = std::pin::pin!(outbound);
    tokio::select! {
        result = &mut inbound => {
            result?;
            // stdin closed. Windows named pipes cannot half-close, so give the
            // daemon a moment to deliver outstanding replies and then exit.
            let _ = tokio::time::timeout(Duration::from_millis(300), &mut outbound).await;
            Ok(())
        }
        result = &mut outbound => result,
    }
}

async fn forward<R, W>(reader: R, mut writer: W) -> io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut reader = BufReader::new(reader);
    while let Some(line) = ipc::read_message(&mut reader).await? {
        ipc::write_message(&mut writer, &line).await?;
    }
    writer.shutdown().await
}

async fn ensure_daemon(endpoint: &Endpoint, data_dir: &Path) -> io::Result<IpcStream> {
    if let Ok(Ok(stream)) =
        tokio::time::timeout(Duration::from_millis(100), ipc::connect(endpoint)).await
    {
        return Ok(stream);
    }

    spawn_daemon(data_dir)?;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(Ok(stream)) =
            tokio::time::timeout(Duration::from_millis(100), ipc::connect(endpoint)).await
        {
            return Ok(stream);
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other(
                "timed out waiting for the mementofs daemon to start",
            ));
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

fn spawn_daemon(data_dir: &Path) -> io::Result<std::process::Child> {
    let executable = std::env::current_exe()?;
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(data_dir.join("daemon.log"))?;
    let mut command = ProcessCommand::new(executable);
    command
        .arg("daemon")
        .arg("--data-dir")
        .arg(data_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(log));
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command.spawn()
}

async fn run_call(data_dir: &Path, tool: &str, arguments: &str) -> Result<(), BoxError> {
    let arguments: Value = serde_json::from_str(arguments).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid JSON arguments: {error}"),
        )
    })?;
    if !arguments.is_object() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "tool arguments must be a JSON object",
        )
        .into());
    }

    daemon::ensure_data_dir(data_dir)?;
    let endpoint = Endpoint::for_data_dir(data_dir);
    let stream = ensure_daemon(&endpoint, data_dir).await?;
    let (reader, mut writer) = tokio::io::split(stream);
    let mut reader = BufReader::new(reader);

    let initialize = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": { "name": "mementofs-cli", "version": env!("CARGO_PKG_VERSION") }
        }
    });
    ipc::write_message(&mut writer, &initialize.to_string()).await?;
    read_response(&mut reader, 1).await?;

    let initialized = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
    ipc::write_message(&mut writer, &initialized.to_string()).await?;

    let call = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": { "name": tool, "arguments": arguments }
    });
    ipc::write_message(&mut writer, &call.to_string()).await?;
    let response = read_response(&mut reader, 2).await?;

    if let Some(error) = response.get("error") {
        return Err(io::Error::other(format!("MCP error: {error}")).into());
    }
    let result = &response["result"];
    let text = result["content"][0]["text"].as_str().unwrap_or("");
    println!("{text}");
    if result["isError"].as_bool() == Some(true) {
        return Err(io::Error::other("tool call reported an error").into());
    }
    Ok(())
}

fn passphrase_from_env() -> Result<String, BoxError> {
    match std::env::var("MEMENTOFS_PASSPHRASE") {
        Ok(value) if !value.is_empty() => Ok(value),
        _ => Err(
            io::Error::other("set MEMENTOFS_PASSPHRASE to encrypt or decrypt an archive").into(),
        ),
    }
}

fn run_export(data_dir: &Path, out: &Path, encrypt: bool) -> Result<(), BoxError> {
    daemon::ensure_data_dir(data_dir)?;
    let _lock = DataDirLock::acquire(data_dir)?;
    let (store, _) = PersistentStore::open(StorageConfig::new(data_dir))?;

    let state = store.store().export_state();
    let vectors = store.vector_state();
    let mut jsonl = Vec::new();
    archive::export_jsonl(&state, &vectors, crate::unix_now(), &mut jsonl)?;
    let bytes = if encrypt {
        let passphrase = passphrase_from_env()?;
        archive::encrypt_archive(&jsonl, &passphrase)?
    } else {
        jsonl
    };

    let mut tmp_name = out.as_os_str().to_os_string();
    tmp_name.push(".tmp");
    let tmp = PathBuf::from(tmp_name);
    std::fs::write(&tmp, &bytes)?;
    std::fs::rename(&tmp, out)?;

    println!(
        "{}",
        json!({
            "out": out.display().to_string(),
            "nodes": state.nodes.len(),
            "edges": state.edges.len(),
            "pending": state.pending.len(),
            "vectors": vectors.len(),
            "encrypted": encrypt,
            "bytes": bytes.len(),
        })
    );
    Ok(())
}

fn run_import(data_dir: &Path, input: &Path, force: bool) -> Result<(), BoxError> {
    let bytes = std::fs::read(input)?;
    let plaintext = if archive::is_encrypted(&bytes) {
        let passphrase = passphrase_from_env()?;
        archive::decrypt_archive(&bytes, &passphrase)?
    } else {
        bytes
    };
    let imported = archive::import_jsonl(plaintext.as_slice())?;

    daemon::ensure_data_dir(data_dir)?;
    let _lock = DataDirLock::acquire(data_dir)?;
    let (mut store, _) = PersistentStore::open(StorageConfig::new(data_dir))?;
    if !force && !store.store().is_empty() {
        return Err(
            io::Error::other("data directory is not empty; pass --force to overwrite").into(),
        );
    }

    let nodes = imported.store.nodes.len();
    let edges = imported.store.edges.len();
    let vectors = imported.vectors.len();
    store.replace_state(imported.store, imported.vectors, crate::unix_now())?;
    println!(
        "{}",
        json!({
            "imported": input.display().to_string(),
            "nodes": nodes,
            "edges": edges,
            "vectors": vectors,
        })
    );
    Ok(())
}

async fn run_doctor(data_dir: &Path, as_json: bool) -> Result<(), BoxError> {
    let status = daemon::status(data_dir).await;
    if status["running"].as_bool() == Some(true) {
        return Err(io::Error::other("stop the mementofs daemon before running doctor").into());
    }

    let report = maintenance::doctor(data_dir)?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }

    println!("data dir: {}", report.data_dir);
    if !report.snapshot.present {
        println!("snapshot: none");
    } else if report.snapshot.valid {
        println!(
            "snapshot: ok ({} nodes, saved at {})",
            report.snapshot.nodes.unwrap_or(0),
            report.snapshot.saved_at.unwrap_or(0)
        );
    } else {
        println!(
            "snapshot: CORRUPT ({})",
            report.snapshot.error.as_deref().unwrap_or("unknown")
        );
    }
    match &report.wal.error {
        Some(error) => println!("wal: ERROR ({error})"),
        None => println!(
            "wal: {} bytes, {} records, {} bytes would be truncated on recovery",
            report.wal.bytes, report.wal.records, report.wal.truncated_bytes
        ),
    }
    println!("backups: {}", report.backups.len());
    for backup in &report.backups {
        println!(
            "  snapshot.bin.{}: {}",
            backup.index,
            if backup.valid { "ok" } else { "CORRUPT" }
        );
    }
    Ok(())
}

fn run_restore_backup(
    data_dir: &Path,
    index: usize,
    keep_wal: bool,
    yes: bool,
) -> Result<(), BoxError> {
    if !yes {
        return Err(io::Error::other("pass --yes to confirm restoring a snapshot backup").into());
    }
    daemon::ensure_data_dir(data_dir)?;
    let _lock = DataDirLock::acquire(data_dir)?;
    let report = maintenance::restore_backup(data_dir, index, keep_wal, crate::unix_now())?;
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

fn run_compact(
    data_dir: &Path,
    purge_expired: bool,
    superseded_days: Option<i64>,
    dry_run: bool,
) -> Result<(), BoxError> {
    let report = maintenance::compact(
        data_dir,
        purge_expired,
        superseded_days,
        dry_run,
        crate::unix_now(),
    )?;
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

async fn read_response<R>(reader: &mut R, id: u64) -> Result<Value, BoxError>
where
    R: AsyncBufRead + Unpin,
{
    while let Some(line) = ipc::read_message(reader).await? {
        let value: Value = serde_json::from_str(&line)?;
        if value.get("id").and_then(Value::as_u64) == Some(id) {
            return Ok(value);
        }
    }
    Err(io::Error::other("daemon closed the connection").into())
}

fn print_status(status: &Value, as_json: bool) {
    if as_json {
        println!("{}", serde_json::to_string_pretty(status).unwrap());
        return;
    }

    if status["running"].as_bool() == Some(true) {
        let stats = &status["stats"];
        println!(
            "mementofs daemon: running (pid {}, {} nodes, WAL {} bytes)",
            stats["pid"], stats["nodes"], stats["wal_bytes"]
        );
    } else {
        println!("mementofs daemon: not running");
    }
    if let Some(dir) = status["data_dir"].as_str() {
        println!("data dir: {dir}");
    }
    if let Some(endpoint) = status["endpoint"].as_str() {
        println!("endpoint: {endpoint}");
    }
}
