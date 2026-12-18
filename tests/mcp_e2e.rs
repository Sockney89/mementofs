//! Milestone 4 acceptance tests: MCP over stdio, daemon sharing, CLI access.

mod common;

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use common::*;

#[test]
fn standalone_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let _guard = DaemonGuard::new(dir.path());
    let mut client = McpClient::spawn(dir.path(), true);
    client.initialize();

    let written = client.call(
        "memento_write",
        json!({
            "path": "/projects/demo/auth/jwt",
            "title": "JWT contract",
            "summary": "RS256 token contract between service A and service B.",
            "body": "Validated against [[/projects/demo/auth/jwks]].",
            "tags": ["demo", "auth"],
            "ttl_tier": "architectural"
        }),
    );
    assert!(written["result"]["isError"].is_null(), "{written}");

    let found = client.call("memento_search", json!({ "query": "jwt contract" }));
    let hits: Value = serde_json::from_str(&McpClient::text(&found)).unwrap();
    assert_eq!(hits[0]["path"], "/projects/demo/auth/jwt");

    let read = client.call(
        "memento_read",
        json!({ "paths": ["/projects/demo/auth/jwt"] }),
    );
    assert!(McpClient::text(&read).contains("Title: JWT contract"));
}

#[test]
fn two_clients_share_one_daemon() {
    let dir = tempfile::tempdir().unwrap();
    let _guard = DaemonGuard::new(dir.path());

    let mut a = McpClient::spawn(dir.path(), false);
    a.initialize();
    let mut b = McpClient::spawn(dir.path(), false);
    b.initialize();

    let written = a.call(
        "memento_write",
        json!({
            "path": "/projects/service-b/auth/verifier",
            "title": "JWT verifier",
            "summary": "Validates bearer tokens against the shared JWKS contract.",
            "body": "Uses [[/projects/service-a/auth/jwks]] for RS256 keys.",
            "tags": ["service-b", "auth"],
            "ttl_tier": "architectural"
        }),
    );
    assert!(written["result"]["isError"].is_null(), "{written}");

    // B sees A's memory through the shared daemon.
    let found = b.call("memento_search", json!({ "query": "jwt verifier" }));
    let hits: Value = serde_json::from_str(&McpClient::text(&found)).unwrap();
    assert_eq!(hits[0]["path"], "/projects/service-b/auth/verifier");

    // B creates the forward-link target; A's read hydrates the edge.
    b.call(
        "memento_write",
        json!({
            "path": "/projects/service-a/auth/jwks",
            "title": "JWKS contract",
            "summary": "RS256 public key rotation schedule and claim contract.",
            "body": "Rotates every 12 hours.",
            "tags": ["service-a", "auth"],
            "ttl_tier": "permanent"
        }),
    );
    let read = a.call(
        "memento_read",
        json!({ "paths": ["/projects/service-b/auth/verifier"] }),
    );
    let text = McpClient::text(&read);
    assert!(
        text.contains("- OUT [relates_to] -> `/projects/service-a/auth/jwks`"),
        "{text}"
    );

    // Overview is shared too.
    let overview = b.call("memento_overview", json!({}));
    let view: Value = serde_json::from_str(&McpClient::text(&overview)).unwrap();
    assert_eq!(view["total_nodes"], 2);
}

#[test]
fn a_second_daemon_cannot_own_the_same_data_dir() {
    let dir = tempfile::tempdir().unwrap();
    let _guard = DaemonGuard::new(dir.path());

    let mut client = McpClient::spawn(dir.path(), false);
    client.initialize();

    let mut second = Command::new(exe())
        .arg("--data-dir")
        .arg(dir.path())
        .arg("daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(status) = second.try_wait().unwrap() {
            assert!(!status.success(), "the second daemon must not start");
            break;
        }
        if Instant::now() > deadline {
            let _ = second.kill();
            panic!("second daemon did not exit while the first held the lock");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn cli_call_and_status_work_without_mcp_registration() {
    let dir = tempfile::tempdir().unwrap();
    let _guard = DaemonGuard::new(dir.path());

    let receipt = call_json(
        dir.path(),
        "memento_write",
        r#"{"path":"/projects/demo/cli","title":"CLI note","summary":"A sufficiently long one-line summary.","body":"body","tags":["demo","cli"],"ttl_tier":"sprint"}"#,
    );
    assert_eq!(receipt["path"], "/projects/demo/cli");

    let hits = call_json(dir.path(), "memento_search", r#"{"query":"cli"}"#);
    assert_eq!(hits[0]["path"], "/projects/demo/cli");

    let status = status(dir.path());
    assert_eq!(status["running"], true);
    assert_eq!(status["stats"]["nodes"], 1);

    stop_daemon(dir.path());
}

#[test]
fn link_forget_overview_and_multi_read_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let _guard = DaemonGuard::new(dir.path());
    let mut client = McpClient::spawn(dir.path(), true);
    client.initialize();

    for (path, title, token) in [
        ("/projects/demo/auth/jwt", "JWT contract", "rs256"),
        ("/projects/demo/db/postgres", "Postgres pool", "zebra"),
    ] {
        let response = client.call(
            "memento_write",
            json!({
                "path": path,
                "title": title,
                "summary": "A sufficiently long one-line summary.",
                "body": format!("Body mentioning {token}."),
                "tags": ["demo", "misc"],
                "ttl_tier": "sprint"
            }),
        );
        assert!(response["result"]["isError"].is_null(), "{response}");
    }

    // Overview with a prefix.
    let overview = client.call(
        "memento_overview",
        json!({ "path_prefix": "/projects/demo/auth" }),
    );
    let view: Value = serde_json::from_str(&McpClient::text(&overview)).unwrap();
    assert_eq!(view["total_nodes"], 1);
    assert_eq!(view["directories"][0]["path"], "/projects/demo/auth/jwt");

    // Multi-path read.
    let read = client.call(
        "memento_read",
        json!({ "paths": ["/projects/demo/auth/jwt", "/projects/demo/db/postgres"] }),
    );
    let text = McpClient::text(&read);
    assert!(text.contains("Title: JWT contract"));
    assert!(text.contains("Title: Postgres pool"));

    // Link, observe inbound scent, unlink.
    let linked = client.call(
        "memento_link",
        json!({
            "source_path": "/projects/demo/auth/jwt",
            "target_path": "/projects/demo/db/postgres",
            "relation": "calls"
        }),
    );
    assert_eq!(linked["result"]["content"][0]["text"], "{\"changed\":true}");
    let read = client.call(
        "memento_read",
        json!({ "paths": ["/projects/demo/db/postgres"] }),
    );
    assert!(McpClient::text(&read).contains("- IN  [calls] <- `/projects/demo/auth/jwt`"));

    client.call(
        "memento_link",
        json!({
            "source_path": "/projects/demo/auth/jwt",
            "target_path": "/projects/demo/db/postgres",
            "relation": "calls",
            "remove": true
        }),
    );
    let read = client.call(
        "memento_read",
        json!({ "paths": ["/projects/demo/db/postgres"] }),
    );
    assert!(!McpClient::text(&read).contains("IN  [calls]"));

    // Forget and verify it disappears from search and read.
    let forgotten = client.call(
        "memento_forget",
        json!({ "path": "/projects/demo/db/postgres" }),
    );
    assert!(forgotten["result"]["isError"].is_null(), "{forgotten}");
    let found = client.call("memento_search", json!({ "query": "zebra" }));
    let hits: Value = serde_json::from_str(&McpClient::text(&found)).unwrap();
    assert!(hits.as_array().unwrap().is_empty());
    let read = client.call(
        "memento_read",
        json!({ "paths": ["/projects/demo/db/postgres"] }),
    );
    assert!(McpClient::text(&read).contains("Path not found"));
}

#[test]
fn supersede_through_mcp_hides_old_and_honors_include_superseded() {
    let dir = tempfile::tempdir().unwrap();
    let _guard = DaemonGuard::new(dir.path());
    let mut client = McpClient::spawn(dir.path(), true);
    client.initialize();

    for (path, title) in [
        ("/projects/demo/design/old", "Old design"),
        ("/projects/demo/design/new", "New design"),
    ] {
        let mut arguments = json!({
            "path": path,
            "title": title,
            "summary": "A sufficiently long one-line summary.",
            "body": "Shared token zebra.",
            "tags": ["demo", "design"],
            "ttl_tier": "architectural"
        });
        if title == "New design" {
            arguments["supersedes_path"] = json!("/projects/demo/design/old");
        }
        client.call("memento_write", arguments);
    }

    let found = client.call("memento_search", json!({ "query": "zebra" }));
    let hits: Value = serde_json::from_str(&McpClient::text(&found)).unwrap();
    assert_eq!(hits.as_array().unwrap().len(), 1);
    assert_eq!(hits[0]["path"], "/projects/demo/design/new");

    let found = client.call(
        "memento_search",
        json!({ "query": "zebra", "include_superseded": true }),
    );
    let hits: Value = serde_json::from_str(&McpClient::text(&found)).unwrap();
    assert_eq!(hits.as_array().unwrap().len(), 2);

    let read = client.call(
        "memento_read",
        json!({ "paths": ["/projects/demo/design/old"] }),
    );
    assert!(McpClient::text(&read).contains("**SUPERSEDED** by `/projects/demo/design/new`"));
}

fn policy_note(path: &str) -> Value {
    json!({
        "path": path,
        "title": "Policy note",
        "summary": "A sufficiently long one-line summary.",
        "body": "body",
        "tags": ["policy", "demo"],
        "ttl_tier": "sprint"
    })
}

#[test]
fn read_only_and_write_budget_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let _guard = DaemonGuard::new(dir.path());

    let mut read_only = McpClient::spawn_with(dir.path(), false, &["--read-only"]);
    read_only.initialize();
    let denied = read_only.call("memento_write", policy_note("/projects/policy/a"));
    assert_eq!(denied["result"]["isError"], true);
    assert!(McpClient::text(&denied).contains("ERR_READ_ONLY"));
    let overview = read_only.call("memento_overview", json!({}));
    assert!(overview["result"]["isError"].is_null(), "{overview}");

    let mut budgeted = McpClient::spawn_with(dir.path(), false, &["--max-writes", "1"]);
    budgeted.initialize();
    let first = budgeted.call("memento_write", policy_note("/projects/policy/b"));
    assert!(first["result"]["isError"].is_null(), "{first}");
    let second = budgeted.call("memento_write", policy_note("/projects/policy/c"));
    assert_eq!(second["result"]["isError"], true);
    assert!(McpClient::text(&second).contains("ERR_WRITE_BUDGET_EXHAUSTED"));
    let reads = budgeted.call("memento_overview", json!({}));
    assert!(reads["result"]["isError"].is_null(), "{reads}");
}

fn modern_meta() -> Value {
    json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientInfo": { "name": "e2e", "version": "0" },
        "io.modelcontextprotocol/clientCapabilities": {}
    })
}

#[test]
fn modern_stateless_session_without_initialize() {
    let dir = tempfile::tempdir().unwrap();
    let _guard = DaemonGuard::new(dir.path());
    let mut client = McpClient::spawn(dir.path(), false);

    // No initialize handshake: the 2026-07-28 era is stateless.
    let discover = client.request("server/discover", json!({ "_meta": modern_meta() }));
    assert_eq!(discover["result"]["resultType"], "complete");
    assert_eq!(discover["result"]["supportedVersions"][0], "2026-07-28");

    let list = client.request("tools/list", json!({ "_meta": modern_meta() }));
    assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 6);
    assert_eq!(list["result"]["cacheScope"], "private");

    let write = client.request(
        "tools/call",
        json!({
            "name": "memento_write",
            "arguments": {
                "path": "/projects/modern/demo/a",
                "title": "Modern note",
                "summary": "A sufficiently long one-line summary.",
                "body": "body",
                "tags": ["modern", "demo"],
                "ttl_tier": "sprint"
            },
            "_meta": modern_meta()
        }),
    );
    assert_eq!(write["result"]["resultType"], "complete");
    assert!(write["result"]["isError"].is_null());
}

#[test]
#[ignore = "latency harness; run with: cargo test --release --test mcp_e2e ipc_latency -- --ignored --nocapture"]
fn ipc_latency() {
    let dir = tempfile::tempdir().unwrap();
    let _guard = DaemonGuard::new(dir.path());

    let mut client = McpClient::spawn(dir.path(), false);
    client.initialize();
    for _ in 0..10 {
        client.call("memento_overview", json!({}));
    }
    let mut samples = Vec::new();
    for _ in 0..200 {
        let start = Instant::now();
        client.call("memento_overview", json!({}));
        samples.push(start.elapsed());
    }
    report("1 client", &mut samples);

    let (sender, receiver) = std::sync::mpsc::channel();
    for _ in 0..4 {
        let data_dir = dir.path().to_path_buf();
        let sender = sender.clone();
        std::thread::spawn(move || {
            let mut client = McpClient::spawn(&data_dir, false);
            client.initialize();
            let mut samples = Vec::new();
            for _ in 0..100 {
                let start = Instant::now();
                client.call("memento_overview", json!({}));
                samples.push(start.elapsed());
            }
            sender.send(samples).unwrap();
        });
    }
    drop(sender);
    let mut samples: Vec<Duration> = receiver.iter().flatten().collect();
    report("4 clients", &mut samples);
}

fn report(label: &str, samples: &mut [Duration]) {
    samples.sort();
    let median = samples[samples.len() / 2];
    let p95 = samples[samples.len() * 95 / 100];
    let max = *samples.last().unwrap();
    println!(
        "{label}: n={} median={median:?} p95={p95:?} max={max:?}",
        samples.len()
    );
}
