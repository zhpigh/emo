//! Stage 3 Continuous RSI Self-Measurement Engine & Budget Gate (`emo rsi bench`).
//!
//! Runs a real, self-contained local benchmark in a fresh private temp `$EMO_HOME`
//! measuring all 5 product-quality dimensions:
//! 1. `binary_bytes` — bare `emo` executable size on disk
//! 2. `cold_start_p50_ms` & `cold_start_p95_ms` — 15 real `emo --version` runs
//! 3. `idle_daemon_rss_kib` — real spawned `emo daemon` resident set size
//! 4. `batch_5step_ms` — real 5-step `emo batch` IPC latency over one Unix socket
//! 5. `zero_disk_body_ok` — live canary byte-scan + schema audit of `$EMO_HOME` & `facts.db`
//!
//! Fails closed whenever any configured `--budget-*` threshold is exceeded or
//! `zero_disk_body_ok` is false.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use clap::Args;
use emo_core::generate_hex_token;
use emo_daemon::{EmoHome, IpcClient, read_process_rss_kb};
use emo_proto::{Actor, IpcCommand};
use emo_store::FactStore;
use serde::Serialize;
use serde_json::{Value, json};

use crate::scripting::ScriptError;

const COLD_START_RUNS: usize = 15;
const DEFAULT_BUDGET_BINARY_MIB: f64 = 6.0;
const DEFAULT_BUDGET_STARTUP_MS: f64 = 50.0;
const DEFAULT_BUDGET_RSS_MIB: f64 = 32.0;
const DEFAULT_BUDGET_BATCH_MS: f64 = 50.0;

#[derive(Debug, Clone, Args)]
pub struct RsiBenchArgs {
    /// Fail closed if bare `emo` binary exceeds this size in MiB.
    #[arg(long, alias = "max-binary-mib")]
    pub budget_binary_mib: Option<f64>,
    /// Fail closed if `cold_start_p95_ms` exceeds this latency in milliseconds.
    #[arg(long, alias = "max-startup-ms")]
    pub budget_startup_ms: Option<f64>,
    /// Fail closed if idle `emo daemon` RSS exceeds this footprint in MiB.
    #[arg(long, alias = "max-rss-mib")]
    pub budget_rss_mib: Option<f64>,
    /// Fail closed if 5-step `emo batch` IPC latency exceeds this duration in milliseconds.
    #[arg(long, alias = "max-batch-ms")]
    pub budget_batch_ms: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
struct RsiBudgets {
    #[serde(skip_serializing_if = "Option::is_none")]
    binary_mib: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    startup_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rss_mib: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    batch_ms: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
struct RsiBenchReport {
    ok: bool,
    version: &'static str,
    binary_path: String,
    binary_bytes: u64,
    binary_mib: f64,
    cold_start_runs: usize,
    cold_start_p50_ms: f64,
    cold_start_p95_ms: f64,
    idle_daemon_rss_kib: u64,
    idle_daemon_rss_mib: f64,
    batch_5step_ms: f64,
    batch_5step_wall_ms: f64,
    zero_disk_body_ok: bool,
    scanned_files: usize,
    budgets: RsiBudgets,
    violations: Vec<String>,
}

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn create(prefix: &str) -> Result<Self, ScriptError> {
        let dir = std::env::temp_dir().join(format!("{prefix}-{}", generate_hex_token(8)));
        fs::create_dir_all(&dir).map_err(|e| {
            ScriptError::new(
                "io_error",
                format!("failed to create temp benchmark dir {}: {e}", dir.display()),
                1,
            )
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
        }
        Ok(Self(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self(Some(child))
    }

    fn id(&self) -> Option<u32> {
        self.0.as_ref().map(Child::id)
    }

    fn wait_exit(&mut self, timeout: Duration) {
        let Some(ref mut child) = self.0 else {
            return;
        };
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            match child.try_wait() {
                Ok(Some(_)) => {
                    self.0 = None;
                    return;
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(15)),
                Err(_) => break,
            }
        }
        let _ = child.kill();
        let _ = child.wait();
        self.0 = None;
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(ref mut child) = self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Runs the live, self-contained 5-dimension RSI benchmark & budget gate.
pub async fn run_rsi_bench(args: RsiBenchArgs) -> Result<(), ScriptError> {
    let exe_path = std::env::current_exe().map_err(|e| {
        ScriptError::new("io_error", format!("failed to resolve current exe: {e}"), 1)
    })?;
    let exe_canonical = fs::canonicalize(&exe_path).unwrap_or(exe_path);
    let binary_bytes = fs::metadata(&exe_canonical)
        .map_err(|e| {
            ScriptError::new(
                "io_error",
                format!("failed to stat binary {}: {e}", exe_canonical.display()),
                1,
            )
        })?
        .len();
    let binary_mib = round3(binary_bytes as f64 / (1024.0 * 1024.0));

    // Dimension 2: Cold start latency (`emo --version`, 15 real spawns).
    let mut start_samples_ms = Vec::with_capacity(COLD_START_RUNS);
    for _ in 0..COLD_START_RUNS {
        let t0 = Instant::now();
        let status = Command::new(&exe_canonical)
            .arg("--version")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|e| {
                ScriptError::new(
                    "bench_error",
                    format!("failed to spawn emo --version: {e}"),
                    1,
                )
            })?;
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        if !status.success() {
            return Err(ScriptError::new(
                "bench_error",
                format!("emo --version exited with status {status}"),
                1,
            ));
        }
        start_samples_ms.push(elapsed_ms);
    }
    start_samples_ms.sort_by(|a, b| a.total_cmp(b));
    let cold_start_p50_ms = round3(percentile(&start_samples_ms, 50.0));
    let cold_start_p95_ms = round3(percentile(&start_samples_ms, 95.0));

    // Dimension 3: Real spawned `emo daemon` idle RSS inside fresh temp `$EMO_HOME`.
    let temp_dir = TempDirGuard::create("emo-rsi-bench")?;
    let bench_home_path = temp_dir.path().join("home");
    let bench_home = EmoHome::resolve(Some(bench_home_path.clone()));

    let child = Command::new(&exe_canonical)
        .arg("daemon")
        .env("EMO_HOME", &bench_home_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| {
            ScriptError::new("bench_error", format!("failed to spawn emo daemon: {e}"), 1)
        })?;
    let mut daemon_guard = ChildGuard::new(child);

    let client = IpcClient::new(bench_home.clone(), Actor::human());
    let daemon_status = wait_for_daemon_status(&client, Duration::from_secs(5)).await?;
    let daemon_pid = daemon_status
        .get("pid")
        .and_then(Value::as_u64)
        .map(|v| v as u32)
        .or_else(|| daemon_guard.id())
        .unwrap_or(0);
    let idle_daemon_rss_kib = daemon_status
        .get("rss_kb")
        .and_then(Value::as_u64)
        .filter(|&kb| kb > 0)
        .or_else(|| read_process_rss_kb(daemon_pid))
        .unwrap_or(0);
    let idle_daemon_rss_mib = round3(idle_daemon_rss_kib as f64 / 1024.0);

    // Dimension 4: Real 5-step `emo batch` IPC latency over one persistent Unix socket,
    // exercising Stage 2 + Stage 3 + Approval state with live ephemeral body canaries.
    let run_nonce = generate_hex_token(6);
    let canary_outbound = format!("RSI_CANARY_OUTBOUND_{run_nonce}");
    let canary_goal = format!("RSI_CANARY_GOAL_{run_nonce}");
    let canary_step = format!("RSI_CANARY_STEP_{run_nonce}");

    let batch_payload = json!([
        { "cmd": "ping" },
        { "cmd": "list_channels" },
        {
            "cmd": "create_session",
            "channel": "rsi-bench",
            "conversation_id": "conv_rsi_bench",
            "assigned_actor": "ai-bench",
            "assigned_visibility": "source_body"
        },
        {
            "cmd": "prepare_send",
            "channel": "rsi-bench",
            "target": "conv_rsi_bench",
            "session_id": "$prev.session.session_id",
            "text": canary_outbound
        },
        {
            "cmd": "create_goal",
            "description": canary_goal,
            "channel": "rsi-bench",
            "target": "conv_rsi_bench",
            "steps": [
                {
                    "step_id": "bench-step-1",
                    "depends_on": [],
                    "required_capabilities": ["bench"],
                    "outbound_delivery": false,
                    "input": canary_step
                }
            ],
            "auto_dispatch": false
        }
    ]);
    let batch_json = serde_json::to_string(&batch_payload)
        .map_err(|e| ScriptError::new("serialize_error", e.to_string(), 1))?;

    let wall_t0 = Instant::now();
    let mut batch_child = Command::new(&exe_canonical)
        .arg("batch")
        .env("EMO_HOME", &bench_home_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            ScriptError::new("bench_error", format!("failed to spawn emo batch: {e}"), 1)
        })?;
    if let Some(mut stdin) = batch_child.stdin.take() {
        stdin.write_all(batch_json.as_bytes()).map_err(|e| {
            ScriptError::new("io_error", format!("failed to write batch stdin: {e}"), 1)
        })?;
    }
    let batch_output = batch_child.wait_with_output().map_err(|e| {
        ScriptError::new(
            "bench_error",
            format!("failed waiting for emo batch: {e}"),
            1,
        )
    })?;
    let batch_5step_wall_ms = round3(wall_t0.elapsed().as_secs_f64() * 1000.0);

    if !batch_output.status.success() {
        let stderr = String::from_utf8_lossy(&batch_output.stderr);
        return Err(ScriptError::new(
            "bench_error",
            format!(
                "5-step emo batch failed (status {}): {}",
                batch_output.status,
                stderr.trim()
            ),
            1,
        ));
    }
    let batch_report: Value = serde_json::from_slice(&batch_output.stdout).map_err(|e| {
        ScriptError::new(
            "bench_error",
            format!("invalid JSON from emo batch: {e}"),
            1,
        )
    })?;
    if batch_report["ok"] != json!(true)
        || batch_report["connection_reused"] != json!(true)
        || batch_report["executed_steps"] != json!(5)
    {
        return Err(ScriptError::new(
            "bench_error",
            "5-step emo batch did not complete all 5 steps over a reused socket",
            1,
        ));
    }
    let batch_5step_ms = round3(
        batch_report["elapsed_ms"]
            .as_f64()
            .unwrap_or(batch_5step_wall_ms),
    );

    // Gracefully stop daemon so SQLite flushes & closes cleanly before on-disk canary scan.
    let _ = client.call(IpcCommand::Shutdown).await;
    daemon_guard.wait_exit(Duration::from_secs(3));

    // Dimension 5: Live zero-disk-body canary byte-scan + schema check on `$EMO_HOME` / `facts.db`.
    let db_path = bench_home.facts_db_path();
    let mut facts_verified = false;
    if db_path.is_file()
        && let Ok(store) = FactStore::open(&db_path)
    {
        let _ = store.checkpoint_truncate();
        let schema_clean = verify_store_schema_zero_body(&store);
        let has_metadata = store.count_goal_facts().unwrap_or(0) >= 1
            && store.count_roster_facts().unwrap_or(0) >= 1;
        facts_verified = schema_clean && has_metadata;
    }

    let canaries = [
        canary_outbound.as_bytes(),
        canary_goal.as_bytes(),
        canary_step.as_bytes(),
    ];
    let (scanned_files, canary_hits) = scan_dir_for_canaries(&bench_home_path, &canaries)?;
    let zero_disk_body_ok = facts_verified && scanned_files > 0 && canary_hits == 0;

    // Evaluate fail-closed budget gates.
    let mut violations = Vec::new();
    if !zero_disk_body_ok {
        violations.push(format!(
            "zero_disk_body_ok violated (facts_verified={facts_verified}, scanned_files={scanned_files}, canary_hits={canary_hits})"
        ));
    }
    if let Some(max_mib) = args.budget_binary_mib
        && binary_mib > max_mib
    {
        violations.push(format!(
            "binary_mib {binary_mib:.3} exceeds budget {max_mib:.3} MiB"
        ));
    }
    if let Some(max_ms) = args.budget_startup_ms
        && cold_start_p95_ms > max_ms
    {
        violations.push(format!(
            "cold_start_p95_ms {cold_start_p95_ms:.3} exceeds budget {max_ms:.3} ms"
        ));
    }
    if let Some(max_rss_mib) = args.budget_rss_mib
        && idle_daemon_rss_mib > max_rss_mib
    {
        violations.push(format!(
            "idle_daemon_rss_mib {idle_daemon_rss_mib:.3} exceeds budget {max_rss_mib:.3} MiB"
        ));
    }
    if let Some(max_batch_ms) = args.budget_batch_ms
        && batch_5step_ms > max_batch_ms
    {
        violations.push(format!(
            "batch_5step_ms {batch_5step_ms:.3} exceeds budget {max_batch_ms:.3} ms"
        ));
    }

    let ok = violations.is_empty();
    let report = RsiBenchReport {
        ok,
        version: env!("CARGO_PKG_VERSION"),
        binary_path: exe_canonical.display().to_string(),
        binary_bytes,
        binary_mib,
        cold_start_runs: COLD_START_RUNS,
        cold_start_p50_ms,
        cold_start_p95_ms,
        idle_daemon_rss_kib,
        idle_daemon_rss_mib,
        batch_5step_ms,
        batch_5step_wall_ms,
        zero_disk_body_ok,
        scanned_files,
        budgets: RsiBudgets {
            binary_mib: args.budget_binary_mib,
            startup_ms: args.budget_startup_ms,
            rss_mib: args.budget_rss_mib,
            batch_ms: args.budget_batch_ms,
        },
        violations,
    };

    let out = serde_json::to_string_pretty(&report)
        .map_err(|e| ScriptError::new("serialize_error", e.to_string(), 1))?;
    println!("{out}");

    if ok {
        Ok(())
    } else {
        Err(ScriptError {
            code: "rsi_budget_exceeded".into(),
            message: format!(
                "RSI benchmark failed {} budget check(s)",
                report.violations.len()
            ),
            exit_code: 5,
            already_printed: true,
        })
    }
}

/// Collects live, non-blocking RSI health metrics for `emo ui` (`/api/state` & `/api/rsi`).
pub fn collect_live_rsi_health(home: &EmoHome, daemon_status: &Value) -> Value {
    let binary_bytes = std::env::current_exe()
        .ok()
        .and_then(|p| fs::canonicalize(&p).ok().or(Some(p)))
        .and_then(|p| fs::metadata(p).ok())
        .map(|m| m.len())
        .unwrap_or(0);
    let binary_mib = round3(binary_bytes as f64 / (1024.0 * 1024.0));

    let daemon_rss_kib = daemon_status
        .get("rss_kb")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let daemon_rss_mib = round3(daemon_rss_kib as f64 / 1024.0);

    let db_path = home.facts_db_path();
    let (zero_disk_body_ok, disk_body_columns) = if db_path.is_file() {
        match FactStore::open_read_only(&db_path) {
            Ok(store) => {
                let bad_cols = count_forbidden_body_columns(&store);
                (bad_cols == 0, bad_cols)
            }
            Err(_) => (false, 0),
        }
    } else {
        (true, 0)
    };

    json!({
        "binary_bytes": binary_bytes,
        "binary_mib": binary_mib,
        "daemon_rss_kib": daemon_rss_kib,
        "daemon_rss_mib": daemon_rss_mib,
        "zero_disk_body_ok": zero_disk_body_ok,
        "disk_body_columns": disk_body_columns,
        "budgets": {
            "binary_mib": DEFAULT_BUDGET_BINARY_MIB,
            "startup_ms": DEFAULT_BUDGET_STARTUP_MS,
            "rss_mib": DEFAULT_BUDGET_RSS_MIB,
            "batch_ms": DEFAULT_BUDGET_BATCH_MS
        }
    })
}

async fn wait_for_daemon_status(
    client: &IpcClient,
    timeout: Duration,
) -> Result<Value, ScriptError> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(status) = client.call(IpcCommand::DaemonStatus).await {
            return Ok(status);
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    Err(ScriptError::new(
        "bench_error",
        "timed out waiting for benchmark emo daemon to become ready",
        4,
    ))
}

fn verify_store_schema_zero_body(store: &FactStore) -> bool {
    match store.schema_tables() {
        Ok(tables) if !tables.is_empty() => count_forbidden_body_columns(store) == 0,
        _ => false,
    }
}

fn count_forbidden_body_columns(store: &FactStore) -> usize {
    let Ok(tables) = store.schema_tables() else {
        return 0;
    };
    let mut bad = 0usize;
    for table in tables {
        for (col, _) in table.columns {
            let lower = col.to_ascii_lowercase();
            if lower == "body_sha256" || lower == "body_bytes" {
                continue;
            }
            if [
                "body",
                "text",
                "content",
                "payload",
                "plaintext",
                "transcript",
                "summary",
                "prompt",
                "note",
                "secret",
            ]
            .iter()
            .any(|forbidden| lower.contains(forbidden))
            {
                bad += 1;
            }
        }
    }
    bad
}

fn scan_dir_for_canaries(dir: &Path, canaries: &[&[u8]]) -> Result<(usize, usize), ScriptError> {
    let mut files = 0usize;
    let mut hits = 0usize;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(cur) = stack.pop() {
        let entries = fs::read_dir(&cur).map_err(|e| {
            ScriptError::new(
                "io_error",
                format!("failed to scan {}: {e}", cur.display()),
                1,
            )
        })?;
        for entry in entries {
            let entry = entry.map_err(|e| ScriptError::new("io_error", e.to_string(), 1))?;
            let path = entry.path();
            let meta = fs::symlink_metadata(&path)
                .map_err(|e| ScriptError::new("io_error", e.to_string(), 1))?;
            if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file() {
                files += 1;
                let bytes =
                    fs::read(&path).map_err(|e| ScriptError::new("io_error", e.to_string(), 1))?;
                for canary in canaries {
                    if !canary.is_empty() && bytes.windows(canary.len()).any(|w| w == *canary) {
                        hits += 1;
                    }
                }
            }
        }
    }
    Ok((files, hits))
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    if sorted.len() == 1 {
        return sorted[0];
    }
    let rank = (p / 100.0) * (sorted.len() - 1) as f64;
    let lo = rank.floor() as usize;
    let hi = rank.ceil() as usize;
    if lo == hi {
        sorted[lo]
    } else {
        let frac = rank - lo as f64;
        sorted[lo] * (1.0 - frac) + sorted[hi] * frac
    }
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentile_computes_exact_p50_and_p95() {
        let samples: Vec<f64> = (1..=15).map(|n| n as f64).collect();
        assert_eq!(percentile(&samples, 50.0), 8.0);
        let p95 = percentile(&samples, 95.0);
        assert!((p95 - 14.3).abs() < 1e-6);
    }

    #[test]
    fn schema_audit_passes_metadata_only_fact_store() {
        let store = FactStore::open_in_memory().unwrap();
        assert!(verify_store_schema_zero_body(&store));
        assert_eq!(count_forbidden_body_columns(&store), 0);
    }
}
