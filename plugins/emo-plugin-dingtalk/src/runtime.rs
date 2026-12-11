use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use emo_proto::{
    AuthChallengeKind, AuthFieldSpec, HostToPlugin, MAX_FRAME_BYTES, PROTOCOL_VERSION,
    PluginActionSpec, PluginToHost,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader};
use tokio::sync::{Mutex, mpsc, watch};
use tokio::task::JoinHandle;

use crate::config::{
    CHANNEL_ID, DISPLAY_NAME, DingTalkConfig, DingTalkMode, ENV_CLIENT_ID, ENV_CLIENT_SECRET,
    ENV_MODE, ENV_UNION_ID, ENV_USER_ACCESS_TOKEN, PLUGIN_ID,
};
use crate::desktop::{
    DesktopAdapter, desktop_capture_unavailable_reason, detect_local_desktop,
    locate_dingtalk_target,
};
use crate::stream::{InboundItem, StreamStatusEvent, run_stream};
use crate::transport::DingTalkRestClient;

fn parse_desktop_targets(raw: &str) -> Result<Vec<String>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("dingtalk desktop destination must not be empty".to_owned());
    }
    let items: Vec<String> = if trimmed.starts_with('[') {
        serde_json::from_str::<Vec<String>>(trimmed)
            .map_err(|_| "invalid JSON array in dingtalk destination".to_owned())?
            .into_iter()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect()
    } else if trimmed.contains(',') || trimmed.contains(';') {
        trimmed
            .split([',', ';'])
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect()
    } else {
        vec![trimmed.to_owned()]
    };
    if items.is_empty() {
        return Err("dingtalk desktop destination must not be empty".to_owned());
    }
    Ok(items)
}

pub fn capabilities() -> Vec<String> {
    vec![
        "receive_text".into(),
        "send_text".into(),
        "auth_oauth".into(),
        "auth_discover".into(),
        "list_conversations".into(),
        "list_contacts".into(),
        "fetch_messages".into(),
    ]
}

pub fn action_specs() -> Vec<PluginActionSpec> {
    vec![
        PluginActionSpec {
            name: "todo_create".into(),
            description: "Create a personal DingTalk to-do task".into(),
            input_schema: json!({
                "type": "object",
                "required": ["subject"],
                "properties": {
                    "subject": { "type": "string" },
                    "description": { "type": "string" },
                    "due_time_ms": { "type": "integer" },
                    "union_id": { "type": "string" }
                }
            }),
            requires_approval: true,
        },
        PluginActionSpec {
            name: "approval_list".into(),
            description: "List DingTalk approval workflow instances in memory".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "process_code": { "type": "string" },
                    "limit": { "type": "integer" }
                }
            }),
            requires_approval: false,
        },
        PluginActionSpec {
            name: "locate_target".into(),
            description: "Bring DingTalk desktop forward and return screen coordinates for a target conversation, contact, or group row".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "target_kind": {
                        "type": "string",
                        "enum": ["conversation", "contact", "group_owner"]
                    },
                    "target_id": { "type": "string" },
                    "display_name": { "type": "string" }
                }
            }),
            requires_approval: false,
        },
    ]
}

#[derive(Clone)]
pub struct FrameWriter {
    stdout: Arc<Mutex<tokio::io::Stdout>>,
}

impl FrameWriter {
    pub fn new() -> Self {
        Self {
            stdout: Arc::new(Mutex::new(tokio::io::stdout())),
        }
    }

    pub async fn emit(&self, frame: &PluginToHost) -> std::io::Result<()> {
        let mut line = serde_json::to_vec(frame).map_err(std::io::Error::other)?;
        if line.len() + 1 > MAX_FRAME_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "outbound frame exceeds MAX_FRAME_BYTES",
            ));
        }
        line.push(b'\n');
        let mut out = self.stdout.lock().await;
        out.write_all(&line).await?;
        out.flush().await
    }
}

impl Default for FrameWriter {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Default, Clone)]
struct LiveStatus {
    connected: bool,
    detail: Option<String>,
}

enum ActiveBackend {
    Rest(Arc<DingTalkRestClient>),
    Desktop(Arc<DesktopAdapter>),
}

struct RunningSession {
    backend: ActiveBackend,
    stop_tx: Option<watch::Sender<bool>>,
    stream_task: Option<JoinHandle<()>>,
    pump_task: Option<JoinHandle<()>>,
}

impl RunningSession {
    async fn stop(self) {
        if let Some(tx) = self.stop_tx {
            let _ = tx.send(true);
        }
        if let Some(task) = self.stream_task {
            let _ = tokio::time::timeout(Duration::from_millis(250), task).await;
        }
        if let Some(pump) = self.pump_task {
            pump.abort();
        }
        if let ActiveBackend::Rest(rest) = self.backend {
            rest.clear_secrets().await;
        }
    }
}

pub async fn run_stdio() {
    let writer = FrameWriter::new();
    let status = Arc::new(Mutex::new(LiveStatus {
        connected: false,
        detail: Some("initialized".into()),
    }));
    let mut session: Option<RunningSession> = None;
    let mut auth_draft: BTreeMap<String, String> = BTreeMap::new();

    let stdin = tokio::io::stdin();
    let mut reader = BufReader::new(stdin);
    let mut buf = Vec::new();

    loop {
        buf.clear();
        let n = match read_bounded_line(&mut reader, &mut buf, MAX_FRAME_BYTES).await {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        if n == 0 || buf.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let frame: HostToPlugin = match serde_json::from_slice(&buf) {
            Ok(f) => f,
            Err(_) => {
                tracing::warn!("ignored malformed host frame");
                continue;
            }
        };

        match frame {
            HostToPlugin::Hello {
                protocol_version, ..
            } => {
                if protocol_version != PROTOCOL_VERSION {
                    tracing::warn!(
                        expected = PROTOCOL_VERSION,
                        got = protocol_version,
                        "unsupported host protocol version"
                    );
                }
                let _ = writer
                    .emit(&PluginToHost::Hello {
                        protocol_version: PROTOCOL_VERSION,
                        plugin_id: PLUGIN_ID.into(),
                        channel_id: CHANNEL_ID.into(),
                        display_name: DISPLAY_NAME.into(),
                        capabilities: capabilities(),
                        actions: action_specs(),
                    })
                    .await;
            }
            HostToPlugin::Connect { channel_id, config } => {
                if let Some(prev) = session.take() {
                    prev.stop().await;
                }
                if channel_id != CHANNEL_ID {
                    set_status(
                        &status,
                        &writer,
                        false,
                        Some(format!("channel_id mismatch: expected {CHANNEL_ID}")),
                    )
                    .await;
                    continue;
                }

                let mode_raw = config
                    .get("mode")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .or_else(|| std::env::var(ENV_MODE).ok())
                    .unwrap_or_default();
                let mode = match DingTalkMode::parse(&mode_raw) {
                    Ok(m) => m,
                    Err(err) => {
                        set_status(&status, &writer, false, Some(err.to_string())).await;
                        continue;
                    }
                };

                let has_explicit_oauth = config.get("client_id").is_some()
                    || config.get("user_access_token").is_some()
                    || std::env::var(ENV_USER_ACCESS_TOKEN)
                        .ok()
                        .is_some_and(|v| !v.trim().is_empty())
                    || (std::env::var(ENV_CLIENT_ID)
                        .ok()
                        .is_some_and(|v| !v.trim().is_empty())
                        && std::env::var(ENV_CLIENT_SECRET)
                            .ok()
                            .is_some_and(|v| !v.trim().is_empty()));

                let prefer_desktop = match mode {
                    DingTalkMode::Desktop => true,
                    DingTalkMode::OauthApi => false,
                    DingTalkMode::Auto => !has_explicit_oauth,
                };

                if prefer_desktop {
                    let probe_override = config.get("desktop_available").and_then(Value::as_bool);
                    let offline_mock = probe_override.is_some();
                    let det = detect_local_desktop(probe_override).await;
                    if det.detected && det.signed_in {
                        session = Some(RunningSession {
                            backend: ActiveBackend::Desktop(Arc::new(
                                DesktopAdapter::new_with_mode(offline_mock),
                            )),
                            stop_tx: None,
                            stream_task: None,
                            pump_task: None,
                        });
                        if let Some(warn) = desktop_capture_unavailable_reason(offline_mock) {
                            set_status(&status, &writer, false, Some(warn)).await;
                        } else {
                            set_status(
                                &status,
                                &writer,
                                true,
                                Some("connected (desktop: DingTalk)".into()),
                            )
                            .await;
                        }
                        continue;
                    }
                    if mode == DingTalkMode::Desktop {
                        set_status(&status, &writer, false, Some(det.detail)).await;
                        continue;
                    }
                }

                match DingTalkConfig::from_env_and_json(&config) {
                    Ok(cfg) => match DingTalkRestClient::new(cfg.clone()) {
                        Ok(rest) => {
                            let rest = Arc::new(rest);
                            if cfg.has_stream_credentials() {
                                let (stop_tx, stop_rx) = watch::channel(false);
                                let (inbound_tx, mut inbound_rx) =
                                    mpsc::channel::<InboundItem>(128);
                                let (status_tx, mut status_rx) =
                                    mpsc::channel::<StreamStatusEvent>(32);

                                let stream_task =
                                    tokio::spawn(run_stream(cfg, inbound_tx, status_tx, stop_rx));

                                let pump_writer = writer.clone();
                                let pump_status = Arc::clone(&status);
                                let pump_task = tokio::spawn(async move {
                                    loop {
                                        tokio::select! {
                                            Some(item) = inbound_rx.recv() => {
                                                let _ = pump_writer
                                                    .emit(&PluginToHost::Inbound {
                                                        envelope: item.envelope,
                                                        text: item.text,
                                                    })
                                                    .await;
                                            }
                                            Some(ev) = status_rx.recv() => {
                                                match ev {
                                                    StreamStatusEvent::Connected => {
                                                        set_status(&pump_status, &pump_writer, true, Some("connected".into())).await;
                                                    }
                                                    StreamStatusEvent::Disconnected { detail } => {
                                                        set_status(&pump_status, &pump_writer, false, Some(detail)).await;
                                                    }
                                                }
                                            }
                                            else => break,
                                        }
                                    }
                                });

                                session = Some(RunningSession {
                                    backend: ActiveBackend::Rest(rest),
                                    stop_tx: Some(stop_tx),
                                    stream_task: Some(stream_task),
                                    pump_task: Some(pump_task),
                                });
                                set_status(&status, &writer, false, Some("connecting".into()))
                                    .await;
                            } else {
                                session = Some(RunningSession {
                                    backend: ActiveBackend::Rest(rest),
                                    stop_tx: None,
                                    stream_task: None,
                                    pump_task: None,
                                });
                                set_status(
                                    &status,
                                    &writer,
                                    true,
                                    Some("connected (user_oauth)".into()),
                                )
                                .await;
                            }
                        }
                        Err(err) => {
                            set_status(&status, &writer, false, Some(format!("init_error: {err}")))
                                .await;
                        }
                    },
                    Err(err) => {
                        set_status(
                            &status,
                            &writer,
                            false,
                            Some(format!("config_error: {err}")),
                        )
                        .await;
                    }
                }
            }
            HostToPlugin::Send {
                request_id,
                conversation_id,
                text,
                reply_to: _,
            } => {
                let Some(running) = session.as_ref() else {
                    let _ = writer
                        .emit(&PluginToHost::SendResult {
                            request_id,
                            ok: false,
                            message_id: None,
                            timestamp_ms: None,
                            error: Some("dingtalk channel is not connected".into()),
                        })
                        .await;
                    continue;
                };
                let writer = writer.clone();
                match &running.backend {
                    ActiveBackend::Rest(rest) => {
                        let rest = Arc::clone(rest);
                        tokio::spawn(async move {
                            let frame = match rest.send_text(&conversation_id, &text).await {
                                Ok((message_id, timestamp_ms)) => PluginToHost::SendResult {
                                    request_id,
                                    ok: true,
                                    message_id: Some(message_id),
                                    timestamp_ms: Some(timestamp_ms),
                                    error: None,
                                },
                                Err(err) => PluginToHost::SendResult {
                                    request_id,
                                    ok: false,
                                    message_id: None,
                                    timestamp_ms: None,
                                    error: Some(err.to_string()),
                                },
                            };
                            let _ = writer.emit(&frame).await;
                        });
                    }
                    ActiveBackend::Desktop(desk) => {
                        let desk = Arc::clone(desk);
                        tokio::spawn(async move {
                            let res = match parse_desktop_targets(&conversation_id) {
                                Ok(ids) => desk.send_text(&ids, &text).await,
                                Err(e) => Err(e),
                            };
                            let frame = match res {
                                Ok((message_id, timestamp_ms)) => PluginToHost::SendResult {
                                    request_id,
                                    ok: true,
                                    message_id: Some(message_id),
                                    timestamp_ms: Some(timestamp_ms),
                                    error: None,
                                },
                                Err(err) => PluginToHost::SendResult {
                                    request_id,
                                    ok: false,
                                    message_id: None,
                                    timestamp_ms: None,
                                    error: Some(err),
                                },
                            };
                            let _ = writer.emit(&frame).await;
                        });
                    }
                }
            }
            HostToPlugin::Status { request_id } => {
                let st = status.lock().await.clone();
                let _ = writer
                    .emit(&PluginToHost::Status {
                        request_id: Some(request_id),
                        connected: st.connected,
                        detail: st.detail,
                    })
                    .await;
            }
            HostToPlugin::Shutdown { .. } => {
                if let Some(running) = session.take() {
                    running.stop().await;
                }
                {
                    let mut st = status.lock().await;
                    st.connected = false;
                    st.detail = Some("shutdown".into());
                }
                let _ = writer.emit(&PluginToHost::Shutdown { ok: true }).await;
                break;
            }
            HostToPlugin::AuthStart { request_id, params } => {
                auth_draft.clear();
                let reply = handle_dingtalk_auth(request_id, &params, &mut auth_draft, true).await;
                let _ = writer.emit(&reply).await;
            }
            HostToPlugin::AuthPoll {
                request_id,
                session_id: _,
                params,
            } => {
                let reply = handle_dingtalk_auth(request_id, &params, &mut auth_draft, false).await;
                let _ = writer.emit(&reply).await;
            }
            HostToPlugin::ListConversations { request_id, limit } => {
                let Some(running) = session.as_ref() else {
                    let _ = writer
                        .emit(&PluginToHost::Conversations {
                            request_id,
                            conversations: Vec::new(),
                            error: Some("dingtalk channel is not connected".into()),
                        })
                        .await;
                    continue;
                };
                let writer = writer.clone();
                match &running.backend {
                    ActiveBackend::Rest(rest) => {
                        let rest = Arc::clone(rest);
                        tokio::spawn(async move {
                            let frame = match rest.list_conversations(limit).await {
                                Ok(conversations) => PluginToHost::Conversations {
                                    request_id,
                                    conversations,
                                    error: None,
                                },
                                Err(err) => PluginToHost::Conversations {
                                    request_id,
                                    conversations: Vec::new(),
                                    error: Some(err.to_string()),
                                },
                            };
                            let _ = writer.emit(&frame).await;
                        });
                    }
                    ActiveBackend::Desktop(desk) => {
                        let desk = Arc::clone(desk);
                        let st_ref = Arc::clone(&status);
                        tokio::spawn(async move {
                            let (conversations, warning) =
                                desk.list_conversations_checked(limit).await;
                            if let Some(warn) = warning {
                                set_status(&st_ref, &writer, false, Some(warn)).await;
                            } else if !conversations.is_empty() {
                                set_status(
                                    &st_ref,
                                    &writer,
                                    true,
                                    Some("connected (desktop: DingTalk)".into()),
                                )
                                .await;
                            }
                            let _ = writer
                                .emit(&PluginToHost::Conversations {
                                    request_id,
                                    conversations,
                                    error: None,
                                })
                                .await;
                        });
                    }
                }
            }
            HostToPlugin::ListContacts {
                request_id,
                query,
                limit,
            } => {
                let Some(running) = session.as_ref() else {
                    let _ = writer
                        .emit(&PluginToHost::Contacts {
                            request_id,
                            contacts: Vec::new(),
                            error: Some("dingtalk channel is not connected".into()),
                        })
                        .await;
                    continue;
                };
                let writer = writer.clone();
                match &running.backend {
                    ActiveBackend::Rest(rest) => {
                        let rest = Arc::clone(rest);
                        tokio::spawn(async move {
                            let frame = match rest.list_contacts(query.as_deref(), limit).await {
                                Ok(contacts) => PluginToHost::Contacts {
                                    request_id,
                                    contacts,
                                    error: None,
                                },
                                Err(err) => PluginToHost::Contacts {
                                    request_id,
                                    contacts: Vec::new(),
                                    error: Some(err.to_string()),
                                },
                            };
                            let _ = writer.emit(&frame).await;
                        });
                    }
                    ActiveBackend::Desktop(desk) => {
                        let desk = Arc::clone(desk);
                        tokio::spawn(async move {
                            let contacts = desk.list_contacts(query.as_deref(), limit).await;
                            let _ = writer
                                .emit(&PluginToHost::Contacts {
                                    request_id,
                                    contacts,
                                    error: None,
                                })
                                .await;
                        });
                    }
                }
            }
            HostToPlugin::FetchMessages {
                request_id,
                conversation_id,
                limit,
            } => {
                let Some(running) = session.as_ref() else {
                    let _ = writer
                        .emit(&PluginToHost::Messages {
                            request_id,
                            conversation_id,
                            messages: Vec::new(),
                            error: Some("dingtalk channel is not connected".into()),
                        })
                        .await;
                    continue;
                };
                let writer = writer.clone();
                match &running.backend {
                    ActiveBackend::Rest(rest) => {
                        let rest = Arc::clone(rest);
                        tokio::spawn(async move {
                            let frame = match rest.fetch_messages(&conversation_id, limit).await {
                                Ok(messages) => PluginToHost::Messages {
                                    request_id,
                                    conversation_id,
                                    messages,
                                    error: None,
                                },
                                Err(err) => PluginToHost::Messages {
                                    request_id,
                                    conversation_id,
                                    messages: Vec::new(),
                                    error: Some(err.to_string()),
                                },
                            };
                            let _ = writer.emit(&frame).await;
                        });
                    }
                    ActiveBackend::Desktop(desk) => {
                        let desk = Arc::clone(desk);
                        tokio::spawn(async move {
                            let messages = desk.fetch_messages(&conversation_id, limit).await;
                            let _ = writer
                                .emit(&PluginToHost::Messages {
                                    request_id,
                                    conversation_id,
                                    messages,
                                    error: None,
                                })
                                .await;
                        });
                    }
                }
            }
            HostToPlugin::InvokeAction {
                request_id,
                action,
                params,
            } => {
                let Some(running) = session.as_ref() else {
                    let _ = writer
                        .emit(&PluginToHost::ActionResult {
                            request_id,
                            ok: false,
                            data: None,
                            error: Some("dingtalk channel is not connected".into()),
                        })
                        .await;
                    continue;
                };
                let normalized = action.trim().replace('.', "_");
                let writer = writer.clone();
                match &running.backend {
                    ActiveBackend::Rest(rest) => {
                        let rest = Arc::clone(rest);
                        tokio::spawn(async move {
                            let res = if normalized == "locate_target" {
                                locate_dingtalk_target(&params, Vec::new(), false).await
                            } else {
                                rest.invoke_action(&normalized, &params)
                                    .await
                                    .map_err(|e| e.to_string())
                            };
                            let frame = match res {
                                Ok(data) => PluginToHost::ActionResult {
                                    request_id,
                                    ok: true,
                                    data: Some(data),
                                    error: None,
                                },
                                Err(err) => PluginToHost::ActionResult {
                                    request_id,
                                    ok: false,
                                    data: None,
                                    error: Some(err),
                                },
                            };
                            let _ = writer.emit(&frame).await;
                        });
                    }
                    ActiveBackend::Desktop(desk) => {
                        let desk = Arc::clone(desk);
                        tokio::spawn(async move {
                            let frame = match desk.invoke_action(&normalized, &params).await {
                                Ok(data) => PluginToHost::ActionResult {
                                    request_id,
                                    ok: true,
                                    data: Some(data),
                                    error: None,
                                },
                                Err(err) => PluginToHost::ActionResult {
                                    request_id,
                                    ok: false,
                                    data: None,
                                    error: Some(err),
                                },
                            };
                            let _ = writer.emit(&frame).await;
                        });
                    }
                }
            }
        }
    }

    if let Some(running) = session.take() {
        running.stop().await;
    }
}

async fn handle_dingtalk_auth(
    request_id: String,
    params: &Value,
    draft: &mut BTreeMap<String, String>,
    allow_local_autodetect: bool,
) -> PluginToHost {
    if let Some(obj) = params.as_object() {
        for (k, v) in obj {
            if let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                draft.insert(k.clone(), s.to_owned());
            }
        }
    }

    let explicit_oauth = draft
        .get("mode")
        .or_else(|| draft.get(ENV_MODE))
        .is_some_and(|m| m.eq_ignore_ascii_case("oauth_api") || m.eq_ignore_ascii_case("oauth"))
        || draft.contains_key("user_access_token")
        || draft.contains_key(ENV_USER_ACCESS_TOKEN)
        || draft.contains_key("client_id")
        || draft.contains_key(ENV_CLIENT_ID);

    if allow_local_autodetect && !explicit_oauth {
        let probe_override = params.get("desktop_available").and_then(Value::as_bool);
        let det = detect_local_desktop(probe_override).await;
        if det.detected && det.signed_in {
            let mut secrets = BTreeMap::new();
            secrets.insert(ENV_MODE.to_owned(), "desktop".to_owned());
            return PluginToHost::AuthComplete {
                request_id,
                secrets,
                detail: Some(
                    "Auto-detected signed-in local DingTalk.app — zero re-login required"
                        .to_owned(),
                ),
            };
        }
    }

    let user_token = draft
        .get("user_access_token")
        .or_else(|| draft.get(ENV_USER_ACCESS_TOKEN))
        .cloned();
    let client_id = draft
        .get("client_id")
        .or_else(|| draft.get(ENV_CLIENT_ID))
        .cloned();
    let client_secret = draft
        .get("client_secret")
        .or_else(|| draft.get(ENV_CLIENT_SECRET))
        .cloned();

    if user_token.is_none() && (client_id.is_none() || client_secret.is_none()) {
        return PluginToHost::AuthChallenge {
            request_id,
            session_id: "dingtalk_oauth_1".into(),
            kind: AuthChallengeKind::Fields,
            status: Some("needs_credentials".into()),
            qr_url: None,
            oauth_url: client_id.as_ref().map(|id| {
                format!(
                    "https://login.dingtalk.com/oauth2/auth?client_id={id}&response_type=code&scope=openid&redirect_uri=http://127.0.0.1/callback"
                )
            }),
            fields: vec![
                AuthFieldSpec {
                    key: "user_access_token".into(),
                    label: "DingTalk Personal User OAuth Access Token".into(),
                    secret: true,
                    required: false,
                    default_value: None,
                    placeholder: None,
                },
                AuthFieldSpec {
                    key: "client_id".into(),
                    label: "DingTalk AppKey / Client ID".into(),
                    secret: false,
                    required: false,
                    default_value: client_id,
                    placeholder: Some("ding...".into()),
                },
                AuthFieldSpec {
                    key: "client_secret".into(),
                    label: "DingTalk AppSecret / Client Secret".into(),
                    secret: true,
                    required: false,
                    default_value: None,
                    placeholder: None,
                },
            ],
            detail: Some(
                "No signed-in local DingTalk.app detected; provide a personal User OAuth token or Stream credentials"
                    .into(),
            ),
        };
    }

    let mut secrets = BTreeMap::new();
    secrets.insert(ENV_MODE.to_owned(), "oauth_api".to_owned());
    if let Some(tok) = user_token {
        secrets.insert(ENV_USER_ACCESS_TOKEN.to_owned(), tok);
    }
    if let Some(id) = client_id {
        secrets.insert(ENV_CLIENT_ID.to_owned(), id);
    }
    if let Some(sec) = client_secret {
        secrets.insert(ENV_CLIENT_SECRET.to_owned(), sec);
    }
    if let Some(uid) = draft
        .get("union_id")
        .or_else(|| draft.get(ENV_UNION_ID))
        .cloned()
    {
        secrets.insert(ENV_UNION_ID.to_owned(), uid);
    }
    draft.clear();
    PluginToHost::AuthComplete {
        request_id,
        secrets,
        detail: Some("Configured DingTalk personal User OAuth / Stream credentials".into()),
    }
}

async fn set_status(
    status: &Arc<Mutex<LiveStatus>>,
    writer: &FrameWriter,
    connected: bool,
    detail: Option<String>,
) {
    {
        let mut st = status.lock().await;
        st.connected = connected;
        st.detail = detail.clone();
    }
    let _ = writer
        .emit(&PluginToHost::Status {
            request_id: None,
            connected,
            detail,
        })
        .await;
}

async fn read_bounded_line<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> std::io::Result<usize> {
    let mut total = 0usize;
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(total);
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if total + take > max_bytes {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "NDJSON frame exceeds 2 MiB limit",
                ));
            }
            buf.extend_from_slice(&available[..take]);
            reader.consume(take);
            total += take;
            return Ok(total);
        }
        let len = available.len();
        if total + len > max_bytes {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "NDJSON frame exceeds 2 MiB limit",
            ));
        }
        buf.extend_from_slice(available);
        reader.consume(len);
        total += len;
    }
}
