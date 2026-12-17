//! Optional per-user background service installation.
//!
//! Never a system-wide service and never elevated: a systemd *user* unit on
//! Linux, a LaunchAgent on macOS, and a hidden logon task on Windows.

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
    let log = data_dir.join("daemon.log");
    format!(
        "[Unit]\nDescription=MementoFS memory daemon\nAfter=default.target\n\n\
         [Service]\nType=simple\nExecStart={} daemon --data-dir {} --log-file {}\n\
         Restart=on-failure\nRestartSec=2\nTimeoutStopSec=20\nKillSignal=SIGTERM\n\n\
         [Install]\nWantedBy=default.target\n",
        systemd_quote(exe),
        systemd_quote(data_dir),
        systemd_quote(&log)
    )
}

/// launchd LaunchAgent plist.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn launchd_plist(exe: &Path, data_dir: &Path) -> String {
    let log = data_dir.join("daemon.log");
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
    <string>--log-file</string>
    <string>{log}</string>
  </array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>ProcessType</key><string>Background</string>
  <key>ThrottleInterval</key><integer>10</integer>
  <key>StandardOutPath</key><string>{log}</string>
  <key>StandardErrorPath</key><string>{log}</string>
</dict>
</plist>
"#,
        label = LAUNCHD_LABEL,
        exe = xml_escape(&exe.display().to_string()),
        data_dir = xml_escape(&data_dir.display().to_string()),
        log = xml_escape(&log.display().to_string())
    )
}

/// Task Scheduler XML: hidden, restart-on-failure, no execution time limit.
#[cfg(any(windows, test))]
pub(crate) fn windows_task_xml(exe: &Path, data_dir: &Path) -> String {
    let user = xml_escape(&current_user());
    let log = xml_escape(&data_dir.join("daemon.log").display().to_string());
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo><Description>MementoFS memory daemon</Description></RegistrationInfo>
  <Triggers><LogonTrigger><Enabled>true</Enabled><UserId>{user}</UserId></LogonTrigger></Triggers>
  <Principals><Principal id="Author"><UserId>{user}</UserId><LogonType>InteractiveToken</LogonType><RunLevel>LeastPrivilege</RunLevel></Principal></Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <StartWhenAvailable>true</StartWhenAvailable>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Enabled>true</Enabled>
    <Hidden>true</Hidden>
    <RestartOnFailure><Interval>PT1M</Interval><Count>3</Count></RestartOnFailure>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>{exe}</Command>
      <Arguments>daemon --data-dir "{data_dir}" --log-file "{log}"</Arguments>
    </Exec>
  </Actions>
</Task>
"#,
        user = user,
        exe = xml_escape(&exe.display().to_string()),
        data_dir = xml_escape(&data_dir.display().to_string()),
        log = log
    )
}

/// `schtasks` arguments that register the XML definition.
#[cfg(any(windows, test))]
pub(crate) fn windows_task_create(xml_path: &Path) -> Vec<String> {
    vec![
        "/Create".to_string(),
        "/TN".to_string(),
        WINDOWS_TASK.to_string(),
        "/XML".to_string(),
        xml_path.display().to_string(),
        "/F".to_string(),
    ]
}

#[cfg(any(windows, test))]
fn current_user() -> String {
    let user = std::env::var("USERNAME").unwrap_or_else(|_| "current-user".to_string());
    match std::env::var("USERDOMAIN") {
        Ok(domain) if !domain.is_empty() => format!("{domain}\\{user}"),
        _ => user,
    }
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

#[cfg(any(target_os = "macos", windows, test))]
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
            "# schtasks {}\n\n{}",
            windows_task_create(&spec.data_dir.join("mementofs-task.xml")).join(" "),
            windows_task_xml(&spec.exe, &spec.data_dir)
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
    let path = systemd_unit_path();
    if !path.exists() {
        return Ok(());
    }
    let _ = run("systemctl", &["--user", "disable", "--now", "mementofs"]);
    std::fs::remove_file(path)?;
    run("systemctl", &["--user", "daemon-reload"])
}

#[cfg(target_os = "linux")]
pub(crate) fn restart() -> io::Result<()> {
    run("systemctl", &["--user", "restart", "mementofs"])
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
    if !path.exists() {
        return Ok(());
    }
    let _ = run("launchctl", &["unload", "-w", &path.display().to_string()]);
    std::fs::remove_file(path)
}

#[cfg(target_os = "macos")]
pub(crate) fn restart() -> io::Result<()> {
    let uid = Command::new("id")
        .arg("-u")
        .output()
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
        .unwrap_or_else(|_| "501".to_string());
    run(
        "launchctl",
        &["kickstart", "-k", &format!("gui/{uid}/{LAUNCHD_LABEL}")],
    )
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
    let xml_path = spec.data_dir.join("mementofs-task.xml");
    std::fs::create_dir_all(&spec.data_dir)?;
    std::fs::write(&xml_path, windows_task_xml(&spec.exe, &spec.data_dir))?;
    let status = Command::new("schtasks")
        .args(windows_task_create(&xml_path))
        .status()?;
    if !status.success() {
        return Err(io::Error::other(
            "schtasks could not register the logon task (see the XML at mementofs-task.xml)",
        ));
    }
    Ok(())
}

#[cfg(windows)]
pub(crate) fn uninstall() -> io::Result<()> {
    let output = Command::new("schtasks")
        .args(["/Delete", "/TN", WINDOWS_TASK, "/F"])
        .output()?;
    if output.status.success() {
        return Ok(());
    }
    let message = String::from_utf8_lossy(&output.stderr);
    if message.contains("cannot find") || message.contains("does not exist") {
        return Ok(());
    }
    Err(io::Error::other(format!(
        "schtasks could not delete the logon task: {message}"
    )))
}

#[cfg(windows)]
pub(crate) fn restart() -> io::Result<()> {
    let _ = Command::new("schtasks")
        .args(["/End", "/TN", WINDOWS_TASK])
        .status();
    run("schtasks", &["/Run", "/TN", WINDOWS_TASK])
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

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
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
        assert!(unit.contains("--log-file"));
        assert!(unit.contains("Restart=on-failure"));
        assert!(unit.contains("TimeoutStopSec=20"));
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
        assert!(plist.contains("<key>ThrottleInterval</key><integer>10</integer>"));
    }

    #[test]
    fn xml_escaping_covers_all_special_characters() {
        assert_eq!(
            xml_escape("a&b<c>d\"e'f"),
            "a&amp;b&lt;c&gt;d&quot;e&apos;f"
        );
    }

    #[test]
    fn windows_task_is_hidden_restarting_and_per_user() {
        let (exe, data_dir) = spec();
        let xml = windows_task_xml(&exe, &data_dir);
        assert!(xml.contains("<Hidden>true</Hidden>"));
        assert!(xml.contains("<RestartOnFailure>"));
        assert!(xml.contains("<RunLevel>LeastPrivilege</RunLevel>"));
        assert!(xml.contains("<LogonTrigger>"));
        assert!(xml.contains("daemon --data-dir"));
        assert!(xml.contains("--log-file"));
        assert!(!xml.contains("HighestAvailable"));
    }

    #[test]
    fn windows_create_uses_the_xml_file() {
        let args = windows_task_create(Path::new("C:/data/mementofs-task.xml"));
        let joined = args.join(" ");
        assert!(joined.contains("/XML C:/data/mementofs-task.xml"));
        assert!(joined.contains("/TN MementoFS"));
    }
}
