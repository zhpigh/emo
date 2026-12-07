use std::collections::{HashSet, VecDeque};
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

use crate::auth::{EntraTokenClient, http_client};
use crate::config::TeamsConfig;
use crate::gateway::{AcsConnector, EVENT_QUEUE_CAPACITY, TeamsConnector, run_gateway};
use crate::protocol::{ActivityFrame, reference};
use crate::transport::{HttpTransport, TeamsTransport, parse_destination};

const SEEN_CAPACITY: usize = 2_048;
const MAX_MENTIONS: usize = 32;

type EventKey = (String, String);

#[derive(Default)]
struct Seen {
    keys: HashSet<EventKey>,
    order: VecDeque<EventKey>,
}

impl Seen {
    fn insert(&mut self, key: EventKey) -> bool {
        if !self.keys.insert(key.clone()) {
            return false;
        }
        self.order.push_back(key);
        if self.order.len() > SEEN_CAPACITY {
            self.keys
                .remove(&self.order.pop_front().expect("nonempty dedup queue"));
        }
        true
    }
}

pub struct TeamsChannel {
    transport: Arc<dyn TeamsTransport>,
    connector: Arc<dyn TeamsConnector>,
    receiver: tokio::sync::Mutex<mpsc::Receiver<InboundMessage>>,
    sender: mpsc::Sender<InboundMessage>,
    connected: Arc<AtomicBool>,
    seen: Mutex<Seen>,
    stop: watch::Sender<bool>,
    gateway_task: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl TeamsChannel {
    /// Construction is offline. The daemon calls `connect` after it takes the home lock.
    pub fn new(config: TeamsConfig) -> EmoResult<Arc<Self>> {
        config.validate()?;
        let client = http_client()?;
        let tokens = Arc::new(EntraTokenClient::new(config.clone(), client.clone()));
        let connector = Arc::new(AcsConnector::new(config, tokens.clone(), client.clone()));
        let transport = Arc::new(HttpTransport::new(tokens, client));
        Ok(Self::with_transport_and_connector(transport, connector))
    }

    #[doc(hidden)]
    pub fn with_transport_and_connector(
        transport: Arc<dyn TeamsTransport>,
        connector: Arc<dyn TeamsConnector>,
    ) -> Arc<Self> {
        let (sender, receiver) = mpsc::channel(EVENT_QUEUE_CAPACITY);
        Arc::new(Self {
            transport,
            connector,
            sender,
            receiver: tokio::sync::Mutex::new(receiver),
            connected: Arc::new(AtomicBool::new(false)),
            seen: Mutex::new(Seen::default()),
            stop: watch::channel(false).0,
            gateway_task: tokio::sync::Mutex::new(None),
        })
    }
}

pub(crate) fn parse_activity(frame: &ActivityFrame) -> Option<InboundMessage> {
    let payload = frame.payload()?;
    if payload.get("type")?.as_str()? != "message" {
        return None;
    }
    let service_url = payload.get("serviceUrl")?.as_str()?;
    let conversation = payload.get("conversation")?.get("id")?.as_str()?;
    let destination =
        parse_destination(&format!("{service_url}|conversation:{conversation}")).ok()?;
    let sender = payload.get("from")?.get("id")?.as_str()?;
    let message_id = payload.get("id")?.as_str()?;
    if !reference(sender, 512) || !reference(message_id, 512) {
        return None;
    }
    let text = payload.get("text")?.as_str()?;
    if text.is_empty() || text.len() > emo_core::DEFAULT_MAX_MESSAGE_BYTES {
        return None;
    }
    let reply_to = payload
        .get("replyToId")
        .and_then(Value::as_str)
        .filter(|id| reference(id, 512))
        .map(str::to_owned);
    let mentions = payload
        .get("entities")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|entity| entity.get("type").and_then(Value::as_str) == Some("mention"))
        .filter_map(|entity| entity.get("mentioned")?.get("id")?.as_str())
        .filter(|id| reference(id, 512))
        .take(MAX_MENTIONS)
        .map(str::to_owned)
        .collect();
    let envelope = Envelope::new(
        "teams",
        destination.to_string(),
        message_id,
        sender,
        MessageKind::Text,
        text.len(),
        reply_to,
        mentions,
    );
    Some(InboundMessage::new(envelope, SecretBytes::from_text(text)))
}

#[async_trait]
impl EventSource for TeamsChannel {
    fn id(&self) -> &str {
        "teams"
    }

    async fn next_event(&self) -> Option<InboundMessage> {
        let mut receiver = self.receiver.lock().await;
        while let Some(inbound) = receiver.recv().await {
            let key = (
                inbound.envelope.conversation_id.clone(),
                inbound.envelope.message_id.clone(),
            );
            if self.seen.lock().unwrap().insert(key) {
                return Some(inbound);
            }
        }
        None
    }

    async fn shutdown(&self) {
        let mut task_slot = self.gateway_task.lock().await;
        self.stop.send_replace(true);
        if let Some(mut task) = task_slot.take()
            && tokio::time::timeout(Duration::from_secs(2), &mut task)
                .await
                .is_err()
        {
            task.abort();
            let _ = task.await;
        }
        self.connected.store(false, Ordering::SeqCst);
        let mut receiver = self.receiver.lock().await;
        while receiver.try_recv().is_ok() {}
        *self.seen.lock().unwrap() = Seen::default();
    }
}

#[async_trait]
impl ChannelSender for TeamsChannel {
    async fn send_text(
        &self,
        conversation_id: &str,
        text: &SecretBytes,
        reply_to: Option<&str>,
    ) -> EmoResult<SentRef> {
        if reply_to.is_some() {
            return Err(EmoError::InvalidInput(
                "Microsoft Teams replies are unsupported".into(),
            ));
        }
        let destination = parse_destination(conversation_id)?;
        if !self.connected.load(Ordering::SeqCst) {
            return Err(EmoError::Unavailable);
        }
        let message = std::str::from_utf8(text.as_bytes())
            .map_err(|_| EmoError::InvalidInput("Teams text must be valid UTF-8".into()))?;
        let conversation_id = destination.to_string();
        let message_id = self.transport.send_text(destination, message).await?;
        Ok(SentRef {
            channel: "teams".into(),
            conversation_id,
            message_id,
            timestamp: emo_core::now_unix_ms(),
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
        Err(EmoError::Channel("Teams file sending is disabled".into()))
    }

    async fn download_file(
        &self,
        _attachment: &AttachmentRef,
        _destination: &Path,
    ) -> EmoResult<u64> {
        Err(EmoError::Channel(
            "Teams attachment download is disabled".into(),
        ))
    }
}

#[async_trait]
impl Channel for TeamsChannel {
    fn info(&self) -> ChannelInfo {
        ChannelInfo {
            id: "teams".into(),
            display_name: "Microsoft Teams".into(),
            connected: self.connected.load(Ordering::SeqCst),
            // The Teams gateway deduplicates by event key and drops repeats
            // without quarantining them, so no channel-wide work is skipped
            // and the channel is never degraded.
            degraded: false,
            can_send_text: true,
            can_send_file: false,
            can_download: false,
            // Teams reports no operational readiness marker. Connectivity is
            // the SignalR session state and nothing here is claimed to be
            // verified against a live tenant, so the marker stays unset.
            readiness: None,
        }
    }

    async fn connect(&self) -> EmoResult<()> {
        let mut task = self.gateway_task.lock().await;
        if task.is_some() {
            return Ok(());
        }
        self.stop.send_replace(false);
        *task = Some(tokio::spawn(run_gateway(
            self.connector.clone(),
            self.sender.clone(),
            self.connected.clone(),
            self.stop.subscribe(),
        )));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::{ConnectError, TeamsSocketSession};
    use crate::transport::Destination;
    use serde_json::json;
    use std::sync::atomic::AtomicUsize;

    struct CountingTransport(Arc<AtomicUsize>);

    #[async_trait]
    impl TeamsTransport for CountingTransport {
        async fn send_text(&self, _: Destination, _: &str) -> EmoResult<String> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok("unexpected-send".into())
        }
    }

    struct OfflineConnector;

    #[async_trait]
    impl TeamsConnector for OfflineConnector {
        async fn connect(
            &self,
            _: Option<&str>,
        ) -> Result<Arc<dyn TeamsSocketSession>, ConnectError> {
            panic!("reply rejection must not open a socket");
        }
    }

    #[test]
    fn message_normalization_keeps_only_validated_metadata_and_text() {
        let message = parse_activity(&ActivityFrame::new(json!({"payload":{
            "type":"message", "id":"message-1", "from":{"id":"29:sender"},
            "serviceUrl":"https://smba.trafficmanager.net/amer/", "conversation":{"id":"19:team@thread.tacv2;messageid=123"},
            "replyToId":"root", "text":"private-content", "attachments":[{"contentUrl":"https://example.invalid"}],
            "entities":[{"type":"mention","mentioned":{"id":"29:mention"}},{"type":"mention","mentioned":{"id":"unsafe/reference"}}]
        }}), None)).unwrap();
        assert!(message.body.as_bytes() == b"private-content");
        assert!(message.attachments.is_empty());
        assert!(
            message
                .envelope
                .conversation_id
                .ends_with("|conversation:19:team@thread.tacv2;messageid=123")
        );
        assert_eq!(message.envelope.reply_to.as_deref(), Some("root"));
        assert_eq!(message.envelope.mentions, ["29:mention"]);
        assert!(!format!("{message:?}").contains("private-content"));
        assert!(
            !serde_json::to_string(&message.envelope)
                .unwrap()
                .contains("private-content")
        );
    }

    #[tokio::test]
    async fn outbound_replies_are_rejected_before_transport() {
        let calls = Arc::new(AtomicUsize::new(0));
        let channel = TeamsChannel::with_transport_and_connector(
            Arc::new(CountingTransport(calls.clone())),
            Arc::new(OfflineConnector),
        );
        channel.connected.store(true, Ordering::SeqCst);

        let result = channel
            .send_text(
                "https://smba.trafficmanager.net/amer|conversation:19:test@thread.tacv2",
                &SecretBytes::from_text("fixture"),
                Some("inbound-1"),
            )
            .await;

        assert!(matches!(result, Err(EmoError::InvalidInput(_))));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn dedup_is_scoped_to_conversation_and_bounded() {
        let mut seen = Seen::default();
        assert!(seen.insert(("a".into(), "message".into())));
        assert!(!seen.insert(("a".into(), "message".into())));
        assert!(seen.insert(("b".into(), "message".into())));
        for i in 0..SEEN_CAPACITY {
            assert!(seen.insert(("c".into(), i.to_string())));
        }
        assert_eq!(seen.keys.len(), SEEN_CAPACITY);
        assert!(seen.insert(("a".into(), "message".into())));
    }
}
