use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use emo_core::{
    AttachmentRef, Channel, ChannelInfo, ChannelSender, EmoError, EmoResult, EventSource,
    InboundMessage, SecretBytes, SentRef, now_unix_ms,
};

use crate::config::LineConfig;
use crate::transport::{
    HttpTransport, LineTransport, PushRequest, valid_raw_target, validate_text,
};

/// Local implementation readiness, not platform authorization or delivery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineCapabilityState {
    /// Implemented and locally configured; live permission remains unverified.
    Configured,
    /// The API client exists, but no verified inbound reply-token source exists.
    BlockedNoReplyTokenSource,
    /// Public ingress and cloud relays are paused by owner policy.
    BlockedNoApprovedIngress,
    /// Not part of this slice.
    Unsupported,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LineReadiness {
    pub outbound_push: LineCapabilityState,
    pub outbound_reply: LineCapabilityState,
    pub inbound: LineCapabilityState,
    pub attachments: LineCapabilityState,
}

pub struct LineChannel {
    config: LineConfig,
    transport: Arc<dyn LineTransport>,
}

impl LineChannel {
    pub fn new(config: LineConfig) -> EmoResult<Arc<Self>> {
        config.validate()?;
        let transport = Arc::new(HttpTransport::official()?);
        Self::with_transport(config, transport)
    }

    /// Hermetic seam: construction performs no network I/O.
    pub fn with_transport(
        config: LineConfig,
        transport: Arc<dyn LineTransport>,
    ) -> EmoResult<Arc<Self>> {
        config.validate()?;
        Ok(Arc::new(Self { config, transport }))
    }

    pub fn readiness(&self) -> LineReadiness {
        LineReadiness {
            outbound_push: LineCapabilityState::Configured,
            outbound_reply: LineCapabilityState::BlockedNoReplyTokenSource,
            inbound: LineCapabilityState::BlockedNoApprovedIngress,
            attachments: LineCapabilityState::Unsupported,
        }
    }
}

#[async_trait]
impl EventSource for LineChannel {
    fn id(&self) -> &str {
        "line"
    }

    async fn next_event(&self) -> Option<InboundMessage> {
        // Fail closed: LINE has no approved inbound path in this slice.
        None
    }
}

#[async_trait]
impl ChannelSender for LineChannel {
    async fn send_text(
        &self,
        conversation_id: &str,
        text: &SecretBytes,
        reply_to: Option<&str>,
    ) -> EmoResult<SentRef> {
        if reply_to.is_some() {
            return Err(EmoError::InvalidInput(
                "LINE reply tokens are unavailable until an owner-approved inbound path exists"
                    .into(),
            ));
        }
        let target = parse_target(conversation_id)?;
        validate_text(text)?;
        let message_id = self
            .transport
            .push(
                self.config.access_token(),
                PushRequest {
                    to: target,
                    text: text.clone(),
                },
            )
            .await?;
        if message_id.is_empty()
            || message_id.len() > 20
            || !message_id.bytes().all(|byte| byte.is_ascii_digit())
        {
            return Err(EmoError::Channel(
                "LINE returned an invalid message reference".into(),
            ));
        }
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
            "LINE file sends are not implemented".into(),
        ))
    }

    async fn download_file(
        &self,
        _attachment: &AttachmentRef,
        _destination: &Path,
    ) -> EmoResult<u64> {
        Err(EmoError::Channel(
            "LINE attachment downloads are not implemented".into(),
        ))
    }
}

#[async_trait]
impl Channel for LineChannel {
    fn info(&self) -> ChannelInfo {
        ChannelInfo {
            id: self.id().into(),
            display_name: "LINE".into(),
            // There is no persistent connection and no live verification.
            connected: false,
            // The adapter quarantines nothing: an unusable LINE destination
            // fails the individual send instead of poisoning a channel-wide
            // backlog, so the channel is never degraded.
            degraded: false,
            can_send_text: true,
            can_send_file: false,
            can_download: false,
            // LINE reports no operational readiness marker. The slice is
            // implemented against the official API but was never exercised
            // against a live LINE account, so `ImplementedButUnverified` would
            // be the honest marker; `None` keeps the legacy "connected bit
            // only" contract and never implies a verified account.
            readiness: None,
        }
    }
}

/// Parse an emo destination into the raw LINE API target.
///
/// Accepted forms are `user:U...`, `group:C...`, and `room:R...`. Bare ids and
/// mismatched kind prefixes are rejected so allowlists remain unambiguous.
pub fn parse_target(conversation_id: &str) -> EmoResult<String> {
    let (kind, raw) = conversation_id.split_once(':').ok_or_else(|| {
        EmoError::InvalidInput("LINE target must use user:/group:/room: prefix".into())
    })?;
    let prefix = match kind {
        "user" => b'U',
        "group" => b'C',
        "room" => b'R',
        _ => {
            return Err(EmoError::InvalidInput(
                "LINE target must use user:/group:/room: prefix".into(),
            ));
        }
    };
    if !raw.starts_with(char::from(prefix)) || !valid_raw_target(raw) {
        return Err(EmoError::InvalidInput(
            "LINE target must contain a valid user, group, or room id".into(),
        ));
    }
    Ok(raw.to_owned())
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::transport::{ReplyRequest, TransportError};

    type RecordedRequest = (Vec<u8>, String, Vec<u8>);

    #[derive(Default)]
    struct RecordingTransport {
        pushes: Mutex<Vec<RecordedRequest>>,
        replies: Mutex<Vec<RecordedRequest>>,
    }

    #[async_trait]
    impl LineTransport for RecordingTransport {
        async fn push(
            &self,
            access_token: &SecretBytes,
            request: PushRequest,
        ) -> Result<String, TransportError> {
            self.pushes.lock().unwrap().push((
                access_token.as_bytes().to_vec(),
                request.to,
                request.text.as_bytes().to_vec(),
            ));
            Ok("12345678901234567890".into())
        }

        async fn reply(
            &self,
            access_token: &SecretBytes,
            request: ReplyRequest,
        ) -> Result<String, TransportError> {
            self.replies.lock().unwrap().push((
                access_token.as_bytes().to_vec(),
                request.reply_token,
                request.text.as_bytes().to_vec(),
            ));
            Ok("42".into())
        }
    }

    fn channel() -> (Arc<LineChannel>, Arc<RecordingTransport>) {
        let transport = Arc::new(RecordingTransport::default());
        let config = LineConfig::from_values("synthetic-token", Some("synthetic-secret")).unwrap();
        let channel = LineChannel::with_transport(config, transport.clone()).unwrap();
        (channel, transport)
    }

    #[tokio::test]
    async fn receive_is_fail_closed_and_readiness_does_not_claim_connectivity() {
        let (channel, _) = channel();
        assert!(channel.next_event().await.is_none());
        assert_eq!(
            channel.readiness(),
            LineReadiness {
                outbound_push: LineCapabilityState::Configured,
                outbound_reply: LineCapabilityState::BlockedNoReplyTokenSource,
                inbound: LineCapabilityState::BlockedNoApprovedIngress,
                attachments: LineCapabilityState::Unsupported,
            }
        );
        let info = channel.info();
        assert_eq!(info.id, "line");
        assert_eq!(info.display_name, "LINE");
        assert!(!info.connected);
        assert!(info.can_send_text);
        assert!(!info.can_send_file);
        assert!(!info.can_download);
    }

    #[tokio::test]
    async fn push_sends_only_explicit_text_targets() {
        let (channel, transport) = channel();
        let sent = channel
            .send_text("user:U123", &SecretBytes::from_text("fixture-canary"), None)
            .await
            .unwrap();
        assert_eq!(sent.channel, "line");
        assert_eq!(sent.conversation_id, "user:U123");
        assert_eq!(sent.message_id, "12345678901234567890");
        assert_eq!(sent.size, b"fixture-canary".len());
        let pushes = transport.pushes.lock().unwrap();
        assert_eq!(pushes.len(), 1);
        assert_eq!(pushes[0].0, b"synthetic-token");
        assert_eq!(pushes[0].1, "U123");
        assert_eq!(pushes[0].2, b"fixture-canary");
    }

    #[tokio::test]
    async fn push_works_without_secret_while_receive_remains_blocked() {
        let transport = Arc::new(RecordingTransport::default());
        let config = LineConfig::from_values("synthetic-token", None).unwrap();
        let channel = LineChannel::with_transport(config, transport.clone()).unwrap();
        assert!(channel.next_event().await.is_none());
        assert_eq!(
            channel.readiness().inbound,
            LineCapabilityState::BlockedNoApprovedIngress
        );
        channel
            .send_text("user:U123", &SecretBytes::from_text("fixture-canary"), None)
            .await
            .unwrap();
        assert_eq!(transport.pushes.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn reply_file_download_and_invalid_targets_fail_closed() {
        let (channel, transport) = channel();
        let error = channel
            .send_text(
                "user:U123",
                &SecretBytes::from_text("fixture"),
                Some("unverified-reply-token"),
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("owner-approved inbound path"));
        assert!(!error.contains("unverified-reply-token"));
        for target in [
            "U123",
            "user:C123",
            "group:U123",
            "user:",
            "user:U123:extra",
        ] {
            assert!(
                channel
                    .send_text(target, &SecretBytes::from_text("fixture"), None)
                    .await
                    .is_err()
            );
        }
        assert!(
            channel
                .send_file("user:U123", "file", &SecretBytes::from_text("x"), None)
                .await
                .is_err()
        );
        let attachment = AttachmentRef {
            file_key: "synthetic".into(),
            file_name: Some("synthetic.txt".into()),
            message_id: "synthetic-message".into(),
            file_type: Some("file".into()),
        };
        assert!(
            channel
                .download_file(&attachment, Path::new("unused"))
                .await
                .is_err()
        );
        assert!(transport.pushes.lock().unwrap().is_empty());
        assert!(transport.replies.lock().unwrap().is_empty());
    }

    #[test]
    fn destination_prefixes_are_unambiguous() {
        assert_eq!(parse_target("user:U123").unwrap(), "U123");
        assert_eq!(parse_target("group:C123").unwrap(), "C123");
        assert_eq!(parse_target("room:R123").unwrap(), "R123");
        assert_eq!(parse_target("user:UU123").unwrap(), "UU123");
        for target in [
            "U123",
            "user:C123",
            "group:R123",
            "room:U123",
            "user:",
            "group:",
            "room:",
            "user:U 123",
            "user:U123:extra",
            "user:U123/extra",
            "user:U💥",
        ] {
            assert!(parse_target(target).is_err(), "accepted {target}");
        }
    }
}
