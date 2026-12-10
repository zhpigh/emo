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
    CHANNEL_ID, DISPLAY_NAME, ENV_APP_ID, ENV_APP_SECRET, ENV_MODE, ENV_USER_ACCESS_TOKEN,
    FeishuConfig, FeishuMode, PLUGIN_ID,
};
use crate::local::{
    DEFAULT_LOCAL_POLL_MS, ENV_POLL_MS, LocalFeishuAdapter, LocalFeishuKind, detect_local_feishu,
    locate_feishu_target,
};
use crate::transport::{FeishuRestClient, parse_feishu_targets};
use crate::ws::{InboundItem, WsStatusEvent, run_long_connection};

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
            name: "doc_read".into(),
            description: "Read a Feishu Docx document's raw content in memory".into(),
            input_schema: json!({
                "type": "object",
                "required": ["document_id"],
                "properties": {
                    "document_id": { "type": "string" }
                }
            }),
            requires_approval: false,
        },
        PluginActionSpec {
            name: "doc_create".into(),
            description: "Create a new Feishu Docx document in the user's personal workspace"
                .into(),
            input_schema: json!({
                "type": "object",
                "required": ["title"],
                "properties": {
                    "title": { "type": "string" },
                    "folder_token": { "type": "string" }
                }
            }),
            requires_approval: true,
        },
        PluginActionSpec {
            name: "calendar_list".into(),
            description: "List Feishu personal calendars and optional upcoming events".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "calendar_id": { "type": "string" },
                    "limit": { "type": "integer" }
                }
            }),
            requires_approval: false,
        },
        PluginActionSpec {
            name: "locate_target".into(),
            description: "Bring Feishu/Lark desktop forward and return screen coordinates for a target conversation, contact, or group row".into(),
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
    Rest(Arc<FeishuRestClient>),
    Local(Arc<LocalFeishuAdapter>),
}

struct RunningSession {
    backend: ActiveBackend,
    stop_tx: Option<watch::Sender<bool>>,
    ws_task: Option<JoinHandle<()>>,
    pump_task: Option<JoinHandle<()>>,
}

impl RunningSession {
    async fn stop(self) {
        if let Some(tx) = self.stop_tx {
            let _ = tx.send(true);
        }
        if let Some(ws) = self.ws_task {
            let _ = tokio::time::timeout(Duration::from_millis(250), ws).await;
        }
        if let Some(pump) = self.pump_task {
            pump.abort();
        }
        if let ActiveBackend::Rest(rest) = self.backend {
            rest.clear_secrets().await;
        }
    }
}

fn parse_local_override(val: &Value) -> Option<Option<LocalFeishuKind>> {
    if let Some(raw) = val.get("local_detected") {
        if raw.is_null() || raw == &Value::Bool(false) {
            return Some(None);
        }
        if let Some(s) = raw.as_str() {
            return Some(match s {
                "local_cli" | "lark_cli" => Some(LocalFeishuKind::LarkCli),
                "desktop" | "feishu_app" | "lark_app" => Some(LocalFeishuKind::DesktopApp),
                _ => None,
            });
        }
    }
    None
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
                let mode = match FeishuMode::parse(&mode_raw) {
                    Ok(m) => m,
                    Err(err) => {
                        set_status(&status, &writer, false, Some(err.to_string())).await;
                        continue;
                    }
                };

                let has_explicit_oauth = config.get("app_id").is_some()
                    || config.get("user_access_token").is_some()
                    || std::env::var(ENV_USER_ACCESS_TOKEN)
                        .ok()
                        .is_some_and(|v| !v.trim().is_empty())
                    || (std::env::var(ENV_APP_ID)
                        .ok()
                        .is_some_and(|v| !v.trim().is_empty())
                        && std::env::var(ENV_APP_SECRET)
                            .ok()
                            .is_some_and(|v| !v.trim().is_empty()));

                let prefer_local = match mode {
                    FeishuMode::LocalCli | FeishuMode::Desktop => true,
                    FeishuMode::OauthApi => false,
                    FeishuMode::Auto => !has_explicit_oauth,
                };

                if prefer_local {
                    let probe_override = parse_local_override(&config);
                    let offline_mock = probe_override.is_some();
                    let det = if let Some(over) = probe_override {
                        detect_local_feishu(Some(over)).await
                    } else {
                        match mode {
                            FeishuMode::LocalCli => {
                                detect_local_feishu(Some(Some(LocalFeishuKind::LarkCli))).await
                            }
                            FeishuMode::Desktop => {
                                detect_local_feishu(Some(Some(LocalFeishuKind::DesktopApp))).await
                            }
                            _ => detect_local_feishu(None).await,
                        }
                    };
                    if let Some(kind) = det.kind {
                        let adapter = Arc::new(LocalFeishuAdapter::new(kind, offline_mock));
                        let (stop_tx, pump_task) = if adapter.is_live_cli() {
                            let poll_ms = config
                                .get("poll_ms")
                                .and_then(Value::as_u64)
                                .or_else(|| {
                                    std::env::var(ENV_POLL_MS)
                                        .ok()
                                        .and_then(|v| v.trim().parse::<u64>().ok())
                                })
                                .unwrap_or(DEFAULT_LOCAL_POLL_MS)
                                .max(2_000);
                            let (tx, mut rx) = watch::channel(false);
                            let poll_adapter = Arc::clone(&adapter);
                            let poll_writer = writer.clone();
                            let task = tokio::spawn(async move {
                                // Seed baseline on first pass so old history is never re-emitted.
                                let _ = poll_adapter.poll_new_inbound().await;
                                loop {
                                    tokio::select! {
                                        _ = rx.changed() => break,
                                        _ = tokio::time::sleep(Duration::from_millis(poll_ms)) => {}
                                    }
                                    if *rx.borrow() {
                                        break;
                                    }
                                    for (envelope, text) in poll_adapter.poll_new_inbound().await {
                                        let _ = poll_writer
                                            .emit(&PluginToHost::Inbound { envelope, text })
                                            .await;
                                    }
                                }
                            });
                            (Some(tx), Some(task))
                        } else {
                            (None, None)
                        };
                        session = Some(RunningSession {
                            backend: ActiveBackend::Local(adapter),
                            stop_tx,
                            ws_task: None,
                            pump_task,
                        });
                        set_status(
                            &status,
                            &writer,
                            true,
                            Some(format!("connected ({})", kind.display_name())),
                        )
                        .await;
                        continue;
                    }
                    if matches!(mode, FeishuMode::LocalCli | FeishuMode::Desktop) {
                        set_status(&status, &writer, false, Some(det.detail)).await;
                        continue;
                    }
                }

                match FeishuConfig::from_env_and_json(&config) {
                    Ok(cfg) => match FeishuRestClient::new(cfg.clone()) {
                        Ok(rest) => {
                            let rest = Arc::new(rest);
                            if cfg.has_app_credentials() {
                                let (stop_tx, stop_rx) = watch::channel(false);
                                let (inbound_tx, mut inbound_rx) =
                                    mpsc::channel::<InboundItem>(128);
                                let (status_tx, mut status_rx) = mpsc::channel::<WsStatusEvent>(32);

                                let ws_task = tokio::spawn(run_long_connection(
                                    cfg,
                                    Arc::clone(&rest),
                                    inbound_tx,
                                    status_tx,
                                    stop_rx,
                                ));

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
                                                    WsStatusEvent::Connected => {
                                                        set_status(&pump_status, &pump_writer, true, Some("connected".into())).await;
                                                    }
                                                    WsStatusEvent::Disconnected { detail } => {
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
                                    ws_task: Some(ws_task),
                                    pump_task: Some(pump_task),
                                });
                                set_status(&status, &writer, false, Some("connecting".into()))
                                    .await;
                            } else {
                                // Pure User OAuth token mode (no WS bot app creds required)
                                session = Some(RunningSession {
                                    backend: ActiveBackend::Rest(rest),
                                    stop_tx: None,
                                    ws_task: None,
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
                reply_to,
            } => {
                let Some(running) = session.as_ref() else {
                    let _ = writer
                        .emit(&PluginToHost::SendResult {
                            request_id,
                            ok: false,
                            message_id: None,
                            timestamp_ms: None,
                            error: Some("feishu channel is not connected".into()),
                        })
                        .await;
                    continue;
                };
                let writer = writer.clone();
                match &running.backend {
                    ActiveBackend::Rest(rest) => {
                        let rest = Arc::clone(rest);
                        tokio::spawn(async move {
                            let frame = match rest
                                .send_text(&conversation_id, &text, reply_to.as_deref())
                                .await
                            {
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
                    ActiveBackend::Local(local) => {
                        let local = Arc::clone(local);
                        tokio::spawn(async move {
                            let res = match parse_feishu_targets(&conversation_id) {
                                Ok(targets) => {
                                    let raw: Vec<String> = targets
                                        .into_iter()
                                        .map(|t| match t {
                                            crate::transport::FeishuTarget::User(u) => {
                                                format!("user:{u}")
                                            }
                                            crate::transport::FeishuTarget::Chat(c) => c,
                                        })
                                        .collect();
                                    local.send_text(&raw, &text, reply_to.as_deref()).await
                                }
                                Err(e) => Err(e.to_string()),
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
                let reply = handle_feishu_auth(request_id, &params, &mut auth_draft, true).await;
                let _ = writer.emit(&reply).await;
            }
            HostToPlugin::AuthPoll {
                request_id,
                session_id: _,
                params,
            } => {
                let reply = handle_feishu_auth(request_id, &params, &mut auth_draft, false).await;
                let _ = writer.emit(&reply).await;
            }
            HostToPlugin::ListConversations { request_id, limit } => {
                let Some(running) = session.as_ref() else {
                    let _ = writer
                        .emit(&PluginToHost::Conversations {
                            request_id,
                            conversations: Vec::new(),
                            error: Some("feishu channel is not connected".into()),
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
                    ActiveBackend::Local(local) => {
                        let local = Arc::clone(local);
                        tokio::spawn(async move {
                            let frame = match local.list_conversations(limit).await {
                                Ok(conversations) => PluginToHost::Conversations {
                                    request_id,
                                    conversations,
                                    error: None,
                                },
                                Err(err) => PluginToHost::Conversations {
                                    request_id,
                                    conversations: Vec::new(),
                                    error: Some(err),
                                },
                            };
                            let _ = writer.emit(&frame).await;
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
                            error: Some("feishu channel is not connected".into()),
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
                    ActiveBackend::Local(local) => {
                        let local = Arc::clone(local);
                        tokio::spawn(async move {
                            let frame = match local.list_contacts(query.as_deref(), limit).await {
                                Ok(contacts) => PluginToHost::Contacts {
                                    request_id,
                                    contacts,
                                    error: None,
                                },
                                Err(err) => PluginToHost::Contacts {
                                    request_id,
                                    contacts: Vec::new(),
                                    error: Some(err),
                                },
                            };
                            let _ = writer.emit(&frame).await;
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
                            error: Some("feishu channel is not connected".into()),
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
                    ActiveBackend::Local(local) => {
                        let local = Arc::clone(local);
                        tokio::spawn(async move {
                            let frame = match local.fetch_messages(&conversation_id, limit).await {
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
                                    error: Some(err),
                                },
                            };
                            let _ = writer.emit(&frame).await;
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
                            error: Some("feishu channel is not connected".into()),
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
                                locate_feishu_target(&params, Vec::new(), false).await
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
                    ActiveBackend::Local(local) => {
                        let local = Arc::clone(local);
                        tokio::spawn(async move {
                            let frame = match local.invoke_action(&normalized, &params).await {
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

async fn handle_feishu_auth(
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
        || draft.contains_key("app_id")
        || draft.contains_key(ENV_APP_ID);

    // Priority 1: Zero-relogin authenticated `lark-cli` or running `Feishu.app`/`Lark.app`.
    if allow_local_autodetect && !explicit_oauth {
        let det = detect_local_feishu(parse_local_override(params)).await;
        if let Some(kind) = det.kind {
            let mut secrets = BTreeMap::new();
            secrets.insert(ENV_MODE.to_owned(), kind.as_str().to_owned());
            return PluginToHost::AuthComplete {
                request_id,
                secrets,
                detail: Some(format!(
                    "Auto-detected {} — zero re-login required",
                    kind.display_name()
                )),
            };
        }
    }

    let user_token = draft
        .get("user_access_token")
        .or_else(|| draft.get(ENV_USER_ACCESS_TOKEN))
        .cloned();
    let app_id = draft
        .get("app_id")
        .or_else(|| draft.get(ENV_APP_ID))
        .cloned();
    let app_secret = draft
        .get("app_secret")
        .or_else(|| draft.get(ENV_APP_SECRET))
        .cloned();

    if user_token.is_none() && (app_id.is_none() || app_secret.is_none()) {
        return PluginToHost::AuthChallenge {
            request_id,
            session_id: "feishu_oauth_1".into(),
            kind: AuthChallengeKind::Fields,
            status: Some("needs_credentials".into()),
            qr_url: None,
            oauth_url: app_id.as_ref().map(|id| {
                format!(
                    "https://open.feishu.cn/open-apis/authen/v1/authorize?app_id={id}&redirect_uri=http://127.0.0.1/callback"
                )
            }),
            fields: vec![
                AuthFieldSpec {
                    key: "user_access_token".into(),
                    label: "Feishu Personal User Access Token (u-...)".into(),
                    secret: true,
                    required: false,
                    default_value: None,
                    placeholder: Some("u-...".into()),
                },
                AuthFieldSpec {
                    key: "app_id".into(),
                    label: "Feishu App ID (for WebSocket long connection)".into(),
                    secret: false,
                    required: false,
                    default_value: app_id,
                    placeholder: Some("cli_...".into()),
                },
                AuthFieldSpec {
                    key: "app_secret".into(),
                    label: "Feishu App Secret".into(),
                    secret: true,
                    required: false,
                    default_value: None,
                    placeholder: None,
                },
            ],
            detail: Some(
                "No signed-in local lark-cli or Feishu.app detected; provide a personal User OAuth token or app credentials"
                    .into(),
            ),
        };
    }

    let mut secrets = BTreeMap::new();
    secrets.insert(ENV_MODE.to_owned(), "oauth_api".to_owned());
    if let Some(tok) = user_token {
        secrets.insert(ENV_USER_ACCESS_TOKEN.to_owned(), tok);
    }
    if let Some(id) = app_id {
        secrets.insert(ENV_APP_ID.to_owned(), id);
    }
    if let Some(sec) = app_secret {
        secrets.insert(ENV_APP_SECRET.to_owned(), sec);
    }
    draft.clear();
    PluginToHost::AuthComplete {
        request_id,
        secrets,
        detail: Some("Configured Feishu personal User OAuth / OpenAPI credentials".into()),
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
