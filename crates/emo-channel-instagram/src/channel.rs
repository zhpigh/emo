use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use emo_core::{
    AttachmentRef, Channel, ChannelInfo, ChannelSender, EmoError, EmoResult, EventSource,
    InboundMessage, SecretBytes, SentRef, now_unix_ms,
};
use serde::Serialize;

use crate::config::{InstagramConfig, normalize_recipient_id};
use crate::transport::{HttpTransport, InstagramTransport, MAX_TEXT_BYTES};

pub const INBOUND_BLOCKER: &str =
    "Instagram receive remains blocked until an owner-approved inbound path exists";

/// Local readiness facts. `live_authorization_verified` is always false because
/// configuration and hermetic tests cannot prove Meta authorization.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub struct InstagramReadiness {
    pub configuration_valid: bool,
    pub send_authorized: bool,
    pub outbound_text_supported: bool,
    pub inbound_supported: bool,
    pub live_authorization_verified: bool,
    pub inbound_blocker: &'static str,
}

pub struct InstagramChannel {
    config: InstagramConfig,
    transport: Arc<dyn InstagramTransport>,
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
        Ok(Arc::new(Self { config, transport }))
    }

    pub fn config(&self) -> &InstagramConfig {
        &self.config
    }

    pub fn readiness(&self) -> InstagramReadiness {
        InstagramReadiness {
            configuration_valid: true,
            send_authorized: self.config.send_authorized(),
            outbound_text_supported: self.config.send_authorized(),
            inbound_supported: false,
            live_authorization_verified: false,
            inbound_blocker: INBOUND_BLOCKER,
        }
    }
}

#[async_trait]
impl EventSource for InstagramChannel {
    fn id(&self) -> &str {
        "instagram"
    }

    async fn next_event(&self) -> Option<InboundMessage> {
        // There is deliberately no webhook listener, poller, relay, or synthetic
        // event source in this slice. Receive must remain observably blocked.
        std::future::pending().await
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
        if reply_to.is_some() {
            return Err(EmoError::InvalidInput(
                "Instagram reply references are unsupported while receive is blocked".into(),
            ));
        }
        let text = std::str::from_utf8(text.as_bytes())
            .map_err(|_| EmoError::InvalidInput("Instagram text must be UTF-8".into()))?;
        if text.is_empty() || text.len() > MAX_TEXT_BYTES {
            return Err(EmoError::InvalidInput(
                "Instagram text must contain 1..=1000 UTF-8 bytes".into(),
            ));
        }
        let message_id = self
            .transport
            .send_text(self.config.page_id(), &recipient_id, text)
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
            "Instagram file sends are not implemented; attachments remain default-off".into(),
        ))
    }

    async fn download_file(
        &self,
        _attachment: &AttachmentRef,
        _destination: &Path,
    ) -> EmoResult<u64> {
        Err(EmoError::Channel(
            "Instagram attachment downloads are not implemented; receive remains blocked".into(),
        ))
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
            can_send_file: false,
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

    use emo_core::SecretBytes;

    use super::*;
    use crate::transport::TransportError;

    #[derive(Debug)]
    struct RecordedSend {
        page_id: String,
        recipient_id: String,
        text: String,
    }

    struct RecordingTransport {
        requests: Mutex<Vec<RecordedSend>>,
        result: Result<String, TransportError>,
    }

    #[async_trait]
    impl InstagramTransport for RecordingTransport {
        async fn send_text(
            &self,
            page_id: &str,
            recipient_id: &str,
            text: &str,
        ) -> Result<String, TransportError> {
            self.requests.lock().unwrap().push(RecordedSend {
                page_id: page_id.into(),
                recipient_id: recipient_id.into(),
                text: text.into(),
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
        let config = InstagramConfig::new(
            "page-1",
            "fixture-token",
            vec!["igsid-1".into(), "igsid-2".into()],
            send_authorized,
        )
        .unwrap();
        let transport = Arc::new(RecordingTransport {
            requests: Mutex::new(Vec::new()),
            result,
        });
        let channel = InstagramChannel::with_transport(config, transport.clone()).unwrap();
        (channel, transport)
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
    async fn receive_remains_pending_and_readiness_is_fail_closed() {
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
    async fn file_download_and_attachment_paths_fail_closed() {
        let (channel, _) = channel(Ok("mid.1".into()));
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
        let attachment = AttachmentRef {
            file_key: "fixture-key".into(),
            file_name: Some("fixture.txt".into()),
            message_id: "mid.1".into(),
            file_type: Some("text/plain".into()),
        };
        assert!(
            channel
                .download_file(&attachment, Path::new("unused"))
                .await
                .is_err()
        );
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
