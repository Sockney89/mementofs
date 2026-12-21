//! The durable facade: one `MemoryStore` backed by a WAL and periodic snapshots.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::Serialize;

use crate::contract::{WriteInput, validate};
use crate::index::registry::Overview;
use crate::index::search::{SearchEngine, SearchError, SearchHit, SearchQuery};
use crate::index::vector::{EmbedError, Embedder};
use crate::logging;
use crate::model::{EdgeRelation, MemoryNode, NodeId};
use crate::scope::Scope;
use crate::store::{
    GraphLevel, MemoryStore, NodePage, ReadOutcome, StoreError, StoreState, WriteError,
    WriteReceipt,
};

use super::snapshot;
use super::wal::{self, SyncPolicy, WalFrame, WalRecord, WalWriter};
use super::{RecoveryReport, SNAPSHOT_FILE, StorageError, WAL_FILE};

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
    /// Compact inline after mutations (library/standalone). The daemon turns
    /// this off and compacts in the background instead.
    pub auto_compact: bool,
    /// Open with an empty lexical index that the daemon builds in the
    /// background (search returns a warming error until it is ready).
    pub lazy_search: bool,
    /// Only defer the index build for stores at least this large; small stores
    /// build eagerly so first-use latency stays trivial.
    pub lazy_search_threshold: usize,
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
            auto_compact: true,
            lazy_search: false,
            lazy_search_threshold: 10_000,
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

/// Frozen state for one background compaction.
///
/// Built under the store lock (cheap clone), written outside it (slow), then
/// committed under the lock again with a WAL checkpoint.
pub struct CompactionJob {
    snapshot_path: PathBuf,
    staging_path: PathBuf,
    state: StoreState,
    vectors: Vec<(NodeId, Vec<i8>)>,
    saved_at: i64,
    wal_offset: u64,
    records_at_offset: u64,
    nodes_purged: usize,
    backups: usize,
    generation: u64,
}

impl CompactionJob {
    /// Encode and write the staged snapshot. Safe outside the store lock.
    pub fn write(&self) -> Result<(), StorageError> {
        snapshot::save_state(
            &self.staging_path,
            &self.state,
            &self.vectors,
            self.saved_at,
        )
    }

    /// WAL offset captured when the job was prepared.
    pub fn wal_offset(&self) -> u64 {
        self.wal_offset
    }
}

/// Search-index availability during lazy warm-up.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum IndexState {
    /// Not built yet.
    Cold,
    /// A background build is in flight.
    Building,
    /// Search is available.
    Ready,
}

/// Frozen node data for one background lexical-index build.
pub struct IndexBuildJob {
    nodes: Vec<MemoryNode>,
    cancel: Arc<AtomicBool>,
    generation: u64,
}

impl IndexBuildJob {
    /// Build the index. Slow: call outside the store lock.
    pub fn build(&self) -> Option<crate::index::bm25::Bm25Index> {
        crate::index::bm25::build_from_nodes(&self.nodes, &self.cancel)
    }

    /// Cancellation flag shared with the store.
    pub fn cancel_handle(&self) -> Arc<AtomicBool> {
        self.cancel.clone()
    }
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
    /// A background compaction is in flight.
    compacting: bool,
    /// Incremented on every installed snapshot; stale compaction jobs are discarded.
    snapshot_generation: u64,
    /// Lexical index availability for lazy warm-up.
    index_state: IndexState,
    /// Nodes changed while the index was building.
    dirty_nodes: HashSet<NodeId>,
    /// Incremented whenever the index is replaced or a build is cancelled.
    index_generation: u64,
    /// Cancellation flag of the in-flight index build.
    index_cancel: Option<Arc<AtomicBool>>,
    /// Bounded memo of viewer levels, cleared on every WAL append.
    graph_memo: HashMap<String, GraphMemo>,
}

/// One memoized aggregate level for the graph viewer.
struct GraphMemo {
    /// Coarse time bucket, so lazy expiry cannot go stale for long.
    bucket: i64,
    level: GraphLevel,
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
        let profiling = std::env::var("MEMENTOFS_PROFILE_OPEN").ok().as_deref() == Some("1");
        let total_start = std::time::Instant::now();

        let stage = std::time::Instant::now();
        let snapshot = snapshot::load(&snapshot_path)?;
        let snapshot_loaded = snapshot.is_some();
        let snapshot_load = stage.elapsed();

        let stage = std::time::Instant::now();
        let mut vectors: HashMap<NodeId, Vec<i8>> = snapshot
            .as_ref()
            .map(|state| state.vectors.iter().cloned().collect())
            .unwrap_or_default();
        // Take ownership of the state instead of cloning 1M nodes.
        let state = snapshot.map(|state| state.store).unwrap_or_default();
        let mut store = MemoryStore::from_state(state);
        let from_state = stage.elapsed();

        let stage = std::time::Instant::now();
        let replay = wal::replay(&wal_path)?;
        if replay.file_len > replay.valid_offset {
            let file = std::fs::OpenOptions::new().write(true).open(&wal_path)?;
            file.set_len(replay.valid_offset)?;
        }
        for record in &replay.records {
            apply_record(&mut store, record);
            apply_vector_record(&mut vectors, record);
        }
        let wal_replay = stage.elapsed();

        let stage = std::time::Instant::now();
        let lazy_search = config.lazy_search && store.len() >= config.lazy_search_threshold;
        let mut search = SearchEngine::new(embedder);
        if lazy_search {
            // Vectors load now; the lexical index is built in the background.
            search.set_vectors(vectors.into_iter().collect());
        } else {
            search.rebuild(&store, vectors.into_iter().collect());
        }
        let search_rebuild = stage.elapsed();

        if profiling {
            eprintln!(
                "mementofs open profile: snapshot_load={snapshot_load:?} from_state={from_state:?} \
                 wal_replay={wal_replay:?} search_rebuild={search_rebuild:?} total={:?} nodes={}",
                total_start.elapsed(),
                store.len()
            );
        }

        let wal = WalWriter::open(&wal_path)?;
        let report = RecoveryReport {
            snapshot_loaded,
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
                compacting: false,
                snapshot_generation: 0,
                index_state: if lazy_search {
                    IndexState::Cold
                } else {
                    IndexState::Ready
                },
                dirty_nodes: HashSet::new(),
                index_generation: 0,
                index_cancel: None,
                graph_memo: HashMap::new(),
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
    ///
    /// Returns [`SearchError::Warming`] until the lazy index is ready.
    pub fn search(&self, query: &SearchQuery, now: i64) -> Result<Vec<SearchHit>, SearchError> {
        if self.index_state != IndexState::Ready {
            return Err(SearchError::Warming);
        }
        self.search.search(&self.store, query, now)
    }

    /// Current lexical-index availability.
    pub fn index_state(&self) -> IndexState {
        self.index_state
    }

    /// Freeze the current nodes for a background index build (single flight).
    pub fn prepare_index_build(&mut self) -> Option<IndexBuildJob> {
        if self.index_state != IndexState::Cold || self.poisoned.is_some() {
            return None;
        }
        self.index_state = IndexState::Building;
        self.dirty_nodes.clear();
        self.index_generation += 1;
        let cancel = Arc::new(AtomicBool::new(false));
        self.index_cancel = Some(cancel.clone());
        Some(IndexBuildJob {
            nodes: self.store.iter_nodes().cloned().collect(),
            cancel,
            generation: self.index_generation,
        })
    }

    /// Swap in a finished index and replay changes made during the build.
    pub fn finish_index_build(
        &mut self,
        job: IndexBuildJob,
        built: Option<crate::index::bm25::Bm25Index>,
    ) {
        if job.generation != self.index_generation {
            return;
        }
        self.index_cancel = None;
        let Some(mut index) = built else {
            self.index_state = IndexState::Cold;
            return;
        };
        let dirty = std::mem::take(&mut self.dirty_nodes);
        for id in dirty {
            match self.store.node_by_id(id) {
                Some(node) => index.upsert(node),
                None => index.remove(id),
            }
        }
        self.search.replace_bm25(index);
        self.index_state = IndexState::Ready;
    }

    /// Signal an in-flight index build to stop and discard its result.
    pub fn cancel_index_build(&mut self) {
        if let Some(cancel) = self.index_cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        self.index_generation += 1;
        self.index_state = IndexState::Cold;
    }

    fn mark_index_dirty(&mut self, id: NodeId) {
        if self.index_state != IndexState::Ready {
            self.dirty_nodes.insert(id);
        }
    }

    /// Layer 1 overview with lazy expiry eviction.
    pub fn overview(&mut self, prefix: Option<&str>, max_tags: usize, now: i64) -> Overview {
        self.store.overview(prefix, max_tags, now)
    }

    /// One aggregate level of the graph view; never touches nodes.
    pub fn graph_level(&mut self, prefix: Option<&str>, now: i64) -> GraphLevel {
        self.store.graph_level(prefix, now)
    }

    /// One aggregate level, memoized until the next persisted change.
    ///
    /// The root fold streams the whole store (~385 ms at 1M), so repeated
    /// viewer requests for the same prefix must not repeat it. Entries are
    /// keyed by prefix and a one-minute time bucket; every WAL append clears
    /// the memo, so a structural change is visible on the next call.
    pub fn graph_level_cached(&mut self, prefix: Option<&str>, now: i64) -> GraphLevel {
        const MAX_LEVELS: usize = 16;
        let key = prefix.unwrap_or("/").to_string();
        let bucket = now.div_euclid(60);
        if let Some(memo) = self.graph_memo.get(&key)
            && memo.bucket == bucket
        {
            return memo.level.clone();
        }

        let level = self.store.graph_level(prefix, now);
        if self.graph_memo.len() >= MAX_LEVELS {
            self.graph_memo.clear();
        }
        self.graph_memo.insert(
            key,
            GraphMemo {
                bucket,
                level: level.clone(),
            },
        );
        level
    }

    /// One page of node summaries; never touches nodes.
    pub fn nodes_page(
        &self,
        prefix: &str,
        after: Option<&str>,
        limit: usize,
        now: i64,
    ) -> NodePage {
        self.store.nodes_page(prefix, after, limit, now)
    }

    /// Read nodes for display without buffering or writing touches.
    pub fn peek_scoped(
        &self,
        paths: &[String],
        now: i64,
        scope: Option<&Scope>,
    ) -> Vec<ReadOutcome> {
        self.store.peek_scoped(paths, now, scope)
    }

    /// Purge expired nodes in memory; the next snapshot makes it durable.
    pub fn purge_expired_nodes(&mut self, now: i64, grace_secs: i64) -> usize {
        self.store.purge_expired(now, grace_secs)
    }

    /// Purge old superseded nodes in memory; the next snapshot makes it durable.
    pub fn purge_superseded_nodes(&mut self, cutoff: i64) -> usize {
        self.store.purge_superseded_older_than(cutoff)
    }

    /// Purge never-read nodes older than `days` (folded into the next snapshot).
    pub fn purge_unread_nodes(&mut self, days: i64, now: i64) -> usize {
        self.store.purge_unread_older_than(days, now)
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
        self.graph_memo.clear();
        self.search.rebuild(&self.store, vectors);
        self.index_generation += 1;
        self.index_cancel = None;
        self.index_state = IndexState::Ready;
        self.dirty_nodes.clear();
        self.snapshot(now)?;
        Ok(())
    }

    /// Validate and apply a write, then append its WAL records.
    ///
    /// If the WAL append fails, the store is marked poisoned and every later
    /// operation fails until the daemon restarts.
    pub fn write(&mut self, input: WriteInput, now: i64) -> Result<WriteReceipt, PersistentError> {
        self.ensure_healthy()?;
        if let Some(max) = self.config.max_nodes
            && self.store.node(&input.path).is_none()
            && self.store.len() as u64 >= max
        {
            return Err(PersistentError::LimitExceeded(format!(
                "maximum node count ({max}) reached"
            )));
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
        self.mark_index_dirty(receipt.node_id);
        if let Some(old_path) = &receipt.superseded
            && let Some(old_id) = self.store.node(old_path).map(|node| node.id)
        {
            self.mark_index_dirty(old_id);
        }
        if self.config.auto_compact {
            self.maybe_compact(now)?;
        }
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
            if let ReadOutcome::Found { node_id, .. } = outcome
                && let Some(node) = self.store.node_by_id(*node_id)
            {
                self.pending_touches.push((
                    *node_id,
                    node.access_count,
                    node.last_accessed_at,
                    node.expires_at,
                ));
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
            if self.config.auto_compact {
                self.maybe_compact(now)?;
            }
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
        self.mark_index_dirty(id);
        self.append(WalFrame::new(vec![WalRecord::DeleteNode {
            id,
            timestamp: now,
        }]))?;
        if self.config.auto_compact {
            self.maybe_compact(now)?;
        }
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
            snapshot::save_store(
                &self.config.data_dir.join(SNAPSHOT_FILE),
                &self.store,
                &self.search.vector_state(),
                now,
                self.config.snapshot_backups,
            )?;
            self.wal.reset()?;
            self.records_since_snapshot = 0;
            self.snapshot_generation += 1;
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
    /// Inline variant for library and standalone use. The daemon disables
    /// `auto_compact` and uses [`Self::prepare_compaction`] /
    /// [`Self::finish_compaction`] in a background task instead.
    pub fn maybe_compact(&mut self, now: i64) -> Result<Option<SnapshotReport>, PersistentError> {
        if self.wal.bytes() > self.config.snapshot_bytes_threshold
            || self.records_since_snapshot > self.config.snapshot_record_threshold
        {
            self.snapshot(now).map(Some)
        } else {
            Ok(None)
        }
    }

    /// Whether a compaction threshold has been crossed and none is running.
    pub fn compaction_due(&self) -> bool {
        !self.compacting
            && self.poisoned.is_none()
            && (self.wal.bytes() > self.config.snapshot_bytes_threshold
                || self.records_since_snapshot > self.config.snapshot_record_threshold)
    }

    /// Freeze state for a background compaction (single-flight).
    pub fn prepare_compaction(&mut self, now: i64) -> Option<CompactionJob> {
        if !self.compaction_due() {
            return None;
        }
        self.compacting = true;
        let nodes_purged = self.store.purge_expired(now, self.config.expiry_grace_secs);
        Some(CompactionJob {
            snapshot_path: self.config.data_dir.join(SNAPSHOT_FILE),
            staging_path: self.config.data_dir.join("snapshot.bin.pending"),
            state: self.store.export_state(),
            vectors: self.search.vector_state(),
            saved_at: now,
            wal_offset: self.wal.bytes(),
            records_at_offset: self.records_since_snapshot,
            nodes_purged,
            backups: self.config.snapshot_backups,
            generation: self.snapshot_generation,
        })
    }

    /// Commit a finished background compaction and checkpoint the WAL.
    ///
    /// Records appended after the job was prepared are preserved.
    pub fn finish_compaction(
        &mut self,
        job: CompactionJob,
        result: Result<(), StorageError>,
    ) -> Result<Option<SnapshotReport>, PersistentError> {
        self.compacting = false;
        if let Err(error) = result {
            logging::log(format!("mementofs compaction failed: {error}"));
            return Err(error.into());
        }

        // A newer snapshot (e.g. from shutdown) wins; never overwrite it.
        if job.generation != self.snapshot_generation {
            let _ = std::fs::remove_file(&job.staging_path);
            logging::log("mementofs compaction discarded: a newer snapshot was written");
            return Ok(None);
        }
        if let Err(error) = snapshot::install(&job.staging_path, &job.snapshot_path, job.backups) {
            self.poison(&error);
            return Err(error.into());
        }
        self.snapshot_generation += 1;

        let wal_bytes_before = self.wal.bytes();
        match self.wal.checkpoint(job.wal_offset) {
            Ok(()) => {
                self.records_since_snapshot = self
                    .records_since_snapshot
                    .saturating_sub(job.records_at_offset);
                Ok(Some(SnapshotReport {
                    records_compacted: job.records_at_offset,
                    wal_bytes_before,
                    nodes_purged: job.nodes_purged,
                }))
            }
            Err(error) => {
                self.poison(&error);
                Err(error.into())
            }
        }
    }

    /// Embed any nodes that are missing a vector and snapshot the result.
    ///
    /// A dry run only counts them. Embeddings are folded into the snapshot
    /// rather than written to the WAL, so an interrupted run can be repeated.
    pub fn backfill_embeddings(
        &mut self,
        now: i64,
        dry_run: bool,
    ) -> Result<usize, PersistentError> {
        self.ensure_healthy()?;
        let ids: Vec<NodeId> = self.store.iter_nodes().map(|node| node.id).collect();
        let mut missing = 0;
        for id in ids {
            if self.search.has_vector(id) {
                continue;
            }
            missing += 1;
            if dry_run {
                continue;
            }
            let Some(node) = self.store.node_by_id(id) else {
                continue;
            };
            let text = embedding_text_for_node(node);
            if let Some(vector) = self.search.embed(&text)? {
                self.search.set_vector(id, vector);
            }
        }
        if !dry_run {
            self.snapshot(now)?;
        }
        Ok(missing)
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
                // Any persisted change can alter the aggregate graph.
                self.graph_memo.clear();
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
    // Take ownership instead of cloning the whole state.
    let state = snapshot.map(|state| state.store).unwrap_or_default();
    let mut store = MemoryStore::from_state(state);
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

/// Text handed to the embedder for an existing node.
fn embedding_text_for_node(node: &MemoryNode) -> String {
    format!("{}\n{}\n{}", node.title, node.summary, node.body)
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
    fn graph_level_memo_refreshes_after_a_write() {
        let dir = tempfile::tempdir().unwrap();
        let (mut store, _) = PersistentStore::open(StorageConfig::new(dir.path())).unwrap();
        let now = 1_000_000;

        store.write(input("/projects/demo/a"), now).unwrap();
        let first = store.graph_level_cached(None, now);
        assert_eq!(first.groups.len(), 1);
        // A repeated call is served from the memo and must be identical.
        assert_eq!(store.graph_level_cached(None, now), first);

        store.write(input("/work/other"), now).unwrap();
        let after = store.graph_level_cached(None, now);
        assert_eq!(after.groups.len(), 2, "a write must invalidate the memo");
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
    fn background_compaction_preserves_writes_after_the_checkpoint() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = StorageConfig::new(dir.path());
        config.snapshot_record_threshold = 0;
        config.auto_compact = false;
        let (mut store, _) = PersistentStore::open(config.clone()).unwrap();

        store.write(input("/projects/demo/a"), 1).unwrap();
        let job = store.prepare_compaction(2).expect("compaction due");
        assert!(store.prepare_compaction(2).is_none(), "single flight");

        store.write(input("/projects/demo/b"), 3).unwrap();
        job.write().unwrap();
        let report = store.finish_compaction(job, Ok(())).unwrap().unwrap();
        assert_eq!(report.records_compacted, 1);

        let replay =
            crate::storage::wal::replay(&dir.path().join(crate::storage::WAL_FILE)).unwrap();
        assert_eq!(
            replay.records.len(),
            1,
            "only the post-checkpoint write remains"
        );

        drop(store);
        let (store, _) = PersistentStore::open(config).unwrap();
        assert_eq!(store.store().len(), 2);
    }

    #[test]
    fn stale_compaction_does_not_overwrite_a_newer_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = StorageConfig::new(dir.path());
        config.snapshot_record_threshold = 0;
        config.auto_compact = false;
        let (mut store, _) = PersistentStore::open(config.clone()).unwrap();

        store.write(input("/projects/demo/a"), 1).unwrap();
        let job = store.prepare_compaction(2).expect("compaction due");
        store.write(input("/projects/demo/b"), 3).unwrap();

        // A newer snapshot (e.g. shutdown) lands while the job is encoding.
        store.snapshot(4).unwrap();
        job.write().unwrap();
        assert!(store.finish_compaction(job, Ok(())).unwrap().is_none());

        drop(store);
        let (store, _) = PersistentStore::open(config).unwrap();
        assert_eq!(store.store().len(), 2);
    }

    #[test]
    fn lazy_index_warm_up_catches_up_with_changes() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = StorageConfig::new(dir.path());
        config.lazy_search = true;
        config.lazy_search_threshold = 0;
        let (mut store, _) = PersistentStore::open(config).unwrap();
        assert_eq!(store.index_state(), IndexState::Cold);

        store.write(input("/projects/demo/a"), 1).unwrap();
        store.write(input("/projects/demo/b"), 2).unwrap();
        assert!(matches!(
            store.search(&SearchQuery::new("demo"), 3),
            Err(SearchError::Warming)
        ));

        let job = store.prepare_index_build().expect("build job");
        // Changes while the build is running must be replayed afterwards.
        store.write(input("/projects/demo/c"), 4).unwrap();
        store.forget("/projects/demo/b", 5).unwrap();

        let built = job.build().expect("index built");
        store.finish_index_build(job, Some(built));
        assert_eq!(store.index_state(), IndexState::Ready);

        let paths: Vec<String> = store
            .search(&SearchQuery::new("demo"), 6)
            .unwrap()
            .into_iter()
            .map(|hit| hit.path)
            .collect();
        assert!(paths.contains(&"/projects/demo/a".to_string()));
        assert!(paths.contains(&"/projects/demo/c".to_string()));
        assert!(!paths.contains(&"/projects/demo/b".to_string()));
    }

    #[test]
    fn cancelled_index_build_is_discarded() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = StorageConfig::new(dir.path());
        config.lazy_search = true;
        config.lazy_search_threshold = 0;
        let (mut store, _) = PersistentStore::open(config).unwrap();
        store.write(input("/projects/demo/a"), 1).unwrap();
        let job = store.prepare_index_build().expect("build job");
        store.cancel_index_build();

        let built = job.build();
        assert!(built.is_none(), "cancelled builds stop early");
        store.finish_index_build(job, built);
        assert_eq!(store.index_state(), IndexState::Cold);
        assert!(matches!(
            store.search(&SearchQuery::new("demo"), 2),
            Err(SearchError::Warming)
        ));
    }

    #[test]
    fn snapshot_installed_without_wal_reset_replays_idempotently() {
        let dir = tempfile::tempdir().unwrap();
        let config = StorageConfig::new(dir.path());
        let (mut store, _) = PersistentStore::open(config.clone()).unwrap();
        store.write(input("/projects/demo/a"), 1).unwrap();
        store.write(input("/projects/demo/b"), 2).unwrap();

        // Crash window: the snapshot was renamed into place, the WAL was not reset.
        let state = store.store().export_state();
        let vectors = store.vector_state();
        crate::storage::snapshot::save_state(
            &dir.path().join(crate::storage::SNAPSHOT_FILE),
            &state,
            &vectors,
            3,
        )
        .unwrap();
        drop(store);

        let (store, _) = PersistentStore::open(config).unwrap();
        assert_eq!(store.store().len(), 2);
    }

    #[test]
    fn backfill_embeddings_fills_only_missing_vectors() {
        use crate::index::vector::MockEmbedder;

        let dir = tempfile::tempdir().unwrap();
        let (mut store, _) = PersistentStore::open_with_embedder(
            StorageConfig::new(dir.path()),
            Box::new(MockEmbedder::new(32)),
        )
        .unwrap();
        store.write(input("/projects/demo/a"), 1).unwrap();
        store.write(input("/projects/demo/b"), 2).unwrap();

        let id = store.store().node("/projects/demo/a").unwrap().id;
        // Simulate a memory written before the embedder existed.
        store.search.remove(id);
        assert!(!store.search.has_vector(id));

        assert_eq!(store.backfill_embeddings(3, true).unwrap(), 1);
        assert!(!store.search.has_vector(id), "a dry run does not embed");

        assert_eq!(store.backfill_embeddings(4, false).unwrap(), 1);
        assert!(store.search.has_vector(id));
        assert_eq!(store.backfill_embeddings(5, false).unwrap(), 0);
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
