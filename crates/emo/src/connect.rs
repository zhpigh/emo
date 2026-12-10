//! 100% channel-agnostic `emo connect <plugin-id>` workflow.
//!
//! Zero channel names, provider tables, or platform login endpoints are hardcoded
//! here. All channel-specific behavior is driven exclusively by the installed
//! plugin's `plugin.json` manifest and the generic `HostToPlugin::AuthStart` /
//! `AuthPoll` protocol:
//! - If the plugin declares interactive auth (`auth_qr` / `auth_discover`) or the
//!   caller passes `--param` / `--param-stdin` / `--interactive`, core runs the
//!   generic `AuthStart`/`AuthPoll` loop, rendering any `qr_url` as a terminal QR
//!   via `qrcodegen` or prompting for any `fields` returned by the plugin.
//! - Otherwise, core reads `required_env` / `optional_env` directly from
//!   `plugin.json`, accepts `--set KEY=VALUE` / `--env-stdin` or interactive TTY
//!   prompts, stores secrets write-only into `$EMO_HOME/secrets/<plugin-id>.json`
//!   (`0600`), and enables + reloads the plugin.

use std::collections::BTreeMap;
use std::io::{self, BufRead, IsTerminal, Read, Write};
use std::time::{Duration, Instant};

use clap::Args;
use emo_daemon::{
    EmoHome, IpcClient, PluginAuthResponse, PluginHost, enable_plugin, inspect_plugin_secrets,
    load_plugin_dir, set_plugin_secrets,
};
use emo_proto::{Actor, AuthChallengeKind, AuthFieldSpec, IpcCommand};
use serde_json::{Map, Value, json};

use crate::scripting::ScriptError;

#[derive(Args)]
pub struct ConnectArgs {
    /// Installed plugin ID to connect (e.g. any plugin listed by `emo plugin list`).
    pub plugin_id: String,

    /// Set a credential/env var (`KEY=VALUE`, repeatable). Prefer `--env-stdin` for secrets.
    #[arg(long = "set", value_name = "KEY=VALUE")]
    pub sets: Vec<String>,

    /// Read credentials from stdin as JSON object `{"KEY":"VAL"}` or `KEY=VALUE` lines (keeps secrets out of argv).
    #[arg(long)]
    pub env_stdin: bool,

    /// Pass an auth parameter (`KEY=VALUE`, repeatable) to plugin interactive auth (`AuthStart`).
    #[arg(long = "param", value_name = "KEY=VALUE")]
    pub params: Vec<String>,

    /// Read a sensitive auth parameter value from stdin (`--param-stdin <KEY>`).
    #[arg(long = "param-stdin", value_name = "KEY", conflicts_with = "env_stdin")]
    pub param_stdin: Option<String>,

    /// Force generic interactive plugin auth (`AuthStart`/`AuthPoll`) flow.
    #[arg(long)]
    pub interactive: bool,

    /// Merge provided credentials with existing secrets instead of replacing.
    #[arg(long)]
    pub merge: bool,

    /// Do not automatically enable the plugin after configuring secrets.
    #[arg(long)]
    pub no_enable: bool,

    /// Maximum seconds to wait during interactive QR/OAuth polling.
    #[arg(long, default_value_t = 120)]
    pub timeout_secs: u64,

    /// Polling interval in milliseconds for interactive QR/OAuth challenges.
    #[arg(long, default_value_t = 1000)]
    pub poll_interval_ms: u64,
}

pub async fn run_connect(home: &EmoHome, args: ConnectArgs) -> Result<Value, ScriptError> {
    let plugin_dir = home.plugins_dir().join(&args.plugin_id);
    let installed = load_plugin_dir(&plugin_dir).map_err(|_| {
        ScriptError::new(
            "plugin_not_installed",
            format!(
                "plugin `{}` is not installed under {}; install it first with `emo plugin install <path>`",
                args.plugin_id,
                home.plugins_dir().display()
            ),
            2,
        )
    })?;

    let direct_env_mode = !args.sets.is_empty() || args.env_stdin;
    let supports_interactive_auth = installed
        .manifest
        .capabilities
        .iter()
        .any(|c| c == "auth_qr" || c == "auth_discover" || c == "auth_oauth");
    let use_interactive_auth = !direct_env_mode
        && (args.interactive
            || !args.params.is_empty()
            || args.param_stdin.is_some()
            || supports_interactive_auth);

    if use_interactive_auth {
        return run_interactive_plugin_auth(home, &args).await;
    }

    // Generic env-secret onboarding path driven solely by `plugin.json`.
    let mut secrets: BTreeMap<String, String> = BTreeMap::new();
    if args.env_stdin {
        let mut raw = String::new();
        io::stdin()
            .read_to_string(&mut raw)
            .map_err(|e| ScriptError::new("io_error", format!("failed to read stdin: {e}"), 1))?;
        parse_env_block(&raw, &mut secrets)?;
    }
    for pair in &args.sets {
        let (k, v) = parse_kv(pair)?;
        secrets.insert(k, v);
    }

    // If no secrets were provided non-interactively, prompt on TTY for required_env.
    if secrets.is_empty() && !installed.manifest.required_env.is_empty() {
        if io::stdin().is_terminal() {
            let mut stderr = io::stderr();
            let _ = writeln!(
                stderr,
                "Configuring plugin `{}` ({})",
                installed.manifest.id, installed.manifest.display_name
            );
            let stdin = io::stdin();
            let mut reader = stdin.lock();
            for key in &installed.manifest.required_env {
                let val = prompt_line(&mut reader, &mut stderr, &format!("{key}: "))?;
                if !val.is_empty() {
                    secrets.insert(key.clone(), val);
                }
            }
        } else {
            return Err(ScriptError::new(
                "invalid_input",
                format!(
                    "missing required credentials for `{}`; provide via `--env-stdin` or `--set KEY=VALUE`: {}",
                    installed.manifest.id,
                    installed.manifest.required_env.join(", ")
                ),
                2,
            ));
        }
    }

    // Verify all required_env keys will be satisfied (accounting for --merge).
    let existing_keys: Vec<String> = if args.merge {
        inspect_plugin_secrets(home, &installed.manifest.id)
            .map(|s| s.configured_keys)
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let missing: Vec<&str> = installed
        .manifest
        .required_env
        .iter()
        .filter(|req| !secrets.contains_key(*req) && !existing_keys.iter().any(|e| e == *req))
        .map(String::as_str)
        .collect();
    if !missing.is_empty() {
        return Err(ScriptError::new(
            "invalid_input",
            format!(
                "missing required env var(s) for `{}`: {}",
                installed.manifest.id,
                missing.join(", ")
            ),
            2,
        ));
    }

    let enable = !args.no_enable;
    let client = IpcClient::new(home.clone(), Actor::human());

    // Prefer live daemon IPC (automatically hot-reloads the plugin); fall back to offline store.
    if let Ok(resp) = client
        .call(IpcCommand::SetPluginSecrets {
            plugin_id: installed.manifest.id.clone(),
            secrets: secrets.clone(),
            merge: args.merge,
            enable,
        })
        .await
    {
        return Ok(resp);
    }

    let status = set_plugin_secrets(home, &installed.manifest.id, secrets, args.merge)
        .map_err(ScriptError::from_daemon)?;
    let mut enabled = plugin_dir.join("enabled").exists();
    if enable {
        enable_plugin(home, &installed.manifest.id).map_err(ScriptError::from_daemon)?;
        enabled = true;
    }

    Ok(json!({
        "plugin_id": status.plugin_id,
        "configured": status.configured,
        "configured_keys": status.configured_keys,
        "enabled": enabled,
        "reloaded": false,
    }))
}

async fn run_interactive_plugin_auth(
    home: &EmoHome,
    args: &ConnectArgs,
) -> Result<Value, ScriptError> {
    let mut params_map = Map::new();
    for pair in &args.params {
        let (k, v) = parse_kv(pair)?;
        params_map.insert(k, Value::String(v));
    }
    if let Some(ref key) = args.param_stdin {
        let mut buf = String::new();
        io::stdin()
            .read_to_string(&mut buf)
            .map_err(|e| ScriptError::new("io_error", format!("failed to read stdin: {e}"), 1))?;
        let trimmed = buf.trim_end_matches(['\r', '\n']).to_string();
        if trimmed.is_empty() {
            return Err(ScriptError::new(
                "invalid_input",
                format!("empty value read from stdin for `--param-stdin {key}`"),
                2,
            ));
        }
        params_map.insert(key.clone(), Value::String(trimmed));
    }

    let enable = !args.no_enable;
    let client = IpcClient::new(home.clone(), Actor::human());
    let daemon_online = client.call(IpcCommand::Ping).await.is_ok();

    let standalone_host = if daemon_online {
        None
    } else {
        Some(PluginHost::standalone_auth(home.clone()))
    };

    let initial_params = Value::Object(params_map);
    let mut resp: PluginAuthResponse = if let Some(ref host) = standalone_host {
        host.auth_start(&args.plugin_id, initial_params, enable)
            .await
            .map_err(ScriptError::from_daemon)?
    } else {
        let val = client
            .call(IpcCommand::AuthStartPlugin {
                plugin_id: args.plugin_id.clone(),
                params: initial_params,
                enable: Some(enable),
            })
            .await
            .map_err(ScriptError::from_daemon)?;
        serde_json::from_value(val)
            .map_err(|e| ScriptError::new("decode_error", e.to_string(), 1))?
    };

    let deadline = Instant::now() + Duration::from_secs(args.timeout_secs.clamp(5, 600));
    let poll_interval = Duration::from_millis(args.poll_interval_ms.clamp(20, 10_000));
    let mut last_qr_url: Option<String> = None;
    let mut last_status_line: Option<String> = None;

    loop {
        if resp.status == "complete" {
            if let Some(ref host) = standalone_host {
                host.shutdown_all().await;
            }
            return Ok(json!(resp));
        }

        let Some(auth_session_id) = resp.auth_session_id.clone() else {
            if let Some(ref host) = standalone_host {
                host.shutdown_all().await;
            }
            return Err(ScriptError::new(
                "auth_error",
                "plugin returned auth challenge without session id",
                1,
            ));
        };

        let poll_params = match resp.kind {
            Some(AuthChallengeKind::Qr) => {
                let mut stderr = io::stderr();
                if let Some(ref qr) = resp.qr
                    && resp.qr_url != last_qr_url
                {
                    let _ = writeln!(stderr, "\n{}", qr.terminal);
                    last_qr_url = resp.qr_url.clone();
                }
                let status_line = resp
                    .detail
                    .clone()
                    .or_else(|| resp.challenge_status.clone())
                    .unwrap_or_else(|| "waiting for confirmation...".into());
                if last_status_line.as_deref() != Some(status_line.as_str()) {
                    let _ = writeln!(stderr, "[{}] {status_line}", args.plugin_id);
                    last_status_line = Some(status_line);
                }
                if Instant::now() >= deadline {
                    cancel_auth(&client, standalone_host.as_ref(), &auth_session_id).await;
                    return Err(ScriptError::new(
                        "timeout",
                        format!(
                            "timed out after {}s waiting for `{}` QR authentication",
                            args.timeout_secs, args.plugin_id
                        ),
                        1,
                    ));
                }
                tokio::time::sleep(poll_interval).await;
                json!({})
            }
            Some(AuthChallengeKind::OauthUrl) => {
                let mut stderr = io::stderr();
                if let Some(ref url) = resp.oauth_url
                    && last_qr_url.as_deref() != Some(url.as_str())
                {
                    let _ = writeln!(stderr, "Open URL to authorize: {url}");
                    last_qr_url = Some(url.clone());
                }
                if Instant::now() >= deadline {
                    cancel_auth(&client, standalone_host.as_ref(), &auth_session_id).await;
                    return Err(ScriptError::new(
                        "timeout",
                        format!("timed out waiting for `{}` OAuth", args.plugin_id),
                        1,
                    ));
                }
                tokio::time::sleep(poll_interval).await;
                json!({})
            }
            Some(AuthChallengeKind::Fields) => {
                if !io::stdin().is_terminal() {
                    let keys: Vec<&str> = resp.fields.iter().map(|f| f.key.as_str()).collect();
                    cancel_auth(&client, standalone_host.as_ref(), &auth_session_id).await;
                    return Err(ScriptError::new(
                        "invalid_input",
                        format!(
                            "plugin `{}` requires interactive fields (provide via `--param KEY=VALUE` or `--param-stdin KEY`): {}",
                            args.plugin_id,
                            keys.join(", ")
                        ),
                        2,
                    ));
                }
                collect_fields_from_tty(&args.plugin_id, resp.detail.as_deref(), &resp.fields)?
            }
            None => {
                cancel_auth(&client, standalone_host.as_ref(), &auth_session_id).await;
                return Err(ScriptError::new(
                    "auth_error",
                    "plugin returned challenge without kind",
                    1,
                ));
            }
        };

        resp = if let Some(ref host) = standalone_host {
            match host
                .auth_poll(&auth_session_id, poll_params, Some(enable))
                .await
            {
                Ok(r) => r,
                Err(e) => {
                    host.shutdown_all().await;
                    return Err(ScriptError::from_daemon(e));
                }
            }
        } else {
            let val = client
                .call(IpcCommand::AuthPollPlugin {
                    auth_session_id,
                    params: poll_params,
                    enable: Some(enable),
                })
                .await
                .map_err(ScriptError::from_daemon)?;
            serde_json::from_value(val)
                .map_err(|e| ScriptError::new("decode_error", e.to_string(), 1))?
        };
    }
}

async fn cancel_auth(
    client: &IpcClient,
    standalone_host: Option<&PluginHost>,
    auth_session_id: &str,
) {
    if let Some(host) = standalone_host {
        let _ = host.auth_cancel(auth_session_id).await;
        host.shutdown_all().await;
    } else {
        let _ = client
            .call(IpcCommand::AuthCancelPlugin {
                auth_session_id: auth_session_id.to_string(),
            })
            .await;
    }
}

fn collect_fields_from_tty(
    plugin_id: &str,
    detail: Option<&str>,
    fields: &[AuthFieldSpec],
) -> Result<Value, ScriptError> {
    let mut stderr = io::stderr();
    if let Some(d) = detail {
        let _ = writeln!(stderr, "[{plugin_id}] {d}");
    }
    let stdin = io::stdin();
    let mut reader = stdin.lock();
    let mut out = Map::new();
    for field in fields {
        let prompt = match &field.default_value {
            Some(def) => format!("{} [{}]: ", field.label, def),
            None => format!("{}: ", field.label),
        };
        let input = prompt_line(&mut reader, &mut stderr, &prompt)?;
        let final_val = if input.is_empty() {
            field.default_value.clone().unwrap_or_default()
        } else {
            input
        };
        if !final_val.is_empty() {
            out.insert(field.key.clone(), Value::String(final_val));
        }
    }
    Ok(Value::Object(out))
}

fn prompt_line<R: BufRead, W: Write>(
    reader: &mut R,
    writer: &mut W,
    prompt: &str,
) -> Result<String, ScriptError> {
    writer
        .write_all(prompt.as_bytes())
        .and_then(|()| writer.flush())
        .map_err(|e| ScriptError::new("io_error", format!("prompt write failed: {e}"), 1))?;
    let mut line = String::new();
    reader
        .read_line(&mut line)
        .map_err(|e| ScriptError::new("io_error", format!("prompt read failed: {e}"), 1))?;
    Ok(line.trim_end_matches(['\r', '\n']).trim().to_string())
}

fn parse_kv(raw: &str) -> Result<(String, String), ScriptError> {
    let Some((k, v)) = raw.split_once('=') else {
        return Err(ScriptError::new(
            "invalid_input",
            "expected KEY=VALUE format",
            2,
        ));
    };
    let key = k.trim();
    if key.is_empty() {
        return Err(ScriptError::new(
            "invalid_input",
            "key must not be empty in KEY=VALUE",
            2,
        ));
    }
    Ok((key.to_string(), v.to_string()))
}

fn parse_env_block(raw: &str, out: &mut BTreeMap<String, String>) -> Result<(), ScriptError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ScriptError::new(
            "invalid_input",
            "empty input passed to --env-stdin",
            2,
        ));
    }
    if trimmed.starts_with('{') {
        let parsed: BTreeMap<String, Value> = serde_json::from_str(trimmed).map_err(|_| {
            // Never echo stdin content that may carry secrets.
            ScriptError::new("invalid_input", "invalid JSON object on --env-stdin", 2)
        })?;
        for (k, v) in parsed {
            let s = match v {
                Value::String(s) => s,
                Value::Number(n) => n.to_string(),
                Value::Bool(b) => b.to_string(),
                _ => {
                    return Err(ScriptError::new(
                        "invalid_input",
                        format!("non-scalar secret value for key `{k}` on --env-stdin"),
                        2,
                    ));
                }
            };
            out.insert(k, s);
        }
        return Ok(());
    }

    for (idx, line) in trimmed.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            return Err(ScriptError::new(
                "invalid_input",
                format!("expected KEY=VALUE on stdin line {}", idx + 1),
                2,
            ));
        };
        let key = k.trim();
        let val = v.trim();
        if key.is_empty() {
            return Err(ScriptError::new(
                "invalid_input",
                format!("empty key on stdin line {}", idx + 1),
                2,
            ));
        }
        out.insert(key.to_string(), val.to_string());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_json_and_kv_env_stdin_formats() {
        let mut map = BTreeMap::new();
        parse_env_block(r#"{"EMO_A":"111","EMO_B":"222"}"#, &mut map).unwrap();
        assert_eq!(map["EMO_A"], "111");
        assert_eq!(map["EMO_B"], "222");

        let mut map2 = BTreeMap::new();
        parse_env_block("# comment\nEMO_X=abc=def\n\nEMO_Y=xyz\n", &mut map2).unwrap();
        assert_eq!(map2["EMO_X"], "abc=def");
        assert_eq!(map2["EMO_Y"], "xyz");
    }
}
