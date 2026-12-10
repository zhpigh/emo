//! `emo` binary discovery, daemon auto-start, `emo ui` child spawning,
//! stdout URL parsing, and RAII child process cleanup.

use std::ffi::OsStr;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use crate::security::{AllowedOrigin, parse_loopback_origin};

pub const DEFAULT_UI_STARTUP_TIMEOUT: Duration = Duration::from_secs(10);

#[cfg(windows)]
const EMO_EXE_NAME: &str = "emo.exe";
#[cfg(not(windows))]
const EMO_EXE_NAME: &str = "emo";

/// Resolve the `emo` executable in strict priority order:
/// 1. `EMO_BIN` environment variable
/// 2. Sibling `emo` next to the running `emo-desktop` executable
/// 3. `~/.emo/bin/emo`
/// 4. `emo` on `PATH`
pub fn resolve_emo_binary() -> Result<PathBuf, String> {
    let env_emo_bin = std::env::var_os("EMO_BIN").filter(|v| !v.is_empty());
    let current_exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf));
    let home_dir = user_home_dir();
    let path_env = std::env::var_os("PATH");

    resolve_emo_binary_with(
        env_emo_bin.as_deref(),
        current_exe_dir.as_deref(),
        home_dir.as_deref(),
        path_env.as_deref(),
    )
}

pub fn resolve_emo_binary_with(
    env_emo_bin: Option<&OsStr>,
    current_exe_dir: Option<&Path>,
    home_dir: Option<&Path>,
    path_env: Option<&OsStr>,
) -> Result<PathBuf, String> {
    // 1. Explicit EMO_BIN override.
    if let Some(raw) = env_emo_bin {
        let candidate = PathBuf::from(raw);
        if candidate.is_file() {
            return Ok(candidate);
        }
        return Err(format!(
            "EMO_BIN is set to `{}` but does not point to an existing file",
            candidate.display()
        ));
    }

    // 2. Sibling `emo` next to `emo-desktop`.
    if let Some(dir) = current_exe_dir {
        let sibling = dir.join(EMO_EXE_NAME);
        if sibling.is_file() {
            return Ok(sibling);
        }
    }

    // 3. `~/.emo/bin/emo`.
    if let Some(home) = home_dir {
        let installed = home.join(".emo").join("bin").join(EMO_EXE_NAME);
        if installed.is_file() {
            return Ok(installed);
        }
    }

    // 4. `emo` in `PATH`.
    if let Some(paths) = path_env {
        for dir in std::env::split_paths(paths) {
            let candidate = dir.join(EMO_EXE_NAME);
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }

    Err(format!(
        "unable to locate `{EMO_EXE_NAME}` binary (checked EMO_BIN, sibling executable, ~/.emo/bin/{EMO_EXE_NAME}, and PATH)"
    ))
}

fn user_home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("USERPROFILE")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    }
}

/// Ensure the resident `emo daemon` is running (respecting inherited `EMO_HOME`).
/// `emo daemon start` is idempotent and returns immediately when already running.
pub fn ensure_daemon_running(emo_bin: &Path) -> Result<(), String> {
    let output = Command::new(emo_bin)
        .args(["daemon", "start"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| {
            format!(
                "failed to execute `{}` daemon start: {e}",
                emo_bin.display()
            )
        })?;

    if output.status.success() {
        return Ok(());
    }

    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let detail = if !stderr.trim().is_empty() {
        stderr.trim()
    } else {
        stdout.trim()
    };
    Err(format!(
        "`emo daemon start` failed with status {}: {detail}",
        output.status
    ))
}

/// Parse the authenticated loopback URL printed by `emo ui` on stdout.
pub fn parse_ui_stdout_url(line: &str) -> Result<(String, AllowedOrigin), String> {
    let trimmed = line.trim();
    let origin = parse_loopback_origin(trimmed)?;

    let Some((_, query_and_frag)) = trimmed.split_once('?') else {
        return Err("emo ui URL is missing required `?token=` query parameter".to_string());
    };
    let query = query_and_frag
        .split_once('#')
        .map_or(query_and_frag, |(q, _)| q);
    let has_token = query.split('&').any(|pair| {
        pair.strip_prefix("token=")
            .is_some_and(|val| !val.is_empty())
    });
    if !has_token {
        return Err("emo ui URL is missing a non-empty `token` parameter".to_string());
    }

    Ok((trimmed.to_string(), origin))
}

/// RAII guard that guarantees the child `emo ui` process is cleanly terminated
/// and reaped on window close, Drop, or signal shutdown.
#[derive(Debug)]
pub struct UiChildGuard {
    child: Option<Child>,
}

impl UiChildGuard {
    pub fn new(child: Child) -> Self {
        Self { child: Some(child) }
    }

    #[cfg(test)]
    pub fn id(&self) -> Option<u32> {
        self.child.as_ref().map(Child::id)
    }

    pub fn terminate(&mut self) {
        if let Some(mut child) = self.child.take() {
            if matches!(child.try_wait(), Ok(Some(_))) {
                return;
            }
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for UiChildGuard {
    fn drop(&mut self) {
        self.terminate();
    }
}

/// Spawn `emo ui --port 0`, wait up to `timeout` for its authenticated
/// `http://127.0.0.1:<port>/?token=...` stdout line, and return the URL,
/// validated origin, and RAII child guard.
pub fn spawn_emo_ui(
    emo_bin: &Path,
    timeout: Duration,
) -> Result<(String, AllowedOrigin, UiChildGuard), String> {
    let mut child = Command::new(emo_bin)
        .args(["ui", "--port", "0"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to spawn `{}` ui: {e}", emo_bin.display()))?;

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "failed to capture stdout from `emo ui`".to_string())?;
    let stderr = child.stderr.take();

    let mut guard = UiChildGuard::new(child);

    // Drain stderr in background so the child can never block on a full stderr pipe.
    if let Some(stderr_pipe) = stderr {
        thread::spawn(move || {
            let reader = BufReader::new(stderr_pipe);
            for line in reader.lines() {
                if line.is_err() {
                    break;
                }
            }
        });
    }

    let (tx, rx) = mpsc::channel::<Result<(String, AllowedOrigin), String>>();
    thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        let mut found = false;

        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => {
                    if !found {
                        let _ = tx.send(Err(
                            "`emo ui` exited before printing its authenticated loopback URL"
                                .to_string(),
                        ));
                    }
                    break;
                }
                Ok(_) => {
                    if !found && let Ok(parsed) = parse_ui_stdout_url(&line) {
                        found = true;
                        let _ = tx.send(Ok(parsed));
                    }
                    // Continue draining stdout until EOF so the child never blocks on writes.
                }
                Err(e) => {
                    if !found {
                        let _ = tx.send(Err(format!("error reading `emo ui` stdout: {e}")));
                    }
                    break;
                }
            }
        }
    });

    match rx.recv_timeout(timeout) {
        Ok(Ok((url, origin))) => Ok((url, origin, guard)),
        Ok(Err(err)) => {
            guard.terminate();
            Err(err)
        }
        Err(_) => {
            guard.terminate();
            Err(format!(
                "timed out after {}ms waiting for `emo ui` loopback URL",
                timeout.as_millis()
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "emo-desktop-test-{label}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn touch_file(path: &Path) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent");
        }
        fs::write(path, b"#!/bin/sh\n").expect("write dummy bin");
    }

    #[test]
    fn resolves_emo_binary_in_strict_priority_order() {
        let root = make_temp_dir("resolve");
        let env_bin = root.join("custom").join(EMO_EXE_NAME);
        let sibling_dir = root.join("app_dir");
        let sibling_bin = sibling_dir.join(EMO_EXE_NAME);
        let home_dir = root.join("home");
        let home_bin = home_dir.join(".emo").join("bin").join(EMO_EXE_NAME);
        let path_dir = root.join("path_dir");
        let path_bin = path_dir.join(EMO_EXE_NAME);

        touch_file(&env_bin);
        touch_file(&sibling_bin);
        touch_file(&home_bin);
        touch_file(&path_bin);

        // Priority 1: EMO_BIN
        let resolved = resolve_emo_binary_with(
            Some(env_bin.as_os_str()),
            Some(&sibling_dir),
            Some(&home_dir),
            Some(path_dir.as_os_str()),
        )
        .unwrap();
        assert_eq!(resolved, env_bin);

        // Priority 2: sibling
        let resolved = resolve_emo_binary_with(
            None,
            Some(&sibling_dir),
            Some(&home_dir),
            Some(path_dir.as_os_str()),
        )
        .unwrap();
        assert_eq!(resolved, sibling_bin);

        // Priority 3: ~/.emo/bin/emo
        let empty_dir = root.join("empty");
        fs::create_dir_all(&empty_dir).unwrap();
        let resolved = resolve_emo_binary_with(
            None,
            Some(&empty_dir),
            Some(&home_dir),
            Some(path_dir.as_os_str()),
        )
        .unwrap();
        assert_eq!(resolved, home_bin);

        // Priority 4: PATH
        let resolved = resolve_emo_binary_with(
            None,
            Some(&empty_dir),
            Some(&empty_dir),
            Some(path_dir.as_os_str()),
        )
        .unwrap();
        assert_eq!(resolved, path_bin);

        // Explicit missing EMO_BIN fails loudly instead of silently falling back.
        let missing = root.join("missing-emo");
        assert!(
            resolve_emo_binary_with(
                Some(missing.as_os_str()),
                Some(&sibling_dir),
                Some(&home_dir),
                Some(path_dir.as_os_str()),
            )
            .is_err()
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn parses_emo_ui_stdout_url_and_requires_token() {
        let (url, origin) = parse_ui_stdout_url("http://127.0.0.1:49152/?token=0123456789abcdef\n")
            .expect("valid ui url");
        assert_eq!(url, "http://127.0.0.1:49152/?token=0123456789abcdef");
        assert_eq!(origin, AllowedOrigin { port: 49152 });

        assert!(parse_ui_stdout_url("http://127.0.0.1:49152/").is_err());
        assert!(parse_ui_stdout_url("http://127.0.0.1:49152/?token=").is_err());
        assert!(parse_ui_stdout_url("https://example.com/?token=abc").is_err());
        assert!(parse_ui_stdout_url("listening on 127.0.0.1:49152").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn ui_child_guard_terminates_process_on_drop() {
        let child = Command::new("/bin/sleep")
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sleep");
        let guard = UiChildGuard::new(child);
        let pid = guard.id().expect("pid present");

        drop(guard);

        // Verify the process is gone (kill -0 returns non-zero once reaped).
        let alive = Command::new("/bin/kill")
            .args(["-0", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        assert!(!alive, "child process {pid} should be terminated on Drop");
    }

    #[cfg(unix)]
    #[test]
    fn spawn_emo_ui_parses_url_and_cleans_up_child() {
        use std::os::unix::fs::PermissionsExt;

        let root = make_temp_dir("spawn-ok");
        let fake_emo = root.join("emo");
        fs::write(
            &fake_emo,
            "#!/bin/sh\necho 'http://127.0.0.1:45678/?token=testtoken123'\nexec /bin/sleep 30\n",
        )
        .expect("write fake emo");
        let mut perms = fs::metadata(&fake_emo).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&fake_emo, perms).unwrap();

        let (url, origin, guard) =
            spawn_emo_ui(&fake_emo, Duration::from_secs(3)).expect("spawn fake emo ui");
        assert_eq!(url, "http://127.0.0.1:45678/?token=testtoken123");
        assert_eq!(origin, AllowedOrigin { port: 45678 });

        let pid = guard.id().expect("child pid");
        drop(guard);

        let alive = Command::new("/bin/kill")
            .args(["-0", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        assert!(!alive, "fake emo ui pid {pid} should be reaped on Drop");

        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn spawn_emo_ui_times_out_cleanly_without_orphaning() {
        use std::os::unix::fs::PermissionsExt;

        let root = make_temp_dir("spawn-timeout");
        let fake_emo = root.join("emo");
        fs::write(&fake_emo, "#!/bin/sh\nexec /bin/sleep 30\n").expect("write silent emo");
        let mut perms = fs::metadata(&fake_emo).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&fake_emo, perms).unwrap();

        let err = spawn_emo_ui(&fake_emo, Duration::from_millis(120))
            .expect_err("silent child should time out");
        assert!(err.contains("timed out"), "unexpected error: {err}");

        let _ = fs::remove_dir_all(&root);
    }
}
