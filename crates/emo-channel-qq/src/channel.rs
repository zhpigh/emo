use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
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

use crate::config::QqConfig;
use crate::gateway::{GatewayEvent, HttpGatewayConnector, QqGatewayConnector, run_gateway};
use crate::transport::{MAX_DOWNLOAD_BYTES, QqTransport, parse_destination};

const EVENT_QUEUE_CAPACITY: usize = 1_024;
const SEEN_CAPACITY: usize = 2_048;
const MAX_REPLY_SEQUENCE: u32 = 1_000;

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

pub struct QqChannel {
    config: QqConfig,
    transport: Arc<dyn QqTransport>,
    connector: Arc<dyn QqGatewayConnector>,
    receiver: tokio::sync::Mutex<mpsc::Receiver<GatewayEvent>>,
    sender: mpsc::Sender<GatewayEvent>,
    connected: Arc<AtomicBool>,
    seen: Mutex<SeenIds>,
    reply_seq: AtomicU32,
    stop: watch::Sender<bool>,
    gateway_task: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl QqChannel {
    pub fn new(config: QqConfig, transport: Arc<dyn QqTransport>) -> EmoResult<Arc<Self>> {
        let connector = Arc::new(HttpGatewayConnector::new(config.clone())?);
        Self::with_connector(config, transport, connector)
    }

    /// Test seam: inject a gateway connector without opening a network
    /// connection.
    #[doc(hidden)]
    pub fn with_connector(
        config: QqConfig,
        transport: Arc<dyn QqTransport>,
        connector: Arc<dyn QqGatewayConnector>,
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
            reply_seq: AtomicU32::new(0),
            stop: watch::channel(false).0,
            gateway_task: tokio::sync::Mutex::new(None),
        }))
    }

    pub fn config(&self) -> &QqConfig {
        &self.config
    }

    /// Start the WebSocket gateway. The daemon calls this only after it owns
    /// the exclusive per-home lock, so a losing second daemon cannot displace
    /// the resident connection.
    pub async fn start_gateway(&self) -> EmoResult<()> {
        let connector = Arc::clone(&self.connector);
        let sender = self.sender.clone();
        let connected = Arc::clone(&self.connected);
        let stop = self.stop.subscribe();
        let task = tokio::spawn(async move {
            run_gateway(connector, sender, connected, stop, Duration::from_secs(1)).await;
        });
        *self.gateway_task.lock().await = Some(task);
        Ok(())
    }

    /// Test/recording seam: deliver dispatch data as if the gateway had.
    #[doc(hidden)]
    pub fn enqueue_event(&self, event_type: &str, data: Value) -> bool {
        self.sender
            .try_send(GatewayEvent {
                event_type: event_type.to_owned(),
                data,
            })
            .is_ok()
    }

    fn next_reply_seq(&self) -> u32 {
        let mut current = self.reply_seq.load(Ordering::Relaxed);
        loop {
            let next = if current >= MAX_REPLY_SEQUENCE {
                1
            } else {
                current + 1
            };
            match self.reply_seq.compare_exchange_weak(
                current,
                next,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return next,
                Err(observed) => current = observed,
            }
        }
    }
}

#[async_trait]
impl EventSource for QqChannel {
    fn id(&self) -> &str {
        "qq"
    }

    async fn next_event(&self) -> Option<InboundMessage> {
        let mut receiver = self.receiver.lock().await;
        loop {
            let event = receiver.recv().await?;
            if let Some(message) = parse_event(&event.event_type, &event.data) {
                let duplicate = {
                    let mut seen = self.seen.lock().unwrap();
                    seen.insert(&message.envelope.message_id)
                };
                if let Some(count) = duplicate {
                    tracing::info!(
                        message_id = %message.envelope.message_id,
                        "Seen {}× duplicate QQ event",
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
        if let Some(task) = self.gateway_task.lock().await.take() {
            let _ = tokio::time::timeout(Duration::from_secs(3), task).await;
        }
        self.connected.store(false, Ordering::SeqCst);
    }
}

#[async_trait]
impl ChannelSender for QqChannel {
    async fn send_text(
        &self,
        conversation_id: &str,
        text: &SecretBytes,
        reply_to: Option<&str>,
    ) -> EmoResult<SentRef> {
        let destination = parse_destination(conversation_id)?;
        let text = std::str::from_utf8(text.as_bytes())
            .map_err(|_| EmoError::InvalidInput("QQ text must be UTF-8".into()))?;
        let message_id = self
            .transport
            .send_text(destination, text, reply_to, self.next_reply_seq())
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
        conversation_id: &str,
        file_name: &str,
        bytes: &SecretBytes,
        reply_to: Option<&str>,
    ) -> EmoResult<SentRef> {
        let destination = parse_destination(conversation_id)?;
        let file_name = safe_file_name(file_name);
        let message_id = self
            .transport
            .send_file(
                destination,
                &file_name,
                bytes,
                reply_to,
                self.next_reply_seq(),
            )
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
impl Channel for QqChannel {
    fn info(&self) -> ChannelInfo {
        ChannelInfo {
            id: self.id().into(),
            display_name: "QQ".into(),
            connected: self.connected.load(Ordering::SeqCst),
            can_send_text: true,
            can_send_file: true,
            can_download: true,
        }
    }

    async fn connect(&self) -> EmoResult<()> {
        self.start_gateway().await
    }
}

pub fn parse_event(event_type: &str, data: &Value) -> Option<InboundMessage> {
    // QQ documents `author.bot` on both message events. Fail closed rather
    // than ingesting traffic from another bot.
    if data.pointer("/author/bot").and_then(Value::as_bool) == Some(true) {
        return None;
    }

    let (conversation_id, sender) = match event_type {
        "C2C_MESSAGE_CREATE" => {
            let sender = data
                .pointer("/author/user_openid")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())?;
            (format!("user:{sender}"), sender)
        }
        "GROUP_AT_MESSAGE_CREATE" => {
            let sender = data
                .pointer("/author/member_openid")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())?;
            let group_openid = data
                .get("group_openid")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())?;
            (format!("group:{group_openid}"), sender)
        }
        // GROUP_MESSAGE_CREATE is intentionally not ingested: the narrowed
        // intent and group-at event keep ordinary group traffic out.
        _ => return None,
    };

    let message_id = data
        .get("id")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())?
        .to_owned();
    let content = data
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if content.len() > DEFAULT_MAX_MESSAGE_BYTES {
        return None;
    }
    let attachments = parse_attachments(data.get("attachments"), &message_id);
    let kind = if !content.is_empty() {
        MessageKind::Text
    } else if attachments.is_empty() {
        MessageKind::Unsupported
    } else if attachments.iter().all(|attachment| {
        attachment
            .file_type
            .as_deref()
            .is_some_and(|kind| kind.starts_with("image/"))
    }) {
        MessageKind::Image
    } else {
        MessageKind::File
    };
    let body = SecretBytes::from_text(content);
    let mentions = data
        .get("mentions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|mention| {
            mention
                .get("member_openid")
                .or_else(|| mention.get("id"))
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        })
        .collect();

    let timestamp = data
        .get("timestamp")
        .and_then(Value::as_str)
        .and_then(parse_rfc3339_millis)
        .unwrap_or_else(now_unix_ms);

    let mut envelope = Envelope::new(
        "qq",
        conversation_id,
        message_id,
        sender,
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

fn parse_attachments(value: Option<&Value>, message_id: &str) -> Vec<AttachmentRef> {
    value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|attachment| {
            let url = attachment
                .get("url")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())?;
            let mut reference = AttachmentRef {
                file_key: url.to_owned(),
                file_name: attachment
                    .get("filename")
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned),
                message_id: message_id.to_owned(),
                file_type: attachment
                    .get("content_type")
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned),
            };
            // Provider file names and MIME values are untrusted optional
            // metadata. Omit unusable metadata instead of dropping the whole
            // inbound message; the file key is the only required reference.
            reference.sanitize_optional_metadata();
            Some(reference)
        })
        .collect()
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

/// Parse the RFC3339 timestamp QQ puts on message events. QQ currently emits
/// `YYYY-MM-DDTHH:MM:SS[.fraction](Z|±HH:MM)`. A missing or malformed value
/// falls back to the local receipt time in [`parse_event`].
pub fn parse_rfc3339_millis(value: &str) -> Option<i64> {
    let bytes = value.as_bytes();
    if bytes.len() < 20
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || !matches!(bytes[10], b'T' | b't')
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    let year = parse_digits(bytes, 0, 4)? as i64;
    let month = parse_digits(bytes, 5, 2)? as i64;
    let day = parse_digits(bytes, 8, 2)? as i64;
    let hour = parse_digits(bytes, 11, 2)? as i64;
    let minute = parse_digits(bytes, 14, 2)? as i64;
    let second = parse_digits(bytes, 17, 2)? as i64;
    if !(1..=12).contains(&month)
        || day < 1
        || day > days_in_month(year, month)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }

    let mut index = 19;
    let mut millis = 0_i64;
    if bytes.get(index) == Some(&b'.') {
        index += 1;
        let start = index;
        while index < bytes.len() && bytes[index].is_ascii_digit() {
            index += 1;
        }
        let digits = index - start;
        if digits == 0 || digits > 9 {
            return None;
        }
        let mut fraction = 0_i64;
        for position in 0..3 {
            fraction = fraction * 10
                + if position < digits {
                    i64::from(bytes[start + position] - b'0')
                } else {
                    0
                };
        }
        millis = fraction;
    }

    let offset_seconds = match *bytes.get(index)? {
        b'Z' | b'z' => {
            index += 1;
            0
        }
        sign @ (b'+' | b'-') => {
            if index + 6 > bytes.len() || bytes[index + 3] != b':' {
                return None;
            }
            let offset_hours = parse_digits(bytes, index + 1, 2)? as i64;
            let offset_minutes = parse_digits(bytes, index + 4, 2)? as i64;
            if offset_hours > 23 || offset_minutes > 59 {
                return None;
            }
            index += 6;
            let magnitude = offset_hours * 3_600 + offset_minutes * 60;
            if sign == b'-' { -magnitude } else { magnitude }
        }
        _ => return None,
    };
    if index != bytes.len() {
        return None;
    }

    let days = days_from_civil(year, month, day);
    let seconds = days
        .checked_mul(86_400)?
        .checked_add(hour * 3_600 + minute * 60 + second.min(59) - offset_seconds)?;
    seconds.checked_mul(1_000)?.checked_add(millis)
}

fn parse_digits(bytes: &[u8], start: usize, len: usize) -> Option<u32> {
    let slice = bytes.get(start..start + len)?;
    let mut value = 0_u32;
    for byte in slice {
        if !byte.is_ascii_digit() {
            return None;
        }
        value = value * 10 + u32::from(byte - b'0');
    }
    Some(value)
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => 0,
    }
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

/// Days since 1970-01-01 for a proleptic Gregorian date.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = year - i64::from(month <= 2);
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month_prime = month + if month > 2 { -3 } else { 9 };
    let day_of_year = (153 * month_prime + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}
