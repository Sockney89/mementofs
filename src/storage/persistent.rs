//! The durable facade: one `MemoryStore` backed by a WAL and periodic snapshots.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::contract::{WriteInput, validate};
use crate::index::registry::Overview;
use crate::index::search::{SearchEngine, SearchError, SearchHit, SearchQuery};
use crate::index::vector::{EmbedError, Embedder};
use crate::model::{EdgeRelation, NodeId};
use crate::scope::Scope;
use crate::store::{MemoryStore, ReadOutcome, StoreError, StoreState, WriteError, WriteReceipt};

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
    /// Optional cap on the number of memory nodes.
    pub max_nodes: Option<u64>,
    /// Optional cap on WAL bytes before a compaction is forced / writes rejected.
    pub max_wal_bytes: Option<u64>,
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
            max_nodes: None,
            max_wal_bytes: None,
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
    #[error("mementofs storage is poisoned after an earlier failure: {0}")]
    Poisoned(String),
    #[error("storage limit exceeded: {0}")]
    LimitExceeded(String),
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
    /// Set after a storage failure: the in-memory state can no longer be
    /// trusted to match the WAL, so every operation must fail until restart.
    poisoned: Option<String>,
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
                poisoned: None,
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

    /// Whether an earlier storage failure poisoned this store.
    ///
    /// A poisoned store must not be used again; the daemon restarts it.
    pub fn is_poisoned(&self) -> bool {
        self.poisoned.is_some()
    }

    fn ensure_healthy(&self) -> Result<(), PersistentError> {
        match &self.poisoned {
            Some(reason) => Err(PersistentError::Poisoned(reason.clone())),
            None => Ok(()),
        }
    }

    fn poison(&mut self, error: &StorageError) {
        if self.poisoned.is_none() {
            self.poisoned = Some(error.to_string());
        }
    }

    /// Force a compaction when the WAL budget is exhausted, then reject the
    /// operation if it is still over budget. Called before mutating.
    fn enforce_wal_budget(&mut self, now: i64) -> Result<(), PersistentError> {
        let Some(max) = self.config.max_wal_bytes else {
            return Ok(());
        };
        if self.wal.bytes() < max {
            return Ok(());
        }
        self.snapshot(now)?;
        if self.wal.bytes() >= max {
            return Err(PersistentError::LimitExceeded(format!(
                "WAL budget of {max} bytes is exhausted"
            )));
        }
        Ok(())
    }

    /// Hybrid search over the durable store.
    pub fn search(&self, query: &SearchQuery, now: i64) -> Result<Vec<SearchHit>, SearchError> {
        self.search.search(&self.store, query, now)
    }

    /// Layer 1 overview with lazy expiry eviction.
    pub fn overview(&mut self, prefix: Option<&str>, max_tags: usize, now: i64) -> Overview {
        self.store.overview(prefix, max_tags, now)
    }

    /// Purge expired nodes in memory; the next snapshot makes it durable.
    pub fn purge_expired_nodes(&mut self, now: i64, grace_secs: i64) -> usize {
        self.store.purge_expired(now, grace_secs)
    }

    /// Purge old superseded nodes in memory; the next snapshot makes it durable.
    pub fn purge_superseded_nodes(&mut self, cutoff: i64) -> usize {
        self.store.purge_superseded_older_than(cutoff)
    }

    /// Replace the whole store from a validated archive and snapshot it.
    pub(crate) fn replace_state(
        &mut self,
        state: StoreState,
        vectors: Vec<(NodeId, Vec<i8>)>,
        now: i64,
    ) -> Result<(), PersistentError> {
        self.ensure_healthy()?;
        self.pending_touches.clear();
        self.store = MemoryStore::from_state(state);
        self.search.rebuild(&self.store, vectors);
        self.snapshot(now)?;
        Ok(())
    }

    /// Validate and apply a write, then append its WAL records.
    ///
    /// If the WAL append fails, the store is marked poisoned and every later
    /// operation fails until the daemon restarts.
    pub fn write(&mut self, input: WriteInput, now: i64) -> Result<WriteReceipt, PersistentError> {
        self.ensure_healthy()?;
        if let Some(max) = self.config.max_nodes {
            if self.store.node(&input.path).is_none() && self.store.len() as u64 >= max {
                return Err(PersistentError::LimitExceeded(format!(
                    "maximum node count ({max}) reached"
                )));
            }
        }
        self.enforce_wal_budget(now)?;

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
    pub fn read(
        &mut self,
        paths: &[String],
        now: i64,
    ) -> Result<Vec<ReadOutcome>, PersistentError> {
        self.read_scoped(paths, now, None)
    }

    /// Read nodes with scent filtered to an optional containment scope.
    pub fn read_scoped(
        &mut self,
        paths: &[String],
        now: i64,
        scope: Option<&Scope>,
    ) -> Result<Vec<ReadOutcome>, PersistentError> {
        self.ensure_healthy()?;
        let outcomes = self.store.read_scoped(paths, now, scope);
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
        self.ensure_healthy()?;
        self.enforce_wal_budget(now)?;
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
        self.ensure_healthy()?;
        self.enforce_wal_budget(now)?;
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
    pub fn flush_touches(&mut self) -> Result<(), PersistentError> {
        self.ensure_healthy()?;
        if self.pending_touches.is_empty() {
            return Ok(());
        }
        let touches = std::mem::take(&mut self.pending_touches);
        self.append_with(
            WalFrame::new(vec![WalRecord::TouchBatch { touches }]),
            SyncPolicy::Never,
        )
    }

    /// Flush touches, purge hard-expired nodes, write a snapshot and reset the WAL.
    pub fn snapshot(&mut self, now: i64) -> Result<SnapshotReport, PersistentError> {
        self.ensure_healthy()?;
        self.flush_touches()?;

        let result = (|| -> Result<SnapshotReport, StorageError> {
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
        })();

        match result {
            Ok(report) => Ok(report),
            Err(error) => {
                self.poison(&error);
                Err(error.into())
            }
        }
    }

    /// Compact when the configured size or record threshold is crossed.
    ///
    /// Compaction currently runs inline; moving it to a background task is
    /// future work.
    pub fn maybe_compact(&mut self, now: i64) -> Result<Option<SnapshotReport>, PersistentError> {
        if self.wal.bytes() > self.config.snapshot_bytes_threshold
            || self.records_since_snapshot > self.config.snapshot_record_threshold
        {
            self.snapshot(now).map(Some)
        } else {
            Ok(None)
        }
    }

    /// Flush pending touches, snapshot and finish cleanly.
    pub fn close(mut self, now: i64) -> Result<(), PersistentError> {
        self.snapshot(now)?;
        Ok(())
    }

    fn append(&mut self, frame: WalFrame) -> Result<(), PersistentError> {
        self.append_with(frame, self.config.sync_policy)
    }

    fn append_with(&mut self, frame: WalFrame, sync: SyncPolicy) -> Result<(), PersistentError> {
        self.ensure_healthy()?;
        let records = frame.records.len() as u64;
        match self.wal.append(&frame, sync) {
            Ok(()) => {
                self.records_since_snapshot += records;
                Ok(())
            }
            Err(error) => {
                self.poison(&error);
                Err(error.into())
            }
        }
    }
}

/// Read-only recovered state for diagnostics (`doctor`, offline `stats`).
#[derive(Debug)]
pub(crate) struct RecoveredStore {
    pub store: MemoryStore,
    pub replay: wal::WalReplay,
}

/// Load the snapshot and replay the WAL without truncating or writing anything.
pub(crate) fn recover_in_memory(data_dir: &Path) -> Result<RecoveredStore, StorageError> {
    let snapshot = snapshot::load(&data_dir.join(SNAPSHOT_FILE))?;
    let mut store = snapshot
        .as_ref()
        .map(|state| MemoryStore::from_state(state.store.clone()))
        .unwrap_or_default();
    let replay = wal::replay(&data_dir.join(WAL_FILE))?;
    for record in &replay.records {
        apply_record(&mut store, record);
    }
    Ok(RecoveredStore { store, replay })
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::TtlTier;

    fn input(path: &str) -> WriteInput {
        WriteInput::new(
            path,
            "Demo title",
            "A sufficiently long one-line summary.",
            "Body text.",
            vec!["demo".to_string(), "test".to_string()],
            TtlTier::Sprint,
        )
    }

    #[test]
    fn a_wal_failure_poisons_the_store_until_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let (mut store, _) = PersistentStore::open(StorageConfig::new(dir.path())).unwrap();

        store.wal.fail_after(0);
        let error = store.write(input("/projects/demo/a"), 1).unwrap_err();
        assert!(matches!(error, PersistentError::Storage(_)));
        assert!(store.is_poisoned());

        let error = store.write(input("/projects/demo/b"), 2).unwrap_err();
        assert!(matches!(error, PersistentError::Poisoned(_)));

        // Unacknowledged in-memory state is discarded on restart.
        drop(store);
        let (store, _) = PersistentStore::open(StorageConfig::new(dir.path())).unwrap();
        assert!(store.store().node("/projects/demo/a").is_none());
        assert!(store.store().node("/projects/demo/b").is_none());
    }

    #[test]
    fn node_limit_rejects_new_paths_without_mutating() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = StorageConfig::new(dir.path());
        config.max_nodes = Some(1);
        let (mut store, _) = PersistentStore::open(config).unwrap();

        store.write(input("/projects/demo/a"), 1).unwrap();
        let error = store.write(input("/projects/demo/b"), 2).unwrap_err();
        assert!(matches!(error, PersistentError::LimitExceeded(_)));
        assert_eq!(store.store().len(), 1);

        // Updating an existing path is still allowed at the limit.
        store.write(input("/projects/demo/a"), 3).unwrap();
    }

    #[test]
    fn wal_budget_forces_compaction_or_rejects() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = StorageConfig::new(dir.path());
        config.max_wal_bytes = Some(1);
        let (mut store, _) = PersistentStore::open(config).unwrap();

        let error = store.write(input("/projects/demo/a"), 1).unwrap_err();
        assert!(matches!(error, PersistentError::LimitExceeded(_)));
        assert!(store.store().is_empty());
    }
}
