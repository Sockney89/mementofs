//! Minimal process-wide logging sink for the daemon.
//!
//! Foreground runs log to stderr; service and auto-spawned runs log to
//! `daemon.log`. Rotation happens when the daemon starts, keeping one previous
//! file (`daemon.log.1`).

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

/// Rotate the log once it exceeds this size.
pub(crate) const MAX_LOG_BYTES: u64 = 5 * 1024 * 1024;

static SINK: OnceLock<Mutex<Sink>> = OnceLock::new();
static AUDIT: OnceLock<Mutex<File>> = OnceLock::new();

enum Sink {
    Stderr,
    File(File),
}

/// Log to stderr (foreground daemon).
pub(crate) fn init_stderr() {
    let _ = SINK.set(Mutex::new(Sink::Stderr));
}

/// Log to a file, rotating an oversized previous log first.
pub(crate) fn init_file(path: &Path) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    rotate_over(path, MAX_LOG_BYTES)?;
    let file = OpenOptions::new().create(true).append(true).open(path)?;
    let _ = SINK.set(Mutex::new(Sink::File(file)));
    Ok(())
}

/// Write one line to the configured sink (stderr if none was configured).
pub(crate) fn log(message: impl AsRef<str>) {
    let sink = SINK.get_or_init(|| Mutex::new(Sink::Stderr));
    let mut guard = sink.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    match &mut *guard {
        Sink::Stderr => eprintln!("{}", message.as_ref()),
        Sink::File(file) => {
            let _ = writeln!(file, "{}", message.as_ref());
            let _ = file.flush();
        }
    }
}

/// Open (and rotate) the JSONL audit log used by the daemon.
pub(crate) fn init_audit(path: &Path) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    rotate_over(path, MAX_LOG_BYTES)?;
    let file = OpenOptions::new().create(true).append(true).open(path)?;
    let _ = AUDIT.set(Mutex::new(file));
    Ok(())
}

/// Append one tool-call audit entry.
///
/// Only path-like fields are recorded -- never bodies, summaries or secrets.
pub(crate) fn audit_tool_call(
    scope: Option<&str>,
    tool: &str,
    paths: &[String],
    outcome: &str,
    client: Option<&str>,
    client_session: Option<&str>,
) {
    let Some(sink) = AUDIT.get() else {
        return;
    };
    let entry = serde_json::json!({
        "ts": crate::unix_now(),
        "scope": scope,
        "tool": tool,
        "paths": paths,
        "outcome": outcome,
        "client": client,
        "client_session": client_session,
    });
    let mut file = sink.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let _ = writeln!(file, "{entry}");
    let _ = file.flush();
}

fn rotate_over(path: &Path, cap: u64) -> std::io::Result<bool> {
    let size = match std::fs::metadata(path) {
        Ok(metadata) => metadata.len(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    if size <= cap {
        return Ok(false);
    }

    let mut rotated = path.as_os_str().to_os_string();
    rotated.push(".1");
    let rotated = PathBuf::from(rotated);
    let _ = std::fs::remove_file(&rotated);
    std::fs::rename(path, &rotated)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotates_only_oversized_logs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("daemon.log");

        assert!(!rotate_over(&path, 10).unwrap(), "missing file is a no-op");

        std::fs::write(&path, b"small").unwrap();
        assert!(!rotate_over(&path, 10).unwrap());
        assert!(path.exists());

        std::fs::write(&path, b"this is definitely too large").unwrap();
        assert!(rotate_over(&path, 10).unwrap());
        assert!(!path.exists());
        assert!(dir.path().join("daemon.log.1").exists());

        // A second rotation replaces the previous backup.
        std::fs::write(&path, b"another oversized log").unwrap();
        assert!(rotate_over(&path, 10).unwrap());
        assert_eq!(
            std::fs::read(dir.path().join("daemon.log.1")).unwrap(),
            b"another oversized log"
        );
    }
}
