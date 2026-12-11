//! AI Custom-Script Control layer:
//! - `emo batch`: collapse N dependent IPC commands into one process & one persistent
//!   Unix-socket connection with `$steps.<idx>.<path>` and `$prev.<path>` interpolation.
//! - `emo rpc`: streaming NDJSON stdio <-> daemon Unix socket bridge with automatic
//!   capability auth and strict server-side `--actor` (`ActorKind::Agent`) enforcement.

use std::fs;
use std::io::Read;
use std::path::PathBuf;
use std::time::Instant;

use emo_daemon::{DaemonError, EmoHome, IpcSession};
use emo_proto::{Actor, ActorKind, IpcCommand, IpcResponse, MAX_FRAME_BYTES};
use serde::Serialize;
use serde_json::{Map, Value};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader};

const MAX_BATCH_STEPS: usize = 1000;

/// Structured CLI error carrying machine-readable code and POSIX exit code.
#[derive(Debug, Clone)]
pub struct ScriptError {
    pub code: String,
    pub message: String,
    pub exit_code: u8,
    pub already_printed: bool,
}

impl ScriptError {
    pub fn new(code: impl Into<String>, message: impl Into<String>, exit_code: u8) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            exit_code,
            already_printed: false,
        }
    }

    pub fn from_daemon(err: DaemonError) -> Self {
        match err {
            DaemonError::NotRunning(p) => Self::new(
                "not_running",
                format!("daemon is not running (socket not found at {p})"),
                4,
            ),
            DaemonError::Unauthorized => Self::new(
                "unauthorized",
                "unauthorized IPC request (missing or invalid daemon token)",
                3,
            ),
            DaemonError::Ipc { code, message } => {
                let exit_code = exit_code_for_error_code(&code);
                Self::new(code, message, exit_code)
            }
            other => Self::new("daemon_error", other.to_string(), 1),
        }
    }
}

pub fn exit_code_for_error_code(code: &str) -> u8 {
    match code {
        "invalid_input" | "invalid_request" | "invalid_command" | "interpolation_error" => 2,
        "forbidden" | "unauthorized" | "manual_only" => 3,
        "not_running" => 4,
        "approval_replayed"
        | "approval_expired"
        | "approval_rejected"
        | "approval_binding_mismatch"
        | "revision_conflict"
        | "invalid_transition"
        | "circuit_broken"
        | "no_eligible_actor" => 5,
        _ => 1,
    }
}

/// Produce AI-actionable `(reason, next_action)` guidance for any structured error code.
/// Keeps agents from guessing or wasting tokens when prerequisites are missing.
pub fn error_guidance(code: &str, message: &str) -> (String, String) {
    let lower = message.to_ascii_lowercase();
    match code {
        "not_running" => (
            "emo daemon is not running or its local Unix socket is unavailable.".to_string(),
            "Run `emo daemon start` or launch `~/Applications/emo.app`, then retry.".to_string(),
        ),
        "unauthorized" => (
            "Local IPC capability token is missing, stale, or unauthorized.".to_string(),
            "Verify EMO_HOME directory permissions (0700) or restart `emo daemon`.".to_string(),
        ),
        "manual_only" => (
            "The target conversation/contact is configured as `manual_only` (AI sending disabled)."
                .to_string(),
            "Ask the human owner to reply manually or update the target responder policy in emo.app."
                .to_string(),
        ),
        "forbidden" => {
            if lower.contains("approve") {
                (
                    "Outbound send approval is strictly human-only; AI actors cannot self-approve."
                        .to_string(),
                    "Stage the draft via `prepare_send` and wait for the human owner to approve in emo.app Approvals or `emo approve <id>`."
                        .to_string(),
                )
            } else if lower.contains("human") {
                (
                    "Reserved actor identity `human` cannot be claimed by an AI agent.".to_string(),
                    "Pass your own logical agent `--actor <id>` (e.g. `claude-code`, `codex`, `antigravity`)."
                        .to_string(),
                )
            } else if lower.contains("visibility") || lower.contains("authorization") {
                (
                    "This AI actor does not currently have an active session or takeover grant on the target conversation."
                        .to_string(),
                    "Call `takeover_conversation` for this channel/conversation (or pass an assigned `session_id`) before calling `prepare_send`."
                        .to_string(),
                )
            } else {
                (
                    format!("Action is forbidden for this actor: {message}"),
                    "Inspect actor permissions via `emo status --json` or ask the human owner to grant access in emo.app."
                        .to_string(),
                )
            }
        }
        "circuit_broken" => (
            "Anti-loop circuit breaker tripped (auto-reply rate limit or AI-to-AI hop limit exceeded)."
                .to_string(),
            "Pause automated replies until the 60s cooldown expires, or hand off to human review in emo.app Approvals."
                .to_string(),
        ),
        "approval_required" | "requires_approval" => (
            "This outbound or privileged action requires explicit human confirmation.".to_string(),
            "Stage via `prepare_send` and check outcome with `list_approvals` once the human owner confirms in emo.app."
                .to_string(),
        ),
        "channel_not_found" | "plugin_not_found" | "not_connected" | "channel_disconnected" => (
            format!("Channel is not installed, enabled, or connected: {message}"),
            "Run `emo channels --json` to inspect channel states and enable or authenticate the channel in emo.app Settings -> 渠道连接."
                .to_string(),
        ),
        "permission_denied" | "screen_recording_required" | "accessibility_required" => (
            format!("Missing required macOS system permission: {message}"),
            "Open emo.app Settings -> 通用与权限 to grant Screen Recording / Accessibility permission and restart emo."
                .to_string(),
        ),
        "no_eligible_actor" => (
            "No eligible online AI actor or default AI harness is configured for dispatch."
                .to_string(),
            "Register an actor via `register_actor` or configure a default AI in emo.app Settings -> 默认 AI 接管."
                .to_string(),
        ),
        "revision_conflict" | "invalid_transition" | "conflict" => (
            format!("State conflict with a concurrent update or invalid transition: {message}"),
            "Refresh the latest state via `list_sessions` / `list_goals` and retry with the updated revision."
                .to_string(),
        ),
        "approval_replayed"
        | "approval_expired"
        | "approval_rejected"
        | "approval_binding_mismatch" => (
            format!("Approval token is no longer usable: {message}"),
            "Inspect `list_approvals` and call `prepare_send` to stage a fresh approval if still needed."
                .to_string(),
        ),
        "unknown_tool" => (
            format!("Requested MCP tool does not exist: {message}"),
            "Call MCP `tools/list` or `emo schema` to inspect available tools and arguments."
                .to_string(),
        ),
        "invalid_input" | "invalid_request" | "invalid_command" | "interpolation_error" => (
            format!("Invalid arguments or malformed request: {message}"),
            "Run `emo schema` or check the tool's `inputSchema` for required fields and valid enum values."
                .to_string(),
        ),
        _ => {
            if lower.contains("screen recording") || lower.contains("屏幕录制") {
                (
                    format!("Desktop channel requires macOS Screen Recording permission: {message}"),
                    "Grant Screen Recording permission in emo.app Settings -> 通用与权限 and restart emo."
                        .to_string(),
                )
            } else if lower.contains("accessibility") || lower.contains("辅助功能") {
                (
                    format!("Action requires macOS Accessibility permission: {message}"),
                    "Grant Accessibility permission in emo.app Settings -> 通用与权限 and retry."
                        .to_string(),
                )
            } else if lower.contains("not connected")
                || lower.contains("not enabled")
                || lower.contains("unknown channel")
                || lower.contains("no plugin")
                || lower.contains("not found")
            {
                (
                    format!("Requested channel or target is unavailable: {message}"),
                    "Run `emo channels --json` and `emo conversations --json` to verify available channels and conversation IDs."
                        .to_string(),
                )
            } else if lower.contains("approval") || lower.contains("require_approval") {
                (
                    format!("Action is gated behind explicit human approval: {message}"),
                    "Wait for the human owner to approve in emo.app Approvals or check status with `emo approvals --json`."
                        .to_string(),
                )
            } else if lower.contains("visibility") || lower.contains("authorization") {
                (
                    "This AI actor does not currently have an active session or takeover grant on the target conversation."
                        .to_string(),
                    "Call `takeover_conversation` for this channel/conversation (or pass an assigned `session_id`) before calling `prepare_send`."
                        .to_string(),
                )
            } else {
                (
                    message.to_string(),
                    "Run `emo status --json` or `emo doctor` to verify daemon, channel, and plugin health."
                        .to_string(),
                )
            }
        }
    }
}

/// Validates an `--actor` identifier for an AI agent caller.
/// Always produces `ActorKind::Agent` and refuses reserved `"human"` identity.
pub fn validate_agent_actor_id(raw: &str) -> Result<Actor, ScriptError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ScriptError::new(
            "invalid_input",
            "actor id must not be empty",
            2,
        ));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(ScriptError::new(
            "invalid_input",
            "actor id must not contain control characters",
            2,
        ));
    }
    if trimmed.eq_ignore_ascii_case("human") {
        return Err(ScriptError::new(
            "forbidden",
            "reserved actor id `human` cannot be used by an agent caller",
            3,
        ));
    }
    Ok(Actor::agent(trimmed))
}

#[derive(Debug, Clone, Serialize)]
struct BatchStepReport {
    index: usize,
    cmd: String,
    ok: bool,
    elapsed_us: u64,
    elapsed_ms: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error_message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    next_action: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct BatchReport {
    ok: bool,
    actor: String,
    actor_kind: ActorKind,
    connection_reused: bool,
    total_steps: usize,
    executed_steps: usize,
    succeeded_steps: usize,
    failed_steps: usize,
    elapsed_us: u64,
    elapsed_ms: f64,
    steps: Vec<BatchStepReport>,
}

pub async fn run_batch(
    home: EmoHome,
    file: Option<PathBuf>,
    actor_opt: Option<String>,
    continue_on_error: bool,
) -> Result<(), ScriptError> {
    let actor = match actor_opt {
        Some(id) => validate_agent_actor_id(&id)?,
        None => Actor::human(),
    };

    let raw_input = match file {
        Some(path) => fs::read_to_string(&path).map_err(|e| {
            ScriptError::new(
                "invalid_input",
                format!("failed to read batch file {}: {e}", path.display()),
                2,
            )
        })?,
        None => {
            let mut buf = String::new();
            std::io::stdin().read_to_string(&mut buf).map_err(|e| {
                ScriptError::new("io_error", format!("failed to read stdin: {e}"), 1)
            })?;
            buf
        }
    };

    let raw_steps = parse_batch_steps(&raw_input)?;
    let total_steps = raw_steps.len();

    let total_start = Instant::now();
    let mut session = IpcSession::connect(&home, actor.clone())
        .await
        .map_err(ScriptError::from_daemon)?;

    let mut prior_outputs: Vec<Option<Value>> = Vec::with_capacity(total_steps);
    let mut step_reports: Vec<BatchStepReport> = Vec::with_capacity(total_steps);
    let mut succeeded_steps = 0usize;
    let mut failed_steps = 0usize;
    let mut first_error_code: Option<String> = None;

    for (index, raw_step) in raw_steps.into_iter().enumerate() {
        let step_start = Instant::now();
        let cmd_label = raw_step
            .get("cmd")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string();

        let interpolated = match interpolate_value(&raw_step, &prior_outputs) {
            Ok(v) => v,
            Err(msg) => {
                let elapsed_us = step_start.elapsed().as_micros() as u64;
                failed_steps += 1;
                if first_error_code.is_none() {
                    first_error_code = Some("interpolation_error".into());
                }
                prior_outputs.push(None);
                let (reason, next_action) = error_guidance("interpolation_error", &msg);
                step_reports.push(BatchStepReport {
                    index,
                    cmd: cmd_label,
                    ok: false,
                    elapsed_us,
                    elapsed_ms: elapsed_us as f64 / 1000.0,
                    data: None,
                    error_code: Some("interpolation_error".into()),
                    error_message: Some(msg),
                    reason: Some(reason),
                    next_action: Some(next_action),
                });
                if !continue_on_error {
                    break;
                }
                continue;
            }
        };

        let command: IpcCommand = match serde_json::from_value(interpolated) {
            Ok(c) => c,
            Err(err) => {
                let elapsed_us = step_start.elapsed().as_micros() as u64;
                failed_steps += 1;
                if first_error_code.is_none() {
                    first_error_code = Some("invalid_command".into());
                }
                prior_outputs.push(None);
                let msg = format!("invalid IpcCommand at step {index}: {err}");
                let (reason, next_action) = error_guidance("invalid_command", &msg);
                step_reports.push(BatchStepReport {
                    index,
                    cmd: cmd_label,
                    ok: false,
                    elapsed_us,
                    elapsed_ms: elapsed_us as f64 / 1000.0,
                    data: None,
                    error_code: Some("invalid_command".into()),
                    error_message: Some(msg),
                    reason: Some(reason),
                    next_action: Some(next_action),
                });
                if !continue_on_error {
                    break;
                }
                continue;
            }
        };

        // Hard boundary: outbound send approval and privileged action approval can never be automated inside a batch.
        if matches!(
            command,
            IpcCommand::ApproveSend { .. } | IpcCommand::InvokePluginAction { approved: true, .. }
        ) {
            let elapsed_us = step_start.elapsed().as_micros() as u64;
            failed_steps += 1;
            if first_error_code.is_none() {
                first_error_code = Some("forbidden".into());
            }
            prior_outputs.push(None);
            let msg = "approve_send cannot be executed in emo batch; explicit human approval via `emo approve` or `emo ui` is required".to_string();
            let (reason, next_action) = error_guidance("forbidden", &msg);
            step_reports.push(BatchStepReport {
                index,
                cmd: cmd_label,
                ok: false,
                elapsed_us,
                elapsed_ms: elapsed_us as f64 / 1000.0,
                data: None,
                error_code: Some("forbidden".into()),
                error_message: Some(msg),
                reason: Some(reason),
                next_action: Some(next_action),
            });
            if !continue_on_error {
                break;
            }
            continue;
        }

        let resp = session
            .send_raw(Some(format!("batch_{index}")), command)
            .await
            .map_err(ScriptError::from_daemon)?;

        let elapsed_us = step_start.elapsed().as_micros() as u64;
        if resp.ok {
            let data = resp.data.unwrap_or(Value::Null);
            succeeded_steps += 1;
            prior_outputs.push(Some(data.clone()));
            step_reports.push(BatchStepReport {
                index,
                cmd: cmd_label,
                ok: true,
                elapsed_us,
                elapsed_ms: elapsed_us as f64 / 1000.0,
                data: Some(data),
                error_code: None,
                error_message: None,
                reason: None,
                next_action: None,
            });
        } else {
            let code = resp.error_code.unwrap_or_else(|| "unknown".into());
            let message = resp
                .error_message
                .unwrap_or_else(|| "IPC command failed".into());
            let (reason, next_action) = error_guidance(&code, &message);
            failed_steps += 1;
            if first_error_code.is_none() {
                first_error_code = Some(code.clone());
            }
            prior_outputs.push(None);
            step_reports.push(BatchStepReport {
                index,
                cmd: cmd_label,
                ok: false,
                elapsed_us,
                elapsed_ms: elapsed_us as f64 / 1000.0,
                data: None,
                error_code: Some(code),
                error_message: Some(message),
                reason: Some(reason),
                next_action: Some(next_action),
            });
            if !continue_on_error {
                break;
            }
        }
    }

    let total_elapsed_us = total_start.elapsed().as_micros() as u64;
    let report = BatchReport {
        ok: failed_steps == 0,
        actor: actor.id,
        actor_kind: actor.kind,
        connection_reused: true,
        total_steps,
        executed_steps: step_reports.len(),
        succeeded_steps,
        failed_steps,
        elapsed_us: total_elapsed_us,
        elapsed_ms: total_elapsed_us as f64 / 1000.0,
        steps: step_reports,
    };

    let text = serde_json::to_string_pretty(&report)
        .map_err(|e| ScriptError::new("serialize_error", e.to_string(), 1))?;
    println!("{text}");

    if failed_steps == 0 {
        Ok(())
    } else {
        let code = first_error_code.unwrap_or_else(|| "batch_failed".into());
        let exit_code = exit_code_for_error_code(&code);
        Err(ScriptError {
            code,
            message: format!("{failed_steps} batch step(s) failed"),
            exit_code,
            already_printed: true,
        })
    }
}

pub async fn run_rpc(home: EmoHome, actor_id: String) -> Result<(), ScriptError> {
    // Hard boundary: `emo rpc` always binds a non-human Agent actor enforced server-side.
    let actor = validate_agent_actor_id(&actor_id)?;
    let mut session = IpcSession::connect(&home, actor)
        .await
        .map_err(ScriptError::from_daemon)?;

    let mut reader = BufReader::new(tokio::io::stdin());
    let mut stdout = tokio::io::stdout();
    let mut buf = Vec::new();
    let mut seq: u64 = 0;

    loop {
        buf.clear();
        let n = read_bounded_stdin_line(&mut reader, &mut buf, MAX_FRAME_BYTES)
            .await
            .map_err(|e| ScriptError::new("io_error", e, 1))?;
        if n == 0 {
            break;
        }
        if buf.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        seq += 1;
        let default_req_id = format!("rpc_{seq}");

        let response = match serde_json::from_slice::<Value>(&buf) {
            Ok(val) => {
                let req_id = val
                    .get("request_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
                    .unwrap_or(default_req_id);
                match serde_json::from_value::<IpcCommand>(val) {
                    Ok(cmd) => session
                        .send_raw(Some(req_id), cmd)
                        .await
                        .map_err(ScriptError::from_daemon)?,
                    Err(_) => {
                        // Never echo raw stdin frame (may contain message body).
                        IpcResponse::err(
                            req_id,
                            "invalid_command",
                            "malformed or unknown IpcCommand JSON",
                        )
                    }
                }
            }
            Err(_) => {
                // Never echo raw stdin frame (may contain message body).
                IpcResponse::err(default_req_id, "invalid_request", "malformed JSON frame")
            }
        };

        let mut encoded = serde_json::to_vec(&response)
            .map_err(|e| ScriptError::new("serialize_error", e.to_string(), 1))?;
        encoded.push(b'\n');
        stdout
            .write_all(&encoded)
            .await
            .map_err(|e| ScriptError::new("io_error", format!("stdout write failed: {e}"), 1))?;
        stdout
            .flush()
            .await
            .map_err(|e| ScriptError::new("io_error", format!("stdout flush failed: {e}"), 1))?;
    }

    Ok(())
}

async fn read_bounded_stdin_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> Result<usize, String> {
    let mut total = 0usize;
    loop {
        let available = reader
            .fill_buf()
            .await
            .map_err(|e| format!("stdin read failed: {e}"))?;
        if available.is_empty() {
            return Ok(total);
        }
        let (consume, done) = match available.iter().position(|&b| b == b'\n') {
            Some(pos) => (pos + 1, true),
            None => (available.len(), false),
        };
        if total + consume > max_bytes {
            return Err(format!("stdin frame exceeds {max_bytes} byte limit"));
        }
        buf.extend_from_slice(&available[..consume]);
        reader.consume(consume);
        total += consume;
        if done {
            return Ok(total);
        }
    }
}

pub fn parse_batch_steps(raw: &str) -> Result<Vec<Value>, ScriptError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ScriptError::new("invalid_input", "batch input is empty", 2));
    }

    let steps = if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
        match val {
            Value::Array(arr) => arr,
            Value::Object(map) => {
                if !map.contains_key("cmd")
                    && let Some(Value::Array(arr)) = map.get("steps")
                {
                    arr.clone()
                } else {
                    vec![Value::Object(map)]
                }
            }
            _ => {
                return Err(ScriptError::new(
                    "invalid_input",
                    "batch input must be a JSON array or NDJSON of command objects",
                    2,
                ));
            }
        }
    } else {
        // Parse as NDJSON (one JSON object per non-empty line).
        let mut arr = Vec::new();
        for (line_idx, line) in trimmed.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let val: Value = serde_json::from_str(line).map_err(|_| {
                ScriptError::new(
                    "invalid_input",
                    format!("invalid JSON on NDJSON line {}", line_idx + 1),
                    2,
                )
            })?;
            arr.push(val);
        }
        arr
    };

    if steps.is_empty() {
        return Err(ScriptError::new(
            "invalid_input",
            "batch input contains zero steps",
            2,
        ));
    }
    if steps.len() > MAX_BATCH_STEPS {
        return Err(ScriptError::new(
            "invalid_input",
            format!("batch exceeds maximum of {MAX_BATCH_STEPS} steps"),
            2,
        ));
    }
    for (idx, step) in steps.iter().enumerate() {
        if !step.is_object() {
            return Err(ScriptError::new(
                "invalid_input",
                format!("batch step {idx} must be a JSON object"),
                2,
            ));
        }
    }
    Ok(steps)
}

pub fn interpolate_value(val: &Value, prior_outputs: &[Option<Value>]) -> Result<Value, String> {
    match val {
        Value::String(s) => interpolate_string(s, prior_outputs),
        Value::Array(arr) => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                out.push(interpolate_value(item, prior_outputs)?);
            }
            Ok(Value::Array(out))
        }
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (k, v) in map {
                out.insert(k.clone(), interpolate_value(v, prior_outputs)?);
            }
            Ok(Value::Object(out))
        }
        other => Ok(other.clone()),
    }
}

fn interpolate_string(s: &str, prior_outputs: &[Option<Value>]) -> Result<Value, String> {
    // Fast path: whole-value typed substitution preserves integers, booleans, objects, etc.
    if let Some(expr) = exact_reference_expr(s) {
        let resolved = resolve_reference(expr, prior_outputs)?;
        return Ok(resolved.clone());
    }

    if !s.contains('$') {
        return Ok(Value::String(s.to_string()));
    }

    // Embedded interpolation inside a larger string.
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0usize;

    while i < bytes.len() {
        if bytes[i] == b'$' {
            let rest = &s[i + 1..];
            if rest.starts_with("{steps.")
                || rest.starts_with("{prev.")
                || rest.starts_with("{prev}")
            {
                if let Some(end_brace) = rest.find('}') {
                    let expr = &rest[1..end_brace];
                    let resolved = resolve_reference(expr, prior_outputs)?;
                    push_value_as_str(&mut out, resolved);
                    i += 1 + end_brace + 1;
                    continue;
                }
                return Err("unclosed `${...}` interpolation expression".to_string());
            }
            if rest.starts_with("steps.") || rest.starts_with("prev.") {
                let mut end = 0usize;
                for (offset, ch) in rest.char_indices() {
                    if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.' | '[' | ']') {
                        end = offset + ch.len_utf8();
                    } else {
                        break;
                    }
                }
                let mut expr = &rest[..end];
                // Do not swallow trailing sentence punctuation like `.`
                while expr.ends_with('.') {
                    expr = &expr[..expr.len() - 1];
                }
                if !expr.is_empty() {
                    let resolved = resolve_reference(expr, prior_outputs)?;
                    push_value_as_str(&mut out, resolved);
                    i += 1 + expr.len();
                    continue;
                }
            }
        }
        let ch = s[i..].chars().next().expect("valid UTF-8 char");
        out.push(ch);
        i += ch.len_utf8();
    }

    Ok(Value::String(out))
}

fn exact_reference_expr(s: &str) -> Option<&str> {
    if let Some(inner) = s.strip_prefix("${").and_then(|r| r.strip_suffix('}')) {
        if (inner.starts_with("steps.") || inner.starts_with("prev.") || inner == "prev")
            && !inner.contains(['{', '}', '$'])
        {
            return Some(inner);
        }
        return None;
    }
    if let Some(inner) = s.strip_prefix('$')
        && (inner.starts_with("steps.") || inner.starts_with("prev.") || inner == "prev")
        && inner
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '[' | ']'))
        && !inner.ends_with('.')
    {
        return Some(inner);
    }
    None
}

fn push_value_as_str(out: &mut String, value: &Value) {
    match value {
        Value::String(s) => out.push_str(s),
        Value::Number(n) => out.push_str(&n.to_string()),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Null => out.push_str("null"),
        other => out.push_str(&other.to_string()),
    }
}

fn resolve_reference<'a>(
    expr: &str,
    prior_outputs: &'a [Option<Value>],
) -> Result<&'a Value, String> {
    let (step_idx, path_str) = if expr == "prev" {
        if prior_outputs.is_empty() {
            return Err("cannot resolve `$prev` in step 0".to_string());
        }
        (prior_outputs.len() - 1, "")
    } else if let Some(rest) = expr.strip_prefix("prev.") {
        if prior_outputs.is_empty() {
            return Err(format!("cannot resolve `${expr}` in step 0"));
        }
        (prior_outputs.len() - 1, rest)
    } else if let Some(rest) = expr.strip_prefix("steps.") {
        let split_pos = rest.find(['.', '[']).unwrap_or(rest.len());
        let idx_str = &rest[..split_pos];
        let idx: usize = idx_str
            .parse()
            .map_err(|_| format!("invalid step index in `${expr}`"))?;
        if idx >= prior_outputs.len() {
            return Err(format!(
                "step index {idx} in `${expr}` is not yet available (current step is {})",
                prior_outputs.len()
            ));
        }
        let remainder = if split_pos < rest.len() {
            let tail = &rest[split_pos..];
            tail.strip_prefix('.').unwrap_or(tail)
        } else {
            ""
        };
        (idx, remainder)
    } else {
        return Err(format!("unsupported interpolation reference `${expr}`"));
    };

    let root = prior_outputs[step_idx]
        .as_ref()
        .ok_or_else(|| format!("step {step_idx} referenced by `${expr}` did not succeed"))?;

    if path_str.is_empty() {
        return Ok(root);
    }

    let segments = parse_path_segments(path_str)
        .map_err(|reason| format!("invalid path in `${expr}`: {reason}"))?;

    let mut cur = root;
    for (seg_idx, seg) in segments.iter().enumerate() {
        match cur {
            Value::Object(map) => {
                if let Some(next) = map.get(seg.as_str()) {
                    cur = next;
                } else if seg_idx == 0 && seg == "data" {
                    // Ergonomic fallback: `$steps.0.data.foo` when `data` is already unwrapped.
                    continue;
                } else {
                    return Err(format!("unresolved path `${expr}` at segment `{seg}`"));
                }
            }
            Value::Array(arr) => {
                let arr_idx: usize = seg
                    .parse()
                    .map_err(|_| format!("expected numeric array index at `{seg}` in `${expr}`"))?;
                cur = arr
                    .get(arr_idx)
                    .ok_or_else(|| format!("array index {arr_idx} out of bounds in `${expr}`"))?;
            }
            _ => {
                return Err(format!(
                    "cannot traverse into scalar value at `{seg}` in `${expr}`"
                ));
            }
        }
    }

    Ok(cur)
}

fn parse_path_segments(path: &str) -> Result<Vec<String>, String> {
    let mut segments = Vec::new();
    let mut current = String::new();
    let chars: Vec<char> = path.chars().collect();
    let mut i = 0usize;

    while i < chars.len() {
        match chars[i] {
            '.' => {
                if !current.is_empty() {
                    segments.push(std::mem::take(&mut current));
                }
                i += 1;
            }
            '[' => {
                if !current.is_empty() {
                    segments.push(std::mem::take(&mut current));
                }
                i += 1;
                let mut idx_buf = String::new();
                while i < chars.len() && chars[i] != ']' {
                    idx_buf.push(chars[i]);
                    i += 1;
                }
                if i >= chars.len() || chars[i] != ']' {
                    return Err("unclosed `[` in path".into());
                }
                if idx_buf.is_empty() {
                    return Err("empty `[]` index in path".into());
                }
                segments.push(idx_buf);
                i += 1;
            }
            ']' => return Err("unexpected `]` in path".into()),
            ch => {
                current.push(ch);
                i += 1;
            }
        }
    }

    if !current.is_empty() {
        segments.push(current);
    }
    Ok(segments)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn parse_batch_accepts_json_array_and_ndjson() {
        let arr_input = r#"[
            {"cmd": "list_channels"},
            {"cmd": "list_sessions"}
        ]"#;
        let steps = parse_batch_steps(arr_input).unwrap();
        assert_eq!(steps.len(), 2);
        assert_eq!(steps[0]["cmd"], json!("list_channels"));

        let ndjson_input = "{\"cmd\":\"ping\"}\n\n{\"cmd\":\"list_channels\"}\n";
        let steps2 = parse_batch_steps(ndjson_input).unwrap();
        assert_eq!(steps2.len(), 2);
        assert_eq!(steps2[1]["cmd"], json!("list_channels"));
    }

    #[test]
    fn interpolate_supports_typed_values_arrays_and_embedded_strings() {
        let prior = vec![
            Some(json!({
                "channels": [{"channel_id": "loopback", "connected": true}]
            })),
            Some(json!({
                "session": {
                    "session_id": "sess_abc123",
                    "revision": 3,
                    "conversation_id": "conv_9"
                }
            })),
        ];

        let step = json!({
            "cmd": "handoff_session",
            "session_id": "$prev.session.session_id",
            "expected_revision": "$prev.session.revision",
            "to_actor": "ai-b",
            "note": "Channel=$steps.0.channels.0.channel_id conv=${steps.1.session.conversation_id} price=$50."
        });

        let resolved = interpolate_value(&step, &prior).unwrap();
        assert_eq!(resolved["session_id"], json!("sess_abc123"));
        // Typed substitution preserved integer 3 (not string "3").
        assert_eq!(resolved["expected_revision"], json!(3));
        // Normal `$50` is untouched while `$steps.*` and `${steps.*}` are interpolated.
        assert_eq!(
            resolved["note"],
            json!("Channel=loopback conv=conv_9 price=$50.")
        );

        // Bracket array indexing works identically to dot indexing.
        let bracket = interpolate_value(&json!("$steps.0.channels[0].channel_id"), &prior).unwrap();
        assert_eq!(bracket, json!("loopback"));
    }

    #[test]
    fn agent_actor_validation_blocks_human_impersonation() {
        assert!(validate_agent_actor_id("human").is_err());
        assert!(validate_agent_actor_id("HUMAN").is_err());
        assert!(validate_agent_actor_id("   ").is_err());
        let ok = validate_agent_actor_id("py-worker-1").unwrap();
        assert_eq!(ok.kind, ActorKind::Agent);
        assert_eq!(ok.id, "py-worker-1");
    }
}
