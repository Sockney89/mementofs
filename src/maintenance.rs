//! Maintenance commands: verification, backup restore and memory hygiene.
//!
//! These operate directly on a data directory and therefore require the
//! daemon to be stopped (the exclusive lock enforces it).

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::Path;

use serde::Serialize;
use serde_json::Value;

use crate::daemon::DataDirLock;
use crate::model::SECS_PER_DAY;
use crate::storage::snapshot;
use crate::storage::wal;
use crate::storage::{PersistentStore, SNAPSHOT_FILE, StorageConfig, WAL_FILE};
use crate::store::IntegrityIssue;

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// One snapshot file check.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct SnapshotCheck {
    pub present: bool,
    pub valid: bool,
    pub saved_at: Option<i64>,
    pub nodes: Option<u64>,
    pub error: Option<String>,
}

/// One WAL check.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct WalCheck {
    pub present: bool,
    pub bytes: u64,
    pub records: u64,
    pub valid_offset: u64,
    pub truncated_bytes: u64,
    pub error: Option<String>,
}

/// One backup snapshot check.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct BackupCheck {
    pub index: usize,
    pub present: bool,
    pub valid: bool,
    pub saved_at: Option<i64>,
    pub error: Option<String>,
}

/// Structural graph check.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct IntegrityCheck {
    pub ok: bool,
    pub issues: Vec<IntegrityIssue>,
    pub error: Option<String>,
}

/// Result of `mementofs doctor`.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct DoctorReport {
    pub data_dir: String,
    pub snapshot: SnapshotCheck,
    pub wal: WalCheck,
    pub backups: Vec<BackupCheck>,
    pub integrity: IntegrityCheck,
}

/// Aggregated audit-log view.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct AuditSummary {
    pub total: usize,
    pub by_tool: BTreeMap<String, u64>,
    pub by_outcome: BTreeMap<String, u64>,
    pub by_scope: BTreeMap<String, u64>,
    pub by_client: BTreeMap<String, u64>,
}

/// Result of `mementofs audit`.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct AuditReport {
    pub summary: AuditSummary,
    pub recent: Vec<Value>,
}

/// Result of `mementofs restore-backup`.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct RestoreReport {
    pub restored_from: String,
    pub replaced_snapshot: Option<String>,
    pub archived_wal: Option<String>,
    pub kept_wal: bool,
}

/// Result of `mementofs compact`.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct CompactReport {
    pub nodes_before: usize,
    pub nodes_after: usize,
    pub expired_purged: usize,
    pub superseded_purged: usize,
    pub unread_purged: usize,
    pub snapshot_nodes_purged: usize,
    pub records_compacted: u64,
    pub wal_bytes_before: u64,
    pub dry_run: bool,
}

/// Verify snapshot, WAL and backups without modifying anything.
pub(crate) fn doctor(data_dir: &Path) -> Result<DoctorReport, BoxError> {
    let snapshot_path = data_dir.join(SNAPSHOT_FILE);
    let wal_path = data_dir.join(WAL_FILE);

    let snapshot = match snapshot::load(&snapshot_path) {
        Ok(Some(state)) => SnapshotCheck {
            present: true,
            valid: true,
            saved_at: Some(state.saved_at),
            nodes: Some(state.store.nodes.len() as u64),
            error: None,
        },
        Ok(None) => SnapshotCheck {
            present: false,
            valid: true,
            saved_at: None,
            nodes: None,
            error: None,
        },
        Err(error) => SnapshotCheck {
            present: snapshot_path.exists(),
            valid: false,
            saved_at: None,
            nodes: None,
            error: Some(error.to_string()),
        },
    };

    let wal_bytes = fs::metadata(&wal_path).map(|meta| meta.len()).unwrap_or(0);
    let wal = match wal::replay(&wal_path) {
        Ok(replay) => WalCheck {
            present: wal_path.exists(),
            bytes: replay.file_len,
            records: replay.records.len() as u64,
            valid_offset: replay.valid_offset,
            truncated_bytes: replay.bytes_truncated(),
            error: None,
        },
        Err(error) => WalCheck {
            present: wal_path.exists(),
            bytes: wal_bytes,
            records: 0,
            valid_offset: 0,
            truncated_bytes: 0,
            error: Some(error.to_string()),
        },
    };

    let mut backups = Vec::new();
    for index in 1..=8 {
        let path = snapshot::backup_path(&snapshot_path, index);
        if !path.exists() {
            continue;
        }
        match snapshot::load(&path) {
            Ok(Some(state)) => backups.push(BackupCheck {
                index,
                present: true,
                valid: true,
                saved_at: Some(state.saved_at),
                error: None,
            }),
            Ok(None) => {}
            Err(error) => backups.push(BackupCheck {
                index,
                present: true,
                valid: false,
                saved_at: None,
                error: Some(error.to_string()),
            }),
        }
    }

    let integrity = match crate::storage::persistent::recover_in_memory(data_dir) {
        Ok(recovered) => {
            let issues = recovered.store.integrity_issues();
            IntegrityCheck {
                ok: issues.is_empty(),
                issues,
                error: None,
            }
        }
        Err(error) => IntegrityCheck {
            ok: false,
            issues: Vec::new(),
            error: Some(error.to_string()),
        },
    };

    Ok(DoctorReport {
        data_dir: data_dir.display().to_string(),
        snapshot,
        wal,
        backups,
        integrity,
    })
}

/// Summarize the audit log, optionally under a namespace prefix.
pub(crate) fn audit(
    data_dir: &Path,
    prefix: Option<&str>,
    limit: usize,
) -> Result<AuditReport, BoxError> {
    let path = data_dir.join("audit.log");
    let content = match std::fs::read_to_string(&path) {
        Ok(content) => content,
        Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error.into()),
    };
    let mut entries: Vec<Value> = content
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();

    if let Some(prefix) = prefix {
        entries.retain(|entry| {
            entry
                .get("scope")
                .and_then(Value::as_str)
                .is_some_and(|scope| {
                    scope == prefix
                        || scope
                            .strip_prefix(prefix)
                            .is_some_and(|rest| rest.starts_with('/'))
                })
        });
    }

    let mut by_tool: BTreeMap<String, u64> = BTreeMap::new();
    let mut by_outcome: BTreeMap<String, u64> = BTreeMap::new();
    let mut by_scope: BTreeMap<String, u64> = BTreeMap::new();
    let mut by_client: BTreeMap<String, u64> = BTreeMap::new();
    for entry in &entries {
        *by_tool
            .entry(entry["tool"].as_str().unwrap_or("unknown").to_string())
            .or_default() += 1;
        *by_outcome
            .entry(entry["outcome"].as_str().unwrap_or("unknown").to_string())
            .or_default() += 1;
        *by_scope
            .entry(entry["scope"].as_str().unwrap_or("unscoped").to_string())
            .or_default() += 1;
        *by_client
            .entry(entry["client"].as_str().unwrap_or("unknown").to_string())
            .or_default() += 1;
    }

    let start = entries.len().saturating_sub(limit);
    Ok(AuditReport {
        summary: AuditSummary {
            total: entries.len(),
            by_tool,
            by_outcome,
            by_scope,
            by_client,
        },
        recent: entries[start..].to_vec(),
    })
}

/// Restore `snapshot.bin.<index>` over the current snapshot.
///
/// The current snapshot and (unless `keep_wal`) the WAL are archived next to
/// the data files with a timestamp suffix.
pub(crate) fn restore_backup(
    data_dir: &Path,
    index: usize,
    keep_wal: bool,
    now: i64,
) -> Result<RestoreReport, BoxError> {
    let snapshot_path = data_dir.join(SNAPSHOT_FILE);
    let wal_path = data_dir.join(WAL_FILE);
    let backup = snapshot::backup_path(&snapshot_path, index);

    if snapshot::load(&backup)?.is_none() {
        return Err(io::Error::other(format!("no snapshot backup at {}", backup.display())).into());
    }

    // Stage the restore first so a copy failure leaves the current snapshot alone.
    let staged = data_dir.join("snapshot.bin.restore.tmp");
    fs::copy(&backup, &staged)?;
    fs::OpenOptions::new()
        .write(true)
        .open(&staged)?
        .sync_all()?;

    let replaced_snapshot = if snapshot_path.exists() {
        let archived = data_dir.join(format!("snapshot.bin.replaced-{now}"));
        fs::rename(&snapshot_path, &archived)?;
        Some(archived)
    } else {
        None
    };
    fs::rename(&staged, &snapshot_path)?;

    let archived_wal = if !keep_wal && wal_path.exists() {
        let archived = data_dir.join(format!("wal.log.replaced-{now}"));
        fs::rename(&wal_path, &archived)?;
        Some(archived)
    } else {
        None
    };

    Ok(RestoreReport {
        restored_from: backup.display().to_string(),
        replaced_snapshot: replaced_snapshot.map(|path| path.display().to_string()),
        archived_wal: archived_wal.map(|path| path.display().to_string()),
        kept_wal: keep_wal,
    })
}

/// Purge optionally-selected memories and compact the WAL into a snapshot.
///
/// A dry run performs the purges in memory and drops the store without
/// snapshotting, so nothing on disk changes (apart from WAL tail recovery).
pub(crate) fn compact(
    data_dir: &Path,
    purge_expired: bool,
    superseded_days: Option<i64>,
    unread_days: Option<i64>,
    dry_run: bool,
    now: i64,
) -> Result<CompactReport, BoxError> {
    crate::daemon::ensure_data_dir(data_dir)?;
    let _lock = DataDirLock::acquire(data_dir)?;
    let (mut store, _) = PersistentStore::open(StorageConfig::new(data_dir))?;

    let nodes_before = store.store().len();
    let cutoff = superseded_days.map(|days| now.saturating_sub(days.saturating_mul(SECS_PER_DAY)));

    let expired_purged = if purge_expired {
        store.purge_expired_nodes(now, 0)
    } else {
        0
    };
    let superseded_purged = cutoff
        .map(|cutoff| store.purge_superseded_nodes(cutoff))
        .unwrap_or(0);
    let unread_purged = unread_days
        .map(|days| store.purge_unread_nodes(days, now))
        .unwrap_or(0);
    let wal_bytes_before = store.wal_bytes();

    let snapshot = if dry_run {
        None
    } else {
        Some(store.snapshot(now)?)
    };

    Ok(CompactReport {
        nodes_before,
        nodes_after: store.store().len(),
        expired_purged,
        superseded_purged,
        unread_purged,
        snapshot_nodes_purged: snapshot
            .as_ref()
            .map(|report| report.nodes_purged)
            .unwrap_or(0),
        records_compacted: snapshot
            .as_ref()
            .map(|report| report.records_compacted)
            .unwrap_or(0),
        wal_bytes_before,
        dry_run,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contract::WriteInput;
    use crate::model::TtlTier;

    const NOW: i64 = 1_000_000;

    fn write(store: &mut PersistentStore, path: &str, tier: TtlTier) {
        store
            .write(
                WriteInput::new(
                    path,
                    "Demo title",
                    "A sufficiently long one-line summary.",
                    "Body text.",
                    vec!["demo".to_string(), "test".to_string()],
                    tier,
                ),
                NOW,
            )
            .unwrap();
    }

    #[test]
    fn doctor_reports_a_healthy_directory() {
        let dir = tempfile::tempdir().unwrap();
        let (mut store, _) = PersistentStore::open(StorageConfig::new(dir.path())).unwrap();
        write(&mut store, "/projects/demo/a", TtlTier::Sprint);
        store.snapshot(NOW).unwrap();
        write(&mut store, "/projects/demo/b", TtlTier::Sprint);
        drop(store);

        let report = doctor(dir.path()).unwrap();
        assert!(report.snapshot.present && report.snapshot.valid);
        assert_eq!(report.snapshot.nodes, Some(1));
        assert!(report.wal.present);
        assert_eq!(report.wal.records, 1);
        assert_eq!(report.wal.truncated_bytes, 0);
        assert!(report.integrity.ok);
        assert!(report.integrity.issues.is_empty());
    }

    #[test]
    fn audit_summarizes_and_filters_entries() {
        let dir = tempfile::tempdir().unwrap();
        let lines = [
            r#"{"ts":1,"scope":"/projects/a","tool":"memento_search","paths":[],"outcome":"ok","client":"OpenCode"}"#,
            r#"{"ts":2,"scope":"/projects/a/b","tool":"memento_write","paths":["/projects/a/b"],"outcome":"tool_error"}"#,
            r#"{"ts":3,"scope":null,"tool":"memento_overview","paths":[],"outcome":"ok"}"#,
            "not json",
        ];
        std::fs::write(dir.path().join("audit.log"), lines.join("\n")).unwrap();

        let report = audit(dir.path(), None, 2).unwrap();
        assert_eq!(report.summary.total, 3);
        assert_eq!(report.summary.by_tool["memento_search"], 1);
        assert_eq!(report.summary.by_outcome["tool_error"], 1);
        assert_eq!(report.summary.by_client["OpenCode"], 1);
        assert_eq!(report.summary.by_client["unknown"], 2);
        assert_eq!(report.recent.len(), 2);

        let scoped = audit(dir.path(), Some("/projects/a"), 10).unwrap();
        assert_eq!(scoped.summary.total, 2);
        assert!(!scoped.summary.by_scope.contains_key("unscoped"));
    }

    #[test]
    fn compact_dry_run_does_not_touch_disk() {
        let dir = tempfile::tempdir().unwrap();
        let (mut store, _) = PersistentStore::open(StorageConfig::new(dir.path())).unwrap();
        write(&mut store, "/projects/demo/a", TtlTier::Sprint);
        drop(store);
        let wal_before = fs::metadata(dir.path().join(WAL_FILE)).unwrap().len();

        let report = compact(dir.path(), true, None, None, true, NOW + 1_000).unwrap();
        assert!(report.dry_run);
        assert_eq!(report.nodes_before, 1);
        assert_eq!(report.nodes_after, 1, "a live node is not purged");
        assert_eq!(
            fs::metadata(dir.path().join(WAL_FILE)).unwrap().len(),
            wal_before
        );
    }

    #[test]
    fn compact_purges_expired_and_writes_a_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let (mut store, _) = PersistentStore::open(StorageConfig::new(dir.path())).unwrap();
        write(&mut store, "/projects/demo/short", TtlTier::Ephemeral);
        write(&mut store, "/projects/demo/long", TtlTier::Architectural);
        drop(store);

        let later = NOW + TtlTier::Ephemeral.base_ttl_secs().unwrap() + 1;
        let report = compact(dir.path(), true, None, None, false, later).unwrap();
        assert_eq!(report.expired_purged, 1);
        assert_eq!(report.nodes_after, 1);

        let (store, _) = PersistentStore::open(StorageConfig::new(dir.path())).unwrap();
        assert_eq!(store.store().len(), 1);
        assert!(store.store().node("/projects/demo/long").is_some());
    }

    #[test]
    fn restore_backup_replaces_and_archives() {
        let dir = tempfile::tempdir().unwrap();
        let (mut store, _) = PersistentStore::open(StorageConfig::new(dir.path())).unwrap();
        write(&mut store, "/projects/demo/a", TtlTier::Sprint);
        store.snapshot(NOW).unwrap();
        write(&mut store, "/projects/demo/b", TtlTier::Sprint);
        store.snapshot(NOW + 1).unwrap();
        drop(store);

        let report = restore_backup(dir.path(), 1, false, NOW + 2).unwrap();
        assert!(report.replaced_snapshot.is_some());
        assert!(report.archived_wal.is_some());

        let (store, _) = PersistentStore::open(StorageConfig::new(dir.path())).unwrap();
        assert_eq!(store.store().len(), 1);
        assert!(store.store().node("/projects/demo/a").is_some());
    }
}
