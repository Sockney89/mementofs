//! Optional per-user background service installation.
//!
//! Never a system-wide service and never elevated: a systemd *user* unit on
//! Linux, a LaunchAgent on macOS, and a logon task on Windows.

use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{Value, json};

#[cfg(any(target_os = "macos", test))]
const LAUNCHD_LABEL: &str = "com.mementofs.daemon";
#[cfg(any(windows, test))]
const WINDOWS_TASK: &str = "MementoFS";

/// The executable and data directory baked into the service definition.
#[derive(Debug, Clone)]
pub(crate) struct ServiceSpec {
    pub exe: PathBuf,
    pub data_dir: PathBuf,
}

impl ServiceSpec {
    pub fn current(data_dir: &Path) -> io::Result<Self> {
        Ok(Self {
            exe: std::env::current_exe()?,
            data_dir: data_dir.to_path_buf(),
        })
    }
}

/// systemd user unit.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn systemd_unit(exe: &Path, data_dir: &Path) -> String {
    format!(
        "[Unit]\nDescription=MementoFS memory daemon\nAfter=default.target\n\n\
         [Service]\nType=simple\nExecStart={} daemon --data-dir {}\nRestart=on-failure\nRestartSec=2\n\n\
         [Install]\nWantedBy=default.target\n",
        systemd_quote(exe),
        systemd_quote(data_dir)
    )
}

/// launchd LaunchAgent plist.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn launchd_plist(exe: &Path, data_dir: &Path) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{label}</string>
  <key>ProgramArguments</key>
  <array>
    <string>{exe}</string>
    <string>daemon</string>
    <string>--data-dir</string>
    <string>{data_dir}</string>
  </array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>StandardErrorPath</key><string>{log}</string>
</dict>
</plist>
"#,
        label = LAUNCHD_LABEL,
        exe = xml_escape(&exe.display().to_string()),
        data_dir = xml_escape(&data_dir.display().to_string()),
        log = xml_escape(&data_dir.join("daemon.log").display().to_string())
    )
}

/// `schtasks` arguments that create the per-user logon task.
#[cfg(any(windows, test))]
pub(crate) fn windows_task_create(exe: &Path, data_dir: &Path) -> Vec<String> {
    vec![
        "/Create".to_string(),
        "/TN".to_string(),
        WINDOWS_TASK.to_string(),
        "/SC".to_string(),
        "ONLOGON".to_string(),
        "/RL".to_string(),
        "LIMITED".to_string(),
        "/F".to_string(),
        "/TR".to_string(),
        format!(
            "\"{}\" daemon --data-dir \"{}\"",
            exe.display(),
            data_dir.display()
        ),
    ]
}

#[cfg(any(target_os = "linux", test))]
fn systemd_quote(path: &Path) -> String {
    let text = path.display().to_string();
    if text.chars().any(char::is_whitespace) {
        format!("\"{}\"", text.replace('"', "\\\""))
    } else {
        text
    }
}

#[cfg(any(target_os = "macos", test))]
fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// Human-readable artifact and commands for `service install --dry-run`.
pub(crate) fn dry_run(spec: &ServiceSpec) -> String {
    #[cfg(target_os = "linux")]
    {
        format!(
            "# {}\n{}\n# commands:\nsystemctl --user daemon-reload\nsystemctl --user enable --now mementofs\n",
            systemd_unit_path().display(),
            systemd_unit(&spec.exe, &spec.data_dir)
        )
    }
    #[cfg(target_os = "macos")]
    {
        format!(
            "# {}\n{}\n# commands:\nlaunchctl load -w <plist>\n",
            launchd_plist_path().display(),
            launchd_plist(&spec.exe, &spec.data_dir)
        )
    }
    #[cfg(windows)]
    {
        format!(
            "# command:\nschtasks {}\n",
            windows_task_create(&spec.exe, &spec.data_dir).join(" ")
        )
    }
}

#[cfg(target_os = "linux")]
fn systemd_unit_path() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("systemd/user/mementofs.service")
}

#[cfg(target_os = "macos")]
fn launchd_plist_path() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("Library/LaunchAgents/com.mementofs.daemon.plist")
}

#[cfg(target_os = "linux")]
pub(crate) fn install(spec: &ServiceSpec) -> io::Result<()> {
    let path = systemd_unit_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&path, systemd_unit(&spec.exe, &spec.data_dir))?;
    run("systemctl", &["--user", "daemon-reload"])?;
    run("systemctl", &["--user", "enable", "--now", "mementofs"])
}

#[cfg(target_os = "linux")]
pub(crate) fn uninstall() -> io::Result<()> {
    let _ = run("systemctl", &["--user", "disable", "--now", "mementofs"]);
    let path = systemd_unit_path();
    if path.exists() {
        std::fs::remove_file(path)?;
    }
    run("systemctl", &["--user", "daemon-reload"])
}

#[cfg(target_os = "linux")]
pub(crate) fn status() -> io::Result<Value> {
    let path = systemd_unit_path();
    let active = Command::new("systemctl")
        .args(["--user", "is-active", "mementofs"])
        .output()
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
        .unwrap_or_else(|_| "unknown".to_string());
    Ok(
        json!({ "platform": "linux", "installed": path.exists(), "unit": path.display().to_string(), "state": active }),
    )
}

#[cfg(target_os = "macos")]
pub(crate) fn install(spec: &ServiceSpec) -> io::Result<()> {
    let path = launchd_plist_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&path, launchd_plist(&spec.exe, &spec.data_dir))?;
    run("launchctl", &["load", "-w", &path.display().to_string()])
}

#[cfg(target_os = "macos")]
pub(crate) fn uninstall() -> io::Result<()> {
    let path = launchd_plist_path();
    let _ = run("launchctl", &["unload", "-w", &path.display().to_string()]);
    if path.exists() {
        std::fs::remove_file(path)?;
    }
    Ok(())
}

#[cfg(target_os = "macos")]
pub(crate) fn status() -> io::Result<Value> {
    let path = launchd_plist_path();
    let listed = Command::new("launchctl")
        .arg("list")
        .output()
        .map(|output| String::from_utf8_lossy(&output.stdout).contains(LAUNCHD_LABEL))
        .unwrap_or(false);
    Ok(
        json!({ "platform": "macos", "installed": path.exists(), "plist": path.display().to_string(), "loaded": listed }),
    )
}

#[cfg(windows)]
pub(crate) fn install(spec: &ServiceSpec) -> io::Result<()> {
    let args = windows_task_create(&spec.exe, &spec.data_dir);
    let status = Command::new("schtasks").args(&args).status()?;
    if !status.success() {
        return Err(io::Error::other("schtasks could not create the logon task"));
    }
    Ok(())
}

#[cfg(windows)]
pub(crate) fn uninstall() -> io::Result<()> {
    let status = Command::new("schtasks")
        .args(["/Delete", "/TN", WINDOWS_TASK, "/F"])
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other("schtasks could not delete the logon task"))
    }
}

#[cfg(windows)]
pub(crate) fn status() -> io::Result<Value> {
    let output = Command::new("schtasks")
        .args(["/Query", "/TN", WINDOWS_TASK])
        .output()?;
    Ok(json!({
        "platform": "windows",
        "installed": output.status.success(),
        "task": WINDOWS_TASK,
        "detail": String::from_utf8_lossy(&output.stdout).trim().to_string()
    }))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn run(program: &str, args: &[&str]) -> io::Result<()> {
    let status = Command::new(program).args(args).status()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "`{program} {}` failed with {status}",
            args.join(" ")
        )))
    }
}

/// Whether this platform has an installation backend.
pub(crate) const fn supported() -> bool {
    cfg!(any(target_os = "linux", target_os = "macos", windows))
}

/// Platform name for status output.
pub(crate) const fn platform() -> &'static str {
    if cfg!(target_os = "linux") {
        "linux"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(windows) {
        "windows"
    } else {
        "unsupported"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> (PathBuf, PathBuf) {
        (
            PathBuf::from("/opt/my tools/mementofs"),
            PathBuf::from("/home/user/.local/share/mementofs"),
        )
    }

    #[test]
    fn systemd_unit_quotes_paths_and_restarts() {
        let (exe, data_dir) = spec();
        let unit = systemd_unit(&exe, &data_dir);
        assert!(unit.contains("ExecStart=\"/opt/my tools/mementofs\" daemon --data-dir"));
        assert!(unit.contains("Restart=on-failure"));
        assert!(unit.contains("WantedBy=default.target"));
    }

    #[test]
    fn launchd_plist_is_valid_xml_shape() {
        let (exe, data_dir) = spec();
        let plist = launchd_plist(&exe, &data_dir);
        assert!(plist.contains("<key>Label</key><string>com.mementofs.daemon</string>"));
        assert!(plist.contains("<string>/opt/my tools/mementofs</string>"));
        assert!(plist.contains("<key>RunAtLoad</key><true/>"));
        assert!(plist.contains("<key>KeepAlive</key><true/>"));
    }

    #[test]
    fn xml_escaping_covers_all_special_characters() {
        assert_eq!(
            xml_escape("a&b<c>d\"e'f"),
            "a&amp;b&lt;c&gt;d&quot;e&apos;f"
        );
    }

    #[test]
    fn windows_task_is_per_user_and_logon_scoped() {
        let (exe, data_dir) = spec();
        let args = windows_task_create(&exe, &data_dir);
        let joined = args.join(" ");
        assert!(joined.contains("/SC ONLOGON"));
        assert!(joined.contains("/RL LIMITED"));
        assert!(joined.contains("/TN MementoFS"));
        assert!(joined.contains("\"") && joined.contains("daemon --data-dir"));
    }
}
