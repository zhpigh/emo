use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use emo_core::{
    AttachmentRef, Channel, ChannelInfo, ChannelSender, EmoError, EmoResult, Envelope, EventSource,
    InboundMessage, MessageKind, SecretBytes, SentRef,
};
use serde_json::Value;
use tokio::sync::{mpsc, watch};

use crate::config::SlackConfig;
use crate::gateway::{
    AppsNetConnector, EVENT_QUEUE_CAPACITY, SlackConnector, SlackFrame, run_gateway,
};
use crate::transport::{HttpTransport, SlackTransport, parse_destination};

const SEEN_CAPACITY: usize = 2_048;
const REPLY_CAPACITY: usize = 2_048;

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
        if self.order.len() > SEEN_CAPACITY {
            self.ids.remove(&self.order.pop_front().unwrap());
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
        if self.order.len() > REPLY_CAPACITY {
            self.targets.remove(&self.order.pop_front().unwrap());
        }
    }

    fn get(&self, event_id: &str, conversation: &str) -> Option<&str> {
        let (recorded_conversation, ts) = self.targets.get(event_id)?;
        (recorded_conversation == conversation).then_some(ts.as_str())
    }
}

pub struct SlackChannel {
    config: SlackConfig,
    transport: Arc<dyn SlackTransport>,
    connector: Arc<dyn SlackConnector>,
    receiver: tokio::sync::Mutex<mpsc::Receiver<SlackFrame>>,
    sender: mpsc::Sender<SlackFrame>,
    connected: Arc<AtomicBool>,
    seen: Mutex<BoundedIds>,
    replies: Mutex<ReplyTargets>,
    stop: watch::Sender<bool>,
    gateway_task: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
    initial_backoff: Duration,
}

impl SlackChannel {
    /// Construction performs no network I/O; the daemon calls `connect` only
    /// after acquiring its exclusive per-home lock.
    pub fn new(config: SlackConfig) -> EmoResult<Arc<Self>> {
        config.validate()?;
        let transport = Arc::new(HttpTransport::new(config.clone())?);
        let connector = Arc::new(AppsNetConnector::new(config.clone())?);
        Self::assemble(config, transport, connector, Duration::from_secs(1))
    }

    #[doc(hidden)]
    pub fn with_transport_and_connector(
        config: SlackConfig,
        transport: Arc<dyn SlackTransport>,
        connector: Arc<dyn SlackConnector>,
    ) -> EmoResult<Arc<Self>> {
        Self::assemble(config, transport, connector, Duration::from_millis(10))
    }

    fn assemble(
        config: SlackConfig,
        transport: Arc<dyn SlackTransport>,
        connector: Arc<dyn SlackConnector>,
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
            connected: Arc::new(AtomicBool::new(false)),
            seen: Mutex::new(BoundedIds::new()),
            replies: Mutex::new(ReplyTargets::new()),
            stop: watch::channel(false).0,
            gateway_task: tokio::sync::Mutex::new(None),
            initial_backoff,
        }))
    }

    pub fn config(&self) -> &SlackConfig {
        &self.config
    }

    /// Test seam: inject a gateway frame without any socket.
    #[doc(hidden)]
    pub fn enqueue_event(&self, frame: SlackFrame) -> bool {
        self.sender.try_send(frame).is_ok()
    }

    #[doc(hidden)]
    pub fn reply_target(&self, event_id: &str, conversation: &str) -> Option<String> {
        self.replies
            .lock()
            .unwrap()
            .get(event_id, conversation)
            .map(str::to_owned)
    }
}

#[async_trait]
impl EventSource for SlackChannel {
    fn id(&self) -> &str {
        "slack"
    }

    async fn next_event(&self) -> Option<InboundMessage> {
        let mut receiver = self.receiver.lock().await;
        loop {
            let frame = receiver.recv().await?;
            let Some(message) = parse_frame(&frame) else {
                continue;
            };
            if self
                .seen
                .lock()
                .unwrap()
                .insert(&message.envelope.message_id)
            {
                continue;
            }
            let mut replies = self.replies.lock().unwrap();
            replies.insert(
                &message.envelope.message_id,
                &message.envelope.conversation_id,
                message.envelope.reply_to.as_deref().unwrap_or(""),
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
impl ChannelSender for SlackChannel {
    async fn send_text(
        &self,
        conversation_id: &str,
        text: &SecretBytes,
        reply_to: Option<&str>,
    ) -> EmoResult<SentRef> {
        let destination = parse_destination(conversation_id)?;
        let text = std::str::from_utf8(text.as_bytes())
            .map_err(|_| EmoError::InvalidInput("Slack text must be UTF-8".into()))?;
        let thread_ts = match reply_to {
            Some(reference) => {
                let ts = self
                    .replies
                    .lock()
                    .unwrap()
                    .get(reference, conversation_id)
                    .map(str::to_owned)
                    .unwrap_or_else(|| reference.to_owned());
                if !valid_ts(&ts) {
                    return Err(EmoError::InvalidInput(
                        "Slack reply_to must be a known event ID or timestamp".into(),
                    ));
                }
                Some(ts)
            }
            None => None,
        };
        let message_id = self
            .transport
            .send_text(destination, text, thread_ts.as_deref())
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
            "Slack file sends are not implemented in emo".into(),
        ))
    }

    async fn download_file(
        &self,
        _attachment: &AttachmentRef,
        _destination: &Path,
    ) -> EmoResult<u64> {
        Err(EmoError::Channel(
            "Slack inbound media download is not implemented in emo".into(),
        ))
    }
}

#[async_trait]
impl Channel for SlackChannel {
    fn info(&self) -> ChannelInfo {
        ChannelInfo {
            id: self.id().into(),
            display_name: "Slack".into(),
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

/// Accept only text-bearing Slack message events. No personal history, bot,
/// edit, deletion, file-only, or unknown subtype is converted to an inbound
/// message. Bodies remain in memory only.
pub fn parse_event(frame: &Value) -> Option<InboundMessage> {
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
    let text = event.get("text").and_then(Value::as_str)?;
    if text.is_empty() || text.len() > emo_core::DEFAULT_MAX_MESSAGE_BYTES {
        return None;
    }
    let user = event.get("user").and_then(Value::as_str)?;
    let slack_channel = event.get("channel").and_then(Value::as_str)?;
    let ts = event.get("ts").and_then(Value::as_str)?;
    if !valid_id(user) || !valid_id(slack_channel) || !valid_ts(ts) {
        return None;
    }
    if event
        .get("thread_ts")
        .is_some_and(|ts| !ts.as_str().is_some_and(valid_ts))
    {
        return None;
    }
    let conversation_id = if slack_channel.starts_with('D') {
        format!("dm:{slack_channel}")
    } else {
        format!("channel:{slack_channel}")
    };
    let mentions = extract_mentions(text);
    let text = decode_entities(text);
    Some(InboundMessage::new(
        Envelope::new(
            "slack",
            conversation_id,
            event_id,
            user,
            MessageKind::Text,
            text.len(),
            Some(
                event
                    .get("thread_ts")
                    .and_then(Value::as_str)
                    .unwrap_or(ts)
                    .to_owned(),
            ),
            mentions,
        ),
        SecretBytes::from_text(text),
    ))
}

fn parse_frame(frame: &SlackFrame) -> Option<InboundMessage> {
    parse_event(&frame.0)
}

fn extract_mentions(text: &str) -> Vec<String> {
    let mut mentions = Vec::new();
    let mut remaining = text;
    while let Some(start) = remaining.find("<@") {
        let after_prefix = &remaining[start + 2..];
        let Some(end) = after_prefix.find('>') else {
            break;
        };
        let id = &after_prefix[..end];
        if valid_id(id) {
            mentions.push(id.to_owned());
        }
        remaining = &after_prefix[end + 1..];
    }
    mentions
}

fn decode_entities(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

fn valid_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 256
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub(crate) fn valid_ts(ts: &str) -> bool {
    !ts.is_empty()
        && ts.len() <= 32
        && ts.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        && ts.bytes().any(|b| b.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::Destination;
    use serde_json::json;

    fn fixture() -> Value {
        json!({
            "type": "events_api",
            "envelope_id": "env-1",
            "payload": {
                "event_id": "Ev123",
                "event": {
                    "type": "app_mention", "user": "U123", "channel": "C123",
                    "ts": "1710000000.123456", "text": "<@U456> hi &lt;there&gt; &amp; welcome"
                }
            }
        })
    }

    #[test]
    fn normalizes_channel_text_mentions_and_threads() {
        let mut frame = fixture();
        frame["payload"]["event"]["thread_ts"] = json!("1700000000.000001");
        let message = parse_event(&frame).unwrap();
        message.validate().unwrap();
        let envelope = &message.envelope;
        assert_eq!(envelope.conversation_id, "channel:C123");
        assert_eq!(envelope.message_id, "Ev123");
        assert_eq!(envelope.reply_to.as_deref(), Some("1700000000.000001"));
        assert_eq!(envelope.mentions, ["U456"]);
        assert_eq!(message.body.as_bytes(), b"<@U456> hi <there> & welcome");
    }

    #[test]
    fn normalizes_dm_and_rejects_bots_malformed_and_unknown_events() {
        let mut frame = fixture();
        frame["payload"]["event"]["channel"] = json!("D123");
        let message = parse_event(&frame).unwrap();
        assert_eq!(message.envelope.conversation_id, "dm:D123");
        for event in [
            json!({"type":"message","user":"U1","channel":"C1","ts":"1.2","text":"x","bot_id":"B1"}),
            json!({"type":"message","user":"U1","channel":"C1","ts":"1.2","text":"x","subtype":"message_changed"}),
            json!({"type":"reaction_added","user":"U1","channel":"C1","ts":"1.2"}),
            json!({"type":"message","user":"U1","channel":"C1","ts":"bad","text":"x"}),
        ] {
            let mut value = fixture();
            value["payload"]["event"] = event;
            assert!(parse_event(&value).is_none());
        }
        let mut value = fixture();
        value["envelope_id"] = json!("bad\nid");
        assert!(parse_event(&value).is_none());
    }

    #[test]
    fn extracts_mentions_at_punctuation_boundaries_and_rejects_malformed_ids() {
        for (text, expected) in [
            ("hello <@U456>!", vec!["U456"]),
            ("<@U456>,", vec!["U456"]),
            ("<@U456>! <@U789>?", vec!["U456", "U789"]),
            ("<@U456|display> <@bad id> <@U789", vec![]),
        ] {
            let mut frame = fixture();
            frame["payload"]["event"]["text"] = json!(text);
            assert_eq!(parse_event(&frame).unwrap().envelope.mentions, expected);
        }
    }

    struct MockTransport {
        calls: Mutex<Vec<(String, String, Option<String>)>>,
        fail: bool,
    }

    #[async_trait]
    impl SlackTransport for MockTransport {
        async fn send_text(
            &self,
            destination: Destination,
            text: &str,
            thread_ts: Option<&str>,
        ) -> EmoResult<String> {
            self.calls.lock().unwrap().push((
                destination.as_slack_id().into(),
                text.into(),
                thread_ts.map(str::to_owned),
            ));
            if self.fail {
                Err(EmoError::Channel("mock failure".into()))
            } else {
                Ok("1710000001.000001".into())
            }
        }
    }

    struct NoConnector;
    #[async_trait]
    impl SlackConnector for NoConnector {
        async fn open_url(&self) -> EmoResult<String> {
            panic!("construction and send must not connect")
        }
    }

    fn make_channel(fail: bool) -> (Arc<SlackChannel>, Arc<MockTransport>) {
        let transport = Arc::new(MockTransport {
            calls: Mutex::new(Vec::new()),
            fail,
        });
        let config = SlackConfig::new("xapp-test", "xoxb-test");
        let channel = SlackChannel::with_transport_and_connector(
            config,
            transport.clone(),
            Arc::new(NoConnector),
        )
        .unwrap();
        (channel, transport)
    }

    struct WaitingConnector;

    #[async_trait]
    impl SlackConnector for WaitingConnector {
        async fn open_url(&self) -> EmoResult<String> {
            std::future::pending().await
        }
    }

    #[tokio::test]
    async fn repeated_connect_is_idempotent_and_shutdown_stops_the_gateway() {
        let channel = SlackChannel::with_transport_and_connector(
            SlackConfig::new("xapp-test", "xoxb-test"),
            Arc::new(MockTransport {
                calls: Mutex::new(Vec::new()),
                fail: false,
            }),
            Arc::new(WaitingConnector),
        )
        .unwrap();

        channel.connect().await.unwrap();
        let original_task = channel.gateway_task.lock().await.as_ref().unwrap().id();
        for _ in 0..5 {
            channel.connect().await.unwrap();
        }
        assert_eq!(
            channel.gateway_task.lock().await.as_ref().unwrap().id(),
            original_task,
            "repeated connect calls must not replace the owned gateway task"
        );
        channel.shutdown().await;
        assert!(channel.gateway_task.lock().await.is_none());
        assert!(!channel.info().connected);
    }

    #[tokio::test]
    async fn construction_is_offline_and_send_finishes_only_on_success() {
        let (channel, transport) = make_channel(false);
        assert!(!channel.info().connected);
        let sent = channel
            .send_text("channel:C123", &SecretBytes::from_text("hello"), None)
            .await
            .unwrap();
        assert_eq!(sent.message_id, "1710000001.000001");
        assert_eq!(transport.calls.lock().unwrap()[0].1, "hello");
        assert!(
            channel
                .send_text("channel:C123", &SecretBytes::from_text("hello"), None)
                .await
                .is_ok()
        );
        let (failing, _) = make_channel(true);
        assert!(
            failing
                .send_text("channel:C123", &SecretBytes::from_text("hello"), None)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn inbound_app_dm_id_is_used_for_direct_and_threaded_replies() {
        let (channel, transport) = make_channel(false);
        let mut frame = fixture();
        frame["payload"]["event"]["channel"] = json!("D123");
        frame["payload"]["event"]["thread_ts"] = json!("1700000000.000001");
        assert!(channel.enqueue_event(SlackFrame(frame)));
        let message = channel.next_event().await.unwrap();
        assert_eq!(message.envelope.conversation_id, "dm:D123");

        channel
            .send_text("dm:D123", &SecretBytes::from_text("direct reply"), None)
            .await
            .unwrap();
        channel
            .send_text(
                "dm:D123",
                &SecretBytes::from_text("threaded reply"),
                Some("Ev123"),
            )
            .await
            .unwrap();
        let calls = transport.calls.lock().unwrap();
        assert_eq!(calls[0].0, "D123");
        assert_eq!(calls[0].2, None);
        assert_eq!(calls[1].0, "D123");
        assert_eq!(calls[1].2.as_deref(), Some("1700000000.000001"));
    }

    #[tokio::test]
    async fn deduplicates_and_maps_replies_to_the_same_conversation() {
        let (channel, transport) = make_channel(false);
        assert!(channel.enqueue_event(SlackFrame(fixture())));
        assert!(channel.enqueue_event(SlackFrame(fixture())));
        let message = channel.next_event().await.unwrap();
        assert_eq!(message.envelope.message_id, "Ev123");
        assert!(
            tokio::time::timeout(Duration::from_millis(30), channel.next_event())
                .await
                .is_err()
        );
        channel
            .send_text(
                "channel:C123",
                &SecretBytes::from_text("reply"),
                Some("Ev123"),
            )
            .await
            .unwrap();
        assert_eq!(
            transport.calls.lock().unwrap()[0].2.as_deref(),
            Some("1710000000.123456")
        );
        assert!(
            channel
                .send_text(
                    "channel:C999",
                    &SecretBytes::from_text("reply"),
                    Some("Ev123")
                )
                .await
                .is_err()
        );
        assert!(
            channel
                .send_text(
                    "channel:C123",
                    &SecretBytes::from_text("reply"),
                    Some("bad")
                )
                .await
                .is_err()
        );
    }
}
