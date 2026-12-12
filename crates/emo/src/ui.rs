//! Localhost-only (`127.0.0.1`), token-gated HTTP/1.1 UI & API server.
//! 100% channel-agnostic, zero external HTTP framework dependencies, single
//! embedded `ui.html` via `include_str!`.

use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, BTreeSet};
use std::hash::{Hash, Hasher};
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use emo_core::{constant_time_eq, generate_hex_token};
use emo_daemon::{EmoHome, IpcClient, render_qr};
use emo_proto::{
    Actor, GoalBudget, GoalStepSpec, IpcCommand, PluginConversationKind, ResponderPolicy,
    ResponderScope, Visibility, sanitize_avatar_data_uri,
};
use emo_store::{FactStore, SyncResourceType, SyncScope, SyncScopeMode};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast;

const UI_HTML: &str = include_str!("ui.html");
const MAX_HTTP_BODY: usize = 256 * 1024;
const SSE_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);
const SSE_WATCHER_INTERVAL: Duration = Duration::from_millis(1000);
const AI_DRAFT_TIMEOUT: Duration = Duration::from_secs(6);
const MAX_AI_CONTEXT_MESSAGES: usize = 16;
const MAX_AI_CONTEXT_CHARS: usize = 600;

#[derive(Debug, Clone)]
struct SseEvent {
    event: &'static str,
    data_json: String,
}

#[derive(Clone)]
struct SseHub {
    tx: broadcast::Sender<SseEvent>,
}

impl SseHub {
    fn new() -> Self {
        let (tx, _) = broadcast::channel(128);
        Self { tx }
    }

    fn subscribe(&self) -> broadcast::Receiver<SseEvent> {
        self.tx.subscribe()
    }

    fn publish(&self, event: &'static str, payload: &Value) {
        if self.tx.receiver_count() == 0 {
            return;
        }
        if let Ok(data_json) = serde_json::to_string(payload) {
            let _ = self.tx.send(SseEvent { event, data_json });
        }
    }

    fn spawn_watcher(&self, client: Arc<IpcClient>) {
        let hub = self.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(SSE_WATCHER_INTERVAL);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut prev: Option<StateFingerprints> = None;

            loop {
                ticker.tick().await;
                if hub.tx.receiver_count() == 0 {
                    prev = None;
                    continue;
                }
                let next = collect_state_fingerprints(&client).await;
                let now_ms = now_unix_ms();
                if let Some(ref old) = prev {
                    if next.conversations_hash != old.conversations_hash {
                        hub.publish(
                            "conversations_updated",
                            &json!({
                                "ts_ms": now_ms,
                                "count": next.conversations_count,
                            }),
                        );
                    }
                    if next.messages_hash != old.messages_hash {
                        hub.publish(
                            "messages_updated",
                            &json!({
                                "ts_ms": now_ms,
                                "max_seq": next.messages_max_seq,
                                "conversations": next.latest_message_meta,
                            }),
                        );
                    }
                    if next.approvals_hash != old.approvals_hash {
                        hub.publish(
                            "approvals_updated",
                            &json!({
                                "ts_ms": now_ms,
                                "pending": next.approvals_pending,
                                "total": next.approvals_total,
                            }),
                        );
                    }
                    if next.plugins_hash != old.plugins_hash {
                        hub.publish(
                            "plugins_updated",
                            &json!({
                                "ts_ms": now_ms,
                                "connected": next.plugins_connected,
                                "total": next.plugins_total,
                            }),
                        );
                    }
                    if next.goals_hash != old.goals_hash {
                        hub.publish(
                            "goals_updated",
                            &json!({
                                "ts_ms": now_ms,
                                "count": next.goals_count,
                            }),
                        );
                    }
                    if next.sessions_hash != old.sessions_hash {
                        hub.publish(
                            "sessions_updated",
                            &json!({
                                "ts_ms": now_ms,
                                "count": next.sessions_count,
                            }),
                        );
                    }
                }
                prev = Some(next);
            }
        });
    }
}

#[derive(Debug, Default)]
struct StateFingerprints {
    conversations_hash: u64,
    conversations_count: usize,
    messages_hash: u64,
    messages_max_seq: u64,
    latest_message_meta: Vec<Value>,
    approvals_hash: u64,
    approvals_pending: usize,
    approvals_total: usize,
    plugins_hash: u64,
    plugins_connected: usize,
    plugins_total: usize,
    goals_hash: u64,
    goals_count: usize,
    sessions_hash: u64,
    sessions_count: usize,
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

async fn collect_state_fingerprints(client: &IpcClient) -> StateFingerprints {
    let call_timeout = Duration::from_secs(2);
    let (convs_res, msgs_res, aprs_res, plugs_res, goals_res, sess_res) = tokio::join!(
        tokio::time::timeout(
            call_timeout,
            client.call(IpcCommand::ListConversations { channel: None })
        ),
        tokio::time::timeout(
            call_timeout,
            client.call(IpcCommand::ReadMessages {
                channel: None,
                conversation_id: None,
                since_seq: None,
                limit: Some(60),
            })
        ),
        tokio::time::timeout(
            call_timeout,
            client.call(IpcCommand::ListApprovals {
                pending_only: false,
            })
        ),
        tokio::time::timeout(call_timeout, client.call(IpcCommand::ListPlugins)),
        tokio::time::timeout(
            call_timeout,
            client.call(IpcCommand::ListGoals { state: None })
        ),
        tokio::time::timeout(call_timeout, client.call(IpcCommand::ListSessions)),
    );

    let mut fp = StateFingerprints::default();

    // Conversations metadata fingerprint (never hashes or stores avatars/bodies).
    if let Ok(Ok(v)) = convs_res
        && let Some(arr) = v.get("conversations").and_then(Value::as_array)
    {
        fp.conversations_count = arr.len();
        let mut h = DefaultHasher::new();
        arr.len().hash(&mut h);
        for item in arr {
            item.get("channel").and_then(Value::as_str).hash(&mut h);
            item.get("conversation_id")
                .and_then(Value::as_str)
                .hash(&mut h);
            item.get("title").and_then(Value::as_str).hash(&mut h);
            item.get("unread_count")
                .and_then(Value::as_u64)
                .hash(&mut h);
            item.get("last_timestamp_ms")
                .or_else(|| item.get("last_activity_ms"))
                .and_then(Value::as_u64)
                .hash(&mut h);
        }
        fp.conversations_hash = h.finish();
    }

    // Messages metadata-only fingerprint (strictly Envelope metadata, zero text/body).
    if let Ok(Ok(v)) = msgs_res
        && let Some(arr) = v.get("messages").and_then(Value::as_array)
    {
        let mut h = DefaultHasher::new();
        arr.len().hash(&mut h);
        let mut per_conv: BTreeMap<(String, String), (u64, u64, String)> = BTreeMap::new();
        for item in arr {
            let seq = item.get("seq").and_then(Value::as_u64).unwrap_or(0);
            if seq > fp.messages_max_seq {
                fp.messages_max_seq = seq;
            }
            let env = item.get("envelope").unwrap_or(&Value::Null);
            let ch = env
                .get("source")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let cid = env
                .get("conversation_id")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let mid = env
                .get("message_id")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let ts = env.get("timestamp_ms").and_then(Value::as_u64).unwrap_or(0);
            let sender = env
                .get("sender_hash")
                .and_then(Value::as_str)
                .unwrap_or_default();
            seq.hash(&mut h);
            ch.hash(&mut h);
            cid.hash(&mut h);
            mid.hash(&mut h);
            ts.hash(&mut h);
            if !ch.is_empty() && !cid.is_empty() {
                let slot = per_conv
                    .entry((ch.to_string(), cid.to_string()))
                    .or_insert((0, 0, String::new()));
                if seq >= slot.0 && ts >= slot.1 {
                    *slot = (seq, ts, sender.to_string());
                }
            }
        }
        fp.messages_hash = h.finish();
        fp.latest_message_meta = per_conv
            .into_iter()
            .map(|((ch, cid), (seq, ts, sender))| {
                json!({
                    "channel": ch,
                    "conversation_id": cid,
                    "seq": seq,
                    "timestamp_ms": ts,
                    "sender_hash": sender,
                })
            })
            .collect();
    }

    // Approvals metadata fingerprint (id + state only, zero preview/body).
    if let Ok(Ok(v)) = aprs_res
        && let Some(arr) = v.get("approvals").and_then(Value::as_array)
    {
        fp.approvals_total = arr.len();
        let mut h = DefaultHasher::new();
        arr.len().hash(&mut h);
        for item in arr {
            let meta = item.get("meta").unwrap_or(item);
            let id = meta
                .get("approval_id")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let state = meta
                .get("state")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if state == "pending" {
                fp.approvals_pending += 1;
            }
            id.hash(&mut h);
            state.hash(&mut h);
        }
        fp.approvals_hash = h.finish();
    }

    // Plugins status fingerprint.
    if let Ok(Ok(v)) = plugs_res
        && let Some(arr) = v.get("plugins").and_then(Value::as_array)
    {
        fp.plugins_total = arr.len();
        let mut h = DefaultHasher::new();
        arr.len().hash(&mut h);
        for item in arr {
            let enabled = item
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let connected = item
                .get("connected")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if connected {
                fp.plugins_connected += 1;
            }
            item.get("id").and_then(Value::as_str).hash(&mut h);
            enabled.hash(&mut h);
            connected.hash(&mut h);
            item.get("last_error").and_then(Value::as_str).hash(&mut h);
        }
        fp.plugins_hash = h.finish();
    }

    // Goals fingerprint.
    if let Ok(Ok(v)) = goals_res
        && let Some(arr) = v.get("goals").and_then(Value::as_array)
    {
        fp.goals_count = arr.len();
        let mut h = DefaultHasher::new();
        arr.len().hash(&mut h);
        for item in arr {
            item.get("goal_id").and_then(Value::as_str).hash(&mut h);
            item.get("state").and_then(Value::as_str).hash(&mut h);
            item.get("updated_at_ms")
                .and_then(Value::as_u64)
                .hash(&mut h);
        }
        fp.goals_hash = h.finish();
    }

    // Sessions fingerprint.
    if let Ok(Ok(v)) = sess_res
        && let Some(arr) = v.get("sessions").and_then(Value::as_array)
    {
        fp.sessions_count = arr.len();
        let mut h = DefaultHasher::new();
        arr.len().hash(&mut h);
        for item in arr {
            item.get("session_id").and_then(Value::as_str).hash(&mut h);
            item.get("assigned_actor_id")
                .and_then(Value::as_str)
                .hash(&mut h);
            item.get("revision").and_then(Value::as_u64).hash(&mut h);
            item.get("state").and_then(Value::as_str).hash(&mut h);
        }
        fp.sessions_hash = h.finish();
    }

    fp
}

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
    let sse_hub = SseHub::new();
    sse_hub.spawn_watcher(Arc::clone(&client));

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
                        let hub = sse_hub.clone();
                        tokio::spawn(async move {
                            let _ = handle_http(stream, &token, &client, &home_ref, &hub).await;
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
    sse_hub: &SseHub,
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
        ("GET", "/api/events") => handle_sse(reader.into_inner(), write_half, sse_hub).await,
        ("POST", "/api/ai/draft") => {
            handle_ai_draft(&mut write_half, client, sse_hub, &body_bytes).await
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
            let known_channels =
                collect_known_channels(&channels, &plugins, &[&conversations, &contacts, &roster]);
            let contact_scopes_map = load_sync_scopes_map(home, SyncResourceType::Contacts);
            let conversation_scopes_map =
                load_sync_scopes_map(home, SyncResourceType::Conversations);
            let scoped_contacts = deduplicate_and_scope_contacts(
                &contacts,
                &conversations,
                &roster,
                &sessions,
                &contact_scopes_map,
                false,
                None,
                None,
                None,
            );
            let scoped_conversations = deduplicate_and_scope_conversations(
                &conversations,
                &roster,
                &sessions,
                &conversation_scopes_map,
                false,
                None,
                None,
                None,
            );
            let contact_scopes = build_scopes_json(
                &contact_scopes_map,
                &known_channels,
                SyncResourceType::Contacts,
            );
            let conversation_scopes = build_scopes_json(
                &conversation_scopes_map,
                &known_channels,
                SyncResourceType::Conversations,
            );
            let conversations = Value::Array(scoped_conversations);
            let contacts = Value::Array(scoped_contacts);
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
            let readiness = compute_readiness_summary(&ReadinessInputs {
                channels: &channels,
                plugins: &plugins,
                conversations: &conversations,
                contacts: &contacts,
                roster: &roster,
                actors: &actors,
                responder_global: &responder_global,
                #[cfg(target_os = "macos")]
                macos_permissions: Some(&macos_permissions),
                #[cfg(not(target_os = "macos"))]
                macos_permissions: None,
            });
            let ai_harnesses = fetch_ai_harnesses_catalog(client, &plugins).await;
            let state_payload = json!({
                "daemon": daemon,
                "rsi": rsi,
                "readiness": readiness,
                "channels": channels,
                "plugins": plugins,
                "ai_harnesses": ai_harnesses,
                "conversations": conversations,
                "contacts": contacts,
                "contact_scopes": contact_scopes,
                "conversation_scopes": conversation_scopes,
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
        ("GET", "/api/readiness") => {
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
            let conversations = client
                .call(IpcCommand::ListConversations { channel: None })
                .await
                .map(|v| v["conversations"].clone())
                .unwrap_or_else(|_| json!([]));
            let contacts = client
                .call(IpcCommand::ListContacts {
                    channel: None,
                    query: None,
                    limit: Some(200),
                })
                .await
                .map(|v| v["contacts"].clone())
                .unwrap_or_else(|_| json!([]));
            let roster = client
                .call(IpcCommand::ListRoster {
                    channel: None,
                    group_tag: None,
                    ai_only: false,
                })
                .await
                .map(|v| v["roster"].clone())
                .unwrap_or_else(|_| json!([]));
            let sessions = client
                .call(IpcCommand::ListSessions)
                .await
                .map(|v| v["sessions"].clone())
                .unwrap_or_else(|_| json!([]));
            let actors = client
                .call(IpcCommand::ListActors)
                .await
                .map(|v| v["actors"].clone())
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
            let contact_scopes_map = load_sync_scopes_map(home, SyncResourceType::Contacts);
            let conversation_scopes_map =
                load_sync_scopes_map(home, SyncResourceType::Conversations);
            let scoped_conversations = Value::Array(deduplicate_and_scope_conversations(
                &conversations,
                &roster,
                &sessions,
                &conversation_scopes_map,
                false,
                None,
                None,
                None,
            ));
            let scoped_contacts = Value::Array(deduplicate_and_scope_contacts(
                &contacts,
                &conversations,
                &roster,
                &sessions,
                &contact_scopes_map,
                false,
                None,
                None,
                None,
            ));
            #[cfg(target_os = "macos")]
            let macos_permissions = macos_perms::probe();
            let readiness = compute_readiness_summary(&ReadinessInputs {
                channels: &channels,
                plugins: &plugins,
                conversations: &scoped_conversations,
                contacts: &scoped_contacts,
                roster: &roster,
                actors: &actors,
                responder_global: &responder_global,
                #[cfg(target_os = "macos")]
                macos_permissions: Some(&macos_permissions),
                #[cfg(not(target_os = "macos"))]
                macos_permissions: None,
            });
            write_json(&mut write_half, 200, &readiness).await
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
            let res = forward_ipc(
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
            .await;
            sse_hub.publish("sessions_updated", &json!({ "ts_ms": now_unix_ms() }));
            sse_hub.publish("conversations_updated", &json!({ "ts_ms": now_unix_ms() }));
            res
        }

        // ---- Generic Channels / Plugins / Secrets / Interactive Auth ----
        ("GET", "/api/plugins") => {
            forward_ipc(&mut write_half, client, IpcCommand::ListPlugins).await
        }
        ("GET", "/api/ai-harnesses") => {
            let plugins = client
                .call(IpcCommand::ListPlugins)
                .await
                .map(|v| v["plugins"].clone())
                .unwrap_or_else(|_| json!([]));
            let harnesses = fetch_ai_harnesses_catalog(client, &plugins).await;
            write_json(&mut write_half, 200, &json!({ "harnesses": harnesses })).await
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

        // ---- Per-Channel Opt-In Loading Scopes (Conversations & Contacts; metadata-only) ----
        ("GET", "/api/contact-scope") => {
            handle_get_sync_scope(
                &mut write_half,
                client,
                home,
                Some(SyncResourceType::Contacts),
            )
            .await
        }
        ("PUT", "/api/contact-scope") | ("POST", "/api/contact-scope") => {
            handle_put_sync_scope(
                &mut write_half,
                client,
                home,
                sse_hub,
                Some(SyncResourceType::Contacts),
                &body_bytes,
            )
            .await
        }
        ("GET", "/api/conversation-scope") => {
            handle_get_sync_scope(
                &mut write_half,
                client,
                home,
                Some(SyncResourceType::Conversations),
            )
            .await
        }
        ("PUT", "/api/conversation-scope") | ("POST", "/api/conversation-scope") => {
            handle_put_sync_scope(
                &mut write_half,
                client,
                home,
                sse_hub,
                Some(SyncResourceType::Conversations),
                &body_bytes,
            )
            .await
        }
        ("GET", "/api/sync-scope") => {
            let rt = query_params
                .get("resource_type")
                .and_then(|s| SyncResourceType::parse(s));
            handle_get_sync_scope(&mut write_half, client, home, rt).await
        }
        ("PUT", "/api/sync-scope") | ("POST", "/api/sync-scope") => {
            handle_put_sync_scope(&mut write_half, client, home, sse_hub, None, &body_bytes).await
        }

        // ---- Conversations, Contacts, On-Demand History & Compose ----
        ("GET", "/api/conversations") => {
            let channel = query_params
                .get("channel")
                .cloned()
                .filter(|s| !s.trim().is_empty());
            let q = query_params
                .get("query")
                .cloned()
                .filter(|s| !s.trim().is_empty());
            let limit = query_params
                .get("limit")
                .and_then(|s| s.parse::<usize>().ok());
            let include_unscoped = query_params
                .get("include_unscoped")
                .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));

            let mut conversations = match client
                .call(IpcCommand::ListConversations {
                    channel: channel.clone(),
                })
                .await
            {
                Ok(v) => v["conversations"].clone(),
                Err(err) => return write_daemon_err(&mut write_half, err).await,
            };
            let mut contacts = client
                .call(IpcCommand::ListContacts {
                    channel: channel.clone(),
                    query: None,
                    limit: Some(250),
                })
                .await
                .map(|v| v["contacts"].clone())
                .unwrap_or_else(|_| json!([]));
            let mut roster = client
                .call(IpcCommand::ListRoster {
                    channel: channel.clone(),
                    group_tag: None,
                    ai_only: false,
                })
                .await
                .map(|v| v["roster"].clone())
                .unwrap_or_else(|_| json!([]));
            let sessions = client
                .call(IpcCommand::ListSessions)
                .await
                .map(|v| v["sessions"].clone())
                .unwrap_or_else(|_| json!([]));
            let channels_val = client
                .call(IpcCommand::ListChannels)
                .await
                .map(|v| v["channels"].clone())
                .unwrap_or_else(|_| json!([]));
            let plugins_val = client
                .call(IpcCommand::ListPlugins)
                .await
                .map(|v| v["plugins"].clone())
                .unwrap_or_else(|_| json!([]));

            enrich_state_visuals_in_memory(&mut conversations, &mut contacts, &mut roster);
            let scopes_map = load_sync_scopes_map(home, SyncResourceType::Conversations);
            let known_channels = collect_known_channels(
                &channels_val,
                &plugins_val,
                &[&conversations, &contacts, &roster],
            );
            let scoped = deduplicate_and_scope_conversations(
                &conversations,
                &roster,
                &sessions,
                &scopes_map,
                include_unscoped,
                channel.as_deref(),
                q.as_deref(),
                limit,
            );
            let scopes = build_scopes_json(
                &scopes_map,
                &known_channels,
                SyncResourceType::Conversations,
            );
            write_json(
                &mut write_half,
                200,
                &json!({
                    "conversations": scoped,
                    "scopes": scopes,
                }),
            )
            .await
        }
        ("GET", "/api/contacts") => {
            let channel = query_params
                .get("channel")
                .cloned()
                .filter(|s| !s.trim().is_empty());
            let q = query_params
                .get("query")
                .cloned()
                .filter(|s| !s.trim().is_empty());
            let limit = query_params
                .get("limit")
                .and_then(|s| s.parse::<usize>().ok());
            let include_unscoped = query_params
                .get("include_unscoped")
                .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));

            let mut contacts = match client
                .call(IpcCommand::ListContacts {
                    channel: channel.clone(),
                    query: q.clone(),
                    limit: Some(500),
                })
                .await
            {
                Ok(v) => v["contacts"].clone(),
                Err(err) => return write_daemon_err(&mut write_half, err).await,
            };
            let mut conversations = client
                .call(IpcCommand::ListConversations {
                    channel: channel.clone(),
                })
                .await
                .map(|v| v["conversations"].clone())
                .unwrap_or_else(|_| json!([]));
            let mut roster = client
                .call(IpcCommand::ListRoster {
                    channel: channel.clone(),
                    group_tag: None,
                    ai_only: false,
                })
                .await
                .map(|v| v["roster"].clone())
                .unwrap_or_else(|_| json!([]));
            let sessions = client
                .call(IpcCommand::ListSessions)
                .await
                .map(|v| v["sessions"].clone())
                .unwrap_or_else(|_| json!([]));
            let channels_val = client
                .call(IpcCommand::ListChannels)
                .await
                .map(|v| v["channels"].clone())
                .unwrap_or_else(|_| json!([]));
            let plugins_val = client
                .call(IpcCommand::ListPlugins)
                .await
                .map(|v| v["plugins"].clone())
                .unwrap_or_else(|_| json!([]));

            enrich_state_visuals_in_memory(&mut conversations, &mut contacts, &mut roster);
            let scopes_map = load_sync_scopes_map(home, SyncResourceType::Contacts);
            let known_channels = collect_known_channels(
                &channels_val,
                &plugins_val,
                &[&conversations, &contacts, &roster],
            );
            let scoped = deduplicate_and_scope_contacts(
                &contacts,
                &conversations,
                &roster,
                &sessions,
                &scopes_map,
                include_unscoped,
                channel.as_deref(),
                q.as_deref(),
                limit,
            );
            let scopes =
                build_scopes_json(&scopes_map, &known_channels, SyncResourceType::Contacts);
            write_json(
                &mut write_half,
                200,
                &json!({
                    "contacts": scoped,
                    "scopes": scopes,
                }),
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
            let res = forward_ipc(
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
            .await;
            let ts = now_unix_ms();
            sse_hub.publish("approvals_updated", &json!({ "ts_ms": ts }));
            sse_hub.publish(
                "messages_updated",
                &json!({
                    "ts_ms": ts,
                    "conversations": [{ "channel": channel, "conversation_id": target, "timestamp_ms": ts }]
                }),
            );
            res
        }

        // ---- Approvals ----
        ("GET", "/api/approvals") => {
            let pending_only = parse_query_params(query)
                .get("pending_only")
                .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
            forward_ipc(
                &mut write_half,
                client,
                IpcCommand::ListApprovals { pending_only },
            )
            .await
        }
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
            let res = forward_ipc(
                &mut write_half,
                client,
                IpcCommand::ApproveSend {
                    approval_id,
                    expected_body_sha256: expected_sha,
                },
            )
            .await;
            let ts = now_unix_ms();
            sse_hub.publish("approvals_updated", &json!({ "ts_ms": ts }));
            sse_hub.publish("messages_updated", &json!({ "ts_ms": ts }));
            res
        }
        ("POST", p) if p.starts_with("/api/approvals/") && p.ends_with("/reject") => {
            let approval_id = decode_segment(
                p.trim_start_matches("/api/approvals/")
                    .trim_end_matches("/reject"),
            );
            let res = forward_ipc(
                &mut write_half,
                client,
                IpcCommand::RejectSend { approval_id },
            )
            .await;
            sse_hub.publish("approvals_updated", &json!({ "ts_ms": now_unix_ms() }));
            res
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

/// Channel-agnostic RAM-only AI Harness catalog lookup.
/// Queries any connected plugin that declares the read-only `harness.catalog` action
/// and sanitizes every returned `icon` data URI strictly in memory.
async fn fetch_ai_harnesses_catalog(client: &IpcClient, plugins: &Value) -> Value {
    let mut out: Vec<Value> = Vec::new();
    let mut seen_ids: BTreeSet<String> = BTreeSet::new();
    let Some(arr) = plugins.as_array() else {
        return Value::Array(out);
    };
    for p in arr {
        let enabled = p.get("enabled").and_then(Value::as_bool).unwrap_or(false);
        let connected = p.get("connected").and_then(Value::as_bool).unwrap_or(false);
        if !enabled || !connected {
            continue;
        }
        let has_catalog = p
            .get("actions")
            .and_then(Value::as_array)
            .is_some_and(|acts| {
                acts.iter()
                    .any(|a| a.get("name").and_then(Value::as_str) == Some("harness.catalog"))
            });
        if !has_catalog {
            continue;
        }
        let Some(channel) = p
            .get("channel_id")
            .or_else(|| p.get("id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let Ok(Ok(res)) = tokio::time::timeout(
            Duration::from_millis(1500),
            client.call(IpcCommand::InvokePluginAction {
                channel: channel.to_owned(),
                action: "harness.catalog".to_owned(),
                params: json!({}),
                approved: false,
            }),
        )
        .await
        else {
            continue;
        };
        let items = res
            .get("data")
            .and_then(|d| d.get("harnesses"))
            .or_else(|| res.get("harnesses"))
            .and_then(Value::as_array);
        let Some(items) = items else {
            continue;
        };
        for item in items {
            let Some(mut obj) = item.as_object().cloned() else {
                continue;
            };
            let Some(id) = obj
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
            else {
                continue;
            };
            if !seen_ids.insert(id) {
                continue;
            }
            let clean_icon = obj
                .get("icon")
                .and_then(Value::as_str)
                .and_then(sanitize_avatar_data_uri);
            match clean_icon {
                Some(uri) => {
                    obj.insert("icon".into(), json!(uri));
                }
                None => {
                    obj.remove("icon");
                }
            }
            obj.entry("channel".to_owned())
                .or_insert_with(|| json!(channel));
            out.push(Value::Object(obj));
        }
    }
    Value::Array(out)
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

struct ReadinessInputs<'a> {
    channels: &'a Value,
    plugins: &'a Value,
    conversations: &'a Value,
    contacts: &'a Value,
    roster: &'a Value,
    actors: &'a Value,
    responder_global: &'a Value,
    macos_permissions: Option<&'a Value>,
}

/// Computes a strictly metadata-only 3-step readiness summary in RAM.
/// Never touches message bodies or persists anything to disk.
fn compute_readiness_summary(inp: &ReadinessInputs<'_>) -> Value {
    let plugins_arr = inp.plugins.as_array().map(Vec::as_slice).unwrap_or(&[]);
    let channels_arr = inp.channels.as_array().map(Vec::as_slice).unwrap_or(&[]);

    let mut connected_ids = BTreeSet::new();
    let mut enabled_count = 0usize;
    let mut desktop_perm_needed = false;
    let scr_missing = inp
        .macos_permissions
        .and_then(|p| p.get("screen_recording"))
        .and_then(Value::as_bool)
        == Some(false);

    for p in plugins_arr {
        let enabled = p.get("enabled").and_then(Value::as_bool).unwrap_or(false);
        let connected = p.get("connected").and_then(Value::as_bool).unwrap_or(false);
        let ch_id = p
            .get("channel_id")
            .or_else(|| p.get("id"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        if enabled {
            enabled_count += 1;
        }
        if enabled && connected && !ch_id.is_empty() {
            connected_ids.insert(ch_id.to_string());
        }
        let low = ch_id.to_ascii_lowercase();
        let last_err = p
            .get("last_error")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if scr_missing
            && (matches!(low.as_str(), "wechat" | "dingtalk" | "slack")
                || last_err.contains("屏幕录制")
                || last_err.to_ascii_lowercase().contains("screen_recording"))
        {
            desktop_perm_needed = true;
        }
    }
    for c in channels_arr {
        let ch_id = c
            .get("channel_id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let connected = c.get("connected").and_then(Value::as_bool).unwrap_or(true);
        if connected && !ch_id.is_empty() {
            connected_ids.insert(ch_id.to_string());
        }
    }

    let loaded_chats = {
        let mut keys = BTreeSet::new();
        if let Some(arr) = inp.conversations.as_array() {
            for cv in arr {
                if let (Some(ch), Some(cid)) = (
                    cv.get("channel").and_then(Value::as_str),
                    cv.get("conversation_id").and_then(Value::as_str),
                ) {
                    keys.insert((ch.to_string(), cid.to_string()));
                }
            }
        }
        if let Some(arr) = inp.roster.as_array() {
            for r in arr {
                if let (Some(ch), Some(cid)) = (
                    r.get("channel_id").and_then(Value::as_str),
                    r.get("conversation_id").and_then(Value::as_str),
                ) {
                    keys.insert((ch.to_string(), cid.to_string()));
                }
            }
        }
        keys.len()
    };
    let loaded_contacts = inp.contacts.as_array().map(Vec::len).unwrap_or(0);

    let default_harness = inp
        .responder_global
        .get("harness")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let default_model = inp
        .responder_global
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let default_policy = inp
        .responder_global
        .get("policy")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("require_approval");

    let mut live_harnesses = Vec::new();
    if let Some(arr) = inp.actors.as_array() {
        for a in arr {
            if let Some(aid) = a.get("actor_id").and_then(Value::as_str)
                && aid != "human"
                && !live_harnesses.iter().any(|x: &String| x == aid)
            {
                live_harnesses.push(aid.to_string());
            }
        }
    }

    let channels_ready = !connected_ids.is_empty();
    let scope_ready = loaded_chats > 0 || loaded_contacts > 0;
    let ai_ready = !default_harness.is_empty();

    let mut missing_steps = Vec::new();
    if !channels_ready {
        missing_steps.push("channels");
    }
    if !scope_ready {
        missing_steps.push("scope");
    }
    if !ai_ready {
        missing_steps.push("ai");
    }
    let completed_steps = 3 - missing_steps.len();

    json!({
        "all_ready": missing_steps.is_empty(),
        "completed_steps": completed_steps,
        "total_steps": 3,
        "missing_steps": missing_steps,
        "channels": {
            "total": plugins_arr.len().max(connected_ids.len()),
            "enabled": enabled_count,
            "connected": connected_ids.len(),
            "needs_screen_recording": desktop_perm_needed,
            "ready": channels_ready
        },
        "scope": {
            "loaded_chats": loaded_chats,
            "loaded_contacts": loaded_contacts,
            "ready": scope_ready
        },
        "ai": {
            "configured": ai_ready,
            "default_harness": default_harness,
            "default_model": default_model,
            "policy": default_policy,
            "live_harnesses": live_harnesses,
            "ready": ai_ready
        }
    })
}

fn load_sync_scopes_map(home: &EmoHome, rt: SyncResourceType) -> BTreeMap<String, SyncScope> {
    let Ok(store) = FactStore::open(home.facts_db_path()) else {
        return BTreeMap::new();
    };
    let Ok(rows) = store.load_sync_scopes(Some(rt)) else {
        return BTreeMap::new();
    };
    rows.into_iter().map(|s| (s.channel.clone(), s)).collect()
}

fn collect_known_channels(
    channels: &Value,
    plugins: &Value,
    extras: &[&Value],
) -> BTreeSet<String> {
    let mut set = BTreeSet::new();
    if let Some(arr) = channels.as_array() {
        for item in arr {
            if let Some(ch) = item
                .get("channel_id")
                .or_else(|| item.get("channel"))
                .or_else(|| item.get("id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                set.insert(ch.to_string());
            }
        }
    }
    if let Some(arr) = plugins.as_array() {
        for item in arr {
            if let Some(ch) = item
                .get("channel_id")
                .or_else(|| item.get("id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                set.insert(ch.to_string());
            }
        }
    }
    for extra in extras {
        if let Some(arr) = extra.as_array() {
            for item in arr {
                if let Some(ch) = item
                    .get("channel")
                    .or_else(|| item.get("channel_id"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    set.insert(ch.to_string());
                }
            }
        }
    }
    set
}

fn scope_to_json(channel: &str, rt: SyncResourceType, scope: Option<&SyncScope>) -> Value {
    match scope {
        Some(s) => json!({
            "channel": channel,
            "resource_type": rt.as_str(),
            "mode": s.mode.as_str(),
            "selected_ids": s.selected_ids,
            "updated_at_ms": s.updated_at_ms,
        }),
        None => json!({
            "channel": channel,
            "resource_type": rt.as_str(),
            "mode": SyncScopeMode::Selected.as_str(),
            "selected_ids": [],
            "updated_at_ms": 0,
        }),
    }
}

fn build_scopes_json(
    scopes_map: &BTreeMap<String, SyncScope>,
    known_channels: &BTreeSet<String>,
    rt: SyncResourceType,
) -> Vec<Value> {
    let mut all_channels = known_channels.clone();
    for ch in scopes_map.keys() {
        all_channels.insert(ch.clone());
    }
    all_channels
        .into_iter()
        .map(|ch| scope_to_json(&ch, rt, scopes_map.get(&ch)))
        .collect()
}

fn collect_roster_and_active_keys(roster: &Value, sessions: &Value) -> BTreeSet<(String, String)> {
    let mut keys = BTreeSet::new();
    if let Some(arr) = roster.as_array() {
        for item in arr {
            if let (Some(ch), Some(cid)) = (
                item.get("channel_id")
                    .or_else(|| item.get("channel"))
                    .and_then(Value::as_str),
                item.get("conversation_id").and_then(Value::as_str),
            ) {
                keys.insert((ch.to_string(), cid.to_string()));
            }
        }
    }
    if let Some(arr) = sessions.as_array() {
        for item in arr {
            let state = item.get("state").and_then(Value::as_str).unwrap_or("");
            if state == "resolved" {
                continue;
            }
            if let (Some(ch), Some(cid)) = (
                item.get("channel").and_then(Value::as_str),
                item.get("conversation_id").and_then(Value::as_str),
            ) {
                keys.insert((ch.to_string(), cid.to_string()));
            }
        }
    }
    keys
}

#[derive(Debug, Clone)]
struct ContactCandidate {
    channel: String,
    contact_id: String,
    display_name: String,
    kind: String,
    handle: String,
    avatar: Option<String>,
    owner_name: Option<String>,
    owner_avatar: Option<String>,
    from_contacts: bool,
    alias_ids: BTreeSet<String>,
}

fn normalize_contact_kind(raw: Option<&str>) -> String {
    match raw.unwrap_or("direct").trim().to_ascii_lowercase().as_str() {
        "group" | "channel" => "group".to_string(),
        _ => "direct".to_string(),
    }
}

fn merge_candidate_metadata(dst: &mut ContactCandidate, src: &ContactCandidate) {
    if (dst.display_name.trim().is_empty() || dst.display_name == dst.contact_id)
        && !src.display_name.trim().is_empty()
    {
        dst.display_name = src.display_name.clone();
    }
    if dst.kind != "group" && src.kind == "group" {
        dst.kind = "group".to_string();
    }
    if dst.handle.trim().is_empty() && !src.handle.trim().is_empty() {
        dst.handle = src.handle.clone();
    }
    if dst.avatar.is_none() && src.avatar.is_some() {
        dst.avatar = src.avatar.clone();
    }
    if dst.owner_name.is_none() && src.owner_name.is_some() {
        dst.owner_name = src.owner_name.clone();
    }
    if dst.owner_avatar.is_none() && src.owner_avatar.is_some() {
        dst.owner_avatar = src.owner_avatar.clone();
    }
    dst.from_contacts = dst.from_contacts || src.from_contacts;
    dst.alias_ids.insert(src.contact_id.clone());
    for alias in &src.alias_ids {
        dst.alias_ids.insert(alias.clone());
    }
}

fn candidate_matches_selected(c: &ContactCandidate, scope: Option<&SyncScope>) -> bool {
    let Some(s) = scope else {
        return false;
    };
    s.selected_ids
        .iter()
        .any(|id| id == &c.contact_id || c.alias_ids.contains(id))
}

fn candidate_in_roster(c: &ContactCandidate, roster_keys: &BTreeSet<(String, String)>) -> bool {
    roster_keys.contains(&(c.channel.clone(), c.contact_id.clone()))
        || c.alias_ids
            .iter()
            .any(|id| roster_keys.contains(&(c.channel.clone(), id.clone())))
}

#[allow(clippy::too_many_arguments)]
fn deduplicate_and_scope_contacts(
    raw_contacts: &Value,
    raw_conversations: &Value,
    roster: &Value,
    sessions: &Value,
    scopes: &BTreeMap<String, SyncScope>,
    include_unscoped: bool,
    channel_filter: Option<&str>,
    query: Option<&str>,
    limit: Option<usize>,
) -> Vec<Value> {
    let roster_keys = collect_roster_and_active_keys(roster, sessions);
    let mut by_id: BTreeMap<(String, String), ContactCandidate> = BTreeMap::new();

    let mut ingest = |cand: ContactCandidate| {
        if let Some(ch_f) = channel_filter
            && cand.channel != ch_f
        {
            return;
        }
        let key = (cand.channel.clone(), cand.contact_id.clone());
        if let Some(existing) = by_id.get_mut(&key) {
            merge_candidate_metadata(existing, &cand);
        } else {
            by_id.insert(key, cand);
        }
    };

    if let Some(arr) = raw_contacts.as_array() {
        for item in arr {
            let Some(ch) = item
                .get("channel")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let Some(cid) = item
                .get("contact_id")
                .or_else(|| item.get("id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let display_name = item
                .get("display_name")
                .or_else(|| item.get("title"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(cid)
                .to_string();
            let kind = normalize_contact_kind(item.get("kind").and_then(Value::as_str));
            let handle = item
                .get("handle")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("")
                .to_string();
            let avatar = item
                .get("avatar")
                .and_then(Value::as_str)
                .and_then(sanitize_avatar_data_uri);
            let owner_name = item
                .get("owner_name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let owner_avatar = item
                .get("owner_avatar")
                .and_then(Value::as_str)
                .and_then(sanitize_avatar_data_uri);
            ingest(ContactCandidate {
                channel: ch.to_string(),
                contact_id: cid.to_string(),
                display_name,
                kind,
                handle,
                avatar,
                owner_name,
                owner_avatar,
                from_contacts: true,
                alias_ids: BTreeSet::new(),
            });
        }
    }

    if let Some(arr) = raw_conversations.as_array() {
        for item in arr {
            let Some(ch) = item
                .get("channel")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let Some(cid) = item
                .get("conversation_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let display_name = item
                .get("title")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(cid)
                .to_string();
            let kind = normalize_contact_kind(item.get("kind").and_then(Value::as_str));
            let avatar = item
                .get("avatar")
                .and_then(Value::as_str)
                .and_then(sanitize_avatar_data_uri);
            let owner_name = item
                .get("owner_name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let owner_avatar = item
                .get("owner_avatar")
                .and_then(Value::as_str)
                .and_then(sanitize_avatar_data_uri);
            ingest(ContactCandidate {
                channel: ch.to_string(),
                contact_id: cid.to_string(),
                display_name,
                kind,
                handle: String::new(),
                avatar,
                owner_name,
                owner_avatar,
                from_contacts: false,
                alias_ids: BTreeSet::new(),
            });
        }
    }

    if let Some(arr) = roster.as_array() {
        for item in arr {
            let Some(ch) = item
                .get("channel_id")
                .or_else(|| item.get("channel"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let Some(cid) = item
                .get("conversation_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let display_name = item
                .get("title")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(cid)
                .to_string();
            let kind = normalize_contact_kind(item.get("kind").and_then(Value::as_str));
            let avatar = item
                .get("avatar")
                .and_then(Value::as_str)
                .and_then(sanitize_avatar_data_uri);
            let owner_name = item
                .get("owner_name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let owner_avatar = item
                .get("owner_avatar")
                .and_then(Value::as_str)
                .and_then(sanitize_avatar_data_uri);
            ingest(ContactCandidate {
                channel: ch.to_string(),
                contact_id: cid.to_string(),
                display_name,
                kind,
                handle: String::new(),
                avatar,
                owner_name,
                owner_avatar,
                from_contacts: false,
                alias_ids: BTreeSet::new(),
            });
        }
    }

    // Step 2: Collapse identical duplicate entries sharing `(channel, kind, trimmed_name, owner_name)`
    // (e.g. Feishu user contact `ou_...` + DM conversation `oc_...`, or duplicate group records).
    let mut by_identity: BTreeMap<(String, String, String, String), Vec<ContactCandidate>> =
        BTreeMap::new();
    for cand in by_id.into_values() {
        let norm_name = cand.display_name.trim().to_lowercase();
        let norm_owner = cand
            .owner_name
            .as_deref()
            .unwrap_or("")
            .trim()
            .to_lowercase();
        let dedup_key = if norm_name.is_empty() {
            (
                cand.channel.clone(),
                cand.kind.clone(),
                cand.contact_id.clone(),
                norm_owner,
            )
        } else {
            (
                cand.channel.clone(),
                cand.kind.clone(),
                norm_name,
                norm_owner,
            )
        };
        by_identity.entry(dedup_key).or_default().push(cand);
    }

    let mut deduped: Vec<ContactCandidate> = Vec::with_capacity(by_identity.len());
    for mut group in by_identity.into_values() {
        group.sort_by(|a, b| {
            let scope_a = scopes.get(&a.channel);
            let scope_b = scopes.get(&b.channel);
            let score = |c: &ContactCandidate, sc: Option<&SyncScope>| {
                (
                    candidate_matches_selected(c, sc),
                    candidate_in_roster(c, &roster_keys),
                    c.avatar.is_some(),
                    c.owner_avatar.is_some(),
                    c.owner_name.is_some(),
                    !c.handle.is_empty(),
                    if c.kind == "direct" {
                        c.from_contacts
                    } else {
                        !c.from_contacts
                    },
                )
            };
            score(b, scope_b)
                .cmp(&score(a, scope_a))
                .then_with(|| a.contact_id.cmp(&b.contact_id))
        });
        let mut winner = group.remove(0);
        for loser in group {
            merge_candidate_metadata(&mut winner, &loser);
        }
        deduped.push(winner);
    }

    let q_lower = query
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_lowercase);

    let mut out: Vec<Value> = Vec::new();
    deduped.sort_by(|a, b| {
        a.display_name
            .to_lowercase()
            .cmp(&b.display_name.to_lowercase())
            .then_with(|| a.channel.cmp(&b.channel))
            .then_with(|| a.contact_id.cmp(&b.contact_id))
    });

    for cand in deduped {
        if let Some(ref ql) = q_lower {
            let hay = format!(
                "{} {} {} {} {}",
                cand.display_name,
                cand.contact_id,
                cand.handle,
                cand.owner_name.as_deref().unwrap_or(""),
                cand.channel
            )
            .to_lowercase();
            if !hay.contains(ql) {
                continue;
            }
        }

        let scope = scopes.get(&cand.channel);
        let mode = scope.map(|s| s.mode).unwrap_or(SyncScopeMode::Selected);
        let is_selected = candidate_matches_selected(&cand, scope);
        let in_roster = candidate_in_roster(&cand, &roster_keys);

        if !include_unscoped && mode != SyncScopeMode::All && !is_selected && !in_roster {
            continue;
        }

        let mut obj = serde_json::Map::new();
        obj.insert("channel".into(), json!(cand.channel));
        obj.insert("contact_id".into(), json!(cand.contact_id));
        obj.insert("display_name".into(), json!(cand.display_name));
        obj.insert("kind".into(), json!(cand.kind));
        obj.insert("handle".into(), json!(cand.handle));
        if let Some(av) = cand.avatar {
            obj.insert("avatar".into(), json!(av));
        }
        if let Some(on) = cand.owner_name {
            obj.insert("owner_name".into(), json!(on));
        }
        if let Some(oa) = cand.owner_avatar {
            obj.insert("owner_avatar".into(), json!(oa));
        }
        if include_unscoped {
            obj.insert("selected".into(), json!(is_selected));
        }
        obj.insert("in_roster".into(), json!(in_roster));
        out.push(Value::Object(obj));
        if let Some(lim) = limit
            && out.len() >= lim
        {
            break;
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn deduplicate_and_scope_conversations(
    raw_conversations: &Value,
    roster: &Value,
    sessions: &Value,
    scopes: &BTreeMap<String, SyncScope>,
    include_unscoped: bool,
    channel_filter: Option<&str>,
    query: Option<&str>,
    limit: Option<usize>,
) -> Vec<Value> {
    let roster_keys = collect_roster_and_active_keys(roster, sessions);
    let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
    let q_lower = query
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_lowercase);
    let mut out = Vec::new();

    if let Some(arr) = raw_conversations.as_array() {
        for item in arr {
            let Some(obj) = item.as_object() else {
                continue;
            };
            let Some(ch) = obj
                .get("channel")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let Some(cid) = obj
                .get("conversation_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            if let Some(ch_f) = channel_filter
                && ch != ch_f
            {
                continue;
            }
            if !seen.insert((ch.to_string(), cid.to_string())) {
                continue;
            }

            if let Some(ref ql) = q_lower {
                let title = obj.get("title").and_then(Value::as_str).unwrap_or("");
                let owner = obj.get("owner_name").and_then(Value::as_str).unwrap_or("");
                let hay = format!("{title} {cid} {owner} {ch}").to_lowercase();
                if !hay.contains(ql) {
                    continue;
                }
            }

            let scope = scopes.get(ch);
            let mode = scope.map(|s| s.mode).unwrap_or(SyncScopeMode::Selected);
            let is_selected = scope
                .map(|s| s.selected_ids.iter().any(|id| id == cid))
                .unwrap_or(false);
            let in_roster = roster_keys.contains(&(ch.to_string(), cid.to_string()));

            if !include_unscoped && mode != SyncScopeMode::All && !is_selected && !in_roster {
                continue;
            }

            let mut cloned = obj.clone();
            if include_unscoped {
                cloned.insert("selected".into(), json!(is_selected));
                cloned.insert("in_roster".into(), json!(in_roster));
            }
            out.push(Value::Object(cloned));
            if let Some(lim) = limit
                && out.len() >= lim
            {
                break;
            }
        }
    }
    out
}

async fn handle_get_sync_scope<W: AsyncWriteExt + Unpin>(
    writer: &mut W,
    client: &IpcClient,
    home: &EmoHome,
    resource_type: Option<SyncResourceType>,
) -> Result<(), String> {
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
    let known = collect_known_channels(&channels, &plugins, &[]);

    if let Some(rt) = resource_type {
        let map = load_sync_scopes_map(home, rt);
        let scopes = build_scopes_json(&map, &known, rt);
        write_json(
            writer,
            200,
            &json!({
                "resource_type": rt.as_str(),
                "scopes": scopes,
            }),
        )
        .await
    } else {
        let ct_map = load_sync_scopes_map(home, SyncResourceType::Contacts);
        let cv_map = load_sync_scopes_map(home, SyncResourceType::Conversations);
        write_json(
            writer,
            200,
            &json!({
                "contact_scopes": build_scopes_json(&ct_map, &known, SyncResourceType::Contacts),
                "conversation_scopes": build_scopes_json(&cv_map, &known, SyncResourceType::Conversations),
            }),
        )
        .await
    }
}

async fn handle_put_sync_scope<W: AsyncWriteExt + Unpin>(
    writer: &mut W,
    client: &IpcClient,
    home: &EmoHome,
    sse_hub: &SseHub,
    fixed_resource_type: Option<SyncResourceType>,
    body_bytes: &[u8],
) -> Result<(), String> {
    let req_body: Value = match serde_json::from_slice(body_bytes) {
        Ok(v) => v,
        Err(_) => return write_json(writer, 400, &json!({"error": "invalid JSON"})).await,
    };

    let rt = match fixed_resource_type.or_else(|| {
        req_body
            .get("resource_type")
            .and_then(Value::as_str)
            .and_then(SyncResourceType::parse)
    }) {
        Some(rt) => rt,
        None => {
            return write_json(
                writer,
                400,
                &json!({"error": "missing or invalid `resource_type` (expected `contacts` or `conversations`)"}),
            )
            .await;
        }
    };

    let Some(channel) = req_body
        .get("channel")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return write_json(writer, 400, &json!({"error": "missing `channel`"})).await;
    };

    let add_id = req_body
        .get("add_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let remove_id = req_body
        .get("remove_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);

    let store = match FactStore::open(home.facts_db_path()) {
        Ok(s) => s,
        Err(err) => {
            return write_json(
                writer,
                500,
                &json!({"error": format!("failed to open metadata store: {err}")}),
            )
            .await;
        }
    };

    let existing_scope = store.get_sync_scope(rt, channel).ok().flatten();
    let mode = match req_body.get("mode").and_then(Value::as_str) {
        Some(raw) => match SyncScopeMode::parse(raw) {
            Some(m) => m,
            None => {
                return write_json(
                    writer,
                    400,
                    &json!({"error": "invalid `mode` (expected `selected` or `all`)"}),
                )
                .await;
            }
        },
        None if add_id.is_some() || remove_id.is_some() => existing_scope
            .as_ref()
            .map(|s| s.mode)
            .unwrap_or(SyncScopeMode::Selected),
        None => {
            return write_json(
                writer,
                400,
                &json!({"error": "invalid `mode` (expected `selected` or `all`)"}),
            )
            .await;
        }
    };

    // Preserve previously picked selected_ids when toggling mode or applying incremental add_id/remove_id.
    let mut selected_ids: Vec<String> = match req_body.get("selected_ids") {
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect(),
        Some(Value::Null) | None => existing_scope.map(|s| s.selected_ids).unwrap_or_default(),
        Some(_) => {
            return write_json(
                writer,
                400,
                &json!({"error": "`selected_ids` must be an array of strings"}),
            )
            .await;
        }
    };

    if let Some(ref id) = add_id
        && !selected_ids.iter().any(|existing| existing == id)
    {
        selected_ids.push(id.clone());
    }
    if let Some(ref id) = remove_id {
        selected_ids.retain(|existing| existing != id);
    }

    let now_ms = now_unix_ms();
    let scope = SyncScope {
        resource_type: rt,
        channel: channel.to_string(),
        mode,
        selected_ids,
        updated_at_ms: i64::try_from(now_ms).unwrap_or(i64::MAX),
    };

    if let Err(err) = store.upsert_sync_scope(&scope) {
        return write_json(
            writer,
            400,
            &json!({"error": format!("failed to persist sync scope: {err}")}),
        )
        .await;
    }

    let persisted = store
        .get_sync_scope(rt, channel)
        .ok()
        .flatten()
        .unwrap_or(scope);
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
    let known = collect_known_channels(&channels, &plugins, &[]);
    let scopes_map = load_sync_scopes_map(home, rt);
    let scopes = build_scopes_json(&scopes_map, &known, rt);

    let event_name = match rt {
        SyncResourceType::Contacts => "contact_scope_updated",
        SyncResourceType::Conversations => "conversation_scope_updated",
    };
    sse_hub.publish(
        event_name,
        &json!({
            "ts_ms": now_ms,
            "resource_type": rt.as_str(),
            "channel": channel,
            "mode": persisted.mode.as_str(),
            "selected_count": persisted.selected_ids.len(),
        }),
    );
    if rt == SyncResourceType::Conversations {
        sse_hub.publish(
            "conversations_updated",
            &json!({
                "ts_ms": now_ms,
                "channel": channel,
            }),
        );
    }

    write_json(
        writer,
        200,
        &json!({
            "scope": scope_to_json(channel, rt, Some(&persisted)),
            "scopes": scopes,
        }),
    )
    .await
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

async fn handle_sse(
    mut read_half: OwnedReadHalf,
    mut write_half: OwnedWriteHalf,
    sse_hub: &SseHub,
) -> Result<(), String> {
    let mut rx = sse_hub.subscribe();
    let header = "HTTP/1.1 200 OK\r\n\
                  Content-Type: text/event-stream; charset=utf-8\r\n\
                  Cache-Control: no-cache, no-store\r\n\
                  Connection: keep-alive\r\n\
                  X-Accel-Buffering: no\r\n\
                  X-Content-Type-Options: nosniff\r\n\r\n";
    write_half
        .write_all(header.as_bytes())
        .await
        .map_err(|e| e.to_string())?;

    let connected_frame = format!(
        "event: connected\ndata: {}\n\n",
        json!({ "ok": true, "ts_ms": now_unix_ms() })
    );
    write_half
        .write_all(connected_frame.as_bytes())
        .await
        .map_err(|e| e.to_string())?;
    write_half.flush().await.map_err(|e| e.to_string())?;

    let mut heartbeat = tokio::time::interval(SSE_HEARTBEAT_INTERVAL);
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // First tick fires immediately; consume it so heartbeats occur every 15s.
    heartbeat.tick().await;

    let mut eof_buf = [0u8; 16];
    loop {
        tokio::select! {
            recv_res = rx.recv() => {
                match recv_res {
                    Ok(ev) => {
                        let frame = format_sse_frame(ev.event, &ev.data_json);
                        if write_half.write_all(frame.as_bytes()).await.is_err()
                            || write_half.flush().await.is_err()
                        {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        let frame = format_sse_frame(
                            "conversations_updated",
                            &json!({ "ts_ms": now_unix_ms(), "lagged": true }).to_string(),
                        );
                        if write_half.write_all(frame.as_bytes()).await.is_err()
                            || write_half.flush().await.is_err()
                        {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            _ = heartbeat.tick() => {
                if write_half.write_all(b": keepalive\n\n").await.is_err()
                    || write_half.flush().await.is_err()
                {
                    break;
                }
            }
            read_res = read_half.read(&mut eof_buf) => {
                match read_res {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
            }
        }
    }
    Ok(())
}

fn format_sse_frame(event: &str, data_json: &str) -> String {
    let clean_event = event.replace(['\r', '\n'], "");
    let clean_data = data_json.replace(['\r', '\n'], " ");
    format!("event: {clean_event}\ndata: {clean_data}\n\n")
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AiContextMessage {
    sender: String,
    text: String,
    timestamp_ms: Option<u64>,
}

fn parse_ai_context_messages(raw: Option<&Value>) -> Vec<AiContextMessage> {
    let Some(arr) = raw.and_then(Value::as_array) else {
        return Vec::new();
    };
    let start = arr.len().saturating_sub(MAX_AI_CONTEXT_MESSAGES);
    arr[start..]
        .iter()
        .filter_map(|item| {
            let text = item
                .get("text")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())?;
            let clipped: String = text.chars().take(MAX_AI_CONTEXT_CHARS).collect();
            let sender = item
                .get("sender")
                .or_else(|| item.get("sender_hash"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("对方")
                .chars()
                .take(64)
                .collect();
            let timestamp_ms = item.get("timestamp_ms").and_then(Value::as_u64);
            Some(AiContextMessage {
                sender,
                text: clipped,
                timestamp_ms,
            })
        })
        .collect()
}

fn infer_ai_draft_mode(explicit_mode: Option<&str>, instruction: &str) -> &'static str {
    match explicit_mode
        .map(str::trim)
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("summarize" | "summary") => return "summarize",
        Some("handoff" | "takeover") => return "handoff",
        Some("draft" | "reply") => return "draft",
        _ => {}
    }
    let low = instruction.to_ascii_lowercase();
    if instruction.contains("总结")
        || instruction.contains("摘要")
        || low.contains("summar")
        || low.contains("recap")
    {
        "summarize"
    } else if instruction.contains("接管")
        || instruction.contains("移交")
        || low.contains("handoff")
        || low.contains("takeover")
    {
        "handoff"
    } else {
        "draft"
    }
}

fn clip_preview_chars(s: &str, max_chars: usize) -> String {
    let trimmed = s.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_string();
    }
    let mut out: String = trimmed.chars().take(max_chars).collect();
    out.push('…');
    out
}

fn synthesize_in_memory_draft(
    mode: &str,
    harness_name: &str,
    instruction: &str,
    context: &[AiContextMessage],
) -> String {
    if mode == "summarize" {
        if context.is_empty() {
            return format!(
                "【{harness_name} 会话摘要】当前会话暂无可读取的内存消息，发送或同步消息后即可生成要点总结。"
            );
        }
        let mut unique_senders: Vec<&str> = Vec::new();
        for msg in context {
            if !unique_senders.contains(&msg.sender.as_str()) {
                unique_senders.push(msg.sender.as_str());
            }
        }
        let recent_highlights: Vec<String> = context
            .iter()
            .rev()
            .take(3)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .map(|m| {
                let single_line = m.text.replace(['\r', '\n'], " ");
                format!("• {}：{}", m.sender, clip_preview_chars(&single_line, 72))
            })
            .collect();
        return format!(
            "【会话要点 · 最近 {} 条内存消息（{} 位参与者）】\n{}\n\n建议下一步：确认关键待办并给出明确回复时间。",
            context.len(),
            unique_senders.len(),
            recent_highlights.join("\n")
        );
    }

    let latest_inbound = context
        .iter()
        .rev()
        .find(|m| {
            let low = m.sender.to_ascii_lowercase();
            low != "self" && low != "me" && low != "human"
        })
        .or_else(|| context.last());

    let trimmed_inst = instruction.trim();
    let has_custom_inst = !trimmed_inst.is_empty()
        && trimmed_inst != "起草回复"
        && trimmed_inst != "帮我起草回复"
        && trimmed_inst != "draft";

    match (latest_inbound, has_custom_inst) {
        (Some(msg), true) => {
            let snippet = clip_preview_chars(&msg.text.replace(['\r', '\n'], " "), 48);
            format!("收到，关于「{snippet}」，{trimmed_inst}。如有需要补充的地方请随时告诉我。")
        }
        (Some(msg), false) => {
            let snippet = clip_preview_chars(&msg.text.replace(['\r', '\n'], " "), 48);
            if msg.text.contains('?') || msg.text.contains('？') || msg.text.contains("吗") {
                format!("收到，关于你提到的「{snippet}」，我这边确认一下后很快回复你。")
            } else {
                format!("收到，感谢同步「{snippet}」，我已了解并会及时跟进。")
            }
        }
        (None, true) => {
            format!("你好，{trimmed_inst}。方便的时候请回复确认。")
        }
        (None, false) => "你好，消息已收到，有进展我第一时间同步你。".to_string(),
    }
}

async fn resolve_ai_harness_info(
    client: &IpcClient,
    requested_id: Option<&str>,
    requested_channel: Option<&str>,
) -> (String, String, Option<String>) {
    let lookup_timeout = Duration::from_secs(2);
    let mut harness_id = requested_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let mut harness_name = harness_id.clone();
    let mut harness_channel = requested_channel
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);

    if let Ok(Ok(convs_resp)) = tokio::time::timeout(
        lookup_timeout,
        client.call(IpcCommand::ListConversations { channel: None }),
    )
    .await
        && let Some(arr) = convs_resp.get("conversations").and_then(Value::as_array)
    {
        for item in arr {
            let cid = item
                .get("conversation_id")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let ch = item
                .get("channel")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let title = item
                .get("title")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if let Some(ref target) = harness_id
                && (cid == target || title == Some(target.as_str()))
            {
                if let Some(t) = title {
                    harness_name = Some(t.to_string());
                }
                if !ch.is_empty() {
                    harness_channel = Some(ch.to_string());
                }
                break;
            }
        }
        if harness_id.is_none() {
            // Fall back to the first live conversation on the requested channel or `harness`.
            let pref_ch = harness_channel.as_deref().unwrap_or("harness");
            if let Some(first) = arr
                .iter()
                .find(|item| item.get("channel").and_then(Value::as_str) == Some(pref_ch))
            {
                if let Some(cid) = first.get("conversation_id").and_then(Value::as_str) {
                    harness_id = Some(cid.to_string());
                }
                if let Some(t) = first.get("title").and_then(Value::as_str) {
                    harness_name = Some(t.to_string());
                }
                harness_channel = Some(pref_ch.to_string());
            }
        }
    }

    if harness_id.is_none()
        && let Ok(Ok(actors_resp)) =
            tokio::time::timeout(lookup_timeout, client.call(IpcCommand::ListActors)).await
        && let Some(arr) = actors_resp.get("actors").and_then(Value::as_array)
        && let Some(first_ai) = arr.iter().find(|a| {
            a.get("actor_id")
                .and_then(Value::as_str)
                .is_some_and(|id| id != "human")
        })
        && let Some(aid) = first_ai.get("actor_id").and_then(Value::as_str)
    {
        harness_id = Some(aid.to_string());
        harness_name = Some(aid.to_string());
    }

    if harness_id.is_none()
        && let Ok(Ok(resp_cfg)) = tokio::time::timeout(
            lookup_timeout,
            client.call(IpcCommand::ResponderGet {
                channel: None,
                conversation_id: None,
                contact_id: None,
                group_id: None,
            }),
        )
        .await
        && let Some(h) = resp_cfg
            .get("effective")
            .and_then(|e| e.get("harness"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        harness_id = Some(h.to_string());
        harness_name = Some(h.to_string());
    }

    let final_id = harness_id.unwrap_or_else(|| "ai-copilot".to_string());
    let final_name = harness_name.unwrap_or_else(|| final_id.clone());
    (final_id, final_name, harness_channel)
}

async fn handle_ai_draft(
    write_half: &mut OwnedWriteHalf,
    client: &IpcClient,
    sse_hub: &SseHub,
    body_bytes: &[u8],
) -> Result<(), String> {
    let req_body: Value = match serde_json::from_slice(body_bytes) {
        Ok(v) => v,
        Err(_) => {
            return write_json(write_half, 400, &json!({ "error": "invalid JSON" })).await;
        }
    };

    let Some(channel) = req_body
        .get("channel")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return write_json(write_half, 400, &json!({ "error": "missing channel" })).await;
    };
    let Some(conversation_id) = req_body
        .get("conversation_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return write_json(
            write_half,
            400,
            &json!({ "error": "missing conversation_id" }),
        )
        .await;
    };

    let requested_harness = req_body.get("harness_id").and_then(Value::as_str);
    let requested_harness_ch = req_body.get("harness_channel").and_then(Value::as_str);
    let instruction = req_body
        .get("instruction")
        .and_then(Value::as_str)
        .unwrap_or("起草回复")
        .trim();
    let mode = infer_ai_draft_mode(req_body.get("mode").and_then(Value::as_str), instruction);
    let context_messages = parse_ai_context_messages(req_body.get("context_messages"));

    let (harness_id, harness_name, harness_channel) =
        resolve_ai_harness_info(client, requested_harness, requested_harness_ch).await;

    // Mode 1: Direct AI handoff / takeover from composer @AI popover.
    if mode == "handoff" {
        let title = req_body
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let kind = parse_conversation_kind(req_body.get("kind").and_then(Value::as_str));

        let existing_session = tokio::time::timeout(
            Duration::from_secs(2),
            client.call(IpcCommand::ListSessions),
        )
        .await
        .ok()
        .and_then(Result::ok)
        .and_then(|v| {
            v.get("sessions").and_then(Value::as_array).and_then(|arr| {
                arr.iter()
                    .find(|s| {
                        s.get("channel").and_then(Value::as_str) == Some(channel)
                            && s.get("conversation_id").and_then(Value::as_str)
                                == Some(conversation_id)
                            && s.get("state").and_then(Value::as_str) != Some("resolved")
                    })
                    .cloned()
            })
        });

        let takeover_result = if let Some(sess) = existing_session
            && let Some(sid) = sess.get("session_id").and_then(Value::as_str)
        {
            let rev = sess.get("revision").and_then(Value::as_u64);
            client
                .call(IpcCommand::HandoffSession {
                    session_id: sid.to_string(),
                    to_actor: harness_id.clone(),
                    target_visibility: Some(Visibility::SourceBody),
                    expected_revision: rev,
                    note: None,
                })
                .await
        } else {
            client
                .call(IpcCommand::TakeoverConversation {
                    channel: channel.to_string(),
                    conversation_id: conversation_id.to_string(),
                    title,
                    kind,
                    owner_name: None,
                    actor_id: Some(harness_id.clone()),
                    visibility: Some(Visibility::SourceBody),
                })
                .await
        };

        return match takeover_result {
            Ok(_) => {
                let ts = now_unix_ms();
                sse_hub.publish("sessions_updated", &json!({ "ts_ms": ts }));
                sse_hub.publish("conversations_updated", &json!({ "ts_ms": ts }));
                write_json(
                    write_half,
                    200,
                    &json!({
                        "ok": true,
                        "draft": "",
                        "harness_id": harness_id,
                        "harness_name": harness_name,
                        "status": "handed_off",
                        "mode": "handoff",
                        "note": format!("已移交给 {harness_name} 接管当前会话，发送前仍遵循你的审批策略")
                    }),
                )
                .await
            }
            Err(err) => {
                write_json(
                    write_half,
                    200,
                    &json!({
                        "ok": false,
                        "draft": "",
                        "harness_id": harness_id,
                        "harness_name": harness_name,
                        "status": "error",
                        "mode": "handoff",
                        "note": format!("移交接管失败：{err}")
                    }),
                )
                .await
            }
        };
    }

    // Mode 2: If the chosen harness channel exposes an optional `ai.draft` / `draft_reply`
    // plugin action, invoke it strictly in-memory with a hard timeout so UI never hangs.
    if let Some(ref hch) = harness_channel
        && let Ok(Ok(acts)) = tokio::time::timeout(
            Duration::from_secs(2),
            client.call(IpcCommand::ListPluginActions {
                channel: Some(hch.clone()),
            }),
        )
        .await
        && let Some(action_name) = acts
            .get("actions")
            .and_then(Value::as_array)
            .and_then(|arr| {
                arr.iter().find_map(|a| {
                    let name = a.get("name").and_then(Value::as_str)?;
                    if name == "ai.draft" || name == "draft_reply" {
                        Some(name.to_string())
                    } else {
                        None
                    }
                })
            })
    {
        let ctx_json: Vec<Value> = context_messages
            .iter()
            .map(|m| {
                json!({
                    "sender": m.sender,
                    "text": m.text,
                    "timestamp_ms": m.timestamp_ms,
                })
            })
            .collect();
        let params = json!({
            "channel": channel,
            "conversation_id": conversation_id,
            "harness_id": harness_id,
            "instruction": instruction,
            "mode": mode,
            "context_messages": ctx_json,
        });
        match tokio::time::timeout(
            AI_DRAFT_TIMEOUT,
            client.call(IpcCommand::InvokePluginAction {
                channel: hch.clone(),
                action: action_name,
                params,
                approved: false,
            }),
        )
        .await
        {
            Ok(Ok(resp)) => {
                let data = resp.get("data").unwrap_or(&resp);
                if let Some(draft_text) = data
                    .get("draft")
                    .or_else(|| data.get("text"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    return write_json(
                        write_half,
                        200,
                        &json!({
                            "ok": true,
                            "draft": draft_text,
                            "harness_id": harness_id,
                            "harness_name": harness_name,
                            "status": "ready",
                            "mode": mode,
                            "note": format!("由 {harness_name} 实时起草（仅内存，未写入磁盘）")
                        }),
                    )
                    .await;
                }
            }
            Err(_) => {
                return write_json(
                    write_half,
                    200,
                    &json!({
                        "ok": false,
                        "draft": "",
                        "harness_id": harness_id,
                        "harness_name": harness_name,
                        "status": "timeout",
                        "mode": mode,
                        "note": format!("{harness_name} 未在 {} 秒内响应，请确认连接状态或直接编辑发送", AI_DRAFT_TIMEOUT.as_secs())
                    }),
                )
                .await;
            }
            Ok(Err(_)) => {}
        }
    }

    // Mode 3: Check if this AI harness already staged a live RAM pending approval for this chat.
    if mode == "draft"
        && let Ok(Ok(aprs)) = tokio::time::timeout(
            Duration::from_secs(2),
            client.call(IpcCommand::ListApprovals { pending_only: true }),
        )
        .await
        && let Some(arr) = aprs.get("approvals").and_then(Value::as_array)
        && let Some(matched) = arr.iter().find(|item| {
            let meta = item.get("meta").unwrap_or(item);
            let same_chat = meta.get("channel").and_then(Value::as_str) == Some(channel)
                && meta.get("target").and_then(Value::as_str) == Some(conversation_id);
            let req_by = meta
                .get("requested_by")
                .and_then(Value::as_str)
                .unwrap_or_default();
            same_chat && !req_by.is_empty() && req_by == harness_id
        })
        && let Some(preview) = matched
            .get("preview")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        return write_json(
            write_half,
            200,
            &json!({
                "ok": true,
                "draft": preview,
                "harness_id": harness_id,
                "harness_name": harness_name,
                "status": "ready",
                "mode": mode,
                "note": format!("已同步 {harness_name} 在内存中的待确认草稿")
            }),
        )
        .await;
    }

    // Mode 4: Strictly in-memory structured draft / summary fallback (never writes to facts.db).
    let draft = synthesize_in_memory_draft(mode, &harness_name, instruction, &context_messages);
    let note = if mode == "summarize" {
        format!("由 {harness_name} 协作面板基于当前内存消息整理（仅内存，不落盘）")
    } else {
        format!(
            "{harness_name} 暂未开启直连起草桥接，已基于内存上下文生成结构化草稿，可直接编辑或审批发送"
        )
    };
    write_json(
        write_half,
        200,
        &json!({
            "ok": true,
            "draft": draft,
            "harness_id": harness_id,
            "harness_name": harness_name,
            "status": "structured_draft",
            "mode": mode,
            "note": note
        }),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sse_frame_formatting_strips_embedded_newlines() {
        let frame = format_sse_frame("messages_updated\n", "{\"ok\":true}\r\n");
        assert_eq!(frame, "event: messages_updated\ndata: {\"ok\":true}  \n\n");
    }

    #[test]
    fn ai_draft_mode_inference_and_in_memory_synthesis() {
        assert_eq!(infer_ai_draft_mode(None, "帮我总结会话"), "summarize");
        assert_eq!(infer_ai_draft_mode(None, "移交此 AI 接管"), "handoff");
        assert_eq!(infer_ai_draft_mode(None, "起草回复"), "draft");
        assert_eq!(
            infer_ai_draft_mode(Some("summarize"), "起草回复"),
            "summarize"
        );

        let ctx = parse_ai_context_messages(Some(&json!([
            { "sender": "Alice", "text": "明天上午 10 点评审接口文档可以吗？", "timestamp_ms": 1700000000000_u64 },
            { "sender": "self", "text": "我看下日程" }
        ])));
        assert_eq!(ctx.len(), 2);

        let reply = synthesize_in_memory_draft("draft", "emo/char · Antigravity", "起草回复", &ctx);
        assert!(reply.contains("明天上午 10 点评审接口文档"));

        let summary =
            synthesize_in_memory_draft("summarize", "emo/char · Antigravity", "总结会话", &ctx);
        assert!(summary.contains("最近 2 条内存消息"));
        assert!(summary.contains("Alice"));
    }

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

    #[test]
    fn contact_dedup_collapses_duplicate_names_and_enforces_opt_in_default_scope() {
        let avatar_uri = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+X2dIAAAAASUVORK5CYII=";
        let raw_contacts = json!([
            { "channel": "feishu", "contact_id": "ou_chen_1", "display_name": "陈大我", "kind": "direct", "handle": "chen@example.com", "avatar": avatar_uri },
            { "channel": "feishu", "contact_id": "ou_chen_2", "display_name": " 陈大我 ", "kind": "direct", "handle": "" },
            { "channel": "feishu", "contact_id": "ou_gu_1", "display_name": "顾玮君", "kind": "direct" }
        ]);
        let raw_convs = json!([
            { "channel": "feishu", "conversation_id": "oc_dm_gu", "title": "顾玮君", "kind": "direct", "avatar": avatar_uri },
            { "channel": "feishu", "conversation_id": "oc_grp_11_a", "title": "11", "kind": "group", "owner_name": "Frank" },
            { "channel": "feishu", "conversation_id": "oc_grp_11_b", "title": "11", "kind": "group", "owner_name": "Frank", "avatar": avatar_uri }
        ]);
        let roster = json!([]);
        let sessions = json!([]);
        let empty_scopes = BTreeMap::new();

        // 1. Default opt-in scope returns 0 unscoped contacts!
        let default_scoped = deduplicate_and_scope_contacts(
            &raw_contacts,
            &raw_convs,
            &roster,
            &sessions,
            &empty_scopes,
            false,
            None,
            None,
            None,
        );
        assert!(
            default_scoped.is_empty(),
            "default selected scope must not auto-dump unscoped contacts: {default_scoped:?}"
        );

        // 2. include_unscoped=true returns strictly deduplicated contacts + groups, preferring richer avatar rows.
        let unscoped = deduplicate_and_scope_contacts(
            &raw_contacts,
            &raw_convs,
            &roster,
            &sessions,
            &empty_scopes,
            true,
            Some("feishu"),
            None,
            None,
        );
        assert_eq!(unscoped.len(), 3, "duplicates must collapse: {unscoped:?}");
        let grp11 = unscoped.iter().find(|c| c["display_name"] == "11").unwrap();
        assert_eq!(grp11["contact_id"], "oc_grp_11_b");
        assert_eq!(grp11["avatar"], avatar_uri);
        assert_eq!(grp11["selected"], json!(false));

        let chen = unscoped
            .iter()
            .find(|c| c["display_name"] == "陈大我")
            .unwrap();
        assert_eq!(chen["contact_id"], "ou_chen_1");
        assert_eq!(chen["avatar"], avatar_uri);

        // 3. Selected scope with specific ID returns ONLY that contact/group.
        let mut selected_scopes = BTreeMap::new();
        selected_scopes.insert(
            "feishu".to_string(),
            SyncScope {
                resource_type: SyncResourceType::Contacts,
                channel: "feishu".into(),
                mode: SyncScopeMode::Selected,
                selected_ids: vec!["ou_chen_1".into()],
                updated_at_ms: 100,
            },
        );
        let only_selected = deduplicate_and_scope_contacts(
            &raw_contacts,
            &raw_convs,
            &roster,
            &sessions,
            &selected_scopes,
            false,
            None,
            None,
            None,
        );
        assert_eq!(only_selected.len(), 1);
        assert_eq!(only_selected[0]["contact_id"], "ou_chen_1");

        // 4. Mode = All returns all 3 deduplicated entries for feishu.
        let mut all_scopes = BTreeMap::new();
        all_scopes.insert(
            "feishu".to_string(),
            SyncScope {
                resource_type: SyncResourceType::Contacts,
                channel: "feishu".into(),
                mode: SyncScopeMode::All,
                selected_ids: vec![],
                updated_at_ms: 200,
            },
        );
        let all_res = deduplicate_and_scope_contacts(
            &raw_contacts,
            &raw_convs,
            &roster,
            &sessions,
            &all_scopes,
            false,
            None,
            None,
            None,
        );
        assert_eq!(all_res.len(), 3);
    }

    #[test]
    fn conversation_scope_defaults_to_opt_in_and_preserves_roster_entries() {
        let raw_convs = json!([
            { "channel": "feishu", "conversation_id": "oc_1", "title": "AIHOT", "kind": "group" },
            { "channel": "feishu", "conversation_id": "oc_2", "title": "Team", "kind": "group" },
            { "channel": "mail", "conversation_id": "mail_1", "title": "Inbox", "kind": "direct" }
        ]);
        let empty_roster = json!([]);
        let sessions = json!([]);
        let empty_scopes = BTreeMap::new();

        // Default: 0 unscoped conversations dumped!
        let default_out = deduplicate_and_scope_conversations(
            &raw_convs,
            &empty_roster,
            &sessions,
            &empty_scopes,
            false,
            None,
            None,
            None,
        );
        assert!(default_out.is_empty());

        // Pinned roster entry still surfaces automatically even in default selected mode.
        let pinned_roster = json!([
            { "channel_id": "feishu", "conversation_id": "oc_2", "title": "Team", "pinned": true }
        ]);
        let with_roster = deduplicate_and_scope_conversations(
            &raw_convs,
            &pinned_roster,
            &sessions,
            &empty_scopes,
            false,
            None,
            None,
            None,
        );
        assert_eq!(with_roster.len(), 1);
        assert_eq!(with_roster[0]["conversation_id"], "oc_2");

        // Selected IDs on feishu + All on mail.
        let mut scopes = BTreeMap::new();
        scopes.insert(
            "feishu".into(),
            SyncScope {
                resource_type: SyncResourceType::Conversations,
                channel: "feishu".into(),
                mode: SyncScopeMode::Selected,
                selected_ids: vec!["oc_1".into()],
                updated_at_ms: 100,
            },
        );
        scopes.insert(
            "mail".into(),
            SyncScope {
                resource_type: SyncResourceType::Conversations,
                channel: "mail".into(),
                mode: SyncScopeMode::All,
                selected_ids: vec![],
                updated_at_ms: 100,
            },
        );
        let scoped = deduplicate_and_scope_conversations(
            &raw_convs,
            &empty_roster,
            &sessions,
            &scopes,
            false,
            None,
            None,
            None,
        );
        assert_eq!(scoped.len(), 2);
        let ids: Vec<&str> = scoped
            .iter()
            .filter_map(|v| v["conversation_id"].as_str())
            .collect();
        assert_eq!(ids, vec!["oc_1", "mail_1"]);
    }

    #[test]
    fn readiness_summary_tracks_channels_scope_and_ai_prerequisites() {
        let channels = json!([{ "channel_id": "feishu", "connected": true }]);
        let plugins = json!([
            { "id": "feishu", "channel_id": "feishu", "enabled": true, "connected": true },
            { "id": "wechat", "channel_id": "wechat", "enabled": true, "connected": false, "last_error": "需要屏幕录制权限" }
        ]);
        let perms = json!({ "supported": true, "screen_recording": false, "accessibility": true });
        let empty = json!([]);
        let unset_ai = json!({ "harness": "", "model": "", "policy": "require_approval" });

        let r0 = compute_readiness_summary(&ReadinessInputs {
            channels: &channels,
            plugins: &plugins,
            conversations: &empty,
            contacts: &empty,
            roster: &empty,
            actors: &empty,
            responder_global: &unset_ai,
            macos_permissions: Some(&perms),
        });
        assert_eq!(r0["all_ready"], json!(false));
        assert_eq!(r0["completed_steps"], json!(1));
        assert_eq!(r0["channels"]["ready"], json!(true));
        assert_eq!(r0["channels"]["needs_screen_recording"], json!(true));
        assert_eq!(r0["scope"]["ready"], json!(false));
        assert_eq!(r0["ai"]["configured"], json!(false));

        let convs = json!([{ "channel": "feishu", "conversation_id": "oc_1" }]);
        // Picking a local Harness alone makes AI ready (model override is optional).
        let ready_ai_harness_only =
            json!({ "harness": "claude-code", "model": "", "policy": "require_approval" });
        let r1 = compute_readiness_summary(&ReadinessInputs {
            channels: &channels,
            plugins: &plugins,
            conversations: &convs,
            contacts: &empty,
            roster: &empty,
            actors: &json!([{ "actor_id": "claude-code" }]),
            responder_global: &ready_ai_harness_only,
            macos_permissions: Some(&perms),
        });
        assert_eq!(r1["all_ready"], json!(true));
        assert_eq!(r1["completed_steps"], json!(3));
        assert_eq!(r1["missing_steps"], json!([]));
        assert_eq!(r1["ai"]["configured"], json!(true));
        assert_eq!(r1["ai"]["live_harnesses"], json!(["claude-code"]));
    }
}
