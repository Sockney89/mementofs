//! Append-only, CRC32-framed write-ahead log.
//!
//! File layout:
//!
//! ```text
//! header: magic "MEMFSWAL" (8 bytes) + format version (u16 LE)
//! frames: [ crc32 u32 LE ][ len u32 LE ][ payload ]
//! payload = postcard(WalFrame { records })
//! ```
//!
//! One frame carries all records of a single logical mutation, so a mutation
//! is atomic under the frame checksum. A torn or corrupt tail is detected on
//! replay and truncated by the recovery path.

use std::fs::{File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::{StorageError, WAL_MAGIC, WAL_VERSION, checksum};
use crate::model::{EdgeRelation, MemoryNode, NodeId};

/// Header length: 8-byte magic + 2-byte version.
pub const WAL_HEADER_LEN: u64 = 10;
/// Frame header length: 4-byte CRC + 4-byte payload length.
pub const FRAME_HEADER_LEN: u64 = 8;
/// Upper bound for a single frame payload, protecting recovery from corrupt lengths.
pub const MAX_FRAME_LEN: u32 = 16 * 1024 * 1024;

/// A mutation recorded in the WAL.
///
/// These mirror the specification's `WalRecord`, with one extension:
/// [`WalRecord::UnlinkRelation`] removes a single typed edge, because the
/// specification's relation-less `UnlinkNodes` cannot distinguish parallel
/// edges between the same pair of nodes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum WalRecord {
    UpsertNode {
        node: Box<MemoryNode>,
        explicit_edges: Vec<(String, EdgeRelation)>,
        embedding: Option<Vec<i8>>,
    },
    DeleteNode {
        id: NodeId,
        timestamp: i64,
    },
    LinkNodes {
        source: NodeId,
        target: NodeId,
        relation: EdgeRelation,
    },
    UnlinkNodes {
        source: NodeId,
        target: NodeId,
    },
    /// Extension: remove one typed edge between two nodes.
    UnlinkRelation {
        source: NodeId,
        target: NodeId,
        relation: EdgeRelation,
    },
    MarkSuperseded {
        old_id: NodeId,
        new_id: NodeId,
        timestamp: i64,
    },
    /// Flushed lazily/batched so reads stay lock-free and never block on disk I/O.
    TouchBatch {
        touches: Vec<(NodeId, u32, i64, Option<i64>)>,
    },
}

/// The payload of one WAL frame: the records of a single logical mutation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WalFrame {
    pub records: Vec<WalRecord>,
}

impl WalFrame {
    pub fn new(records: Vec<WalRecord>) -> Self {
        Self { records }
    }
}

/// Whether mutations are fsynced before returning.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SyncPolicy {
    /// `sync_data` after every mutation frame (durable content).
    #[default]
    Always,
    /// Write to the OS only; used for best-effort touch batches and tests.
    Never,
}

/// Append-only WAL writer.
pub struct WalWriter {
    path: PathBuf,
    writer: Option<BufWriter<File>>,
    bytes: u64,
    records: u64,
    #[cfg(test)]
    fail_after: Option<u64>,
}

impl WalWriter {
    /// Open (or initialize) `path` for appending.
    pub fn open(path: impl Into<PathBuf>) -> Result<Self, StorageError> {
        let path = path.into();
        let len = match std::fs::metadata(&path) {
            Ok(metadata) => metadata.len(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => 0,
            Err(error) => return Err(error.into()),
        };
        if len < WAL_HEADER_LEN {
            initialize(&path)?;
        } else {
            validate_header(&path)?;
        }

        let mut file = OpenOptions::new().read(true).write(true).open(&path)?;
        file.seek(SeekFrom::End(0))?;
        let bytes = file.metadata()?.len();
        Ok(Self {
            path,
            writer: Some(BufWriter::new(file)),
            bytes,
            records: 0,
            #[cfg(test)]
            fail_after: None,
        })
    }

    /// Append one frame, optionally fsyncing it.
    pub fn append(&mut self, frame: &WalFrame, sync: SyncPolicy) -> Result<(), StorageError> {
        #[cfg(test)]
        if let Some(remaining) = self.fail_after.as_mut() {
            if *remaining == 0 {
                return Err(StorageError::Io(io::Error::other(
                    "injected WAL append failure",
                )));
            }
            *remaining -= 1;
        }

        let payload = postcard::to_stdvec(frame)?;
        let len = u32::try_from(payload.len()).map_err(|_| StorageError::CorruptWal {
            offset: self.bytes,
            reason: "frame payload exceeds the u32 length field".to_string(),
        })?;

        let mut header = [0u8; FRAME_HEADER_LEN as usize];
        header[..4].copy_from_slice(&checksum(&payload).to_le_bytes());
        header[4..].copy_from_slice(&len.to_le_bytes());

        let writer = self.writer.as_mut().expect("WAL writer is open");
        writer.write_all(&header)?;
        writer.write_all(&payload)?;
        writer.flush()?;
        if sync == SyncPolicy::Always {
            writer.get_ref().sync_data()?;
        }

        self.bytes += FRAME_HEADER_LEN + payload.len() as u64;
        self.records += frame.records.len() as u64;
        Ok(())
    }

    /// Flush buffered bytes and fsync the file.
    pub fn sync(&mut self) -> Result<(), StorageError> {
        let writer = self.writer.as_mut().expect("WAL writer is open");
        writer.flush()?;
        writer.get_ref().sync_data()?;
        Ok(())
    }

    /// Bytes currently in the WAL, including the header.
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// Records appended by this writer since it was opened or reset.
    pub fn records(&self) -> u64 {
        self.records
    }

    /// Truncate the WAL and rewrite its header (used after a snapshot).
    /// Test hook: fail the append after `appends` successful ones.
    #[cfg(test)]
    pub(crate) fn fail_after(&mut self, appends: u64) {
        self.fail_after = Some(appends);
    }

    /// Truncate the WAL and rewrite its header (used after a snapshot).
    pub fn reset(&mut self) -> Result<(), StorageError> {
        let writer = self.writer.as_mut().expect("WAL writer is open");
        writer.flush()?;
        let file = writer.get_mut();
        file.set_len(0)?;
        file.seek(SeekFrom::Start(0))?;
        file.write_all(WAL_MAGIC)?;
        file.write_all(&WAL_VERSION.to_le_bytes())?;
        file.sync_data()?;
        self.bytes = WAL_HEADER_LEN;
        self.records = 0;
        Ok(())
    }

    /// Drop records before `offset` by atomically rewriting the WAL.
    ///
    /// The suffix after `offset` is preserved. The caller must ensure no
    /// appends can interleave (the store lock is held).
    pub fn checkpoint(&mut self, offset: u64) -> Result<(), StorageError> {
        let mut writer = self.writer.take().expect("WAL writer is open");
        writer.flush()?;
        // Release the handle so the atomic rename works on Windows too.
        drop(writer);

        let offset = offset.clamp(WAL_HEADER_LEN, self.bytes);
        let result = self.rewrite_from(offset);

        // Reopen whatever is at the path now (the old file on failure).
        let mut file = OpenOptions::new().read(true).write(true).open(&self.path)?;
        file.seek(SeekFrom::End(0))?;
        self.bytes = file.metadata()?.len();
        self.records = 0;
        self.writer = Some(BufWriter::new(file));
        result
    }

    fn rewrite_from(&self, offset: u64) -> Result<(), StorageError> {
        let tmp = self.path.with_extension("log.checkpoint");
        {
            let mut source = File::open(&self.path)?;
            source.seek(SeekFrom::Start(offset))?;
            let mut target = BufWriter::new(File::create(&tmp)?);
            target.write_all(WAL_MAGIC)?;
            target.write_all(&WAL_VERSION.to_le_bytes())?;
            io::copy(&mut source, &mut target)?;
            target.flush()?;
            target.get_ref().sync_all()?;
        }
        std::fs::rename(&tmp, &self.path)?;
        Ok(())
    }
}

/// Result of scanning a WAL: every complete record plus the offset of the last
/// valid frame (the truncation point for a torn tail).
#[derive(Debug, Clone, PartialEq)]
pub struct WalReplay {
    pub records: Vec<WalRecord>,
    pub valid_offset: u64,
    pub file_len: u64,
}

impl WalReplay {
    pub fn bytes_truncated(&self) -> u64 {
        self.file_len.saturating_sub(self.valid_offset)
    }
}

/// Replay every complete frame in `path`.
///
/// A missing or empty file replays as empty. A corrupt/truncated tail stops the
/// scan at the last valid offset; it is not an error. A bad header is an error.
pub fn replay(path: &Path) -> Result<WalReplay, StorageError> {
    let file_len = match std::fs::metadata(path) {
        Ok(metadata) => metadata.len(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(WalReplay {
                records: Vec::new(),
                valid_offset: 0,
                file_len: 0,
            });
        }
        Err(error) => return Err(error.into()),
    };

    if file_len < WAL_HEADER_LEN {
        // A torn header can hold no records; recovery truncates and reinitializes.
        return Ok(WalReplay {
            records: Vec::new(),
            valid_offset: 0,
            file_len,
        });
    }

    validate_header(path)?;

    let mut reader = BufReader::new(File::open(path)?);
    reader.seek(SeekFrom::Start(WAL_HEADER_LEN))?;

    let mut records = Vec::new();
    let mut valid_offset = WAL_HEADER_LEN;

    loop {
        let mut header = [0u8; FRAME_HEADER_LEN as usize];
        match reader.read_exact(&mut header) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => break,
            Err(error) => return Err(error.into()),
        }

        let crc = u32::from_le_bytes(header[..4].try_into().expect("4-byte crc"));
        let len = u32::from_le_bytes(header[4..].try_into().expect("4-byte length"));
        if len > MAX_FRAME_LEN {
            break;
        }

        let mut payload = vec![0u8; len as usize];
        if reader.read_exact(&mut payload).is_err() {
            break;
        }
        if checksum(&payload) != crc {
            break;
        }
        match postcard::from_bytes::<WalFrame>(&payload) {
            Ok(frame) => {
                records.extend(frame.records);
                valid_offset += FRAME_HEADER_LEN + len as u64;
            }
            Err(_) => break,
        }
    }

    Ok(WalReplay {
        records,
        valid_offset,
        file_len,
    })
}

fn initialize(path: &Path) -> Result<(), StorageError> {
    let mut file = File::create(path)?;
    file.write_all(WAL_MAGIC)?;
    file.write_all(&WAL_VERSION.to_le_bytes())?;
    file.sync_all()?;
    Ok(())
}

fn validate_header(path: &Path) -> Result<(), StorageError> {
    let mut file = File::open(path)?;
    let mut header = [0u8; WAL_HEADER_LEN as usize];
    file.read_exact(&mut header)
        .map_err(|_| StorageError::CorruptWal {
            offset: 0,
            reason: "truncated WAL header".to_string(),
        })?;
    if &header[..8] != WAL_MAGIC {
        return Err(StorageError::CorruptWal {
            offset: 0,
            reason: "bad WAL magic".to_string(),
        });
    }
    let version = u16::from_le_bytes([header[8], header[9]]);
    if version != WAL_VERSION {
        return Err(StorageError::UnsupportedVersion {
            kind: "wal",
            found: version,
            supported: WAL_VERSION,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::TtlTier;
    use proptest::prelude::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]
        #[test]
        fn arbitrary_bytes_never_panic_in_replay(bytes in prop::collection::vec(any::<u8>(), 0..2048)) {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("wal.log");
            std::fs::write(&path, &bytes).unwrap();
            let _ = replay(&path);
        }
    }

    fn node(id: NodeId, path: &str) -> MemoryNode {
        MemoryNode {
            id,
            path: path.to_string(),
            title: "Demo node".to_string(),
            summary: "A sufficiently long one-line summary.".to_string(),
            body: "Body.".to_string(),
            tags: vec!["demo".to_string(), "test".to_string()],
            ttl_tier: TtlTier::Sprint,
            base_importance: 0.5,
            created_at: 1,
            updated_at: 1,
            last_accessed_at: 1,
            access_count: 0,
            expires_at: Some(1_000),
            superseded_by: None,
        }
    }

    fn frame(records: Vec<WalRecord>) -> WalFrame {
        WalFrame::new(records)
    }

    fn append(writer: &mut WalWriter, frame: &WalFrame) {
        writer.append(frame, SyncPolicy::Never).unwrap();
    }

    #[test]
    fn round_trips_frames_and_records() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wal.log");
        let first = frame(vec![WalRecord::UpsertNode {
            node: Box::new(node(1, "/projects/demo/a")),
            explicit_edges: vec![("/projects/demo/b".to_string(), EdgeRelation::Calls)],
            embedding: None,
        }]);
        let second = frame(vec![
            WalRecord::LinkNodes {
                source: 1,
                target: 2,
                relation: EdgeRelation::DependsOn,
            },
            WalRecord::TouchBatch {
                touches: vec![(1, 3, 42, Some(900))],
            },
        ]);

        {
            let mut writer = WalWriter::open(&path).unwrap();
            append(&mut writer, &first);
            append(&mut writer, &second);
            writer.sync().unwrap();
        }

        let replay = replay(&path).unwrap();
        assert_eq!(replay.records.len(), 3);
        assert_eq!(replay.records[0], first.records[0]);
        assert_eq!(replay.records[1], second.records[0]);
        assert_eq!(replay.records[2], second.records[1]);
        assert_eq!(replay.valid_offset, replay.file_len);
        assert_eq!(replay.bytes_truncated(), 0);
    }

    #[test]
    fn corrupt_payload_stops_at_last_valid_frame() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wal.log");
        {
            let mut writer = WalWriter::open(&path).unwrap();
            append(
                &mut writer,
                &frame(vec![WalRecord::DeleteNode {
                    id: 1,
                    timestamp: 2,
                }]),
            );
            writer.sync().unwrap();
        }
        let mut bytes = std::fs::read(&path).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0xff;
        std::fs::write(&path, &bytes).unwrap();

        let replay = replay(&path).unwrap();
        assert!(replay.records.is_empty());
        assert_eq!(replay.valid_offset, WAL_HEADER_LEN);
        assert_eq!(
            replay.bytes_truncated(),
            bytes.len() as u64 - WAL_HEADER_LEN
        );
    }

    #[test]
    fn truncated_payload_is_a_torn_tail() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wal.log");
        {
            let mut writer = WalWriter::open(&path).unwrap();
            append(
                &mut writer,
                &frame(vec![WalRecord::DeleteNode {
                    id: 1,
                    timestamp: 2,
                }]),
            );
            writer.sync().unwrap();
        }
        let len = std::fs::metadata(&path).unwrap().len();
        let file = OpenOptions::new().write(true).open(&path).unwrap();
        file.set_len(len - 3).unwrap();

        let replay = replay(&path).unwrap();
        assert!(replay.records.is_empty());
        assert_eq!(replay.valid_offset, WAL_HEADER_LEN);
    }

    #[test]
    fn keeps_complete_frames_before_a_torn_tail() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wal.log");
        let first = frame(vec![WalRecord::UnlinkNodes {
            source: 1,
            target: 2,
        }]);
        {
            let mut writer = WalWriter::open(&path).unwrap();
            append(&mut writer, &first);
            append(
                &mut writer,
                &frame(vec![WalRecord::UnlinkRelation {
                    source: 1,
                    target: 2,
                    relation: EdgeRelation::Calls,
                }]),
            );
            writer.sync().unwrap();
        }
        let len = std::fs::metadata(&path).unwrap().len();
        let file = OpenOptions::new().write(true).open(&path).unwrap();
        file.set_len(len - 2).unwrap();

        let replay = replay(&path).unwrap();
        assert_eq!(replay.records, first.records);
        assert_eq!(replay.records.len(), 1);
    }

    #[test]
    fn oversized_length_is_rejected_as_tail() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wal.log");
        {
            let mut writer = WalWriter::open(&path).unwrap();
            append(
                &mut writer,
                &frame(vec![WalRecord::DeleteNode {
                    id: 1,
                    timestamp: 2,
                }]),
            );
            writer.sync().unwrap();
        }
        let mut bytes = std::fs::read(&path).unwrap();
        let len_offset = WAL_HEADER_LEN as usize + 4;
        bytes[len_offset..len_offset + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        std::fs::write(&path, &bytes).unwrap();

        let replay = replay(&path).unwrap();
        assert!(replay.records.is_empty());
        assert_eq!(replay.valid_offset, WAL_HEADER_LEN);
    }

    #[test]
    fn unsupported_version_is_a_hard_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wal.log");
        {
            let mut writer = WalWriter::open(&path).unwrap();
            append(&mut writer, &frame(vec![]));
            writer.sync().unwrap();
        }
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[8..10].copy_from_slice(&99u16.to_le_bytes());
        std::fs::write(&path, &bytes).unwrap();

        assert!(matches!(
            replay(&path),
            Err(StorageError::UnsupportedVersion { kind: "wal", .. })
        ));
    }

    #[test]
    fn missing_and_header_only_wal_replay_as_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wal.log");
        let missing = replay(&path).unwrap();
        assert_eq!(
            missing,
            WalReplay {
                records: vec![],
                valid_offset: 0,
                file_len: 0
            }
        );

        let mut writer = WalWriter::open(&path).unwrap();
        writer.sync().unwrap();
        let replayed = replay(&path).unwrap();
        assert!(replayed.records.is_empty());
        assert_eq!(replayed.valid_offset, WAL_HEADER_LEN);
        assert_eq!(replayed.file_len, WAL_HEADER_LEN);
    }

    #[test]
    fn empty_frames_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wal.log");
        let mut writer = WalWriter::open(&path).unwrap();
        append(&mut writer, &frame(vec![]));
        writer.sync().unwrap();

        let replay = replay(&path).unwrap();
        assert!(replay.records.is_empty());
        assert_eq!(replay.valid_offset, replay.file_len);
    }

    #[test]
    fn checkpoint_keeps_the_suffix_and_the_writer_usable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wal.log");
        let first = frame(vec![WalRecord::DeleteNode {
            id: 1,
            timestamp: 1,
        }]);
        let second = frame(vec![WalRecord::DeleteNode {
            id: 2,
            timestamp: 2,
        }]);
        let third = frame(vec![WalRecord::DeleteNode {
            id: 3,
            timestamp: 3,
        }]);

        let mut writer = WalWriter::open(&path).unwrap();
        append(&mut writer, &first);
        let offset = writer.bytes();
        append(&mut writer, &second);
        writer.checkpoint(offset).unwrap();
        writer.sync().unwrap();

        let after_checkpoint = replay(&path).unwrap();
        assert_eq!(after_checkpoint.records, second.records);
        assert_eq!(after_checkpoint.valid_offset, after_checkpoint.file_len);

        append(&mut writer, &third);
        writer.sync().unwrap();
        assert_eq!(replay(&path).unwrap().records.len(), 2);
    }

    #[test]
    fn checkpoint_at_the_end_resets_to_a_fresh_header() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wal.log");
        let mut writer = WalWriter::open(&path).unwrap();
        append(
            &mut writer,
            &frame(vec![WalRecord::DeleteNode {
                id: 1,
                timestamp: 1,
            }]),
        );
        let offset = writer.bytes();
        writer.checkpoint(offset).unwrap();
        assert_eq!(writer.bytes(), WAL_HEADER_LEN);
        assert!(replay(&path).unwrap().records.is_empty());
    }

    #[test]
    fn reset_truncates_to_a_fresh_header() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wal.log");
        let mut writer = WalWriter::open(&path).unwrap();
        append(
            &mut writer,
            &frame(vec![WalRecord::DeleteNode {
                id: 1,
                timestamp: 2,
            }]),
        );
        assert!(writer.bytes() > WAL_HEADER_LEN);
        writer.reset().unwrap();
        assert_eq!(writer.bytes(), WAL_HEADER_LEN);
        let replay = replay(&path).unwrap();
        assert!(replay.records.is_empty());
        assert_eq!(replay.file_len, WAL_HEADER_LEN);
    }
}
