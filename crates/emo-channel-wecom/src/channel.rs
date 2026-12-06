use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use emo_core::{
    AttachmentRef, Channel, ChannelInfo, ChannelSender, DEFAULT_MAX_MESSAGE_BYTES, EmoError,
    EmoResult, Envelope, EventSource, InboundMessage, MessageKind, SecretBytes, SentRef,
    now_unix_ms,
};
use serde_json::Value;
use tokio::sync::{mpsc, watch};

use crate::config::WecomConfig;
use crate::gateway::{
    COMMAND_QUEUE_CAPACITY, EVENT_QUEUE_CAPACITY, GatewayCommand, GatewayEvent,
    WecomGatewayConnector, WssGatewayConnector, run_gateway,
};
use crate::transport::{GatewayTransport, SendTarget, WecomTransport, parse_destination};

const SEEN_CAPACITY: usize = 2_048;
const REPLY_TARGET_CAPACITY: usize = 2_048;

/// WeCom's documented reply window after a message callback.
pub const REPLY_WINDOW: Duration = Duration::from_secs(24 * 60 * 60);

/// WeCom markdown content is documented as at most 20,480 bytes.
pub const MAX_MARKDOWN_BYTES: usize = 20_480;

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

/// In-memory message id -> callback req_id map used for passive replies. It
/// holds identifiers only and is bounded; entries older than the documented
/// reply window are ignored and eventually evicted.
///
/// Each entry also records the conversation the callback came from. A passive
/// reply is delivered to that conversation, not to the `conversation_id` the
/// caller supplied, so a mismatched lookup must fall back to a proactive send;
/// otherwise `reply_to` would bypass the daemon's destination allowlist.
struct ReplyTargets {
    targets: HashMap<String, (String, String, Instant)>,
    order: VecDeque<String>,
}

impl ReplyTargets {
    fn new() -> Self {
        Self {
            targets: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    fn insert(&mut self, message_id: &str, req_id: &str, conversation_id: &str) {
        if self
            .targets
            .insert(
                message_id.to_owned(),
                (
                    req_id.to_owned(),
                    conversation_id.to_owned(),
                    Instant::now(),
                ),
            )
            .is_none()
        {
            self.order.push_back(message_id.to_owned());
        }
        while self.order.len() > REPLY_TARGET_CAPACITY {
            if let Some(old) = self.order.pop_front() {
                self.targets.remove(&old);
            }
        }
    }

    fn get(&self, message_id: &str, conversation_id: &str) -> Option<String> {
        let (req_id, recorded_conversation, recorded_at) = self.targets.get(message_id)?;
        if recorded_conversation != conversation_id || recorded_at.elapsed() > REPLY_WINDOW {
            return None;
        }
        Some(req_id.clone())
    }
}

pub struct WecomChannel {
    config: WecomConfig,
    transport: Arc<dyn WecomTransport>,
    connector: Arc<dyn WecomGatewayConnector>,
    receiver: tokio::sync::Mutex<mpsc::Receiver<GatewayEvent>>,
    sender: mpsc::Sender<GatewayEvent>,
    // Kept alive so a mock transport can be used with the real gateway task.
    _command_sender: mpsc::Sender<GatewayCommand>,
    command_receiver: Arc<tokio::sync::Mutex<mpsc::Receiver<GatewayCommand>>>,
    connected: Arc<AtomicBool>,
    seen: Mutex<SeenIds>,
    replies: Mutex<ReplyTargets>,
    stop: watch::Sender<bool>,
    gateway_task: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
    initial_backoff: Duration,
}

impl WecomChannel {
    /// Production constructor. No network I/O happens until
    /// [`Channel::connect`], after the daemon owns its exclusive lock.
    pub fn new(config: WecomConfig) -> EmoResult<Arc<Self>> {
        config.validate()?;
        let (command_sender, command_receiver) = mpsc::channel(COMMAND_QUEUE_CAPACITY);
        let transport = Arc::new(GatewayTransport::new(command_sender.clone()));
        let connector = Arc::new(WssGatewayConnector::new(config.clone())?);
        Self::assemble(
            config,
            transport,
            connector,
            command_sender,
            command_receiver,
            Duration::from_secs(1),
        )
    }

    /// Test seam: inject both the transport and the gateway connector.
    #[doc(hidden)]
    pub fn with_connector(
        config: WecomConfig,
        transport: Arc<dyn WecomTransport>,
        connector: Arc<dyn WecomGatewayConnector>,
    ) -> EmoResult<Arc<Self>> {
        let (command_sender, command_receiver) = mpsc::channel(COMMAND_QUEUE_CAPACITY);
        Self::assemble(
            config,
            transport,
            connector,
            command_sender,
            command_receiver,
            Duration::from_millis(10),
        )
    }

    /// Test seam: use the real command transport with an injected connector
    /// (for example an in-process loopback WebSocket).
    #[doc(hidden)]
    pub fn with_gateway_connector(
        config: WecomConfig,
        connector: Arc<dyn WecomGatewayConnector>,
    ) -> EmoResult<Arc<Self>> {
        config.validate()?;
        let (command_sender, command_receiver) = mpsc::channel(COMMAND_QUEUE_CAPACITY);
        let transport = Arc::new(GatewayTransport::new(command_sender.clone()));
        Self::assemble(
            config,
            transport,
            connector,
            command_sender,
            command_receiver,
            Duration::from_millis(10),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn assemble(
        config: WecomConfig,
        transport: Arc<dyn WecomTransport>,
        connector: Arc<dyn WecomGatewayConnector>,
        command_sender: mpsc::Sender<GatewayCommand>,
        command_receiver: mpsc::Receiver<GatewayCommand>,
        initial_backoff: Duration,
    ) -> EmoResult<Arc<Self>> {
        config.validate()?;
        let (sender, receiver) = mpsc::channel(EVENT_QUEUE_CAPACITY);
        Ok(Arc::new(Self {
            config,
            transport,
            connector,
            receiver: tokio::sync::Mutex::new(receiver),
            sender,
            _command_sender: command_sender,
            command_receiver: Arc::new(tokio::sync::Mutex::new(command_receiver)),
            connected: Arc::new(AtomicBool::new(false)),
            seen: Mutex::new(SeenIds::new()),
            replies: Mutex::new(ReplyTargets::new()),
            stop: watch::channel(false).0,
            gateway_task: tokio::sync::Mutex::new(None),
            initial_backoff,
        }))
    }

    pub fn config(&self) -> &WecomConfig {
        &self.config
    }

    /// Start the outbound long connection. The daemon calls this only after it
    /// owns the exclusive per-home lock.
    pub async fn start_gateway(&self) -> EmoResult<()> {
        let connector = Arc::clone(&self.connector);
        let sender = self.sender.clone();
        let connected = Arc::clone(&self.connected);
        let commands = Arc::clone(&self.command_receiver);
        let stop = self.stop.subscribe();
        let initial_backoff = self.initial_backoff;
        let task = tokio::spawn(async move {
            run_gateway(
                connector,
                sender,
                Arc::clone(&connected),
                commands,
                stop,
                initial_backoff,
            )
            .await;
            // The task owns the connected flag. Clear it on every exit path,
            // including an unexpected panic, so the daemon never reports a
            // dead channel as connected.
            connected.store(false, Ordering::SeqCst);
        });
        *self.gateway_task.lock().await = Some(task);
        Ok(())
    }

    /// Test/recording seam: deliver a callback as if the gateway had.
    #[doc(hidden)]
    pub fn enqueue_event(&self, req_id: &str, cmd: &str, body: Value) -> bool {
        self.sender
            .try_send(GatewayEvent {
                req_id: req_id.to_owned(),
                cmd: cmd.to_owned(),
                body,
            })
            .is_ok()
    }

    #[doc(hidden)]
    pub fn reply_target(&self, message_id: &str, conversation_id: &str) -> Option<String> {
        self.replies
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(message_id, conversation_id)
    }
}

#[async_trait]
impl EventSource for WecomChannel {
    fn id(&self) -> &str {
        "wecom"
    }

    async fn next_event(&self) -> Option<InboundMessage> {
        let mut receiver = self.receiver.lock().await;
        loop {
            let event = receiver.recv().await?;
            let Some(message) = parse_callback(&event.cmd, &event.body) else {
                continue;
            };
            let duplicate = {
                let mut seen = self
                    .seen
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                seen.insert(&message.envelope.message_id)
            };
            if let Some(count) = duplicate {
                tracing::info!(
                    message_id = %message.envelope.message_id,
                    "Seen {}× duplicate WeCom event",
                    count
                );
                continue;
            }
            if !event.req_id.is_empty() {
                self.replies
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .insert(
                        &message.envelope.message_id,
                        &event.req_id,
                        &message.envelope.conversation_id,
                    );
            }
            return Some(message);
        }
    }

    async fn shutdown(&self) {
        let _ = self.stop.send(true);
        // Signal first, then await the gateway. Abort only if it does not stop
        // within the grace period, so a cancelled connect task is never left
        // pending after shutdown returns.
        let task = self.gateway_task.lock().await.take();
        if let Some(mut task) = task
            && tokio::time::timeout(Duration::from_secs(3), &mut task)
                .await
                .is_err()
        {
            task.abort();
            let _ = task.await;
        }
        self.connected.store(false, Ordering::SeqCst);
    }
}

#[async_trait]
impl ChannelSender for WecomChannel {
    async fn send_text(
        &self,
        conversation_id: &str,
        text: &SecretBytes,
        reply_to: Option<&str>,
    ) -> EmoResult<SentRef> {
        let destination = parse_destination(conversation_id)?;
        let text = std::str::from_utf8(text.as_bytes())
            .map_err(|_| EmoError::InvalidInput("WeCom text must be UTF-8".into()))?;
        if text.is_empty() {
            return Err(EmoError::InvalidInput("WeCom text is empty".into()));
        }
        if text.len() > MAX_MARKDOWN_BYTES {
            return Err(EmoError::InvalidInput(format!(
                "WeCom markdown is limited to {MAX_MARKDOWN_BYTES} bytes"
            )));
        }
        // A passive reply is delivered to the conversation the callback came
        // from, so only use it when the caller asked for that same
        // conversation. Otherwise `reply_to` would bypass the daemon's
        // destination allowlist and the returned `SentRef`.
        let conversation_key = destination.conversation_id();
        let target = match reply_to.and_then(|message_id| {
            self.replies
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get(message_id, &conversation_key)
        }) {
            Some(req_id) => SendTarget::Reply { req_id },
            None => SendTarget::Proactive(destination),
        };
        let message_id = self.transport.send_text(target, text).await?;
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
        _file_name: &str,
        _bytes: &SecretBytes,
        _reply_to: Option<&str>,
    ) -> EmoResult<SentRef> {
        parse_destination(conversation_id)?;
        Err(EmoError::Channel(
            "WeCom intelligent-bot long connection does not support file sends in emo".into(),
        ))
    }

    async fn download_file(
        &self,
        _attachment: &AttachmentRef,
        _destination: &Path,
    ) -> EmoResult<u64> {
        Err(EmoError::Channel(
            "WeCom inbound media download is not implemented in emo".into(),
        ))
    }
}

#[async_trait]
impl Channel for WecomChannel {
    fn info(&self) -> ChannelInfo {
        ChannelInfo {
            id: self.id().into(),
            display_name: "企业微信".into(),
            connected: self.connected.load(Ordering::SeqCst),
            degraded: false,
            can_send_text: true,
            can_send_file: false,
            can_download: false,
            readiness: None,
        }
    }

    async fn connect(&self) -> EmoResult<()> {
        self.start_gateway().await
    }
}

/// Normalize one `aibot_msg_callback` body. Unknown commands, events, stream
/// refreshes, and unsupported message types are dropped rather than guessed.
pub fn parse_callback(cmd: &str, body: &Value) -> Option<InboundMessage> {
    if cmd != "aibot_msg_callback" {
        return None;
    }
    let msgtype = body.get("msgtype").and_then(Value::as_str)?;
    if matches!(msgtype, "event" | "stream") {
        return None;
    }
    let message_id = body
        .get("msgid")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())?
        .to_owned();
    let sender = body
        .pointer("/from/userid")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())?;
    let chattype = body.get("chattype").and_then(Value::as_str)?;
    // Fail closed: an unknown/unsupported conversation kind must never be
    // routed as a single chat and then sent to a user destination.
    let conversation_id = match chattype {
        "single" => format!("user:{sender}"),
        "group" => {
            let chatid = body
                .get("chatid")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())?;
            format!("group:{chatid}")
        }
        _ => return None,
    };

    let (kind, content, attachments) = match msgtype {
        "text" => {
            let content = body
                .pointer("/text/content")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if content.len() > DEFAULT_MAX_MESSAGE_BYTES {
                return None;
            }
            let kind = if content.is_empty() {
                MessageKind::Unsupported
            } else {
                MessageKind::Text
            };
            (kind, SecretBytes::from_text(content), Vec::new())
        }
        "mixed" => {
            let mut texts = Vec::new();
            let mut attachments = Vec::new();
            for item in body
                .pointer("/mixed/msg_item")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                match item.get("msgtype").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(text) = item.pointer("/text/content").and_then(Value::as_str) {
                            texts.push(text);
                        }
                    }
                    Some("image") => {
                        if let Some(attachment) =
                            media_attachment(item, "image", "image", &message_id)
                        {
                            attachments.push(attachment);
                        }
                    }
                    _ => {}
                }
            }
            let text = texts.join("\n");
            if text.len() > DEFAULT_MAX_MESSAGE_BYTES {
                return None;
            }
            let kind = if !text.is_empty() {
                MessageKind::Text
            } else if !attachments.is_empty() {
                MessageKind::Image
            } else {
                MessageKind::Unsupported
            };
            (kind, SecretBytes::from_text(text), attachments)
        }
        "image" => {
            let attachment = media_attachment(body, "image", "image", &message_id)?;
            (
                MessageKind::Image,
                SecretBytes::new(Vec::new()),
                vec![attachment],
            )
        }
        "file" => {
            let attachment = media_attachment(body, "file", "file", &message_id)?;
            (
                MessageKind::File,
                SecretBytes::new(Vec::new()),
                vec![attachment],
            )
        }
        "video" => {
            let attachment = media_attachment(body, "video", "video", &message_id)?;
            (
                MessageKind::File,
                SecretBytes::new(Vec::new()),
                vec![attachment],
            )
        }
        "voice" => {
            // The callback carries the platform speech-to-text result; the
            // encrypted audio itself is not downloadable by this adapter.
            let content = body
                .pointer("/voice/content")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if content.len() > DEFAULT_MAX_MESSAGE_BYTES {
                return None;
            }
            let kind = if content.is_empty() {
                MessageKind::Unsupported
            } else {
                MessageKind::Text
            };
            (kind, SecretBytes::from_text(content), Vec::new())
        }
        _ => return None,
    };

    let timestamp = body
        .get("create_time")
        .and_then(Value::as_i64)
        .filter(|value| *value > 0)
        .map(|seconds| seconds.saturating_mul(1_000))
        .unwrap_or_else(now_unix_ms);

    let mut envelope = Envelope::new(
        "wecom",
        conversation_id,
        message_id,
        sender,
        kind,
        content.len(),
        None,
        Vec::new(),
    );
    envelope.timestamp = timestamp;
    let inbound = InboundMessage {
        envelope,
        body: content,
        attachments,
    };
    inbound.validate().ok()?;
    Some(inbound)
}

fn media_attachment(
    value: &Value,
    member: &str,
    file_type: &str,
    message_id: &str,
) -> Option<AttachmentRef> {
    let key = format!("/{member}/url");
    let url = value
        .pointer(&key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())?;
    Some(AttachmentRef {
        file_key: url.to_owned(),
        file_name: None,
        message_id: message_id.to_owned(),
        file_type: Some(file_type.to_owned()),
    })
}
