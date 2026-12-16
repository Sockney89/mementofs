//! CLI-level tests for the 0.3 maintenance commands.

mod common;

use std::path::Path;
use std::process::{Command, Output};

use serde_json::Value;

use common::*;

fn cli(data_dir: &Path, args: &[&str]) -> Output {
    Command::new(exe())
        .arg("--data-dir")
        .arg(data_dir)
        .args(args)
        .output()
        .expect("run mementofs")
}

fn cli_env(data_dir: &Path, args: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut command = Command::new(exe());
    command.arg("--data-dir").arg(data_dir).args(args);
    for (key, value) in envs {
        command.env(key, value);
    }
    command.output().expect("run mementofs")
}

fn write_demo(data_dir: &Path, path: &str, title: &str) {
    let arguments = format!(
        r#"{{"path":"{path}","title":"{title}","summary":"A sufficiently long one-line summary.","body":"Body for {title}.","tags":["demo","maintenance"],"ttl_tier":"architectural"}}"#
    );
    let output = cli(data_dir, &["call", "memento_write", &arguments]);
    assert!(
        output.status.success(),
        "write failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn stop_and_wait(data_dir: &Path) {
    stop_daemon(data_dir);
    wait_until_stopped(data_dir);
}

#[test]
fn export_import_round_trip() {
    let source = tempfile::tempdir().unwrap();
    let _source_guard = DaemonGuard::new(source.path());
    write_demo(source.path(), "/projects/demo/a", "Alpha note");
    write_demo(source.path(), "/projects/demo/b", "Beta note");
    stop_and_wait(source.path());

    let archive = source.path().join("export.jsonl");
    let archive_arg = archive.to_str().unwrap();
    let export = cli(source.path(), &["export", "--out", archive_arg]);
    assert!(
        export.status.success(),
        "export failed: {}",
        String::from_utf8_lossy(&export.stderr)
    );
    assert!(archive.exists());

    let target = tempfile::tempdir().unwrap();
    let _target_guard = DaemonGuard::new(target.path());
    let import = cli(target.path(), &["import", "--in", archive_arg]);
    assert!(
        import.status.success(),
        "import failed: {}",
        String::from_utf8_lossy(&import.stderr)
    );

    let hits = call_json(target.path(), "memento_search", r#"{"query":"alpha"}"#);
    assert_eq!(hits[0]["path"], "/projects/demo/a");
    let overview = call_json(target.path(), "memento_overview", "{}");
    assert_eq!(overview["total_nodes"], 2);

    // A non-empty target needs --force.
    stop_and_wait(target.path());
    let again = cli(target.path(), &["import", "--in", archive_arg]);
    assert!(!again.status.success());
    let forced = cli(target.path(), &["import", "--in", archive_arg, "--force"]);
    assert!(forced.status.success());
}

#[test]
fn encrypted_export_and_import() {
    let source = tempfile::tempdir().unwrap();
    let _guard = DaemonGuard::new(source.path());
    write_demo(source.path(), "/projects/demo/secret", "Secret note");
    stop_and_wait(source.path());

    let archive = source.path().join("export.enc");
    let archive_arg = archive.to_str().unwrap();
    let export = cli_env(
        source.path(),
        &["export", "--out", archive_arg, "--encrypt"],
        &[("MEMENTOFS_PASSPHRASE", "correct horse")],
    );
    assert!(
        export.status.success(),
        "encrypted export failed: {}",
        String::from_utf8_lossy(&export.stderr)
    );
    let bytes = std::fs::read(&archive).unwrap();
    assert!(bytes.starts_with(b"MEMENTOFS-ENC-1\n"));
    assert!(!String::from_utf8_lossy(&bytes).contains("/projects/demo/secret"));

    let target = tempfile::tempdir().unwrap();
    let _target_guard = DaemonGuard::new(target.path());
    let import = cli_env(
        target.path(),
        &["import", "--in", archive_arg],
        &[("MEMENTOFS_PASSPHRASE", "correct horse")],
    );
    assert!(
        import.status.success(),
        "encrypted import failed: {}",
        String::from_utf8_lossy(&import.stderr)
    );
    let hits = call_json(target.path(), "memento_search", r#"{"query":"secret"}"#);
    assert_eq!(hits[0]["path"], "/projects/demo/secret");
}

#[test]
fn wrong_passphrase_and_missing_passphrase_fail() {
    let source = tempfile::tempdir().unwrap();
    let _guard = DaemonGuard::new(source.path());
    write_demo(source.path(), "/projects/demo/a", "Alpha note");
    stop_and_wait(source.path());

    let archive = source.path().join("export.enc");
    let archive_arg = archive.to_str().unwrap();
    assert!(
        cli_env(
            source.path(),
            &["export", "--out", archive_arg, "--encrypt"],
            &[("MEMENTOFS_PASSPHRASE", "right")],
        )
        .status
        .success()
    );

    let target = tempfile::tempdir().unwrap();
    let missing = cli(target.path(), &["import", "--in", archive_arg]);
    assert!(!missing.status.success());

    let wrong = cli_env(
        target.path(),
        &["import", "--in", archive_arg],
        &[("MEMENTOFS_PASSPHRASE", "wrong")],
    );
    assert!(!wrong.status.success());
    assert!(String::from_utf8_lossy(&wrong.stderr).contains("cannot decrypt"));
}

#[test]
fn doctor_reports_a_corrupt_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let _guard = DaemonGuard::new(dir.path());
    write_demo(dir.path(), "/projects/demo/a", "Alpha note");
    stop_and_wait(dir.path());

    let healthy = cli(dir.path(), &["doctor", "--json"]);
    assert!(healthy.status.success());
    let report: Value = serde_json::from_slice(&healthy.stdout).unwrap();
    assert_eq!(report["snapshot"]["present"], true);
    assert_eq!(report["snapshot"]["valid"], true);
    assert_eq!(report["wal"]["error"], Value::Null);

    std::fs::write(dir.path().join("snapshot.bin"), b"not a snapshot").unwrap();
    let broken = cli(dir.path(), &["doctor", "--json"]);
    assert!(broken.status.success());
    let report: Value = serde_json::from_slice(&broken.stdout).unwrap();
    assert_eq!(report["snapshot"]["valid"], false);
    assert!(report["snapshot"]["error"].is_string());
}

#[test]
fn compact_dry_run_and_restore_backup_through_the_cli() {
    let dir = tempfile::tempdir().unwrap();
    let _guard = DaemonGuard::new(dir.path());
    write_demo(dir.path(), "/projects/demo/a", "Alpha note");
    stop_and_wait(dir.path());

    let dry = cli(dir.path(), &["compact", "--dry-run"]);
    assert!(
        dry.status.success(),
        "compact dry run failed: {}",
        String::from_utf8_lossy(&dry.stderr)
    );
    let report: Value = serde_json::from_slice(&dry.stdout).unwrap();
    assert_eq!(report["dry_run"], true);
    assert_eq!(report["nodes_before"], 1);

    let restore_without_confirmation = cli(dir.path(), &["restore-backup", "1"]);
    assert!(!restore_without_confirmation.status.success());

    // A second snapshot generation creates snapshot.bin.1.
    let (mut store, _) = mementofs::storage::PersistentStore::open(
        mementofs::storage::StorageConfig::new(dir.path()),
    )
    .unwrap();
    store.snapshot(1).unwrap();
    drop(store);

    let restore = cli(dir.path(), &["restore-backup", "1", "--yes"]);
    assert!(
        restore.status.success(),
        "restore failed: {}",
        String::from_utf8_lossy(&restore.stderr)
    );
    let report: Value = serde_json::from_slice(&restore.stdout).unwrap();
    assert!(report["replaced_snapshot"].is_string());
}
