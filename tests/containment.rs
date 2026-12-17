//! Containment tests: session scopes enforced by the daemon, audit trail.

mod common;

use std::path::Path;
use std::process::{Command, Output};

use serde_json::{Value, json};

use common::*;

fn cli(data_dir: &Path, scope: Option<&str>, args: &[&str]) -> Output {
    let mut command = Command::new(exe());
    command.arg("--data-dir").arg(data_dir);
    if let Some(scope) = scope {
        command.arg("--scope").arg(scope);
    }
    command.args(args).output().expect("run mementofs")
}

fn call_scoped(data_dir: &Path, scope: &str, tool: &str, arguments: Value) -> Output {
    let arguments = arguments.to_string();
    cli(data_dir, Some(scope), &["call", tool, &arguments])
}

fn write_note(data_dir: &Path, path: &str) {
    let arguments = json!({
        "path": path,
        "title": "Shared note",
        "summary": "A sufficiently long one-line summary.",
        "body": "Shared body.",
        "tags": ["demo", "containment"],
        "ttl_tier": "sprint"
    })
    .to_string();
    let output = cli(data_dir, None, &["call", "memento_write", &arguments]);
    assert!(
        output.status.success(),
        "write failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn scope_contains_a_cli_session() {
    let dir = tempfile::tempdir().unwrap();
    let _guard = DaemonGuard::new(dir.path());
    write_note(dir.path(), "/projects/allowed/a");
    write_note(dir.path(), "/projects/other/b");

    // Search defaults to the scope.
    let output = call_scoped(
        dir.path(),
        "/projects/allowed",
        "memento_search",
        json!({ "query": "shared" }),
    );
    assert!(output.status.success());
    let hits: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(hits.as_array().unwrap().len(), 1);
    assert_eq!(hits[0]["path"], "/projects/allowed/a");

    // Writes outside the scope are rejected.
    let denied = call_scoped(
        dir.path(),
        "/projects/allowed",
        "memento_write",
        json!({
            "path": "/projects/other/c",
            "title": "Denied note",
            "summary": "A sufficiently long one-line summary.",
            "body": "body",
            "tags": ["demo", "containment"],
            "ttl_tier": "sprint"
        }),
    );
    assert!(!denied.status.success());
    let stdout = String::from_utf8_lossy(&denied.stdout);
    assert!(stdout.contains("ERR_OUT_OF_SCOPE"), "{stdout}");

    // Reads outside the scope are rejected.
    let denied = call_scoped(
        dir.path(),
        "/projects/allowed",
        "memento_read",
        json!({ "paths": ["/projects/other/b"] }),
    );
    assert!(!denied.status.success());
    assert!(String::from_utf8_lossy(&denied.stdout).contains("ERR_OUT_OF_SCOPE"));

    // The audit log records scoped tool calls with paths, never bodies.
    let audit = std::fs::read_to_string(dir.path().join("audit.log")).unwrap();
    assert!(audit.contains(r#""scope":"/projects/allowed""#), "{audit}");
    assert!(audit.contains(r#""tool":"memento_search""#), "{audit}");
    assert!(audit.contains("/projects/other/b"), "{audit}");
    assert!(!audit.contains("Shared body."), "{audit}");
}

#[test]
fn scope_hides_cross_namespace_scent() {
    let dir = tempfile::tempdir().unwrap();
    let _guard = DaemonGuard::new(dir.path());
    write_note(dir.path(), "/projects/allowed/a");
    write_note(dir.path(), "/projects/other/b");

    let link = json!({
        "source_path": "/projects/allowed/a",
        "target_path": "/projects/other/b",
        "relation": "calls"
    })
    .to_string();
    let output = cli(dir.path(), None, &["call", "memento_link", &link]);
    assert!(output.status.success());

    let read = json!({ "paths": ["/projects/allowed/a"] }).to_string();
    let scoped = call_scoped(
        dir.path(),
        "/projects/allowed",
        "memento_read",
        json!({ "paths": ["/projects/allowed/a"] }),
    );
    assert!(scoped.status.success());
    let scoped_text = String::from_utf8_lossy(&scoped.stdout);
    assert!(!scoped_text.contains("/projects/other/b"), "{scoped_text}");

    let unscoped = cli(dir.path(), None, &["call", "memento_read", &read]);
    assert!(unscoped.status.success());
    assert!(
        String::from_utf8_lossy(&unscoped.stdout).contains("/projects/other/b"),
        "unscoped reads still see the link"
    );
}
