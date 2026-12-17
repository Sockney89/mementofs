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
fn version_matches_the_package() {
    let output = cli_ok(&["--version"]);
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains(env!("CARGO_PKG_VERSION")), "{text}");
}
