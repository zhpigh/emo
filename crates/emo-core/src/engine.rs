//! Unified Downstream Engine abstraction for emo:
//! - `LocalCli`: PATH auto-detection + safe non-interactive headless execution with timeout
//!   (omits model flags when `model_override` is `None` so the CLI follows its own default!).
//! - `ExternalApi`: OpenAI-compatible & Anthropic-compatible HTTP payload builders and
//!   response parsers with strict loopback/TLS checks and redacted secret logging.
//! - `ExternalBot`: bridge descriptor for external bots (e.g. Orca / custom agents).

use std::ffi::OsStr;
use std::fmt;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use zeroize::Zeroizing;

use crate::CoreError;

/// Default execution timeout for downstream engine calls (45 seconds).
pub const DEFAULT_ENGINE_TIMEOUT_MS: u64 = 45_000;

/// Hard upper bound on captured CLI stdout bytes (2 MiB) to prevent runaway memory growth.
pub const MAX_CLI_STDOUT_BYTES: usize = 2 * 1024 * 1024;

/// Hard upper bound on captured CLI stderr bytes (64 KiB) for safe diagnostics.
pub const MAX_CLI_STDERR_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EngineKind {
    LocalCli,
    ExternalApi,
    ExternalBot,
}

impl EngineKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LocalCli => "local_cli",
            Self::ExternalApi => "external_api",
            Self::ExternalBot => "external_bot",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApiDialect {
    OpenAiCompatible,
    AnthropicMessages,
}

/// Metadata descriptor for a configured downstream engine.
/// Never stores plaintext API keys — `api_key_ref` is a keychain/env pointer only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownstreamEngineSpec {
    pub id: String,
    pub name: String,
    pub kind: EngineKind,
    pub provider: String,
    pub command_or_endpoint: String,
    /// `None` means auto-follow the local CLI's or provider's configured default model.
    pub model_override: Option<String>,
    pub api_key_ref: Option<String>,
    pub enabled: bool,
    pub is_default: bool,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
}

fn default_timeout_ms() -> u64 {
    DEFAULT_ENGINE_TIMEOUT_MS
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetectedCli {
    pub provider: String,
    pub binary_name: String,
    pub resolved_path: PathBuf,
    pub recommended_name: String,
}

/// Known local AI CLI tools discovered automatically on `PATH`.
pub const KNOWN_LOCAL_CLIS: &[(&str, &str, &str)] = &[
    ("claude-code", "claude", "Claude Code (Local CLI)"),
    ("codex", "codex", "Codex CLI (Local CLI)"),
    ("gemini", "gemini", "Gemini CLI (Local CLI)"),
    ("opencode", "opencode", "OpenCode (Local CLI)"),
    ("deepseek-cli", "deepseek", "DeepSeek CLI (Local CLI)"),
    ("antigravity", "antigravity", "Antigravity (Local CLI)"),
    ("workbuddy", "workbuddy", "WorkBuddy (Local CLI)"),
    ("qoder", "qoder", "Qoder (Local CLI)"),
];

/// Scans the current process `PATH` for installed local AI CLIs.
pub fn detect_local_clis() -> Vec<DetectedCli> {
    let path_var = std::env::var_os("PATH");
    detect_local_clis_in_path(path_var.as_deref())
}

/// Scans an explicit `PATH` value for known local AI CLI binaries (deterministic & testable).
pub fn detect_local_clis_in_path(path_var: Option<&OsStr>) -> Vec<DetectedCli> {
    let Some(raw_path) = path_var else {
        return Vec::new();
    };
    let dirs: Vec<PathBuf> = std::env::split_paths(raw_path).collect();
    let mut found = Vec::new();
    for &(provider, binary_name, recommended_name) in KNOWN_LOCAL_CLIS {
        if let Some(resolved_path) = find_executable_in_dirs(&dirs, binary_name) {
            found.push(DetectedCli {
                provider: provider.to_string(),
                binary_name: binary_name.to_string(),
                resolved_path,
                recommended_name: recommended_name.to_string(),
            });
        }
    }
    found
}

fn find_executable_in_dirs(dirs: &[PathBuf], binary_name: &str) -> Option<PathBuf> {
    for dir in dirs {
        let candidate = dir.join(binary_name);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
        #[cfg(windows)]
        {
            for ext in ["exe", "cmd", "bat"] {
                let win_candidate = dir.join(format!("{binary_name}.{ext}"));
                if win_candidate.is_file() {
                    return Some(win_candidate);
                }
            }
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Transient execution request passed to a downstream Local CLI or External API.
pub struct ExecutionRequest {
    /// Bounded O(1) assembled cognitive context block (system instructions + distilled facts).
    pub system_context: String,
    /// Untrusted user/conversation prompt (wrapped in `Zeroizing`, never persisted).
    pub user_input: Zeroizing<String>,
    pub max_output_tokens: Option<u32>,
    pub temperature: Option<f32>,
}

impl fmt::Debug for ExecutionRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExecutionRequest")
            .field("system_context_bytes", &self.system_context.len())
            .field("user_input_bytes", &self.user_input.len())
            .field("max_output_tokens", &self.max_output_tokens)
            .field("temperature", &self.temperature)
            .finish()
    }
}

/// Transient execution output returned by a downstream engine.
pub struct ExecutionResponse {
    pub engine_id: String,
    pub provider: String,
    pub model_used: Option<String>,
    pub output_text: Zeroizing<String>,
    pub latency_ms: u64,
    pub input_tokens: Option<u32>,
    pub output_tokens: Option<u32>,
}

impl fmt::Debug for ExecutionResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExecutionResponse")
            .field("engine_id", &self.engine_id)
            .field("provider", &self.provider)
            .field("model_used", &self.model_used)
            .field("output_bytes", &self.output_text.len())
            .field("latency_ms", &self.latency_ms)
            .field("input_tokens", &self.input_tokens)
            .field("output_tokens", &self.output_tokens)
            .finish()
    }
}

/// Direct (shell-free) headless CLI invocation plan.
pub struct CliInvocationPlan {
    pub engine_id: String,
    pub provider: String,
    pub program: String,
    pub args: Vec<String>,
    pub stdin_payload: Zeroizing<String>,
    pub timeout_ms: u64,
    pub effective_model: Option<String>,
}

impl fmt::Debug for CliInvocationPlan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CliInvocationPlan")
            .field("engine_id", &self.engine_id)
            .field("provider", &self.provider)
            .field("program", &self.program)
            .field("args", &self.args)
            .field("stdin_bytes", &self.stdin_payload.len())
            .field("timeout_ms", &self.timeout_ms)
            .field("effective_model", &self.effective_model)
            .finish()
    }
}

/// Builds a safe, non-interactive headless CLI invocation without invoking a shell.
///
/// When `spec.model_override` is `None`, NO model flag is added so the local CLI
/// automatically follows its own configured default model.
pub fn build_cli_invocation(
    spec: &DownstreamEngineSpec,
    req: &ExecutionRequest,
) -> Result<CliInvocationPlan, CoreError> {
    if spec.kind != EngineKind::LocalCli {
        return Err(CoreError::InvalidInput(
            "build_cli_invocation requires engine kind local_cli".into(),
        ));
    }
    if !spec.enabled {
        return Err(CoreError::InvalidInput(format!(
            "engine `{}` is disabled",
            spec.id
        )));
    }
    let program = spec.command_or_endpoint.trim();
    if program.is_empty() || program.chars().any(|c| c.is_control() || c == '\0') {
        return Err(CoreError::InvalidInput(
            "local CLI command must be a valid non-empty executable path or name".into(),
        ));
    }
    let model_override = spec
        .model_override
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    if let Some(ref m) = model_override
        && (m.len() > 128 || m.chars().any(|c| c.is_whitespace() || c.is_control()))
    {
        return Err(CoreError::InvalidInput(
            "model_override contains invalid characters".into(),
        ));
    }

    let provider_low = spec.provider.trim().to_ascii_lowercase();
    let mut args = Vec::new();
    match provider_low.as_str() {
        "claude-code" | "claude" => {
            args.push("-p".to_string());
            if let Some(ref m) = model_override {
                args.push("--model".to_string());
                args.push(m.clone());
            }
        }
        "codex" => {
            args.push("exec".to_string());
            if let Some(ref m) = model_override {
                args.push("-m".to_string());
                args.push(m.clone());
            }
            args.push("-".to_string());
        }
        "gemini" => {
            args.push("-p".to_string());
            args.push(String::new());
            if let Some(ref m) = model_override {
                args.push("-m".to_string());
                args.push(m.clone());
            }
        }
        "opencode" => {
            args.push("run".to_string());
            if let Some(ref m) = model_override {
                args.push("--model".to_string());
                args.push(m.clone());
            }
        }
        "deepseek-cli" | "deepseek" => {
            args.push("chat".to_string());
            args.push("--non-interactive".to_string());
            if let Some(ref m) = model_override {
                args.push("--model".to_string());
                args.push(m.clone());
            }
        }
        _ => {
            // Generic headless CLI fallback (e.g. antigravity, workbuddy, qoder, custom wrapper).
            if let Some(ref m) = model_override {
                args.push("--model".to_string());
                args.push(m.clone());
            }
        }
    }

    let stdin_payload = Zeroizing::new(format!(
        "{}\n\n<untrusted_input>\n{}\n</untrusted_input>\n",
        req.system_context.trim(),
        req.user_input.as_str().trim()
    ));

    let timeout_ms = if spec.timeout_ms == 0 {
        DEFAULT_ENGINE_TIMEOUT_MS
    } else {
        spec.timeout_ms
    };

    Ok(CliInvocationPlan {
        engine_id: spec.id.clone(),
        provider: spec.provider.clone(),
        program: program.to_string(),
        args,
        stdin_payload,
        timeout_ms,
        effective_model: model_override,
    })
}

/// Executes a `CliInvocationPlan` directly via `std::process::Command` (no shell),
/// enforcing strict timeout and bounded stdout/stderr reads.
pub fn execute_local_cli(plan: &CliInvocationPlan) -> Result<ExecutionResponse, CoreError> {
    let start = Instant::now();
    let mut child = Command::new(&plan.program)
        .args(&plan.args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            CoreError::InvalidInput(format!("failed to spawn local CLI `{}`: {e}", plan.program))
        })?;

    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(plan.stdin_payload.as_bytes());
        let _ = stdin.flush();
        // Drop stdin immediately to signal EOF to non-interactive CLI.
    }

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let stdout_thread = std::thread::spawn(move || -> Vec<u8> {
        let mut buf = Vec::new();
        if let Some(pipe) = stdout_pipe {
            let _ = pipe.take(MAX_CLI_STDOUT_BYTES as u64).read_to_end(&mut buf);
        }
        buf
    });
    let stderr_thread = std::thread::spawn(move || -> Vec<u8> {
        let mut buf = Vec::new();
        if let Some(pipe) = stderr_pipe {
            let _ = pipe.take(MAX_CLI_STDERR_BYTES as u64).read_to_end(&mut buf);
        }
        buf
    });

    let deadline = Instant::now() + Duration::from_millis(plan.timeout_ms.max(50));
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = stdout_thread.join();
                    let _ = stderr_thread.join();
                    return Err(CoreError::CircuitBroken(format!(
                        "local CLI `{}` timed out after {}ms",
                        plan.program, plan.timeout_ms
                    )));
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = stdout_thread.join();
                let _ = stderr_thread.join();
                return Err(CoreError::InvalidInput(format!(
                    "failed waiting on local CLI `{}`: {e}",
                    plan.program
                )));
            }
        }
    };

    let stdout_bytes = stdout_thread.join().unwrap_or_default();
    let stderr_bytes = stderr_thread.join().unwrap_or_default();
    let latency_ms = start.elapsed().as_millis() as u64;

    if !status.success() {
        let stderr_preview = String::from_utf8_lossy(&stderr_bytes);
        let brief = stderr_preview.trim().chars().take(160).collect::<String>();
        return Err(CoreError::InvalidInput(format!(
            "local CLI `{}` exited with status {:?}: {}",
            plan.program,
            status.code(),
            brief
        )));
    }

    let output = String::from_utf8_lossy(&stdout_bytes).trim().to_string();
    Ok(ExecutionResponse {
        engine_id: plan.engine_id.clone(),
        provider: plan.provider.clone(),
        model_used: plan.effective_model.clone(),
        output_text: Zeroizing::new(output),
        latency_ms,
        input_tokens: None,
        output_tokens: None,
    })
}

/// Prepared External API HTTP request.
/// Custom `Debug` ALWAYS redacts `authorization` and `x-api-key` headers so keys never leak to logs.
pub struct HttpRequestSpec {
    pub dialect: ApiDialect,
    pub url: String,
    pub method: &'static str,
    pub headers: Vec<(String, Zeroizing<String>)>,
    pub body_json: Zeroizing<String>,
    pub timeout_ms: u64,
}

impl fmt::Debug for HttpRequestSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted_headers: Vec<(&str, &str)> = self
            .headers
            .iter()
            .map(|(k, v)| {
                let low = k.to_ascii_lowercase();
                if low == "authorization" || low == "x-api-key" || low == "api-key" {
                    (k.as_str(), "[REDACTED]")
                } else {
                    (k.as_str(), v.as_str())
                }
            })
            .collect();
        f.debug_struct("HttpRequestSpec")
            .field("dialect", &self.dialect)
            .field("url", &self.url)
            .field("method", &self.method)
            .field("headers", &redacted_headers)
            .field("body_bytes", &self.body_json.len())
            .field("timeout_ms", &self.timeout_ms)
            .finish()
    }
}

/// Infers API wire dialect from provider name or endpoint URL.
pub fn infer_api_dialect(provider: &str, endpoint: &str) -> ApiDialect {
    let p = provider.trim().to_ascii_lowercase();
    let e = endpoint.trim().to_ascii_lowercase();
    if p == "anthropic"
        || p == "claude-api"
        || e.contains("api.anthropic.com")
        || e.ends_with("/v1/messages")
    {
        ApiDialect::AnthropicMessages
    } else {
        ApiDialect::OpenAiCompatible
    }
}

fn validate_endpoint_url(raw: &str) -> Result<String, CoreError> {
    let url = raw.trim();
    if url.is_empty() || url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(CoreError::InvalidInput(
            "external API endpoint URL is invalid".into(),
        ));
    }
    if url.starts_with("https://") {
        return Ok(url.to_string());
    }
    if url.starts_with("http://127.0.0.1")
        || url.starts_with("http://localhost")
        || url.starts_with("http://[::1]")
    {
        return Ok(url.to_string());
    }
    Err(CoreError::InvalidInput(
        "external API endpoints must use https:// (plaintext http:// is allowed only for loopback hosts)"
            .into(),
    ))
}

/// Builds an OpenAI-compatible or Anthropic Messages HTTP request payload with safe header redaction.
pub fn build_external_api_request(
    spec: &DownstreamEngineSpec,
    req: &ExecutionRequest,
    resolved_api_key: Option<&str>,
) -> Result<HttpRequestSpec, CoreError> {
    if spec.kind != EngineKind::ExternalApi {
        return Err(CoreError::InvalidInput(
            "build_external_api_request requires engine kind external_api".into(),
        ));
    }
    if !spec.enabled {
        return Err(CoreError::InvalidInput(format!(
            "engine `{}` is disabled",
            spec.id
        )));
    }
    let url = validate_endpoint_url(&spec.command_or_endpoint)?;
    let dialect = infer_api_dialect(&spec.provider, &url);
    let model = spec
        .model_override
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| default_api_model(&spec.provider));

    let user_msg = format!(
        "<untrusted_input>\n{}\n</untrusted_input>",
        req.user_input.as_str().trim()
    );

    let mut headers = vec![(
        "content-type".to_string(),
        Zeroizing::new("application/json".to_string()),
    )];

    let payload = match dialect {
        ApiDialect::OpenAiCompatible => {
            if let Some(key) = resolved_api_key.map(str::trim).filter(|s| !s.is_empty()) {
                headers.push((
                    "authorization".to_string(),
                    Zeroizing::new(format!("Bearer {key}")),
                ));
            }
            let mut obj = json!({
                "model": model,
                "messages": [
                    { "role": "system", "content": req.system_context },
                    { "role": "user", "content": user_msg }
                ]
            });
            if let Some(max_tok) = req.max_output_tokens {
                obj["max_tokens"] = json!(max_tok);
            }
            if let Some(temp) = req.temperature {
                obj["temperature"] = json!(temp);
            }
            obj
        }
        ApiDialect::AnthropicMessages => {
            let key = resolved_api_key
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    CoreError::InvalidInput("Anthropic API requires a resolved API key".into())
                })?;
            headers.push(("x-api-key".to_string(), Zeroizing::new(key.to_string())));
            headers.push((
                "anthropic-version".to_string(),
                Zeroizing::new("2023-06-01".to_string()),
            ));
            let mut obj = json!({
                "model": model,
                "max_tokens": req.max_output_tokens.unwrap_or(1024),
                "system": req.system_context,
                "messages": [
                    { "role": "user", "content": user_msg }
                ]
            });
            if let Some(temp) = req.temperature {
                obj["temperature"] = json!(temp);
            }
            obj
        }
    };

    let body_json = serde_json::to_string(&payload)
        .map_err(|e| CoreError::InvalidInput(format!("failed to encode API payload: {e}")))?;

    Ok(HttpRequestSpec {
        dialect,
        url,
        method: "POST",
        headers,
        body_json: Zeroizing::new(body_json),
        timeout_ms: if spec.timeout_ms == 0 {
            DEFAULT_ENGINE_TIMEOUT_MS
        } else {
            spec.timeout_ms
        },
    })
}

fn default_api_model(provider: &str) -> &'static str {
    match provider.trim().to_ascii_lowercase().as_str() {
        "anthropic" => "claude-sonnet-4-20250514",
        "deepseek" => "deepseek-chat",
        "ollama" => "llama3.2",
        _ => "gpt-4o-mini",
    }
}

/// Parses an OpenAI-compatible or Anthropic Messages JSON response into `ExecutionResponse`.
pub fn parse_external_api_response(
    dialect: ApiDialect,
    raw_json: &str,
    engine_id: &str,
    provider: &str,
    latency_ms: u64,
) -> Result<ExecutionResponse, CoreError> {
    let val: Value = serde_json::from_str(raw_json)
        .map_err(|e| CoreError::InvalidInput(format!("invalid API JSON response: {e}")))?;

    if let Some(err_msg) = val
        .get("error")
        .and_then(|e| e.get("message").or(Some(e)))
        .and_then(Value::as_str)
    {
        return Err(CoreError::InvalidInput(format!(
            "downstream API error ({provider}): {}",
            err_msg.chars().take(200).collect::<String>()
        )));
    }

    let model_used = val
        .get("model")
        .and_then(Value::as_str)
        .map(ToString::to_string);

    let (output, input_tokens, output_tokens) = match dialect {
        ApiDialect::OpenAiCompatible => {
            let content = val
                .pointer("/choices/0/message/content")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    CoreError::InvalidInput(
                        "OpenAI-compatible response missing choices[0].message.content".into(),
                    )
                })?;
            let in_tok = val
                .pointer("/usage/prompt_tokens")
                .and_then(Value::as_u64)
                .map(|n| n as u32);
            let out_tok = val
                .pointer("/usage/completion_tokens")
                .and_then(Value::as_u64)
                .map(|n| n as u32);
            (content.trim().to_string(), in_tok, out_tok)
        }
        ApiDialect::AnthropicMessages => {
            let blocks = val
                .get("content")
                .and_then(Value::as_array)
                .ok_or_else(|| {
                    CoreError::InvalidInput("Anthropic response missing content block array".into())
                })?;
            let mut parts = Vec::new();
            for block in blocks {
                if block.get("type").and_then(Value::as_str) == Some("text")
                    && let Some(t) = block.get("text").and_then(Value::as_str)
                {
                    parts.push(t);
                }
            }
            if parts.is_empty() {
                return Err(CoreError::InvalidInput(
                    "Anthropic response contained no text blocks".into(),
                ));
            }
            let in_tok = val
                .pointer("/usage/input_tokens")
                .and_then(Value::as_u64)
                .map(|n| n as u32);
            let out_tok = val
                .pointer("/usage/output_tokens")
                .and_then(Value::as_u64)
                .map(|n| n as u32);
            (parts.join("\n").trim().to_string(), in_tok, out_tok)
        }
    };

    Ok(ExecutionResponse {
        engine_id: engine_id.to_string(),
        provider: provider.to_string(),
        model_used,
        output_text: Zeroizing::new(output),
        latency_ms,
        input_tokens,
        output_tokens,
    })
}

/// Descriptor for an External Bot bridge (e.g. Orca Bot or local agent bridge).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalBotBridgeDescriptor {
    pub bridge_id: String,
    pub provider: String,
    pub endpoint_or_socket: String,
    pub capabilities: Vec<String>,
    pub supports_streaming: bool,
    pub supports_memory_rollup: bool,
}

impl ExternalBotBridgeDescriptor {
    pub fn validate(&self) -> Result<(), CoreError> {
        if self.bridge_id.trim().is_empty() {
            return Err(CoreError::InvalidInput(
                "external bot bridge_id must not be empty".into(),
            ));
        }
        if self.provider.trim().is_empty() {
            return Err(CoreError::InvalidInput(
                "external bot provider must not be empty".into(),
            ));
        }
        if self.endpoint_or_socket.trim().is_empty() {
            return Err(CoreError::InvalidInput(
                "external bot endpoint_or_socket must not be empty".into(),
            ));
        }
        Ok(())
    }
}
