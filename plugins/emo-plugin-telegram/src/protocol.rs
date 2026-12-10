use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use emo_proto::{
    AuthChallengeKind, AuthFieldSpec, HostToPlugin, MAX_FRAME_BYTES, PROTOCOL_VERSION,
    PluginActionSpec, PluginToHost,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{Mutex, mpsc, watch};
use zeroize::Zeroizing;

use crate::config::{
    ENV_API_HASH, ENV_API_ID, ENV_MODE, ENV_SESSION, MAX_TEXT_CHARS, ReconnectBudgetConfig,
    TelegramConfig, TelegramMode, validate_api_hash, validate_loopback_addr,
};
use crate::desktop::{DesktopAdapter, detect_local_desktop};
use crate::mtproto::{MtprotoAuthFlow, MtprotoClient, format_qr_login_url};
use crate::session::AuthKeySession;
use crate::transport::{LoopbackBackend, TelegramBackend};

pub const PLUGIN_ID: &str = "telegram";
pub const CHANNEL_ID: &str = "telegram";
pub const DISPLAY_NAME: &str = "Telegram";
pub const MAX_MESSAGE_BYTES: usize = 64 * 1024;
pub const MAX_MULTI_TARGETS: usize = 32;

pub fn capabilities() -> Vec<String> {
    vec![
        "receive_text".to_owned(),
        "send_text".to_owned(),
        "auth_qr".to_owned(),
        "auth_discover".to_owned(),
        "list_conversations".to_owned(),
        "list_contacts".to_owned(),
        "fetch_messages".to_owned(),
    ]
}

pub fn action_specs() -> Vec<PluginActionSpec> {
    vec![
        PluginActionSpec {
            name: "message_react".to_owned(),
            description: "React to a Telegram message with an emoji (personal account)".to_owned(),
            input_schema: json!({
                "type": "object",
                "required": ["conversation_id", "message_id", "emoji"],
                "properties": {
                    "conversation_id": { "type": "string" },
                    "message_id": { "type": "integer" },
                    "emoji": { "type": "string" }
                }
            }),
            requires_approval: true,
        },
        PluginActionSpec {
            name: "chat_pin".to_owned(),
            description: "Pin a message in a Telegram chat, group, or channel".to_owned(),
            input_schema: json!({
                "type": "object",
                "required": ["conversation_id", "message_id"],
                "properties": {
                    "conversation_id": { "type": "string" },
                    "message_id": { "type": "integer" },
                    "silent": { "type": "boolean" }
                }
            }),
            requires_approval: true,
        },
        PluginActionSpec {
            name: "channel_search".to_owned(),
            description: "Search Telegram channels, groups, users, or chat messages in memory"
                .to_owned(),
            input_schema: json!({
                "type": "object",
                "required": ["query"],
                "properties": {
                    "query": { "type": "string" },
                    "conversation_id": { "type": "string" },
                    "limit": { "type": "integer" }
                }
            }),
            requires_approval: false,
        },
    ]
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TelegramTarget {
    User(i64),
    Group(i64),
    Channel(i64),
    Chat {
        chat_id: i64,
        message_thread_id: Option<i64>,
    },
    Username(String),
}

impl TelegramTarget {
    pub fn canonical_id(&self) -> String {
        match self {
            Self::User(id) => format!("user:{id}"),
            Self::Group(id) => format!("group:{id}"),
            Self::Channel(id) => format!("channel:{id}"),
            Self::Chat {
                chat_id,
                message_thread_id: Some(topic),
            } => format!("chat:{chat_id}:topic:{topic}"),
            Self::Chat {
                chat_id,
                message_thread_id: None,
            } => format!("chat:{chat_id}"),
            Self::Username(u) => format!("@{u}"),
        }
    }

    pub fn parse_single(raw: &str) -> Result<Self, String> {
        let s = raw.trim();
        let invalid = || format!("invalid Telegram target `{s}`");
        if s.is_empty() || s.len() > 256 {
            return Err(invalid());
        }
        if let Some(rest) = s.strip_prefix('@') {
            if rest.len() >= 3
                && rest.len() <= 64
                && rest.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            {
                return Ok(Self::Username(rest.to_owned()));
            }
            return Err(invalid());
        }
        if let Some(rest) = s.strip_prefix("user:") {
            let id = rest.parse::<i64>().map_err(|_| invalid())?;
            if id <= 0 {
                return Err(invalid());
            }
            return Ok(Self::User(id));
        }
        if let Some(rest) = s.strip_prefix("group:") {
            let id = rest.parse::<i64>().map_err(|_| invalid())?;
            if id == 0 {
                return Err(invalid());
            }
            return Ok(Self::Group(id));
        }
        if let Some(rest) = s.strip_prefix("channel:") {
            let id = rest.parse::<i64>().map_err(|_| invalid())?;
            if id == 0 {
                return Err(invalid());
            }
            return Ok(Self::Channel(id));
        }
        if let Some(rest) = s.strip_prefix("chat:") {
            let (chat_raw, topic_raw) = match rest.split_once(":topic:") {
                Some((c, t)) => (c, Some(t)),
                None => (rest, None),
            };
            let chat_id = chat_raw.parse::<i64>().map_err(|_| invalid())?;
            let message_thread_id = topic_raw
                .map(|raw| raw.parse::<i64>().map_err(|_| invalid()))
                .transpose()?
                .filter(|topic| *topic > 0);
            if chat_id == 0 || topic_raw.is_some() != message_thread_id.is_some() {
                return Err(invalid());
            }
            return Ok(Self::Chat {
                chat_id,
                message_thread_id,
            });
        }
        Err(invalid())
    }

    /// Parses single target (`user:1`, `group:-2`, `channel:-1003`, `chat:42`, `@alice`)
    /// or multi-target (`multi:user:1,group:-2` or `user:1,group:-2`).
    pub fn parse_targets(conversation_id: &str) -> Result<Vec<Self>, String> {
        let trimmed = conversation_id.trim();
        let body = trimmed.strip_prefix("multi:").unwrap_or(trimmed);
        let parts: Vec<&str> = body
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        if parts.is_empty() || parts.len() > MAX_MULTI_TARGETS {
            return Err("Telegram target list must contain 1..=32 targets".to_owned());
        }
        let mut out = Vec::with_capacity(parts.len());
        for part in parts {
            out.push(Self::parse_single(part)?);
        }
        Ok(out)
    }
}

pub fn parse_reply_message_id(reference: &str, conversation: &str) -> Result<i32, String> {
    let invalid = || "invalid Telegram reply_to reference".to_owned();
    let trimmed = reference.trim();
    if let Ok(direct) = trimmed.parse::<i32>()
        && direct > 0
    {
        return Ok(direct);
    }
    let (prefix, raw) = trimmed.rsplit_once(':').ok_or_else(invalid)?;
    if prefix != conversation {
        return Err(invalid());
    }
    let msg_id = raw.parse::<i32>().map_err(|_| invalid())?;
    if msg_id <= 0 {
        return Err(invalid());
    }
    Ok(msg_id)
}

pub fn hash_sender(raw_sender: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(raw_sender.as_bytes());
    format!("sha256:{}", hex::encode(hasher.finalize()))
}

pub fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Tracks bounded consecutive reconnect failures with exponential backoff.
#[derive(Debug, Clone)]
pub struct ReconnectBudget {
    config: ReconnectBudgetConfig,
    consecutive_failures: u32,
}

impl ReconnectBudget {
    pub fn new(config: ReconnectBudgetConfig) -> Self {
        Self {
            config,
            consecutive_failures: 0,
        }
    }

    pub fn record_success(&mut self) {
        self.consecutive_failures = 0;
    }

    pub fn record_failure(&mut self, override_delay: Option<Duration>) -> Option<Duration> {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        if self.consecutive_failures >= self.config.max_attempts {
            return None;
        }
        let exp = 1u32
            .checked_shl(self.consecutive_failures.saturating_sub(1).min(16))
            .unwrap_or(u32::MAX);
        let computed = self
            .config
            .initial_backoff
            .saturating_mul(exp)
            .min(self.config.max_backoff);
        let delay = override_delay
            .map(|d| d.min(self.config.max_backoff))
            .unwrap_or(computed);
        Some(delay)
    }

    pub fn failures(&self) -> u32 {
        self.consecutive_failures
    }
}

enum AuthState {
    Draft {
        fields: BTreeMap<String, String>,
    },
    Mtproto(Box<MtprotoAuthFlow>),
    Loopback {
        backend: Arc<LoopbackBackend>,
        api_id: i32,
        api_hash: Zeroizing<String>,
        method: String,
    },
}

struct SharedState {
    connected: AtomicBool,
    detail: Mutex<String>,
    backend: Mutex<Option<TelegramBackend>>,
    stop_tx: Mutex<Option<watch::Sender<bool>>>,
    bg_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl SharedState {
    fn new() -> Self {
        Self {
            connected: AtomicBool::new(false),
            detail: Mutex::new("disconnected".to_owned()),
            backend: Mutex::new(None),
            stop_tx: Mutex::new(None),
            bg_task: Mutex::new(None),
        }
    }
}

async fn emit_frame(tx: &mpsc::Sender<PluginToHost>, frame: PluginToHost) {
    let _ = tx.send(frame).await;
}

pub async fn run_protocol<R, W>(reader: R, mut writer: W) -> std::io::Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (out_tx, mut out_rx) = mpsc::channel::<PluginToHost>(256);
    let writer_task = tokio::spawn(async move {
        while let Some(frame) = out_rx.recv().await {
            let Ok(mut line) = serde_json::to_vec(&frame) else {
                continue;
            };
            if line.len() + 1 > MAX_FRAME_BYTES {
                continue;
            }
            line.push(b'\n');
            if writer.write_all(&line).await.is_err() || writer.flush().await.is_err() {
                break;
            }
        }
    });

    let state = Arc::new(SharedState::new());
    let mut auth_state: Option<AuthState> = None;
    let mut lines = BufReader::new(reader);
    let mut buf = Vec::new();

    loop {
        buf.clear();
        let n = match read_bounded_line(&mut lines, &mut buf, MAX_FRAME_BYTES).await {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        if n == 0 || buf.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let frame: HostToPlugin = match serde_json::from_slice(&buf) {
            Ok(f) => f,
            Err(_) => continue,
        };

        match frame {
            HostToPlugin::Hello {
                protocol_version, ..
            } => {
                if protocol_version != PROTOCOL_VERSION {
                    emit_frame(&out_tx, PluginToHost::Shutdown { ok: false }).await;
                    break;
                }
                emit_frame(
                    &out_tx,
                    PluginToHost::Hello {
                        protocol_version: PROTOCOL_VERSION,
                        plugin_id: PLUGIN_ID.to_owned(),
                        channel_id: CHANNEL_ID.to_owned(),
                        display_name: DISPLAY_NAME.to_owned(),
                        capabilities: capabilities(),
                        actions: action_specs(),
                    },
                )
                .await;
            }
            HostToPlugin::Connect { config, .. } => {
                stop_bg_task(&state).await;
                handle_connect(&state, &out_tx, &config).await;
            }
            HostToPlugin::Send {
                request_id,
                conversation_id,
                text,
                reply_to,
            } => {
                let state = Arc::clone(&state);
                let out_tx = out_tx.clone();
                tokio::spawn(async move {
                    let result =
                        handle_send(&state, &conversation_id, &text, reply_to.as_deref()).await;
                    let frame = match result {
                        Ok((msg_id, ts)) => PluginToHost::SendResult {
                            request_id,
                            ok: true,
                            message_id: Some(msg_id),
                            timestamp_ms: Some(ts),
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
                    emit_frame(&out_tx, frame).await;
                });
            }
            HostToPlugin::Status { request_id } => {
                let connected = state.connected.load(Ordering::SeqCst);
                let detail = state.detail.lock().await.clone();
                emit_frame(
                    &out_tx,
                    PluginToHost::Status {
                        request_id: Some(request_id),
                        connected,
                        detail: Some(detail),
                    },
                )
                .await;
            }
            HostToPlugin::Shutdown { .. } => {
                stop_bg_task(&state).await;
                emit_frame(&out_tx, PluginToHost::Shutdown { ok: true }).await;
                break;
            }
            HostToPlugin::AuthStart { request_id, params } => {
                let (next_state, reply) = handle_auth_start(request_id, &params).await;
                auth_state = next_state;
                emit_frame(&out_tx, reply).await;
            }
            HostToPlugin::AuthPoll {
                request_id,
                session_id,
                params,
            } => {
                let (next_state, reply) =
                    handle_auth_poll(auth_state.take(), request_id, session_id, &params).await;
                auth_state = next_state;
                emit_frame(&out_tx, reply).await;
            }
            HostToPlugin::ListConversations { request_id, limit } => {
                let state = Arc::clone(&state);
                let out_tx = out_tx.clone();
                tokio::spawn(async move {
                    let backend = state.backend.lock().await.clone();
                    let frame = match backend {
                        Some(b) => match b.list_conversations(limit).await {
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
                        },
                        None => PluginToHost::Conversations {
                            request_id,
                            conversations: Vec::new(),
                            error: Some("Telegram plugin is not connected".to_owned()),
                        },
                    };
                    emit_frame(&out_tx, frame).await;
                });
            }
            HostToPlugin::ListContacts {
                request_id,
                query,
                limit,
            } => {
                let state = Arc::clone(&state);
                let out_tx = out_tx.clone();
                tokio::spawn(async move {
                    let backend = state.backend.lock().await.clone();
                    let frame = match backend {
                        Some(b) => match b.list_contacts(query.as_deref(), limit).await {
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
                        },
                        None => PluginToHost::Contacts {
                            request_id,
                            contacts: Vec::new(),
                            error: Some("Telegram plugin is not connected".to_owned()),
                        },
                    };
                    emit_frame(&out_tx, frame).await;
                });
            }
            HostToPlugin::FetchMessages {
                request_id,
                conversation_id,
                limit,
            } => {
                let state = Arc::clone(&state);
                let out_tx = out_tx.clone();
                tokio::spawn(async move {
                    let backend = state.backend.lock().await.clone();
                    let frame = match backend {
                        Some(b) => match b.fetch_messages(&conversation_id, limit).await {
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
                        },
                        None => PluginToHost::Messages {
                            request_id,
                            conversation_id,
                            messages: Vec::new(),
                            error: Some("Telegram plugin is not connected".to_owned()),
                        },
                    };
                    emit_frame(&out_tx, frame).await;
                });
            }
            HostToPlugin::InvokeAction {
                request_id,
                action,
                params,
            } => {
                let state = Arc::clone(&state);
                let out_tx = out_tx.clone();
                tokio::spawn(async move {
                    let normalized = normalize_action_name(&action);
                    let backend = state.backend.lock().await.clone();
                    let frame = match backend {
                        Some(b) => match b.invoke_action(&normalized, &params).await {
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
                        },
                        None => PluginToHost::ActionResult {
                            request_id,
                            ok: false,
                            data: None,
                            error: Some("Telegram plugin is not connected".to_owned()),
                        },
                    };
                    emit_frame(&out_tx, frame).await;
                });
            }
        }
    }

    stop_bg_task(&state).await;
    drop(out_tx);
    let _ = writer_task.await;
    Ok(())
}

fn normalize_action_name(raw: &str) -> String {
    raw.trim().replace('.', "_")
}

async fn handle_connect(
    state: &Arc<SharedState>,
    out_tx: &mpsc::Sender<PluginToHost>,
    config_json: &Value,
) {
    let cfg = match TelegramConfig::from_env_and_connect_config(config_json) {
        Ok(c) => c,
        Err(err) => {
            emit_disconnected(state, out_tx, err).await;
            return;
        }
    };

    // Loopback test backend (strictly 127.0.0.1, offline E2E only).
    if let Some(addr) = cfg.loopback_addr() {
        let lb = Arc::new(LoopbackBackend::new(addr));
        *state.backend.lock().await = Some(TelegramBackend::Loopback(Arc::clone(&lb)));
        let (stop_tx, stop_rx) = watch::channel(false);
        *state.stop_tx.lock().await = Some(stop_tx);
        let task = tokio::spawn(run_loopback_updates_loop(
            lb,
            cfg.reconnect(),
            out_tx.clone(),
            Arc::clone(state),
            stop_rx,
        ));
        *state.bg_task.lock().await = Some(task);
        return;
    }

    // Priority 1: Zero-relogin local Telegram.app desktop detection when mode=desktop
    // or (mode=auto with no MTProto credentials configured).
    let prefer_desktop = match cfg.mode() {
        TelegramMode::Desktop => true,
        TelegramMode::Mtproto => false,
        TelegramMode::Auto => !cfg.has_mtproto_credentials(),
    };

    if prefer_desktop {
        let detection = detect_local_desktop(cfg.desktop_probe_override()).await;
        if detection.detected && detection.signed_in {
            let app_name = detection.app_name.unwrap_or_else(|| "Telegram".to_owned());
            let adapter = Arc::new(DesktopAdapter::new(app_name.clone()));
            if cfg.desktop_probe_override().is_none() {
                adapter.refresh_from_accessibility().await;
            }
            *state.backend.lock().await = Some(TelegramBackend::Desktop(adapter));
            state.connected.store(true, Ordering::SeqCst);
            let detail = format!("connected (desktop: {app_name})");
            *state.detail.lock().await = detail.clone();
            emit_frame(
                out_tx,
                PluginToHost::Status {
                    request_id: None,
                    connected: true,
                    detail: Some(detail),
                },
            )
            .await;
            return;
        }
        if cfg.mode() == TelegramMode::Desktop {
            emit_disconnected(
                state,
                out_tx,
                format!("Telegram desktop mode requested but {}", detection.detail),
            )
            .await;
            return;
        }
        if !cfg.has_mtproto_credentials() {
            emit_disconnected(
                state,
                out_tx,
                format!(
                    "no signed-in local Telegram.app detected ({}) and {ENV_API_ID}/{ENV_API_HASH} not configured; run `emo connect telegram`",
                    detection.detail
                ),
            )
            .await;
            return;
        }
    }

    // Priority 2: Official Personal MTProto User API via grammers-client.
    match MtprotoClient::connect_from_config(&cfg) {
        Ok(mtproto) => {
            let mtproto = Arc::new(mtproto);
            *state.backend.lock().await = Some(TelegramBackend::Mtproto(Arc::clone(&mtproto)));
            let (stop_tx, stop_rx) = watch::channel(false);
            *state.stop_tx.lock().await = Some(stop_tx);
            let task = tokio::spawn(run_mtproto_loop(
                mtproto,
                out_tx.clone(),
                Arc::clone(state),
                stop_rx,
            ));
            *state.bg_task.lock().await = Some(task);
        }
        Err(err) => {
            emit_disconnected(state, out_tx, err).await;
        }
    }
}

async fn emit_disconnected(
    state: &Arc<SharedState>,
    out_tx: &mpsc::Sender<PluginToHost>,
    detail: String,
) {
    state.connected.store(false, Ordering::SeqCst);
    *state.detail.lock().await = detail.clone();
    emit_frame(
        out_tx,
        PluginToHost::Status {
            request_id: None,
            connected: false,
            detail: Some(detail),
        },
    )
    .await;
}

async fn run_mtproto_loop(
    client: Arc<MtprotoClient>,
    out_tx: mpsc::Sender<PluginToHost>,
    state: Arc<SharedState>,
    stop: watch::Receiver<bool>,
) {
    match client.is_authorized().await {
        Ok(true) => {
            state.connected.store(true, Ordering::SeqCst);
            let detail = "connected (mtproto personal account)".to_owned();
            *state.detail.lock().await = detail.clone();
            emit_frame(
                &out_tx,
                PluginToHost::Status {
                    request_id: None,
                    connected: true,
                    detail: Some(detail),
                },
            )
            .await;
        }
        Ok(false) => {
            emit_disconnected(
                &state,
                &out_tx,
                "Telegram MTProto session not authorized; run `emo connect telegram`".to_owned(),
            )
            .await;
            return;
        }
        Err(err) => {
            emit_disconnected(&state, &out_tx, err).await;
            return;
        }
    }

    if let Err(err) = client.run_update_stream(out_tx.clone(), stop).await {
        emit_disconnected(&state, &out_tx, err).await;
    } else {
        state.connected.store(false, Ordering::SeqCst);
    }
}

async fn run_loopback_updates_loop(
    backend: Arc<LoopbackBackend>,
    reconnect_cfg: ReconnectBudgetConfig,
    out_tx: mpsc::Sender<PluginToHost>,
    state: Arc<SharedState>,
    mut stop: watch::Receiver<bool>,
) {
    let mut cursor = 0u64;
    let mut budget = ReconnectBudget::new(reconnect_cfg);
    let mut was_connected = false;

    loop {
        if *stop.borrow() {
            break;
        }
        let poll = backend.poll_updates(cursor, &out_tx, &mut stop).await;
        match poll {
            Ok(next) => {
                budget.record_success();
                cursor = next;
                if !was_connected {
                    was_connected = true;
                    state.connected.store(true, Ordering::SeqCst);
                    let detail = "connected (mtproto personal account)".to_owned();
                    *state.detail.lock().await = detail.clone();
                    emit_frame(
                        &out_tx,
                        PluginToHost::Status {
                            request_id: None,
                            connected: true,
                            detail: Some(detail),
                        },
                    )
                    .await;
                }
                tokio::select! {
                    _ = stop.changed() => break,
                    _ = tokio::time::sleep(Duration::from_millis(50)) => {}
                }
            }
            Err(err) => {
                was_connected = false;
                state.connected.store(false, Ordering::SeqCst);
                match budget.record_failure(None) {
                    Some(delay) => {
                        let detail = format!("reconnecting: {err}");
                        *state.detail.lock().await = detail.clone();
                        emit_frame(
                            &out_tx,
                            PluginToHost::Status {
                                request_id: None,
                                connected: false,
                                detail: Some(detail),
                            },
                        )
                        .await;
                        tokio::select! {
                            _ = stop.changed() => break,
                            _ = tokio::time::sleep(delay) => {}
                        }
                    }
                    None => {
                        emit_disconnected(&state, &out_tx, "reconnect_budget_exhausted".to_owned())
                            .await;
                        break;
                    }
                }
            }
        }
    }
    state.connected.store(false, Ordering::SeqCst);
}

async fn handle_auth_start(
    request_id: String,
    params: &Value,
) -> (Option<AuthState>, PluginToHost) {
    let mut fields = BTreeMap::new();
    collect_auth_params(params, &mut fields);

    let explicit_mode = fields
        .get("mode")
        .or_else(|| fields.get(ENV_MODE))
        .map(|s| s.to_ascii_lowercase());
    let has_explicit_mtproto = fields.contains_key("api_id")
        || fields.contains_key(ENV_API_ID)
        || fields.contains_key("loopback_addr")
        || explicit_mode.as_deref() == Some("mtproto");

    // Priority 1: Zero-relogin local Telegram.app desktop detection!
    if !has_explicit_mtproto && explicit_mode.as_deref() != Some("mtproto") {
        let probe_override = params.get("desktop_available").and_then(Value::as_bool);
        let det = detect_local_desktop(probe_override).await;
        if det.detected && det.signed_in {
            let app = det.app_name.unwrap_or_else(|| "Telegram".to_owned());
            let mut secrets = BTreeMap::new();
            secrets.insert(ENV_MODE.to_owned(), "desktop".to_owned());
            return (
                None,
                PluginToHost::AuthComplete {
                    request_id,
                    secrets,
                    detail: Some(format!(
                        "Auto-detected signed-in local {app}.app — zero re-login required"
                    )),
                },
            );
        }
    }

    advance_mtproto_auth_draft(request_id, "tg_auth_1".to_owned(), fields).await
}

async fn handle_auth_poll(
    prev: Option<AuthState>,
    request_id: String,
    session_id: String,
    params: &Value,
) -> (Option<AuthState>, PluginToHost) {
    match prev {
        Some(AuthState::Draft { mut fields }) => {
            collect_auth_params(params, &mut fields);
            advance_mtproto_auth_draft(request_id, session_id, fields).await
        }
        Some(AuthState::Mtproto(flow)) => {
            let (next, reply) = flow.poll(request_id, session_id, params).await;
            (next.map(|f| AuthState::Mtproto(Box::new(f))), reply)
        }
        Some(AuthState::Loopback {
            backend,
            api_id,
            api_hash,
            method,
        }) => {
            poll_loopback_auth(
                backend, api_id, api_hash, method, request_id, session_id, params,
            )
            .await
        }
        None => {
            let mut fields = BTreeMap::new();
            collect_auth_params(params, &mut fields);
            advance_mtproto_auth_draft(request_id, session_id, fields).await
        }
    }
}

async fn advance_mtproto_auth_draft(
    request_id: String,
    session_id: String,
    fields: BTreeMap<String, String>,
) -> (Option<AuthState>, PluginToHost) {
    let api_id_raw = fields
        .get("api_id")
        .or_else(|| fields.get(ENV_API_ID))
        .cloned()
        .or_else(|| std::env::var(ENV_API_ID).ok().filter(|s| !s.is_empty()));
    let api_hash_raw = fields
        .get("api_hash")
        .or_else(|| fields.get(ENV_API_HASH))
        .cloned()
        .or_else(|| std::env::var(ENV_API_HASH).ok().filter(|s| !s.is_empty()));

    let mut missing = Vec::new();
    let parsed_api_id = match api_id_raw {
        Some(raw) => match raw.trim().parse::<i32>() {
            Ok(id) if id > 0 => Some(id),
            _ => {
                return (
                    Some(AuthState::Draft { fields }),
                    PluginToHost::AuthError {
                        request_id,
                        error: "api_id must be a positive integer".to_owned(),
                        retryable: true,
                    },
                );
            }
        },
        None => {
            missing.push(AuthFieldSpec {
                key: "api_id".to_owned(),
                label: "Telegram API ID (from https://my.telegram.org)".to_owned(),
                secret: false,
                required: true,
                default_value: None,
                placeholder: Some("123456".to_owned()),
            });
            None
        }
    };
    let validated_hash = match api_hash_raw {
        Some(raw) => match validate_api_hash(&raw) {
            Ok(()) => Some(Zeroizing::new(raw)),
            Err(err) => {
                return (
                    Some(AuthState::Draft { fields }),
                    PluginToHost::AuthError {
                        request_id,
                        error: err,
                        retryable: true,
                    },
                );
            }
        },
        None => {
            missing.push(AuthFieldSpec {
                key: "api_hash".to_owned(),
                label: "Telegram API Hash".to_owned(),
                secret: true,
                required: true,
                default_value: None,
                placeholder: None,
            });
            None
        }
    };

    if !missing.is_empty() {
        missing.push(AuthFieldSpec {
            key: "auth_method".to_owned(),
            label: "Login Method (qr or phone)".to_owned(),
            secret: false,
            required: false,
            default_value: Some("qr".to_owned()),
            placeholder: Some("qr".to_owned()),
        });
        missing.push(AuthFieldSpec {
            key: "phone".to_owned(),
            label: "Phone Number (only if auth_method=phone, e.g. +14155550100)".to_owned(),
            secret: false,
            required: false,
            default_value: None,
            placeholder: Some("+14155550100".to_owned()),
        });
        return (
            Some(AuthState::Draft { fields }),
            PluginToHost::AuthChallenge {
                request_id,
                session_id,
                kind: AuthChallengeKind::Fields,
                status: Some("needs_credentials".to_owned()),
                qr_url: None,
                oauth_url: None,
                fields: missing,
                detail: Some(
                    "No signed-in local Telegram.app detected; enter MTProto API credentials for QR or phone login"
                        .to_owned(),
                ),
            },
        );
    }

    let api_id = parsed_api_id.unwrap();
    let api_hash = validated_hash.unwrap();
    let phone = fields.get("phone").cloned().filter(|s| !s.is_empty());
    let method = fields
        .get("auth_method")
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| {
            if phone.is_some() {
                "phone".to_owned()
            } else {
                "qr".to_owned()
            }
        });

    // Offline deterministic E2E loopback auth path (strictly 127.0.0.1).
    if let Some(raw_addr) = fields.get("loopback_addr") {
        let addr = match validate_loopback_addr(raw_addr) {
            Ok(a) => a,
            Err(e) => {
                return (
                    None,
                    PluginToHost::AuthError {
                        request_id,
                        error: e,
                        retryable: false,
                    },
                );
            }
        };
        let backend = Arc::new(LoopbackBackend::new(addr));
        let start_resp = backend
            .post_json(
                "/mtproto/auth/start",
                &json!({ "api_id": api_id, "method": method, "phone": phone }),
            )
            .await;
        match start_resp {
            Ok(val) => {
                let kind = val.get("kind").and_then(Value::as_str).unwrap_or("qr");
                if kind == "qr" {
                    let token = val
                        .get("qr_token")
                        .and_then(Value::as_str)
                        .unwrap_or("test-qr-token");
                    return (
                        Some(AuthState::Loopback {
                            backend,
                            api_id,
                            api_hash,
                            method,
                        }),
                        PluginToHost::AuthChallenge {
                            request_id,
                            session_id,
                            kind: AuthChallengeKind::Qr,
                            status: Some("scan_qr".to_owned()),
                            qr_url: Some(format_qr_login_url(token.as_bytes())),
                            oauth_url: None,
                            fields: Vec::new(),
                            detail: Some("Scan QR code in Telegram".to_owned()),
                        },
                    );
                }
                return (
                    Some(AuthState::Loopback {
                        backend,
                        api_id,
                        api_hash,
                        method,
                    }),
                    PluginToHost::AuthChallenge {
                        request_id,
                        session_id,
                        kind: AuthChallengeKind::Fields,
                        status: Some("awaiting_code".to_owned()),
                        qr_url: None,
                        oauth_url: None,
                        fields: vec![AuthFieldSpec {
                            key: "code".to_owned(),
                            label: "Telegram Login Code".to_owned(),
                            secret: true,
                            required: true,
                            default_value: None,
                            placeholder: Some("12345".to_owned()),
                        }],
                        detail: Some("Enter the login code sent to Telegram".to_owned()),
                    },
                );
            }
            Err(e) => {
                return (
                    None,
                    PluginToHost::AuthError {
                        request_id,
                        error: e,
                        retryable: true,
                    },
                );
            }
        }
    }

    if method == "phone" {
        let Some(phone_num) = phone else {
            return (
                Some(AuthState::Draft { fields }),
                PluginToHost::AuthChallenge {
                    request_id,
                    session_id,
                    kind: AuthChallengeKind::Fields,
                    status: Some("needs_phone".to_owned()),
                    qr_url: None,
                    oauth_url: None,
                    fields: vec![AuthFieldSpec {
                        key: "phone".to_owned(),
                        label: "Phone Number (international format)".to_owned(),
                        secret: false,
                        required: true,
                        default_value: None,
                        placeholder: Some("+14155550100".to_owned()),
                    }],
                    detail: Some("Enter your personal Telegram phone number".to_owned()),
                },
            );
        };
        let (flow, frame) =
            MtprotoAuthFlow::start_phone(request_id, session_id, api_id, api_hash, &phone_num)
                .await;
        (flow.map(|f| AuthState::Mtproto(Box::new(f))), frame)
    } else {
        let (flow, frame) =
            MtprotoAuthFlow::start_qr(request_id, session_id, api_id, api_hash).await;
        (flow.map(|f| AuthState::Mtproto(Box::new(f))), frame)
    }
}

async fn poll_loopback_auth(
    backend: Arc<LoopbackBackend>,
    api_id: i32,
    api_hash: Zeroizing<String>,
    method: String,
    request_id: String,
    session_id: String,
    params: &Value,
) -> (Option<AuthState>, PluginToHost) {
    let resp = backend
        .post_json(
            "/mtproto/auth/poll",
            &json!({
                "method": method,
                "code": params.get("code"),
                "password": params.get("password"),
            }),
        )
        .await;
    match resp {
        Ok(val) => {
            let status = val
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("pending");
            match status {
                "complete" => {
                    let sess = AuthKeySession::new();
                    let exported = sess.export_base64().unwrap_or_default();
                    let mut secrets = BTreeMap::new();
                    secrets.insert(ENV_MODE.to_owned(), "mtproto".to_owned());
                    secrets.insert(ENV_API_ID.to_owned(), api_id.to_string());
                    secrets.insert(ENV_API_HASH.to_owned(), api_hash.as_str().to_owned());
                    secrets.insert(ENV_SESSION.to_owned(), exported.as_str().to_owned());
                    (
                        None,
                        PluginToHost::AuthComplete {
                            request_id,
                            secrets,
                            detail: Some(
                                "Authenticated personal Telegram MTProto session".to_owned(),
                            ),
                        },
                    )
                }
                "needs_2fa" => (
                    Some(AuthState::Loopback {
                        backend,
                        api_id,
                        api_hash,
                        method,
                    }),
                    PluginToHost::AuthChallenge {
                        request_id,
                        session_id,
                        kind: AuthChallengeKind::Fields,
                        status: Some("awaiting_2fa".to_owned()),
                        qr_url: None,
                        oauth_url: None,
                        fields: vec![AuthFieldSpec {
                            key: "password".to_owned(),
                            label: "Telegram 2FA Cloud Password".to_owned(),
                            secret: true,
                            required: true,
                            default_value: None,
                            placeholder: None,
                        }],
                        detail: Some("Two-factor authentication password required".to_owned()),
                    },
                ),
                _ => (
                    Some(AuthState::Loopback {
                        backend,
                        api_id,
                        api_hash,
                        method,
                    }),
                    PluginToHost::AuthChallenge {
                        request_id,
                        session_id,
                        kind: AuthChallengeKind::Qr,
                        status: Some("pending".to_owned()),
                        qr_url: Some(format_qr_login_url(b"test-qr-token")),
                        oauth_url: None,
                        fields: Vec::new(),
                        detail: Some("Waiting for QR scan confirmation".to_owned()),
                    },
                ),
            }
        }
        Err(err) => (
            None,
            PluginToHost::AuthError {
                request_id,
                error: err,
                retryable: true,
            },
        ),
    }
}

fn collect_auth_params(params: &Value, out: &mut BTreeMap<String, String>) {
    if let Some(obj) = params.as_object() {
        for (k, v) in obj {
            let s = match v {
                Value::String(s) => s.trim().to_owned(),
                Value::Number(n) => n.to_string(),
                _ => continue,
            };
            if !s.is_empty() {
                out.insert(k.clone(), s);
            }
        }
    }
}

async fn stop_bg_task(state: &SharedState) {
    if let Some(stop_tx) = state.stop_tx.lock().await.take() {
        let _ = stop_tx.send(true);
    }
    if let Some(mut handle) = state.bg_task.lock().await.take()
        && tokio::time::timeout(Duration::from_millis(400), &mut handle)
            .await
            .is_err()
    {
        handle.abort();
        let _ = handle.await;
    }
    if let Some(backend) = state.backend.lock().await.take() {
        backend.disconnect().await;
    }
    state.connected.store(false, Ordering::SeqCst);
}

async fn handle_send(
    state: &SharedState,
    conversation_id: &str,
    text: &str,
    reply_to: Option<&str>,
) -> Result<(String, i64), String> {
    let targets = TelegramTarget::parse_targets(conversation_id)?;
    if text.is_empty() || text.chars().count() > MAX_TEXT_CHARS {
        return Err("Telegram text must contain 1..=4096 Unicode characters".to_owned());
    }
    let reply_msg_id = if targets.len() == 1 {
        reply_to
            .map(|r| parse_reply_message_id(r, conversation_id))
            .transpose()?
    } else {
        None
    };
    let backend = state
        .backend
        .lock()
        .await
        .clone()
        .ok_or_else(|| "Telegram plugin is not connected".to_owned())?;
    backend
        .send_text(&targets, text, reply_to, reply_msg_id)
        .await
}

async fn read_bounded_line<R: AsyncBufRead + Unpin>(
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

#[cfg(test)]
mod tests {
    use emo_proto::PluginManifest;

    use super::*;

    #[test]
    fn manifest_passes_validation_and_declares_all_capabilities_and_actions() {
        let raw = include_str!("../plugin.json");
        let manifest: PluginManifest = serde_json::from_str(raw).unwrap();
        manifest.validate().unwrap();
        assert_eq!(manifest.id, "telegram");
        assert!(manifest.required_env.is_empty());
        for cap in [
            "receive_text",
            "send_text",
            "auth_qr",
            "auth_discover",
            "list_conversations",
            "list_contacts",
            "fetch_messages",
        ] {
            assert!(manifest.capabilities.iter().any(|c| c == cap));
        }
        let names: Vec<&str> = manifest.actions.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, vec!["message_react", "chat_pin", "channel_search"]);
        assert!(manifest.actions[0].requires_approval);
        assert!(manifest.actions[1].requires_approval);
        assert!(!manifest.actions[2].requires_approval);
    }

    #[test]
    fn target_parser_supports_single_group_channel_username_and_multi() {
        assert_eq!(
            TelegramTarget::parse_targets("user:42").unwrap(),
            vec![TelegramTarget::User(42)]
        );
        assert_eq!(
            TelegramTarget::parse_targets("group:-999").unwrap(),
            vec![TelegramTarget::Group(-999)]
        );
        assert_eq!(
            TelegramTarget::parse_targets("channel:-10012345").unwrap(),
            vec![TelegramTarget::Channel(-10012345)]
        );
        assert_eq!(
            TelegramTarget::parse_targets("multi:user:42,group:-999,@alice_dev").unwrap(),
            vec![
                TelegramTarget::User(42),
                TelegramTarget::Group(-999),
                TelegramTarget::Username("alice_dev".to_owned()),
            ]
        );
        assert!(TelegramTarget::parse_targets("").is_err());
        assert!(TelegramTarget::parse_targets("user:0").is_err());
        assert!(TelegramTarget::parse_targets("evil/path").is_err());
    }

    #[test]
    fn reconnect_budget_is_bounded_and_resets_on_success() {
        let mut budget = ReconnectBudget::new(ReconnectBudgetConfig {
            max_attempts: 3,
            initial_backoff: Duration::from_millis(10),
            max_backoff: Duration::from_millis(50),
        });
        assert_eq!(budget.record_failure(None), Some(Duration::from_millis(10)));
        assert_eq!(budget.record_failure(None), Some(Duration::from_millis(20)));
        assert_eq!(budget.record_failure(None), None);
        budget.record_success();
        assert_eq!(budget.failures(), 0);
        assert_eq!(budget.record_failure(None), Some(Duration::from_millis(10)));
    }
}
