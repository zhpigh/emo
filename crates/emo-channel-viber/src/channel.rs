use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use emo_core::{
    AttachmentRef, Channel, ChannelInfo, ChannelSender, EmoError, EmoResult, EventSource,
    InboundMessage, SecretBytes, SentRef, now_unix_ms,
};
use tokio::sync::watch;

use crate::config::{ViberConfig, parse_user_target};
use crate::transport::{MAX_TEXT_CHARS, TransportError, ViberTransport};

pub struct ViberChannel {
    config: ViberConfig,
    transport: Arc<dyn ViberTransport>,
    connected: AtomicBool,
    stop: watch::Sender<bool>,
}

impl ViberChannel {
    pub fn new(config: ViberConfig) -> EmoResult<Arc<Self>> {
        let transport = Arc::new(crate::transport::HttpTransport::new(config.clone())?);
        Self::with_transport(config, transport)
    }

    /// Test/recording seam. Construction performs no network I/O.
    pub fn with_transport(
        config: ViberConfig,
        transport: Arc<dyn ViberTransport>,
    ) -> EmoResult<Arc<Self>> {
        config.validate()?;
        Ok(Arc::new(Self {
            config,
            transport,
            connected: AtomicBool::new(false),
            stop: watch::channel(false).0,
        }))
    }

    pub fn config(&self) -> &ViberConfig {
        &self.config
    }

    /// Verify outbound authorization after the daemon owns its exclusive home
    /// lock. This never registers a webhook or opens an inbound listener.
    pub async fn connect(&self) -> EmoResult<()> {
        if self.connected.load(Ordering::SeqCst) {
            return Ok(());
        }
        match self.transport.account_info().await {
            Ok(()) => {
                self.connected.store(true, Ordering::SeqCst);
                Ok(())
            }
            Err(error) => {
                self.connected.store(false, Ordering::SeqCst);
                Err(error.into())
            }
        }
    }
}

#[async_trait]
impl EventSource for ViberChannel {
    fn id(&self) -> &str {
        "viber"
    }

    async fn next_event(&self) -> Option<InboundMessage> {
        // Public webhook ingress is paused. Returning None here would make the
        // daemon end this channel's inbound pump, so remain explicitly blocked
        // until shutdown instead of pretending receive is operational.
        let mut stop = self.stop.subscribe();
        while !*stop.borrow() {
            if stop.changed().await.is_err() {
                break;
            }
        }
        None
    }

    async fn shutdown(&self) {
        self.connected.store(false, Ordering::SeqCst);
        self.stop.send_replace(true);
    }
}

#[async_trait]
impl ChannelSender for ViberChannel {
    async fn send_text(
        &self,
        conversation_id: &str,
        text: &SecretBytes,
        reply_to: Option<&str>,
    ) -> EmoResult<SentRef> {
        let receiver = parse_user_target(conversation_id)?;
        if !self.config.allows_receiver(receiver) {
            return Err(EmoError::NotPermitted);
        }
        if reply_to.is_some() {
            return Err(EmoError::InvalidInput(
                "Viber reply references are unsupported".into(),
            ));
        }
        let text = std::str::from_utf8(text.as_bytes())
            .map_err(|_| EmoError::InvalidInput("Viber text must be UTF-8".into()))?;
        if text.is_empty() || text.chars().count() > MAX_TEXT_CHARS {
            return Err(EmoError::InvalidInput(
                "Viber text must contain 1..=7000 Unicode characters".into(),
            ));
        }
        if !self.connected.load(Ordering::SeqCst) {
            return Err(EmoError::Channel(
                "Viber outbound is not ready; run emo-daemon readiness first".into(),
            ));
        }
        let message_id = match self
            .transport
            .send_text(receiver, self.config.sender_name(), text)
            .await
        {
            Ok(message_id) => message_id,
            Err(TransportError::Api { code: 2 }) => {
                self.connected.store(false, Ordering::SeqCst);
                return Err(TransportError::Api { code: 2 }.into());
            }
            Err(error) => return Err(error.into()),
        };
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
            "Viber file sends are unsupported in the safe outbound slice".into(),
        ))
    }

    async fn download_file(
        &self,
        _attachment: &AttachmentRef,
        _destination: &Path,
    ) -> EmoResult<u64> {
        Err(EmoError::Channel(
            "Viber downloads are unsupported while inbound is blocked".into(),
        ))
    }
}

#[async_trait]
impl Channel for ViberChannel {
    async fn connect(&self) -> EmoResult<()> {
        ViberChannel::connect(self).await
    }

    fn info(&self) -> ChannelInfo {
        ChannelInfo {
            id: self.id().into(),
            display_name: "Viber".into(),
            connected: self.connected.load(Ordering::SeqCst),
            degraded: false,
            can_send_text: true,
            can_send_file: false,
            can_download: false,
            readiness: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    use crate::transport::{TransportError, ViberTransport};

    struct RecordingTransport {
        readiness_calls: AtomicUsize,
        send_calls: AtomicUsize,
        last_size: AtomicUsize,
        fail_readiness: bool,
        fail_send_with_auth_error: bool,
    }

    impl RecordingTransport {
        fn new(fail_readiness: bool) -> Arc<Self> {
            Arc::new(Self {
                readiness_calls: AtomicUsize::new(0),
                send_calls: AtomicUsize::new(0),
                last_size: AtomicUsize::new(0),
                fail_readiness,
                fail_send_with_auth_error: false,
            })
        }

        fn with_send_auth_error() -> Arc<Self> {
            Arc::new(Self {
                readiness_calls: AtomicUsize::new(0),
                send_calls: AtomicUsize::new(0),
                last_size: AtomicUsize::new(0),
                fail_readiness: false,
                fail_send_with_auth_error: true,
            })
        }
    }

    #[async_trait]
    impl ViberTransport for RecordingTransport {
        async fn account_info(&self) -> Result<(), TransportError> {
            self.readiness_calls.fetch_add(1, Ordering::SeqCst);
            if self.fail_readiness {
                Err(TransportError::Api { code: 2 })
            } else {
                Ok(())
            }
        }

        async fn send_text(
            &self,
            _receiver: &str,
            _sender_name: &str,
            text: &str,
        ) -> Result<String, TransportError> {
            self.send_calls.fetch_add(1, Ordering::SeqCst);
            self.last_size.store(text.len(), Ordering::SeqCst);
            if self.fail_send_with_auth_error {
                Err(TransportError::Api { code: 2 })
            } else {
                Ok("42".into())
            }
        }
    }

    fn config() -> ViberConfig {
        ViberConfig::new("test-secret-token", "emo", vec!["receiver123=".into()])
    }

    #[tokio::test]
    async fn readiness_is_required_before_explicit_authorized_send() {
        let transport = RecordingTransport::new(false);
        let channel = ViberChannel::with_transport(config(), transport.clone()).unwrap();
        assert!(!channel.info().connected);
        let text = SecretBytes::from_text("hello");
        assert!(
            channel
                .send_text("user:receiver123=", &text, None)
                .await
                .is_err()
        );
        assert_eq!(transport.send_calls.load(Ordering::SeqCst), 0);
        channel.connect().await.unwrap();
        channel.connect().await.unwrap();
        assert_eq!(transport.readiness_calls.load(Ordering::SeqCst), 1);
        assert!(channel.info().connected);
        let sent = channel
            .send_text("user:receiver123=", &text, None)
            .await
            .unwrap();
        assert_eq!(sent.message_id, "42");
        assert_eq!(sent.size, 5);
        assert_eq!(transport.send_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn unauthorized_targets_and_unsupported_operations_never_reach_transport() {
        let transport = RecordingTransport::new(false);
        let channel = ViberChannel::with_transport(config(), transport.clone()).unwrap();
        channel.connect().await.unwrap();
        let text = SecretBytes::from_text("hello");
        assert!(channel.send_text("user:other=", &text, None).await.is_err());
        assert!(
            channel
                .send_text("receiver123=", &text, None)
                .await
                .is_err()
        );
        assert!(channel.send_text("user:*", &text, None).await.is_err());
        assert!(
            channel
                .send_text("user:receiver123=", &text, Some("ref"))
                .await
                .is_err()
        );
        assert!(
            channel
                .send_file("user:receiver123=", "a.txt", &text, None)
                .await
                .is_err()
        );
        assert!(
            channel
                .download_file(
                    &AttachmentRef {
                        file_key: "fixture".into(),
                        file_name: Some("a.txt".into()),
                        message_id: "1".into(),
                        file_type: Some("text/plain".into()),
                    },
                    Path::new("unused"),
                )
                .await
                .is_err()
        );
        assert_eq!(transport.send_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn receive_stays_pending_until_shutdown() {
        let channel =
            ViberChannel::with_transport(config(), RecordingTransport::new(false)).unwrap();
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), channel.next_event())
                .await
                .is_err()
        );
        channel.shutdown().await;
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_millis(100), channel.next_event())
                .await
                .unwrap(),
            None
        );
        assert!(!channel.info().connected);
    }

    #[tokio::test]
    async fn readiness_failure_is_fail_closed_and_redacted() {
        let channel =
            ViberChannel::with_transport(config(), RecordingTransport::new(true)).unwrap();
        let error = channel.connect().await.unwrap_err().to_string();
        assert!(error.contains("code 2"));
        assert!(!channel.info().connected);
        assert!(
            channel
                .send_text("user:receiver123=", &SecretBytes::from_text("hello"), None)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn send_auth_failure_clears_readiness_until_rechecked() {
        let transport = RecordingTransport::with_send_auth_error();
        let channel = ViberChannel::with_transport(config(), transport.clone()).unwrap();
        channel.connect().await.unwrap();
        assert!(channel.info().connected);

        let error = channel
            .send_text("user:receiver123=", &SecretBytes::from_text("hello"), None)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("code 2"));
        assert!(!channel.info().connected);
        assert!(
            channel
                .send_text("user:receiver123=", &SecretBytes::from_text("hello"), None)
                .await
                .is_err()
        );
        assert_eq!(transport.send_calls.load(Ordering::SeqCst), 1);

        channel.connect().await.unwrap();
        assert!(channel.info().connected);
        assert_eq!(transport.readiness_calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn invalid_utf8_and_text_bounds_are_rejected() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let channel = runtime.block_on(async {
            let channel =
                ViberChannel::with_transport(config(), RecordingTransport::new(false)).unwrap();
            channel.connect().await.unwrap();
            channel
        });
        let invalid = SecretBytes::new(vec![0xff]);
        assert!(
            runtime
                .block_on(channel.send_text("user:receiver123=", &invalid, None))
                .is_err()
        );
        let empty = SecretBytes::from_text("");
        assert!(
            runtime
                .block_on(channel.send_text("user:receiver123=", &empty, None))
                .is_err()
        );
        let oversized = SecretBytes::from_text("界".repeat(MAX_TEXT_CHARS + 1));
        assert!(
            runtime
                .block_on(channel.send_text("user:receiver123=", &oversized, None))
                .is_err()
        );
    }
}
