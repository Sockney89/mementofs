//! Frozen on-disk format fixtures.
//!
//! These files represent format v2 as of 0.11 and must keep loading forever. They are
//! regenerated only deliberately:
//!
//! ```sh
//! MEMENTOFS_WRITE_FIXTURES=1 cargo test --release --test format_compat \
//!   generate_format_fixtures -- --ignored --nocapture
//! ```
//!
//! The generator refuses to run without the environment variable.

use std::path::{Path, PathBuf};
use std::process::Command;

use mementofs::contract::WriteInput;
use mementofs::model::{EdgeRelation, TtlTier};
use mementofs::storage::{PersistentStore, StorageConfig, SyncPolicy};

const NOW: i64 = 1_700_000_000;
const FIXTURE_PASSPHRASE: &str = "fixture-passphrase";

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn fixtures() -> PathBuf {
    root().join("tests/fixtures/format-v2")
}

fn exe() -> &'static str {
    env!("CARGO_BIN_EXE_mementofs")
}

fn copy_dir(source: &Path, target: &Path) {
    std::fs::create_dir_all(target).unwrap();
    for entry in std::fs::read_dir(source).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        let destination = target.join(path.file_name().unwrap());
        if path.is_dir() {
            copy_dir(&path, &destination);
        } else {
            std::fs::copy(&path, &destination).unwrap();
        }
    }
}

fn write_node(
    store: &mut PersistentStore,
    path: &str,
    title: &str,
    body: &str,
    links: &[(&str, EdgeRelation)],
    supersedes: Option<&str>,
) {
    let mut input = WriteInput::new(
        path,
        title,
        "A sufficiently long fixture summary.",
        body,
        vec!["fixture".to_string(), "format".to_string()],
        TtlTier::Permanent,
    );
    input.links = links
        .iter()
        .map(|(target, relation)| ((*target).to_string(), *relation))
        .collect();
    input.supersedes_path = supersedes.map(str::to_string);
    store.write(input, NOW).unwrap();
}

#[test]
#[ignore = "regenerates the frozen format fixtures"]
fn generate_format_fixtures() {
    if std::env::var("MEMENTOFS_WRITE_FIXTURES").ok().as_deref() != Some("1") {
        return;
    }

    let fixtures = fixtures();
    let _ = std::fs::remove_dir_all(&fixtures);
    let data = fixtures.join("data");
    std::fs::create_dir_all(&data).unwrap();

    let mut config = StorageConfig::new(&data);
    config.sync_policy = SyncPolicy::Never;
    config.snapshot_bytes_threshold = u64::MAX;
    config.snapshot_record_threshold = u64::MAX;
    {
        let (mut store, _) = PersistentStore::open(config).unwrap();
        write_node(
            &mut store,
            "/projects/fixture/alpha",
            "Alpha",
            "Alpha body.",
            &[],
            None,
        );
        write_node(
            &mut store,
            "/projects/fixture/beta",
            "Beta",
            "Beta body.",
            &[],
            None,
        );
        write_node(
            &mut store,
            "/projects/fixture/gamma",
            "Gamma",
            "Gamma body.",
            &[],
            None,
        );
        write_node(
            &mut store,
            "/projects/fixture/delta",
            "Delta",
            "Delta body.",
            &[],
            Some("/projects/fixture/gamma"),
        );
        write_node(
            &mut store,
            "/projects/fixture/epsilon",
            "Epsilon",
            "Links to [[/projects/fixture/future]].",
            &[],
            None,
        );
        store
            .link(
                "/projects/fixture/alpha",
                "/projects/fixture/beta",
                EdgeRelation::Calls,
                false,
                NOW + 1,
            )
            .unwrap();
        // Snapshot A-E, then leave F only in the WAL.
        store.snapshot(NOW + 2).unwrap();
        write_node(
            &mut store,
            "/projects/fixture/zeta",
            "Zeta",
            "Zeta body.",
            &[],
            None,
        );
    }

    let export = Command::new(exe())
        .arg("--data-dir")
        .arg(&data)
        .args(["export", "--out"])
        .arg(fixtures.join("export.jsonl"))
        .output()
        .unwrap();
    assert!(export.status.success(), "{:?}", export);

    let encrypted = Command::new(exe())
        .env("MEMENTOFS_PASSPHRASE", FIXTURE_PASSPHRASE)
        .arg("--data-dir")
        .arg(&data)
        .args(["export", "--out"])
        .arg(fixtures.join("export.enc"))
        .arg("--encrypt")
        .output()
        .unwrap();
    assert!(encrypted.status.success(), "{:?}", encrypted);

    // A data dir whose final WAL frame is torn.
    let torn = fixtures.join("torn-tail");
    std::fs::create_dir_all(&torn).unwrap();
    std::fs::copy(data.join("snapshot.bin"), torn.join("snapshot.bin")).unwrap();
    let wal = std::fs::read(data.join("wal.log")).unwrap();
    std::fs::write(torn.join("wal.log"), &wal[..wal.len() - 5]).unwrap();

    std::fs::write(
        fixtures.join("README.md"),
        "# Frozen format-v2 fixtures\n\n\
         Generated by `MEMENTOFS_WRITE_FIXTURES=1 cargo test --release --test format_compat \
         generate_format_fixtures -- --ignored --nocapture` at 0.11.\n\n\
         `data/`      snapshot + WAL: 6 nodes (one superseded), 2 edges, 1 pending link\n\
         `export.jsonl` / `export.enc`  the same graph (passphrase: `fixture-passphrase`)\n\
         `torn-tail/` snapshot + a WAL truncated by 5 bytes (final frame lost)\n\n\
         Do not regenerate these unless the format version changes. They are the \
         1.x compatibility guarantee.\n",
    )
    .unwrap();
}

#[test]
fn frozen_v2_data_dir_still_loads() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    copy_dir(&fixtures().join("data"), &data);

    let (store, report) = PersistentStore::open(StorageConfig::new(&data)).unwrap();
    assert!(report.records_replayed >= 1);
    assert_eq!(store.store().len(), 6);
    for path in [
        "/projects/fixture/alpha",
        "/projects/fixture/beta",
        "/projects/fixture/gamma",
        "/projects/fixture/delta",
        "/projects/fixture/epsilon",
        "/projects/fixture/zeta",
    ] {
        assert!(store.store().node(path).is_some(), "missing {path}");
    }
}

#[test]
fn frozen_exports_import() {
    for (archive, encrypted) in [("export.jsonl", false), ("export.enc", true)] {
        let dir = tempfile::tempdir().unwrap();
        let mut command = Command::new(exe());
        command
            .arg("--data-dir")
            .arg(dir.path())
            .args(["import", "--in"])
            .arg(fixtures().join(archive));
        if encrypted {
            command.env("MEMENTOFS_PASSPHRASE", FIXTURE_PASSPHRASE);
        }
        let output = command.output().unwrap();
        assert!(output.status.success(), "{archive}: {:?}", output);

        let (store, _) = PersistentStore::open(StorageConfig::new(dir.path())).unwrap();
        assert_eq!(store.store().len(), 6, "{archive}");
    }
}

#[test]
fn torn_tail_fixture_recovers_the_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    copy_dir(&fixtures().join("torn-tail"), &data);

    let (store, report) = PersistentStore::open(StorageConfig::new(&data)).unwrap();
    assert_eq!(store.store().len(), 5, "the final WAL frame is lost");
    assert!(report.bytes_truncated > 0);
}

#[test]
fn unknown_snapshot_version_is_rejected_cleanly() {
    for version in [1u16, 99] {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        copy_dir(&fixtures().join("data"), &data);

        let snapshot_path = data.join("snapshot.bin");
        let mut bytes = std::fs::read(&snapshot_path).unwrap();
        bytes[8..10].copy_from_slice(&version.to_le_bytes());
        std::fs::write(&snapshot_path, &bytes).unwrap();

        match PersistentStore::open(StorageConfig::new(&data)) {
            Ok(_) => panic!("snapshot version {version} must not open"),
            Err(error) => assert!(
                error.to_string().to_lowercase().contains("unsupported"),
                "version {version}: {error}"
            ),
        }
    }
}
