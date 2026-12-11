//! Persistent background daemon lifecycle (`emo daemon start|stop|status`)
//! and macOS LaunchAgent service installation (`emo service install|uninstall`).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use emo_daemon::{DaemonError, EmoHome, IpcClient, current_exe_sha256};
use emo_proto::{Actor, IpcCommand};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::scripting::ScriptError;

pub const LAUNCH_AGENT_LABEL: &str = "io.emo.daemon";

/// Partial view of daemon `Status` JSON with `#[serde(default)]` so older daemons
/// that predate `exe_sha256` deserialize cleanly without failing.
#[derive(Debug, Clone, Default, Deserialize)]
struct DaemonStatusProbe {
    #[serde(default)]
    pid: Option<u32>,
    #[serde(default)]
    exe_sha256: Option<String>,
}

fn is_stale_ipc_probe_error(err: &DaemonError) -> bool {
    match err {
        DaemonError::Ipc { code, message } => {
            code == "invalid_request"
                || code == "unsupported_protocol_version"
                || message.contains("malformed IPC request JSON")
        }
        _ => false,
    }
}

fn is_running_daemon_stale(
    probe: &DaemonStatusProbe,
    current_sha256: Option<&str>,
    responder_probe: Option<&Result<Value, DaemonError>>,
) -> bool {
    if let Some(expected_sha) = current_sha256
        && probe.exe_sha256.as_deref() != Some(expected_sha)
    {
        return true;
    }
    if let Some(Err(err)) = responder_probe
        && is_stale_ipc_probe_error(err)
    {
        return true;
    }
    false
}

async fn stop_stale_daemon(home: &EmoHome, known_pid: Option<u32>, timeout_ms: u64) {
    let stop_timeout = timeout_ms.clamp(1_000, 8_000);
    if daemon_stop(home, stop_timeout).await.is_ok() {
        return;
    }
    let target_pid = known_pid.or_else(|| read_pid_file(&home.pid_path()));
    if let Some(pid) = target_pid
        && is_process_alive(pid)
    {
        send_sigterm(pid);
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && is_process_alive(pid) {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }
    if target_pid.is_none_or(|pid| !is_process_alive(pid)) {
        let _ = fs::remove_file(home.socket_path());
        let _ = fs::remove_file(home.pid_path());
        let _ = fs::remove_file(home.meta_path());
    }
}

pub async fn daemon_start(home: &EmoHome, timeout_ms: u64) -> Result<Value, ScriptError> {
    home.ensure_private_dirs()
        .map_err(ScriptError::from_daemon)?;

    let client = IpcClient::new(home.clone(), Actor::human());
    let current_sha = current_exe_sha256();
    let mut upgraded = false;
    let mut replaced_pid: Option<u32> = None;

    match client.call(IpcCommand::DaemonStatus).await {
        Ok(mut status) => {
            let probe: DaemonStatusProbe =
                serde_json::from_value(status.clone()).unwrap_or_default();
            let sha_stale = is_running_daemon_stale(&probe, current_sha.as_deref(), None);
            let responder_probe = if sha_stale {
                None
            } else {
                Some(
                    client
                        .call(IpcCommand::ResponderList { channel: None })
                        .await,
                )
            };
            let stale =
                is_running_daemon_stale(&probe, current_sha.as_deref(), responder_probe.as_ref());
            if !stale {
                if let Some(obj) = status.as_object_mut() {
                    obj.insert("started".into(), json!(false));
                    obj.insert("already_running".into(), json!(true));
                    obj.insert("upgraded".into(), json!(false));
                }
                return Ok(status);
            }
            replaced_pid = probe.pid.or_else(|| read_pid_file(&home.pid_path()));
            tracing::info!(
                replaced_pid = ?replaced_pid,
                "detected stale emo-daemon binary or IPC schema; restarting with current executable"
            );
            stop_stale_daemon(home, replaced_pid, timeout_ms).await;
            upgraded = true;
        }
        Err(ref err) if is_stale_ipc_probe_error(err) => {
            replaced_pid = read_pid_file(&home.pid_path());
            tracing::info!(
                replaced_pid = ?replaced_pid,
                "detected incompatible emo-daemon IPC response; restarting with current executable"
            );
            stop_stale_daemon(home, replaced_pid, timeout_ms).await;
            upgraded = true;
        }
        Err(_) => {}
    }

    let current_exe = std::env::current_exe().map_err(|e| {
        ScriptError::new(
            "daemon_start_error",
            format!("cannot locate emo executable: {e}"),
            1,
        )
    })?;

    let mut cmd = Command::new(&current_exe);
    cmd.arg("--home")
        .arg(home.root())
        .arg("daemon")
        .env("EMO_HOME", home.root())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    // Place the background daemon in its own detached process group (safe, zero-unsafe).
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    let mut child = cmd.spawn().map_err(|e| {
        ScriptError::new(
            "daemon_start_error",
            format!("failed to spawn background emo daemon: {e}"),
            1,
        )
    })?;

    let deadline = Instant::now() + Duration::from_millis(timeout_ms.clamp(200, 60_000));
    loop {
        if let Ok(Some(exit)) = child.try_wait() {
            return Err(ScriptError::new(
                "daemon_start_error",
                format!("background emo daemon exited prematurely with status {exit}"),
                1,
            ));
        }

        if home.socket_path().exists()
            && home.token_path().exists()
            && let Ok(mut status) = client.call(IpcCommand::DaemonStatus).await
        {
            if let Some(obj) = status.as_object_mut() {
                obj.insert("started".into(), json!(true));
                obj.insert("already_running".into(), json!(false));
                obj.insert("upgraded".into(), json!(upgraded));
                if let Some(old_pid) = replaced_pid {
                    obj.insert("replaced_pid".into(), json!(old_pid));
                }
            }
            return Ok(status);
        }

        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(ScriptError::new(
                "timeout",
                format!(
                    "timed out waiting for emo daemon socket at {}",
                    home.socket_path().display()
                ),
                1,
            ));
        }

        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

pub async fn daemon_stop(home: &EmoHome, timeout_ms: u64) -> Result<Value, ScriptError> {
    let client = IpcClient::new(home.clone(), Actor::human());
    let pid_from_file = read_pid_file(&home.pid_path());

    let (target_pid, method) = match client.call(IpcCommand::Shutdown).await {
        Ok(data) => (
            data.get("pid")
                .and_then(Value::as_u64)
                .map(|p| p as u32)
                .or(pid_from_file),
            "ipc_shutdown",
        ),
        Err(_) => {
            if let Some(pid) = pid_from_file
                && is_process_alive(pid)
            {
                send_sigterm(pid);
                (Some(pid), "sigterm")
            } else {
                // Clean up stale pid file if process is already gone.
                let _ = fs::remove_file(home.pid_path());
                return Ok(json!({
                    "stopped": true,
                    "was_running": false,
                    "pid": Value::Null,
                    "home": home.root().display().to_string(),
                }));
            }
        }
    };

    let deadline = Instant::now() + Duration::from_millis(timeout_ms.clamp(200, 60_000));
    let mut escalated_sigterm = false;

    loop {
        let sock_gone = !home.socket_path().exists();
        let proc_gone = target_pid.is_none_or(|pid| !is_process_alive(pid));
        if sock_gone && proc_gone {
            return Ok(json!({
                "stopped": true,
                "was_running": true,
                "pid": target_pid,
                "method": method,
                "home": home.root().display().to_string(),
            }));
        }

        // If IPC shutdown hasn't stopped the process halfway through, send SIGTERM.
        if !escalated_sigterm
            && method == "ipc_shutdown"
            && let Some(pid) = target_pid
            && Instant::now() + Duration::from_millis(timeout_ms / 2) >= deadline
            && is_process_alive(pid)
        {
            send_sigterm(pid);
            escalated_sigterm = true;
        }

        if Instant::now() >= deadline {
            return Err(ScriptError::new(
                "timeout",
                format!(
                    "timed out waiting for emo daemon (pid {:?}) to stop cleanly",
                    target_pid
                ),
                1,
            ));
        }

        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

pub async fn daemon_status(home: &EmoHome) -> Result<Value, ScriptError> {
    let client = IpcClient::new(home.clone(), Actor::human());
    match client.call(IpcCommand::DaemonStatus).await {
        Ok(data) => Ok(data),
        Err(_) => {
            let stale_pid = read_pid_file(&home.pid_path()).filter(|&p| is_process_alive(p));
            Ok(json!({
                "running": false,
                "pid": stale_pid,
                "home": home.root().display().to_string(),
                "uptime_ms": 0,
                "rss_kb": 0,
                "rss_bytes": 0,
                "connected_channels": 0,
                "channels": [],
            }))
        }
    }
}

pub fn service_install(
    home: &EmoHome,
    user_home_override: Option<PathBuf>,
    dry_run: bool,
) -> Result<Value, ScriptError> {
    let user_home = resolve_user_home(user_home_override)?;
    let plist_path = launch_agent_plist_path(&user_home);

    // Prefer the stable installed binary at `$EMO_HOME/bin/emo` if present.
    let stable_candidate = home.bin_dir().join("emo");
    let emo_bin = if stable_candidate.is_file() {
        stable_candidate
    } else {
        std::env::current_exe().map_err(|e| {
            ScriptError::new(
                "service_error",
                format!("cannot locate emo executable: {e}"),
                1,
            )
        })?
    };

    let plist_content = render_launch_agent_plist(&emo_bin, home.root());

    if !dry_run {
        if let Some(parent) = plist_path.parent() {
            fs::create_dir_all(parent).map_err(|e| {
                ScriptError::new(
                    "service_error",
                    format!("failed to create {}: {e}", parent.display()),
                    1,
                )
            })?;
        }
        write_atomic_file(&plist_path, plist_content.as_bytes())?;
    }

    Ok(json!({
        "action": "install",
        "dry_run": dry_run,
        "label": LAUNCH_AGENT_LABEL,
        "plist_path": plist_path.display().to_string(),
        "binary_path": emo_bin.display().to_string(),
        "emo_home": home.root().display().to_string(),
        "status": if dry_run { "would_write" } else { "written" },
        "plist": plist_content,
    }))
}

pub fn service_uninstall(
    user_home_override: Option<PathBuf>,
    dry_run: bool,
) -> Result<Value, ScriptError> {
    let user_home = resolve_user_home(user_home_override)?;
    let plist_path = launch_agent_plist_path(&user_home);
    let existed = plist_path.exists();

    if !dry_run && existed {
        fs::remove_file(&plist_path).map_err(|e| {
            ScriptError::new(
                "service_error",
                format!("failed to remove {}: {e}", plist_path.display()),
                1,
            )
        })?;
    }

    Ok(json!({
        "action": "uninstall",
        "dry_run": dry_run,
        "label": LAUNCH_AGENT_LABEL,
        "plist_path": plist_path.display().to_string(),
        "existed": existed,
        "status": if !existed {
            "not_installed"
        } else if dry_run {
            "would_remove"
        } else {
            "removed"
        },
    }))
}

pub fn launch_agent_plist_path(user_home: &Path) -> PathBuf {
    user_home
        .join("Library")
        .join("LaunchAgents")
        .join(format!("{LAUNCH_AGENT_LABEL}.plist"))
}

pub fn render_launch_agent_plist(emo_bin: &Path, emo_home: &Path) -> String {
    let bin_escaped = xml_escape(&emo_bin.to_string_lossy());
    let home_escaped = xml_escape(&emo_home.to_string_lossy());
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{LAUNCH_AGENT_LABEL}</string>
  <key>ProgramArguments</key>
  <array>
    <string>{bin_escaped}</string>
    <string>--home</string>
    <string>{home_escaped}</string>
    <string>daemon</string>
  </array>
  <key>EnvironmentVariables</key>
  <dict>
    <key>EMO_HOME</key>
    <string>{home_escaped}</string>
  </dict>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <dict>
    <key>SuccessfulExit</key>
    <false/>
  </dict>
  <key>StandardOutPath</key>
  <string>/dev/null</string>
  <key>StandardErrorPath</key>
  <string>/dev/null</string>
</dict>
</plist>
"#
    )
}

fn resolve_user_home(override_home: Option<PathBuf>) -> Result<PathBuf, ScriptError> {
    override_home
        .or_else(dirs::home_dir)
        .ok_or_else(|| ScriptError::new("service_error", "cannot determine user home directory", 1))
}

fn xml_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            other => out.push(other),
        }
    }
    out
}

fn write_atomic_file(path: &Path, data: &[u8]) -> Result<(), ScriptError> {
    let parent = path
        .parent()
        .ok_or_else(|| ScriptError::new("service_error", "target path has no parent", 1))?;
    let tmp = parent.join(format!(
        ".{}.tmp.{}",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("plist"),
        std::process::id()
    ));
    {
        use std::io::Write;
        let mut f = fs::File::create(&tmp).map_err(|e| {
            ScriptError::new(
                "service_error",
                format!("failed to write temp plist: {e}"),
                1,
            )
        })?;
        f.write_all(data).map_err(|e| {
            ScriptError::new(
                "service_error",
                format!("failed to write temp plist: {e}"),
                1,
            )
        })?;
        f.sync_all().map_err(|e| {
            ScriptError::new(
                "service_error",
                format!("failed to sync temp plist: {e}"),
                1,
            )
        })?;
    }
    fs::rename(&tmp, path).map_err(|e| {
        ScriptError::new(
            "service_error",
            format!("failed to replace {}: {e}", path.display()),
            1,
        )
    })?;
    Ok(())
}

fn read_pid_file(path: &Path) -> Option<u32> {
    fs::read_to_string(path).ok()?.trim().parse::<u32>().ok()
}

fn is_process_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}

fn send_sigterm(pid: u32) {
    #[cfg(unix)]
    {
        let _ = Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_install_and_uninstall_respect_dry_run_and_user_home() {
        let tmp = tempfile::tempdir().unwrap();
        let fake_home = tmp.path().join("user");
        let emo_home = EmoHome::new(tmp.path().join("emo-home"));
        fs::create_dir_all(&fake_home).unwrap();

        let dry = service_install(&emo_home, Some(fake_home.clone()), true).unwrap();
        assert_eq!(dry["status"], json!("would_write"));
        let plist_path = launch_agent_plist_path(&fake_home);
        assert!(!plist_path.exists());

        let applied = service_install(&emo_home, Some(fake_home.clone()), false).unwrap();
        assert_eq!(applied["status"], json!("written"));
        assert!(plist_path.is_file());
        let content = fs::read_to_string(&plist_path).unwrap();
        assert!(content.contains("io.emo.daemon"));
        assert!(content.contains("<string>/dev/null</string>"));
        assert!(content.contains(&emo_home.root().display().to_string()));

        let dry_un = service_uninstall(Some(fake_home.clone()), true).unwrap();
        assert_eq!(dry_un["status"], json!("would_remove"));
        assert!(plist_path.exists());

        let un = service_uninstall(Some(fake_home.clone()), false).unwrap();
        assert_eq!(un["status"], json!("removed"));
        assert!(!plist_path.exists());
    }

    #[test]
    fn stale_daemon_detection_handles_old_status_sha_mismatch_and_malformed_ipc() {
        // Older daemon JSON without `exe_sha256` must deserialize cleanly and be flagged stale.
        let legacy_status = json!({ "running": true, "pid": 4242, "version": "0.2.0" });
        let probe: DaemonStatusProbe = serde_json::from_value(legacy_status).unwrap();
        assert_eq!(probe.pid, Some(4242));
        assert_eq!(probe.exe_sha256, None);
        assert!(is_running_daemon_stale(&probe, Some("abc123"), None));

        // Matching SHA-256 + healthy ResponderList probe -> fresh (not stale).
        let fresh_status = json!({ "running": true, "pid": 4243, "exe_sha256": "abc123" });
        let fresh_probe: DaemonStatusProbe = serde_json::from_value(fresh_status).unwrap();
        let ok_probe: Result<Value, DaemonError> = Ok(json!({ "rules": [] }));
        assert!(!is_running_daemon_stale(
            &fresh_probe,
            Some("abc123"),
            Some(&ok_probe)
        ));

        // Mismatched SHA-256 -> stale.
        assert!(is_running_daemon_stale(
            &fresh_probe,
            Some("def456"),
            Some(&ok_probe)
        ));

        // Matching SHA-256 but ResponderList failed with malformed IPC request JSON -> stale.
        let malformed_err: Result<Value, DaemonError> = Err(DaemonError::Ipc {
            code: "invalid_request".into(),
            message: "malformed IPC request JSON".into(),
        });
        assert!(is_running_daemon_stale(
            &fresh_probe,
            Some("abc123"),
            Some(&malformed_err)
        ));
    }
}
