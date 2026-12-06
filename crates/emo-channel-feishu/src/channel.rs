use std::collections::{HashSet, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use emo_core::{
    AttachmentRef, Channel, ChannelInfo, ChannelSender, DEFAULT_MAX_MESSAGE_BYTES, EmoError,
    EmoResult, Envelope, EventSource, InboundMessage, MessageKind, SecretBytes, SentRef,
    now_unix_ms,
};
use serde_json::Value;
use tokio::sync::{mpsc, watch};

use crate::config::FeishuConfig;
use crate::transport::{FeishuTransport, MAX_DOWNLOAD_BYTES};

const EVENT_QUEUE_CAPACITY: usize = 1_024;
const SEEN_CAPACITY: usize = 2_048;

struct SeenIds {
    ids: HashSet<String>,
    order: VecDeque<String>,
    repeats: std::collections::HashMap<String, usize>,
}

impl SeenIds {
    fn new() -> Self {
        Self {
            ids: HashSet::new(),
            order: VecDeque::new(),
            repeats: std::collections::HashMap::new(),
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

struct EventHandler {
    sender: mpsc::Sender<feishu_ws::Event>,
    connected: Arc<AtomicBool>,
}

impl feishu_ws::Handler for EventHandler {
    fn on_event(&self, event: feishu_ws::Event) {
        // Feishu requires an ack within 3 seconds and redelivers otherwise.
        // Parsing, policy, persistence, and subscribers all happen after this
        // handoff. A full queue drops the event rather than delaying the ack;
        // the bounded queue keeps a hostile sender from consuming memory.
        if self.sender.try_send(event).is_err() {
            tracing::warn!("Feishu event queue is full; dropped event before ack");
        }
    }

    fn on_state(&self, state: feishu_ws::State) {
        match state {
            feishu_ws::State::Connected => self.connected.store(true, Ordering::SeqCst),
            feishu_ws::State::Connecting | feishu_ws::State::Disconnected(_) => {
                self.connected.store(false, Ordering::SeqCst);
            }
        }
        if let feishu_ws::State::Disconnected(reason) = state {
            tracing::warn!(reason = %reason, "Feishu long connection disconnected");
        }
    }
}

pub struct FeishuChannel {
    config: FeishuConfig,
    transport: Arc<dyn FeishuTransport>,
    receiver: tokio::sync::Mutex<mpsc::Receiver<feishu_ws::Event>>,
    sender: mpsc::Sender<feishu_ws::Event>,
    connected: Arc<AtomicBool>,
    bot_id: tokio::sync::Mutex<Option<Option<String>>>,
    seen: Mutex<SeenIds>,
    stop: watch::Sender<bool>,
    websocket_task: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl FeishuChannel {
    pub fn new(config: FeishuConfig, transport: Arc<dyn FeishuTransport>) -> EmoResult<Arc<Self>> {
        config.validate()?;
        let (sender, receiver) = mpsc::channel(EVENT_QUEUE_CAPACITY);
        Ok(Arc::new(Self {
            config,
            transport,
            receiver: tokio::sync::Mutex::new(receiver),
            sender,
            connected: Arc::new(AtomicBool::new(false)),
            bot_id: tokio::sync::Mutex::new(None),
            seen: Mutex::new(SeenIds::new()),
            stop: watch::channel(false).0,
            websocket_task: tokio::sync::Mutex::new(None),
        }))
    }

    /// Connect to Feishu's long-connection endpoint. The returned channel owns
    /// the reconnecting task until [`EventSource::shutdown`] is called.
    pub async fn start_websocket(&self) -> EmoResult<()> {
        let client = feishu_ws::Client::new(self.config.websocket_config())
            .map_err(|_| EmoError::Channel("could not initialize Feishu WebSocket".into()))?;
        let handler = EventHandler {
            sender: self.sender.clone(),
            connected: Arc::clone(&self.connected),
        };
        let mut stop = self.stop.subscribe();
        let connected = Arc::clone(&self.connected);
        let task = tokio::spawn(async move {
            let shutdown = async move {
                while stop.changed().await.is_ok() {
                    if *stop.borrow() {
                        break;
                    }
                }
            };
            if let Err(error) = client.run(&handler, shutdown).await {
                tracing::error!(error = %error, "Feishu long connection stopped");
            }
            connected.store(false, Ordering::SeqCst);
        });
        *self.websocket_task.lock().await = Some(task);
        Ok(())
    }

    /// Test/recording seam: deliver an event as if the WebSocket transport had.
    #[doc(hidden)]
    pub fn enqueue_event(&self, payload: Value) -> bool {
        self.sender
            .try_send(feishu_ws::Event {
                message_id: String::new(),
                trace_id: String::new(),
                payload,
            })
            .is_ok()
    }

    async fn bot_open_id(&self) -> Option<String> {
        if let Some(value) = self.config.bot_open_id() {
            return Some(value.to_owned());
        }
        let mut cache = self.bot_id.lock().await;
        if let Some(value) = cache.as_ref() {
            return value.clone();
        }
        let fetched = self.transport.bot_open_id().await.ok().flatten();
        *cache = Some(fetched.clone());
        fetched
    }
}

#[async_trait]
impl EventSource for FeishuChannel {
    fn id(&self) -> &str {
        "feishu"
    }

    async fn next_event(&self) -> Option<InboundMessage> {
        let mut receiver = self.receiver.lock().await;
        loop {
            let event = receiver.recv().await?;
            let is_group = event
                .payload
                .pointer("/event/message/chat_type")
                .and_then(Value::as_str)
                == Some("group");
            let bot_open_id = if is_group {
                self.bot_open_id().await
            } else {
                None
            };
            if let Some(message) = parse_event(&event.payload, bot_open_id.as_deref()) {
                let duplicate = {
                    let mut seen = self.seen.lock().unwrap();
                    seen.insert(&message.envelope.message_id)
                };
                if let Some(count) = duplicate {
                    tracing::info!(
                        message_id = %message.envelope.message_id,
                        "Seen {}× duplicate Feishu event",
                        count
                    );
                    continue;
                }
                return Some(message);
            }
        }
    }

    async fn shutdown(&self) {
        let _ = self.stop.send(true);
        if let Some(task) = self.websocket_task.lock().await.take() {
            let _ = tokio::time::timeout(std::time::Duration::from_secs(3), task).await;
        }
        self.connected.store(false, Ordering::SeqCst);
    }
}

#[async_trait]
impl ChannelSender for FeishuChannel {
    async fn send_text(
        &self,
        conversation_id: &str,
        text: &SecretBytes,
        _reply_to: Option<&str>,
    ) -> EmoResult<SentRef> {
        let text = std::str::from_utf8(text.as_bytes())
            .map_err(|_| EmoError::InvalidInput("Feishu text must be UTF-8".into()))?;
        let message_id = self.transport.send_text(conversation_id, text).await?;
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
        let file_name = safe_file_name(file_name);
        let message_id = self
            .transport
            .send_file(conversation_id, &file_name, bytes)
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
        let resource_type = attachment.file_type.as_deref().unwrap_or("file");
        let bytes = self
            .transport
            .download_resource(&attachment.message_id, &attachment.file_key, resource_type)
            .await?;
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
impl Channel for FeishuChannel {
    fn info(&self) -> ChannelInfo {
        ChannelInfo {
            id: self.id().into(),
            display_name: "Feishu / Lark".into(),
            connected: self.connected.load(Ordering::SeqCst),
            can_send_text: true,
            can_send_file: true,
            can_download: true,
        }
    }

    async fn connect(&self) -> EmoResult<()> {
        self.start_websocket().await
    }
}

pub fn parse_event(payload: &Value, bot_open_id: Option<&str>) -> Option<InboundMessage> {
    if payload
        .pointer("/header/event_type")
        .and_then(Value::as_str)
        != Some("im.message.receive_v1")
    {
        return None;
    }
    let event = payload.get("event")?;
    let sender_type = event
        .pointer("/sender/sender_type")
        .and_then(Value::as_str)
        .unwrap_or("user");
    if sender_type != "user" {
        return None;
    }
    let message = event.get("message")?;
    let chat_type = message.get("chat_type").and_then(Value::as_str)?;
    if chat_type != "p2p" && chat_type != "group" {
        return None;
    }
    let mentions = message
        .get("mentions")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if chat_type == "group" {
        // Fail closed: receiving a group message without proof that the bot was
        // mentioned would ingest unrelated traffic.
        let bot_open_id = bot_open_id?;
        if !mentions.iter().any(|mention| {
            mention.pointer("/id/open_id").and_then(Value::as_str) == Some(bot_open_id)
        }) {
            return None;
        }
    }

    let message_id = message.get("message_id")?.as_str()?.to_owned();
    let chat_id = message.get("chat_id")?.as_str()?.to_owned();
    let message_type = message
        .get("message_type")
        .and_then(Value::as_str)
        .unwrap_or("unsupported");
    let content = message
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if content.len() > DEFAULT_MAX_MESSAGE_BYTES {
        return None;
    }
    let content_json: Value = serde_json::from_str(content).ok()?;

    let sender = event
        .pointer("/sender/sender_id/open_id")
        .or_else(|| event.pointer("/sender/sender_id/user_id"))
        .or_else(|| event.pointer("/sender/sender_id/union_id"))
        .and_then(Value::as_str)
        .unwrap_or("unknown-sender");

    let (kind, body, attachments) = match message_type {
        "text" => {
            let text = content_json.get("text").and_then(Value::as_str)?;
            let body = SecretBytes::from_text(text);
            (MessageKind::Text, body, Vec::new())
        }
        "file" => {
            // An empty key cannot address a downloadable resource. The
            // message still belongs to the conversation, so it is delivered
            // without the unusable attachment instead of being dropped.
            let attachments = content_json
                .get("file_key")
                .and_then(Value::as_str)
                .filter(|key| !key.is_empty())
                .map(|file_key| {
                    vec![AttachmentRef {
                        file_key: file_key.to_owned(),
                        file_name: content_json
                            .get("file_name")
                            .and_then(Value::as_str)
                            .map(str::to_owned),
                        message_id: message_id.clone(),
                        file_type: Some("file".into()),
                    }]
                })
                .unwrap_or_default();
            (MessageKind::File, SecretBytes::new(Vec::new()), attachments)
        }
        "image" => {
            let attachments = content_json
                .get("image_key")
                .and_then(Value::as_str)
                .filter(|key| !key.is_empty())
                .map(|file_key| {
                    vec![AttachmentRef {
                        file_key: file_key.to_owned(),
                        file_name: None,
                        message_id: message_id.clone(),
                        file_type: Some("image".into()),
                    }]
                })
                .unwrap_or_default();
            (
                MessageKind::Image,
                SecretBytes::new(Vec::new()),
                attachments,
            )
        }
        _ => (
            MessageKind::Unsupported,
            SecretBytes::new(Vec::new()),
            Vec::new(),
        ),
    };

    let timestamp = message
        .get("create_time")
        .and_then(|value| {
            value
                .as_str()
                .and_then(|text| text.parse::<i64>().ok())
                .or_else(|| value.as_i64())
        })
        .unwrap_or_else(now_unix_ms);
    let reply_to = message
        .get("parent_id")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .or_else(|| {
            message
                .get("root_id")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
        })
        .map(str::to_owned);
    let mention_ids = mentions
        .iter()
        .filter_map(|mention| {
            mention
                .pointer("/id/open_id")
                .or_else(|| mention.pointer("/id/user_id"))
                .or_else(|| mention.pointer("/id/union_id"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .collect();

    let mut envelope = Envelope::new(
        "feishu",
        chat_id,
        message_id,
        sender,
        kind,
        body.len(),
        reply_to,
        mention_ids,
    );
    envelope.timestamp = timestamp;
    let mut inbound = InboundMessage {
        envelope,
        body,
        attachments,
    };
    for attachment in &mut inbound.attachments {
        attachment.sanitize_optional_metadata();
    }
    inbound.validate().ok()?;
    Some(inbound)
}

fn safe_file_name(name: &str) -> String {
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
