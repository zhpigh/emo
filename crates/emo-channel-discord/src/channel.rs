use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use emo_core::{
    AttachmentRef, Channel, ChannelInfo, ChannelSender, DEFAULT_MAX_MESSAGE_BYTES, EmoError,
    EmoResult, Envelope, EventSource, InboundMessage, MessageKind, SecretBytes, SentRef,
};
use serde_json::Value;
use tokio::sync::{mpsc, watch};

use crate::config::DiscordConfig;
use crate::gateway::{
    DiscordGatewayConnector, EVENT_QUEUE_CAPACITY, GatewayEvent, HttpGatewayConnector, run_gateway,
};
use crate::transport::{
    DiscordTransport, HttpTransport, MAX_DISCORD_MESSAGE_CHARS, parse_destination, parse_snowflake,
};

const SEEN_CAPACITY: usize = 2_048;
const REPLY_TARGET_CAPACITY: usize = 2_048;
const DISCORD_EPOCH_MS: u64 = 1_420_070_400_000;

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

/// Identifiers only: bind a reply target to the conversation that received it.
struct ReplyTargets {
    targets: HashMap<String, String>,
    order: VecDeque<String>,
}

impl ReplyTargets {
    fn new() -> Self {
        Self {
            targets: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    fn insert(&mut self, message_id: &str, conversation_id: &str) {
        if self
            .targets
            .insert(message_id.to_owned(), conversation_id.to_owned())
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

    fn get(&self, message_id: &str, conversation_id: &str) -> Option<()> {
        (self.targets.get(message_id)? == conversation_id).then_some(())
    }
}

pub struct DiscordChannel {
    config: DiscordConfig,
    transport: Arc<dyn DiscordTransport>,
    connector: Arc<dyn DiscordGatewayConnector>,
    receiver: tokio::sync::Mutex<mpsc::Receiver<GatewayEvent>>,
    sender: mpsc::Sender<GatewayEvent>,
    connected: Arc<AtomicBool>,
    seen: Mutex<SeenIds>,
    replies: Mutex<ReplyTargets>,
    stop: watch::Sender<bool>,
    gateway_task: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
    initial_backoff: Duration,
}

impl DiscordChannel {
    /// Production constructor. No network I/O happens until `connect`, after
    /// the daemon owns its exclusive per-home lock.
    pub fn new(config: DiscordConfig) -> EmoResult<Arc<Self>> {
        Self::config_intents(config.intents())?;
        let transport = Arc::new(HttpTransport::new(config.clone())?);
        let connector = Arc::new(HttpGatewayConnector::new(config.clone()));
        Self::assemble(config, transport, connector, Duration::from_secs(1))
    }

    /// Test seam: no production config accepts an endpoint or a connector.
    #[doc(hidden)]
    pub fn with_connector(
        config: DiscordConfig,
        transport: Arc<dyn DiscordTransport>,
        connector: Arc<dyn DiscordGatewayConnector>,
    ) -> EmoResult<Arc<Self>> {
        Self::assemble(config, transport, connector, Duration::from_millis(10))
    }

    fn assemble(
        config: DiscordConfig,
        transport: Arc<dyn DiscordTransport>,
        connector: Arc<dyn DiscordGatewayConnector>,
        initial_backoff: Duration,
    ) -> EmoResult<Arc<Self>> {
        Self::config_intents(config.intents())?;
        let (sender, receiver) = mpsc::channel(EVENT_QUEUE_CAPACITY);
        Ok(Arc::new(Self {
            config,
            transport,
            connector,
            receiver: tokio::sync::Mutex::new(receiver),
            sender,
            connected: Arc::new(AtomicBool::new(false)),
            seen: Mutex::new(SeenIds::new()),
            replies: Mutex::new(ReplyTargets::new()),
            stop: watch::channel(false).0,
            gateway_task: tokio::sync::Mutex::new(None),
            initial_backoff,
        }))
    }

    fn config_intents(intents: u64) -> EmoResult<()> {
        if intents == 0 {
            return Err(EmoError::InvalidInput(
                "Discord intents must not be empty".into(),
            ));
        }
        Ok(())
    }

    pub fn config(&self) -> &DiscordConfig {
        &self.config
    }

    /// Test/recording seam: enqueue exactly as the gateway would.
    #[doc(hidden)]
    pub fn enqueue_event(&self, event_type: &str, data: Value) -> bool {
        self.sender
            .try_send(GatewayEvent {
                event_type: event_type.to_owned(),
                data,
            })
            .is_ok()
    }

    #[doc(hidden)]
    pub fn reply_target(&self, message_id: &str, conversation_id: &str) -> bool {
        self.replies
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(message_id, conversation_id)
            .is_some()
    }
}

#[async_trait]
impl EventSource for DiscordChannel {
    fn id(&self) -> &str {
        "discord"
    }

    async fn next_event(&self) -> Option<InboundMessage> {
        let mut receiver = self.receiver.lock().await;
        loop {
            let event = receiver.recv().await?;
            let Some(message) = parse_message(&event.event_type, &event.data) else {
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
                    "Seen {}× duplicate Discord event",
                    count
                );
                continue;
            }
            self.replies
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(
                    &message.envelope.message_id,
                    &message.envelope.conversation_id,
                );
            return Some(message);
        }
    }

    async fn shutdown(&self) {
        let _ = self.stop.send(true);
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
impl ChannelSender for DiscordChannel {
    async fn send_text(
        &self,
        conversation_id: &str,
        text: &SecretBytes,
        reply_to: Option<&str>,
    ) -> EmoResult<SentRef> {
        let channel_id = parse_destination(conversation_id)?;
        let text = std::str::from_utf8(text.as_bytes())
            .map_err(|_| EmoError::InvalidInput("Discord text must be UTF-8".into()))?;
        if text.is_empty() {
            return Err(EmoError::InvalidInput("Discord text is empty".into()));
        }
        if text.chars().count() > MAX_DISCORD_MESSAGE_CHARS {
            return Err(EmoError::InvalidInput(format!(
                "Discord text is limited to {MAX_DISCORD_MESSAGE_CHARS} Unicode characters"
            )));
        }
        if let Some(message_id) = reply_to {
            parse_snowflake(message_id, "reply message id")?;
            let matches = self
                .replies
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get(message_id, conversation_id)
                .is_some();
            if !matches {
                return Err(EmoError::InvalidInput(
                    "Discord reply target is unknown or belongs to another conversation".into(),
                ));
            }
        }
        let message_id = self
            .transport
            .send_text(&channel_id, text, reply_to)
            .await?;
        Ok(SentRef {
            channel: self.id().into(),
            conversation_id: conversation_id.into(),
            message_id,
            timestamp: emo_core::now_unix_ms(),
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
            "Discord file sends are not implemented in emo".into(),
        ))
    }

    async fn download_file(
        &self,
        _attachment: &AttachmentRef,
        _destination: &Path,
    ) -> EmoResult<u64> {
        Err(EmoError::Channel(
            "Discord inbound media download is not implemented in emo".into(),
        ))
    }
}

#[async_trait]
impl Channel for DiscordChannel {
    fn info(&self) -> ChannelInfo {
        ChannelInfo {
            id: self.id().into(),
            display_name: "Discord".into(),
            connected: self.connected.load(Ordering::SeqCst),
            degraded: false,
            can_send_text: true,
            can_send_file: false,
            can_download: false,
            readiness: None,
        }
    }

    async fn connect(&self) -> EmoResult<()> {
        let mut gateway_task = self.gateway_task.lock().await;
        if gateway_task
            .as_ref()
            .is_some_and(|task| !task.is_finished())
        {
            return Ok(());
        }
        let connector = Arc::clone(&self.connector);
        let sender = self.sender.clone();
        let connected = Arc::clone(&self.connected);
        let stop = self.stop.subscribe();
        let initial_backoff = self.initial_backoff;
        let task = tokio::spawn(async move {
            run_gateway(
                connector,
                sender,
                Arc::clone(&connected),
                stop,
                initial_backoff,
            )
            .await;
            connected.store(false, Ordering::SeqCst);
        });
        *gateway_task = Some(task);
        Ok(())
    }
}

/// Normalize only ordinary user-authored MESSAGE_CREATE text in guilds and DMs.
/// Bot/webhook messages, other event types, system messages, unsupported
/// content, and malformed references are dropped without being logged.
pub fn parse_message(event_type: &str, data: &Value) -> Option<InboundMessage> {
    if event_type != "MESSAGE_CREATE" {
        return None;
    }
    if data.get("webhook_id").is_some_and(|value| !value.is_null()) {
        return None;
    }
    if data.pointer("/author/bot").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    if data.get("type").and_then(Value::as_u64) != Some(0) {
        return None;
    }
    let message_id = data.get("id").and_then(Value::as_str)?;
    let message_id = parse_snowflake(message_id, "message id").ok()?;
    let channel_id = data.get("channel_id").and_then(Value::as_str)?;
    let channel_id = parse_snowflake(channel_id, "channel id").ok()?;
    let sender = data.pointer("/author/id").and_then(Value::as_str)?;
    parse_snowflake(sender, "author id").ok()?;
    let content = data.get("content").and_then(Value::as_str)?;
    if content.is_empty() || content.len() > DEFAULT_MAX_MESSAGE_BYTES {
        return None;
    }
    let reply_to = data
        .pointer("/message_reference/message_id")
        .and_then(Value::as_str)
        .and_then(|value| parse_snowflake(value, "reply message id").ok());
    let mentions = data
        .get("mentions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|mention| mention.get("id").and_then(Value::as_str))
        .filter_map(|value| parse_snowflake(value, "mention id").ok())
        .collect();
    let mut envelope = Envelope::new(
        "discord",
        format!("channel:{channel_id}"),
        message_id.clone(),
        sender,
        MessageKind::Text,
        content.len(),
        reply_to,
        mentions,
    );
    if let Ok(snowflake) = message_id.parse::<u64>() {
        envelope.timestamp = (snowflake >> 22)
            .saturating_add(DISCORD_EPOCH_MS)
            .min(i64::MAX as u64) as i64;
    }
    let inbound = InboundMessage {
        envelope,
        body: SecretBytes::from_text(content),
        attachments: Vec::new(),
    };
    inbound.validate().ok()?;
    Some(inbound)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::{
        DiscordGatewaySession, DiscordStreamEvent, GatewayConnectError, ResumeState,
    };
    use crate::transport::MAX_DISCORD_MESSAGE_CHARS;
    use serde_json::json;

    struct NoopConnector;

    #[async_trait]
    impl DiscordGatewayConnector for NoopConnector {
        async fn connect(
            &self,
            _resume: Option<&ResumeState>,
        ) -> Result<Box<dyn DiscordGatewaySession>, GatewayConnectError> {
            Err(GatewayConnectError::Recoverable(EmoError::Channel(
                "no network in tests".into(),
            )))
        }
    }

    struct RecordingTransport {
        texts: Mutex<Vec<(String, String, Option<String>)>>,
    }

    #[async_trait]
    impl DiscordTransport for RecordingTransport {
        async fn send_text(
            &self,
            channel_id: &str,
            text: &str,
            reply_to: Option<&str>,
        ) -> EmoResult<String> {
            self.texts.lock().unwrap().push((
                channel_id.into(),
                text.into(),
                reply_to.map(str::to_owned),
            ));
            Ok("999".into())
        }
    }

    fn channel() -> Arc<DiscordChannel> {
        DiscordChannel::with_connector(
            DiscordConfig::new("synthetic-discord-token-1234567890", true).unwrap(),
            Arc::new(RecordingTransport {
                texts: Mutex::new(Vec::new()),
            }),
            Arc::new(NoopConnector),
        )
        .unwrap()
    }

    fn message(id: &str, channel: &str, content: &str) -> Value {
        json!({
            "id": id,
            "channel_id": channel,
            "type": 0,
            "author": {"id": "111", "bot": false},
            "content": content,
            "message_reference": {"message_id": "900"},
            "mentions": [{"id": "222"}]
        })
    }

    #[test]
    fn normalizes_guild_and_dm_text_reply_and_metadata() {
        let inbound = parse_message("MESSAGE_CREATE", &message("123", "456", "hello")).unwrap();
        assert_eq!(inbound.envelope.conversation_id, "channel:456");
        assert_eq!(inbound.envelope.reply_to.as_deref(), Some("900"));
        assert_eq!(inbound.envelope.mentions, vec!["222"]);
        assert_eq!(inbound.body.as_bytes(), b"hello");
        assert!(inbound.envelope.sender_hash.len() == 64);
        for invalid in [
            json!({"id": "x", "channel_id": "456", "author": {"id": "111"}, "content": "hello"}),
            json!({"id": "123", "channel_id": "x", "author": {"id": "111"}, "content": "hello"}),
            json!({"id": "123", "channel_id": "456", "author": {"id": "111"}, "content": ""}),
        ] {
            assert!(parse_message("MESSAGE_CREATE", &invalid).is_none());
        }
    }

    #[test]
    fn ignores_bot_webhook_system_and_non_message_events() {
        let mut bot = message("123", "456", "hello");
        bot["author"]["bot"] = json!(true);
        assert!(parse_message("MESSAGE_CREATE", &bot).is_none());
        let mut webhook = message("123", "456", "hello");
        webhook["webhook_id"] = json!("777");
        assert!(parse_message("MESSAGE_CREATE", &webhook).is_none());
        let mut system = message("123", "456", "hello");
        system["type"] = json!(6);
        assert!(parse_message("MESSAGE_CREATE", &system).is_none());
        assert!(parse_message("MESSAGE_UPDATE", &message("123", "456", "hello")).is_none());
    }

    #[tokio::test]
    async fn deduplicates_and_binds_replies_to_the_same_conversation() {
        let channel = channel();
        channel.enqueue_event("MESSAGE_CREATE", message("123", "456", "hello"));
        channel.enqueue_event("MESSAGE_CREATE", message("123", "456", "hello"));
        assert_eq!(
            channel.next_event().await.unwrap().envelope.message_id,
            "123"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(50), channel.next_event())
                .await
                .is_err()
        );
        assert!(channel.reply_target("123", "channel:456"));
        assert!(!channel.reply_target("123", "channel:789"));
        assert!(
            channel
                .send_text("channel:456", &SecretBytes::from_text("hi"), Some("123"))
                .await
                .is_ok()
        );
        assert!(
            channel
                .send_text("channel:789", &SecretBytes::from_text("hi"), Some("123"))
                .await
                .is_err()
        );
        assert!(
            channel
                .send_text("channel:456", &SecretBytes::from_text("hi"), Some("999"))
                .await
                .is_err()
        );
        assert!(
            channel
                .send_text(
                    "channel:456",
                    &SecretBytes::from_text("x".repeat(MAX_DISCORD_MESSAGE_CHARS + 1)),
                    None
                )
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn text_limit_counts_unicode_characters_not_utf8_bytes() {
        let channel = channel();
        for text in [
            "中".repeat(1_000),
            "中".repeat(MAX_DISCORD_MESSAGE_CHARS),
            "😀".repeat(MAX_DISCORD_MESSAGE_CHARS),
        ] {
            let sent = channel
                .send_text("channel:456", &SecretBytes::from_text(text.clone()), None)
                .await
                .unwrap();
            assert_eq!(sent.size, text.len());
        }
        for text in [
            "中".repeat(MAX_DISCORD_MESSAGE_CHARS + 1),
            "😀".repeat(MAX_DISCORD_MESSAGE_CHARS + 1),
        ] {
            let error = channel
                .send_text("channel:456", &SecretBytes::from_text(text), None)
                .await
                .unwrap_err();
            assert!(error.to_string().contains("Unicode characters"));
        }
    }

    #[tokio::test]
    async fn connected_state_is_cleared_on_shutdown() {
        let channel = channel();
        channel.connected.store(true, Ordering::SeqCst);
        channel.shutdown().await;
        assert!(!channel.info().connected);
    }

    #[test]
    fn rejects_missing_non_integer_and_nonzero_message_types() {
        for invalid in [
            json!(null),
            json!("0"),
            json!(0.5),
            json!(-1),
            json!(1),
            json!(6),
            json!(true),
        ] {
            let mut value = message("123", "456", "hello");
            value["type"] = invalid.clone();
            assert!(
                parse_message("MESSAGE_CREATE", &value).is_none(),
                "accepted invalid message type {invalid}"
            );
        }
        let mut missing = message("123", "456", "hello");
        missing.as_object_mut().unwrap().remove("type");
        assert!(parse_message("MESSAGE_CREATE", &missing).is_none());
        assert!(parse_message("MESSAGE_CREATE", &message("123", "456", "hello")).is_some());
    }

    struct IdleConnector {
        sessions: Mutex<usize>,
        stopped: Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl DiscordGatewayConnector for IdleConnector {
        async fn connect(
            &self,
            _resume: Option<&ResumeState>,
        ) -> Result<Box<dyn DiscordGatewaySession>, GatewayConnectError> {
            *self.sessions.lock().unwrap() += 1;
            self.stopped.notify_one();
            Ok(Box::new(WaitingSession))
        }
    }

    struct WaitingSession;

    #[async_trait]
    impl DiscordGatewaySession for WaitingSession {
        fn session_id(&self) -> &str {
            "session"
        }

        fn last_seq(&self) -> Option<i64> {
            None
        }

        async fn next(&mut self) -> EmoResult<DiscordStreamEvent> {
            std::future::pending().await
        }
    }

    #[tokio::test]
    async fn repeated_connect_is_idempotent_and_shutdown_stops_the_gateway() {
        let connector = Arc::new(IdleConnector {
            sessions: Mutex::new(0),
            stopped: Arc::new(tokio::sync::Notify::new()),
        });
        let channel = DiscordChannel::with_connector(
            DiscordConfig::new("synthetic-discord-token-1234567890", true).unwrap(),
            Arc::new(RecordingTransport {
                texts: Mutex::new(Vec::new()),
            }),
            connector.clone(),
        )
        .unwrap();

        channel.connect().await.unwrap();
        for _ in 0..5 {
            channel.connect().await.unwrap();
        }
        tokio::time::timeout(Duration::from_secs(2), connector.stopped.notified())
            .await
            .unwrap();
        assert_eq!(*connector.sessions.lock().unwrap(), 1);
        channel.shutdown().await;
        assert!(channel.gateway_task.lock().await.is_none());
        assert!(!channel.info().connected);
    }
}
