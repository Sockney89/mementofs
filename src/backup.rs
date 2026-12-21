//! Offline archive export/import.
//!
//! Both operations take the exclusive data-directory lock, so the daemon must
//! be stopped (the CLI enforces it by failing to lock; the UI stops it first).
//! The CLI and the desktop viewer share these functions.

use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::archive;
use crate::daemon::{self, DataDirLock};
use crate::storage::{PersistentStore, StorageConfig};

/// Failure of an archive operation.
#[derive(Debug, thiserror::Error)]
pub enum BackupError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Storage(#[from] crate::storage::StorageError),
    /// The archive format error is not part of the public API.
    #[error("archive: {0}")]
    Archive(String),
    /// Importing into a non-empty data directory without confirmation.
    #[error("data directory is not empty; overwrite was not confirmed")]
    NotEmpty,
    /// The archive is encrypted but no passphrase was supplied.
    #[error("the archive is encrypted and no passphrase was given")]
    PassphraseRequired,
    /// A store operation failed after the import was validated.
    #[error("store: {0}")]
    Store(String),
}

/// What an export wrote.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExportReport {
    pub out: String,
    pub nodes: usize,
    pub edges: usize,
    pub pending: usize,
    pub vectors: usize,
    pub encrypted: bool,
    pub bytes: usize,
}

/// What an import replaced.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ImportReport {
    pub imported: String,
    pub nodes: usize,
    pub edges: usize,
    pub vectors: usize,
}

/// Write a JSONL archive of the data directory.
///
/// `passphrase` encrypts the archive; it is required to read one back.
pub fn export(
    data_dir: &Path,
    out: &Path,
    passphrase: Option<&str>,
) -> Result<ExportReport, BackupError> {
    daemon::ensure_data_dir(data_dir)?;
    let _lock = DataDirLock::acquire(data_dir)?;
    let (store, _) = PersistentStore::open(StorageConfig::new(data_dir))?;

    let state = store.store().export_state();
    let vectors = store.vector_state();
    let mut jsonl = Vec::new();
    archive::export_jsonl(&state, &vectors, crate::unix_now(), &mut jsonl)
        .map_err(|error| BackupError::Archive(error.to_string()))?;
    let bytes = match passphrase {
        Some(passphrase) => archive::encrypt_archive(&jsonl, passphrase)
            .map_err(|error| BackupError::Archive(error.to_string()))?,
        None => jsonl,
    };

    let mut tmp_name = out.as_os_str().to_os_string();
    tmp_name.push(".tmp");
    let tmp = PathBuf::from(tmp_name);
    std::fs::write(&tmp, &bytes)?;
    std::fs::rename(&tmp, out)?;

    Ok(ExportReport {
        out: out.display().to_string(),
        nodes: state.nodes.len(),
        edges: state.edges.len(),
        pending: state.pending.len(),
        vectors: vectors.len(),
        encrypted: passphrase.is_some(),
        bytes: bytes.len(),
    })
}

/// Replace the data directory with a JSONL archive.
///
/// `force` must be set when the data directory already has memories. The
/// caller is responsible for stopping the daemon and for confirming the
/// destructive overwrite with the user.
pub fn import(
    data_dir: &Path,
    input: &Path,
    passphrase: Option<&str>,
    force: bool,
) -> Result<ImportReport, BackupError> {
    let bytes = std::fs::read(input)?;
    let plaintext = if archive::is_encrypted(&bytes) {
        let passphrase = passphrase.ok_or(BackupError::PassphraseRequired)?;
        archive::decrypt_archive(&bytes, passphrase)
            .map_err(|error| BackupError::Archive(error.to_string()))?
    } else {
        bytes
    };
    let imported = archive::import_jsonl(plaintext.as_slice())
        .map_err(|error| BackupError::Archive(error.to_string()))?;

    daemon::ensure_data_dir(data_dir)?;
    let _lock = DataDirLock::acquire(data_dir)?;
    let (mut store, _) = PersistentStore::open(StorageConfig::new(data_dir))?;
    if !force && !store.store().is_empty() {
        return Err(BackupError::NotEmpty);
    }

    let nodes = imported.store.nodes.len();
    let edges = imported.store.edges.len();
    let vectors = imported.vectors.len();
    store
        .replace_state(imported.store, imported.vectors, crate::unix_now())
        .map_err(|error| BackupError::Store(error.to_string()))?;

    Ok(ImportReport {
        imported: input.display().to_string(),
        nodes,
        edges,
        vectors,
    })
}
