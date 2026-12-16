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
