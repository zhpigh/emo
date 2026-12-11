//! Localhost-only (`127.0.0.1`), token-gated HTTP/1.1 UI & API server.
//! 100% channel-agnostic, zero external HTTP framework dependencies, single
//! embedded `ui.html` via `include_str!`.

use std::collections::BTreeMap;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;

use emo_core::{constant_time_eq, generate_hex_token};
use emo_daemon::{EmoHome, IpcClient, render_qr};
use emo_proto::{
    Actor, GoalBudget, GoalStepSpec, IpcCommand, PluginConversationKind, ResponderPolicy,
    ResponderScope, Visibility, sanitize_avatar_data_uri,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

const UI_HTML: &str = include_str!("ui.html");
const MAX_HTTP_BODY: usize = 256 * 1024;

#[cfg(target_os = "macos")]
mod macos_perms {
    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGPreflightScreenCaptureAccess() -> u8;
    }

    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        fn AXIsProcessTrusted() -> u8;
    }

    /// Non-prompting macOS TCC preflight check. Never triggers OS permission dialogs.
    pub fn probe() -> serde_json::Value {
        let screen_recording = unsafe { CGPreflightScreenCaptureAccess() != 0 };
        let accessibility = unsafe { AXIsProcessTrusted() != 0 };
        serde_json::json!({
            "screen_recording": screen_recording,
            "accessibility": accessibility,
        })
    }

    pub fn open_system_settings(kind: &str) -> Result<(), String> {
        let url = match kind {
            "screen_recording" => {
                "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture"
            }
            "accessibility" => {
                "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility"
            }
            other => return Err(format!("unsupported permission kind `{other}`")),
        };
        let status = std::process::Command::new("open")
            .arg(url)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map_err(|e| format!("failed to launch System Settings: {e}"))?;
        if status.success() {
            Ok(())
        } else {
            Err(format!("`open` exited with status {status}"))
        }
    }
}

pub async fn run_ui(home: EmoHome, port: u16) -> Result<(), String> {
    // Hard invariant: bind strictly to loopback 127.0.0.1, never 0.0.0.0 or ::.
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let listener = TcpListener::bind(addr)
        .await
        .map_err(|e| format!("failed to bind 127.0.0.1:{port}: {e}"))?;
    let local_addr = listener
        .local_addr()
        .map_err(|e| format!("cannot read bound address: {e}"))?;

    let token = Arc::new(generate_hex_token(32));
    let home_arc = Arc::new(home.clone());
    let client = Arc::new(IpcClient::new(home, Actor::human()));

    // Print the local token-gated URL to stdout and flush immediately.
    println!("http://{}/?token={}", local_addr, token);
    let _ = std::io::Write::flush(&mut std::io::stdout());

    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                break;
            }
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, _peer)) => {
                        let token = Arc::clone(&token);
                        let client = Arc::clone(&client);
                        let home_ref = Arc::clone(&home_arc);
                        tokio::spawn(async move {
                            let _ = handle_http(stream, &token, &client, &home_ref).await;
                        });
                    }
                    Err(_) => break,
                }
            }
        }
    }
    Ok(())
}

async fn handle_http(
    stream: TcpStream,
    expected_token: &str,
    client: &IpcClient,
    home: &EmoHome,
) -> Result<(), String> {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);

    let mut request_line = String::new();
    let n = reader
        .read_line(&mut request_line)
        .await
        .map_err(|e| e.to_string())?;
    if n == 0 {
        return Ok(());
    }
    let parts: Vec<&str> = request_line.split_whitespace().collect();
    if parts.len() < 2 {
        return write_json(&mut write_half, 400, &json!({"error": "bad request"})).await;
    }
    let method = parts[0];
    let target = parts[1];
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (target, None),
    };

    let mut header_token: Option<String> = None;
    let mut content_length: usize = 0;

    loop {
        let mut line = String::new();
        let read = reader
            .read_line(&mut line)
            .await
            .map_err(|e| e.to_string())?;
        if read == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim();
            if key == "x-emo-token" {
                header_token = Some(val.to_string());
            } else if key == "authorization"
                && let Some(bearer) = val.strip_prefix("Bearer ")
            {
                header_token = Some(bearer.trim().to_string());
            } else if key == "content-length" {
                content_length = val.parse::<usize>().unwrap_or(0);
            }
        }
    }

    if content_length > MAX_HTTP_BODY {
        return write_json(&mut write_half, 413, &json!({"error": "payload too large"})).await;
    }

    let mut body_bytes = vec![0u8; content_length];
    if content_length > 0 {
        reader
            .read_exact(&mut body_bytes)
            .await
            .map_err(|e| e.to_string())?;
    }

    let query_params = parse_query_params(query);
    let provided_token = header_token
        .or_else(|| query_params.get("token").cloned())
        .unwrap_or_default();
    if !constant_time_eq(&provided_token, expected_token) {
        return write_json(
            &mut write_half,
            401,
            &json!({"error": "unauthorized: valid per-start token required"}),
        )
        .await;
    }

    match (method, path) {
        ("GET", "/") | ("GET", "/index.html") => {
            write_response(
                &mut write_half,
                200,
                "text/html; charset=utf-8",
                UI_HTML.as_bytes(),
            )
            .await
        }
        ("GET", "/api/state") => {
            let daemon = client
                .call(IpcCommand::DaemonStatus)
                .await
                .unwrap_or_else(|_| json!({ "running": false }));
            let channels = client
                .call(IpcCommand::ListChannels)
                .await
                .map(|v| v["channels"].clone())
                .unwrap_or_else(|_| json!([]));
            let plugins = client
                .call(IpcCommand::ListPlugins)
                .await
                .map(|v| v["plugins"].clone())
                .unwrap_or_else(|_| json!([]));
            let mut conversations = client
                .call(IpcCommand::ListConversations { channel: None })
                .await
                .map(|v| v["conversations"].clone())
                .unwrap_or_else(|_| json!([]));
            let mut contacts = client
                .call(IpcCommand::ListContacts {
                    channel: None,
                    query: None,
                    limit: Some(200),
                })
                .await
                .map(|v| v["contacts"].clone())
                .unwrap_or_else(|_| json!([]));
            let messages = client
                .call(IpcCommand::ReadMessages {
                    channel: None,
                    conversation_id: None,
                    since_seq: None,
                    limit: Some(100),
                })
                .await
                .map(|v| v["messages"].clone())
                .unwrap_or_else(|_| json!([]));
            let sessions = client
                .call(IpcCommand::ListSessions)
                .await
                .map(|v| v["sessions"].clone())
                .unwrap_or_else(|_| json!([]));
            let approvals = client
                .call(IpcCommand::ListApprovals {
                    pending_only: false,
                })
                .await
                .map(|v| v["approvals"].clone())
                .unwrap_or_else(|_| json!([]));
            let goals = client
                .call(IpcCommand::ListGoals { state: None })
                .await
                .map(|v| v["goals"].clone())
                .unwrap_or_else(|_| json!([]));
            let actors = client
                .call(IpcCommand::ListActors)
                .await
                .map(|v| v["actors"].clone())
                .unwrap_or_else(|_| json!([]));
            let mut roster = client
                .call(IpcCommand::ListRoster {
                    channel: None,
                    group_tag: None,
                    ai_only: false,
                })
                .await
                .map(|v| v["roster"].clone())
                .unwrap_or_else(|_| json!([]));
            enrich_state_visuals_in_memory(&mut conversations, &mut contacts, &mut roster);
            let responder_rules = client
                .call(IpcCommand::ResponderList { channel: None })
                .await
                .map(|v| v["rules"].clone())
                .unwrap_or_else(|_| json!([]));
            let responder_global = client
                .call(IpcCommand::ResponderGet {
                    channel: None,
                    conversation_id: None,
                    contact_id: None,
                    group_id: None,
                })
                .await
                .map(|v| v["effective"].clone())
                .unwrap_or_else(|_| json!({}));
            let responder_events_resp = client
                .call(IpcCommand::ResponderEvents {
                    channel: None,
                    conversation_id: None,
                    limit: Some(40),
                })
                .await
                .unwrap_or_else(|_| json!({ "events": [], "active_breakers": [] }));
            let responder_events = responder_events_resp["events"].clone();
            let responder_circuit_breakers = responder_events_resp["active_breakers"].clone();
            let rsi = crate::rsi::collect_live_rsi_health(home, &daemon);
            #[cfg(target_os = "macos")]
            let mut daemon = daemon;
            #[cfg(target_os = "macos")]
            let macos_permissions = macos_perms::probe();
            #[cfg(target_os = "macos")]
            if let Some(obj) = daemon.as_object_mut() {
                obj.insert("macos_permissions".into(), macos_permissions.clone());
            }
            let state_payload = json!({
                "daemon": daemon,
                "rsi": rsi,
                "channels": channels,
                "plugins": plugins,
                "conversations": conversations,
                "contacts": contacts,
                "messages": messages,
                "sessions": sessions,
                "approvals": approvals,
                "goals": goals,
                "actors": actors,
                "roster": roster,
                "responder_rules": responder_rules,
                "responder_global": responder_global,
                "responder_events": responder_events,
                "responder_circuit_breakers": responder_circuit_breakers
            });
            #[cfg(target_os = "macos")]
            let mut state_payload = state_payload;
            #[cfg(target_os = "macos")]
            if let Some(obj) = state_payload.as_object_mut() {
                obj.insert("macos_permissions".into(), macos_permissions);
            }
            write_json(&mut write_half, 200, &state_payload).await
        }
        ("GET", "/api/status") => match client.call(IpcCommand::DaemonStatus).await {
            Ok(data) => {
                #[cfg(target_os = "macos")]
                let mut data = data;
                #[cfg(target_os = "macos")]
                if let Some(obj) = data.as_object_mut() {
                    obj.insert("macos_permissions".into(), macos_perms::probe());
                }
                write_json(&mut write_half, 200, &data).await
            }
            Err(err) => write_daemon_err(&mut write_half, err).await,
        },
        ("POST", "/api/permissions/open") => {
            let req_body: Value = match serde_json::from_slice(&body_bytes) {
                Ok(v) => v,
                Err(_) => {
                    return write_json(&mut write_half, 400, &json!({"error": "invalid JSON"}))
                        .await;
                }
            };
            let Some(kind) = req_body
                .get("kind")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|k| matches!(*k, "screen_recording" | "accessibility"))
            else {
                return write_json(
                    &mut write_half,
                    400,
                    &json!({"error": "invalid or missing `kind` (expected `screen_recording` or `accessibility`)"}),
                )
                .await;
            };
            #[cfg(target_os = "macos")]
            {
                match macos_perms::open_system_settings(kind) {
                    Ok(()) => {
                        write_json(
                            &mut write_half,
                            200,
                            &json!({ "ok": true, "kind": kind, "opened": true }),
                        )
                        .await
                    }
                    Err(err) => {
                        write_json(
                            &mut write_half,
                            500,
                            &json!({ "ok": false, "kind": kind, "error": err }),
                        )
                        .await
                    }
                }
            }
            #[cfg(not(target_os = "macos"))]
            {
                write_json(
                    &mut write_half,
                    200,
                    &json!({
                        "ok": false,
                        "kind": kind,
                        "opened": false,
                        "error": "macOS permission settings are only supported on macOS"
                    }),
                )
                .await
            }
        }
        ("GET", "/api/rsi") => {
            let daemon = client
                .call(IpcCommand::DaemonStatus)
                .await
                .unwrap_or_else(|_| json!({ "running": false }));
            let rsi = crate::rsi::collect_live_rsi_health(home, &daemon);
            write_json(&mut write_half, 200, &rsi).await
        }

        // ---- Managed Platform Roster & AI Takeover ----
        ("GET", "/api/roster") => {
            let channel = query_params
                .get("channel")
                .cloned()
                .filter(|s| !s.is_empty());
            let group_tag = query_params
                .get("group_tag")
                .cloned()
                .filter(|s| !s.is_empty());
            let ai_only = query_params
                .get("ai_only")
                .is_some_and(|v| v == "true" || v == "1");
            forward_ipc(
                &mut write_half,
                client,
                IpcCommand::ListRoster {
                    channel,
                    group_tag,
                    ai_only,
                },
            )
            .await
        }
        ("POST", "/api/roster/pin") => {
            let req_body: Value = match serde_json::from_slice(&body_bytes) {
                Ok(v) => v,
                Err(_) => {
                    return write_json(&mut write_half, 400, &json!({"error": "invalid JSON"}))
                        .await;
                }
            };
            let Some(channel) = req_body
                .get("channel")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            else {
                return write_json(&mut write_half, 400, &json!({"error": "missing channel"}))
                    .await;
            };
            let Some(conversation_id) = req_body
                .get("conversation_id")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            else {
                return write_json(
                    &mut write_half,
                    400,
                    &json!({"error": "missing conversation_id"}),
                )
                .await;
            };
            let title = req_body
                .get("title")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(ToOwned::to_owned);
            let kind = parse_conversation_kind(req_body.get("kind").and_then(Value::as_str));
            let owner_name = req_body
                .get("owner_name")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(ToOwned::to_owned);
            let group_tag = req_body
                .get("group_tag")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(ToOwned::to_owned);
            forward_ipc(
                &mut write_half,
                client,
                IpcCommand::PinRosterEntry {
                    channel: channel.to_string(),
                    conversation_id: conversation_id.to_string(),
                    title,
                    kind,
                    owner_name,
                    group_tag,
                },
            )
            .await
        }
        ("POST", "/api/roster/unpin") => {
            let req_body: Value = match serde_json::from_slice(&body_bytes) {
                Ok(v) => v,
                Err(_) => {
                    return write_json(&mut write_half, 400, &json!({"error": "invalid JSON"}))
                        .await;
                }
            };
            let Some(channel) = req_body
                .get("channel")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            else {
                return write_json(&mut write_half, 400, &json!({"error": "missing channel"}))
                    .await;
            };
            let Some(conversation_id) = req_body
                .get("conversation_id")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            else {
                return write_json(
                    &mut write_half,
                    400,
                    &json!({"error": "missing conversation_id"}),
                )
                .await;
            };
            forward_ipc(
                &mut write_half,
                client,
                IpcCommand::UnpinRosterEntry {
                    channel: channel.to_string(),
                    conversation_id: conversation_id.to_string(),
                },
            )
            .await
        }
        ("POST", "/api/roster/takeover") => {
            let req_body: Value = match serde_json::from_slice(&body_bytes) {
                Ok(v) => v,
                Err(_) => {
                    return write_json(&mut write_half, 400, &json!({"error": "invalid JSON"}))
                        .await;
                }
            };
            let Some(channel) = req_body
                .get("channel")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            else {
                return write_json(&mut write_half, 400, &json!({"error": "missing channel"}))
                    .await;
            };
            let Some(conversation_id) = req_body
                .get("conversation_id")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            else {
                return write_json(
                    &mut write_half,
                    400,
                    &json!({"error": "missing conversation_id"}),
                )
                .await;
            };
            let title = req_body
                .get("title")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(ToOwned::to_owned);
            let kind = parse_conversation_kind(req_body.get("kind").and_then(Value::as_str));
            let owner_name = req_body
                .get("owner_name")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(ToOwned::to_owned);
            let actor_id = req_body
                .get("actor_id")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(ToOwned::to_owned);
            let visibility = parse_visibility(req_body.get("visibility").and_then(Value::as_str));
            forward_ipc(
                &mut write_half,
                client,
                IpcCommand::TakeoverConversation {
                    channel: channel.to_string(),
                    conversation_id: conversation_id.to_string(),
                    title,
                    kind,
                    owner_name,
                    actor_id,
                    visibility,
                },
            )
            .await
        }

        // ---- Generic Channels / Plugins / Secrets / Interactive Auth ----
        ("GET", "/api/plugins") => {
            forward_ipc(&mut write_half, client, IpcCommand::ListPlugins).await
        }
        ("POST", "/api/plugins/enable-all") => {
            let listed = match client.call(IpcCommand::ListPlugins).await {
                Ok(v) => v,
                Err(err) => return write_daemon_err(&mut write_half, err).await,
            };
            let plugins_arr = listed
                .get("plugins")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let mut enabled_ids: Vec<String> = Vec::new();
            let mut already_enabled: Vec<String> = Vec::new();
            let mut errors: Vec<Value> = Vec::new();
            for item in &plugins_arr {
                let Some(plugin_id) = item
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                else {
                    continue;
                };
                if item
                    .get("enabled")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                {
                    already_enabled.push(plugin_id.to_string());
                    continue;
                }
                match client
                    .call(IpcCommand::EnablePlugin {
                        plugin_id: plugin_id.to_string(),
                    })
                    .await
                {
                    Ok(_) => enabled_ids.push(plugin_id.to_string()),
                    Err(err) => errors.push(json!({
                        "plugin_id": plugin_id,
                        "error": err.to_string(),
                    })),
                }
            }
            let refreshed = client
                .call(IpcCommand::ListPlugins)
                .await
                .map(|v| v["plugins"].clone())
                .unwrap_or_else(|_| json!([]));
            write_json(
                &mut write_half,
                200,
                &json!({
                    "ok": errors.is_empty(),
                    "enabled": enabled_ids,
                    "already_enabled": already_enabled,
                    "errors": errors,
                    "plugins": refreshed,
                }),
            )
            .await
        }
        ("POST", "/api/plugins/enable") => {
            let req_body: Value = match serde_json::from_slice(&body_bytes) {
                Ok(v) => v,
                Err(_) => {
                    return write_json(&mut write_half, 400, &json!({"error": "invalid JSON"}))
                        .await;
                }
            };
            let Some(plugin_id) = req_body
                .get("plugin_id")
                .or_else(|| req_body.get("id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return write_json(&mut write_half, 400, &json!({"error": "missing plugin_id"}))
                    .await;
            };
            forward_ipc(
                &mut write_half,
                client,
                IpcCommand::EnablePlugin {
                    plugin_id: plugin_id.to_string(),
                },
            )
            .await
        }
        ("POST", "/api/plugins/disable") => {
            let req_body: Value = match serde_json::from_slice(&body_bytes) {
                Ok(v) => v,
                Err(_) => {
                    return write_json(&mut write_half, 400, &json!({"error": "invalid JSON"}))
                        .await;
                }
            };
            let Some(plugin_id) = req_body
                .get("plugin_id")
                .or_else(|| req_body.get("id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return write_json(&mut write_half, 400, &json!({"error": "missing plugin_id"}))
                    .await;
            };
            forward_ipc(
                &mut write_half,
                client,
                IpcCommand::DisablePlugin {
                    plugin_id: plugin_id.to_string(),
                },
            )
            .await
        }
        ("POST", p) if p.starts_with("/api/plugins/") && p.ends_with("/enable") => {
            let plugin_id = decode_segment(
                p.trim_start_matches("/api/plugins/")
                    .trim_end_matches("/enable"),
            );
            if plugin_id.trim().is_empty() {
                return write_json(&mut write_half, 400, &json!({"error": "missing plugin_id"}))
                    .await;
            }
            forward_ipc(
                &mut write_half,
                client,
                IpcCommand::EnablePlugin { plugin_id },
            )
            .await
        }
        ("POST", p) if p.starts_with("/api/plugins/") && p.ends_with("/disable") => {
            let plugin_id = decode_segment(
                p.trim_start_matches("/api/plugins/")
                    .trim_end_matches("/disable"),
            );
            if plugin_id.trim().is_empty() {
                return write_json(&mut write_half, 400, &json!({"error": "missing plugin_id"}))
                    .await;
            }
            forward_ipc(
                &mut write_half,
                client,
                IpcCommand::DisablePlugin { plugin_id },
            )
            .await
        }
        ("POST", p) if p.starts_with("/api/plugins/") && p.ends_with("/secrets/clear") => {
            let plugin_id = decode_segment(
                p.trim_start_matches("/api/plugins/")
                    .trim_end_matches("/secrets/clear"),
            );
            forward_ipc(
                &mut write_half,
                client,
                IpcCommand::ClearPluginSecrets { plugin_id },
            )
            .await
        }
        ("POST", p) if p.starts_with("/api/plugins/") && p.ends_with("/secrets") => {
            let plugin_id = decode_segment(
                p.trim_start_matches("/api/plugins/")
                    .trim_end_matches("/secrets"),
            );
            let req_body: Value = match serde_json::from_slice(&body_bytes) {
                Ok(v) => v,
                Err(_) => {
                    return write_json(&mut write_half, 400, &json!({"error": "invalid JSON"}))
                        .await;
                }
            };
            let Some(secrets_obj) = req_body.get("secrets").and_then(Value::as_object) else {
                return write_json(
                    &mut write_half,
                    400,
                    &json!({"error": "missing `secrets` object"}),
                )
                .await;
            };
            let mut secrets = BTreeMap::new();
            for (k, v) in secrets_obj {
                if let Some(s) = v.as_str() {
                    secrets.insert(k.clone(), s.to_string());
                }
            }
            let merge = req_body
                .get("merge")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let enable = req_body
                .get("enable")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            forward_ipc(
                &mut write_half,
                client,
                IpcCommand::SetPluginSecrets {
                    plugin_id,
                    secrets,
                    merge,
                    enable,
                },
            )
            .await
        }
        ("POST", p) if p.starts_with("/api/plugins/") && p.ends_with("/auth/start") => {
            let plugin_id = decode_segment(
                p.trim_start_matches("/api/plugins/")
                    .trim_end_matches("/auth/start"),
            );
            let req_body: Value = serde_json::from_slice(&body_bytes).unwrap_or(json!({}));
            let params = req_body.get("params").cloned().unwrap_or_else(|| json!({}));
            let enable = req_body.get("enable").and_then(Value::as_bool);
            forward_ipc(
                &mut write_half,
                client,
                IpcCommand::AuthStartPlugin {
                    plugin_id,
                    params,
                    enable,
                },
            )
            .await
        }
        ("POST", p) if p.starts_with("/api/plugins/auth/") && p.ends_with("/poll") => {
            let auth_session_id = decode_segment(
                p.trim_start_matches("/api/plugins/auth/")
                    .trim_end_matches("/poll"),
            );
            let req_body: Value = serde_json::from_slice(&body_bytes).unwrap_or(json!({}));
            let params = req_body.get("params").cloned().unwrap_or_else(|| json!({}));
            let enable = req_body.get("enable").and_then(Value::as_bool);
            forward_ipc(
                &mut write_half,
                client,
                IpcCommand::AuthPollPlugin {
                    auth_session_id,
                    params,
                    enable,
                },
            )
            .await
        }
        ("POST", p) if p.starts_with("/api/plugins/auth/") && p.ends_with("/cancel") => {
            let auth_session_id = decode_segment(
                p.trim_start_matches("/api/plugins/auth/")
                    .trim_end_matches("/cancel"),
            );
            forward_ipc(
                &mut write_half,
                client,
                IpcCommand::AuthCancelPlugin { auth_session_id },
            )
            .await
        }
        ("GET", "/api/actions") => {
            let channel = query_params
                .get("channel")
                .cloned()
                .filter(|s| !s.is_empty());
            forward_ipc(
                &mut write_half,
                client,
                IpcCommand::ListPluginActions { channel },
            )
            .await
        }
        ("POST", "/api/actions/invoke") => {
            let req_body: Value = match serde_json::from_slice(&body_bytes) {
                Ok(v) => v,
                Err(_) => {
                    return write_json(&mut write_half, 400, &json!({"error": "invalid JSON"}))
                        .await;
                }
            };
            let Some(channel) = req_body
                .get("channel")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            else {
                return write_json(&mut write_half, 400, &json!({"error": "missing channel"}))
                    .await;
            };
            let Some(action) = req_body
                .get("action")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            else {
                return write_json(&mut write_half, 400, &json!({"error": "missing action"})).await;
            };
            let params = req_body.get("params").cloned().unwrap_or_else(|| json!({}));
            let approved = req_body
                .get("approved")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            forward_ipc(
                &mut write_half,
                client,
                IpcCommand::InvokePluginAction {
                    channel: channel.to_string(),
                    action: action.to_string(),
                    params,
                    approved,
                },
            )
            .await
        }
        ("POST", "/api/locate") => {
            let req_body: Value = match serde_json::from_slice(&body_bytes) {
                Ok(v) => v,
                Err(_) => {
                    return write_json(&mut write_half, 400, &json!({"error": "invalid JSON"}))
                        .await;
                }
            };
            let Some(channel) = req_body
                .get("channel")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return write_json(&mut write_half, 400, &json!({"error": "missing channel"}))
                    .await;
            };
            let raw_conversation_id = req_body
                .get("conversation_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            let raw_target_id = req_body
                .get("target_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            let effective_target_id = raw_target_id
                .clone()
                .or_else(|| raw_conversation_id.clone());
            let effective_conversation_id = raw_conversation_id
                .clone()
                .or_else(|| raw_target_id.clone());

            let explicit_kind = req_body
                .get("kind")
                .or_else(|| req_body.get("target_kind"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            let mut display_name = req_body
                .get("display_name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);

            if effective_target_id.is_none() && display_name.is_none() {
                return write_json(
                    &mut write_half,
                    400,
                    &json!({"error": "missing target_id or display_name"}),
                )
                .await;
            }

            // Auto-resolve missing display_name and/or kind from live conversations,
            // contacts, or roster when the caller only passed `channel` + `conversation_id`/`target_id`.
            let mut resolved_kind = explicit_kind.clone();
            if let Some(ref tid) = effective_target_id
                && (display_name.is_none() || resolved_kind.is_none())
            {
                resolve_locate_metadata(
                    client,
                    channel,
                    tid,
                    &mut display_name,
                    &mut resolved_kind,
                )
                .await;
            }

            let kind_value = resolved_kind
                .as_deref()
                .unwrap_or("conversation")
                .to_string();
            let target_kind = normalize_locate_target_kind(&kind_value);

            let mut params = serde_json::Map::new();
            params.insert("target_kind".into(), json!(target_kind));
            params.insert("kind".into(), json!(kind_value));
            if let Some(ref cid) = effective_conversation_id {
                params.insert("conversation_id".into(), json!(cid));
            }
            if let Some(ref tid) = effective_target_id {
                params.insert("target_id".into(), json!(tid));
            }
            if let Some(ref name) = display_name {
                params.insert("display_name".into(), json!(name));
            }
            for passthrough in ["message_id", "team_id", "subject"] {
                if let Some(val) = req_body
                    .get(passthrough)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    params.insert(passthrough.into(), json!(val));
                }
            }

            match client
                .call(IpcCommand::InvokePluginAction {
                    channel: channel.to_string(),
                    action: "locate_target".to_string(),
                    params: Value::Object(params),
                    approved: false,
                })
                .await
            {
                Ok(resp) => {
                    let payload = build_locate_ok_response(
                        channel,
                        effective_conversation_id.as_deref(),
                        &resp,
                    );
                    write_json(&mut write_half, 200, &payload).await
                }
                Err(emo_daemon::DaemonError::Ipc { code, message }) => {
                    let unsupported = code == "not_found"
                        || message.contains("does not declare extension action")
                        || message.contains("has no active plugin");
                    let user_msg = if unsupported {
                        format!("当前渠道（{channel}）暂不支持在原应用中定位并高亮")
                    } else {
                        message
                    };
                    let hint = if unsupported {
                        json!("该渠道插件未声明原应用定位动作")
                    } else {
                        Value::Null
                    };
                    write_json(
                        &mut write_half,
                        200,
                        &json!({
                            "ok": true,
                            "channel": channel,
                            "conversation_id": effective_conversation_id,
                            "located": false,
                            "precision": "unsupported",
                            "app": Value::Null,
                            "rect": Value::Null,
                            "message": user_msg,
                            "hint": hint
                        }),
                    )
                    .await
                }
                Err(err) => {
                    write_json(&mut write_half, 502, &json!({"error": err.to_string()})).await
                }
            }
        }

        // ---- Conversations, Contacts, On-Demand History & Compose ----
        ("GET", "/api/conversations") => {
            let channel = query_params
                .get("channel")
                .cloned()
                .filter(|s| !s.trim().is_empty());
            forward_ipc(
                &mut write_half,
                client,
                IpcCommand::ListConversations { channel },
            )
            .await
        }
        ("GET", "/api/contacts") => {
            let channel = query_params
                .get("channel")
                .cloned()
                .filter(|s| !s.is_empty());
            let q = query_params.get("query").cloned().filter(|s| !s.is_empty());
            let limit = query_params
                .get("limit")
                .and_then(|s| s.parse::<usize>().ok());
            forward_ipc(
                &mut write_half,
                client,
                IpcCommand::ListContacts {
                    channel,
                    query: q,
                    limit,
                },
            )
            .await
        }
        ("GET", "/api/messages") | ("GET", "/api/history") => {
            let Some(channel) = query_params
                .get("channel")
                .cloned()
                .filter(|s| !s.is_empty())
            else {
                return write_json(
                    &mut write_half,
                    400,
                    &json!({"error": "missing `channel` query parameter"}),
                )
                .await;
            };
            let Some(conversation_id) = query_params
                .get("conversation_id")
                .or_else(|| query_params.get("conversation"))
                .cloned()
                .filter(|s| !s.is_empty())
            else {
                return write_json(
                    &mut write_half,
                    400,
                    &json!({"error": "missing `conversation_id` query parameter"}),
                )
                .await;
            };
            let limit = query_params
                .get("limit")
                .and_then(|s| s.parse::<usize>().ok());
            forward_ipc(
                &mut write_half,
                client,
                IpcCommand::FetchMessages {
                    channel,
                    conversation_id,
                    limit,
                },
            )
            .await
        }
        ("POST", "/api/messages/prepare") => {
            let req_body: Value = match serde_json::from_slice(&body_bytes) {
                Ok(v) => v,
                Err(_) => {
                    return write_json(&mut write_half, 400, &json!({"error": "invalid JSON"}))
                        .await;
                }
            };
            let Some(channel) = req_body
                .get("channel")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            else {
                return write_json(&mut write_half, 400, &json!({"error": "missing channel"}))
                    .await;
            };
            let Some(target) = req_body
                .get("target")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            else {
                return write_json(&mut write_half, 400, &json!({"error": "missing target"})).await;
            };
            let Some(text) = req_body
                .get("text")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            else {
                return write_json(&mut write_half, 400, &json!({"error": "missing text"})).await;
            };
            let reply_to = req_body
                .get("reply_to")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            let session_id = req_body
                .get("session_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            let ttl_ms = req_body.get("ttl_ms").and_then(Value::as_u64);
            let contact_id = req_body
                .get("contact_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            let group_id = req_body
                .get("group_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            forward_ipc(
                &mut write_half,
                client,
                IpcCommand::PrepareSend {
                    channel: channel.to_string(),
                    target: target.to_string(),
                    text: text.to_string(),
                    reply_to,
                    session_id,
                    ttl_ms,
                    contact_id,
                    group_id,
                },
            )
            .await
        }

        // ---- Approvals ----
        ("POST", p) if p.starts_with("/api/approvals/") && p.ends_with("/approve") => {
            let approval_id = decode_segment(
                p.trim_start_matches("/api/approvals/")
                    .trim_end_matches("/approve"),
            );
            let req_body: Value = serde_json::from_slice(&body_bytes).unwrap_or(Value::Null);
            let expected_sha = req_body
                .get("expected_body_sha256")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            forward_ipc(
                &mut write_half,
                client,
                IpcCommand::ApproveSend {
                    approval_id,
                    expected_body_sha256: expected_sha,
                },
            )
            .await
        }
        ("POST", p) if p.starts_with("/api/approvals/") && p.ends_with("/reject") => {
            let approval_id = decode_segment(
                p.trim_start_matches("/api/approvals/")
                    .trim_end_matches("/reject"),
            );
            forward_ipc(
                &mut write_half,
                client,
                IpcCommand::RejectSend { approval_id },
            )
            .await
        }

        // ---- Stage 2 Sessions & Handoffs ----
        ("POST", "/api/sessions") => {
            let req_body: Value = match serde_json::from_slice(&body_bytes) {
                Ok(v) => v,
                Err(_) => {
                    return write_json(&mut write_half, 400, &json!({"error": "invalid JSON"}))
                        .await;
                }
            };
            let Some(channel) = req_body
                .get("channel")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            else {
                return write_json(&mut write_half, 400, &json!({"error": "missing channel"}))
                    .await;
            };
            let Some(conversation_id) = req_body
                .get("conversation_id")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            else {
                return write_json(
                    &mut write_half,
                    400,
                    &json!({"error": "missing conversation_id"}),
                )
                .await;
            };
            let assigned_actor = req_body
                .get("assigned_actor")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(ToOwned::to_owned);
            let assigned_visibility =
                parse_visibility(req_body.get("assigned_visibility").and_then(Value::as_str));
            forward_ipc(
                &mut write_half,
                client,
                IpcCommand::CreateSession {
                    channel: channel.to_string(),
                    conversation_id: conversation_id.to_string(),
                    assigned_actor,
                    assigned_visibility,
                },
            )
            .await
        }
        ("POST", p) if p.starts_with("/api/sessions/") && p.ends_with("/handoff") => {
            let session_id = decode_segment(
                p.trim_start_matches("/api/sessions/")
                    .trim_end_matches("/handoff"),
            );
            let req_body: Value = match serde_json::from_slice(&body_bytes) {
                Ok(v) => v,
                Err(_) => {
                    return write_json(&mut write_half, 400, &json!({"error": "invalid JSON"}))
                        .await;
                }
            };
            let Some(to_actor) = req_body
                .get("to_actor")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            else {
                return write_json(&mut write_half, 400, &json!({"error": "missing to_actor"}))
                    .await;
            };
            let target_visibility =
                parse_visibility(req_body.get("target_visibility").and_then(Value::as_str));
            let expected_revision = req_body.get("expected_revision").and_then(Value::as_u64);
            let note = req_body
                .get("note")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            forward_ipc(
                &mut write_half,
                client,
                IpcCommand::HandoffSession {
                    session_id,
                    to_actor: to_actor.to_string(),
                    target_visibility,
                    expected_revision,
                    note,
                },
            )
            .await
        }
        ("POST", p) if p.starts_with("/api/sessions/") && p.ends_with("/resolve") => {
            let session_id = decode_segment(
                p.trim_start_matches("/api/sessions/")
                    .trim_end_matches("/resolve"),
            );
            forward_ipc(
                &mut write_half,
                client,
                IpcCommand::ResolveSession { session_id },
            )
            .await
        }

        // ---- Stage 3 Goals & Dispatch ----
        ("POST", "/api/goals") => {
            let req_body: Value = match serde_json::from_slice(&body_bytes) {
                Ok(v) => v,
                Err(_) => {
                    return write_json(&mut write_half, 400, &json!({"error": "invalid JSON"}))
                        .await;
                }
            };
            let Some(description) = req_body
                .get("description")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            else {
                return write_json(
                    &mut write_half,
                    400,
                    &json!({"error": "missing description"}),
                )
                .await;
            };
            let steps: Vec<GoalStepSpec> = match req_body.get("steps") {
                Some(v) => match serde_json::from_value(v.clone()) {
                    Ok(s) => s,
                    Err(e) => {
                        return write_json(
                            &mut write_half,
                            400,
                            &json!({"error": format!("invalid steps: {e}")}),
                        )
                        .await;
                    }
                },
                None => {
                    return write_json(&mut write_half, 400, &json!({"error": "missing steps"}))
                        .await;
                }
            };
            let budget: Option<GoalBudget> = req_body
                .get("budget")
                .and_then(|v| serde_json::from_value(v.clone()).ok());
            let channel = req_body
                .get("channel")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(ToOwned::to_owned);
            let target = req_body
                .get("target")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(ToOwned::to_owned);
            let auto_dispatch = req_body
                .get("auto_dispatch")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            forward_ipc(
                &mut write_half,
                client,
                IpcCommand::CreateGoal {
                    description: description.to_string(),
                    channel,
                    target,
                    steps,
                    budget,
                    auto_dispatch,
                },
            )
            .await
        }
        ("POST", p) if p.starts_with("/api/goals/") && p.ends_with("/dispatch") => {
            let goal_id = decode_segment(
                p.trim_start_matches("/api/goals/")
                    .trim_end_matches("/dispatch"),
            );
            forward_ipc(
                &mut write_half,
                client,
                IpcCommand::DispatchGoal { goal_id },
            )
            .await
        }
        ("POST", p)
            if p.starts_with("/api/goals/") && (p.ends_with("/run") || p.ends_with("/advance")) =>
        {
            let suffix = if p.ends_with("/advance") {
                "/advance"
            } else {
                "/run"
            };
            let goal_id =
                decode_segment(p.trim_start_matches("/api/goals/").trim_end_matches(suffix));
            forward_ipc(&mut write_half, client, IpcCommand::RunGoal { goal_id }).await
        }
        ("POST", p) if p.starts_with("/api/goals/") && p.ends_with("/cancel") => {
            let goal_id = decode_segment(
                p.trim_start_matches("/api/goals/")
                    .trim_end_matches("/cancel"),
            );
            forward_ipc(&mut write_half, client, IpcCommand::CancelGoal { goal_id }).await
        }

        // ---- Two-Level Cascading AI Responder Configuration ----
        ("GET", "/api/responder") => {
            let channel = query_params
                .get("channel")
                .cloned()
                .filter(|s| !s.is_empty());
            let conversation_id = query_params
                .get("conversation_id")
                .or_else(|| query_params.get("conversation"))
                .cloned()
                .filter(|s| !s.is_empty());
            let contact_id = query_params
                .get("contact_id")
                .or_else(|| query_params.get("contact"))
                .cloned()
                .filter(|s| !s.is_empty());
            let group_id = query_params
                .get("group_id")
                .or_else(|| query_params.get("group"))
                .cloned()
                .filter(|s| !s.is_empty());
            forward_ipc(
                &mut write_half,
                client,
                IpcCommand::ResponderGet {
                    channel,
                    conversation_id,
                    contact_id,
                    group_id,
                },
            )
            .await
        }
        ("GET", "/api/responder/rules") => {
            let channel = query_params
                .get("channel")
                .cloned()
                .filter(|s| !s.is_empty());
            forward_ipc(
                &mut write_half,
                client,
                IpcCommand::ResponderList { channel },
            )
            .await
        }
        ("GET", "/api/responder/events") => {
            let channel = query_params
                .get("channel")
                .cloned()
                .filter(|s| !s.is_empty());
            let conversation_id = query_params
                .get("conversation_id")
                .or_else(|| query_params.get("conversation"))
                .cloned()
                .filter(|s| !s.is_empty());
            let limit = query_params
                .get("limit")
                .and_then(|s| s.parse::<usize>().ok());
            forward_ipc(
                &mut write_half,
                client,
                IpcCommand::ResponderEvents {
                    channel,
                    conversation_id,
                    limit,
                },
            )
            .await
        }
        ("POST", "/api/responder/global") => {
            let req_body: Value = match serde_json::from_slice(&body_bytes) {
                Ok(v) => v,
                Err(_) => {
                    return write_json(&mut write_half, 400, &json!({"error": "invalid JSON"}))
                        .await;
                }
            };
            let harness = req_body
                .get("harness")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let model = req_body
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let policy = match req_body.get("policy").and_then(Value::as_str) {
                None => ResponderPolicy::RequireApproval,
                Some(raw) => match ResponderPolicy::parse(raw) {
                    Some(p) => p,
                    None => {
                        return write_json(
                            &mut write_half,
                            400,
                            &json!({"error": format!("invalid policy: {raw}")}),
                        )
                        .await;
                    }
                },
            };
            let max_auto_turns_per_min = req_body
                .get("max_auto_turns_per_min")
                .and_then(Value::as_u64)
                .map(|v| v as u32);
            forward_ipc(
                &mut write_half,
                client,
                IpcCommand::ResponderSetGlobal {
                    harness,
                    model,
                    policy,
                    max_auto_turns_per_min,
                },
            )
            .await
        }
        ("POST", "/api/responder/target") => {
            let req_body: Value = match serde_json::from_slice(&body_bytes) {
                Ok(v) => v,
                Err(_) => {
                    return write_json(&mut write_half, 400, &json!({"error": "invalid JSON"}))
                        .await;
                }
            };
            let Some(scope) = req_body
                .get("scope")
                .and_then(Value::as_str)
                .and_then(ResponderScope::parse)
            else {
                return write_json(
                    &mut write_half,
                    400,
                    &json!({"error": "invalid or missing scope (conversation|contact|group)"}),
                )
                .await;
            };
            let Some(channel) = req_body
                .get("channel")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            else {
                return write_json(&mut write_half, 400, &json!({"error": "missing channel"}))
                    .await;
            };
            let Some(target_id) = req_body
                .get("target_id")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            else {
                return write_json(&mut write_half, 400, &json!({"error": "missing target_id"}))
                    .await;
            };
            let harness = req_body
                .get("harness")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let model = req_body
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let policy = match req_body.get("policy").and_then(Value::as_str) {
                None => ResponderPolicy::RequireApproval,
                Some(raw) => match ResponderPolicy::parse(raw) {
                    Some(p) => p,
                    None => {
                        return write_json(
                            &mut write_half,
                            400,
                            &json!({"error": format!("invalid policy: {raw}")}),
                        )
                        .await;
                    }
                },
            };
            let max_auto_turns_per_min = req_body
                .get("max_auto_turns_per_min")
                .and_then(Value::as_u64)
                .map(|v| v as u32);
            forward_ipc(
                &mut write_half,
                client,
                IpcCommand::ResponderSetTarget {
                    scope,
                    channel: channel.to_string(),
                    target_id: target_id.to_string(),
                    harness,
                    model,
                    policy,
                    max_auto_turns_per_min,
                },
            )
            .await
        }
        ("POST", "/api/responder/clear") => {
            let req_body: Value = match serde_json::from_slice(&body_bytes) {
                Ok(v) => v,
                Err(_) => {
                    return write_json(&mut write_half, 400, &json!({"error": "invalid JSON"}))
                        .await;
                }
            };
            let Some(scope) = req_body
                .get("scope")
                .and_then(Value::as_str)
                .and_then(ResponderScope::parse)
            else {
                return write_json(
                    &mut write_half,
                    400,
                    &json!({"error": "invalid or missing scope (conversation|contact|group)"}),
                )
                .await;
            };
            let Some(channel) = req_body
                .get("channel")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            else {
                return write_json(&mut write_half, 400, &json!({"error": "missing channel"}))
                    .await;
            };
            let Some(target_id) = req_body
                .get("target_id")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            else {
                return write_json(&mut write_half, 400, &json!({"error": "missing target_id"}))
                    .await;
            };
            forward_ipc(
                &mut write_half,
                client,
                IpcCommand::ResponderClearTarget {
                    scope,
                    channel: channel.to_string(),
                    target_id: target_id.to_string(),
                },
            )
            .await
        }

        // ---- Mobile & HarmonyOS E2EE QR Pairing ----
        ("POST", "/api/pair/start") => {
            let req_body: Value = if body_bytes.is_empty() {
                json!({})
            } else {
                match serde_json::from_slice(&body_bytes) {
                    Ok(v) => v,
                    Err(_) => {
                        return write_json(&mut write_half, 400, &json!({"error": "invalid JSON"}))
                            .await;
                    }
                }
            };
            let bind = match req_body.get("bind") {
                None | Some(Value::Null) => "127.0.0.1:0".to_string(),
                Some(Value::String(s)) => {
                    let trimmed = s.trim();
                    if trimmed.is_empty() {
                        "127.0.0.1:0".to_string()
                    } else {
                        trimmed.to_string()
                    }
                }
                Some(_) => {
                    return write_json(
                        &mut write_half,
                        400,
                        &json!({"error": "invalid `bind`: expected string"}),
                    )
                    .await;
                }
            };
            let endpoint = req_body
                .get("endpoint")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            let relay = req_body
                .get("relay")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            let device_name = req_body
                .get("device_name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            let ttl_ms = req_body.get("ttl_ms").and_then(Value::as_u64);

            let listener_resp = match client
                .call(IpcCommand::PairStartListener { bind: Some(bind) })
                .await
            {
                Ok(v) => v,
                Err(err) => return write_daemon_err(&mut write_half, err).await,
            };

            let offer = match client
                .call(IpcCommand::PairCreate {
                    endpoint,
                    relay,
                    device_name,
                    ttl_ms,
                })
                .await
            {
                Ok(v) => v,
                Err(err) => return write_daemon_err(&mut write_half, err).await,
            };

            let uri = offer["uri"].as_str().unwrap_or("");
            let rendered = match render_qr(uri) {
                Ok(qr) => qr,
                Err(err) => {
                    return write_json(
                        &mut write_half,
                        500,
                        &json!({"error": format!("failed to render QR code: {err}")}),
                    )
                    .await;
                }
            };
            let code = uri
                .split_once('?')
                .and_then(|(_, q)| parse_query_params(Some(q)).remove("code"))
                .unwrap_or_default();
            let bind_addr = offer["bound_addr"]
                .as_str()
                .or_else(|| listener_resp["bound_addr"].as_str())
                .unwrap_or("");
            let expires_at_ms = offer["expires_at_ms"].as_u64().unwrap_or(0);
            let active = offer["listening"]
                .as_bool()
                .or_else(|| listener_resp["listening"].as_bool())
                .unwrap_or(true);

            write_json(
                &mut write_half,
                200,
                &json!({
                    "ok": true,
                    "active": active,
                    "uri": uri,
                    "code": code,
                    "bind_addr": bind_addr,
                    "expires_at_ms": expires_at_ms,
                    "qr_svg": rendered.svg,
                    "qr_viewbox_size": rendered.viewbox_size,
                    "qr_svg_path": rendered.svg_path,
                    "key_fingerprint": offer["key_fingerprint"].as_str().unwrap_or(""),
                    "pairing_id": offer["pairing_id"],
                    "endpoint": offer["endpoint"],
                    "ttl_ms": offer["ttl_ms"],
                }),
            )
            .await
        }
        ("POST", "/api/pair/stop") => match client.call(IpcCommand::PairStopListener).await {
            Ok(resp) => {
                write_json(
                    &mut write_half,
                    200,
                    &json!({
                        "ok": true,
                        "active": false,
                        "stopped": resp["stopped"].as_bool().unwrap_or(false),
                    }),
                )
                .await
            }
            Err(err) => write_daemon_err(&mut write_half, err).await,
        },

        _ => write_json(&mut write_half, 404, &json!({"error": "not found"})).await,
    }
}

/// Cross-enriches `conversations`, `contacts`, and `roster` payloads purely in memory
/// with sanitized `avatar`, `owner_name`, and `owner_avatar` fields (never touching disk).
fn enrich_state_visuals_in_memory(
    conversations: &mut Value,
    contacts: &mut Value,
    roster: &mut Value,
) {
    #[derive(Default)]
    struct VisualMeta {
        avatar: Option<String>,
        owner_name: Option<String>,
        owner_avatar: Option<String>,
    }

    let mut by_key: BTreeMap<(String, String), VisualMeta> = BTreeMap::new();

    // 1. Harvest sanitized avatars & owner info from conversations and contacts.
    if let Some(arr) = conversations.as_array_mut() {
        for item in arr {
            let Some(obj) = item.as_object_mut() else {
                continue;
            };
            let clean_av = obj
                .get("avatar")
                .and_then(Value::as_str)
                .and_then(sanitize_avatar_data_uri);
            match clean_av {
                Some(ref s) => {
                    obj.insert("avatar".into(), json!(s));
                }
                None => {
                    obj.remove("avatar");
                }
            }
            let clean_oa = obj
                .get("owner_avatar")
                .and_then(Value::as_str)
                .and_then(sanitize_avatar_data_uri);
            match clean_oa {
                Some(ref s) => {
                    obj.insert("owner_avatar".into(), json!(s));
                }
                None => {
                    obj.remove("owner_avatar");
                }
            }
            let clean_on = obj
                .get("owner_name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            if let (Some(ch), Some(cid)) = (
                obj.get("channel").and_then(Value::as_str),
                obj.get("conversation_id").and_then(Value::as_str),
            ) {
                let slot = by_key.entry((ch.to_owned(), cid.to_owned())).or_default();
                if clean_av.is_some() {
                    slot.avatar = clean_av;
                }
                if clean_on.is_some() {
                    slot.owner_name = clean_on;
                }
                if clean_oa.is_some() {
                    slot.owner_avatar = clean_oa;
                }
            }
        }
    }

    if let Some(arr) = contacts.as_array_mut() {
        for item in arr {
            let Some(obj) = item.as_object_mut() else {
                continue;
            };
            let clean_av = obj
                .get("avatar")
                .and_then(Value::as_str)
                .and_then(sanitize_avatar_data_uri);
            match clean_av {
                Some(ref s) => {
                    obj.insert("avatar".into(), json!(s));
                }
                None => {
                    obj.remove("avatar");
                }
            }
            if let (Some(ch), Some(cid)) = (
                obj.get("channel").and_then(Value::as_str),
                obj.get("contact_id").and_then(Value::as_str),
            ) {
                let slot = by_key.entry((ch.to_owned(), cid.to_owned())).or_default();
                if slot.avatar.is_none() && clean_av.is_some() {
                    slot.avatar = clean_av;
                }
            }
        }
    }

    // 2. Apply cross-enriched visuals onto conversations, contacts, and roster in RAM.
    if let Some(arr) = conversations.as_array_mut() {
        for item in arr {
            let Some(obj) = item.as_object_mut() else {
                continue;
            };
            if let (Some(ch), Some(cid)) = (
                obj.get("channel")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                obj.get("conversation_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            ) && let Some(meta) = by_key.get(&(ch, cid))
            {
                if !obj.contains_key("avatar")
                    && let Some(ref av) = meta.avatar
                {
                    obj.insert("avatar".into(), json!(av));
                }
                if !obj.contains_key("owner_name")
                    && let Some(ref on) = meta.owner_name
                {
                    obj.insert("owner_name".into(), json!(on));
                }
                if !obj.contains_key("owner_avatar")
                    && let Some(ref oa) = meta.owner_avatar
                {
                    obj.insert("owner_avatar".into(), json!(oa));
                }
            }
        }
    }

    if let Some(arr) = contacts.as_array_mut() {
        for item in arr {
            let Some(obj) = item.as_object_mut() else {
                continue;
            };
            if let (Some(ch), Some(cid)) = (
                obj.get("channel")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                obj.get("contact_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            ) && let Some(meta) = by_key.get(&(ch, cid))
            {
                if !obj.contains_key("avatar")
                    && let Some(ref av) = meta.avatar
                {
                    obj.insert("avatar".into(), json!(av));
                }
                if !obj.contains_key("owner_name")
                    && let Some(ref on) = meta.owner_name
                {
                    obj.insert("owner_name".into(), json!(on));
                }
                if !obj.contains_key("owner_avatar")
                    && let Some(ref oa) = meta.owner_avatar
                {
                    obj.insert("owner_avatar".into(), json!(oa));
                }
            }
        }
    }

    if let Some(arr) = roster.as_array_mut() {
        for item in arr {
            let Some(obj) = item.as_object_mut() else {
                continue;
            };
            // Sanitize any existing avatar fields on roster items too.
            if let Some(clean_av) = obj
                .get("avatar")
                .and_then(Value::as_str)
                .and_then(sanitize_avatar_data_uri)
            {
                obj.insert("avatar".into(), json!(clean_av));
            } else {
                obj.remove("avatar");
            }
            if let Some(clean_oa) = obj
                .get("owner_avatar")
                .and_then(Value::as_str)
                .and_then(sanitize_avatar_data_uri)
            {
                obj.insert("owner_avatar".into(), json!(clean_oa));
            } else {
                obj.remove("owner_avatar");
            }

            if let (Some(ch), Some(cid)) = (
                obj.get("channel_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                obj.get("conversation_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            ) && let Some(meta) = by_key.get(&(ch, cid))
            {
                if !obj.contains_key("avatar")
                    && let Some(ref av) = meta.avatar
                {
                    obj.insert("avatar".into(), json!(av));
                }
                if !obj.contains_key("owner_name")
                    && let Some(ref on) = meta.owner_name
                {
                    obj.insert("owner_name".into(), json!(on));
                }
                if !obj.contains_key("owner_avatar")
                    && let Some(ref oa) = meta.owner_avatar
                {
                    obj.insert("owner_avatar".into(), json!(oa));
                }
            }
        }
    }
}

async fn forward_ipc<W: AsyncWriteExt + Unpin>(
    writer: &mut W,
    client: &IpcClient,
    cmd: IpcCommand,
) -> Result<(), String> {
    match client.call(cmd).await {
        Ok(data) => write_json(writer, 200, &data).await,
        Err(err) => write_daemon_err(writer, err).await,
    }
}

async fn write_daemon_err<W: AsyncWriteExt + Unpin>(
    writer: &mut W,
    err: emo_daemon::DaemonError,
) -> Result<(), String> {
    match err {
        emo_daemon::DaemonError::Ipc { code, message } => {
            let status = match code.as_str() {
                "invalid_input" | "invalid_request" => 400,
                "forbidden" | "unauthorized" => 403,
                "not_found" => 404,
                _ => 409,
            };
            write_json(
                writer,
                status,
                &json!({"error_code": code, "error": message}),
            )
            .await
        }
        other => write_json(writer, 502, &json!({"error": other.to_string()})).await,
    }
}

fn parse_visibility(raw: Option<&str>) -> Option<Visibility> {
    match raw {
        Some("source_body") => Some(Visibility::SourceBody),
        Some("handoff_payload") => Some(Visibility::HandoffPayload),
        Some("metadata") => Some(Visibility::Metadata),
        _ => None,
    }
}

fn parse_conversation_kind(raw: Option<&str>) -> Option<PluginConversationKind> {
    match raw {
        Some("direct") => Some(PluginConversationKind::Direct),
        Some("group") => Some(PluginConversationKind::Group),
        Some("channel") => Some(PluginConversationKind::Channel),
        _ => None,
    }
}

fn parse_query_params(query: Option<&str>) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    let Some(q) = query else {
        return map;
    };
    for pair in q.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            map.insert(decode_segment(k), decode_segment(v));
        }
    }
    map
}

fn decode_segment(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(h), Some(l)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2]))
        {
            out.push((h << 4) | l);
            i += 3;
            continue;
        }
        if bytes[i] == b'+' {
            out.push(b' ');
        } else {
            out.push(bytes[i]);
        }
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| raw.to_string())
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

async fn write_json<W: AsyncWriteExt + Unpin>(
    writer: &mut W,
    status: u16,
    value: &Value,
) -> Result<(), String> {
    let body = serde_json::to_vec(value).map_err(|e| e.to_string())?;
    write_response(writer, status, "application/json; charset=utf-8", &body).await
}

async fn write_response<W: AsyncWriteExt + Unpin>(
    writer: &mut W,
    status: u16,
    content_type: &str,
    body: &[u8],
) -> Result<(), String> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        413 => "Payload Too Large",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        _ => "Error",
    };
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-store\r\n\
         X-Content-Type-Options: nosniff\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    writer
        .write_all(header.as_bytes())
        .await
        .map_err(|e| e.to_string())?;
    writer.write_all(body).await.map_err(|e| e.to_string())?;
    writer.flush().await.map_err(|e| e.to_string())
}

fn normalize_locate_target_kind(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "contact" | "friend" | "colleague" | "user" | "person" => "contact",
        "group_owner" => "group_owner",
        _ => "conversation",
    }
}

fn match_locate_metadata_in_conversations(
    resp: &Value,
    target_id: &str,
    display_name: &mut Option<String>,
    resolved_kind: &mut Option<String>,
) {
    let items = resp
        .get("conversations")
        .or_else(|| resp.pointer("/data/conversations"))
        .and_then(Value::as_array);
    let Some(items) = items else {
        return;
    };
    for item in items {
        let cid = item
            .get("conversation_id")
            .or_else(|| item.get("id"))
            .and_then(Value::as_str)
            .map(str::trim);
        if cid != Some(target_id) {
            continue;
        }
        if display_name.is_none()
            && let Some(title) = item
                .get("title")
                .or_else(|| item.get("display_name"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        {
            *display_name = Some(title.to_owned());
        }
        if resolved_kind.is_none() {
            let kind = item
                .get("kind")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("conversation");
            *resolved_kind = Some(kind.to_owned());
        }
        return;
    }
}

fn match_locate_metadata_in_contacts(
    resp: &Value,
    target_id: &str,
    display_name: &mut Option<String>,
    resolved_kind: &mut Option<String>,
) {
    let items = resp
        .get("contacts")
        .or_else(|| resp.pointer("/data/contacts"))
        .and_then(Value::as_array);
    let Some(items) = items else {
        return;
    };
    for item in items {
        let cid = item
            .get("contact_id")
            .or_else(|| item.get("id"))
            .and_then(Value::as_str)
            .map(str::trim);
        let handle = item.get("handle").and_then(Value::as_str).map(str::trim);
        if cid != Some(target_id) && handle != Some(target_id) {
            continue;
        }
        if display_name.is_none()
            && let Some(name) = item
                .get("display_name")
                .or_else(|| item.get("name"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        {
            *display_name = Some(name.to_owned());
        }
        if resolved_kind.is_none() {
            *resolved_kind = Some("contact".to_owned());
        }
        return;
    }
}

fn match_locate_metadata_in_roster(
    resp: &Value,
    target_id: &str,
    display_name: &mut Option<String>,
    resolved_kind: &mut Option<String>,
) {
    let items = resp
        .get("entries")
        .or_else(|| resp.get("roster"))
        .or_else(|| resp.pointer("/data/entries"))
        .and_then(Value::as_array);
    let Some(items) = items else {
        return;
    };
    for item in items {
        let tid = item
            .get("target_id")
            .or_else(|| item.get("conversation_id"))
            .and_then(Value::as_str)
            .map(str::trim);
        let handle = item.get("handle").and_then(Value::as_str).map(str::trim);
        if tid != Some(target_id) && handle != Some(target_id) {
            continue;
        }
        if display_name.is_none()
            && let Some(name) = item
                .get("display_name")
                .or_else(|| item.get("title"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        {
            *display_name = Some(name.to_owned());
        }
        if resolved_kind.is_none() {
            let kind = item
                .get("kind")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("conversation");
            *resolved_kind = Some(kind.to_owned());
        }
        return;
    }
}

async fn resolve_locate_metadata(
    client: &IpcClient,
    channel: &str,
    target_id: &str,
    display_name: &mut Option<String>,
    resolved_kind: &mut Option<String>,
) {
    let lookup_timeout = std::time::Duration::from_secs(2);
    if let Ok(Ok(convs)) = tokio::time::timeout(
        lookup_timeout,
        client.call(IpcCommand::ListConversations {
            channel: Some(channel.to_string()),
        }),
    )
    .await
    {
        match_locate_metadata_in_conversations(&convs, target_id, display_name, resolved_kind);
    }
    if display_name.is_some() && resolved_kind.is_some() {
        return;
    }

    if let Ok(Ok(contacts)) = tokio::time::timeout(
        lookup_timeout,
        client.call(IpcCommand::ListContacts {
            channel: Some(channel.to_string()),
            query: None,
            limit: Some(200),
        }),
    )
    .await
    {
        match_locate_metadata_in_contacts(&contacts, target_id, display_name, resolved_kind);
    }
    if display_name.is_some() && resolved_kind.is_some() {
        return;
    }

    if let Ok(Ok(roster)) = tokio::time::timeout(
        lookup_timeout,
        client.call(IpcCommand::ListRoster {
            channel: Some(channel.to_string()),
            group_tag: None,
            ai_only: false,
        }),
    )
    .await
    {
        match_locate_metadata_in_roster(&roster, target_id, display_name, resolved_kind);
    }
}

fn build_locate_ok_response(channel: &str, conversation_id: Option<&str>, resp: &Value) -> Value {
    let data = resp.get("data").unwrap_or(resp);
    let located = data.get("located").and_then(Value::as_bool).unwrap_or(true);
    let precision = match data
        .get("precision")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(p) => json!(p),
        None => {
            if located {
                json!("window_fallback")
            } else {
                json!("unsupported")
            }
        }
    };
    let app = data.get("app").cloned().unwrap_or(Value::Null);
    let rect = data.get("rect").cloned().unwrap_or(Value::Null);
    let hint = data.get("hint").cloned().unwrap_or(Value::Null);
    let message = data
        .get("message")
        .or_else(|| data.get("detail"))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| {
            if located {
                if let Some(app_name) = app.as_str() {
                    format!("已在 {app_name} 中定位并高亮")
                } else {
                    "已在原应用中定位并高亮".to_string()
                }
            } else {
                format!("未能在 {channel} 中定位目标")
            }
        });
    json!({
        "ok": true,
        "channel": channel,
        "conversation_id": conversation_id,
        "located": located,
        "precision": precision,
        "app": app,
        "rect": rect,
        "message": message,
        "hint": hint
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locate_metadata_auto_resolves_from_conversations_contacts_and_roster() {
        let convs = json!({
            "conversations": [
                { "conversation_id": "oc_123", "title": "Core Eng", "kind": "group" }
            ]
        });
        let mut name = None;
        let mut kind = None;
        match_locate_metadata_in_conversations(&convs, "oc_123", &mut name, &mut kind);
        assert_eq!(name.as_deref(), Some("Core Eng"));
        assert_eq!(kind.as_deref(), Some("group"));
        assert_eq!(
            normalize_locate_target_kind(kind.as_deref().unwrap()),
            "conversation"
        );

        let contacts = json!({
            "contacts": [
                { "contact_id": "ou_alice", "display_name": "Alice", "handle": "alice@example.com" }
            ]
        });
        let mut name2 = None;
        let mut kind2 = None;
        match_locate_metadata_in_contacts(&contacts, "alice@example.com", &mut name2, &mut kind2);
        assert_eq!(name2.as_deref(), Some("Alice"));
        assert_eq!(kind2.as_deref(), Some("contact"));
        assert_eq!(
            normalize_locate_target_kind(kind2.as_deref().unwrap()),
            "contact"
        );

        let roster = json!({
            "entries": [
                { "target_id": "wx_conv_1", "display_name": "文件传输助手", "kind": "conversation" }
            ]
        });
        let mut name3 = None;
        let mut kind3 = None;
        match_locate_metadata_in_roster(&roster, "wx_conv_1", &mut name3, &mut kind3);
        assert_eq!(name3.as_deref(), Some("文件传输助手"));
        assert_eq!(kind3.as_deref(), Some("conversation"));
    }

    #[test]
    fn locate_ok_response_returns_structured_fields_and_preserves_precision() {
        let resp = json!({
            "data": {
                "located": true,
                "precision": "deep_link",
                "app": "Lark",
                "rect": { "x": 100.0, "y": 80.0, "width": 840.0, "height": 760.0 },
                "detail": "opened Lark chat via deep link",
                "hint": null
            }
        });
        let out = build_locate_ok_response("feishu", Some("oc_abc"), &resp);
        assert_eq!(out["ok"], json!(true));
        assert_eq!(out["channel"], json!("feishu"));
        assert_eq!(out["conversation_id"], json!("oc_abc"));
        assert_eq!(out["located"], json!(true));
        assert_eq!(out["precision"], json!("deep_link"));
        assert_eq!(out["app"], json!("Lark"));
        assert_eq!(out["message"], json!("opened Lark chat via deep link"));
        assert!(out["hint"].is_null());

        let fallback = build_locate_ok_response(
            "wechat",
            Some("wx_1"),
            &json!({
                "data": {
                    "located": true,
                    "precision": "window_fallback",
                    "app": "WeChat",
                    "rect": { "x": 10.0, "y": 20.0, "width": 900.0, "height": 640.0 },
                    "hint": "授予辅助功能权限后可精准定位到具体联系人/会话行"
                }
            }),
        );
        assert_eq!(fallback["precision"], json!("window_fallback"));
        assert_eq!(
            fallback["hint"],
            json!("授予辅助功能权限后可精准定位到具体联系人/会话行")
        );
    }
}
