use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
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

use crate::config::DingTalkConfig;
use crate::stream::{CallbackEvent, DingTalkStreamConnector, HttpStreamConnector, run_stream};
use crate::transport::{DingTalkTransport, MAX_DOWNLOAD_BYTES, parse_destination};

const EVENT_QUEUE_CAPACITY: usize = 1_024;
const SEEN_CAPACITY: usize = 2_048;

struct SeenIds {
    ids: HashSet<String>,
    order: VecDeque<String>,
    repeats: HashMap<String, usize>,
}

impl SeenIds {
    fn new() -> Self {
        Self {
            ids: HashSet::new(),
            order: VecDeque::new(),
            repeats: HashMap::new(),
        }
    }

    fn insert(&mut self, id: &str) -> Option<usize> {
        if self.ids.contains(id) {
            let count = self.repeats.entry(id.to_owned()).or_insert(1);
            *count += 1;
            return Some(*count);
        }
        self.ids.insert(id.to_owned());
        self.order.push_back(id.to_owned());
        while self.order.len() > SEEN_CAPACITY {
            if let Some(old) = self.order.pop_front() {
                self.ids.remove(&old);
                self.repeats.remove(&old);
            }
        }
        None
    }
}

pub struct DingTalkChannel {
    config: DingTalkConfig,
    transport: Arc<dyn DingTalkTransport>,
    connector: Arc<dyn DingTalkStreamConnector>,
    receiver: tokio::sync::Mutex<mpsc::Receiver<CallbackEvent>>,
    sender: mpsc::Sender<CallbackEvent>,
    connected: Arc<AtomicBool>,
    seen: Mutex<SeenIds>,
    dropped_events: AtomicUsize,
    stop: watch::Sender<bool>,
    stream_task: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl DingTalkChannel {
    pub fn new(
        config: DingTalkConfig,
        transport: Arc<dyn DingTalkTransport>,
    ) -> EmoResult<Arc<Self>> {
        let connector = Arc::new(HttpStreamConnector::new(config.clone())?);
        Self::with_connector(config, transport, connector)
    }

    /// Test seam: inject a connector without opening a network connection.
    #[doc(hidden)]
    pub fn with_connector(
        config: DingTalkConfig,
        transport: Arc<dyn DingTalkTransport>,
        connector: Arc<dyn DingTalkStreamConnector>,
    ) -> EmoResult<Arc<Self>> {
        config.validate()?;
        let (sender, receiver) = mpsc::channel(EVENT_QUEUE_CAPACITY);
        Ok(Arc::new(Self {
            config,
            transport,
            connector,
            receiver: tokio::sync::Mutex::new(receiver),
            sender,
            connected: Arc::new(AtomicBool::new(false)),
            seen: Mutex::new(SeenIds::new()),
            dropped_events: AtomicUsize::new(0),
            stop: watch::channel(false).0,
            stream_task: tokio::sync::Mutex::new(None),
        }))
    }

    pub fn config(&self) -> &DingTalkConfig {
        &self.config
    }

    /// Start Stream mode. The daemon calls this only after it owns the
    /// exclusive per-home lock, so a losing second daemon cannot displace the
    /// resident connection.
    pub async fn start_stream(&self) -> EmoResult<()> {
        let connector = Arc::clone(&self.connector);
        let sender = self.sender.clone();
        let connected = Arc::clone(&self.connected);
        let stop = self.stop.subscribe();
        let task = tokio::spawn(async move {
            run_stream(connector, sender, connected, stop, Duration::from_secs(1)).await;
        });
        *self.stream_task.lock().await = Some(task);
        Ok(())
    }

    /// Test/recording seam: deliver callback data as if Stream mode had.
    #[doc(hidden)]
    pub fn enqueue_callback(&self, stream_message_id: &str, data: Value) -> bool {
        self.sender
            .try_send(CallbackEvent {
                stream_message_id: stream_message_id.to_owned(),
                data,
            })
            .is_ok()
    }

    /// How many callbacks were dropped because they could not be turned into
    /// a valid inbound message.
    ///
    /// The counter is a diagnostic only: it never holds a message body.
    pub fn dropped_event_count(&self) -> usize {
        self.dropped_events.load(Ordering::Relaxed)
    }

    /// Record a dropped callback.
    ///
    /// The diagnostic carries the event type, the reason and a non-body
    /// identifier only. The message body, the provider payload and any
    /// attachment reference are never logged.
    fn record_dropped_callback(&self, reason: CallbackDropReason, data: &Value) {
        self.dropped_events.fetch_add(1, Ordering::Relaxed);
        let event_type = data
            .get("msgtype")
            .and_then(Value::as_str)
            .map(diagnostic_label)
            .unwrap_or_else(|| "unknown".to_owned());
        let message_id = data
            .get("msgId")
            .and_then(Value::as_str)
            .map(diagnostic_label)
            .unwrap_or_else(|| "unknown".to_owned());
        tracing::warn!(
            event_type,
            reason = reason.as_str(),
            message_id,
            "dropped DingTalk callback"
        );
    }
}

/// Bound a provider supplied label so a diagnostic log stays short and free
/// of control characters.
fn diagnostic_label(value: &str) -> String {
    const MAX_LABEL_BYTES: usize = 64;
    let cleaned: String = value.chars().filter(|c| !c.is_control()).collect();
    if cleaned.len() <= MAX_LABEL_BYTES {
        return cleaned;
    }
    let mut end = MAX_LABEL_BYTES;
    while end > 0 && !cleaned.is_char_boundary(end) {
        end -= 1;
    }
    cleaned[..end].to_owned()
}

#[async_trait]
impl EventSource for DingTalkChannel {
    fn id(&self) -> &str {
        "dingtalk"
    }

    async fn next_event(&self) -> Option<InboundMessage> {
        let mut receiver = self.receiver.lock().await;
        loop {
            let event = receiver.recv().await?;
            match parse_callback_outcome(&event.data) {
                CallbackOutcome::Deliver(message) => {
                    let duplicate = {
                        let mut seen = self.seen.lock().unwrap();
                        seen.insert(&message.envelope.message_id)
                    };
                    if let Some(count) = duplicate {
                        tracing::info!(
                            message_id = %message.envelope.message_id,
                            "Seen {}× duplicate DingTalk event",
                            count
                        );
                        continue;
                    }
                    return Some(*message);
                }
                // The callback is not addressed to this bot. Nothing is
                // reported: this is a normal filter, not a failure.
                CallbackOutcome::Ignore => continue,
                CallbackOutcome::Drop(reason) => {
                    self.record_dropped_callback(reason, &event.data);
                    continue;
                }
            }
        }
    }

    async fn shutdown(&self) {
        let _ = self.stop.send(true);
        if let Some(task) = self.stream_task.lock().await.take() {
            let _ = tokio::time::timeout(Duration::from_secs(3), task).await;
        }
        self.connected.store(false, Ordering::SeqCst);
    }
}

#[async_trait]
impl ChannelSender for DingTalkChannel {
    async fn send_text(
        &self,
        conversation_id: &str,
        text: &SecretBytes,
        _reply_to: Option<&str>,
    ) -> EmoResult<SentRef> {
        let destination = parse_destination(conversation_id)?;
        let text = std::str::from_utf8(text.as_bytes())
            .map_err(|_| EmoError::InvalidInput("DingTalk text must be UTF-8".into()))?;
        let message_id = self.transport.send_text(destination, text).await?;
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
        conversation_id: &str,
        file_name: &str,
        bytes: &SecretBytes,
        _reply_to: Option<&str>,
    ) -> EmoResult<SentRef> {
        let destination = parse_destination(conversation_id)?;
        let file_name = safe_file_name(file_name);
        let message_id = self
            .transport
            .send_file(destination, &file_name, bytes)
            .await?;
        Ok(SentRef {
            channel: self.id().into(),
            conversation_id: conversation_id.into(),
            message_id,
            timestamp: now_unix_ms(),
            size: bytes.len(),
        })
    }

    async fn download_file(
        &self,
        attachment: &AttachmentRef,
        destination: &Path,
    ) -> EmoResult<u64> {
        let bytes = self.transport.download_file(&attachment.file_key).await?;
        if bytes.len() > MAX_DOWNLOAD_BYTES {
            return Err(EmoError::Channel("downloaded resource is too large".into()));
        }
        let mut options = tokio::fs::OpenOptions::new();
        options.write(true).create_new(true);
        let mut file = options.open(destination).await?;
        use tokio::io::AsyncWriteExt;
        if let Err(error) = file.write_all(&bytes).await {
            drop(file);
            let _ = tokio::fs::remove_file(destination).await;
            return Err(error.into());
        }
        file.flush().await?;
        Ok(bytes.len() as u64)
    }
}

#[async_trait]
impl Channel for DingTalkChannel {
    fn info(&self) -> ChannelInfo {
        ChannelInfo {
            id: self.id().into(),
            display_name: "DingTalk".into(),
            connected: self.connected.load(Ordering::SeqCst),
            can_send_text: true,
            can_send_file: true,
            can_download: true,
        }
    }

    async fn connect(&self) -> EmoResult<()> {
        self.start_stream().await
    }
}

pub fn parse_callback(data: &Value) -> Option<InboundMessage> {
    match parse_callback_outcome(data) {
        CallbackOutcome::Deliver(message) => Some(*message),
        CallbackOutcome::Ignore | CallbackOutcome::Drop(_) => None,
    }
}

/// Why a callback could not be turned into an inbound message.
///
/// A reason names the failure only. It never carries the message body, the
/// provider payload, or any attachment reference.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CallbackDropReason {
    /// A required callback field is missing or has the wrong type.
    Malformed,
    /// The callback body exceeded the shared inbound size limit.
    TooLarge,
    /// The callback did not satisfy the shared inbound validation.
    Invalid,
}

impl CallbackDropReason {
    fn as_str(self) -> &'static str {
        match self {
            CallbackDropReason::Malformed => "malformed_callback",
            CallbackDropReason::TooLarge => "body_too_large",
            CallbackDropReason::Invalid => "inbound_validation_failed",
        }
    }
}

/// The classification of one Stream callback.
pub(crate) enum CallbackOutcome {
    /// A message that must be delivered.
    ///
    /// The message is boxed so the outcome stays a small enum: an inbound
    /// message is much larger than the other two cases.
    Deliver(Box<InboundMessage>),
    /// The callback is deliberately not addressed to this bot: the bot's own
    /// message, a group message without a mention, or an unknown conversation
    /// type. Such callbacks are ignored without a diagnostic.
    Ignore,
    /// The callback cannot be turned into a valid inbound message.
    Drop(CallbackDropReason),
}

/// Parse one Stream callback into an inbound message.
///
/// The provider payload is untrusted data. Optional attachment metadata such as
/// a file name is sanitized instead of being validated fatally, so a hostile or
/// merely unusual file name never costs the whole message. Only a callback
/// without a usable reference at all is dropped, and its reason is recorded
/// without the message body.
pub(crate) fn parse_callback_outcome(data: &Value) -> CallbackOutcome {
    let Some(message_id) = data.get("msgId").and_then(Value::as_str) else {
        return CallbackOutcome::Drop(CallbackDropReason::Malformed);
    };
    let Some(conversation_type) = data.get("conversationType").and_then(Value::as_str) else {
        return CallbackOutcome::Drop(CallbackDropReason::Malformed);
    };
    let Some(conversation_id) = data.get("conversationId").and_then(Value::as_str) else {
        return CallbackOutcome::Drop(CallbackDropReason::Malformed);
    };
    if conversation_id.is_empty() {
        return CallbackOutcome::Drop(CallbackDropReason::Malformed);
    }
    let chatbot_user_id = data
        .get("chatbotUserId")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty());
    let Some(sender_id) = data
        .get("senderStaffId")
        .or_else(|| data.get("senderId"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    else {
        return CallbackOutcome::Drop(CallbackDropReason::Malformed);
    };
    if chatbot_user_id == Some(sender_id) {
        return CallbackOutcome::Ignore;
    }

    let channel_conversation = match conversation_type {
        // One-to-one: OpenAPI sends to a staff user id, not the chat id.
        "1" => format!("user:{sender_id}"),
        // Group: OpenAPI sends to the open conversation id.
        "2" => {
            // Fail closed unless the callback proves the bot was mentioned.
            if data.get("isInAtList").and_then(Value::as_bool) != Some(true) {
                return CallbackOutcome::Ignore;
            }
            let Some(chatbot_user_id) = chatbot_user_id else {
                return CallbackOutcome::Ignore;
            };
            let Some(at_users) = data.get("atUsers").and_then(Value::as_array) else {
                return CallbackOutcome::Ignore;
            };
            if !at_users
                .iter()
                .any(|user| user.get("dingtalkId").and_then(Value::as_str) == Some(chatbot_user_id))
            {
                return CallbackOutcome::Ignore;
            }
            format!("group:{conversation_id}")
        }
        _ => return CallbackOutcome::Ignore,
    };

    let message_type = data
        .get("msgtype")
        .and_then(Value::as_str)
        .unwrap_or("unsupported");
    let (kind, body, attachments) = match parse_content(data, message_type, message_id) {
        Ok(content) => content,
        Err(reason) => return CallbackOutcome::Drop(reason),
    };
    if body.len() > DEFAULT_MAX_MESSAGE_BYTES {
        return CallbackOutcome::Drop(CallbackDropReason::TooLarge);
    }

    let timestamp = data
        .get("createAt")
        .and_then(|value| {
            value
                .as_i64()
                .or_else(|| value.as_str().and_then(|text| text.parse::<i64>().ok()))
        })
        .unwrap_or_else(now_unix_ms);
    let mentions = data
        .get("atUsers")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|user| {
            user.get("dingtalkId")
                .or_else(|| user.get("staffId"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .collect();

    let mut envelope = Envelope::new(
        "dingtalk",
        channel_conversation,
        message_id.to_owned(),
        sender_id.to_owned(),
        kind,
        body.len(),
        None,
        mentions,
    );
    envelope.timestamp = timestamp;
    let mut inbound = InboundMessage {
        envelope,
        body,
        attachments,
    };
    // The optional provider metadata is advisory: an unusable file name or
    // media type is omitted instead of failing the whole message.
    for attachment in &mut inbound.attachments {
        attachment.sanitize_optional_metadata();
    }
    if inbound.validate().is_err() {
        return CallbackOutcome::Drop(CallbackDropReason::Invalid);
    }
    CallbackOutcome::Deliver(Box::new(inbound))
}

fn parse_content(
    data: &Value,
    message_type: &str,
    message_id: &str,
) -> Result<(MessageKind, SecretBytes, Vec<AttachmentRef>), CallbackDropReason> {
    match message_type {
        "text" => {
            let Some(text) = data.pointer("/text/content").and_then(Value::as_str) else {
                return Err(CallbackDropReason::Malformed);
            };
            let body = SecretBytes::from_text(text);
            Ok((MessageKind::Text, body, Vec::new()))
        }
        "richText" => {
            let Some(items) = data.pointer("/content/richText").and_then(Value::as_array) else {
                return Err(CallbackDropReason::Malformed);
            };
            let mut text = String::new();
            let mut attachments = Vec::new();
            for item in items {
                if let Some(value) = item.get("text").and_then(Value::as_str) {
                    text.push_str(value);
                }
                if let Some(download_code) = item
                    .get("downloadCode")
                    .and_then(Value::as_str)
                    .filter(|code| !code.is_empty())
                {
                    attachments.push(AttachmentRef {
                        file_key: download_code.to_owned(),
                        file_name: None,
                        message_id: message_id.to_owned(),
                        file_type: Some("image".into()),
                    });
                }
            }
            let body = SecretBytes::from_text(text);
            let kind = if body.is_empty() && !attachments.is_empty() {
                MessageKind::Image
            } else {
                MessageKind::Text
            };
            Ok((kind, body, attachments))
        }
        "picture" => {
            let download_code = download_code(data);
            let Some(download_code) = download_code else {
                // The callback carries no usable reference. The message still
                // belongs to the conversation, so it is delivered without the
                // unusable attachment instead of being dropped.
                return Ok((MessageKind::Image, SecretBytes::new(Vec::new()), Vec::new()));
            };
            Ok((
                MessageKind::Image,
                SecretBytes::new(Vec::new()),
                vec![AttachmentRef {
                    file_key: download_code,
                    file_name: None,
                    message_id: message_id.to_owned(),
                    file_type: Some("image".into()),
                }],
            ))
        }
        "file" | "audio" | "video" => {
            let download_code = download_code(data);
            let Some(download_code) = download_code else {
                return Ok((MessageKind::File, SecretBytes::new(Vec::new()), Vec::new()));
            };
            let file_name = data
                .pointer("/content/fileName")
                .and_then(Value::as_str)
                .map(str::to_owned);
            Ok((
                MessageKind::File,
                SecretBytes::new(Vec::new()),
                vec![AttachmentRef {
                    file_key: download_code,
                    file_name,
                    message_id: message_id.to_owned(),
                    file_type: Some(message_type.into()),
                }],
            ))
        }
        _ => Ok((
            MessageKind::Unsupported,
            SecretBytes::new(Vec::new()),
            Vec::new(),
        )),
    }
}

/// The provider download code of an attachment callback, if it is usable.
///
/// An empty or missing code cannot address a downloadable resource, so it is
/// reported as absent instead of producing an unusable attachment reference.
fn download_code(data: &Value) -> Option<String> {
    data.pointer("/content/downloadCode")
        .and_then(Value::as_str)
        .filter(|code| !code.is_empty())
        .map(str::to_owned)
}

pub fn safe_file_name(name: &str) -> String {
    let base = Path::new(name)
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("attachment.bin");
    let cleaned: String = base
        .chars()
        .map(|character| {
            if character.is_control() || matches!(character, '/' | '\\') {
                '_'
            } else {
                character
            }
        })
        .collect();
    if cleaned.is_empty() {
        "attachment.bin".into()
    } else {
        cleaned
    }
}
