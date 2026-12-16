//! The durable facade: one `MemoryStore` backed by a WAL and periodic snapshots.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::contract::{WriteInput, validate};
use crate::index::search::{SearchEngine, SearchError, SearchHit, SearchQuery};
use crate::index::vector::{EmbedError, Embedder};
use crate::model::{EdgeRelation, NodeId};
use crate::store::{MemoryStore, ReadOutcome, StoreError, WriteError, WriteReceipt};

use super::snapshot::{self, SnapshotState};
use super::wal::{self, SyncPolicy, WalFrame, WalRecord, WalWriter};
use super::{FORMAT_VERSION, RecoveryReport, SNAPSHOT_FILE, StorageError, WAL_FILE};

/// Tuning for the persistence layer.
#[derive(Debug, Clone)]
pub struct StorageConfig {
    pub data_dir: PathBuf,
    /// Compact once the WAL exceeds this size.
    pub snapshot_bytes_threshold: u64,
    /// Compact once this many records were appended since the last snapshot.
    pub snapshot_record_threshold: u64,
    /// Flush a touch batch after this many buffered touches.
    pub touch_batch_size: usize,
    /// Whether mutation frames are fsynced before returning.
    pub sync_policy: SyncPolicy,
    /// Only purge nodes that expired more than this many seconds ago.
    pub expiry_grace_secs: i64,
    /// Previous snapshots kept as `snapshot.bin.N` for manual recovery.
    pub snapshot_backups: usize,
}

impl StorageConfig {
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            data_dir: data_dir.into(),
            snapshot_bytes_threshold: 16 * 1024 * 1024,
            snapshot_record_threshold: 10_000,
            touch_batch_size: 256,
            sync_policy: SyncPolicy::Always,
            expiry_grace_secs: 86_400,
            snapshot_backups: 2,
        }
    }
}

/// Result of an explicit or automatic compaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotReport {
    pub records_compacted: u64,
    pub wal_bytes_before: u64,
    pub nodes_purged: usize,
}

/// A failed persistent operation.
#[derive(Debug, thiserror::Error)]
pub enum PersistentError {
    #[error(transparent)]
    Write(#[from] WriteError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Storage(#[from] StorageError),
    #[error(transparent)]
    Embed(#[from] EmbedError),
    #[error(transparent)]
    Search(#[from] SearchError),
}

/// A memory store whose mutations are appended to a WAL and periodically
/// snapshotted.
///
/// Reads mutate access statistics in memory and buffer a `TouchBatch`; the
/// batch is flushed on `touch_batch_size`, on `flush_touches`, on snapshot and
/// on close. A 30-second timer belongs to the daemon (Milestone 4).
pub struct PersistentStore {
    config: StorageConfig,
    store: MemoryStore,
    wal: WalWriter,
    search: SearchEngine,
    pending_touches: Vec<(NodeId, u32, i64, Option<i64>)>,
    records_since_snapshot: u64,
}

impl PersistentStore {
    /// Open a data directory, loading the snapshot and replaying the WAL.
    ///
    /// A torn/corrupt WAL tail is truncated to its last valid frame and
    /// reported in [`RecoveryReport`]. A corrupt snapshot is a hard error.
    pub fn open(config: StorageConfig) -> Result<(Self, RecoveryReport), StorageError> {
        Self::open_inner(config, None)
    }

    /// Open a data directory with semantic search enabled.
    ///
    /// Persisted vectors are preserved even without an embedder; the embedder
    /// is needed to embed queries and new writes.
    pub fn open_with_embedder(
        config: StorageConfig,
        embedder: Box<dyn Embedder>,
    ) -> Result<(Self, RecoveryReport), StorageError> {
        Self::open_inner(config, Some(embedder))
    }

    fn open_inner(
        config: StorageConfig,
        embedder: Option<Box<dyn Embedder>>,
    ) -> Result<(Self, RecoveryReport), StorageError> {
        std::fs::create_dir_all(&config.data_dir)?;

        let snapshot_path = config.data_dir.join(SNAPSHOT_FILE);
        let wal_path = config.data_dir.join(WAL_FILE);

        let snapshot = snapshot::load(&snapshot_path)?;
        let mut store = snapshot
            .as_ref()
            .map(|state| MemoryStore::from_state(state.store.clone()))
            .unwrap_or_default();
        let mut vectors: HashMap<NodeId, Vec<i8>> = snapshot
            .as_ref()
            .map(|state| state.vectors.iter().cloned().collect())
            .unwrap_or_default();

        let replay = wal::replay(&wal_path)?;
        if replay.file_len > replay.valid_offset {
            let file = std::fs::OpenOptions::new().write(true).open(&wal_path)?;
            file.set_len(replay.valid_offset)?;
        }
        for record in &replay.records {
            apply_record(&mut store, record);
            apply_vector_record(&mut vectors, record);
        }

        let mut search = SearchEngine::new(embedder);
        search.rebuild(&store, vectors.into_iter().collect());

        let wal = WalWriter::open(&wal_path)?;
        let report = RecoveryReport {
            snapshot_loaded: snapshot.is_some(),
            records_replayed: replay.records.len() as u64,
            bytes_truncated: replay.bytes_truncated(),
            wal_bytes: wal.bytes(),
        };
        let records_since_snapshot = replay.records.len() as u64;

        Ok((
            Self {
                config,
                store,
                wal,
                search,
                pending_touches: Vec::new(),
                records_since_snapshot,
            },
            report,
        ))
    }

    pub fn store(&self) -> &MemoryStore {
        &self.store
    }

    pub fn data_dir(&self) -> &Path {
        &self.config.data_dir
    }

    /// Deterministic quantized vector state (diagnostics and tests).
    pub fn vector_state(&self) -> Vec<(NodeId, Vec<i8>)> {
        self.search.vector_state()
    }

    /// Current WAL size in bytes (diagnostics).
    pub fn wal_bytes(&self) -> u64 {
        self.wal.bytes()
    }

    /// Hybrid search over the durable store.
    pub fn search(&self, query: &SearchQuery, now: i64) -> Result<Vec<SearchHit>, SearchError> {
        self.search.search(&self.store, query, now)
    }

    /// Validate and apply a write, then append its WAL records.
    ///
    /// If the WAL append fails, the in-memory state is already mutated and the
    /// error is returned: the caller must treat the store as unusable.
    pub fn write(&mut self, input: WriteInput, now: i64) -> Result<WriteReceipt, PersistentError> {
        // Validate before embedding or mutating so a bad payload costs nothing.
        validate(&input).map_err(WriteError::Contract)?;
        let embedding = self.search.embed(&embedding_text(&input))?;

        let previous = self.store.node(&input.path).cloned();
        let explicit_edges = input.links.clone();
        let receipt = self.store.write(input, now)?;

        let mut records = Vec::new();
        if let Some(previous) = previous {
            // Rewriting a superseded path revives it and removes the stale edge.
            if let Some(newer_id) = previous.superseded_by {
                records.push(WalRecord::UnlinkRelation {
                    source: newer_id,
                    target: previous.id,
                    relation: EdgeRelation::Supersedes,
                });
            }
        }
        let node = self
            .store
            .node(&receipt.path)
            .cloned()
            .expect("a successful write must leave its node in the store");
        self.search.upsert(&node, embedding.clone());
        records.push(WalRecord::UpsertNode {
            node: Box::new(node),
            explicit_edges,
            embedding,
        });
        if let Some(old_path) = &receipt.superseded {
            let old_id = self
                .store
                .node(old_path)
                .map(|node| node.id)
                .expect("a superseded target must exist");
            records.push(WalRecord::MarkSuperseded {
                old_id,
                new_id: receipt.node_id,
                timestamp: now,
            });
        }

        self.append(WalFrame::new(records))?;
        self.maybe_compact(now)?;
        Ok(receipt)
    }

    /// Read nodes, buffering their access/TTL updates as touches.
    pub fn read(&mut self, paths: &[String], now: i64) -> Result<Vec<ReadOutcome>, StorageError> {
        let outcomes = self.store.read(paths, now);
        for outcome in &outcomes {
            if let ReadOutcome::Found { node_id, .. } = outcome {
                if let Some(node) = self.store.node_by_id(*node_id) {
                    self.pending_touches.push((
                        *node_id,
                        node.access_count,
                        node.last_accessed_at,
                        node.expires_at,
                    ));
                }
            }
        }
        if self.pending_touches.len() >= self.config.touch_batch_size {
            self.flush_touches()?;
        }
        Ok(outcomes)
    }

    /// Add or remove a typed edge and record it.
    pub fn link(
        &mut self,
        source_path: &str,
        target_path: &str,
        relation: EdgeRelation,
        remove: bool,
        now: i64,
    ) -> Result<bool, PersistentError> {
        let changed = self
            .store
            .link(source_path, target_path, relation, remove)?;
        if changed {
            let source = self
                .store
                .node(source_path)
                .expect("validated source path")
                .id;
            let target = self
                .store
                .node(target_path)
                .expect("validated target path")
                .id;
            let record = if remove {
                WalRecord::UnlinkRelation {
                    source,
                    target,
                    relation,
                }
            } else {
                WalRecord::LinkNodes {
                    source,
                    target,
                    relation,
                }
            };
            self.append(WalFrame::new(vec![record]))?;
            self.maybe_compact(now)?;
        }
        Ok(changed)
    }

    /// Delete a node and record the deletion.
    pub fn forget(&mut self, path: &str, now: i64) -> Result<(), PersistentError> {
        let id = self
            .store
            .node(path)
            .map(|node| node.id)
            .ok_or_else(|| StoreError::NotFound(path.to_string()))?;
        self.flush_touches()?;
        self.store.forget(path)?;
        self.search.remove(id);
        self.append(WalFrame::new(vec![WalRecord::DeleteNode {
            id,
            timestamp: now,
        }]))?;
        self.maybe_compact(now)?;
        Ok(())
    }

    /// Append buffered touch updates as one best-effort `TouchBatch`.
    pub fn flush_touches(&mut self) -> Result<(), StorageError> {
        if self.pending_touches.is_empty() {
            return Ok(());
        }
        let touches = std::mem::take(&mut self.pending_touches);
        self.wal.append(
            &WalFrame::new(vec![WalRecord::TouchBatch { touches }]),
            SyncPolicy::Never,
        )?;
        self.records_since_snapshot += 1;
        Ok(())
    }

    /// Flush touches, purge hard-expired nodes, write a snapshot and reset the WAL.
    pub fn snapshot(&mut self, now: i64) -> Result<SnapshotReport, StorageError> {
        self.flush_touches()?;
        let nodes_purged = self.store.purge_expired(now, self.config.expiry_grace_secs);
        let wal_bytes_before = self.wal.bytes();
        let records_compacted = self.records_since_snapshot;
        let state = SnapshotState {
            format_version: FORMAT_VERSION,
            saved_at: now,
            store: self.store.export_state(),
            vectors: self.search.vector_state(),
        };
        snapshot::save(
            &self.config.data_dir.join(SNAPSHOT_FILE),
            &state,
            self.config.snapshot_backups,
        )?;
        self.wal.reset()?;
        self.records_since_snapshot = 0;
        Ok(SnapshotReport {
            records_compacted,
            wal_bytes_before,
            nodes_purged,
        })
    }

    /// Compact when the configured size or record threshold is crossed.
    ///
    /// Milestone 2 runs compaction inline; Milestone 4 moves it to the daemon's
    /// background task.
    pub fn maybe_compact(&mut self, now: i64) -> Result<Option<SnapshotReport>, StorageError> {
        if self.wal.bytes() > self.config.snapshot_bytes_threshold
            || self.records_since_snapshot > self.config.snapshot_record_threshold
        {
            self.snapshot(now).map(Some)
        } else {
            Ok(None)
        }
    }

    /// Flush pending touches, snapshot and finish cleanly.
    pub fn close(mut self, now: i64) -> Result<(), StorageError> {
        self.snapshot(now)?;
        Ok(())
    }

    fn append(&mut self, frame: WalFrame) -> Result<(), StorageError> {
        let records = frame.records.len() as u64;
        self.wal.append(&frame, self.config.sync_policy)?;
        self.records_since_snapshot += records;
        Ok(())
    }
}

fn apply_record(store: &mut MemoryStore, record: &WalRecord) {
    match record {
        WalRecord::UpsertNode {
            node,
            explicit_edges,
            ..
        } => store.replay_upsert(node.as_ref().clone(), explicit_edges.clone()),
        WalRecord::DeleteNode { id, .. } => store.replay_delete(*id),
        WalRecord::LinkNodes {
            source,
            target,
            relation,
        } => store.replay_link(*source, *target, *relation),
        WalRecord::UnlinkNodes { source, target } => store.replay_unlink(*source, *target),
        WalRecord::UnlinkRelation {
            source,
            target,
            relation,
        } => store.replay_unlink_relation(*source, *target, *relation),
        WalRecord::MarkSuperseded { old_id, new_id, .. } => {
            store.replay_mark_superseded(*old_id, *new_id)
        }
        WalRecord::TouchBatch { touches } => {
            for (id, count, accessed_at, expires_at) in touches {
                store.replay_touch(*id, *count, *accessed_at, *expires_at);
            }
        }
    }
}

/// Text handed to the embedder for a write.
fn embedding_text(input: &WriteInput) -> String {
    format!("{}\n{}\n{}", input.title, input.summary, input.body)
}

/// Keep the recovered vector map in sync with WAL records.
fn apply_vector_record(vectors: &mut HashMap<NodeId, Vec<i8>>, record: &WalRecord) {
    match record {
        WalRecord::UpsertNode {
            node, embedding, ..
        } => match embedding {
            Some(vector) => {
                vectors.insert(node.id, vector.clone());
            }
            None => {
                vectors.remove(&node.id);
            }
        },
        WalRecord::DeleteNode { id, .. } => {
            vectors.remove(id);
        }
        _ => {}
    }
}
