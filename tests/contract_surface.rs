//! Frozen external contracts: MCP tool schemas, error-code catalog and the
//! JSON shapes scripts and agents consume.
//!
//! Regenerate the tool fixture deliberately with:
//! `MEMENTOFS_WRITE_FIXTURES=1 cargo test --test contract_surface`.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;

fn exe() -> &'static str {
    env!("CARGO_BIN_EXE_mementofs")
}

fn cli(data_dir: &Path, args: &[&str]) -> Output {
    Command::new(exe())
        .arg("--data-dir")
        .arg(data_dir)
        .args(args)
        .output()
        .expect("run mementofs")
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("read src") {
        let path = entry.expect("entry").path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().and_then(|extension| extension.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

#[test]
fn every_error_code_is_documented() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    rust_files(&root.join("src"), &mut files);
    let errors_doc = std::fs::read_to_string(root.join("docs/errors.md")).unwrap();

    let mut codes = BTreeSet::new();
    for file in files {
        let source = std::fs::read_to_string(&file).unwrap();
        let mut rest = source.as_str();
        while let Some(start) = rest.find("\"ERR_") {
            let after = &rest[start + 1..];
            let Some(end) = after.find('"') else {
                break;
            };
            codes.insert(after[..end].to_string());
            rest = &after[end + 1..];
        }
    }

    assert!(codes.len() >= 10, "expected to find the error catalog");
    for code in codes {
        assert!(
            errors_doc.contains(&code),
            "{code} is missing from docs/errors.md"
        );
    }
}

#[test]
fn mcp_tool_schemas_are_frozen() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let actual = serde_json::to_string_pretty(&mementofs::mcp::tool_definitions()).unwrap();
    let path = root.join("tests/fixtures/mcp-tools.json");

    if std::env::var("MEMENTOFS_WRITE_FIXTURES").ok().as_deref() == Some("1") {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, format!("{actual}\n")).unwrap();
        return;
    }

    let expected = std::fs::read_to_string(&path)
        .expect("missing tests/fixtures/mcp-tools.json (regenerate deliberately)");
    // Compare values, not formatting: line endings differ between checkouts.
    let actual: Value = serde_json::from_str(&actual).expect("tool definitions are valid JSON");
    let expected: Value = serde_json::from_str(&expected).expect("fixture is valid JSON");
    assert_eq!(
        actual, expected,
        "MCP tool schemas changed; update the fixture deliberately if this is intended"
    );
}

#[test]
fn cli_json_shapes_are_stable() {
    let dir = tempfile::tempdir().unwrap();

    let status = cli(dir.path(), &["status", "--json"]);
    assert!(status.status.success());
    let status: Value = serde_json::from_slice(&status.stdout).unwrap();
    for key in [
        "running",
        "data_dir",
        "endpoint",
        "uptime_secs",
        "snapshot_bytes",
        "data_dir_bytes",
        "log_path",
        "discovery",
        "discovery_stale",
        "stats",
    ] {
        assert!(status.get(key).is_some(), "status missing {key}");
    }

    let doctor = cli(dir.path(), &["doctor", "--json"]);
    assert!(doctor.status.success());
    let doctor: Value = serde_json::from_slice(&doctor.stdout).unwrap();
    for key in ["data_dir", "snapshot", "wal", "backups", "integrity"] {
        assert!(doctor.get(key).is_some(), "doctor missing {key}");
    }

    let stats = cli(dir.path(), &["stats", "--json"]);
    assert!(stats.status.success());
    let stats: Value = serde_json::from_slice(&stats.stdout).unwrap();
    for key in ["running", "namespace", "snapshot_bytes", "data_dir_bytes"] {
        assert!(stats.get(key).is_some(), "stats missing {key}");
    }
    for key in [
        "total_nodes",
        "active_nodes",
        "expired_nodes",
        "superseded_nodes",
        "tags",
        "edges",
        "pending_links",
    ] {
        assert!(
            stats["namespace"].get(key).is_some(),
            "namespace missing {key}"
        );
    }
}
