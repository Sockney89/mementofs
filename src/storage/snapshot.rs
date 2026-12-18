//! Atomic binary snapshots of the authoritative store state.
//!
//! File layout:
//!
//! ```text
//! magic "MEMFSNAP" (8) + format version u16 LE + crc32 u32 LE + payload len u64 LE + payload
//! payload = postcard(SnapshotState)
//! ```
//!
//! The payload is streamed field by field in the exact struct order, so it is
//! byte-compatible with `postcard::to_stdvec(&SnapshotState)` while avoiding a
//! second full copy in memory. Writes go to `snapshot.bin.tmp`, are fsynced,
//! and are then atomically renamed over `snapshot.bin`. Previous snapshots are
//! hard-linked (or copied, if links are unsupported) to `snapshot.bin.1`,
//! `snapshot.bin.2`, ... for manual recovery. Loading is strict: a bad header,
//! checksum or payload is an error, never a silent reset.

use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::{SNAPSHOT_MAGIC, SNAPSHOT_VERSION, StorageError};
use crate::model::NodeId;
use crate::store::{MemoryStore, StoreState};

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

/// Write a snapshot of the in-memory store without cloning it.
pub(crate) fn save_store(
    path: &Path,
    store: &MemoryStore,
    vectors: &[(NodeId, Vec<i8>)],
    saved_at: i64,
    backups: usize,
) -> Result<(), StorageError> {
    write_snapshot(path, backups, |writer| {
        encode(&SNAPSHOT_VERSION, writer)?;
        encode(&saved_at, writer)?;
        encode(&store.next_id(), writer)?;

        encode(&store.len(), writer)?;
        for node in store.iter_nodes_by_path() {
            encode(node, writer)?;
        }

        encode(&store.outbound_edge_count(), writer)?;
        for (source, target, relation, origin) in store.iter_outbound_edges() {
            encode(&source, writer)?;
            encode(&target, writer)?;
            encode(&relation, writer)?;
            encode(&origin, writer)?;
        }

        encode(&store.pending_count(), writer)?;
        for (path, source, relation, origin) in store.iter_pending_links() {
            encode(&path, writer)?;
            encode(&source, writer)?;
            encode(&relation, writer)?;
            encode(&origin, writer)?;
        }

        encode(&vectors.len(), writer)?;
        for (node_id, vector) in vectors {
            encode(node_id, writer)?;
            encode(vector, writer)?;
        }
        Ok(())
    })
}

/// Write a snapshot from an already-exported state (background compaction).
pub(crate) fn save_state(
    path: &Path,
    state: &StoreState,
    vectors: &[(NodeId, Vec<i8>)],
    saved_at: i64,
) -> Result<(), StorageError> {
    write_payload(path, |writer| {
        encode(&SNAPSHOT_VERSION, writer)?;
        encode(&saved_at, writer)?;
        encode(&state.next_id, writer)?;

        encode(&state.nodes.len(), writer)?;
        for node in &state.nodes {
            encode(node, writer)?;
        }
        encode(&state.edges.len(), writer)?;
        for edge in &state.edges {
            encode(edge, writer)?;
        }
        encode(&state.pending.len(), writer)?;
        for pending in &state.pending {
            encode(pending, writer)?;
        }
        encode(&vectors.len(), writer)?;
        for (node_id, vector) in vectors {
            encode(node_id, writer)?;
            encode(vector, writer)?;
        }
        Ok(())
    })
}

fn encode<T: Serialize>(value: &T, writer: &mut dyn Write) -> Result<(), StorageError> {
    postcard::to_io(value, writer)?;
    Ok(())
}

/// Write a streamed payload to `path` behind a placeholder header, then patch
/// CRC and length. `path` is the final file; callers handle rotation.
fn write_payload<F>(path: &Path, payload: F) -> Result<(), StorageError>
where
    F: FnOnce(&mut dyn Write) -> Result<(), StorageError>,
{
    let profile = std::env::var("MEMENTOFS_PROFILE_OPEN").ok().as_deref() == Some("1");
    let started = std::time::Instant::now();
    {
        let mut writer = BufWriter::new(File::create(path)?);

        let mut header = Vec::with_capacity(SNAPSHOT_HEADER_LEN as usize);
        header.extend_from_slice(SNAPSHOT_MAGIC);
        header.extend_from_slice(&SNAPSHOT_VERSION.to_le_bytes());
        header.extend_from_slice(&0u32.to_le_bytes());
        header.extend_from_slice(&0u64.to_le_bytes());
        writer.write_all(&header)?;

        let (crc, len) = {
            let mut crc_writer = CrcWriter::new(&mut writer);
            {
                // Buffer payload writes so the CRC sees large chunks.
                let mut buffered = BufWriter::with_capacity(1024 * 1024, &mut crc_writer);
                payload(&mut buffered)?;
                buffered.flush()?;
            }
            (crc_writer.hasher.finalize(), crc_writer.len)
        };

        writer.flush()?;
        let file = writer.get_mut();
        file.seek(SeekFrom::Start(0))?;
        let mut header = Vec::with_capacity(SNAPSHOT_HEADER_LEN as usize);
        header.extend_from_slice(SNAPSHOT_MAGIC);
        header.extend_from_slice(&SNAPSHOT_VERSION.to_le_bytes());
        header.extend_from_slice(&crc.to_le_bytes());
        header.extend_from_slice(&len.to_le_bytes());
        file.write_all(&header)?;
        file.seek(SeekFrom::End(0))?;
        file.sync_all()?;

        if profile {
            eprintln!(
                "mementofs snapshot profile: payload_and_write={:?} bytes={len}",
                started.elapsed()
            );
        }
    }

    Ok(())
}

/// Write a snapshot atomically, rotating backups first.
fn write_snapshot<F>(path: &Path, backups: usize, payload: F) -> Result<(), StorageError>
where
    F: FnOnce(&mut dyn Write) -> Result<(), StorageError>,
{
    let tmp = temp_path(path, ".tmp");
    write_payload(&tmp, payload)?;
    rotate_backups(path, backups)?;
    fs::rename(&tmp, path)?;
    sync_parent_dir(path)?;
    Ok(())
}

/// Install a completed staged snapshot as the current one.
pub(crate) fn install(staging: &Path, path: &Path, backups: usize) -> Result<(), StorageError> {
    rotate_backups(path, backups)?;
    fs::rename(staging, path)?;
    sync_parent_dir(path)?;
    Ok(())
}

fn temp_path(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

/// Load a snapshot, or `None` when the file does not exist.
pub(crate) fn load(path: &Path) -> Result<Option<SnapshotState>, StorageError> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let file_len = file.metadata()?.len();
    let mut reader = BufReader::new(file);

    let mut header = [0u8; SNAPSHOT_HEADER_LEN as usize];
    reader.read_exact(&mut header).map_err(|_| {
        StorageError::CorruptSnapshot("file is shorter than the fixed header".to_string())
    })?;
    if &header[..8] != SNAPSHOT_MAGIC {
        return Err(StorageError::CorruptSnapshot("bad magic".to_string()));
    }
    let version = u16::from_le_bytes([header[8], header[9]]);
    if version != SNAPSHOT_VERSION {
        return Err(StorageError::UnsupportedVersion {
            kind: "snapshot",
            found: version,
            supported: SNAPSHOT_VERSION,
        });
    }
    let crc = u32::from_le_bytes(header[10..14].try_into().expect("4-byte crc"));
    let len = u64::from_le_bytes(header[14..22].try_into().expect("8-byte length"));
    if file_len != SNAPSHOT_HEADER_LEN + len {
        return Err(StorageError::CorruptSnapshot(format!(
            "payload length mismatch: header says {len}, file has {}",
            file_len.saturating_sub(SNAPSHOT_HEADER_LEN)
        )));
    }

    let crc_reader = CrcReader::new(reader.take(len));
    let mut buffered = BufReader::with_capacity(1024 * 1024, crc_reader);
    let mut scratch = [0u8; 4096];
    let state = {
        let (state, _) = postcard::from_io::<SnapshotState, _>((&mut buffered, &mut scratch))
            .map_err(|error| {
                StorageError::CorruptSnapshot(format!("cannot decode payload: {error}"))
            })?;
        state
    };
    let crc_reader = buffered.into_inner();

    if crc_reader.count != len {
        return Err(StorageError::CorruptSnapshot(
            "payload was not fully consumed".to_string(),
        ));
    }
    let hasher = crc_reader.hasher;
    if hasher.finalize() != crc {
        return Err(StorageError::CorruptSnapshot(
            "checksum mismatch".to_string(),
        ));
    }
    if state.format_version != SNAPSHOT_VERSION {
        return Err(StorageError::UnsupportedVersion {
            kind: "snapshot payload",
            found: state.format_version,
            supported: SNAPSHOT_VERSION,
        });
    }
    Ok(Some(state))
}

struct CrcWriter<W: Write> {
    inner: W,
    hasher: crc32fast::Hasher,
    len: u64,
}

impl<W: Write> CrcWriter<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            hasher: crc32fast::Hasher::new(),
            len: 0,
        }
    }
}

impl<W: Write> Write for CrcWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let written = self.inner.write(buf)?;
        self.hasher.update(&buf[..written]);
        self.len += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

struct CrcReader<R: Read> {
    inner: R,
    hasher: crc32fast::Hasher,
    count: u64,
}

impl<R: Read> CrcReader<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            hasher: crc32fast::Hasher::new(),
            count: 0,
        }
    }
}

impl<R: Read> Read for CrcReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = self.inner.read(buf)?;
        self.hasher.update(&buf[..read]);
        self.count += read as u64;
        Ok(read)
    }
}

/// Path of the `index`-th backup of `path`, e.g. `snapshot.bin.1`.
pub(crate) fn backup_path(path: &Path, index: usize) -> PathBuf {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "snapshot.bin".to_string());
    path.with_file_name(format!("{name}.{index}"))
}

/// Shift backups and retain the current snapshot in slot 1.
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
    // Snapshots are immutable, so a hard link is both safe and instant.
    if fs::hard_link(path, &first).is_err() {
        fs::copy(path, &first)?;
        std::fs::OpenOptions::new()
            .write(true)
            .open(&first)?
            .sync_all()?;
    }
    Ok(())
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
    use proptest::prelude::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]
        #[test]
        fn arbitrary_bytes_never_panic_in_load(bytes in prop::collection::vec(any::<u8>(), 0..2048)) {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("snapshot.bin");
            std::fs::write(&path, &bytes).unwrap();
            let _ = load(&path);
        }
    }

    fn store() -> (MemoryStore, Vec<(NodeId, Vec<i8>)>) {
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
        store
            .write(
                WriteInput::new(
                    "/projects/demo/b",
                    "Second title",
                    "Another sufficiently long summary.",
                    "Second body.",
                    vec!["demo".to_string(), "other".to_string()],
                    TtlTier::Permanent,
                ),
                1_001,
            )
            .unwrap();
        (store, vec![(0, vec![1, -2, 3])])
    }

    fn expected(store: &MemoryStore, vectors: &[(NodeId, Vec<i8>)]) -> SnapshotState {
        SnapshotState {
            format_version: SNAPSHOT_VERSION,
            saved_at: 1_000,
            store: store.export_state(),
            vectors: vectors.to_vec(),
        }
    }

    #[test]
    fn empty_store_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("snapshot.bin");
        let store = MemoryStore::new();
        save_store(&path, &store, &[], 1, 0).unwrap();

        let loaded = load(&path).unwrap().unwrap();
        assert_eq!(loaded.saved_at, 1);
        assert!(loaded.store.nodes.is_empty());
        assert!(loaded.store.edges.is_empty());
    }

    #[test]
    fn streamed_payload_is_the_v2_postcard_layout() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("snapshot.bin");
        let (store, vectors) = store();
        save_store(&path, &store, &vectors, 1_000, 0).unwrap();

        let bytes = std::fs::read(&path).unwrap();
        let payload = &bytes[SNAPSHOT_HEADER_LEN as usize..];
        // The old decoder must read the streamed payload unchanged.
        let decoded: SnapshotState = postcard::from_bytes(payload).unwrap();
        assert_eq!(decoded, expected(&store, &vectors));
        assert_eq!(load(&path).unwrap().unwrap(), decoded);
        assert!(!dir.path().join("snapshot.bin.tmp").exists());
    }

    #[test]
    fn rejects_bad_magic() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("snapshot.bin");
        let (store, vectors) = store();
        save_store(&path, &store, &vectors, 1_000, 0).unwrap();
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
        let (store, vectors) = store();
        save_store(&path, &store, &vectors, 1_000, 0).unwrap();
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
    fn rejects_truncated_payload() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("snapshot.bin");
        let (store, vectors) = store();
        save_store(&path, &store, &vectors, 1_000, 0).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        std::fs::write(&path, &bytes[..bytes.len() - 3]).unwrap();
        assert!(matches!(
            load(&path),
            Err(StorageError::CorruptSnapshot(reason)) if reason.contains("length mismatch")
        ));
    }

    #[test]
    fn rejects_unsupported_version() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("snapshot.bin");
        let (store, vectors) = store();
        save_store(&path, &store, &vectors, 1_000, 0).unwrap();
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
        let (store, vectors) = store();

        for saved_at in 0..4 {
            save_store(&path, &store, &vectors, saved_at, 2).unwrap();
        }

        assert_eq!(load(&path).unwrap().unwrap().saved_at, 3);
        assert_eq!(load(&backup_path(&path, 1)).unwrap().unwrap().saved_at, 2);
        assert_eq!(load(&backup_path(&path, 2)).unwrap().unwrap().saved_at, 1);
        assert!(!backup_path(&path, 3).exists());
    }

    #[test]
    fn zero_backups_keeps_no_copies() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("snapshot.bin");
        let (store, vectors) = store();
        save_store(&path, &store, &vectors, 1, 0).unwrap();
        save_store(&path, &store, &vectors, 2, 0).unwrap();

        assert_eq!(load(&path).unwrap().unwrap().saved_at, 2);
        assert!(!backup_path(&path, 1).exists());
    }

    #[test]
    fn stale_tmp_file_is_ignored_by_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("snapshot.bin");
        let (store, vectors) = store();
        save_store(&path, &store, &vectors, 1, 0).unwrap();

        std::fs::write(dir.path().join("snapshot.bin.tmp"), b"garbage").unwrap();
        assert_eq!(load(&path).unwrap().unwrap().saved_at, 1);
    }

    #[test]
    fn rotated_backup_does_not_disturb_the_current_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("snapshot.bin");
        let (store, vectors) = store();
        save_store(&path, &store, &vectors, 1, 2).unwrap();
        save_store(&path, &store, &vectors, 2, 2).unwrap();

        // Crash window: backups rotated, the new snapshot not yet renamed in.
        rotate_backups(&path, 2).unwrap();
        assert_eq!(load(&path).unwrap().unwrap().saved_at, 2);
        assert_eq!(load(&backup_path(&path, 1)).unwrap().unwrap().saved_at, 2);
        assert_eq!(load(&backup_path(&path, 2)).unwrap().unwrap().saved_at, 1);
    }

    struct FailAfter {
        remaining: usize,
    }

    impl Write for FailAfter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.remaining == 0 {
                return Err(io::Error::new(io::ErrorKind::WriteZero, "disk full"));
            }
            let written = buf.len().min(self.remaining);
            self.remaining -= written;
            Ok(written)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn writer_errors_propagate_instead_of_being_swallowed() {
        let mut writer = CrcWriter::new(FailAfter { remaining: 5 });
        assert!(encode(&vec![0u8; 100], &mut writer).is_err());
    }

    #[test]
    fn save_state_matches_save_store_for_the_same_state() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("from-store.bin");
        let second = dir.path().join("from-state.bin");
        let (store, vectors) = store();
        let state = store.export_state();

        save_store(&first, &store, &vectors, 1_000, 0).unwrap();
        save_state(&second, &state, &vectors, 1_000).unwrap();

        assert_eq!(load(&first).unwrap(), load(&second).unwrap());
    }
}
