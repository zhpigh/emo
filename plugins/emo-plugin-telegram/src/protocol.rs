use std::collections::{HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use emo_proto::{
    Envelope, HostToPlugin, MAX_FRAME_BYTES, MessageKind, PROTOCOL_VERSION, PluginToHost,
};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{Mutex, mpsc, watch};

use crate::config::{ReconnectBudgetConfig, TelegramConfig};
use crate::transport::{HttpTransport, MAX_TEXT_CHARS, TransportError};

pub const PLUGIN_ID: &str = "telegram";
pub const CHANNEL_ID: &str = "telegram";
pub const DISPLAY_NAME: &str = "Telegram";
pub const MAX_MESSAGE_BYTES: usize = 64 * 1024;
pub const SEEN_CAPACITY: usize = 2_048;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChatTarget {
    pub chat_id: i64,
    pub message_thread_id: Option<i64>,
}

pub fn conversation_id(chat_id: i64, message_thread_id: Option<i64>) -> String {
    match message_thread_id {
        Some(topic) => format!("chat:{chat_id}:topic:{topic}"),
        None => format!("chat:{chat_id}"),
    }
}

pub fn message_reference(chat_id: i64, message_thread_id: Option<i64>, message_id: i64) -> String {
    format!(
        "{}:{message_id}",
        conversation_id(chat_id, message_thread_id)
    )
}

pub fn parse_chat_target(conversation: &str) -> Result<ChatTarget, String> {
    let invalid = || "invalid Telegram conversation_id".to_owned();
    let rest = conversation.strip_prefix("chat:").ok_or_else(invalid)?;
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
    Ok(ChatTarget {
        chat_id,
        message_thread_id,
    })
}

pub fn parse_message_ref(reference: &str, conversation: &str) -> Result<i64, String> {
    let invalid = || "invalid Telegram reply reference".to_owned();
    parse_chat_target(conversation).map_err(|_| invalid())?;
    let (prefix, raw) = reference.rsplit_once(':').ok_or_else(invalid)?;
    if prefix != conversation {
        return Err(invalid());
    }
    let message_id = raw.parse::<i64>().map_err(|_| invalid())?;
    if message_id <= 0 {
        return Err(invalid());
    }
    Ok(message_id)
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

/// Normalize text messages from a Bot API `message` update.
pub fn parse_update(update: &Value) -> Option<(Envelope, String)> {
    let message = update.get("message")?;
    let chat_type = message.pointer("/chat/type").and_then(Value::as_str)?;
    if !matches!(chat_type, "private" | "group" | "supergroup") {
        return None;
    }
    let chat_id = message.pointer("/chat/id").and_then(Value::as_i64)?;
    if chat_id == 0 {
        return None;
    }
    let message_id = message.get("message_id").and_then(Value::as_i64)?;
    if message_id <= 0 {
        return None;
    }
    let message_thread_id = match message.get("message_thread_id") {
        Some(value) => Some(value.as_i64().filter(|id| *id > 0)?),
        None => None,
    };

    // Anonymous administrators and channel senders carry `sender_chat` even
    // when Telegram supplies a synthetic bot-shaped `from`.
    let raw_sender = if let Some(sender_chat) = message.get("sender_chat") {
        let sender_chat_id = sender_chat.get("id").and_then(Value::as_i64)?;
        if sender_chat_id == 0 {
            return None;
        }
        format!("sender-chat:{sender_chat_id}")
    } else {
        if message.pointer("/from/is_bot").and_then(Value::as_bool) == Some(true) {
            return None;
        }
        message
            .pointer("/from/id")
            .and_then(Value::as_i64)?
            .to_string()
    };

    let text = message.get("text").and_then(Value::as_str)?;
    if text.is_empty() || text.len() > MAX_MESSAGE_BYTES {
        return None;
    }

    let timestamp_ms = message
        .get("date")
        .and_then(Value::as_i64)
        .and_then(|seconds| seconds.checked_mul(1_000))
        .unwrap_or_else(now_unix_ms);

    let conv_id = conversation_id(chat_id, message_thread_id);
    let reply_to = message
        .pointer("/reply_to_message/message_id")
        .and_then(Value::as_i64)
        .filter(|id| *id > 0)
        .map(|id| message_reference(chat_id, message_thread_id, id));
    let envelope_id = message_reference(chat_id, message_thread_id, message_id);
    let mentions = parse_mentions(text, message.get("entities"));

    let envelope = Envelope {
        source: CHANNEL_ID.to_owned(),
        conversation_id: conv_id,
        message_id: envelope_id,
        timestamp_ms,
        sender_hash: hash_sender(&raw_sender),
        kind: MessageKind::Text,
        size: text.len(),
        reply_to,
        mentions,
    };
    envelope.validate().ok()?;
    Some((envelope, text.to_owned()))
}

fn parse_mentions(text: &str, entities: Option<&Value>) -> Vec<String> {
    entities
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|entity| {
            match entity.get("type").and_then(Value::as_str)? {
                "text_mention" => {
                    return entity
                        .pointer("/user/id")
                        .and_then(Value::as_i64)
                        .map(|id| id.to_string());
                }
                "mention" => {}
                _ => return None,
            }
            let start = entity.get("offset").and_then(Value::as_u64)? as usize;
            let length = entity.get("length").and_then(Value::as_u64)? as usize;
            let end = start.checked_add(length)?;
            let utf16: Vec<u16> = text.encode_utf16().collect();
            let slice = utf16.get(start..end)?;
            String::from_utf16(slice)
                .ok()
                .filter(|value| value.starts_with('@'))
        })
        .collect()
}

pub struct SeenIds {
    ids: HashSet<i64>,
    order: VecDeque<i64>,
}

impl Default for SeenIds {
    fn default() -> Self {
        Self::new()
    }
}

impl SeenIds {
    pub fn new() -> Self {
        Self {
            ids: HashSet::new(),
            order: VecDeque::new(),
        }
    }

    /// Returns `true` if `id` was already seen.
    pub fn insert(&mut self, id: i64) -> bool {
        if !self.ids.insert(id) {
            return true;
        }
        self.order.push_back(id);
        while self.order.len() > SEEN_CAPACITY {
            if let Some(old) = self.order.pop_front() {
                self.ids.remove(&old);
            }
        }
        false
    }
}

/// Tracks bounded consecutive reconnect/poll failures with exponential backoff.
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

    /// Records a failure. Returns `Some(delay)` if another attempt is within
    /// budget, or `None` once the bounded retry budget is exhausted.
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

struct SharedState {
    connected: AtomicBool,
    detail: Mutex<String>,
    transport: Mutex<Option<Arc<HttpTransport>>>,
    stop_tx: Mutex<Option<watch::Sender<bool>>>,
    poll_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl SharedState {
    fn new() -> Self {
        Self {
            connected: AtomicBool::new(false),
            detail: Mutex::new("disconnected".to_owned()),
            transport: Mutex::new(None),
            stop_tx: Mutex::new(None),
            poll_task: Mutex::new(None),
        }
    }
}

async fn emit_frame(tx: &mpsc::Sender<PluginToHost>, frame: PluginToHost) {
    let _ = tx.send(frame).await;
}

async fn run_poll_loop(
    transport: Arc<HttpTransport>,
    config: TelegramConfig,
    out_tx: mpsc::Sender<PluginToHost>,
    state: Arc<SharedState>,
    mut stop: watch::Receiver<bool>,
) {
    let mut offset: Option<i64> = None;
    let mut seen = SeenIds::new();
    let mut budget = ReconnectBudget::new(config.reconnect());
    let mut was_connected = false;

    loop {
        if *stop.borrow() {
            break;
        }
        let poll_fut = transport.get_updates(offset, config.long_poll_seconds());
        tokio::pin!(poll_fut);
        let result = tokio::select! {
            _ = stop.changed() => break,
            res = &mut poll_fut => res,
        };

        match result {
            Ok(updates) => {
                budget.record_success();
                if !was_connected {
                    was_connected = true;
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

                let next_offset = updates
                    .iter()
                    .filter_map(|u| u.get("update_id").and_then(Value::as_i64))
                    .filter(|id| *id >= 0)
                    .max()
                    .and_then(|id| id.checked_add(1));

                for update in updates {
                    let Some(update_id) = update.get("update_id").and_then(Value::as_i64) else {
                        continue;
                    };
                    if seen.insert(update_id) {
                        continue;
                    }
                    if let Some((envelope, text)) = parse_update(&update) {
                        let send_fut = out_tx.send(PluginToHost::Inbound { envelope, text });
                        tokio::select! {
                            _ = stop.changed() => {
                                state.connected.store(false, Ordering::SeqCst);
                                return;
                            }
                            res = send_fut => {
                                if res.is_err() {
                                    state.connected.store(false, Ordering::SeqCst);
                                    return;
                                }
                            }
                        }
                    }
                }
                if let Some(next) = next_offset {
                    offset = Some(next);
                }
            }
            Err(err) => {
                was_connected = false;
                state.connected.store(false, Ordering::SeqCst);
                let retry_override = match err {
                    TransportError::RateLimited { retry_after } => Some(retry_after),
                    _ => None,
                };
                match budget.record_failure(retry_override) {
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
                        let detail = "reconnect_budget_exhausted".to_owned();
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
                        break;
                    }
                }
            }
        }
    }

    state.connected.store(false, Ordering::SeqCst);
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
                        capabilities: vec!["receive_text".to_owned(), "send_text".to_owned()],
                        actions: Vec::new(),
                    },
                )
                .await;
            }
            HostToPlugin::Connect { config, .. } => {
                // Stop any existing poll loop before starting a fresh one.
                stop_poll_task(&state).await;

                match TelegramConfig::from_env_and_connect_config(&config)
                    .and_then(|cfg| HttpTransport::new(cfg.clone()).map(|t| (cfg, Arc::new(t))))
                {
                    Ok((cfg, transport)) => {
                        *state.transport.lock().await = Some(Arc::clone(&transport));
                        let (stop_tx, stop_rx) = watch::channel(false);
                        *state.stop_tx.lock().await = Some(stop_tx);
                        let task = tokio::spawn(run_poll_loop(
                            transport,
                            cfg,
                            out_tx.clone(),
                            Arc::clone(&state),
                            stop_rx,
                        ));
                        *state.poll_task.lock().await = Some(task);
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
                stop_poll_task(&state).await;
                emit_frame(&out_tx, PluginToHost::Shutdown { ok: true }).await;
                break;
            }
            HostToPlugin::AuthStart { request_id, .. }
            | HostToPlugin::AuthPoll { request_id, .. } => {
                emit_frame(
                    &out_tx,
                    PluginToHost::AuthError {
                        request_id,
                        error: "interactive auth not supported; configure required_env via secrets"
                            .into(),
                        retryable: false,
                    },
                )
                .await;
            }
            HostToPlugin::ListConversations { request_id, .. } => {
                emit_frame(
                    &out_tx,
                    PluginToHost::Conversations {
                        request_id,
                        conversations: Vec::new(),
                        error: Some("list_conversations not supported".into()),
                    },
                )
                .await;
            }
            HostToPlugin::ListContacts { request_id, .. } => {
                emit_frame(
                    &out_tx,
                    PluginToHost::Contacts {
                        request_id,
                        contacts: Vec::new(),
                        error: Some("list_contacts not supported".into()),
                    },
                )
                .await;
            }
            HostToPlugin::FetchMessages {
                request_id,
                conversation_id,
                ..
            } => {
                emit_frame(
                    &out_tx,
                    PluginToHost::Messages {
                        request_id,
                        conversation_id,
                        messages: Vec::new(),
                        error: Some("fetch_messages not supported".into()),
                    },
                )
                .await;
            }
            HostToPlugin::InvokeAction {
                request_id, action, ..
            } => {
                emit_frame(
                    &out_tx,
                    PluginToHost::ActionResult {
                        request_id,
                        ok: false,
                        data: None,
                        error: Some(format!("unknown action `{action}`")),
                    },
                )
                .await;
            }
        }
    }

    stop_poll_task(&state).await;
    drop(out_tx);
    let _ = writer_task.await;
    Ok(())
}

async fn stop_poll_task(state: &SharedState) {
    if let Some(stop_tx) = state.stop_tx.lock().await.take() {
        let _ = stop_tx.send(true);
    }
    if let Some(mut handle) = state.poll_task.lock().await.take()
        && tokio::time::timeout(Duration::from_millis(400), &mut handle)
            .await
            .is_err()
    {
        handle.abort();
        let _ = handle.await;
    }
    state.connected.store(false, Ordering::SeqCst);
}

async fn handle_send(
    state: &SharedState,
    conversation_id: &str,
    text: &str,
    reply_to: Option<&str>,
) -> Result<(String, i64), String> {
    let target = parse_chat_target(conversation_id)?;
    if text.is_empty() || text.chars().count() > MAX_TEXT_CHARS {
        return Err("Telegram text must contain 1..=4096 Unicode characters".to_owned());
    }
    let reply_id = reply_to
        .map(|reference| parse_message_ref(reference, conversation_id))
        .transpose()?;
    let transport = state
        .transport
        .lock()
        .await
        .clone()
        .ok_or_else(|| "Telegram plugin is not connected".to_owned())?;
    let raw_id = transport
        .send_text(target.chat_id, text, reply_id, target.message_thread_id)
        .await
        .map_err(|e| e.to_string())?;
    let msg_ref = format!("{conversation_id}:{raw_id}");
    Ok((msg_ref, now_unix_ms()))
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
    fn parses_private_forum_and_anonymous_admin_updates() {
        let private = json!({
            "update_id": 100,
            "message": {
                "message_id": 55,
                "date": 1700000000,
                "chat": {"id": 42, "type": "private"},
                "from": {"id": 999, "is_bot": false},
                "text": "hello @emo_bot",
                "entities": [{"type": "mention", "offset": 6, "length": 8}]
            }
        });
        let (env, text) = parse_update(&private).unwrap();
        assert_eq!(env.source, "telegram");
        assert_eq!(env.conversation_id, "chat:42");
        assert_eq!(env.message_id, "chat:42:55");
        assert_eq!(env.timestamp_ms, 1_700_000_000_000);
        assert_eq!(env.mentions, vec!["@emo_bot"]);
        assert!(env.sender_hash.starts_with("sha256:"));
        assert!(!env.sender_hash.contains("999"));
        assert_eq!(text, "hello @emo_bot");

        let forum = json!({
            "update_id": 101,
            "message": {
                "message_id": 77,
                "message_thread_id": 17,
                "date": 1700000010,
                "chat": {"id": -100123, "type": "supergroup"},
                "sender_chat": {"id": -100123},
                "from": {"id": 1087968824, "is_bot": true},
                "reply_to_message": {"message_id": 70},
                "text": "topic announcement"
            }
        });
        let (env, _) = parse_update(&forum).unwrap();
        assert_eq!(env.conversation_id, "chat:-100123:topic:17");
        assert_eq!(env.message_id, "chat:-100123:topic:17:77");
        assert_eq!(env.reply_to.as_deref(), Some("chat:-100123:topic:17:70"));

        let ordinary_bot = json!({
            "update_id": 102,
            "message": {
                "message_id": 78,
                "date": 1700000011,
                "chat": {"id": 42, "type": "private"},
                "from": {"id": 111, "is_bot": true},
                "text": "ignore bot"
            }
        });
        assert!(parse_update(&ordinary_bot).is_none());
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
