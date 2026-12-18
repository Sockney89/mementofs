//! Shared helpers for the integration test crates.

#![allow(dead_code)]

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

pub fn exe() -> &'static str {
    env!("CARGO_BIN_EXE_mementofs")
}

/// Stops any daemon started by a test before the temp dir is removed.
pub struct DaemonGuard {
    data_dir: PathBuf,
}

impl DaemonGuard {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            data_dir: data_dir.to_path_buf(),
        }
    }
}

impl Drop for DaemonGuard {
    fn drop(&mut self) {
        stop_daemon(&self.data_dir);
    }
}

/// A daemon spawned directly by the test so it can be killed hard.
pub struct DaemonChild {
    child: Option<Child>,
    data_dir: PathBuf,
}

impl DaemonChild {
    /// Spawn a daemon and wait until it accepts connections.
    pub fn spawn(data_dir: &Path) -> Self {
        let child = Command::new(exe())
            .arg("--data-dir")
            .arg(data_dir)
            .arg("daemon")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn mementofs daemon");
        let daemon = Self {
            child: Some(child),
            data_dir: data_dir.to_path_buf(),
        };
        wait_until_running(&daemon.data_dir);
        daemon
    }

    /// Simulate a crash: SIGKILL / TerminateProcess, no snapshot.
    pub fn hard_kill(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    /// Ask the daemon to snapshot and exit, then reap it.
    pub fn stop_gracefully(&mut self) {
        stop_daemon(&self.data_dir);
        let deadline = Instant::now() + Duration::from_secs(15);
        if let Some(child) = &mut self.child {
            loop {
                match child.try_wait().expect("poll daemon") {
                    Some(_) => break,
                    None if Instant::now() > deadline => {
                        let _ = child.kill();
                        let _ = child.wait();
                        break;
                    }
                    None => std::thread::sleep(Duration::from_millis(25)),
                }
            }
        }
        self.child = None;
    }
}

impl Drop for DaemonChild {
    fn drop(&mut self) {
        self.hard_kill();
    }
}

pub fn stop_daemon(data_dir: &Path) {
    let _ = Command::new(exe())
        .arg("--data-dir")
        .arg(data_dir)
        .args(["daemon", "--stop"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

pub fn status(data_dir: &Path) -> Value {
    let output = Command::new(exe())
        .arg("--data-dir")
        .arg(data_dir)
        .args(["status", "--json"])
        .output()
        .expect("run mementofs status");
    assert!(
        output.status.success(),
        "status failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("status JSON")
}

pub fn wait_until_running(data_dir: &Path) {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if status(data_dir)["running"] == true {
            return;
        }
        assert!(Instant::now() < deadline, "daemon did not start in time");
        std::thread::sleep(Duration::from_millis(50));
    }
}

pub fn wait_until_stopped(data_dir: &Path) {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if status(data_dir)["running"] == false {
            // The IPC endpoint closes before the daemon releases its lock.
            if let Ok(lock) = mementofs::daemon::DataDirLock::acquire(data_dir) {
                drop(lock);
                return;
            }
        }
        assert!(Instant::now() < deadline, "daemon did not stop in time");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Run one CLI tool call and return its text output.
pub fn call_text(data_dir: &Path, tool: &str, arguments: &str) -> String {
    let output = Command::new(exe())
        .arg("--data-dir")
        .arg(data_dir)
        .args(["call", tool, arguments])
        .output()
        .expect("run mementofs call");
    assert!(
        output.status.success(),
        "call {tool} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("utf-8 tool output")
}

/// Run one CLI tool call that returns JSON.
pub fn call_json(data_dir: &Path, tool: &str, arguments: &str) -> Value {
    let text = call_text(data_dir, tool, arguments);
    serde_json::from_str(&text).unwrap_or_else(|_| panic!("expected JSON from {tool}, got: {text}"))
}

/// An MCP client speaking JSON-RPC over a `mementofs mcp` child process.
pub struct McpClient {
    child: Child,
    stdin: ChildStdin,
    lines: Receiver<String>,
    next_id: u64,
}

impl McpClient {
    pub fn spawn(data_dir: &Path, standalone: bool) -> Self {
        Self::spawn_with(data_dir, standalone, &[])
    }

    pub fn spawn_with(data_dir: &Path, standalone: bool, extra: &[&str]) -> Self {
        let mut command = Command::new(exe());
        command.arg("--data-dir").arg(data_dir).arg("mcp");
        if standalone {
            command.arg("--standalone");
        }
        command.args(extra);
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

    pub fn send(&mut self, message: Value) {
        writeln!(self.stdin, "{message}").expect("write to mcp stdin");
        self.stdin.flush().expect("flush mcp stdin");
    }

    pub fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        self.wait_for(id)
    }

    pub fn notify(&mut self, method: &str) {
        self.send(json!({ "jsonrpc": "2.0", "method": method }));
    }

    pub fn initialize(&mut self) {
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

    pub fn call(&mut self, tool: &str, arguments: Value) -> Value {
        self.request(
            "tools/call",
            json!({ "name": tool, "arguments": arguments }),
        )
    }

    pub fn text(response: &Value) -> String {
        response["result"]["content"][0]["text"]
            .as_str()
            .expect("text tool result")
            .to_string()
    }

    pub fn wait_for(&mut self, id: u64) -> Value {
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
