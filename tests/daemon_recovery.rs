//! Hardening tests: crash recovery and concurrent clients through one daemon.

mod common;

use serde_json::json;

use common::*;

fn write_args(path: &str, title: &str) -> String {
    format!(
        r#"{{"path":"{path}","title":"{title}","summary":"A sufficiently long one-line summary.","body":"Body for {title}.","tags":["demo","hardening"],"ttl_tier":"sprint"}}"#
    )
}

#[test]
fn hard_kill_preserves_acknowledged_writes() {
    let dir = tempfile::tempdir().unwrap();
    let mut daemon = DaemonChild::spawn(dir.path());

    let mut paths = Vec::new();
    for i in 0..20 {
        let path = format!("/projects/crash/topic-{i}/node");
        call_json(
            dir.path(),
            "memento_write",
            &write_args(&path, &format!("Crash note {i}")),
        );
        paths.push(path);
    }

    // Simulate a crash: no snapshot, no graceful shutdown.
    daemon.hard_kill();
    wait_until_stopped(dir.path());

    let _restarted = DaemonChild::spawn(dir.path());
    let view = call_json(dir.path(), "memento_overview", "{}");
    assert_eq!(view["total_nodes"], 20);
    for path in &paths {
        let text = call_text(
            dir.path(),
            "memento_read",
            &format!(r#"{{"paths":["{path}"]}}"#),
        );
        assert!(text.contains(&format!("Path: {path}")), "{text}");
    }
}

#[test]
fn snapshot_then_wal_then_crash_recovers_both() {
    let dir = tempfile::tempdir().unwrap();

    let mut daemon = DaemonChild::spawn(dir.path());
    call_json(
        dir.path(),
        "memento_write",
        &write_args("/projects/mixed/snapshot/node", "Snapshotted note"),
    );
    daemon.stop_gracefully();
    assert!(dir.path().join("snapshot.bin").exists());

    let mut daemon = DaemonChild::spawn(dir.path());
    call_json(
        dir.path(),
        "memento_write",
        &write_args("/projects/mixed/wal/node", "Wal-only note"),
    );
    daemon.hard_kill();
    wait_until_stopped(dir.path());

    let _restarted = DaemonChild::spawn(dir.path());
    let view = call_json(dir.path(), "memento_overview", "{}");
    assert_eq!(view["total_nodes"], 2);
    for (path, title) in [
        ("/projects/mixed/snapshot/node", "Snapshotted note"),
        ("/projects/mixed/wal/node", "Wal-only note"),
    ] {
        let text = call_text(
            dir.path(),
            "memento_read",
            &format!(r#"{{"paths":["{path}"]}}"#),
        );
        assert!(text.contains(&format!("Title: {title}")), "{text}");
    }
}

#[test]
fn concurrent_clients_keep_the_graph_consistent() {
    let dir = tempfile::tempdir().unwrap();
    let mut daemon = DaemonChild::spawn(dir.path());

    let mut handles = Vec::new();
    for worker in 0..4u32 {
        let data_dir = dir.path().to_path_buf();
        handles.push(std::thread::spawn(move || {
            let mut client = McpClient::spawn(&data_dir, false);
            client.initialize();

            for i in 0..50 {
                let path = format!("/projects/stress/worker-{worker}/node-{i}");
                let response = client.call(
                    "memento_write",
                    json!({
                        "path": path,
                        "title": "Stress note",
                        "summary": "A sufficiently long one-line summary.",
                        "body": "Concurrent body.",
                        "tags": ["stress", "demo"],
                        "ttl_tier": "sprint"
                    }),
                );
                assert!(response["result"]["isError"].is_null(), "{response}");
            }

            // Every worker hammers the same path: last writer wins, no duplicates.
            for _ in 0..5 {
                let response = client.call(
                    "memento_write",
                    json!({
                        "path": "/projects/stress/shared",
                        "title": "Stress note",
                        "summary": "A sufficiently long one-line summary.",
                        "body": "Shared body.",
                        "tags": ["stress", "shared"],
                        "ttl_tier": "sprint"
                    }),
                );
                assert!(response["result"]["isError"].is_null(), "{response}");
            }
        }));
    }
    for handle in handles {
        handle.join().expect("stress worker");
    }

    let view = call_json(dir.path(), "memento_overview", "{}");
    assert_eq!(view["total_nodes"], 201);
    let shared = call_text(
        dir.path(),
        "memento_read",
        r#"{"paths":["/projects/stress/shared"]}"#,
    );
    assert!(shared.contains("Title: Stress note"));
    let tags_line = shared
        .lines()
        .find(|line| line.starts_with("Tags: "))
        .expect("tags line");
    assert_eq!(tags_line, "Tags: stress, shared", "tags must not duplicate");

    // The WAL must replay to the same graph after a hard kill.
    daemon.hard_kill();
    wait_until_stopped(dir.path());
    let _restarted = DaemonChild::spawn(dir.path());
    let view = call_json(dir.path(), "memento_overview", "{}");
    assert_eq!(view["total_nodes"], 201);
}
