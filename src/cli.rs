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

use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command as ProcessCommand, Stdio};
use std::time::{Duration, Instant};

use clap::{CommandFactory, Parser, Subcommand};
use clap_complete::{Shell, generate};
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};

use crate::daemon::{self, DataDirLock};
use crate::index::duplicates::{DuplicateOptions, find_duplicates};
use crate::index::vector::Embedder;
use crate::ipc::{self, Endpoint, IpcStream};
use crate::model::{EdgeRelation, MemoryNode, SECS_PER_DAY, TtlTier};
use crate::scope::Scope;
use crate::storage::{PersistentStore, StorageConfig};
use crate::{archive, config::FileConfig, logging, maintenance, service};

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// Local-only in-memory semantic graph filesystem for AI agents.
#[derive(Debug, Parser)]
#[command(name = "mementofs", version, about)]
pub struct Cli {
    /// Data directory (default: platform local data dir, or MEMENTOFS_DATA_DIR).
    #[arg(long, global = true, env = "MEMENTOFS_DATA_DIR", value_name = "DIR")]
    data_dir: Option<PathBuf>,
    /// Configuration file (default: <data-dir>/mementofs.toml).
    #[arg(long, global = true, env = "MEMENTOFS_CONFIG", value_name = "FILE")]
    config: Option<PathBuf>,
    /// Contain this session to a virtual path prefix.
    #[arg(long, global = true, env = "MEMENTOFS_SCOPE", value_name = "PATH", value_parser = parse_scope)]
    scope: Option<Scope>,
    /// Reject all mutating tools in this session.
    #[arg(long, global = true, env = "MEMENTOFS_READ_ONLY")]
    read_only: bool,
    /// Allow at most N successful mutating calls in this session.
    #[arg(long, global = true, env = "MEMENTOFS_MAX_WRITES", value_name = "N")]
    max_writes: Option<u32>,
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
        /// Append daemon logs to this file instead of stderr.
        #[arg(long, value_name = "FILE")]
        log_file: Option<PathBuf>,
        #[command(flatten)]
        embedder: EmbedderArgs,
    },
    /// Speak MCP over stdio.
    Mcp {
        /// Run in-process instead of bridging to the shared daemon.
        #[arg(long)]
        standalone: bool,
        #[command(flatten)]
        embedder: EmbedderArgs,
    },
    /// Embed memories that are missing a vector (daemon must be stopped).
    Reindex {
        /// Only report how many memories need an embedding.
        #[arg(long)]
        dry_run: bool,
        #[command(flatten)]
        embedder: EmbedderArgs,
    },
    /// Call one MCP tool directly, e.g. `mementofs call memento_search '{"query":"jwt"}'`.
    Call {
        /// MCP tool name, e.g. memento_search.
        tool: String,
        /// Tool arguments as a JSON object, `@file`, or `-` for stdin.
        arguments: Option<String>,
        /// Override one argument, e.g. --arg query=jwt --arg limit=5.
        #[arg(long = "arg", value_name = "KEY=VALUE")]
        arg: Vec<String>,
        /// Pretty-print JSON output.
        #[arg(long)]
        pretty: bool,
    },
    /// Discover the memory tree (Layer 1).
    Overview {
        /// Restrict to a virtual path namespace.
        #[arg(long, value_name = "PATH")]
        prefix: Option<String>,
        /// Print the full result object.
        #[arg(long)]
        json: bool,
    },
    /// Search memory headers (Layer 2).
    Search {
        /// Natural-language or keyword query.
        query: Option<String>,
        /// Comma-separated tags that must all match.
        #[arg(long, value_delimiter = ',')]
        tags_all: Vec<String>,
        /// Comma-separated tags where at least one must match.
        #[arg(long, value_delimiter = ',')]
        tags_any: Vec<String>,
        /// Restrict to a virtual path namespace.
        #[arg(long, value_name = "PATH")]
        prefix: Option<String>,
        /// Drop memories below this effective importance.
        #[arg(long)]
        min_importance: Option<f32>,
        /// Include memories that were superseded.
        #[arg(long)]
        include_superseded: bool,
        /// Maximum number of results (1..25).
        #[arg(long)]
        limit: Option<usize>,
        /// Print the full result object.
        #[arg(long)]
        json: bool,
    },
    /// Read one or more memories with their link scent.
    Read {
        /// Virtual paths to read (1..5).
        #[arg(required = true, num_args = 1..)]
        paths: Vec<String>,
        /// Print the full result object.
        #[arg(long)]
        json: bool,
    },
    /// Write one atomic memory.
    Write {
        #[arg(long)]
        path: String,
        #[arg(long)]
        title: String,
        #[arg(long)]
        summary: String,
        #[arg(long)]
        body: String,
        /// Comma-separated tags (2..8).
        #[arg(long, value_delimiter = ',')]
        tags: Vec<String>,
        /// Longevity tier.
        #[arg(long, value_parser = parse_ttl_tier)]
        ttl_tier: TtlTier,
        /// Base importance in [0, 1].
        #[arg(long)]
        importance: Option<f32>,
        /// Typed link as PATH=RELATION (repeatable).
        #[arg(long = "link", value_name = "PATH=RELATION")]
        links: Vec<String>,
        /// Mark another memory as superseded by this one.
        #[arg(long)]
        supersedes: Option<String>,
        /// Print the full result object.
        #[arg(long)]
        json: bool,
    },
    /// Add or remove a typed link between two memories.
    Link {
        source: String,
        target: String,
        #[arg(long, value_parser = parse_relation)]
        relation: EdgeRelation,
        /// Remove the link instead of adding it.
        #[arg(long)]
        remove: bool,
        /// Print the full result object.
        #[arg(long)]
        json: bool,
    },
    /// Delete a memory.
    Forget {
        path: String,
        #[arg(long)]
        reason: Option<String>,
        /// Print the full result object.
        #[arg(long)]
        json: bool,
    },
    /// List the MCP tools exposed by the server.
    Tools {
        /// Machine-readable full schemas.
        #[arg(long)]
        json: bool,
    },
    /// Print OpenCode and AGENTS.md setup snippets.
    Init,
    /// Configure an agent client to use MementoFS.
    Setup {
        /// Client: opencode, claude, cursor or codex.
        #[arg(default_value = "opencode")]
        client: String,
        /// Write configuration files instead of only printing snippets.
        #[arg(long)]
        write: bool,
        /// Use global config locations (opencode only).
        #[arg(long)]
        global: bool,
    },
    /// One offline maintenance summary: stats, duplicates, unused notes, integrity.
    Review {
        /// Machine-readable output.
        #[arg(long)]
        json: bool,
    },
    /// Generate shell completions.
    Completions {
        /// Target shell.
        #[arg(value_enum)]
        shell: Shell,
    },
    /// Manage the optional per-user background service.
    Service {
        #[command(subcommand)]
        action: ServiceAction,
    },
    /// Show whether the daemon is running and its basic stats.
    Status {
        /// Machine-readable output.
        #[arg(long)]
        json: bool,
    },
    /// Show the effective daemon and embedder configuration.
    Config {
        /// Machine-readable output.
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        embedder: EmbedderArgs,
    },
    /// Show the daemon log.
    Logs {
        /// Number of trailing lines to print.
        #[arg(long, default_value_t = 100)]
        lines: usize,
        /// Keep following appended lines.
        #[arg(long)]
        follow: bool,
    },
    /// Show per-namespace memory statistics.
    Stats {
        /// Restrict counts to a virtual path namespace.
        #[arg(long, value_name = "PATH", value_parser = parse_scope)]
        prefix: Option<Scope>,
        /// Machine-readable output.
        #[arg(long)]
        json: bool,
    },
    /// Report exact and near-duplicate memories (daemon must be stopped).
    Duplicates {
        /// Restrict to a virtual path namespace.
        #[arg(long, value_name = "PATH", value_parser = parse_scope)]
        prefix: Option<Scope>,
        /// Minimum Jaccard similarity for near-duplicates.
        #[arg(long, default_value_t = 0.75)]
        threshold: f32,
        /// Maximum reported pairs.
        #[arg(long, default_value_t = 50)]
        limit: usize,
        /// Print connected clusters instead of pairs.
        #[arg(long)]
        clusters: bool,
        /// Machine-readable output.
        #[arg(long)]
        json: bool,
    },
    /// Show a duplicate cluster and a merge draft for one memory (daemon stopped).
    Consolidate {
        /// A path that belongs to a duplicate cluster.
        path: String,
        /// Machine-readable output.
        #[arg(long)]
        json: bool,
    },
    /// List never-read memories older than N days (daemon must be stopped).
    Unused {
        /// Restrict to a virtual path namespace.
        #[arg(long, value_name = "PATH", value_parser = parse_scope)]
        prefix: Option<Scope>,
        /// Minimum age in days.
        #[arg(long, default_value_t = 30)]
        older_than: i64,
        /// Maximum listed memories.
        #[arg(long, default_value_t = 50)]
        limit: usize,
        /// Machine-readable output.
        #[arg(long)]
        json: bool,
    },
    /// Summarize the containment audit log.
    Audit {
        /// Only entries whose scope falls under this prefix.
        #[arg(long, value_name = "PATH", value_parser = parse_scope)]
        prefix: Option<Scope>,
        /// Recent entries to include.
        #[arg(long, default_value_t = 20)]
        limit: usize,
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
        /// Purge never-read nodes older than DAYS.
        #[arg(long, value_name = "DAYS")]
        purge_unread_older_than: Option<i64>,
        /// Show what would be purged without changing anything.
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Debug, Clone, clap::Args)]
struct EmbedderArgs {
    /// Embedding backend: none, local or ollama.
    #[arg(long, env = "MEMENTOFS_EMBEDDER", value_name = "BACKEND")]
    embedder: Option<String>,
    /// Embedding model name (backend-specific).
    #[arg(long, env = "MEMENTOFS_EMBED_MODEL", value_name = "NAME")]
    embed_model: Option<String>,
    /// Directory for downloaded local models.
    #[arg(long, env = "MEMENTOFS_MODEL_DIR", value_name = "DIR")]
    model_dir: Option<PathBuf>,
    /// Ollama endpoint.
    #[arg(long, env = "MEMENTOFS_EMBED_URL", value_name = "URL")]
    embed_url: Option<String>,
    /// Ollama embedding dimensions (informational).
    #[arg(long, env = "MEMENTOFS_EMBED_DIMENSIONS", value_name = "N")]
    embed_dimensions: Option<usize>,
}

impl EmbedderArgs {
    /// Fill unset CLI/env values from the config file.
    fn merged(&self, file: &crate::config::EmbedderConfig) -> Self {
        Self {
            embedder: self.embedder.clone().or_else(|| file.backend.clone()),
            embed_model: self.embed_model.clone().or_else(|| file.model.clone()),
            model_dir: self.model_dir.clone().or_else(|| file.model_dir.clone()),
            embed_url: self.embed_url.clone().or_else(|| file.url.clone()),
            embed_dimensions: self.embed_dimensions.or(file.dimensions),
        }
    }

    fn build(&self) -> Result<Option<Box<dyn Embedder>>, BoxError> {
        let Some(name) = self.embedder.as_deref() else {
            return Ok(None);
        };
        match name {
            "none" => Ok(None),
            "local" => {
                #[cfg(feature = "local-embed")]
                {
                    let model = self
                        .embed_model
                        .as_deref()
                        .unwrap_or(crate::index::vector::DEFAULT_LOCAL_MODEL);
                    let embedder =
                        crate::index::vector::FastEmbedder::new(model, self.model_dir.clone())?;
                    Ok(Some(Box::new(embedder)))
                }
                #[cfg(not(feature = "local-embed"))]
                {
                    Err(io::Error::other(
                        "this build was not compiled with the `local-embed` feature",
                    )
                    .into())
                }
            }
            "ollama" => {
                #[cfg(feature = "ollama")]
                {
                    let embedder = crate::index::vector::OllamaEmbedder::new(
                        self.embed_url
                            .clone()
                            .unwrap_or_else(|| "http://127.0.0.1:11434".to_string()),
                        self.embed_model
                            .clone()
                            .unwrap_or_else(|| "nomic-embed-text".to_string()),
                        self.embed_dimensions.unwrap_or(768),
                    );
                    Ok(Some(Box::new(embedder)))
                }
                #[cfg(not(feature = "ollama"))]
                {
                    Err(
                        io::Error::other("this build was not compiled with the `ollama` feature")
                            .into(),
                    )
                }
            }
            other => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("unknown embedder `{other}` (none|local|ollama)"),
            )
            .into()),
        }
    }
}

#[derive(Debug, Subcommand)]
enum ServiceAction {
    /// Install and start the per-user service.
    Install {
        /// Print the artifact and commands instead of installing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Stop and remove the per-user service.
    Uninstall,
    /// Restart the per-user service.
    Restart,
    /// Show whether the service is installed and running.
    Status,
}

/// Parse the CLI and run the requested command.
pub async fn run() -> Result<(), BoxError> {
    #[cfg(windows)]
    make_std_handles_non_inheritable();

    let cli = Cli::parse();
    let data_dir = resolve_data_dir(cli.data_dir)?;
    let config_path = cli
        .config
        .clone()
        .unwrap_or_else(|| data_dir.join(crate::config::CONFIG_FILE));
    let file_config = FileConfig::load(&config_path)?.unwrap_or_default();
    let session = SessionOptions {
        scope: cli.scope,
        read_only: cli.read_only,
        max_writes: cli.max_writes,
        config_path: cli.config.clone(),
    };

    match cli.command {
        Command::Daemon {
            stop,
            log_file,
            embedder,
        } => {
            if stop {
                daemon::stop(&data_dir).await?;
            } else {
                let log_file = log_file.or_else(|| file_config.daemon.log_file.clone());
                let embedder = embedder.merged(&file_config.embedder).build()?;
                daemon::run(data_dir, log_file, embedder, file_config).await?;
            }
        }
        Command::Mcp {
            standalone,
            embedder,
        } => {
            if standalone {
                run_standalone(
                    data_dir,
                    &session,
                    embedder.merged(&file_config.embedder).build()?,
                    &file_config,
                )
                .await?;
            } else {
                run_bridge(data_dir, &session).await?;
            }
        }
        Command::Reindex { dry_run, embedder } => {
            run_reindex(
                &data_dir,
                dry_run,
                embedder.merged(&file_config.embedder).build()?,
            )?;
        }
        Command::Config { json, embedder } => {
            run_config(&data_dir, &config_path, &file_config, &embedder, json)?;
        }
        Command::Call {
            tool,
            arguments,
            arg,
            pretty,
        } => {
            run_call(
                &data_dir,
                &tool,
                arguments.as_deref(),
                &arg,
                pretty,
                &session,
            )
            .await?;
        }
        Command::Overview { prefix, json } => {
            run_overview(&data_dir, prefix.as_deref(), output_mode(json), &session).await?;
        }
        Command::Search {
            query,
            tags_all,
            tags_any,
            prefix,
            min_importance,
            include_superseded,
            limit,
            json,
        } => {
            run_search(
                &data_dir,
                query,
                tags_all,
                tags_any,
                prefix,
                min_importance,
                include_superseded,
                limit,
                output_mode(json),
                &session,
            )
            .await?;
        }
        Command::Read { paths, json } => {
            run_read(&data_dir, paths, output_mode(json), &session).await?;
        }
        Command::Write {
            path,
            title,
            summary,
            body,
            tags,
            ttl_tier,
            importance,
            links,
            supersedes,
            json,
        } => {
            run_write(
                &data_dir,
                path,
                title,
                summary,
                body,
                tags,
                ttl_tier,
                importance,
                links,
                supersedes,
                output_mode(json),
                &session,
            )
            .await?;
        }
        Command::Link {
            source,
            target,
            relation,
            remove,
            json,
        } => {
            run_link(
                &data_dir,
                &source,
                &target,
                relation,
                remove,
                output_mode(json),
                &session,
            )
            .await?;
        }
        Command::Forget { path, reason, json } => {
            run_forget(
                &data_dir,
                &path,
                reason.as_deref(),
                output_mode(json),
                &session,
            )
            .await?;
        }
        Command::Tools { json } => run_tools(json)?,
        Command::Init => run_init(),
        Command::Setup {
            client,
            write,
            global,
        } => run_setup(&client, write, global)?,
        Command::Review { json } => run_review(&data_dir, json)?,
        Command::Completions { shell } => run_completions(shell),
        Command::Service { action } => run_service(&data_dir, action).await?,
        Command::Status { json } => {
            let status = daemon::status(&data_dir).await;
            print_status(&status, json);
        }
        Command::Logs { lines, follow } => run_logs(&data_dir, lines, follow)?,
        Command::Stats { prefix, json } => {
            run_stats(&data_dir, prefix.as_ref().map(Scope::as_str), json).await?;
        }
        Command::Duplicates {
            prefix,
            threshold,
            limit,
            clusters,
            json,
        } => run_duplicates(
            &data_dir,
            prefix.as_ref().map(Scope::as_str),
            threshold,
            limit,
            clusters,
            json,
        )?,
        Command::Consolidate { path, json } => run_consolidate(&data_dir, &path, json)?,
        Command::Unused {
            prefix,
            older_than,
            limit,
            json,
        } => run_unused(
            &data_dir,
            prefix.as_ref().map(Scope::as_str),
            older_than,
            limit,
            json,
        )?,
        Command::Audit {
            prefix,
            limit,
            json,
        } => run_audit(&data_dir, prefix.as_ref().map(Scope::as_str), limit, json)?,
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
            purge_unread_older_than,
            dry_run,
        } => run_compact(
            &data_dir,
            purge_expired,
            purge_superseded_older_than,
            purge_unread_older_than,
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

async fn run_standalone(
    data_dir: PathBuf,
    session: &SessionOptions,
    embedder: Option<Box<dyn Embedder>>,
    file_config: &FileConfig,
) -> io::Result<()> {
    daemon::ensure_data_dir(&data_dir)?;
    let _lock = DataDirLock::acquire(&data_dir)?;
    let mut config = StorageConfig::new(&data_dir);
    file_config.apply(&mut config).map_err(io::Error::other)?;
    let (store, report) = match embedder {
        Some(embedder) => PersistentStore::open_with_embedder(config, embedder),
        None => PersistentStore::open(config),
    }
    .map_err(io::Error::other)?;
    logging::init_audit(&data_dir.join("audit.log"))?;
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
        session.policy(),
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

async fn run_bridge(data_dir: PathBuf, session: &SessionOptions) -> io::Result<()> {
    daemon::ensure_data_dir(&data_dir)?;
    let endpoint = Endpoint::for_data_dir(&data_dir);
    let stream = ensure_daemon(&endpoint, &data_dir, session.config_path.as_deref()).await?;
    let (reader, mut writer) = tokio::io::split(stream);

    if let Some(notification) = session.notification() {
        ipc::write_message(&mut writer, &notification.to_string()).await?;
    }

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

async fn ensure_daemon(
    endpoint: &Endpoint,
    data_dir: &Path,
    config_path: Option<&Path>,
) -> io::Result<IpcStream> {
    if let Ok(Ok(stream)) =
        tokio::time::timeout(Duration::from_millis(100), ipc::connect(endpoint)).await
    {
        check_daemon_protocol(daemon::read_discovery(data_dir).as_ref())?;
        return Ok(stream);
    }

    spawn_daemon(data_dir, config_path)?;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(Ok(stream)) =
            tokio::time::timeout(Duration::from_millis(100), ipc::connect(endpoint)).await
        {
            check_daemon_protocol(daemon::read_discovery(data_dir).as_ref())?;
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

/// Refuse to speak to a daemon whose internal protocol differs.
fn check_daemon_protocol(discovery: Option<&daemon::Discovery>) -> io::Result<()> {
    let Some(discovery) = discovery else {
        return Ok(());
    };
    if discovery.protocol != daemon::IPC_PROTOCOL_VERSION {
        return Err(io::Error::other(format!(
            "the running mementofs daemon speaks IPC protocol {} but this client expects {}; \
             restart or upgrade the daemon",
            discovery.protocol,
            daemon::IPC_PROTOCOL_VERSION
        )));
    }
    Ok(())
}

fn spawn_daemon(data_dir: &Path, config_path: Option<&Path>) -> io::Result<std::process::Child> {
    let executable = std::env::current_exe()?;
    let log_path = data_dir.join("daemon.log");
    let mut command = ProcessCommand::new(executable);
    command
        .arg("daemon")
        .arg("--data-dir")
        .arg(data_dir)
        .arg("--log-file")
        .arg(&log_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(config_path) = config_path {
        command.arg("--config").arg(config_path);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command.spawn()
}

#[derive(Debug, Clone, Copy)]
enum OutputMode {
    Text { pretty: bool },
    Json,
}

#[derive(Debug, Clone, Default)]
struct SessionOptions {
    scope: Option<Scope>,
    read_only: bool,
    max_writes: Option<u32>,
    /// Explicit `--config` path, forwarded to an auto-spawned daemon.
    config_path: Option<PathBuf>,
}

impl SessionOptions {
    fn policy(&self) -> crate::mcp::SessionPolicy {
        crate::mcp::SessionPolicy {
            scope: self.scope.clone(),
            read_only: self.read_only,
            max_writes: self.max_writes,
        }
    }

    /// Internal no-reply policy message sent to the daemon.
    fn notification(&self) -> Option<Value> {
        if self.scope.is_none() && !self.read_only && self.max_writes.is_none() {
            return None;
        }
        Some(json!({
            "jsonrpc": "2.0",
            "method": "mementofs/scope",
            "params": {
                "scope": self.scope.as_ref().map(Scope::as_str),
                "read_only": self.read_only,
                "max_writes": self.max_writes,
            }
        }))
    }
}

fn output_mode(json: bool) -> OutputMode {
    if json {
        OutputMode::Json
    } else {
        OutputMode::Text { pretty: false }
    }
}

async fn run_call(
    data_dir: &Path,
    tool: &str,
    arguments: Option<&str>,
    overrides: &[String],
    pretty: bool,
    session: &SessionOptions,
) -> Result<(), BoxError> {
    let arguments = build_arguments(arguments, overrides)?;
    run_tool(
        data_dir,
        tool,
        arguments,
        OutputMode::Text { pretty },
        session,
    )
    .await
}

async fn run_tool(
    data_dir: &Path,
    tool: &str,
    arguments: Value,
    mode: OutputMode,
    session: &SessionOptions,
) -> Result<(), BoxError> {
    daemon::ensure_data_dir(data_dir)?;
    let endpoint = Endpoint::for_data_dir(data_dir);
    let stream = ensure_daemon(&endpoint, data_dir, session.config_path.as_deref()).await?;
    let (reader, mut writer) = tokio::io::split(stream);
    let mut reader = BufReader::new(reader);

    if let Some(notification) = session.notification() {
        ipc::write_message(&mut writer, &notification.to_string()).await?;
    }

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
    match mode {
        OutputMode::Json => println!("{}", serde_json::to_string_pretty(result)?),
        OutputMode::Text { pretty } => {
            let text = result["content"][0]["text"].as_str().unwrap_or("");
            if pretty {
                match serde_json::from_str::<Value>(text) {
                    Ok(value) => println!("{}", serde_json::to_string_pretty(&value)?),
                    Err(_) => println!("{text}"),
                }
            } else {
                println!("{text}");
            }
        }
    }
    if result["isError"].as_bool() == Some(true) {
        return Err(io::Error::other("tool call reported an error").into());
    }
    Ok(())
}

async fn run_overview(
    data_dir: &Path,
    prefix: Option<&str>,
    mode: OutputMode,
    session: &SessionOptions,
) -> Result<(), BoxError> {
    let mut arguments = json!({});
    if let Some(prefix) = prefix {
        arguments["path_prefix"] = json!(prefix);
    }
    run_tool(data_dir, "memento_overview", arguments, mode, session).await
}

#[allow(clippy::too_many_arguments)]
async fn run_search(
    data_dir: &Path,
    query: Option<String>,
    tags_all: Vec<String>,
    tags_any: Vec<String>,
    prefix: Option<String>,
    min_importance: Option<f32>,
    include_superseded: bool,
    limit: Option<usize>,
    mode: OutputMode,
    session: &SessionOptions,
) -> Result<(), BoxError> {
    let mut arguments = json!({});
    if let Some(query) = query {
        arguments["query"] = json!(query);
    }
    if !tags_all.is_empty() {
        arguments["tags_all"] = json!(tags_all);
    }
    if !tags_any.is_empty() {
        arguments["tags_any"] = json!(tags_any);
    }
    if let Some(prefix) = prefix {
        arguments["path_prefix"] = json!(prefix);
    }
    if let Some(min_importance) = min_importance {
        arguments["min_importance"] = json!(min_importance);
    }
    if include_superseded {
        arguments["include_superseded"] = json!(true);
    }
    if let Some(limit) = limit {
        arguments["limit"] = json!(limit);
    }
    run_tool(data_dir, "memento_search", arguments, mode, session).await
}

async fn run_read(
    data_dir: &Path,
    paths: Vec<String>,
    mode: OutputMode,
    session: &SessionOptions,
) -> Result<(), BoxError> {
    run_tool(
        data_dir,
        "memento_read",
        json!({ "paths": paths }),
        mode,
        session,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_write(
    data_dir: &Path,
    path: String,
    title: String,
    summary: String,
    body: String,
    tags: Vec<String>,
    ttl_tier: TtlTier,
    importance: Option<f32>,
    links: Vec<String>,
    supersedes: Option<String>,
    mode: OutputMode,
    session: &SessionOptions,
) -> Result<(), BoxError> {
    let mut arguments = json!({
        "path": path,
        "title": title,
        "summary": summary,
        "body": body,
        "tags": tags,
        "ttl_tier": ttl_tier,
    });
    if let Some(importance) = importance {
        arguments["importance"] = json!(importance);
    }
    if !links.is_empty() {
        let parsed: Vec<Value> = links
            .iter()
            .map(|entry| {
                let (target, relation) = entry.split_once('=').ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("--link expects PATH=RELATION, got `{entry}`"),
                    )
                })?;
                let relation = parse_relation(relation)
                    .map_err(|message| io::Error::new(io::ErrorKind::InvalidInput, message))?;
                Ok(json!({ "target_path": target, "relation": relation }))
            })
            .collect::<io::Result<Vec<_>>>()?;
        arguments["links"] = json!(parsed);
    }
    if let Some(supersedes) = supersedes {
        arguments["supersedes_path"] = json!(supersedes);
    }
    run_tool(data_dir, "memento_write", arguments, mode, session).await
}

async fn run_link(
    data_dir: &Path,
    source: &str,
    target: &str,
    relation: EdgeRelation,
    remove: bool,
    mode: OutputMode,
    session: &SessionOptions,
) -> Result<(), BoxError> {
    let arguments = json!({
        "source_path": source,
        "target_path": target,
        "relation": relation,
        "remove": remove,
    });
    run_tool(data_dir, "memento_link", arguments, mode, session).await
}

async fn run_forget(
    data_dir: &Path,
    path: &str,
    reason: Option<&str>,
    mode: OutputMode,
    session: &SessionOptions,
) -> Result<(), BoxError> {
    let mut arguments = json!({ "path": path });
    if let Some(reason) = reason {
        arguments["reason"] = json!(reason);
    }
    run_tool(data_dir, "memento_forget", arguments, mode, session).await
}

fn parse_scope(value: &str) -> Result<Scope, String> {
    Scope::parse(value).map_err(|error| error.to_string())
}

fn parse_ttl_tier(value: &str) -> Result<TtlTier, String> {
    match value {
        "ephemeral" => Ok(TtlTier::Ephemeral),
        "sprint" => Ok(TtlTier::Sprint),
        "architectural" => Ok(TtlTier::Architectural),
        "permanent" => Ok(TtlTier::Permanent),
        other => Err(format!(
            "invalid ttl tier `{other}` (ephemeral|sprint|architectural|permanent)"
        )),
    }
}

fn parse_relation(value: &str) -> Result<EdgeRelation, String> {
    match value {
        "relates_to" => Ok(EdgeRelation::RelatesTo),
        "depends_on" => Ok(EdgeRelation::DependsOn),
        "implements" => Ok(EdgeRelation::Implements),
        "calls" => Ok(EdgeRelation::Calls),
        "supersedes" => Ok(EdgeRelation::Supersedes),
        other => Err(format!(
            "invalid relation `{other}` (relates_to|depends_on|implements|calls|supersedes)"
        )),
    }
}

fn run_logs(data_dir: &Path, lines: usize, follow: bool) -> Result<(), BoxError> {
    use std::io::{Read, Seek, SeekFrom, Write};

    let path = data_dir.join("daemon.log");
    if !path.exists() {
        println!("no daemon log at {}", path.display());
        return Ok(());
    }

    let content = std::fs::read_to_string(&path)?;
    let all: Vec<&str> = content.lines().collect();
    let start = all.len().saturating_sub(lines);
    for line in &all[start..] {
        println!("{line}");
    }
    if !follow {
        return Ok(());
    }

    let mut offset = content.len() as u64;
    loop {
        std::thread::sleep(Duration::from_millis(250));
        let len = std::fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
        if len < offset {
            offset = 0; // rotated
        }
        if len > offset {
            let mut file = std::fs::File::open(&path)?;
            file.seek(SeekFrom::Start(offset))?;
            let mut appended = String::new();
            file.read_to_string(&mut appended)?;
            print!("{appended}");
            io::stdout().flush()?;
            offset = len;
        }
    }
}

fn config_source<T>(raw: &Option<T>, env: &str, file: &Option<T>) -> &'static str {
    if raw.is_some() {
        if std::env::var(env).is_ok() {
            "env"
        } else {
            "cli"
        }
    } else if file.is_some() {
        "config"
    } else {
        "default"
    }
}

fn run_config(
    data_dir: &Path,
    config_path: &Path,
    file_config: &FileConfig,
    embedder_args: &EmbedderArgs,
    as_json: bool,
) -> Result<(), BoxError> {
    let mut storage = StorageConfig::new(data_dir);
    file_config.apply(&mut storage)?;
    let merged = embedder_args.merged(&file_config.embedder);

    let value = json!({
        "data_dir": data_dir.display().to_string(),
        "config_file": if config_path.exists() { json!(config_path.display().to_string()) } else { Value::Null },
        "daemon": {
            "log_file": file_config.daemon.log_file.as_ref().map(|path| path.display().to_string()),
            "sync_policy": format!("{:?}", storage.sync_policy).to_lowercase(),
            "snapshot_bytes_threshold": storage.snapshot_bytes_threshold,
            "snapshot_record_threshold": storage.snapshot_record_threshold,
            "snapshot_backups": storage.snapshot_backups,
            "expiry_grace_secs": storage.expiry_grace_secs,
            "lazy_search": storage.lazy_search,
            "lazy_search_threshold": storage.lazy_search_threshold,
            "max_nodes": storage.max_nodes,
            "max_wal_bytes": storage.max_wal_bytes,
        },
        "embedder": {
            "backend": merged.embedder,
            "model": merged.embed_model,
            "model_dir": merged.model_dir.as_ref().map(|path| path.display().to_string()),
            "url": merged.embed_url,
            "dimensions": merged.embed_dimensions,
        },
        "sources": {
            "embedder": config_source(&embedder_args.embedder, "MEMENTOFS_EMBEDDER", &file_config.embedder.backend),
            "embed_model": config_source(&embedder_args.embed_model, "MEMENTOFS_EMBED_MODEL", &file_config.embedder.model),
            "model_dir": config_source(&embedder_args.model_dir, "MEMENTOFS_MODEL_DIR", &file_config.embedder.model_dir),
            "embed_url": config_source(&embedder_args.embed_url, "MEMENTOFS_EMBED_URL", &file_config.embedder.url),
            "embed_dimensions": config_source(&embedder_args.embed_dimensions, "MEMENTOFS_EMBED_DIMENSIONS", &file_config.embedder.dimensions),
        }
    });

    if as_json {
        println!("{}", serde_json::to_string_pretty(&value)?);
        return Ok(());
    }

    println!("data dir: {}", data_dir.display());
    println!(
        "config file: {}",
        if config_path.exists() {
            config_path.display().to_string()
        } else {
            "none".to_string()
        }
    );
    println!(
        "embedder: {} (model {}, dir {}, url {}, dims {})",
        value["embedder"]["backend"],
        value["embedder"]["model"],
        value["embedder"]["model_dir"],
        value["embedder"]["url"],
        value["embedder"]["dimensions"]
    );
    println!(
        "sources: backend={}, model={}, model_dir={}, url={}, dims={}",
        value["sources"]["embedder"],
        value["sources"]["embed_model"],
        value["sources"]["model_dir"],
        value["sources"]["embed_url"],
        value["sources"]["embed_dimensions"]
    );
    println!(
        "daemon: sync={}, backups={}, snapshot={} B / {} records, max nodes={}, max WAL={} B",
        value["daemon"]["sync_policy"],
        value["daemon"]["snapshot_backups"],
        value["daemon"]["snapshot_bytes_threshold"],
        value["daemon"]["snapshot_record_threshold"],
        value["daemon"]["max_nodes"],
        value["daemon"]["max_wal_bytes"]
    );
    Ok(())
}

async fn run_stats(data_dir: &Path, prefix: Option<&str>, as_json: bool) -> Result<(), BoxError> {
    let stats = daemon::stats(data_dir, prefix).await;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&stats)?);
        return Ok(());
    }

    if let Some(error) = stats["error"].as_str() {
        println!("stats failed: {error}");
        return Ok(());
    }
    if stats["running"].as_bool() == Some(true) {
        println!("daemon: running (pid {})", stats["pid"]);
    } else {
        println!("daemon: not running (offline view)");
    }
    if let Some(prefix) = prefix {
        println!("namespace: {prefix}");
    }
    let namespace = &stats["namespace"];
    println!(
        "nodes: {} (active {}, expired {}, superseded {})",
        namespace["total_nodes"],
        namespace["active_nodes"],
        namespace["expired_nodes"],
        namespace["superseded_nodes"]
    );
    println!(
        "tags: {}, edges: {}, pending links: {}",
        namespace["tags"], namespace["edges"], namespace["pending_links"]
    );
    println!(
        "wal: {} bytes, snapshot: {} bytes, data dir: {} bytes",
        stats["wal_bytes"], stats["snapshot_bytes"], stats["data_dir_bytes"]
    );
    Ok(())
}

fn run_duplicates(
    data_dir: &Path,
    prefix: Option<&str>,
    threshold: f32,
    limit: usize,
    clusters: bool,
    as_json: bool,
) -> Result<(), BoxError> {
    daemon::ensure_data_dir(data_dir)?;
    let _lock = DataDirLock::acquire(data_dir)?;
    let recovered = crate::storage::persistent::recover_in_memory(data_dir)?;
    let options = DuplicateOptions {
        prefix: prefix.map(str::to_string),
        threshold,
        limit,
        ..DuplicateOptions::default()
    };
    let report = find_duplicates(&recovered.store, &options, crate::unix_now());

    if as_json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }
    println!(
        "checked {} notes under {}",
        report.nodes_checked,
        prefix.unwrap_or("/")
    );
    if clusters {
        if report.clusters.is_empty() {
            println!("no duplicate clusters above similarity {threshold:.2}");
        }
        for cluster in &report.clusters {
            println!(
                "[{:.2}] {} members, shared: {}",
                cluster.max_similarity,
                cluster.members.len(),
                cluster.shared_tokens.join(", ")
            );
            for member in &cluster.members {
                println!("  {}  {}", member.path, member.title);
            }
        }
        return Ok(());
    }
    if report.pairs.is_empty() {
        println!("no duplicates above similarity {threshold:.2}");
    }
    for pair in &report.pairs {
        println!(
            "[{:.2} {:?}] {} <-> {}",
            pair.similarity, pair.kind, pair.a.path, pair.b.path
        );
        if !pair.shared_tokens.is_empty() {
            println!("  shared: {}", pair.shared_tokens.join(", "));
        }
        println!("  {} / {}", pair.a.title, pair.b.title);
    }
    Ok(())
}

fn run_consolidate(data_dir: &Path, path: &str, as_json: bool) -> Result<(), BoxError> {
    daemon::ensure_data_dir(data_dir)?;
    let _lock = DataDirLock::acquire(data_dir)?;
    let recovered = crate::storage::persistent::recover_in_memory(data_dir)?;
    let now = crate::unix_now();
    let report = find_duplicates(&recovered.store, &DuplicateOptions::default(), now);
    let cluster = report
        .clusters
        .iter()
        .find(|cluster| cluster.members.iter().any(|member| member.path == path))
        .ok_or_else(|| {
            io::Error::other(format!(
                "no duplicate cluster contains `{path}`; run `mementofs duplicates --clusters`"
            ))
        })?;

    let members: Vec<&MemoryNode> = cluster
        .members
        .iter()
        .filter_map(|member| recovered.store.node_by_id(member.node_id))
        .collect();
    let primary = members
        .iter()
        .copied()
        .max_by(|a, b| {
            a.effective_importance(now)
                .total_cmp(&b.effective_importance(now))
        })
        .expect("a cluster has members");
    let others: Vec<&MemoryNode> = members
        .iter()
        .copied()
        .filter(|node| node.id != primary.id)
        .collect();

    let mut tags: Vec<String> = Vec::new();
    for member in &members {
        for tag in &member.tags {
            if !tags.contains(tag) {
                tags.push(tag.clone());
            }
        }
    }
    tags.truncate(8);
    if tags.len() < 2 {
        tags.push("consolidated".to_string());
    }

    let mut body = members
        .iter()
        .map(|member| format!("## {}\n{}", member.path, member.body))
        .collect::<Vec<_>>()
        .join("\n\n");
    if body.chars().count() > 1200 {
        body = body.chars().take(1190).collect::<String>();
        body.push_str("\n...(truncated)");
    }

    let draft = json!({
        "path": primary.path,
        "title": primary.title,
        "summary": primary.summary,
        "body": body,
        "tags": tags,
        "ttl_tier": highest_ttl_tier(&members),
        "supersedes_path": others.first().map(|node| node.path.clone()),
    });
    let also_consider: Vec<&str> = others
        .iter()
        .skip(1)
        .map(|node| node.path.as_str())
        .collect();

    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "max_similarity": cluster.max_similarity,
                "shared_tokens": cluster.shared_tokens,
                "members": members.iter().map(|node| json!({
                    "path": node.path,
                    "title": node.title,
                    "summary": node.summary,
                    "body": node.body,
                    "tags": node.tags,
                    "ttl_tier": node.ttl_tier,
                    "effective_importance": node.effective_importance(now),
                })).collect::<Vec<_>>(),
                "draft": draft,
                "also_consider_superseding": also_consider,
            }))?
        );
        return Ok(());
    }

    println!(
        "cluster: {} members, max similarity {:.2}",
        members.len(),
        cluster.max_similarity
    );
    for member in &members {
        println!(
            "\n### {} (imp {:.2}, {})\n{}\n{}",
            member.path,
            member.effective_importance(now),
            member.ttl_tier.as_str(),
            member.title,
            member.body
        );
    }
    println!(
        "\n---\nDraft (save as draft.json):\n{}",
        serde_json::to_string_pretty(&draft)?
    );
    if !also_consider.is_empty() {
        println!("\nAlso consider superseding: {}", also_consider.join(", "));
    }
    println!("\nApply with: mementofs call memento_write @draft.json");
    Ok(())
}

fn run_unused(
    data_dir: &Path,
    prefix: Option<&str>,
    older_than: i64,
    limit: usize,
    as_json: bool,
) -> Result<(), BoxError> {
    daemon::ensure_data_dir(data_dir)?;
    let _lock = DataDirLock::acquire(data_dir)?;
    let recovered = crate::storage::persistent::recover_in_memory(data_dir)?;
    let now = crate::unix_now();
    let mut nodes = recovered.store.unused_nodes(prefix, older_than, now);
    let total = nodes.len();
    nodes.truncate(limit);

    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "older_than_days": older_than,
                "total": total,
                "nodes": nodes,
            }))?
        );
        return Ok(());
    }

    println!("never-read memories older than {older_than}d: {total}");
    for node in &nodes {
        println!(
            "  {}  ({}d old, imp {:.2}, {}) {}",
            node.path,
            (now - node.created_at) / SECS_PER_DAY,
            node.effective_importance,
            node.ttl_tier.as_str(),
            node.title
        );
    }
    Ok(())
}

fn highest_ttl_tier(members: &[&MemoryNode]) -> TtlTier {
    fn rank(tier: TtlTier) -> u8 {
        match tier {
            TtlTier::Ephemeral => 0,
            TtlTier::Sprint => 1,
            TtlTier::Architectural => 2,
            TtlTier::Permanent => 3,
        }
    }
    members
        .iter()
        .map(|node| node.ttl_tier)
        .max_by_key(|tier| rank(*tier))
        .unwrap_or(TtlTier::Sprint)
}

fn run_audit(
    data_dir: &Path,
    prefix: Option<&str>,
    limit: usize,
    as_json: bool,
) -> Result<(), BoxError> {
    let report = maintenance::audit(data_dir, prefix, limit)?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }

    println!("audit entries: {}", report.summary.total);
    for (tool, count) in &report.summary.by_tool {
        println!("  {tool:<20} {count}");
    }
    for (outcome, count) in &report.summary.by_outcome {
        println!("  outcome {outcome:<12} {count}");
    }
    for (scope, count) in &report.summary.by_scope {
        println!("  scope {scope:<18} {count}");
    }
    if !report.recent.is_empty() {
        println!("\nrecent:");
        for entry in &report.recent {
            println!("{}", serde_json::to_string(entry)?);
        }
    }
    Ok(())
}

fn run_reindex(
    data_dir: &Path,
    dry_run: bool,
    embedder: Option<Box<dyn Embedder>>,
) -> Result<(), BoxError> {
    let Some(embedder) = embedder else {
        return Err(io::Error::other("set --embedder (or MEMENTOFS_EMBEDDER) to reindex").into());
    };
    daemon::ensure_data_dir(data_dir)?;
    let _lock = DataDirLock::acquire(data_dir)?;
    let (mut store, _) =
        PersistentStore::open_with_embedder(StorageConfig::new(data_dir), embedder)?;
    let missing = store.backfill_embeddings(crate::unix_now(), dry_run)?;
    println!("{}", json!({ "missing": missing, "dry_run": dry_run }));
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
        if as_json {
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({ "live": true, "status": status }))?
            );
        } else {
            println!("daemon is running: live checks only (stop it for file-level verification)");
            print_status(&status, false);
        }
        return Ok(());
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
    unread_days: Option<i64>,
    dry_run: bool,
) -> Result<(), BoxError> {
    let report = maintenance::compact(
        data_dir,
        purge_expired,
        superseded_days,
        unread_days,
        dry_run,
        crate::unix_now(),
    )?;
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

async fn run_service(data_dir: &Path, action: ServiceAction) -> Result<(), BoxError> {
    if !service::supported() {
        return Err(io::Error::other(
            "service installation is supported on linux, macos and windows",
        )
        .into());
    }
    let spec = service::ServiceSpec::current(data_dir)?;
    match action {
        ServiceAction::Install { dry_run } => {
            if dry_run {
                println!("{}", service::dry_run(&spec));
            } else {
                service::install(&spec)?;
                println!(
                    "installed the per-user mementofs service ({})",
                    service::platform()
                );
            }
        }
        ServiceAction::Uninstall => {
            service::uninstall()?;
            println!("removed the per-user mementofs service");
        }
        ServiceAction::Restart => {
            service::restart()?;
            println!("restarted the per-user mementofs service");
        }
        ServiceAction::Status => {
            let mut status = service::status()?;
            status["daemon_running"] = daemon::status(data_dir).await["running"].clone();
            println!("{}", serde_json::to_string_pretty(&status)?);
        }
    }
    Ok(())
}

fn build_arguments(arguments: Option<&str>, overrides: &[String]) -> Result<Value, BoxError> {
    let mut value = match arguments {
        None => json!({}),
        Some("-") => {
            let mut text = String::new();
            io::stdin().read_to_string(&mut text)?;
            parse_argument_object(&text)?
        }
        Some(raw) if raw.starts_with('@') => {
            parse_argument_object(&std::fs::read_to_string(&raw[1..])?)?
        }
        Some(raw) => parse_argument_object(raw)?,
    };

    let object = value
        .as_object_mut()
        .expect("parse_argument_object guarantees an object");
    for entry in overrides {
        let (key, raw) = entry.split_once('=').ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("--arg expects key=value, got `{entry}`"),
            )
        })?;
        if key.is_empty() {
            return Err(
                io::Error::new(io::ErrorKind::InvalidInput, "--arg key must not be empty").into(),
            );
        }
        // Values are JSON when valid (`5`, `true`, `["a"]`), otherwise strings.
        let parsed = serde_json::from_str(raw).unwrap_or_else(|_| Value::String(raw.to_string()));
        object.insert(key.to_string(), parsed);
    }
    Ok(value)
}

fn parse_argument_object(text: &str) -> Result<Value, BoxError> {
    if text.trim().is_empty() {
        return Ok(json!({}));
    }
    let value: Value = serde_json::from_str(text).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid JSON arguments: {error}"),
        )
    })?;
    if !value.is_object() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "tool arguments must be a JSON object",
        )
        .into());
    }
    Ok(value)
}

fn run_tools(as_json: bool) -> Result<(), BoxError> {
    let definitions = crate::mcp::tool_definitions();
    if as_json {
        println!("{}", serde_json::to_string_pretty(&definitions)?);
        return Ok(());
    }
    for tool in definitions.as_array().expect("tool list is an array") {
        println!(
            "{:<20} {}",
            tool["name"].as_str().unwrap_or(""),
            tool["description"].as_str().unwrap_or("")
        );
    }
    Ok(())
}

fn run_init() {
    println!("# OpenCode configuration (opencode.json)\n");
    println!("{}", include_str!("../examples/opencode.json"));
    println!("\n# AGENTS.md snippet\n");
    println!("{}", include_str!("../examples/AGENTS.md"));
}

const AGENTS_SNIPPET: &str = include_str!("../examples/AGENTS.md");
const AGENTS_BEGIN: &str = "<!-- mementofs:begin -->";
const AGENTS_END: &str = "<!-- mementofs:end -->";

fn run_setup(client: &str, write: bool, global: bool) -> Result<(), BoxError> {
    if global && client != "opencode" {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "--global is only supported for opencode",
        )
        .into());
    }
    let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));

    match client {
        "opencode" => {
            let (config_path, instructions_path) = if global {
                let base = home.join(".config/opencode");
                (base.join("opencode.json"), base.join("AGENTS.md"))
            } else {
                (PathBuf::from("opencode.json"), PathBuf::from("AGENTS.md"))
            };
            let server = json!({ "type": "local", "command": ["mementofs", "mcp"] });
            print_section(
                &config_path,
                &serde_json::to_string_pretty(
                    &json!({ "mcp": { "servers": { "mementofs": server.clone() } } }),
                )?,
            );
            print_section(&instructions_path, AGENTS_SNIPPET);
            if write {
                merge_opencode(&config_path, &server)?;
                append_instructions(&instructions_path, AGENTS_SNIPPET)?;
            }
        }
        "claude" => {
            let config_path = PathBuf::from(".mcp.json");
            let instructions_path = PathBuf::from("CLAUDE.md");
            print_section(
                &config_path,
                &serde_json::to_string_pretty(
                    &json!({ "mcpServers": { "mementofs": { "command": "mementofs", "args": ["mcp"] } } }),
                )?,
            );
            print_section(&instructions_path, AGENTS_SNIPPET);
            if write {
                append_instructions(&instructions_path, AGENTS_SNIPPET)?;
            }
        }
        "cursor" => {
            let config_path = PathBuf::from(".cursor/mcp.json");
            let rules_path = PathBuf::from(".cursor/rules/mementofs.mdc");
            print_section(
                &config_path,
                &serde_json::to_string_pretty(
                    &json!({ "mcpServers": { "mementofs": { "command": "mementofs", "args": ["mcp"] } } }),
                )?,
            );
            let rule = format!(
                "---\ndescription: MementoFS cross-project memory\nalwaysApply: true\n---\n\n{AGENTS_SNIPPET}"
            );
            print_section(&rules_path, &rule);
            if write {
                write_cursor_rule(&rules_path, &rule)?;
            }
        }
        "codex" => {
            let config_path = home.join(".codex/config.toml");
            let instructions_path = PathBuf::from("AGENTS.md");
            print_section(
                &config_path,
                "[mcp_servers.mementofs]\ncommand = \"mementofs\"\nargs = [\"mcp\"]\n",
            );
            print_section(&instructions_path, AGENTS_SNIPPET);
            if write {
                append_instructions(&instructions_path, AGENTS_SNIPPET)?;
            }
        }
        other => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("unknown client `{other}` (opencode|claude|cursor|codex)"),
            )
            .into());
        }
    }

    if write {
        println!("written; existing files were backed up with a .bak suffix");
    }
    Ok(())
}

fn print_section(path: &Path, content: &str) {
    println!("# {}\n", path.display());
    println!("{content}\n");
}

fn merge_opencode(path: &Path, server: &Value) -> Result<(), BoxError> {
    let mut root: Value = if path.exists() {
        let text = std::fs::read_to_string(path)?;
        if text.contains("//") || text.contains("/*") {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "{} contains comments (JSONC); add the snippet manually or convert it to JSON",
                    path.display()
                ),
            )
            .into());
        }
        if text.trim().is_empty() {
            json!({})
        } else {
            serde_json::from_str(&text)?
        }
    } else {
        json!({})
    };

    let object = root
        .as_object_mut()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "config is not a JSON object"))?;
    let mcp = object.entry("mcp").or_insert_with(|| json!({}));
    let mcp = mcp
        .as_object_mut()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "`mcp` is not an object"))?;
    let servers = mcp.entry("servers").or_insert_with(|| json!({}));
    let servers = servers.as_object_mut().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidData, "`mcp.servers` is not an object")
    })?;
    servers.insert("mementofs".to_string(), server.clone());

    write_with_backup(path, &serde_json::to_string_pretty(&root)?)
}

fn append_instructions(path: &Path, content: &str) -> Result<(), BoxError> {
    let existing = if path.exists() {
        std::fs::read_to_string(path)?
    } else {
        String::new()
    };
    if existing.contains(AGENTS_BEGIN) {
        return Ok(());
    }
    let mut updated = existing;
    if !updated.is_empty() && !updated.ends_with('\n') {
        updated.push('\n');
    }
    updated.push_str(&format!("\n{AGENTS_BEGIN}\n{content}\n{AGENTS_END}\n"));
    write_with_backup(path, &updated)
}

fn write_cursor_rule(path: &Path, content: &str) -> Result<(), BoxError> {
    if path.exists() && std::fs::read_to_string(path)?.contains(AGENTS_BEGIN) {
        return Ok(());
    }
    write_with_backup(path, content)
}

fn write_with_backup(path: &Path, content: &str) -> Result<(), BoxError> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    if path.exists() {
        let mut backup = path.as_os_str().to_os_string();
        backup.push(".bak");
        std::fs::copy(path, PathBuf::from(backup))?;
    }
    let mut tmp = path.as_os_str().to_os_string();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    std::fs::write(&tmp, content)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn run_review(data_dir: &Path, as_json: bool) -> Result<(), BoxError> {
    daemon::ensure_data_dir(data_dir)?;
    let _lock = DataDirLock::acquire(data_dir)?;
    let recovered = crate::storage::persistent::recover_in_memory(data_dir)?;
    let now = crate::unix_now();

    let stats = recovered.store.stats(None, now);
    let duplicates = find_duplicates(&recovered.store, &DuplicateOptions::default(), now);
    let unused = recovered.store.unused_nodes(None, 30, now);
    let integrity = recovered.store.integrity_issues();
    let wal_bytes = recovered.replay.file_len;
    let snapshot_bytes = std::fs::metadata(data_dir.join("snapshot.bin"))
        .map(|metadata| metadata.len())
        .unwrap_or(0);

    let duplicate_pairs = duplicates.pairs.len();
    let duplicate_clusters = duplicates.clusters.len();
    let unused_count = unused.len();
    let integrity_ok = integrity.is_empty();

    let mut suggested = Vec::new();
    if duplicate_clusters > 0 {
        suggested.push("mementofs duplicates --clusters");
    }
    if unused_count > 0 {
        suggested.push("mementofs unused --older-than 30");
    }
    if !integrity_ok {
        suggested.push("mementofs doctor --json");
    }
    suggested.push("mementofs compact --dry-run");

    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "stats": stats,
                "duplicates": { "pairs": duplicate_pairs, "clusters": duplicates.clusters },
                "unused": { "older_than_days": 30, "count": unused_count, "nodes": unused },
                "integrity": { "ok": integrity_ok, "issues": integrity },
                "disk": { "wal_bytes": wal_bytes, "snapshot_bytes": snapshot_bytes },
                "suggested_commands": suggested,
            }))?
        );
        return Ok(());
    }

    println!("MementoFS review");
    println!(
        "  nodes: {} (active {}, expired {}, superseded {})",
        stats.total_nodes, stats.active_nodes, stats.expired_nodes, stats.superseded_nodes
    );
    println!(
        "  tags: {}, edges: {}, pending links: {}",
        stats.tags, stats.edges, stats.pending_links
    );
    println!("  disk: WAL {wal_bytes} B, snapshot {snapshot_bytes} B");
    println!("  duplicates: {duplicate_pairs} pairs in {duplicate_clusters} clusters");
    println!("  never read (30d+): {unused_count}");
    println!(
        "  integrity: {}",
        if integrity_ok {
            "ok".to_string()
        } else {
            format!("{} issue(s)", integrity.len())
        }
    );
    println!("\nsuggested next:");
    for command in suggested {
        println!("  {command}");
    }
    Ok(())
}

fn run_completions(shell: Shell) {
    let mut command = Cli::command();
    generate(shell, &mut command, "mementofs", &mut io::stdout());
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
            "mementofs daemon: running (pid {}, v{}, up {}s, {} nodes, WAL {} bytes)",
            stats["pid"],
            stats["version"].as_str().unwrap_or("?"),
            status["uptime_secs"].as_i64().unwrap_or(0),
            stats["nodes"],
            stats["wal_bytes"]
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
    println!(
        "snapshot: {} bytes, data dir: {} bytes",
        status["snapshot_bytes"].as_u64().unwrap_or(0),
        status["data_dir_bytes"].as_u64().unwrap_or(0)
    );
    if let Some(log) = status["log_path"].as_str() {
        println!("log: {log}");
    }
    if status["discovery_stale"].as_bool() == Some(true) {
        println!("warning: daemon.json is stale (the daemon is not answering)");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_merge_and_parse_overrides() {
        let args = build_arguments(
            Some(r#"{"query":"base","limit":1}"#),
            &[
                "limit=5".to_string(),
                "query=jwt".to_string(),
                "flag=true".to_string(),
                "tags=[\"a\"]".to_string(),
            ],
        )
        .unwrap();
        assert_eq!(args["limit"], json!(5));
        assert_eq!(args["query"], json!("jwt"));
        assert_eq!(args["flag"], json!(true));
        assert_eq!(args["tags"], json!(["a"]));
    }

    #[test]
    fn arguments_can_come_from_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("args.json");
        std::fs::write(&path, r#"{"query":"from-file"}"#).unwrap();
        let args = build_arguments(Some(&format!("@{}", path.display())), &[]).unwrap();
        assert_eq!(args["query"], "from-file");
    }

    #[test]
    fn invalid_arguments_are_rejected() {
        assert!(build_arguments(None, &["missing-equals".to_string()]).is_err());
        assert!(build_arguments(Some("[1,2]"), &[]).is_err());
        assert!(build_arguments(Some("{not json}"), &[]).is_err());
    }

    fn markdown_links(text: &str) -> Vec<&str> {
        let mut links = Vec::new();
        let mut rest = text;
        while let Some(start) = rest.find("](") {
            let after = &rest[start + 2..];
            let Some(end) = after.find(')') else {
                break;
            };
            links.push(after[..end].trim());
            rest = &after[end + 1..];
        }
        links
    }

    #[test]
    fn ipc_protocol_mismatch_is_rejected() {
        let discovery = crate::daemon::Discovery {
            app: "mementofs".to_string(),
            version: "0.0.0".to_string(),
            protocol: crate::daemon::IPC_PROTOCOL_VERSION + 1,
            pid: 1,
            endpoint: "pipe:test".to_string(),
            started_at: 0,
        };
        assert!(check_daemon_protocol(Some(&discovery)).is_err());
        let compatible = crate::daemon::Discovery {
            protocol: crate::daemon::IPC_PROTOCOL_VERSION,
            ..discovery
        };
        assert!(check_daemon_protocol(Some(&compatible)).is_ok());
        assert!(check_daemon_protocol(None).is_ok());
    }

    #[test]
    fn readme_covers_every_subcommand() {
        let readme = include_str!("../README.md");
        for subcommand in Cli::command().get_subcommands() {
            let name = subcommand.get_name();
            assert!(readme.contains(name), "README does not mention `{name}`");
        }
    }

    #[test]
    fn readme_and_changelog_track_the_release_version() {
        let version = env!("CARGO_PKG_VERSION");
        let readme = include_str!("../README.md");
        assert!(
            readme.contains(&format!("Latest release: v{version}")),
            "README release callout is stale (expected v{version})"
        );
        let changelog = include_str!("../CHANGELOG.md");
        assert!(
            changelog.contains(&format!("## [{version}]")),
            "CHANGELOG has no [{version}] section"
        );
    }

    #[test]
    fn readme_relative_links_exist() {
        let readme = include_str!("../README.md");
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        for link in markdown_links(readme) {
            if link.starts_with("http") || link.starts_with('#') || link.starts_with("mailto:") {
                continue;
            }
            let target = link.split('#').next().unwrap_or(link);
            assert!(root.join(target).exists(), "broken README link: {link}");
        }
    }

    #[test]
    fn setup_merges_config_and_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("opencode.json");
        std::fs::write(&path, r#"{"theme":"demo"}"#).unwrap();
        let server = json!({ "type": "local", "command": ["mementofs", "mcp"] });

        merge_opencode(&path, &server).unwrap();
        merge_opencode(&path, &server).unwrap();

        let value: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(value["theme"], "demo");
        assert_eq!(
            value["mcp"]["servers"]["mementofs"]["command"][0],
            "mementofs"
        );
        assert!(dir.path().join("opencode.json.bak").exists());
    }

    #[test]
    fn setup_refuses_jsonc_with_comments() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("opencode.json");
        std::fs::write(&path, "{\n  // comment\n}\n").unwrap();
        let server = json!({ "type": "local", "command": ["mementofs", "mcp"] });
        assert!(merge_opencode(&path, &server).is_err());
    }

    #[test]
    fn setup_appends_instructions_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("AGENTS.md");
        append_instructions(&path, "hello").unwrap();
        append_instructions(&path, "hello").unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.matches(AGENTS_BEGIN).count(), 1);
    }
}
