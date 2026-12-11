//! `emo` binary discovery, daemon auto-start, `emo ui` child spawning,
//! stdout URL parsing, and RAII child process cleanup.

use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use fs2::FileExt;

use crate::json::JsonValue;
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

/// Build a deduplicated `PATH` ensuring standard macOS/Unix user and Homebrew
/// binary directories (`/opt/homebrew/bin`, `/usr/local/bin`, `$HOME/.local/bin`,
/// `$HOME/.emo/bin`) are present alongside existing `PATH` entries.
///
/// macOS `.app` bundles launched from Finder/LaunchServices inherit a minimal
/// `PATH` (`/usr/bin:/bin:/usr/sbin:/sbin`) that omits `/opt/homebrew/bin`.
pub fn augmented_path() -> OsString {
    let existing = std::env::var_os("PATH");
    let home = user_home_dir();
    augmented_path_from(existing.as_deref(), home.as_deref())
}

pub fn augmented_path_from(existing_path: Option<&OsStr>, home_dir: Option<&Path>) -> OsString {
    #[cfg(unix)]
    {
        use std::collections::HashSet;

        let mut dirs: Vec<PathBuf> = Vec::new();
        let mut seen: HashSet<PathBuf> = HashSet::new();
        let mut push_unique = |dir: PathBuf| {
            if !dir.as_os_str().is_empty() && seen.insert(dir.clone()) {
                dirs.push(dir);
            }
        };

        let mut had_existing = false;
        if let Some(raw) = existing_path {
            for dir in std::env::split_paths(raw) {
                if !dir.as_os_str().is_empty() {
                    had_existing = true;
                    push_unique(dir);
                }
            }
        }

        push_unique(PathBuf::from("/opt/homebrew/bin"));
        push_unique(PathBuf::from("/usr/local/bin"));
        if let Some(home) = home_dir {
            push_unique(home.join(".local").join("bin"));
            push_unique(home.join(".emo").join("bin"));
        }
        if !had_existing {
            for sys_dir in ["/usr/bin", "/bin", "/usr/sbin", "/sbin"] {
                push_unique(PathBuf::from(sys_dir));
            }
        }

        std::env::join_paths(dirs).unwrap_or_else(|_| existing_path.unwrap_or_default().to_owned())
    }
    #[cfg(not(unix))]
    {
        use std::collections::HashSet;

        let mut dirs: Vec<PathBuf> = Vec::new();
        let mut seen: HashSet<PathBuf> = HashSet::new();
        let mut push_unique = |dir: PathBuf| {
            if !dir.as_os_str().is_empty() && seen.insert(dir.clone()) {
                dirs.push(dir);
            }
        };

        if let Some(raw) = existing_path {
            for dir in std::env::split_paths(raw) {
                if !dir.as_os_str().is_empty() {
                    push_unique(dir);
                }
            }
        }
        if let Some(home) = home_dir {
            push_unique(home.join(".emo").join("bin"));
        }

        std::env::join_paths(dirs).unwrap_or_else(|_| existing_path.unwrap_or_default().to_owned())
    }
}

#[cfg(windows)]
fn apply_windows_child_flags(cmd: &mut Command, detached_group: bool) {
    use std::os::windows::process::CommandExt;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    let flags = if detached_group {
        CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP
    } else {
        CREATE_NO_WINDOW
    };
    cmd.creation_flags(flags);
}

/// Resolve `$EMO_HOME` (defaulting to `~/.emo`) for desktop lock & daemon coordination.
pub fn resolve_emo_home() -> PathBuf {
    if let Some(env_home) = std::env::var_os("EMO_HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(env_home);
    }
    user_home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".emo")
}

/// Non-blocking single-instance file lock (`$EMO_HOME/run/desktop.lock`) held for the
/// lifetime of a running `emo-desktop` window so double-clicking `emo.app` never spawns
/// duplicate windows.
#[derive(Debug)]
pub struct DesktopInstanceLock {
    _file: File,
}

impl DesktopInstanceLock {
    /// Attempt to acquire an exclusive non-blocking lock at `<emo_home>/run/desktop.lock`.
    /// Returns `Ok(Some(lock))` if acquired, `Ok(None)` if another instance already holds it.
    pub fn try_acquire(emo_home: &Path) -> Result<Option<Self>, String> {
        let run_dir = emo_home.join("run");
        fs::create_dir_all(&run_dir)
            .map_err(|e| format!("failed to create `{}`: {e}", run_dir.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&run_dir, fs::Permissions::from_mode(0o700));
        }

        let lock_path = run_dir.join("desktop.lock");
        let file = File::options()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|e| format!("failed to open `{}`: {e}", lock_path.display()))?;

        match file.try_lock_exclusive() {
            Ok(()) => Ok(Some(Self { _file: file })),
            Err(_) => Ok(None),
        }
    }
}

impl Drop for DesktopInstanceLock {
    fn drop(&mut self) {
        let _ = self._file.unlock();
    }
}

/// Parse `emo daemon status` stdout (compact or pretty-printed JSON) and
/// return whether top-level `"running"` is strictly `true`.
pub(crate) fn daemon_status_is_running(stdout: &str) -> bool {
    JsonValue::parse(stdout)
        .ok()
        .and_then(|v| v.as_object()?.get("running")?.as_bool())
        == Some(true)
}

/// Parse `emo daemon start` stdout (compact or pretty-printed JSON) and return
/// whether an older daemon reported `"already_running": true` without a
/// non-empty `"exe_sha256"` string (requiring a clean direct-child restart).
pub(crate) fn daemon_start_needs_stale_upgrade(stdout: &str) -> bool {
    let Ok(val) = JsonValue::parse(stdout) else {
        return false;
    };
    let Some(obj) = val.as_object() else {
        return false;
    };
    let already_running = obj.get("already_running").and_then(JsonValue::as_bool) == Some(true);
    let has_exe_sha = obj
        .get("exe_sha256")
        .and_then(JsonValue::as_str)
        .is_some_and(|s| !s.is_empty());
    already_running && !has_exe_sha
}

/// Ensure the resident `emo daemon` is running and matches the resolved `emo` binary
/// (respecting inherited `EMO_HOME`).
///
/// When no daemon is currently running, `emo-desktop` spawns `emo daemon` directly
/// as a child process (placed in its own process group so it stays resident) so
/// macOS TCC grants (`io.emo.desktop` Screen Recording & Accessibility) flow cleanly
/// from `emo.app` to `emo-daemon` and its out-of-process plugins.
///
/// When a daemon is already running, we delegate to `emo daemon start` so its
/// `exe_sha256` and IPC schema staleness upgrade logic runs; if an older daemon
/// reports `already_running` without `exe_sha256`, we stop it and spawn a fresh
/// direct-child `emo daemon`.
pub fn ensure_daemon_running(emo_bin: &Path) -> Result<(), String> {
    let path_env = augmented_path();
    let mut probe_cmd = Command::new(emo_bin);
    probe_cmd
        .args(["daemon", "status"])
        .env("PATH", &path_env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    apply_windows_child_flags(&mut probe_cmd, false);
    let status_probe = output_with_etxtbsy_retry(&mut probe_cmd);

    let already_running = status_probe.as_ref().is_ok_and(|out| {
        out.status.success() && daemon_status_is_running(&String::from_utf8_lossy(&out.stdout))
    });

    if !already_running {
        return spawn_daemon_direct_child(emo_bin, &path_env, Duration::from_secs(6));
    }

    let mut start_cmd = Command::new(emo_bin);
    start_cmd
        .args(["daemon", "start"])
        .env("PATH", &path_env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    apply_windows_child_flags(&mut start_cmd, false);
    let output = start_cmd.output().map_err(|e| {
        format!(
            "failed to execute `{}` daemon start: {e}",
            emo_bin.display()
        )
    })?;

    if output.status.success() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        // Defense in depth: if an older daemon replied without `exe_sha256`, force a clean restart
        // as a direct child of `emo-desktop`.
        if daemon_start_needs_stale_upgrade(&stdout) {
            stop_daemon_best_effort(emo_bin);
            return spawn_daemon_direct_child(emo_bin, &path_env, Duration::from_secs(6));
        }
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

/// Spawn `emo daemon` directly as a child of `emo-desktop` (in its own process
/// group on Unix so it survives desktop window shutdown as the single resident
/// daemon) and wait until `emo daemon status` reports `"running": true`.
fn spawn_daemon_direct_child(
    emo_bin: &Path,
    path_env: &OsStr,
    timeout: Duration,
) -> Result<(), String> {
    let mut cmd = Command::new(emo_bin);
    cmd.arg("daemon")
        .env("PATH", path_env)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    #[cfg(windows)]
    apply_windows_child_flags(&mut cmd, true);

    let mut child = cmd.spawn().map_err(|e| {
        format!(
            "failed to spawn direct child `{}` daemon: {e}",
            emo_bin.display()
        )
    })?;

    let deadline = std::time::Instant::now() + timeout;
    loop {
        if let Ok(Some(exit)) = child.try_wait() {
            return Err(format!(
                "direct child `emo daemon` exited prematurely with status {exit}"
            ));
        }

        let mut probe_cmd = Command::new(emo_bin);
        probe_cmd
            .args(["daemon", "status"])
            .env("PATH", path_env)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        #[cfg(windows)]
        apply_windows_child_flags(&mut probe_cmd, false);
        let probe = probe_cmd.output();

        if let Ok(out) = probe
            && out.status.success()
            && daemon_status_is_running(&String::from_utf8_lossy(&out.stdout))
        {
            // Reap asynchronously if the daemon ever stops while emo-desktop is alive
            // without terminating it on emo-desktop shutdown.
            thread::spawn(move || {
                let _ = child.wait();
            });
            return Ok(());
        }

        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!(
                "timed out after {}ms waiting for direct child `emo daemon` readiness",
                timeout.as_millis()
            ));
        }

        thread::sleep(Duration::from_millis(40));
    }
}

/// Best-effort graceful stop of `emo daemon` (used prior to app relaunch so
/// newly granted macOS TCC permissions apply cleanly to the restarted daemon).
pub fn stop_daemon_best_effort(emo_bin: &Path) {
    let path_env = augmented_path();
    let mut cmd = Command::new(emo_bin);
    cmd.args(["daemon", "stop", "--timeout-ms", "2000"])
        .env("PATH", &path_env)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    apply_windows_child_flags(&mut cmd, false);
    let _ = cmd.status();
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

    #[cfg(all(test, unix))]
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

fn is_etxtbsy(err: &std::io::Error) -> bool {
    err.kind() == std::io::ErrorKind::ExecutableFileBusy || err.raw_os_error() == Some(26)
}

fn spawn_with_etxtbsy_retry(cmd: &mut Command) -> std::io::Result<Child> {
    for attempt in 0..10 {
        match cmd.spawn() {
            Ok(child) => return Ok(child),
            Err(err) if is_etxtbsy(&err) && attempt < 9 => {
                thread::sleep(Duration::from_millis(10));
            }
            Err(err) => return Err(err),
        }
    }
    cmd.spawn()
}

fn output_with_etxtbsy_retry(cmd: &mut Command) -> std::io::Result<std::process::Output> {
    for attempt in 0..10 {
        match cmd.output() {
            Ok(out) => return Ok(out),
            Err(err) if is_etxtbsy(&err) && attempt < 9 => {
                thread::sleep(Duration::from_millis(10));
            }
            Err(err) => return Err(err),
        }
    }
    cmd.output()
}

/// Spawn `emo ui --port 0`, wait up to `timeout` for its authenticated
/// `http://127.0.0.1:<port>/?token=...` stdout line, and return the URL,
/// validated origin, and RAII child guard.
pub fn spawn_emo_ui(
    emo_bin: &Path,
    timeout: Duration,
) -> Result<(String, AllowedOrigin, UiChildGuard), String> {
    let mut ui_cmd = Command::new(emo_bin);
    ui_cmd
        .args(["ui", "--port", "0"])
        .env("PATH", augmented_path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    apply_windows_child_flags(&mut ui_cmd, false);
    let mut child = spawn_with_etxtbsy_retry(&mut ui_cmd)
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
    fn write_executable_script(path: &Path, content: &str) {
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;

        let tmp = path.with_extension("tmp");
        {
            let mut f = File::create(&tmp).expect("create temp script");
            f.write_all(content.as_bytes()).expect("write temp script");
            let mut perms = f.metadata().unwrap().permissions();
            perms.set_mode(0o755);
            f.set_permissions(perms).unwrap();
            let _ = f.sync_all();
        }
        fs::rename(&tmp, path).expect("rename temp script");
    }

    #[cfg(unix)]
    #[test]
    fn spawn_emo_ui_parses_url_and_cleans_up_child() {
        let root = make_temp_dir("spawn-ok");
        let fake_emo = root.join("emo");
        write_executable_script(
            &fake_emo,
            "#!/bin/sh\necho 'http://127.0.0.1:45678/?token=testtoken123'\nexec /bin/sleep 30\n",
        );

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
        let root = make_temp_dir("spawn-timeout");
        let fake_emo = root.join("emo");
        write_executable_script(&fake_emo, "#!/bin/sh\nexec /bin/sleep 30\n");

        let err = spawn_emo_ui(&fake_emo, Duration::from_millis(120))
            .expect_err("silent child should time out");
        assert!(err.contains("timed out"), "unexpected error: {err}");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn desktop_instance_lock_blocks_duplicates_and_releases_on_drop() {
        let root = make_temp_dir("single-instance");
        let first = DesktopInstanceLock::try_acquire(&root)
            .expect("first lock call succeeds")
            .expect("first instance acquires lock");
        let second = DesktopInstanceLock::try_acquire(&root).expect("second lock call succeeds");
        assert!(
            second.is_none(),
            "second instance must not acquire desktop.lock while first holds it"
        );
        drop(first);

        let third = DesktopInstanceLock::try_acquire(&root)
            .expect("third lock call succeeds")
            .expect("lock should be acquirable after first instance drops");
        drop(third);
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn augmented_path_preserves_existing_and_includes_standard_dirs() {
        let home = Path::new("/Users/tester");
        let existing = OsStr::new("/custom/bin:/usr/bin:/opt/homebrew/bin:/usr/bin");
        let augmented = augmented_path_from(Some(existing), Some(home));
        let dirs: Vec<PathBuf> = std::env::split_paths(&augmented).collect();

        assert_eq!(dirs[0], PathBuf::from("/custom/bin"));
        assert_eq!(dirs[1], PathBuf::from("/usr/bin"));
        assert!(dirs.contains(&PathBuf::from("/opt/homebrew/bin")));
        assert!(dirs.contains(&PathBuf::from("/usr/local/bin")));
        assert!(dirs.contains(&PathBuf::from("/Users/tester/.local/bin")));
        assert!(dirs.contains(&PathBuf::from("/Users/tester/.emo/bin")));
        assert_eq!(
            dirs.iter()
                .filter(|d| *d == Path::new("/opt/homebrew/bin"))
                .count(),
            1,
            "duplicate entries must be deduplicated"
        );
        assert_eq!(
            dirs.iter().filter(|d| *d == Path::new("/usr/bin")).count(),
            1
        );

        let from_empty = augmented_path_from(None, Some(home));
        let empty_dirs: Vec<PathBuf> = std::env::split_paths(&from_empty).collect();
        assert!(empty_dirs.contains(&PathBuf::from("/opt/homebrew/bin")));
        assert!(empty_dirs.contains(&PathBuf::from("/usr/local/bin")));
        assert!(empty_dirs.contains(&PathBuf::from("/usr/bin")));
    }

    #[cfg(windows)]
    #[test]
    fn augmented_path_windows_appends_emo_bin_without_duplicates() {
        let home = Path::new(r"C:\Users\tester");
        let existing = OsStr::new(r"C:\Windows\System32;C:\Users\tester\.emo\bin");
        let augmented = augmented_path_from(Some(existing), Some(home));
        let dirs: Vec<PathBuf> = std::env::split_paths(&augmented).collect();
        assert_eq!(dirs[0], PathBuf::from(r"C:\Windows\System32"));
        assert_eq!(
            dirs.iter()
                .filter(|d| *d == Path::new(r"C:\Users\tester\.emo\bin"))
                .count(),
            1
        );

        let appended = augmented_path_from(Some(OsStr::new(r"C:\Windows\System32")), Some(home));
        let appended_dirs: Vec<PathBuf> = std::env::split_paths(&appended).collect();
        assert!(appended_dirs.contains(&PathBuf::from(r"C:\Users\tester\.emo\bin")));
    }

    #[test]
    fn daemon_status_is_running_handles_compact_and_pretty_json() {
        assert!(daemon_status_is_running(
            r#"{"running":true,"pid":69956,"channels":[]}"#
        ));
        assert!(daemon_status_is_running(
            "{\n  \"channels\": [\n    {\n      \"name\": \"feishu\",\n      \"connected\": true\n    }\n  ],\n  \"connected_channels\": 1,\n  \"home\": \"/Users/tester/.emo\",\n  \"pid\": 69956,\n  \"running\": true,\n  \"uptime_ms\": 120\n}\n"
        ));
        assert!(!daemon_status_is_running(
            "{\n  \"channels\": [],\n  \"running\": false,\n  \"pid\": null\n}\n"
        ));
        assert!(!daemon_status_is_running(r#"{"running":false}"#));
        // Nested string literal must not fool top-level `"running"` lookup.
        assert!(!daemon_status_is_running(
            r#"{"note":"\"running\":true","running":false}"#
        ));
        assert!(!daemon_status_is_running(""));
        assert!(!daemon_status_is_running("not-json"));
    }

    #[test]
    fn daemon_start_needs_stale_upgrade_handles_compact_and_pretty_json() {
        assert!(daemon_start_needs_stale_upgrade(
            r#"{"already_running":true,"pid":4242}"#
        ));
        assert!(daemon_start_needs_stale_upgrade(
            "{\n  \"already_running\": true,\n  \"pid\": 4242,\n  \"version\": \"0.2.0\"\n}\n"
        ));
        assert!(daemon_start_needs_stale_upgrade(
            "{\n  \"already_running\": true,\n  \"exe_sha256\": null\n}\n"
        ));
        assert!(daemon_start_needs_stale_upgrade(
            "{\n  \"already_running\": true,\n  \"exe_sha256\": \"\"\n}\n"
        ));
        assert!(!daemon_start_needs_stale_upgrade(
            r#"{"already_running":true,"exe_sha256":"abc123"}"#
        ));
        assert!(!daemon_start_needs_stale_upgrade(
            "{\n  \"already_running\": true,\n  \"exe_sha256\": \"ff81e34655018b56\"\n}\n"
        ));
        assert!(!daemon_start_needs_stale_upgrade(
            "{\n  \"already_running\": false,\n  \"pid\": 4242\n}\n"
        ));
        assert!(!daemon_start_needs_stale_upgrade("not-json"));
    }

    #[cfg(unix)]
    #[test]
    fn ensure_daemon_running_succeeds_with_pretty_printed_daemon_status() {
        let root = make_temp_dir("daemon-pretty-json");
        let marker = root.join("running.pid");
        let fake_emo = root.join("emo");
        let script = format!(
            "#!/bin/sh\nMARKER=\"{}\"\ncase \"$1 $2\" in\n  \"daemon status\")\n    if [ -f \"$MARKER\" ]; then\n      printf '{{\\n  \"running\": true,\\n  \"pid\": 12345,\\n  \"channels\": []\\n}}\\n'\n    else\n      printf '{{\\n  \"running\": false,\\n  \"pid\": null,\\n  \"channels\": []\\n}}\\n'\n    fi\n    ;;\n  \"daemon \")\n    echo \"$$\" > \"$MARKER\"\n    exec /bin/sleep 30\n    ;;\n  *)\n    exit 1\n    ;;\nesac\n",
            marker.display()
        );
        write_executable_script(&fake_emo, &script);

        ensure_daemon_running(&fake_emo).expect("pretty-printed status should report ready");
        assert!(marker.is_file(), "direct child daemon should have started");

        if let Ok(pid_str) = fs::read_to_string(&marker) {
            let pid = pid_str.trim();
            if !pid.is_empty() {
                let _ = Command::new("/bin/kill").args(["-TERM", pid]).status();
            }
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn ensure_daemon_running_upgrades_stale_pretty_already_running_and_accepts_fresh() {
        let root = make_temp_dir("daemon-stale-pretty");
        let marker = root.join("restarted.pid");
        let stopped = root.join("stopped");
        let fake_emo = root.join("emo");
        // Phase 1: already running without exe_sha256 (pretty-printed) -> must stop and respawn.
        let script = format!(
            "#!/bin/sh\nMARKER=\"{}\"\nSTOPPED=\"{}\"\ncase \"$1 $2\" in\n  \"daemon status\")\n    if [ -f \"$MARKER\" ] || [ ! -f \"$STOPPED\" ]; then\n      printf '{{\\n  \"running\": true,\\n  \"pid\": 22222\\n}}\\n'\n    else\n      printf '{{\\n  \"running\": false,\\n  \"pid\": null\\n}}\\n'\n    fi\n    ;;\n  \"daemon start\")\n    printf '{{\\n  \"already_running\": true,\\n  \"pid\": 22222\\n}}\\n'\n    ;;\n  \"daemon stop\")\n    touch \"$STOPPED\"\n    printf '{{\\n  \"stopped\": true\\n}}\\n'\n    ;;\n  \"daemon \")\n    echo \"$$\" > \"$MARKER\"\n    exec /bin/sleep 30\n    ;;\n  *)\n    exit 1\n    ;;\nesac\n",
            marker.display(),
            stopped.display()
        );
        write_executable_script(&fake_emo, &script);

        ensure_daemon_running(&fake_emo).expect("stale pretty-printed daemon should be upgraded");
        assert!(stopped.is_file(), "stale daemon should have been stopped");
        assert!(marker.is_file(), "fresh direct child should have started");

        if let Ok(pid_str) = fs::read_to_string(&marker) {
            let pid = pid_str.trim();
            if !pid.is_empty() {
                let _ = Command::new("/bin/kill").args(["-TERM", pid]).status();
            }
        }

        // Phase 2: already running WITH exe_sha256 (pretty-printed) -> must NOT stop or respawn.
        let fresh_emo = root.join("emo-fresh");
        let fresh_stop = root.join("fresh-stopped");
        let fresh_script = format!(
            "#!/bin/sh\nSTOPPED=\"{}\"\ncase \"$1 $2\" in\n  \"daemon status\")\n    printf '{{\\n  \"running\": true,\\n  \"pid\": 33333\\n}}\\n'\n    ;;\n  \"daemon start\")\n    printf '{{\\n  \"already_running\": true,\\n  \"pid\": 33333,\\n  \"exe_sha256\": \"deadbeef\"\\n}}\\n'\n    ;;\n  \"daemon stop\")\n    touch \"$STOPPED\"\n    exit 1\n    ;;\n  *)\n    exit 1\n    ;;\nesac\n",
            fresh_stop.display()
        );
        write_executable_script(&fresh_emo, &fresh_script);

        ensure_daemon_running(&fresh_emo).expect("fresh pretty-printed daemon should be kept");
        assert!(
            !fresh_stop.exists(),
            "fresh daemon with exe_sha256 must not be stopped"
        );

        let _ = fs::remove_dir_all(&root);
    }
}
