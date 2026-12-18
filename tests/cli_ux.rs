//! CLI usability tests: argument helpers, tool listing, setup snippets,
//! completions and service dry-run output.

mod common;

use std::process::{Command, Output};

use serde_json::Value;

use common::*;

fn cli(args: &[&str]) -> Output {
    Command::new(exe())
        .args(args)
        .output()
        .expect("run mementofs")
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).to_string()
}

fn cli_ok(args: &[&str]) -> Output {
    let output = cli(args);
    assert!(output.status.success(), "{}", stderr(&output));
    output
}

fn stop_and_wait(data_dir: &std::path::Path) {
    stop_daemon(data_dir);
    wait_until_stopped(data_dir);
}

#[test]
fn call_accepts_arg_overrides() {
    let dir = tempfile::tempdir().unwrap();
    let _guard = DaemonGuard::new(dir.path());
    let data_dir = dir.path().to_str().unwrap();

    let output = cli(&[
        "--data-dir",
        data_dir,
        "call",
        "memento_write",
        "--arg",
        "path=/projects/demo/args",
        "--arg",
        "title=Args note",
        "--arg",
        "summary=A sufficiently long one-line summary.",
        "--arg",
        "body=body",
        "--arg",
        "tags=[\"demo\",\"args\"]",
        "--arg",
        "ttl_tier=sprint",
    ]);
    assert!(output.status.success(), "{}", stderr(&output));
    let receipt: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(receipt["path"], "/projects/demo/args");

    let output = cli(&[
        "--data-dir",
        data_dir,
        "call",
        "memento_search",
        "--arg",
        "query=args",
        "--pretty",
    ]);
    assert!(output.status.success(), "{}", stderr(&output));
    let hits: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(hits[0]["path"], "/projects/demo/args");
}

#[test]
fn tools_lists_the_six_memento_tools() {
    let output = cli(&["tools"]);
    assert!(output.status.success());
    let text = String::from_utf8_lossy(&output.stdout);
    for name in [
        "memento_overview",
        "memento_search",
        "memento_read",
        "memento_write",
        "memento_link",
        "memento_forget",
    ] {
        assert!(text.contains(name), "missing {name}: {text}");
    }

    let output = cli(&["tools", "--json"]);
    assert!(output.status.success());
    let tools: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(tools.as_array().unwrap().len(), 6);
    assert_eq!(tools[0]["inputSchema"]["additionalProperties"], false);
}

#[test]
fn init_prints_opencode_and_agents_snippets() {
    let output = cli(&["init"]);
    assert!(output.status.success());
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("opencode.json"));
    assert!(text.contains("\"servers\""));
    assert!(text.contains("AGENTS.md"));
    assert!(text.contains("memento_overview"));
}

#[test]
fn completions_generate_for_each_shell() {
    for shell in ["bash", "zsh", "fish", "powershell"] {
        let output = cli(&["completions", shell]);
        assert!(output.status.success(), "{shell}: {}", stderr(&output));
        assert!(!output.stdout.is_empty(), "{shell} produced no completions");
    }
}

#[test]
fn service_install_dry_run_shows_the_platform_artifact() {
    let dir = tempfile::tempdir().unwrap();
    let output = cli(&[
        "--data-dir",
        dir.path().to_str().unwrap(),
        "service",
        "install",
        "--dry-run",
    ]);
    assert!(output.status.success(), "{}", stderr(&output));
    let text = String::from_utf8_lossy(&output.stdout);

    #[cfg(windows)]
    assert!(text.contains("schtasks"), "{text}");
    #[cfg(target_os = "linux")]
    assert!(text.contains("systemctl --user"), "{text}");
    #[cfg(target_os = "macos")]
    assert!(text.contains("launchctl"), "{text}");
}

#[test]
fn friendly_verbs_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let _guard = DaemonGuard::new(dir.path());
    let data_dir = dir.path().to_str().unwrap();

    for path in ["/projects/demo/a", "/projects/demo/b"] {
        cli_ok(&[
            "--data-dir",
            data_dir,
            "write",
            "--path",
            path,
            "--title",
            "Friendly note",
            "--summary",
            "A sufficiently long one-line summary.",
            "--body",
            "body",
            "--tags",
            "demo,friendly",
            "--ttl-tier",
            "sprint",
        ]);
    }

    let search = cli_ok(&[
        "--data-dir",
        data_dir,
        "search",
        "friendly",
        "--tags-all",
        "demo",
    ]);
    let hits: Value = serde_json::from_slice(&search.stdout).unwrap();
    assert_eq!(hits.as_array().unwrap().len(), 2);

    let read = cli_ok(&["--data-dir", data_dir, "read", "/projects/demo/a"]);
    assert!(String::from_utf8_lossy(&read.stdout).contains("Title: Friendly note"));

    let linked = cli_ok(&[
        "--data-dir",
        data_dir,
        "link",
        "/projects/demo/a",
        "/projects/demo/b",
        "--relation",
        "calls",
    ]);
    assert_eq!(
        String::from_utf8_lossy(&linked.stdout).trim(),
        r#"{"changed":true}"#
    );

    cli_ok(&["--data-dir", data_dir, "forget", "/projects/demo/b"]);
    let read = cli_ok(&["--data-dir", data_dir, "read", "/projects/demo/b"]);
    assert!(String::from_utf8_lossy(&read.stdout).contains("Path not found"));
}

#[test]
fn logs_prints_daemon_output() {
    let dir = tempfile::tempdir().unwrap();
    let _guard = DaemonGuard::new(dir.path());
    call_json(dir.path(), "memento_overview", "{}");
    let output = cli_ok(&[
        "--data-dir",
        dir.path().to_str().unwrap(),
        "logs",
        "--lines",
        "20",
    ]);
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("mementofs daemon:"), "{text}");
}

#[test]
fn status_reports_uptime_sizes_and_log_path() {
    let dir = tempfile::tempdir().unwrap();
    let _guard = DaemonGuard::new(dir.path());
    call_json(dir.path(), "memento_overview", "{}");

    let output = cli_ok(&[
        "--data-dir",
        dir.path().to_str().unwrap(),
        "status",
        "--json",
    ]);
    let status: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(status["running"], true);
    assert!(status["uptime_secs"].is_number());
    assert!(status["snapshot_bytes"].is_number());
    assert!(status["data_dir_bytes"].is_number());
    assert!(status["log_path"].as_str().unwrap().ends_with("daemon.log"));
    assert_eq!(status["stats"]["poisoned"], false);
}

#[test]
fn doctor_switches_to_live_mode_while_running() {
    let dir = tempfile::tempdir().unwrap();
    let _guard = DaemonGuard::new(dir.path());
    call_json(dir.path(), "memento_overview", "{}");

    let output = cli_ok(&[
        "--data-dir",
        dir.path().to_str().unwrap(),
        "doctor",
        "--json",
    ]);
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["live"], true);
    assert_eq!(report["status"]["running"], true);
}

#[test]
fn duplicates_cluster_and_consolidate_draft() {
    let dir = tempfile::tempdir().unwrap();
    let _guard = DaemonGuard::new(dir.path());
    for path in ["/projects/demo/a", "/projects/demo/b", "/projects/demo/c"] {
        call_json(
            dir.path(),
            "memento_write",
            &format!(
                r#"{{"path":"{path}","title":"JWT token validation contract","summary":"RS256 bearer token validation rules and key rotation.","body":"Same body {path}","tags":["demo","duplicates"],"ttl_tier":"architectural"}}"#
            ),
        );
    }
    call_json(
        dir.path(),
        "memento_write",
        r#"{"path":"/projects/demo/d","title":"Postgres pool","summary":"Migration and vacuum notes for the database.","body":"Different body","tags":["demo","db"],"ttl_tier":"sprint"}"#,
    );
    stop_and_wait(dir.path());

    let output = cli_ok(&[
        "--data-dir",
        dir.path().to_str().unwrap(),
        "duplicates",
        "--clusters",
        "--json",
    ]);
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    let clusters = report["clusters"].as_array().unwrap();
    assert!(!clusters.is_empty());
    assert!(clusters[0]["members"].as_array().unwrap().len() >= 2);

    let output = cli_ok(&[
        "--data-dir",
        dir.path().to_str().unwrap(),
        "consolidate",
        "/projects/demo/a",
        "--json",
    ]);
    let draft: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(draft["members"].as_array().unwrap().len() >= 2);
    assert!(draft["draft"]["path"].is_string());
    assert!(draft["draft"]["supersedes_path"].is_string());
    assert!(draft["draft"]["body"].as_str().unwrap().chars().count() <= 1200);
}

#[cfg(not(feature = "local-embed"))]
#[test]
fn reindex_reports_a_missing_embedder_backend() {
    let dir = tempfile::tempdir().unwrap();
    let no_embedder = cli(&[
        "--data-dir",
        dir.path().to_str().unwrap(),
        "reindex",
        "--dry-run",
    ]);
    assert!(!no_embedder.status.success());
    assert!(stderr(&no_embedder).contains("embedder"));

    let not_compiled = cli(&[
        "--data-dir",
        dir.path().to_str().unwrap(),
        "reindex",
        "--embedder",
        "local",
        "--dry-run",
    ]);
    assert!(!not_compiled.status.success());
    assert!(stderr(&not_compiled).contains("local-embed"));
}

#[test]
fn read_only_cli_rejects_writes_but_allows_reads() {
    let dir = tempfile::tempdir().unwrap();
    let _guard = DaemonGuard::new(dir.path());
    let data_dir = dir.path().to_str().unwrap();

    let write = cli(&[
        "--data-dir",
        data_dir,
        "--read-only",
        "call",
        "memento_write",
        r#"{"path":"/projects/demo/a","title":"Read only","summary":"A sufficiently long one-line summary.","body":"body","tags":["demo","policy"],"ttl_tier":"sprint"}"#,
    ]);
    assert!(!write.status.success());
    assert!(String::from_utf8_lossy(&write.stdout).contains("ERR_READ_ONLY"));

    let overview = cli_ok(&[
        "--data-dir",
        data_dir,
        "--read-only",
        "call",
        "memento_overview",
        "{}",
    ]);
    assert!(!overview.stdout.is_empty());
}

#[test]
fn unused_lists_never_read_memories_and_compact_previews_them() {
    let dir = tempfile::tempdir().unwrap();
    let _guard = DaemonGuard::new(dir.path());
    for path in ["/projects/demo/never", "/projects/demo/read"] {
        call_json(
            dir.path(),
            "memento_write",
            &format!(
                r#"{{"path":"{path}","title":"Unused note","summary":"A sufficiently long one-line summary.","body":"body","tags":["demo","unused"],"ttl_tier":"sprint"}}"#
            ),
        );
    }
    call_text(
        dir.path(),
        "memento_read",
        r#"{"paths":["/projects/demo/read"]}"#,
    );
    std::thread::sleep(std::time::Duration::from_millis(1_100));
    stop_and_wait(dir.path());

    let output = cli_ok(&[
        "--data-dir",
        dir.path().to_str().unwrap(),
        "unused",
        "--older-than",
        "0",
        "--json",
    ]);
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    let paths: Vec<&str> = report["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|node| node["path"].as_str().unwrap())
        .collect();
    assert!(paths.contains(&"/projects/demo/never"), "{report}");
    assert!(!paths.contains(&"/projects/demo/read"), "{report}");

    let output = cli_ok(&[
        "--data-dir",
        dir.path().to_str().unwrap(),
        "compact",
        "--purge-unread-older-than",
        "0",
        "--dry-run",
    ]);
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(report["unread_purged"].as_u64().unwrap() >= 1, "{report}");
}

#[test]
fn version_matches_the_package() {
    let output = cli_ok(&["--version"]);
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains(env!("CARGO_PKG_VERSION")), "{text}");
}

#[test]
fn stats_agree_live_and_offline() {
    let dir = tempfile::tempdir().unwrap();
    let _guard = DaemonGuard::new(dir.path());
    for path in ["/projects/demo/a", "/projects/demo/b"] {
        call_json(
            dir.path(),
            "memento_write",
            &format!(
                r#"{{"path":"{path}","title":"Stats note","summary":"A sufficiently long one-line summary.","body":"body","tags":["demo","stats"],"ttl_tier":"sprint"}}"#
            ),
        );
    }

    let live = cli_ok(&[
        "--data-dir",
        dir.path().to_str().unwrap(),
        "stats",
        "--json",
    ]);
    let live: Value = serde_json::from_slice(&live.stdout).unwrap();
    assert_eq!(live["running"], true);
    assert_eq!(live["namespace"]["total_nodes"], 2);

    stop_and_wait(dir.path());
    let offline = cli_ok(&[
        "--data-dir",
        dir.path().to_str().unwrap(),
        "stats",
        "--json",
    ]);
    let offline: Value = serde_json::from_slice(&offline.stdout).unwrap();
    assert_eq!(offline["running"], false);
    assert_eq!(offline["namespace"]["total_nodes"], 2);
    assert_eq!(offline["namespace"]["tags"], 2);

    let scoped = cli_ok(&[
        "--data-dir",
        dir.path().to_str().unwrap(),
        "stats",
        "--prefix",
        "/projects/demo",
        "--json",
    ]);
    let scoped: Value = serde_json::from_slice(&scoped.stdout).unwrap();
    assert_eq!(scoped["namespace"]["path_prefix"], "/projects/demo");
    assert_eq!(scoped["namespace"]["total_nodes"], 2);
}

#[test]
fn duplicates_reports_planted_pairs() {
    let dir = tempfile::tempdir().unwrap();
    let _guard = DaemonGuard::new(dir.path());
    let notes = [
        (
            "/projects/demo/a",
            "JWT token validation contract",
            "RS256 bearer token validation rules and key rotation.",
        ),
        (
            "/projects/demo/b",
            "JWT token validation contract",
            "RS256 bearer token validation rules and key rotation.",
        ),
        (
            "/projects/demo/c",
            "JWT token validation behavior",
            "RS256 bearer token validation rules and key rotation.",
        ),
        (
            "/projects/demo/d",
            "Postgres connection pool",
            "Migration and vacuum notes for the database.",
        ),
    ];
    for (path, title, summary) in notes {
        call_json(
            dir.path(),
            "memento_write",
            &format!(
                r#"{{"path":"{path}","title":"{title}","summary":"{summary}","body":"body","tags":["demo","duplicates"],"ttl_tier":"sprint"}}"#
            ),
        );
    }
    stop_and_wait(dir.path());

    let output = cli_ok(&[
        "--data-dir",
        dir.path().to_str().unwrap(),
        "duplicates",
        "--json",
    ]);
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["nodes_checked"], 4);
    let pairs = report["pairs"].as_array().unwrap();
    assert!(pairs.iter().any(|pair| pair["kind"] == "identical"));
    assert!(pairs.iter().any(|pair| pair["kind"] == "similar"));
    assert!(
        pairs
            .iter()
            .all(|pair| pair["a"]["path"] != "/projects/demo/d")
    );
}

#[test]
fn audit_and_doctor_report_scoped_activity() {
    let dir = tempfile::tempdir().unwrap();
    let _guard = DaemonGuard::new(dir.path());

    cli_ok(&[
        "--data-dir",
        dir.path().to_str().unwrap(),
        "--scope",
        "/projects/allowed",
        "call",
        "memento_overview",
        "{}",
    ]);

    let output = cli_ok(&[
        "--data-dir",
        dir.path().to_str().unwrap(),
        "audit",
        "--json",
    ]);
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["summary"]["total"], 1);
    assert_eq!(report["summary"]["by_tool"]["memento_overview"], 1);
    assert_eq!(report["summary"]["by_scope"]["/projects/allowed"], 1);

    stop_and_wait(dir.path());
    let output = cli_ok(&[
        "--data-dir",
        dir.path().to_str().unwrap(),
        "doctor",
        "--json",
    ]);
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["integrity"]["ok"], true);
    assert!(report["integrity"]["issues"].as_array().unwrap().is_empty());
}
