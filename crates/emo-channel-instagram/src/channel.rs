use std::path::Path;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use emo_core::{
    AttachmentRef, Channel, ChannelInfo, ChannelSender, EmoError, EmoResult, EventSource,
    InboundAcceptance, InboundMessage, InboundOffer, SecretBytes, SentRef, now_unix_ms,
};
use futures_channel::oneshot;
use serde::Serialize;
use tokio::sync::{mpsc, watch};
use zeroize::Zeroizing;

use crate::config::{InstagramConfig, normalize_recipient_id};
use crate::inbound::{InstagramInboundState, RawReply};
use crate::transport::{HttpTransport, InstagramTransport, MAX_TEXT_BYTES, attachment_metadata};

pub const INBOUND_BLOCKER: &str =
    "Instagram inbound is disabled; explicit private-ingress configuration is required";
pub const INGRESS_BLOCKER: &str = "Instagram inbound owner-controlled ingress is not attested; webhook delivery remains fail-closed";
pub const ATTACHMENT_DOWNLOAD_BLOCKER: &str =
    "Instagram attachment downloads remain unsupported; receive exposes opaque metadata only";

/// Local readiness facts. `live_authorization_verified` is always false because
/// configuration and hermetic tests cannot prove Meta authorization.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub struct InstagramReadiness {
    pub configuration_valid: bool,
    pub send_authorized: bool,
    pub outbound_text_supported: bool,
    pub outbound_reply_supported: bool,
    pub outbound_attachment_supported: bool,
    pub inbound_supported: bool,
    pub inbound_ready: bool,
    pub inbound_attachment_metadata_supported: bool,
    pub live_authorization_verified: bool,
    pub inbound_blocker: &'static str,
    pub attachment_download_blocker: &'static str,
}

struct QueuedInbound {
    message: InboundMessage,
    completion: oneshot::Sender<InboundAcceptance>,
    reply: Option<RawReply>,
}

struct PendingAcceptance {
    completion: oneshot::Sender<InboundAcceptance>,
    reply: Option<RawReply>,
}

pub struct InstagramChannel {
    pub(crate) config: InstagramConfig,
    pub(crate) inbound_state: Arc<InstagramInboundState>,
    transport: Arc<dyn InstagramTransport>,
    inbound_tx: mpsc::Sender<QueuedInbound>,
    inbound_rx: tokio::sync::Mutex<Option<mpsc::Receiver<QueuedInbound>>>,
    shutdown_tx: watch::Sender<bool>,
    shutdown_rx: Mutex<watch::Receiver<bool>>,
    acceptance: Mutex<std::collections::VecDeque<PendingAcceptance>>,
}

impl InstagramChannel {
    pub fn new(config: InstagramConfig) -> Result<Arc<Self>, EmoError> {
        let transport = Arc::new(HttpTransport::new(config.clone())?);
        Self::with_transport(config, transport)
    }

    /// Offline construction seam for hermetic tests. No request is made.
    pub fn with_transport(
        config: InstagramConfig,
        transport: Arc<dyn InstagramTransport>,
    ) -> Result<Arc<Self>, EmoError> {
        config.validate()?;
        let queue_capacity = config
            .inbound()
            .map(|inbound| inbound.queue_capacity())
            .unwrap_or(1);
        let reply_capacity = config
            .inbound()
            .map(|inbound| {
                // The reply cache holds the raw mappings staged by one signed
                // provider batch. Its capacity is independent of the dedupe
                // capacity so a small dedupe window cannot evict a mapping
                // that a single batch staged.
                inbound
                    .dedup_capacity()
                    .max(crate::config::MAX_EVENTS_PER_REQUEST)
            })
            .unwrap_or(1);
        let reply_ttl = config
            .inbound()
            .map(|inbound| inbound.dedup_ttl())
            .unwrap_or(crate::config::DEFAULT_DEDUP_TTL);
        let (inbound_tx, inbound_rx) = mpsc::channel(queue_capacity);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        Ok(Arc::new(Self {
            config,
            inbound_state: Arc::new(InstagramInboundState::new(reply_capacity, reply_ttl)),
            transport,
            inbound_tx,
            inbound_rx: tokio::sync::Mutex::new(Some(inbound_rx)),
            shutdown_tx,
            shutdown_rx: Mutex::new(shutdown_rx),
            acceptance: Mutex::new(std::collections::VecDeque::new()),
        }))
    }

    pub fn config(&self) -> &InstagramConfig {
        &self.config
    }

    pub fn readiness(&self) -> InstagramReadiness {
        let inbound = self.config.inbound();
        let inbound_ready = inbound.is_some_and(|inbound| inbound.ingress_configured());
        InstagramReadiness {
            configuration_valid: true,
            send_authorized: self.config.send_authorized(),
            outbound_text_supported: self.config.send_authorized(),
            outbound_reply_supported: self.config.send_authorized() && inbound_ready,
            outbound_attachment_supported: self.config.send_authorized()
                && self.config.attachment_send_authorized(),
            inbound_supported: inbound.is_some(),
            inbound_ready,
            inbound_attachment_metadata_supported: inbound_ready
                && inbound.is_some_and(|inbound| inbound.attachment_receive_authorized()),
            live_authorization_verified: false,
            inbound_blocker: if inbound.is_none() {
                INBOUND_BLOCKER
            } else if !inbound_ready {
                INGRESS_BLOCKER
            } else {
                ""
            },
            attachment_download_blocker: ATTACHMENT_DOWNLOAD_BLOCKER,
        }
    }

    fn accepted_reply_mid(
        &self,
        recipient_id: &str,
        reply_to: Option<&str>,
    ) -> EmoResult<Option<Zeroizing<String>>> {
        let Some(reply_to) = reply_to else {
            return Ok(None);
        };
        if self.config.inbound().is_none() {
            return Err(EmoError::InvalidInput(
                "Instagram reply references require inbound to be explicitly enabled".into(),
            ));
        }
        self.inbound_state
            .resolve_reply(reply_to, recipient_id)
            .map(|reply| Some(reply.message_id))
            .ok_or_else(|| {
                EmoError::InvalidInput(
                    "Instagram reply_to must reference an accepted inbound message for the same recipient"
                        .into(),
                )
            })
    }

    async fn close_inbound(&self) {
        let receiver = self.inbound_rx.lock().await.take();
        drop(receiver);
        let mut acceptance = self.acceptance.lock().unwrap();
        while let Some(pending) = acceptance.pop_front() {
            let _ = pending.completion.send(InboundAcceptance::Failed);
        }
    }
}

#[async_trait]
impl EventSource for InstagramChannel {
    fn id(&self) -> &str {
        "instagram"
    }

    async fn next_event(&self) -> Option<InboundMessage> {
        let mut shutdown = self.shutdown_rx.lock().unwrap().clone();
        if self.config.inbound().is_none() {
            while !*shutdown.borrow() {
                if shutdown.changed().await.is_err() {
                    return None;
                }
            }
            return None;
        }
        loop {
            if *shutdown.borrow() {
                self.close_inbound().await;
                return None;
            }
            let mut receiver_guard = self.inbound_rx.lock().await;
            let receiver = receiver_guard.as_mut()?;
            tokio::select! {
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() {
                        drop(receiver_guard);
                        self.close_inbound().await;
                        return None;
                    }
                }
                item = receiver.recv() => {
                    let item = item?;
                    if *shutdown.borrow() {
                        drop(item);
                        drop(receiver_guard);
                        self.close_inbound().await;
                        return None;
                    }
                    self.acceptance.lock().unwrap().push_back(PendingAcceptance {
                        completion: item.completion,
                        reply: item.reply,
                    });
                    return Some(item.message);
                }
            }
        }
    }

    async fn shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
        self.close_inbound().await;
    }

    async fn offer_inbound(&self, message: InboundMessage) -> InboundOffer {
        if *self.shutdown_rx.lock().unwrap().borrow() {
            return InboundOffer::Unavailable;
        }
        if self.config.inbound().is_none() {
            return InboundOffer::Direct;
        }
        let reply = match message.envelope.event_type.as_deref() {
            Some(
                "message.text"
                | "message.story_reply"
                | "message.attachment"
                | "message.quick_reply"
                | "message.referral"
                | "message.handoff",
            ) => self.inbound_state.take_pending_reply(
                message.envelope.event_type.as_deref(),
                &message.envelope.message_id,
            ),
            _ => None,
        };
        let event_type = message.envelope.event_type.clone();
        let message_ref = message.envelope.message_id.clone();
        let (completion, accepted) = oneshot::channel();
        match self.inbound_tx.try_send(QueuedInbound {
            message,
            completion,
            reply,
        }) {
            Ok(()) => InboundOffer::Queued(accepted),
            Err(error) => {
                let queued = error.into_inner();
                if let (Some(event_type), Some(reply)) = (event_type, queued.reply) {
                    self.inbound_state.stage_reply(
                        &event_type,
                        &message_ref,
                        reply.recipient_id.as_str(),
                        reply.message_id.as_str(),
                    );
                }
                InboundOffer::Unavailable
            }
        }
    }

    async fn event_accepted(&self, message: &InboundMessage) {
        let pending = self.acceptance.lock().unwrap().pop_front();
        if let Some(pending) = pending {
            if let Some(reply) = pending.reply {
                self.inbound_state
                    .commit_reply(&message.envelope.message_id, reply);
            }
            let _ = pending.completion.send(InboundAcceptance::Accepted);
        }
    }

    async fn event_rejected(&self, _message: &InboundMessage) {
        if let Some(pending) = self.acceptance.lock().unwrap().pop_front() {
            let _ = pending.completion.send(InboundAcceptance::Rejected);
        }
    }

    async fn event_failed(&self, _message: &InboundMessage) {
        if let Some(pending) = self.acceptance.lock().unwrap().pop_front() {
            let _ = pending.completion.send(InboundAcceptance::Failed);
        }
    }
}

#[async_trait]
impl ChannelSender for InstagramChannel {
    async fn send_text(
        &self,
        conversation_id: &str,
        text: &SecretBytes,
        reply_to: Option<&str>,
    ) -> EmoResult<SentRef> {
        if !self.config.send_authorized() {
            return Err(EmoError::NotPermitted);
        }
        let recipient_id = parse_destination(conversation_id)?;
        if !self.config.allows_recipient(&recipient_id) {
            return Err(EmoError::NotPermitted);
        }
        let reply_mid = self.accepted_reply_mid(&recipient_id, reply_to)?;
        let text = std::str::from_utf8(text.as_bytes())
            .map_err(|_| EmoError::InvalidInput("Instagram text must be UTF-8".into()))?;
        if text.is_empty() || text.len() > MAX_TEXT_BYTES {
            return Err(EmoError::InvalidInput(
                "Instagram text must contain 1..=1000 UTF-8 bytes".into(),
            ));
        }
        let message_id = self
            .transport
            .send_text(
                self.config.page_id(),
                &recipient_id,
                text,
                reply_mid.as_deref().map(String::as_str),
            )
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
        if !self.config.send_authorized() || !self.config.attachment_send_authorized() {
            return Err(EmoError::NotPermitted);
        }
        let recipient_id = parse_destination(conversation_id)?;
        if !self.config.allows_recipient(&recipient_id) {
            return Err(EmoError::NotPermitted);
        }
        let reply_mid = self.accepted_reply_mid(&recipient_id, reply_to)?;
        if bytes.is_empty() || bytes.len() > self.config.max_attachment_bytes() {
            return Err(EmoError::InvalidInput(
                "Instagram attachment size is outside the configured limit".into(),
            ));
        }
        let (attachment_type, _) = attachment_metadata(file_name)?;
        let message_id = self
            .transport
            .send_attachment(
                self.config.page_id(),
                &recipient_id,
                file_name,
                bytes.as_bytes(),
                attachment_type,
                reply_mid.as_deref().map(String::as_str),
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
        _attachment: &AttachmentRef,
        _destination: &Path,
    ) -> EmoResult<u64> {
        Err(EmoError::Channel(ATTACHMENT_DOWNLOAD_BLOCKER.into()))
    }
}

#[async_trait]
impl Channel for InstagramChannel {
    async fn connect(&self) -> EmoResult<()> {
        // Initialization is offline and cannot establish Meta authorization or
        // reachability, so ChannelInfo.connected remains false.
        Ok(())
    }

    fn info(&self) -> ChannelInfo {
        ChannelInfo {
            id: self.id().into(),
            display_name: "Instagram".into(),
            connected: false,
            can_send_text: self.config.send_authorized(),
            can_send_file: self.config.send_authorized()
                && self.config.attachment_send_authorized(),
            can_download: false,
        }
    }
}

/// Parse the sole supported destination form. IGSIDs are opaque identifiers;
/// usernames, phone numbers, personal-account ids, and URLs are not accepted.
pub fn parse_destination(value: &str) -> EmoResult<String> {
    let recipient = value.strip_prefix("igsid:").ok_or_else(|| {
        EmoError::InvalidInput("Instagram destination must use igsid:<id>".into())
    })?;
    normalize_recipient_id(recipient)
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::time::Duration;

    use emo_core::{Envelope, MessageKind, SecretBytes};

    use super::*;
    use crate::config::InstagramInboundConfig;
    use crate::transport::TransportError;

    #[derive(Debug)]
    struct RecordedSend {
        page_id: String,
        recipient_id: String,
        text: String,
        reply_to: Option<String>,
    }

    #[derive(Debug)]
    struct RecordedAttachment {
        page_id: String,
        recipient_id: String,
        file_name: String,
        bytes: Vec<u8>,
        attachment_type: String,
        reply_to: Option<String>,
    }

    struct RecordingTransport {
        requests: Mutex<Vec<RecordedSend>>,
        attachments: Mutex<Vec<RecordedAttachment>>,
        result: Result<String, TransportError>,
    }

    #[async_trait]
    impl InstagramTransport for RecordingTransport {
        async fn send_text(
            &self,
            page_id: &str,
            recipient_id: &str,
            text: &str,
            reply_to: Option<&str>,
        ) -> Result<String, TransportError> {
            self.requests.lock().unwrap().push(RecordedSend {
                page_id: page_id.into(),
                recipient_id: recipient_id.into(),
                text: text.into(),
                reply_to: reply_to.map(str::to_owned),
            });
            self.result.clone()
        }

        async fn send_attachment(
            &self,
            page_id: &str,
            recipient_id: &str,
            file_name: &str,
            bytes: &[u8],
            attachment_type: &str,
            reply_to: Option<&str>,
        ) -> Result<String, TransportError> {
            self.attachments.lock().unwrap().push(RecordedAttachment {
                page_id: page_id.into(),
                recipient_id: recipient_id.into(),
                file_name: file_name.into(),
                bytes: bytes.to_vec(),
                attachment_type: attachment_type.into(),
                reply_to: reply_to.map(str::to_owned),
            });
            self.result.clone()
        }
    }

    fn channel(
        result: Result<String, TransportError>,
    ) -> (Arc<InstagramChannel>, Arc<RecordingTransport>) {
        channel_with_authorization(result, true)
    }

    fn channel_with_authorization(
        result: Result<String, TransportError>,
        send_authorized: bool,
    ) -> (Arc<InstagramChannel>, Arc<RecordingTransport>) {
        channel_with_attachment_authorization(result, send_authorized, false)
    }

    fn channel_with_attachment_authorization(
        result: Result<String, TransportError>,
        send_authorized: bool,
        attachment_authorized: bool,
    ) -> (Arc<InstagramChannel>, Arc<RecordingTransport>) {
        let config = InstagramConfig::new(
            "page-1",
            "fixture-token",
            vec!["igsid-1".into(), "igsid-2".into()],
            send_authorized,
        )
        .unwrap()
        .with_attachment_send_authorized(attachment_authorized);
        let transport = Arc::new(RecordingTransport {
            requests: Mutex::new(Vec::new()),
            attachments: Mutex::new(Vec::new()),
            result,
        });
        let channel = InstagramChannel::with_transport(config, transport.clone()).unwrap();
        (channel, transport)
    }

    fn inbound_channel(
        result: Result<String, TransportError>,
    ) -> (Arc<InstagramChannel>, Arc<RecordingTransport>) {
        let inbound = InstagramInboundConfig::new(
            "fixture-app-secret",
            "fixture-verify-token",
            vec!["ig-account-1".into()],
        )
        .unwrap()
        .with_bounds(
            1,
            4,
            Duration::from_secs(900),
            64 * 1024,
            Duration::from_secs(300),
        )
        .unwrap();
        let config = InstagramConfig::new(
            "page-1",
            "fixture-token",
            vec!["igsid-1".into(), "igsid-2".into()],
            true,
        )
        .unwrap()
        .with_inbound(inbound);
        let transport = Arc::new(RecordingTransport {
            requests: Mutex::new(Vec::new()),
            attachments: Mutex::new(Vec::new()),
            result,
        });
        let channel = InstagramChannel::with_transport(config, transport.clone()).unwrap();
        (channel, transport)
    }

    fn inbound_message(message_id: &str) -> InboundMessage {
        InboundMessage::new(
            Envelope {
                source: "instagram".into(),
                conversation_id: "opaque_conversation".into(),
                message_id: message_id.into(),
                timestamp: now_unix_ms(),
                sender_hash: "opaque_sender".into(),
                kind: MessageKind::Text,
                size: 9,
                reply_to: None,
                mentions: Vec::new(),
                event_type: Some("message.text".into()),
            },
            SecretBytes::from_text("synthetic"),
        )
    }

    #[tokio::test]
    async fn a_signed_batch_does_not_evict_an_earlier_staged_reply_mapping() {
        let inbound = InstagramInboundConfig::new(
            "fixture-app-secret",
            "fixture-verify-token",
            vec!["ig-account-1".into()],
        )
        .unwrap()
        .with_bounds(
            4,
            1,
            Duration::from_secs(900),
            64 * 1024,
            Duration::from_secs(300),
        )
        .unwrap();
        let config = InstagramConfig::new("page-1", "fixture-token", vec!["igsid-1".into()], true)
            .unwrap()
            .with_inbound(inbound);
        let transport = Arc::new(RecordingTransport {
            requests: Mutex::new(Vec::new()),
            attachments: Mutex::new(Vec::new()),
            result: Ok("mid.sent".into()),
        });
        let channel = InstagramChannel::with_transport(config, transport.clone()).unwrap();

        // One signed provider batch stages both reply mappings before the
        // daemon accepts either event. The reply cache is sized independently
        // of the dedupe capacity, so staging the second mapping must not evict
        // the first one.
        channel
            .inbound_state
            .stage_reply("message.text", "opaque_a", "igsid-1", "mid.a");
        channel
            .inbound_state
            .stage_reply("message.text", "opaque_b", "igsid-1", "mid.b");

        assert!(matches!(
            channel.offer_inbound(inbound_message("opaque_a")).await,
            InboundOffer::Queued(_)
        ));
        assert!(matches!(
            channel.offer_inbound(inbound_message("opaque_b")).await,
            InboundOffer::Queued(_)
        ));

        let first = channel.next_event().await.unwrap();
        assert_eq!(first.envelope.message_id, "opaque_a");
        channel.event_accepted(&first).await;
        let second = channel.next_event().await.unwrap();
        assert_eq!(second.envelope.message_id, "opaque_b");
        channel.event_accepted(&second).await;

        assert!(
            channel
                .inbound_state
                .resolve_reply("opaque_a", "igsid-1")
                .is_some(),
            "the first mapping of a batch must survive the second one"
        );
        assert!(
            channel
                .inbound_state
                .resolve_reply("opaque_b", "igsid-1")
                .is_some()
        );

        channel
            .send_text(
                "igsid:igsid-1",
                &SecretBytes::from_text("synthetic body"),
                Some("opaque_a"),
            )
            .await
            .unwrap();
        let requests = transport.requests.lock().unwrap();
        assert_eq!(requests[0].reply_to.as_deref(), Some("mid.a"));
    }

    #[tokio::test]
    async fn sends_text_only_to_an_explicitly_allowlisted_igsid() {
        let (channel, transport) = channel(Ok("mid.1".into()));
        let sent = channel
            .send_text(
                "igsid:igsid-1",
                &SecretBytes::from_text("synthetic body"),
                None,
            )
            .await
            .unwrap();
        assert_eq!(sent.channel, "instagram");
        assert_eq!(sent.conversation_id, "igsid:igsid-1");
        assert_eq!(sent.message_id, "mid.1");
        assert_eq!(sent.size, b"synthetic body".len());
        let requests = transport.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].page_id, "page-1");
        assert_eq!(requests[0].recipient_id, "igsid-1");
        assert_eq!(requests[0].text, "synthetic body");
        assert_eq!(requests[0].reply_to, None);
    }

    #[tokio::test]
    async fn missing_or_false_send_authorization_disables_capability_and_transport() {
        let (channel, transport) = channel_with_authorization(Ok("mid.1".into()), false);
        channel.connect().await.unwrap();
        assert!(!channel.info().can_send_text);
        let readiness = channel.readiness();
        assert!(readiness.configuration_valid);
        assert!(!readiness.send_authorized);
        assert!(!readiness.outbound_text_supported);
        assert!(!readiness.inbound_supported);
        assert!(!readiness.live_authorization_verified);
        let error = channel
            .send_text(
                "igsid:igsid-1",
                &SecretBytes::from_text("synthetic body"),
                None,
            )
            .await
            .unwrap_err();
        assert!(matches!(error, EmoError::NotPermitted));
        assert!(transport.requests.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn rejects_unlisted_recipient_before_transport() {
        let (channel, transport) = channel(Ok("mid.1".into()));
        let error = channel
            .send_text(
                "igsid:igsid-other",
                &SecretBytes::from_text("synthetic body"),
                None,
            )
            .await
            .unwrap_err();
        assert!(matches!(error, EmoError::NotPermitted));
        assert!(transport.requests.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn rejects_reply_references_invalid_utf8_and_oversize_text() {
        let (channel, _) = channel(Ok("mid.1".into()));
        assert!(
            channel
                .send_text(
                    "igsid:igsid-1",
                    &SecretBytes::from_text("synthetic body"),
                    Some("mid.old"),
                )
                .await
                .is_err()
        );
        assert!(
            channel
                .send_text("igsid:igsid-1", &SecretBytes::new(vec![0xff]), None)
                .await
                .is_err()
        );
        assert!(
            channel
                .send_text(
                    "igsid:igsid-1",
                    &SecretBytes::new(vec![b'a'; MAX_TEXT_BYTES + 1]),
                    None,
                )
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn inbound_only_channel_keeps_outbound_disabled() {
        let inbound = InstagramInboundConfig::new(
            "fixture-app-secret",
            "fixture-verify-token",
            vec!["ig-account-1".into()],
        )
        .unwrap();
        let config = InstagramConfig::from_parts_with_inbound(inbound).unwrap();
        let channel = InstagramChannel::with_transport(
            config,
            Arc::new(RecordingTransport {
                requests: Mutex::new(Vec::new()),
                attachments: Mutex::new(Vec::new()),
                result: Ok("unused".into()),
            }),
        )
        .unwrap();
        let readiness = channel.readiness();
        assert!(!channel.config().outbound_configured());
        assert!(!readiness.send_authorized);
        assert!(!readiness.outbound_text_supported);
        assert!(readiness.inbound_supported);
        assert!(!readiness.inbound_ready);
        assert_eq!(readiness.inbound_blocker, INGRESS_BLOCKER);
        assert!(
            channel
                .send_text("igsid:igsid-1", &SecretBytes::from_text("synthetic"), None,)
                .await
                .is_err()
        );
    }

    #[test]
    fn inbound_readiness_tracks_ingress_and_attachment_authorization() {
        let inbound = InstagramInboundConfig::new(
            "fixture-app-secret",
            "fixture-verify-token",
            vec!["ig-account-1".into()],
        )
        .unwrap()
        .with_ingress_configured(true)
        .with_attachment_receive_authorized(true);
        let config = InstagramConfig::new("page-1", "fixture-token", vec!["igsid-1".into()], true)
            .unwrap()
            .with_inbound(inbound);
        let channel = InstagramChannel::with_transport(
            config,
            Arc::new(RecordingTransport {
                requests: Mutex::new(Vec::new()),
                attachments: Mutex::new(Vec::new()),
                result: Ok("unused".into()),
            }),
        )
        .unwrap();
        let readiness = channel.readiness();
        assert!(readiness.inbound_supported);
        assert!(readiness.inbound_ready);
        assert!(readiness.outbound_reply_supported);
        assert!(readiness.inbound_attachment_metadata_supported);
        assert_eq!(readiness.inbound_blocker, "");
        assert_eq!(
            readiness.attachment_download_blocker,
            ATTACHMENT_DOWNLOAD_BLOCKER
        );
        assert!(!readiness.live_authorization_verified);
    }

    #[tokio::test]
    async fn receive_remains_pending_when_inbound_is_disabled() {
        let (channel, _) = channel(Ok("mid.1".into()));
        channel.connect().await.unwrap();
        assert!(!channel.info().connected);
        assert!(
            tokio::time::timeout(Duration::from_millis(20), channel.next_event())
                .await
                .is_err()
        );
        let readiness = channel.readiness();
        assert!(readiness.configuration_valid);
        assert!(readiness.send_authorized);
        assert!(readiness.outbound_text_supported);
        assert!(!readiness.inbound_supported);
        assert!(!readiness.live_authorization_verified);
        assert_eq!(readiness.inbound_blocker, INBOUND_BLOCKER);
    }

    #[tokio::test]
    async fn bounded_queue_commits_reply_only_after_acceptance() {
        let (channel, transport) = inbound_channel(Ok("mid.out".into()));
        channel
            .inbound_state
            .stage_reply("message.text", "opaque_message", "igsid-1", "mid.in");
        let offer = channel
            .offer_inbound(inbound_message("opaque_message"))
            .await;
        let InboundOffer::Queued(accepted) = offer else {
            panic!("expected queued inbound");
        };
        assert!(matches!(
            channel.offer_inbound(inbound_message("opaque_other")).await,
            InboundOffer::Unavailable
        ));
        let message = channel.next_event().await.unwrap();
        assert_eq!(message.envelope.message_id, "opaque_message");
        channel.event_accepted(&message).await;
        assert_eq!(accepted.await.unwrap(), InboundAcceptance::Accepted);
        channel
            .send_text(
                "igsid:igsid-1",
                &SecretBytes::from_text("synthetic reply"),
                Some("opaque_message"),
            )
            .await
            .unwrap();
        assert_eq!(
            transport.requests.lock().unwrap()[0].reply_to.as_deref(),
            Some("mid.in")
        );
        assert!(
            channel
                .send_text(
                    "igsid:igsid-2",
                    &SecretBytes::from_text("synthetic reply"),
                    Some("opaque_message"),
                )
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn queue_pressure_restores_reply_mapping_for_retry() {
        let (channel, _) = inbound_channel(Ok("mid.out".into()));
        assert!(matches!(
            channel
                .offer_inbound(inbound_message("opaque_queued"))
                .await,
            InboundOffer::Queued(_)
        ));
        channel
            .inbound_state
            .stage_reply("message.text", "opaque_retry", "igsid-1", "mid.retry");
        assert!(matches!(
            channel.offer_inbound(inbound_message("opaque_retry")).await,
            InboundOffer::Unavailable
        ));
        let restored = channel
            .inbound_state
            .take_pending_reply(Some("message.text"), "opaque_retry")
            .expect("queue pressure must restore the staged reply mapping");
        assert_eq!(restored.recipient_id.as_str(), "igsid-1");
        assert_eq!(restored.message_id.as_str(), "mid.retry");
    }

    #[tokio::test]
    async fn rejection_does_not_commit_reply_mapping() {
        let (channel, _) = inbound_channel(Ok("mid.out".into()));
        channel
            .inbound_state
            .stage_reply("message.text", "opaque_message", "igsid-1", "mid.in");
        let InboundOffer::Queued(accepted) = channel
            .offer_inbound(inbound_message("opaque_message"))
            .await
        else {
            panic!("expected queued inbound");
        };
        let message = channel.next_event().await.unwrap();
        channel.event_rejected(&message).await;
        assert_eq!(accepted.await.unwrap(), InboundAcceptance::Rejected);
        assert!(
            channel
                .send_text(
                    "igsid:igsid-1",
                    &SecretBytes::from_text("synthetic reply"),
                    Some("opaque_message"),
                )
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn transient_failure_does_not_commit_reply_mapping() {
        let (channel, _) = inbound_channel(Ok("mid.out".into()));
        channel
            .inbound_state
            .stage_reply("message.text", "opaque_message", "igsid-1", "mid.in");
        let InboundOffer::Queued(accepted) = channel
            .offer_inbound(inbound_message("opaque_message"))
            .await
        else {
            panic!("expected queued inbound");
        };
        let message = channel.next_event().await.unwrap();
        channel.event_failed(&message).await;
        assert_eq!(accepted.await.unwrap(), InboundAcceptance::Failed);
        assert!(
            channel
                .send_text(
                    "igsid:igsid-1",
                    &SecretBytes::from_text("synthetic reply"),
                    Some("opaque_message"),
                )
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn shutdown_wakes_receive_and_fails_pending_acceptance() {
        let (channel, _) = inbound_channel(Ok("mid.out".into()));
        let InboundOffer::Queued(accepted) = channel
            .offer_inbound(inbound_message("opaque_message"))
            .await
        else {
            panic!("expected queued inbound");
        };
        let message = channel.next_event().await.unwrap();
        assert_eq!(message.envelope.message_id, "opaque_message");
        channel.shutdown().await;
        assert_eq!(accepted.await.unwrap(), InboundAcceptance::Failed);
        assert!(channel.next_event().await.is_none());
    }

    #[tokio::test]
    async fn file_download_and_attachment_paths_fail_closed() {
        let (channel, transport) = channel(Ok("mid.1".into()));
        assert!(
            channel
                .send_file(
                    "igsid:igsid-1",
                    "fixture.txt",
                    &SecretBytes::from_text("synthetic body"),
                    None,
                )
                .await
                .is_err()
        );
        assert!(transport.attachments.lock().unwrap().is_empty());
        assert!(
            channel
                .send_file(
                    "igsid:igsid-3",
                    "fixture.txt",
                    &SecretBytes::from_text("synthetic body"),
                    None,
                )
                .await
                .is_err()
        );
        let attachment = AttachmentRef {
            file_key: "opaque_fixture".into(),
            file_name: None,
            message_id: "opaque_message".into(),
            file_type: Some("text/plain".into()),
        };
        assert!(
            channel
                .download_file(&attachment, Path::new("unused"))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn attachment_send_requires_both_authorizations_and_exact_recipient() {
        let invalid =
            InstagramConfig::new("page-1", "fixture-token", vec!["igsid-1".into()], false)
                .unwrap()
                .with_attachment_send_authorized(true);
        assert!(invalid.validate().is_err());

        for (send_authorized, attachment_authorized) in [(false, false), (true, false)] {
            let (channel, transport) = channel_with_attachment_authorization(
                Ok("mid.1".into()),
                send_authorized,
                attachment_authorized,
            );
            assert!(
                channel
                    .send_file(
                        "igsid:igsid-1",
                        "fixture.txt",
                        &SecretBytes::from_text("synthetic body"),
                        None,
                    )
                    .await
                    .is_err()
            );
            assert!(transport.attachments.lock().unwrap().is_empty());
        }

        let (channel, transport) =
            channel_with_attachment_authorization(Ok("mid.1".into()), true, true);
        assert!(
            channel
                .send_file(
                    "igsid:igsid-3",
                    "fixture.txt",
                    &SecretBytes::from_text("synthetic body"),
                    None,
                )
                .await
                .is_err()
        );
        assert!(transport.attachments.lock().unwrap().is_empty());

        channel
            .send_file(
                "igsid:igsid-1",
                "fixture.pdf",
                &SecretBytes::from_text("synthetic body"),
                None,
            )
            .await
            .unwrap();
        let attachments = transport.attachments.lock().unwrap();
        assert_eq!(attachments.len(), 1);
        assert_eq!(attachments[0].page_id, "page-1");
        assert_eq!(attachments[0].recipient_id, "igsid-1");
        assert_eq!(attachments[0].file_name, "fixture.pdf");
        assert_eq!(attachments[0].bytes.as_slice(), b"synthetic body");
        assert_eq!(attachments[0].attachment_type, "file");
        assert_eq!(attachments[0].reply_to, None);
    }

    #[tokio::test]
    async fn attachment_policy_rejects_unsupported_empty_and_oversized_before_transport() {
        let (channel, transport) =
            channel_with_attachment_authorization(Ok("mid.1".into()), true, true);
        for (file_name, body) in [("fixture.txt", "synthetic body"), ("fixture.pdf", "")] {
            assert!(
                channel
                    .send_file(
                        "igsid:igsid-1",
                        file_name,
                        &SecretBytes::from_text(body),
                        None,
                    )
                    .await
                    .is_err()
            );
        }
        assert!(transport.attachments.lock().unwrap().is_empty());

        let config = InstagramConfig::new("page-1", "fixture-token", vec!["igsid-1".into()], true)
            .unwrap()
            .with_attachment_send_authorized(true)
            .with_max_attachment_bytes(4)
            .unwrap();
        let transport = Arc::new(RecordingTransport {
            requests: Mutex::new(Vec::new()),
            attachments: Mutex::new(Vec::new()),
            result: Ok("mid.1".into()),
        });
        let channel = InstagramChannel::with_transport(config, transport.clone()).unwrap();
        assert!(
            channel
                .send_file(
                    "igsid:igsid-1",
                    "fixture.pdf",
                    &SecretBytes::from_text("12345"),
                    None,
                )
                .await
                .is_err()
        );
        assert!(transport.attachments.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn attachment_reply_requires_an_accepted_inbound_message() {
        let (channel, transport) =
            channel_with_attachment_authorization(Ok("mid.1".into()), true, true);
        assert!(
            channel
                .send_file(
                    "igsid:igsid-1",
                    "fixture.pdf",
                    &SecretBytes::from_text("synthetic body"),
                    Some("opaque_unknown"),
                )
                .await
                .is_err()
        );
        assert!(transport.attachments.lock().unwrap().is_empty());
    }

    #[test]
    fn destination_parser_rejects_non_igsid_targets() {
        assert_eq!(parse_destination("igsid:igsid-1").unwrap(), "igsid-1");
        for invalid in [
            "igsid-1",
            "igsid:",
            "igsid:../escape",
            "instagram:igsid-1",
            "https://instagram.com/example",
        ] {
            assert!(parse_destination(invalid).is_err(), "{invalid:?}");
        }
    }
}
