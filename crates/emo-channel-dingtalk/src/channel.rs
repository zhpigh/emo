use std::collections::{HashMap, HashSet, VecDeque};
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
            if let Some(message) = parse_callback(&event.data) {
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
                return Some(message);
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
            degraded: false,
            can_send_text: true,
            can_send_file: true,
            can_download: true,
            readiness: None,
        }
    }

    async fn connect(&self) -> EmoResult<()> {
        self.start_stream().await
    }
}

pub fn parse_callback(data: &Value) -> Option<InboundMessage> {
    let message_id = data.get("msgId")?.as_str()?.to_owned();
    let conversation_type = data.get("conversationType")?.as_str()?;
    let conversation_id = data.get("conversationId")?.as_str()?;
    if conversation_id.is_empty() {
        return None;
    }
    let chatbot_user_id = data
        .get("chatbotUserId")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty());
    let sender_id = data
        .get("senderStaffId")
        .or_else(|| data.get("senderId"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())?;
    if chatbot_user_id == Some(sender_id) {
        return None;
    }

    let channel_conversation = match conversation_type {
        // One-to-one: OpenAPI sends to a staff user id, not the chat id.
        "1" => format!("user:{sender_id}"),
        // Group: OpenAPI sends to the open conversation id.
        "2" => {
            // Fail closed unless the callback proves the bot was mentioned.
            if data.get("isInAtList").and_then(Value::as_bool) != Some(true) {
                return None;
            }
            let chatbot_user_id = chatbot_user_id?;
            let at_users = data.get("atUsers").and_then(Value::as_array)?;
            if !at_users
                .iter()
                .any(|user| user.get("dingtalkId").and_then(Value::as_str) == Some(chatbot_user_id))
            {
                return None;
            }
            format!("group:{conversation_id}")
        }
        _ => return None,
    };

    let message_type = data
        .get("msgtype")
        .and_then(Value::as_str)
        .unwrap_or("unsupported");
    let (kind, body, attachments) = parse_content(data, message_type, &message_id)?;
    if body.len() > DEFAULT_MAX_MESSAGE_BYTES {
        return None;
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
        message_id,
        sender_id,
        kind,
        body.len(),
        None,
        mentions,
    );
    envelope.timestamp = timestamp;
    let inbound = InboundMessage {
        envelope,
        body,
        attachments,
    };
    inbound.validate().ok()?;
    Some(inbound)
}

fn parse_content(
    data: &Value,
    message_type: &str,
    message_id: &str,
) -> Option<(MessageKind, SecretBytes, Vec<AttachmentRef>)> {
    match message_type {
        "text" => {
            let text = data.pointer("/text/content")?.as_str()?;
            let body = SecretBytes::from_text(text);
            Some((MessageKind::Text, body, Vec::new()))
        }
        "richText" => {
            let items = data.pointer("/content/richText")?.as_array()?;
            let mut text = String::new();
            let mut attachments = Vec::new();
            for item in items {
                if let Some(value) = item.get("text").and_then(Value::as_str) {
                    text.push_str(value);
                }
                if let Some(download_code) = item.get("downloadCode").and_then(Value::as_str) {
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
            Some((kind, body, attachments))
        }
        "picture" => {
            let download_code = data.pointer("/content/downloadCode")?.as_str()?;
            Some((
                MessageKind::Image,
                SecretBytes::new(Vec::new()),
                vec![AttachmentRef {
                    file_key: download_code.to_owned(),
                    file_name: None,
                    message_id: message_id.to_owned(),
                    file_type: Some("image".into()),
                }],
            ))
        }
        "file" | "audio" | "video" => {
            let download_code = data.pointer("/content/downloadCode")?.as_str()?;
            Some((
                MessageKind::File,
                SecretBytes::new(Vec::new()),
                vec![AttachmentRef {
                    file_key: download_code.to_owned(),
                    file_name: data
                        .pointer("/content/fileName")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    message_id: message_id.to_owned(),
                    file_type: Some(message_type.into()),
                }],
            ))
        }
        _ => Some((
            MessageKind::Unsupported,
            SecretBytes::new(Vec::new()),
            Vec::new(),
        )),
    }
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
