//! Atomic binary snapshots of the authoritative store state.
//!
//! File layout:
//!
//! ```text
//! magic "MEMFSNAP" (8) + format version u16 LE + crc32 u32 LE + payload len u64 LE + payload
//! payload = postcard(SnapshotState)
//! ```
//!
//! Writes go to `snapshot.bin.tmp`, are fsynced, and are then atomically
//! renamed over `snapshot.bin`. Previous snapshots are copied to
//! `snapshot.bin.1`, `snapshot.bin.2`, ... for manual recovery. Loading is
//! strict: a bad header, checksum or payload is an error, never a silent reset.

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::{FORMAT_VERSION, SNAPSHOT_MAGIC, StorageError, checksum};
use crate::model::NodeId;
use crate::store::StoreState;

/// Fixed snapshot header length.
pub const SNAPSHOT_HEADER_LEN: u64 = 8 + 2 + 4 + 8;

/// Everything a snapshot persists.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct SnapshotState {
    pub format_version: u16,
    pub saved_at: i64,
    pub store: StoreState,
    /// Quantized embeddings, sorted by node id.
    pub vectors: Vec<(NodeId, Vec<i8>)>,
}

/// Write `state` to `path` atomically, keeping up to `backups` previous copies.
pub(crate) fn save(path: &Path, state: &SnapshotState, backups: usize) -> Result<(), StorageError> {
    let payload = postcard::to_stdvec(state)?;
    let len = u64::try_from(payload.len()).expect("payload length fits u64");

    let mut header = Vec::with_capacity(SNAPSHOT_HEADER_LEN as usize);
    header.extend_from_slice(SNAPSHOT_MAGIC);
    header.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
    header.extend_from_slice(&checksum(&payload).to_le_bytes());
    header.extend_from_slice(&len.to_le_bytes());

    let tmp = path.with_extension("bin.tmp");
    {
        let mut file = File::create(&tmp)?;
        file.write_all(&header)?;
        file.write_all(&payload)?;
        file.flush()?;
        file.sync_all()?;
    }
    rotate_backups(path, backups)?;
    fs::rename(&tmp, path)?;
    sync_parent_dir(path)?;
    Ok(())
}

/// Path of the `index`-th backup of `path`, e.g. `snapshot.bin.1`.
pub(crate) fn backup_path(path: &Path, index: usize) -> PathBuf {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "snapshot.bin".to_string());
    path.with_file_name(format!("{name}.{index}"))
}

/// Shift backups and copy the current snapshot into slot 1.
///
/// The current file stays in place until the atomic rename, so there is no
/// window where `snapshot.bin` is missing.
fn rotate_backups(path: &Path, backups: usize) -> Result<(), StorageError> {
    if backups == 0 || !path.exists() {
        return Ok(());
    }

    let _ = fs::remove_file(backup_path(path, backups));
    for index in (1..backups).rev() {
        let from = backup_path(path, index);
        if from.exists() {
            let to = backup_path(path, index + 1);
            let _ = fs::remove_file(&to);
            fs::rename(&from, &to)?;
        }
    }

    let first = backup_path(path, 1);
    let _ = fs::remove_file(&first);
    fs::copy(path, &first)?;
    std::fs::OpenOptions::new()
        .write(true)
        .open(&first)?
        .sync_all()?;
    Ok(())
}

/// Load a snapshot, or `None` when the file does not exist.
pub(crate) fn load(path: &Path) -> Result<Option<SnapshotState>, StorageError> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };

    if (bytes.len() as u64) < SNAPSHOT_HEADER_LEN {
        return Err(StorageError::CorruptSnapshot(
            "file is shorter than the fixed header".to_string(),
        ));
    }
    if &bytes[..8] != SNAPSHOT_MAGIC {
        return Err(StorageError::CorruptSnapshot("bad magic".to_string()));
    }
    let version = u16::from_le_bytes([bytes[8], bytes[9]]);
    if version != FORMAT_VERSION {
        return Err(StorageError::UnsupportedVersion {
            kind: "snapshot",
            found: version,
            supported: FORMAT_VERSION,
        });
    }
    let crc = u32::from_le_bytes(bytes[10..14].try_into().expect("4-byte crc"));
    let len = u64::from_le_bytes(bytes[14..22].try_into().expect("8-byte length"));
    let payload = &bytes[SNAPSHOT_HEADER_LEN as usize..];
    if payload.len() as u64 != len {
        return Err(StorageError::CorruptSnapshot(format!(
            "payload length mismatch: header says {len}, file has {}",
            payload.len()
        )));
    }
    if checksum(payload) != crc {
        return Err(StorageError::CorruptSnapshot(
            "checksum mismatch".to_string(),
        ));
    }

    let state: SnapshotState = postcard::from_bytes(payload).map_err(|error| {
        StorageError::CorruptSnapshot(format!("cannot decode payload: {error}"))
    })?;
    if state.format_version != FORMAT_VERSION {
        return Err(StorageError::UnsupportedVersion {
            kind: "snapshot payload",
            found: state.format_version,
            supported: FORMAT_VERSION,
        });
    }
    Ok(Some(state))
}

#[cfg(unix)]
fn sync_parent_dir(path: &Path) -> Result<(), StorageError> {
    if let Some(parent) = path.parent() {
        File::open(parent)?.sync_all()?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn sync_parent_dir(_path: &Path) -> Result<(), StorageError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contract::WriteInput;
    use crate::model::TtlTier;
    use crate::store::MemoryStore;

    fn state() -> SnapshotState {
        let mut store = MemoryStore::new();
        store
            .write(
                WriteInput::new(
                    "/projects/demo/a",
                    "Demo title",
                    "A sufficiently long one-line summary.",
                    "Body with [[/projects/demo/b]].",
                    vec!["demo".to_string(), "test".to_string()],
                    TtlTier::Sprint,
                ),
                1_000,
            )
            .unwrap();
        SnapshotState {
            format_version: FORMAT_VERSION,
            saved_at: 1_000,
            store: store.export_state(),
            vectors: Vec::new(),
        }
    }

    #[test]
    fn round_trips_state() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("snapshot.bin");
        assert!(load(&path).unwrap().is_none());

        let expected = state();
        save(&path, &expected, 0).unwrap();
        let loaded = load(&path).unwrap().unwrap();
        assert_eq!(loaded, expected);
        assert!(!dir.path().join("snapshot.bin.tmp").exists());
    }

    #[test]
    fn rejects_bad_magic() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("snapshot.bin");
        save(&path, &state(), 0).unwrap();
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[0] = b'X';
        std::fs::write(&path, &bytes).unwrap();
        assert!(matches!(
            load(&path),
            Err(StorageError::CorruptSnapshot(reason)) if reason.contains("magic")
        ));
    }

    #[test]
    fn rejects_bad_checksum() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("snapshot.bin");
        save(&path, &state(), 0).unwrap();
        let mut bytes = std::fs::read(&path).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0xff;
        std::fs::write(&path, &bytes).unwrap();
        assert!(matches!(
            load(&path),
            Err(StorageError::CorruptSnapshot(reason)) if reason.contains("checksum")
        ));
    }

    #[test]
    fn rejects_unsupported_version() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("snapshot.bin");
        save(&path, &state(), 0).unwrap();
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[8..10].copy_from_slice(&42u16.to_le_bytes());
        std::fs::write(&path, &bytes).unwrap();
        assert!(matches!(
            load(&path),
            Err(StorageError::UnsupportedVersion {
                kind: "snapshot",
                ..
            })
        ));
    }

    #[test]
    fn backups_rotate_and_retain_the_configured_count() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("snapshot.bin");
        let states: Vec<SnapshotState> = (0..4)
            .map(|i| {
                let mut state = state();
                state.saved_at = i;
                state
            })
            .collect();

        for state in &states {
            save(&path, state, 2).unwrap();
        }

        assert_eq!(load(&path).unwrap().unwrap(), states[3]);
        assert_eq!(load(&backup_path(&path, 1)).unwrap().unwrap(), states[2]);
        assert_eq!(load(&backup_path(&path, 2)).unwrap().unwrap(), states[1]);
        assert!(!backup_path(&path, 3).exists());
    }

    #[test]
    fn zero_backups_keeps_no_copies() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("snapshot.bin");
        let mut first = state();
        first.saved_at = 1;
        let mut second = state();
        second.saved_at = 2;

        save(&path, &first, 0).unwrap();
        save(&path, &second, 0).unwrap();

        assert_eq!(load(&path).unwrap().unwrap(), second);
        assert!(!backup_path(&path, 1).exists());
    }
}
