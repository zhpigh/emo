use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use emo_core::{
    AttachmentRef, Channel, ChannelInfo, ChannelSender, EmoError, EmoResult, EventSource,
    InboundMessage, SecretBytes, SentRef, now_unix_ms,
};
use zeroize::Zeroizing;

use crate::config::{WhatsAppConfig, normalize_destination};
use crate::transport::{HttpTransport, MAX_TEXT_BYTES, MAX_TEXT_CHARS, WhatsAppTransport};

pub struct WhatsAppChannel {
    phone_number_id: String,
    graph_version: String,
    allowed_recipients: Zeroizing<Vec<String>>,
    send_authorized: bool,
    transport: Arc<dyn WhatsAppTransport>,
    connected: AtomicBool,
}

impl WhatsAppChannel {
    pub fn new(config: WhatsAppConfig) -> EmoResult<Arc<Self>> {
        config.validate()?;
        let (access_token, phone_number_id, graph_version, allowed_recipients, send_authorized) =
            config.into_parts();
        let transport = Arc::new(HttpTransport::new(access_token)?);
        Self::with_transport_parts(
            phone_number_id,
            graph_version,
            allowed_recipients,
            send_authorized,
            transport,
        )
    }

    /// Test seam: construction performs no network I/O and needs no credentials.
    #[doc(hidden)]
    pub fn with_transport(
        config: WhatsAppConfig,
        transport: Arc<dyn WhatsAppTransport>,
    ) -> EmoResult<Arc<Self>> {
        config.validate()?;
        let (_, phone_number_id, graph_version, allowed_recipients, send_authorized) =
            config.into_parts();
        Self::with_transport_parts(
            phone_number_id,
            graph_version,
            allowed_recipients,
            send_authorized,
            transport,
        )
    }

    fn with_transport_parts(
        phone_number_id: String,
        graph_version: String,
        allowed_recipients: Zeroizing<Vec<String>>,
        send_authorized: bool,
        transport: Arc<dyn WhatsAppTransport>,
    ) -> EmoResult<Arc<Self>> {
        Ok(Arc::new(Self {
            phone_number_id,
            graph_version,
            allowed_recipients,
            send_authorized,
            transport,
            connected: AtomicBool::new(false),
        }))
    }

    fn allows_destination(&self, destination: &str) -> bool {
        self.allowed_recipients
            .iter()
            .any(|allowed| allowed == destination)
    }

    /// Marks the configured outbound adapter ready after the daemon holds its
    /// exclusive home lock. No platform request is made during `connect`.
    pub async fn connect(&self) -> EmoResult<()> {
        self.connected.store(true, Ordering::SeqCst);
        Ok(())
    }

    async fn shutdown(&self) {
        self.connected.store(false, Ordering::SeqCst);
    }
}

#[async_trait]
impl EventSource for WhatsAppChannel {
    fn id(&self) -> &str {
        "whatsapp"
    }

    async fn next_event(&self) -> Option<InboundMessage> {
        // WhatsApp inbound is consumed by the shared private Unix webhook
        // ingress, not this channel's outbound transport pump. Keep this source
        // pending so the channel never fabricates events or opens a listener.
        std::future::pending().await
    }

    async fn shutdown(&self) {
        WhatsAppChannel::shutdown(self).await;
    }
}

#[async_trait]
impl ChannelSender for WhatsAppChannel {
    async fn send_text(
        &self,
        conversation_id: &str,
        text: &SecretBytes,
        reply_to: Option<&str>,
    ) -> EmoResult<SentRef> {
        let to = normalize_destination(conversation_id)?;
        if !self.send_authorized || !self.allows_destination(conversation_id) {
            return Err(EmoError::Channel(
                "WhatsApp send is not explicitly authorized for this recipient".into(),
            ));
        }
        if reply_to.is_some() {
            return Err(EmoError::InvalidInput(
                "WhatsApp reply references are unavailable while inbound is disabled".into(),
            ));
        }
        let text = std::str::from_utf8(text.as_bytes())
            .map_err(|_| EmoError::InvalidInput("WhatsApp text must be UTF-8".into()))?;
        if text.is_empty() || text.len() > MAX_TEXT_BYTES || text.chars().count() > MAX_TEXT_CHARS {
            return Err(EmoError::InvalidInput(format!(
                "WhatsApp text must contain 1..={MAX_TEXT_CHARS} characters and at most {MAX_TEXT_BYTES} UTF-8 bytes"
            )));
        }
        let message_id = self
            .transport
            .send_text(&self.phone_number_id, &self.graph_version, to, text)
            .await?;
        Ok(SentRef {
            channel: self.id().into(),
            conversation_id: format!("phone:{to}"),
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
            "WhatsApp file sends are not approved or implemented".into(),
        ))
    }

    async fn download_file(
        &self,
        _attachment: &AttachmentRef,
        _destination: &Path,
    ) -> EmoResult<u64> {
        Err(EmoError::Channel(
            "WhatsApp attachment downloads are not approved or implemented".into(),
        ))
    }
}

#[async_trait]
impl Channel for WhatsAppChannel {
    async fn connect(&self) -> EmoResult<()> {
        WhatsAppChannel::connect(self).await
    }

    fn info(&self) -> ChannelInfo {
        ChannelInfo {
            id: self.id().into(),
            display_name: "WhatsApp Cloud".into(),
            connected: self.connected.load(Ordering::SeqCst),
            // WhatsApp Cloud outbound rejects are destination-scoped; inbound
            // readiness is reported by the webhook connection diagnostics.
            degraded: false,
            can_send_text: true,
            can_send_file: false,
            can_download: false,
            // WhatsApp Cloud reports no operational readiness marker. ADR 0013
            // states that configuration readiness is local only, and live
            // token validity, business verification and template approval
            // stay unverified, so the marker stays unset.
            readiness: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::time::Duration;

    use super::*;
    use crate::config::DEFAULT_GRAPH_VERSION;
    use crate::transport::TransportError;

    #[derive(Default)]
    struct RecordingTransport {
        sends: Mutex<Vec<(String, String, String, String)>>,
    }

    #[async_trait]
    impl WhatsAppTransport for RecordingTransport {
        async fn send_text(
            &self,
            phone_number_id: &str,
            graph_version: &str,
            to: &str,
            text: &str,
        ) -> Result<String, TransportError> {
            self.sends.lock().unwrap().push((
                phone_number_id.to_owned(),
                graph_version.to_owned(),
                to.to_owned(),
                text.to_owned(),
            ));
            Ok("wamid.SYNTHETIC_CHANNEL_ID".to_owned())
        }
    }

    fn channel() -> (Arc<WhatsAppChannel>, Arc<RecordingTransport>) {
        let transport = Arc::new(RecordingTransport::default());
        let channel = WhatsAppChannel::with_transport(
            WhatsAppConfig::new(
                "synthetic-token-canary",
                "106540352242922",
                DEFAULT_GRAPH_VERSION,
                vec!["phone:8613812345678".to_owned()],
                true,
            ),
            transport.clone(),
        )
        .unwrap();
        (channel, transport)
    }

    #[tokio::test]
    async fn explicit_text_send_uses_the_authorized_transport_boundary() {
        let (channel, transport) = channel();
        assert!(!channel.info().connected);
        channel.connect().await.unwrap();
        assert!(channel.info().connected);
        assert!(channel.info().can_send_text);
        assert!(!channel.info().can_send_file);
        assert!(!channel.info().can_download);

        let sent = channel
            .send_text(
                "phone:8613812345678",
                &SecretBytes::from_text("synthetic fixture body"),
                None,
            )
            .await
            .unwrap();
        assert_eq!(sent.channel, "whatsapp");
        assert_eq!(sent.conversation_id, "phone:8613812345678");
        assert_eq!(sent.message_id, "wamid.SYNTHETIC_CHANNEL_ID");
        assert_eq!(sent.size, "synthetic fixture body".len());
        {
            let sends = transport.sends.lock().unwrap();
            assert_eq!(sends.len(), 1);
            assert_eq!(sends[0].0, "106540352242922");
            assert_eq!(sends[0].1, DEFAULT_GRAPH_VERSION);
            assert_eq!(sends[0].2, "8613812345678");
            assert_eq!(sends[0].3, "synthetic fixture body");
        }
        channel.shutdown().await;
        assert!(!channel.info().connected);
    }

    #[tokio::test]
    async fn invalid_or_unapproved_sends_never_reach_the_transport() {
        let (channel, transport) = channel();
        for destination in [
            "8613812345678",
            "phone:+8613812345678",
            "user:8613812345678",
        ] {
            assert!(
                channel
                    .send_text(
                        destination,
                        &SecretBytes::from_text("synthetic fixture body"),
                        None,
                    )
                    .await
                    .is_err()
            );
        }
        assert!(
            channel
                .send_text(
                    "phone:8613812345678",
                    &SecretBytes::from_text("synthetic fixture body"),
                    Some("wamid.SYNTHETIC_INBOUND_ID"),
                )
                .await
                .is_err()
        );
        assert!(
            channel
                .send_text("phone:8613812345678", &SecretBytes::from_text(""), None)
                .await
                .is_err()
        );
        assert!(
            channel
                .send_file(
                    "phone:8613812345678",
                    "synthetic.txt",
                    &SecretBytes::from_text("synthetic fixture body"),
                    None,
                )
                .await
                .is_err()
        );
        assert!(transport.sends.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn unallowlisted_canonical_recipient_never_reaches_transport() {
        let (channel, transport) = channel();
        let error = channel
            .send_text(
                "phone:8613812345679",
                &SecretBytes::from_text("synthetic fixture body"),
                None,
            )
            .await
            .unwrap_err();
        assert!(matches!(error, EmoError::Channel(_)));
        assert!(transport.sends.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn non_sent_provider_outcomes_never_produce_a_sent_reference() {
        struct FailedTransport(TransportError);

        #[async_trait]
        impl WhatsAppTransport for FailedTransport {
            async fn send_text(
                &self,
                _phone_number_id: &str,
                _graph_version: &str,
                _to: &str,
                _text: &str,
            ) -> Result<String, TransportError> {
                Err(self.0.clone())
            }
        }

        for outcome in [
            TransportError::NotAccepted,
            TransportError::Unconfirmed,
            TransportError::RecipientMismatch,
            TransportError::Malformed,
            TransportError::Network,
            TransportError::ResponseTooLarge,
        ] {
            let channel = WhatsAppChannel::with_transport(
                WhatsAppConfig::new(
                    "synthetic-token-canary",
                    "106540352242922",
                    DEFAULT_GRAPH_VERSION,
                    vec!["phone:8613812345678".to_owned()],
                    true,
                ),
                Arc::new(FailedTransport(outcome.clone())),
            )
            .unwrap();
            let error = channel
                .send_text(
                    "phone:8613812345678",
                    &SecretBytes::from_text("synthetic fixture body"),
                    None,
                )
                .await
                .unwrap_err();
            if matches!(
                outcome,
                TransportError::Network
                    | TransportError::ResponseTooLarge
                    | TransportError::Unconfirmed
            ) {
                assert!(matches!(error, EmoError::DeliveryOutcomeUnknown));
            } else {
                assert!(matches!(error, EmoError::Channel(_)));
            }
        }
    }

    #[tokio::test]
    async fn receive_is_pending_and_never_fabricates_an_event() {
        let (channel, transport) = channel();
        assert!(
            tokio::time::timeout(Duration::from_millis(10), channel.next_event())
                .await
                .is_err()
        );
        assert!(transport.sends.lock().unwrap().is_empty());
    }
}
