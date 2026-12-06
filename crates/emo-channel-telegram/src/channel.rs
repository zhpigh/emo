use std::collections::{HashSet, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use emo_core::{
    AttachmentRef, Channel, ChannelInfo, ChannelSender, DEFAULT_MAX_MESSAGE_BYTES, EmoError,
    EmoResult, Envelope, EventSource, InboundMessage, MessageKind, SecretBytes, SentRef,
    now_unix_ms,
};
use serde_json::Value;
use tokio::sync::{mpsc, watch};

use crate::config::TelegramConfig;
use crate::transport::{
    HttpTransport, LONG_POLL_SECONDS, MAX_TEXT_CHARS, TelegramTransport, TransportError,
};

pub const EVENT_QUEUE_CAPACITY: usize = 1_024;
pub const SEEN_CAPACITY: usize = 2_048;
const INITIAL_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(30);

struct SeenIds {
    ids: HashSet<i64>,
    order: VecDeque<i64>,
    repeats: std::collections::HashMap<i64, usize>,
}

impl SeenIds {
    fn new() -> Self {
        Self {
            ids: HashSet::new(),
            order: VecDeque::new(),
            repeats: std::collections::HashMap::new(),
        }
    }

    fn insert(&mut self, id: i64) -> Option<usize> {
        if self.ids.contains(&id) {
            let count = self.repeats.entry(id).or_insert(1);
            *count += 1;
            return Some(*count);
        }
        self.ids.insert(id);
        self.order.push_back(id);
        while self.order.len() > SEEN_CAPACITY {
            if let Some(old) = self.order.pop_front() {
                self.ids.remove(&old);
                self.repeats.remove(&old);
            }
        }
        None
    }
}

pub struct TelegramChannel {
    config: TelegramConfig,
    transport: Arc<dyn TelegramTransport>,
    receiver: tokio::sync::Mutex<mpsc::Receiver<Value>>,
    sender: mpsc::Sender<Value>,
    connected: Arc<AtomicBool>,
    seen: Mutex<SeenIds>,
    stop: watch::Sender<bool>,
    poll_task: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl TelegramChannel {
    pub fn new(config: TelegramConfig) -> Result<Arc<Self>, EmoError> {
        let transport = Arc::new(HttpTransport::new(config.clone())?);
        Self::with_transport(config, transport)
    }

    /// Test/recording seam. No request is made by construction.
    pub fn with_transport(
        config: TelegramConfig,
        transport: Arc<dyn TelegramTransport>,
    ) -> Result<Arc<Self>, EmoError> {
        config.validate()?;
        let (sender, receiver) = mpsc::channel(EVENT_QUEUE_CAPACITY);
        Ok(Arc::new(Self {
            config,
            transport,
            receiver: tokio::sync::Mutex::new(receiver),
            sender,
            connected: Arc::new(AtomicBool::new(false)),
            seen: Mutex::new(SeenIds::new()),
            stop: watch::channel(false).0,
            poll_task: tokio::sync::Mutex::new(None),
        }))
    }

    pub fn config(&self) -> &TelegramConfig {
        &self.config
    }

    /// Start one long-polling task. Called by the daemon only after it owns the
    /// exclusive home lock; construction and `from_env` never connect.
    pub async fn connect(&self) -> EmoResult<()> {
        let mut task = self.poll_task.lock().await;
        if task.is_some() {
            return Ok(());
        }
        let transport = Arc::clone(&self.transport);
        let sender = self.sender.clone();
        let connected = Arc::clone(&self.connected);
        let stop = self.stop.subscribe();
        *task = Some(tokio::spawn(async move {
            run_poll_loop(transport, sender, connected, stop, INITIAL_BACKOFF).await;
        }));
        Ok(())
    }

    /// Test/recording seam: deliver a raw Telegram Update without network I/O.
    #[doc(hidden)]
    pub fn enqueue_update(&self, update: Value) -> bool {
        self.sender.try_send(update).is_ok()
    }
}

#[async_trait]
impl EventSource for TelegramChannel {
    fn id(&self) -> &str {
        "telegram"
    }

    async fn next_event(&self) -> Option<InboundMessage> {
        let mut receiver = self.receiver.lock().await;
        loop {
            let update = receiver.recv().await?;
            let Some(update_id) = update.get("update_id").and_then(Value::as_i64) else {
                tracing::warn!("Skipping Telegram update without an integer update_id");
                continue;
            };
            let duplicate = {
                let mut seen = self.seen.lock().unwrap();
                seen.insert(update_id)
            };
            if let Some(count) = duplicate {
                tracing::info!(update_id, "Seen {count}× duplicate Telegram update");
                continue;
            }
            if let Some(message) = parse_update(&update) {
                return Some(message);
            }
        }
    }

    async fn shutdown(&self) {
        let _ = self.stop.send(true);
        if let Some(task) = self.poll_task.lock().await.take() {
            let _ = tokio::time::timeout(Duration::from_secs(3), task).await;
        }
        self.connected.store(false, Ordering::SeqCst);
    }
}

#[async_trait]
impl ChannelSender for TelegramChannel {
    async fn send_text(
        &self,
        conversation_id: &str,
        text: &SecretBytes,
        reply_to: Option<&str>,
    ) -> EmoResult<SentRef> {
        let target = parse_chat_target(conversation_id)?;
        let text = std::str::from_utf8(text.as_bytes())
            .map_err(|_| EmoError::InvalidInput("Telegram text must be UTF-8".into()))?;
        if text.is_empty() || text.chars().count() > MAX_TEXT_CHARS {
            return Err(EmoError::InvalidInput(
                "Telegram text must contain 1..=4096 Unicode characters".into(),
            ));
        }
        let reply_id = reply_to
            .map(|reference| parse_message_ref(reference, conversation_id))
            .transpose()?;
        let message_id = self
            .transport
            .send_text(target.chat_id, text, reply_id, target.message_thread_id)
            .await?;
        Ok(SentRef {
            channel: self.id().into(),
            conversation_id: conversation_id.into(),
            message_id,
            timestamp: now_unix_ms(),
            size: text.len(),
        })
    }

    async fn send_file(
        &self,
        _conversation_id: &str,
        _file_name: &str,
        _bytes: &SecretBytes,
        _reply_to: Option<&str>,
    ) -> EmoResult<SentRef> {
        Err(EmoError::Channel(
            "Telegram file sends are not implemented".into(),
        ))
    }

    async fn download_file(
        &self,
        _attachment: &AttachmentRef,
        _destination: &Path,
    ) -> EmoResult<u64> {
        Err(EmoError::Channel(
            "Telegram media downloads are not implemented".into(),
        ))
    }
}

#[async_trait]
impl Channel for TelegramChannel {
    async fn connect(&self) -> EmoResult<()> {
        TelegramChannel::connect(self).await
    }

    fn info(&self) -> ChannelInfo {
        ChannelInfo {
            id: self.id().into(),
            display_name: "Telegram".into(),
            connected: self.connected.load(Ordering::SeqCst),
            degraded: false,
            can_send_text: true,
            can_send_file: false,
            can_download: false,
            readiness: None,
        }
    }
}

/// Poll sequentially. Offset advances only after every update in a batch has
/// been queued, and queue backpressure is shutdown-aware. This avoids acking and
/// dropping events when the bounded memory queue is full.
pub async fn run_poll_loop(
    transport: Arc<dyn TelegramTransport>,
    sender: mpsc::Sender<Value>,
    connected: Arc<AtomicBool>,
    mut stop: watch::Receiver<bool>,
    initial_backoff: Duration,
) {
    let mut offset = None;
    let mut failures = 0_u32;
    loop {
        if *stop.borrow() {
            break;
        }
        let polling = transport.get_updates(offset, LONG_POLL_SECONDS);
        tokio::pin!(polling);
        let result = tokio::select! {
            _ = stop.changed() => break,
            result = &mut polling => result,
        };
        match result {
            Ok(updates) => {
                connected.store(true, Ordering::SeqCst);
                failures = 0;
                let next_offset = updates
                    .iter()
                    .filter_map(|update| update.get("update_id").and_then(Value::as_i64))
                    .filter(|id| *id >= 0)
                    .max()
                    .and_then(|id| id.checked_add(1));
                for update in updates {
                    tokio::select! {
                        _ = stop.changed() => {
                            connected.store(false, Ordering::SeqCst);
                            return;
                        }
                        result = sender.send(update) => {
                            if result.is_err() {
                                connected.store(false, Ordering::SeqCst);
                                return;
                            }
                        }
                    }
                }
                if next_offset.is_some() {
                    offset = next_offset;
                }
            }
            Err(error) => {
                connected.store(false, Ordering::SeqCst);
                let delay = retry_delay(&error, failures, initial_backoff);
                failures = failures.saturating_add(1);
                tracing::warn!(
                    error = %error,
                    retry_after_ms = delay.as_millis(),
                    "Telegram polling failed; retrying"
                );
                tokio::select! {
                    _ = stop.changed() => break,
                    _ = tokio::time::sleep(delay) => {}
                }
            }
        }
    }
    connected.store(false, Ordering::SeqCst);
}

fn retry_delay(error: &TransportError, failures: u32, initial: Duration) -> Duration {
    match error {
        TransportError::RateLimited { retry_after } => *retry_after,
        _ => {
            let multiplier = 1_u32.checked_shl(failures.min(16)).unwrap_or(u32::MAX);
            initial
                .saturating_mul(multiplier)
                .min(MAX_BACKOFF)
                .max(Duration::from_millis(1))
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChatTarget {
    pub chat_id: i64,
    pub message_thread_id: Option<i64>,
}

fn conversation_id(chat_id: i64, message_thread_id: Option<i64>) -> String {
    match message_thread_id {
        Some(topic_id) => format!("chat:{chat_id}:topic:{topic_id}"),
        None => format!("chat:{chat_id}"),
    }
}

fn message_reference(chat_id: i64, message_thread_id: Option<i64>, id: i64) -> String {
    format!("{}:{id}", conversation_id(chat_id, message_thread_id))
}

pub fn parse_chat_target(conversation_id: &str) -> EmoResult<ChatTarget> {
    let invalid = || EmoError::InvalidInput("invalid Telegram chat or topic id".into());
    let rest = conversation_id.strip_prefix("chat:").ok_or_else(invalid)?;
    let (chat, topic) = match rest.split_once(":topic:") {
        Some((chat, topic)) => (chat, Some(topic)),
        None => (rest, None),
    };
    if chat.is_empty()
        || chat.contains([':', ' ', '\n', '\r', '\t'])
        || topic
            .is_some_and(|topic| topic.is_empty() || topic.contains([':', ' ', '\n', '\r', '\t']))
    {
        return Err(invalid());
    }
    let chat_id = chat.parse::<i64>().map_err(|_| invalid())?;
    let message_thread_id = topic
        .map(|topic| topic.parse::<i64>().map_err(|_| invalid()))
        .transpose()?
        .filter(|topic| *topic > 0);
    if chat_id == 0 || topic.is_some() != message_thread_id.is_some() {
        return Err(invalid());
    }
    Ok(ChatTarget {
        chat_id,
        message_thread_id,
    })
}

pub fn parse_chat_id(conversation_id: &str) -> EmoResult<i64> {
    parse_chat_target(conversation_id).map(|target| target.chat_id)
}

/// A message reference is conversation-scoped so ids from different chats or
/// forum topics can never be confused. `reply_to` must match the destination.
pub fn parse_message_ref(reference: &str, conversation_id: &str) -> EmoResult<i64> {
    let invalid = || EmoError::InvalidInput("invalid Telegram reply reference".into());
    parse_chat_target(conversation_id).map_err(|_| invalid())?;
    let (prefix, raw) = reference.rsplit_once(':').ok_or_else(invalid)?;
    if prefix != conversation_id {
        return Err(invalid());
    }
    let message_id = raw.parse::<i64>().map_err(|_| invalid())?;
    if message_id <= 0 {
        return Err(invalid());
    }
    Ok(message_id)
}

/// Normalize only text messages the Bot API delivered in a `message` update.
pub fn parse_update(update: &Value) -> Option<InboundMessage> {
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
    // Anonymous administrators and channel senders have sender_chat even when
    // Telegram supplies a synthetic bot-shaped `from`; handle that identity
    // before applying the ordinary bot-sender rejection.
    let sender = if let Some(sender_chat) = message.get("sender_chat") {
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
    if text.is_empty() || text.len() > DEFAULT_MAX_MESSAGE_BYTES {
        return None;
    }
    let timestamp = message
        .get("date")
        .and_then(Value::as_i64)
        .and_then(|seconds| seconds.checked_mul(1_000))
        .unwrap_or_else(now_unix_ms);
    let reply_to = message
        .pointer("/reply_to_message/message_id")
        .and_then(Value::as_i64)
        .filter(|id| *id > 0)
        .map(|id| message_reference(chat_id, message_thread_id, id));
    let envelope_id = message_reference(chat_id, message_thread_id, message_id);
    let mentions = parse_mentions(text, message.get("entities"));
    let body = SecretBytes::from_text(text);
    let mut envelope = Envelope::new(
        "telegram",
        conversation_id(chat_id, message_thread_id),
        envelope_id,
        &sender,
        MessageKind::Text,
        body.len(),
        reply_to,
        mentions,
    );
    envelope.timestamp = timestamp;
    let inbound = InboundMessage {
        envelope,
        body,
        attachments: Vec::new(),
    };
    inbound.validate().ok()?;
    Some(inbound)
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
