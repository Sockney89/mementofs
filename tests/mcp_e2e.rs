//! Milestone 4 acceptance tests: MCP over stdio, daemon sharing, CLI access.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

fn exe() -> &'static str {
    env!("CARGO_BIN_EXE_mementofs")
}

/// Stops any daemon started by a test before the temp dir is removed.
struct DaemonGuard {
    data_dir: PathBuf,
}

impl DaemonGuard {
    fn new(data_dir: &Path) -> Self {
        Self {
            data_dir: data_dir.to_path_buf(),
        }
    }
}

impl Drop for DaemonGuard {
    fn drop(&mut self) {
        let _ = Command::new(exe())
            .arg("--data-dir")
            .arg(&self.data_dir)
            .args(["daemon", "--stop"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

struct McpClient {
    child: Child,
    stdin: ChildStdin,
    lines: Receiver<String>,
    next_id: u64,
}

impl McpClient {
    fn spawn(data_dir: &Path, standalone: bool) -> Self {
        let mut command = Command::new(exe());
        command.arg("--data-dir").arg(data_dir).arg("mcp");
        if standalone {
            command.arg("--standalone");
        }
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());

        let mut child = command.spawn().expect("spawn mementofs mcp");
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        let (sender, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                match line {
                    Ok(line) => {
                        if sender.send(line).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            child,
            stdin,
            lines,
            next_id: 1,
        }
    }

    fn send(&mut self, message: Value) {
        writeln!(self.stdin, "{message}").expect("write to mcp stdin");
        self.stdin.flush().expect("flush mcp stdin");
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        self.wait_for(id)
    }

    fn notify(&mut self, method: &str) {
        self.send(json!({ "jsonrpc": "2.0", "method": method }));
    }

    fn initialize(&mut self) {
        let reply = self.request(
            "initialize",
            json!({
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "e2e", "version": "0" }
            }),
        );
        assert_eq!(reply["result"]["protocolVersion"], "2025-11-25");
        self.notify("notifications/initialized");
    }

    fn call(&mut self, tool: &str, arguments: Value) -> Value {
        self.request(
            "tools/call",
            json!({ "name": tool, "arguments": arguments }),
        )
    }

    fn text(response: &Value) -> String {
        response["result"]["content"][0]["text"]
            .as_str()
            .expect("text tool result")
            .to_string()
    }

    fn wait_for(&mut self, id: u64) -> Value {
        loop {
            let line = self
                .lines
                .recv_timeout(Duration::from_secs(15))
                .expect("timed out waiting for an MCP reply");
            let value: Value = serde_json::from_str(&line).expect("valid JSON reply");
            if value.get("id").and_then(Value::as_u64) == Some(id) {
                return value;
            }
        }
    }
}

impl Drop for McpClient {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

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

    let write = Command::new(exe())
        .arg("--data-dir")
        .arg(dir.path())
        .args([
            "call",
            "memento_write",
            r#"{"path":"/projects/demo/cli","title":"CLI note","summary":"A sufficiently long one-line summary.","body":"body","tags":["demo","cli"],"ttl_tier":"sprint"}"#,
        ])
        .output()
        .unwrap();
    assert!(
        write.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&write.stderr)
    );
    let receipt: Value = serde_json::from_slice(&write.stdout).unwrap();
    assert_eq!(receipt["path"], "/projects/demo/cli");

    let search = Command::new(exe())
        .arg("--data-dir")
        .arg(dir.path())
        .args(["call", "memento_search", r#"{"query":"cli"}"#])
        .output()
        .unwrap();
    assert!(search.status.success());
    let hits: Value = serde_json::from_slice(&search.stdout).unwrap();
    assert_eq!(hits[0]["path"], "/projects/demo/cli");

    let status = Command::new(exe())
        .arg("--data-dir")
        .arg(dir.path())
        .args(["status", "--json"])
        .output()
        .unwrap();
    assert!(status.status.success());
    let status: Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(status["running"], true);
    assert_eq!(status["stats"]["nodes"], 1);

    let stop = Command::new(exe())
        .arg("--data-dir")
        .arg(dir.path())
        .args(["daemon", "--stop"])
        .output()
        .unwrap();
    assert!(stop.status.success());
}
