use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use emo_proto::{
    AuthChallengeKind, AuthFieldSpec, Envelope, HostToPlugin, MAX_FRAME_BYTES, MessageKind,
    PROTOCOL_VERSION, PluginActionSpec, PluginToHost,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{Mutex, mpsc, watch};

use crate::config::{
    ENV_APP_TOKEN, ENV_BOT_TOKEN, ENV_MODE, ENV_USER_TOKEN, SlackConfig, SlackMode,
};
use crate::desktop::{
    DesktopAdapter, desktop_capture_unavailable_reason, detect_local_desktop, locate_slack_target,
};
use crate::gateway::{AppsNetConnector, HELLO_TIMEOUT, ReconnectBudget, SessionEvent};
use crate::transport::{HttpTransport, parse_destinations, valid_ts};

pub const PLUGIN_ID: &str = "slack";
pub const CHANNEL_ID: &str = "slack";
pub const DISPLAY_NAME: &str = "Slack";
pub const MAX_MESSAGE_BYTES: usize = 64 * 1024;
const SEEN_CAPACITY: usize = 2_048;
const REPLY_CAPACITY: usize = 2_048;

pub fn capabilities() -> Vec<String> {
    vec![
        "receive_text".to_owned(),
        "send_text".to_owned(),
        "auth_oauth".to_owned(),
        "auth_discover".to_owned(),
        "list_conversations".to_owned(),
        "list_contacts".to_owned(),
        "fetch_messages".to_owned(),
    ]
}

pub fn action_specs() -> Vec<PluginActionSpec> {
    vec![
        PluginActionSpec {
            name: "reaction_add".to_owned(),
            description: "Add an emoji reaction to a Slack message".to_owned(),
            input_schema: json!({
                "type": "object",
                "required": ["channel", "timestamp", "name"],
                "properties": {
                    "channel": { "type": "string" },
                    "timestamp": { "type": "string" },
                    "name": { "type": "string" }
                }
            }),
            requires_approval: true,
        },
        PluginActionSpec {
            name: "thread_reply".to_owned(),
            description: "Reply directly to a Slack thread".to_owned(),
            input_schema: json!({
                "type": "object",
                "required": ["conversation_id", "thread_ts", "text"],
                "properties": {
                    "conversation_id": { "type": "string" },
                    "thread_ts": { "type": "string" },
                    "text": { "type": "string" }
                }
            }),
            requires_approval: true,
        },
        PluginActionSpec {
            name: "channel_members".to_owned(),
            description: "List member user IDs of a Slack channel".to_owned(),
            input_schema: json!({
                "type": "object",
                "required": ["channel"],
                "properties": {
                    "channel": { "type": "string" },
                    "limit": { "type": "integer" }
                }
            }),
            requires_approval: false,
        },
        PluginActionSpec {
            name: "locate_target".to_owned(),
            description: "Bring Slack desktop forward and return screen coordinates for a target conversation, contact, or group row".to_owned(),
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

fn valid_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

pub fn hash_sender(user_id: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(user_id.as_bytes());
    format!("sha256:{}", hex::encode(hasher.finalize()))
}

pub fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn ts_to_unix_ms(ts: &str) -> i64 {
    ts.split_once('.')
        .and_then(|(s, _)| s.parse::<i64>().ok())
        .and_then(|s| s.checked_mul(1_000))
        .unwrap_or_else(now_unix_ms)
}

fn decode_entities(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

fn extract_mentions(text: &str) -> Vec<String> {
    let mut mentions = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("<@") {
        rest = &rest[start + 2..];
        let Some(end) = rest.find('>') else {
            break;
        };
        let raw = &rest[..end];
        let user_id = raw.split('|').next().unwrap_or(raw);
        if valid_id(user_id) {
            mentions.push(user_id.to_owned());
        }
        rest = &rest[end + 1..];
    }
    mentions
}

/// Normalize text-bearing Slack `events_api` message or `app_mention` frames.
/// Returns `(envelope, text, thread_ts_or_ts)` so replies map cleanly back to the
/// originating Slack thread.
pub fn parse_event(frame: &Value) -> Option<(Envelope, String, String)> {
    if frame.get("type").and_then(Value::as_str) != Some("events_api") {
        return None;
    }
    let envelope_id = frame.get("envelope_id").and_then(Value::as_str)?;
    let event_id = frame
        .get("payload")
        .and_then(|p| p.get("event_id"))
        .and_then(Value::as_str)?;
    if !valid_id(envelope_id) || !valid_id(event_id) {
        return None;
    }
    let event = frame.get("payload").and_then(|p| p.get("event"))?;
    if event
        .get("type")
        .and_then(Value::as_str)
        .is_none_or(|kind| !matches!(kind, "message" | "app_mention"))
    {
        return None;
    }
    if event.get("subtype").is_some()
        || event.get("bot_id").is_some()
        || event.get("hidden").and_then(Value::as_bool) == Some(true)
        || event.get("bot_profile").is_some()
    {
        return None;
    }
    let raw_text = event.get("text").and_then(Value::as_str)?;
    if raw_text.is_empty() || raw_text.len() > MAX_MESSAGE_BYTES {
        return None;
    }
    let user = event.get("user").and_then(Value::as_str)?;
    let slack_channel = event.get("channel").and_then(Value::as_str)?;
    let ts = event.get("ts").and_then(Value::as_str)?;
    if !valid_id(user) || !valid_id(slack_channel) || !valid_ts(ts) {
        return None;
    }
    let thread_ts = match event.get("thread_ts") {
        Some(v) => {
            let s = v.as_str()?;
            if !valid_ts(s) {
                return None;
            }
            Some(s.to_owned())
        }
        None => None,
    };

    let conversation_id = if slack_channel.starts_with('D') {
        format!("dm:{slack_channel}")
    } else {
        format!("channel:{slack_channel}")
    };
    let mentions = extract_mentions(raw_text);
    let text = decode_entities(raw_text);
    let reply_target_ts = thread_ts.clone().unwrap_or_else(|| ts.to_owned());

    let envelope = Envelope {
        source: CHANNEL_ID.to_owned(),
        conversation_id,
        message_id: event_id.to_owned(),
        timestamp_ms: ts_to_unix_ms(ts),
        sender_hash: hash_sender(user),
        kind: MessageKind::Text,
        size: text.len(),
        reply_to: thread_ts,
        mentions,
    };
    envelope.validate().ok()?;
    Some((envelope, text, reply_target_ts))
}

struct BoundedIds {
    ids: HashSet<String>,
    order: VecDeque<String>,
}

impl BoundedIds {
    fn new() -> Self {
        Self {
            ids: HashSet::new(),
            order: VecDeque::new(),
        }
    }

    fn insert(&mut self, id: &str) -> bool {
        if !self.ids.insert(id.to_owned()) {
            return true;
        }
        self.order.push_back(id.to_owned());
        if self.order.len() > SEEN_CAPACITY
            && let Some(old) = self.order.pop_front()
        {
            self.ids.remove(&old);
        }
        false
    }
}

struct ReplyTargets {
    targets: HashMap<String, (String, String)>,
    order: VecDeque<String>,
}

impl ReplyTargets {
    fn new() -> Self {
        Self {
            targets: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    fn insert(&mut self, event_id: &str, conversation: &str, ts: &str) {
        if self
            .targets
            .insert(
                event_id.to_owned(),
                (conversation.to_owned(), ts.to_owned()),
            )
            .is_none()
        {
            self.order.push_back(event_id.to_owned());
        }
        if self.order.len() > REPLY_CAPACITY
            && let Some(old) = self.order.pop_front()
        {
            self.targets.remove(&old);
        }
    }

    fn get(&self, event_id: &str, conversation: &str) -> Option<&str> {
        let (recorded_conv, ts) = self.targets.get(event_id)?;
        (recorded_conv == conversation).then_some(ts.as_str())
    }
}

#[derive(Clone)]
enum ActiveBackend {
    Api(Arc<HttpTransport>),
    Desktop(Arc<DesktopAdapter>),
}

struct SharedState {
    connected: AtomicBool,
    detail: Mutex<String>,
    backend: Mutex<Option<ActiveBackend>>,
    replies: Mutex<ReplyTargets>,
    stop_tx: Mutex<Option<watch::Sender<bool>>>,
    gateway_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl SharedState {
    fn new() -> Self {
        Self {
            connected: AtomicBool::new(false),
            detail: Mutex::new("disconnected".to_owned()),
            backend: Mutex::new(None),
            replies: Mutex::new(ReplyTargets::new()),
            stop_tx: Mutex::new(None),
            gateway_task: Mutex::new(None),
        }
    }
}

async fn emit_frame(tx: &mpsc::Sender<PluginToHost>, frame: PluginToHost) {
    let _ = tx.send(frame).await;
}

async fn run_gateway_loop(
    connector: AppsNetConnector,
    config: SlackConfig,
    out_tx: mpsc::Sender<PluginToHost>,
    state: Arc<SharedState>,
    mut stop: watch::Receiver<bool>,
) {
    let mut seen = BoundedIds::new();
    let mut budget = ReconnectBudget::new(config.reconnect());

    loop {
        if *stop.borrow() {
            break;
        }

        let connect_fut = connector.connect();
        tokio::pin!(connect_fut);
        let session_result = tokio::select! {
            _ = stop.changed() => break,
            res = &mut connect_fut => res,
        };

        let mut session = match session_result {
            Ok(s) => s,
            Err(err) => {
                if !handle_disconnect(&mut budget, &state, &out_tx, &err, &mut stop).await {
                    break;
                }
                continue;
            }
        };

        // Expect Socket Mode `hello` within HELLO_TIMEOUT.
        let hello_res = {
            let hello_fut = tokio::time::timeout(HELLO_TIMEOUT, session.next());
            tokio::pin!(hello_fut);
            tokio::select! {
                _ = stop.changed() => None,
                res = &mut hello_fut => Some(res),
            }
        };
        let Some(hello_res) = hello_res else {
            session.close().await;
            break;
        };

        match hello_res {
            Ok(Ok(SessionEvent::Hello)) => {
                budget.record_success();
                state.connected.store(true, Ordering::SeqCst);
                *state.detail.lock().await = "connected".to_owned();
                emit_frame(
                    &out_tx,
                    PluginToHost::Status {
                        request_id: None,
                        connected: true,
                        detail: Some("connected".to_owned()),
                    },
                )
                .await;
            }
            Ok(Ok(_)) => {
                session.close().await;
                if !handle_disconnect(
                    &mut budget,
                    &state,
                    &out_tx,
                    "Slack Socket Mode closed before hello",
                    &mut stop,
                )
                .await
                {
                    break;
                }
                continue;
            }
            Ok(Err(err)) => {
                session.close().await;
                if !handle_disconnect(&mut budget, &state, &out_tx, &err, &mut stop).await {
                    break;
                }
                continue;
            }
            Err(_) => {
                session.close().await;
                if !handle_disconnect(
                    &mut budget,
                    &state,
                    &out_tx,
                    "Slack Socket Mode hello timed out",
                    &mut stop,
                )
                .await
                {
                    break;
                }
                continue;
            }
        }

        // Active Socket Mode event loop.
        let disconnect_reason = loop {
            let event_res = {
                let next_fut = session.next();
                tokio::pin!(next_fut);
                tokio::select! {
                    _ = stop.changed() => None,
                    res = &mut next_fut => Some(res),
                }
            };
            let Some(event_res) = event_res else {
                session.close().await;
                state.connected.store(false, Ordering::SeqCst);
                return;
            };

            match event_res {
                Ok(SessionEvent::Hello) => {}
                Ok(SessionEvent::Disconnected) => {
                    break "Slack Socket Mode requested disconnect".to_owned();
                }
                Ok(SessionEvent::Frame(frame)) => {
                    if let Some(envelope_id) = frame.0.get("envelope_id").and_then(Value::as_str) {
                        let ack_res = {
                            let ack_fut = session.acknowledge(envelope_id);
                            tokio::pin!(ack_fut);
                            tokio::select! {
                                _ = stop.changed() => None,
                                res = &mut ack_fut => Some(res),
                            }
                        };
                        let Some(ack_res) = ack_res else {
                            session.close().await;
                            state.connected.store(false, Ordering::SeqCst);
                            return;
                        };
                        if let Err(err) = ack_res {
                            break err;
                        }
                    }

                    if let Some((envelope, text, reply_ts)) = parse_event(&frame.0) {
                        if seen.insert(&envelope.message_id) {
                            continue;
                        }
                        state.replies.lock().await.insert(
                            &envelope.message_id,
                            &envelope.conversation_id,
                            &reply_ts,
                        );
                        let send_fut = out_tx.send(PluginToHost::Inbound { envelope, text });
                        tokio::select! {
                            _ = stop.changed() => {
                                session.close().await;
                                state.connected.store(false, Ordering::SeqCst);
                                return;
                            }
                            res = send_fut => {
                                if res.is_err() {
                                    session.close().await;
                                    state.connected.store(false, Ordering::SeqCst);
                                    return;
                                }
                            }
                        }
                    }
                }
                Err(err) => break err,
            }
        };

        session.close().await;
        if !handle_disconnect(&mut budget, &state, &out_tx, &disconnect_reason, &mut stop).await {
            break;
        }
    }

    state.connected.store(false, Ordering::SeqCst);
}

async fn handle_disconnect(
    budget: &mut ReconnectBudget,
    state: &SharedState,
    out_tx: &mpsc::Sender<PluginToHost>,
    reason: &str,
    stop: &mut watch::Receiver<bool>,
) -> bool {
    state.connected.store(false, Ordering::SeqCst);
    match budget.record_failure() {
        Some(delay) => {
            let detail = format!("reconnecting: {reason}");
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
            tokio::select! {
                _ = stop.changed() => false,
                _ = tokio::time::sleep(delay) => true,
            }
        }
        None => {
            let detail = "reconnect_budget_exhausted".to_owned();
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
            false
        }
    }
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
    let mut auth_draft: BTreeMap<String, String> = BTreeMap::new();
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
                stop_gateway_task(&state).await;
                *state.backend.lock().await = None;

                let mode_raw = config
                    .get("mode")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .or_else(|| std::env::var(ENV_MODE).ok())
                    .unwrap_or_default();
                let mode = match SlackMode::parse(&mode_raw) {
                    Ok(m) => m,
                    Err(err) => {
                        state.connected.store(false, Ordering::SeqCst);
                        *state.detail.lock().await = err.clone();
                        emit_frame(
                            &out_tx,
                            PluginToHost::Status {
                                request_id: None,
                                connected: false,
                                detail: Some(err),
                            },
                        )
                        .await;
                        continue;
                    }
                };

                let has_explicit_tokens = config.get("user_token").is_some()
                    || config.get("app_token").is_some()
                    || std::env::var(ENV_USER_TOKEN)
                        .ok()
                        .is_some_and(|v| !v.trim().is_empty())
                    || (std::env::var(ENV_APP_TOKEN)
                        .ok()
                        .is_some_and(|v| !v.trim().is_empty())
                        && std::env::var(ENV_BOT_TOKEN)
                            .ok()
                            .is_some_and(|v| !v.trim().is_empty()));

                let prefer_desktop = match mode {
                    SlackMode::Desktop => true,
                    SlackMode::UserApi => false,
                    SlackMode::Auto => !has_explicit_tokens,
                };

                if prefer_desktop {
                    let probe_override = config.get("desktop_available").and_then(Value::as_bool);
                    let offline_mock = probe_override.is_some();
                    let det = detect_local_desktop(probe_override).await;
                    if det.detected && det.signed_in {
                        *state.backend.lock().await = Some(ActiveBackend::Desktop(Arc::new(
                            DesktopAdapter::new_with_mode(offline_mock),
                        )));
                        if let Some(warn) = desktop_capture_unavailable_reason(offline_mock) {
                            state.connected.store(false, Ordering::SeqCst);
                            *state.detail.lock().await = warn.clone();
                            emit_frame(
                                &out_tx,
                                PluginToHost::Status {
                                    request_id: None,
                                    connected: false,
                                    detail: Some(warn),
                                },
                            )
                            .await;
                        } else {
                            state.connected.store(true, Ordering::SeqCst);
                            let detail = "connected (desktop: Slack)".to_owned();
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
                        continue;
                    }
                    if mode == SlackMode::Desktop {
                        state.connected.store(false, Ordering::SeqCst);
                        *state.detail.lock().await = det.detail.clone();
                        emit_frame(
                            &out_tx,
                            PluginToHost::Status {
                                request_id: None,
                                connected: false,
                                detail: Some(det.detail),
                            },
                        )
                        .await;
                        continue;
                    }
                }

                match SlackConfig::from_env_and_connect_config(&config)
                    .and_then(|cfg| HttpTransport::new(cfg.clone()).map(|t| (cfg, Arc::new(t))))
                {
                    Ok((cfg, transport)) => {
                        *state.backend.lock().await = Some(ActiveBackend::Api(transport));
                        if cfg.has_socket_mode() {
                            match AppsNetConnector::new(cfg.clone()) {
                                Ok(connector) => {
                                    let (stop_tx, stop_rx) = watch::channel(false);
                                    *state.stop_tx.lock().await = Some(stop_tx);
                                    let task = tokio::spawn(run_gateway_loop(
                                        connector,
                                        cfg,
                                        out_tx.clone(),
                                        Arc::clone(&state),
                                        stop_rx,
                                    ));
                                    *state.gateway_task.lock().await = Some(task);
                                }
                                Err(err) => {
                                    state.connected.store(false, Ordering::SeqCst);
                                    *state.detail.lock().await = err.clone();
                                    emit_frame(
                                        &out_tx,
                                        PluginToHost::Status {
                                            request_id: None,
                                            connected: false,
                                            detail: Some(err),
                                        },
                                    )
                                    .await;
                                }
                            }
                        } else {
                            // Pure personal `xoxp-` user token mode
                            state.connected.store(true, Ordering::SeqCst);
                            let detail = "connected (user_token)".to_owned();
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
                    }
                    Err(err) => {
                        state.connected.store(false, Ordering::SeqCst);
                        *state.detail.lock().await = err.clone();
                        emit_frame(
                            &out_tx,
                            PluginToHost::Status {
                                request_id: None,
                                connected: false,
                                detail: Some(err),
                            },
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
                stop_gateway_task(&state).await;
                emit_frame(&out_tx, PluginToHost::Shutdown { ok: true }).await;
                break;
            }
            HostToPlugin::AuthStart { request_id, params } => {
                auth_draft.clear();
                let reply = handle_slack_auth(request_id, &params, &mut auth_draft, true).await;
                emit_frame(&out_tx, reply).await;
            }
            HostToPlugin::AuthPoll {
                request_id,
                session_id: _,
                params,
            } => {
                let reply = handle_slack_auth(request_id, &params, &mut auth_draft, false).await;
                emit_frame(&out_tx, reply).await;
            }
            HostToPlugin::ListConversations { request_id, limit } => {
                let state = Arc::clone(&state);
                let out_tx = out_tx.clone();
                tokio::spawn(async move {
                    let backend = state.backend.lock().await.clone();
                    let frame = match backend {
                        Some(ActiveBackend::Api(api)) => {
                            match api.list_conversations(limit).await {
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
                            }
                        }
                        Some(ActiveBackend::Desktop(desk)) => {
                            let (conversations, warning) =
                                desk.list_conversations_checked(limit).await;
                            if let Some(warn) = warning {
                                state.connected.store(false, Ordering::SeqCst);
                                *state.detail.lock().await = warn.clone();
                                emit_frame(
                                    &out_tx,
                                    PluginToHost::Status {
                                        request_id: None,
                                        connected: false,
                                        detail: Some(warn),
                                    },
                                )
                                .await;
                            } else if !conversations.is_empty() {
                                state.connected.store(true, Ordering::SeqCst);
                                let detail = "connected (desktop: Slack)".to_owned();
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
                            PluginToHost::Conversations {
                                request_id,
                                conversations,
                                error: None,
                            }
                        }
                        None => PluginToHost::Conversations {
                            request_id,
                            conversations: Vec::new(),
                            error: Some("Slack plugin is not connected".to_owned()),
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
                        Some(ActiveBackend::Api(api)) => {
                            match api.list_contacts(query.as_deref(), limit).await {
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
                            }
                        }
                        Some(ActiveBackend::Desktop(desk)) => PluginToHost::Contacts {
                            request_id,
                            contacts: desk.list_contacts(query.as_deref(), limit).await,
                            error: None,
                        },
                        None => PluginToHost::Contacts {
                            request_id,
                            contacts: Vec::new(),
                            error: Some("Slack plugin is not connected".to_owned()),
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
                        Some(ActiveBackend::Api(api)) => {
                            match api.fetch_messages(&conversation_id, limit).await {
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
                            }
                        }
                        Some(ActiveBackend::Desktop(desk)) => PluginToHost::Messages {
                            request_id,
                            conversation_id: conversation_id.clone(),
                            messages: desk.fetch_messages(&conversation_id, limit).await,
                            error: None,
                        },
                        None => PluginToHost::Messages {
                            request_id,
                            conversation_id,
                            messages: Vec::new(),
                            error: Some("Slack plugin is not connected".to_owned()),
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
                    let normalized = action.trim().replace('.', "_");
                    let backend = state.backend.lock().await.clone();
                    let frame = match backend {
                        Some(ActiveBackend::Api(api)) => {
                            let res = if normalized == "locate_target" {
                                locate_slack_target(&params, Vec::new(), false).await
                            } else {
                                api.invoke_action(&normalized, &params).await
                            };
                            match res {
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
                            }
                        }
                        Some(ActiveBackend::Desktop(desk)) => {
                            match desk.invoke_action(&normalized, &params).await {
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
                            }
                        }
                        None => PluginToHost::ActionResult {
                            request_id,
                            ok: false,
                            data: None,
                            error: Some("Slack plugin is not connected".to_owned()),
                        },
                    };
                    emit_frame(&out_tx, frame).await;
                });
            }
        }
    }

    stop_gateway_task(&state).await;
    drop(out_tx);
    let _ = writer_task.await;
    Ok(())
}

async fn stop_gateway_task(state: &SharedState) {
    if let Some(stop_tx) = state.stop_tx.lock().await.take() {
        let _ = stop_tx.send(true);
    }
    if let Some(mut handle) = state.gateway_task.lock().await.take()
        && tokio::time::timeout(Duration::from_millis(400), &mut handle)
            .await
            .is_err()
    {
        handle.abort();
        let _ = handle.await;
    }
    state.connected.store(false, Ordering::SeqCst);
}

async fn handle_slack_auth(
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

    let explicit_api = draft
        .get("mode")
        .or_else(|| draft.get(ENV_MODE))
        .is_some_and(|m| m.eq_ignore_ascii_case("user_api") || m.eq_ignore_ascii_case("socket"))
        || draft.contains_key("user_token")
        || draft.contains_key(ENV_USER_TOKEN)
        || draft.contains_key("app_token")
        || draft.contains_key(ENV_APP_TOKEN);

    if allow_local_autodetect && !explicit_api {
        let probe_override = params.get("desktop_available").and_then(Value::as_bool);
        let det = detect_local_desktop(probe_override).await;
        if det.detected && det.signed_in {
            let mut secrets = BTreeMap::new();
            secrets.insert(ENV_MODE.to_owned(), "desktop".to_owned());
            return PluginToHost::AuthComplete {
                request_id,
                secrets,
                detail: Some(
                    "Auto-detected signed-in local Slack.app — zero re-login required".to_owned(),
                ),
            };
        }
    }

    let user_token = draft
        .get("user_token")
        .or_else(|| draft.get(ENV_USER_TOKEN))
        .cloned();
    let app_token = draft
        .get("app_token")
        .or_else(|| draft.get(ENV_APP_TOKEN))
        .cloned();
    let bot_token = draft
        .get("bot_token")
        .or_else(|| draft.get(ENV_BOT_TOKEN))
        .cloned();

    if user_token.is_none() && (app_token.is_none() || bot_token.is_none()) {
        return PluginToHost::AuthChallenge {
            request_id,
            session_id: "slack_oauth_1".into(),
            kind: AuthChallengeKind::Fields,
            status: Some("needs_credentials".into()),
            qr_url: None,
            oauth_url: None,
            fields: vec![
                AuthFieldSpec {
                    key: "user_token".into(),
                    label: "Slack Personal User OAuth Token (xoxp-...)".into(),
                    secret: true,
                    required: false,
                    default_value: None,
                    placeholder: Some("xoxp-...".into()),
                },
                AuthFieldSpec {
                    key: "app_token".into(),
                    label: "Slack App-Level Socket Mode Token (xapp-..., optional)".into(),
                    secret: true,
                    required: false,
                    default_value: None,
                    placeholder: Some("xapp-...".into()),
                },
                AuthFieldSpec {
                    key: "bot_token".into(),
                    label: "Slack Bot Token (xoxb-..., optional)".into(),
                    secret: true,
                    required: false,
                    default_value: None,
                    placeholder: Some("xoxb-...".into()),
                },
            ],
            detail: Some(
                "No signed-in local Slack.app detected; provide a personal xoxp- User Token (or xapp-/xoxb- tokens)"
                    .into(),
            ),
        };
    }

    let mut secrets = BTreeMap::new();
    secrets.insert(ENV_MODE.to_owned(), "user_api".to_owned());
    if let Some(ut) = user_token {
        secrets.insert(ENV_USER_TOKEN.to_owned(), ut);
    }
    if let Some(at) = app_token {
        secrets.insert(ENV_APP_TOKEN.to_owned(), at);
    }
    if let Some(bt) = bot_token {
        secrets.insert(ENV_BOT_TOKEN.to_owned(), bt);
    }
    draft.clear();
    PluginToHost::AuthComplete {
        request_id,
        secrets,
        detail: Some("Configured Slack personal User Token / Socket Mode credentials".into()),
    }
}

fn parse_desktop_targets(raw: &str) -> Result<Vec<String>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Slack desktop destination must not be empty".to_owned());
    }
    let items: Vec<String> = if trimmed.starts_with('[') {
        serde_json::from_str::<Vec<String>>(trimmed)
            .map_err(|_| "invalid JSON array in Slack destination".to_owned())?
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
        return Err("Slack desktop destination must not be empty".to_owned());
    }
    Ok(items)
}

async fn handle_send(
    state: &SharedState,
    conversation_id: &str,
    text: &str,
    reply_to: Option<&str>,
) -> Result<(String, i64), String> {
    let backend = state
        .backend
        .lock()
        .await
        .clone()
        .ok_or_else(|| "Slack plugin is not connected".to_owned())?;
    match backend {
        ActiveBackend::Api(api) => {
            let destinations = parse_destinations(conversation_id)?;
            let thread_ts = if destinations.len() == 1 {
                match reply_to {
                    Some(reference) => {
                        let resolved = state
                            .replies
                            .lock()
                            .await
                            .get(reference, conversation_id)
                            .map(str::to_owned)
                            .unwrap_or_else(|| reference.to_owned());
                        if !valid_ts(&resolved) {
                            return Err(
                                "Slack reply_to must be a known event ID or timestamp".to_owned()
                            );
                        }
                        Some(resolved)
                    }
                    None => None,
                }
            } else {
                None
            };
            let ts = api
                .send_text_multi(&destinations, text, thread_ts.as_deref())
                .await?;
            Ok((ts, now_unix_ms()))
        }
        ActiveBackend::Desktop(desk) => {
            let ids = parse_desktop_targets(conversation_id)?;
            desk.send_text(&ids, text, reply_to).await
        }
    }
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
    use serde_json::json;

    use super::*;

    #[test]
    fn parses_channel_and_dm_events_and_rejects_bots() {
        let frame = json!({
            "type": "events_api",
            "envelope_id": "env-001",
            "payload": {
                "event_id": "Ev123",
                "event": {
                    "type": "message",
                    "channel": "C123",
                    "user": "U999",
                    "text": "hi <@U111> a &amp; b",
                    "ts": "1700000000.123456"
                }
            }
        });
        let (env, text, reply_ts) = parse_event(&frame).unwrap();
        assert_eq!(env.source, "slack");
        assert_eq!(env.conversation_id, "channel:C123");
        assert_eq!(env.message_id, "Ev123");
        assert!(env.sender_hash.starts_with("sha256:"));
        assert!(!env.sender_hash.contains("U999"));
        assert_eq!(env.mentions, vec!["U111"]);
        assert_eq!(text, "hi <@U111> a & b");
        assert_eq!(reply_ts, "1700000000.123456");

        let mut dm = frame.clone();
        dm["payload"]["event"]["channel"] = json!("D555");
        dm["payload"]["event"]["thread_ts"] = json!("1700000000.000001");
        let (dm_env, _, dm_reply_ts) = parse_event(&dm).unwrap();
        assert_eq!(dm_env.conversation_id, "dm:D555");
        assert_eq!(dm_reply_ts, "1700000000.000001");

        let mut bot = frame;
        bot["payload"]["event"]["bot_id"] = json!("B123");
        assert!(parse_event(&bot).is_none());
    }
}
