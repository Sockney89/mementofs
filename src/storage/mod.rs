//! Durability: an append-only, CRC-checked WAL plus atomic binary snapshots.

pub mod persistent;
pub mod snapshot;
pub mod wal;

use thiserror::Error;

pub use persistent::{PersistentError, PersistentStore, SnapshotReport, StorageConfig};
pub use wal::{SyncPolicy, WalRecord};

/// Preamble written at the start of `wal.log`.
pub(crate) const WAL_MAGIC: &[u8; 8] = b"MEMFSWAL";
/// Preamble written at the start of `snapshot.bin`.
pub(crate) const SNAPSHOT_MAGIC: &[u8; 8] = b"MEMFSNAP";
/// On-disk WAL format version.
pub(crate) const WAL_VERSION: u16 = 2;
/// On-disk snapshot format version.
pub(crate) const SNAPSHOT_VERSION: u16 = 2;

pub(crate) const WAL_FILE: &str = "wal.log";
pub(crate) const SNAPSHOT_FILE: &str = "snapshot.bin";

/// Errors raised by the persistence layer.
#[derive(Debug, Error)]
pub enum StorageError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("encoding error: {0}")]
    Encode(#[from] postcard::Error),
    #[error("corrupt WAL at offset {offset}: {reason}")]
    CorruptWal { offset: u64, reason: String },
    #[error("corrupt snapshot: {0}")]
    CorruptSnapshot(String),
    #[error("unsupported {kind} format version {found} (supported: {supported})")]
    UnsupportedVersion {
        kind: &'static str,
        found: u16,
        supported: u16,
    },
}

/// Summary returned when a data directory is reopened.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecoveryReport {
    pub snapshot_loaded: bool,
    pub records_replayed: u64,
    pub bytes_truncated: u64,
    pub wal_bytes: u64,
}

pub(crate) fn checksum(bytes: &[u8]) -> u32 {
    let mut hasher = crc32fast::Hasher::new();
    hasher.update(bytes);
    hasher.finalize()
}
