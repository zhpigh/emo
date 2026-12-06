use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use emo_core::{
    AttachmentRef, Channel, ChannelInfo, ChannelSender, DEFAULT_MAX_MESSAGE_BYTES, EmoError,
    EmoResult, EventSource, InboundMessage, SecretBytes, SentRef, now_unix_ms,
};

use crate::config::{
    MessengerConfig, MessengerReadiness, validate_message_id, validate_numeric_id,
};
use crate::transport::{HttpTransport, MessengerTransport};

/// Official Messenger outbound-only channel. Receive remains unavailable while
/// public ingress and cloud relays are paused.
pub struct MessengerChannel {
    config: MessengerConfig,
    transport: Arc<dyn MessengerTransport>,
    connected: AtomicBool,
}

impl MessengerChannel {
    pub fn new(config: MessengerConfig) -> EmoResult<Arc<Self>> {
        let transport = Arc::new(HttpTransport::new(config.clone())?);
        Self::with_transport(config, transport)
    }

    /// Test/recording seam. Construction performs no network I/O.
    #[doc(hidden)]
    pub fn with_transport(
        config: MessengerConfig,
        transport: Arc<dyn MessengerTransport>,
    ) -> EmoResult<Arc<Self>> {
        config.validate()?;
        Ok(Arc::new(Self {
            config,
            transport,
            connected: AtomicBool::new(false),
        }))
    }

    /// Local initialization only. The daemon calls this after acquiring its
    /// exclusive home lock; no inbound connection or network request is started.
    pub async fn connect(&self) -> EmoResult<()> {
        self.connected.store(true, Ordering::SeqCst);
        Ok(())
    }

    pub fn readiness(&self) -> MessengerReadiness {
        self.config.readiness()
    }
}

#[async_trait]
impl EventSource for MessengerChannel {
    fn id(&self) -> &str {
        "messenger"
    }

    async fn next_event(&self) -> Option<InboundMessage> {
        // There is deliberately no approved Messenger inbound path in this
        // slice. Pending forever is fail-closed and never fabricates an event.
        std::future::pending().await
    }

    async fn shutdown(&self) {
        self.connected.store(false, Ordering::SeqCst);
    }
}

#[async_trait]
impl ChannelSender for MessengerChannel {
    async fn send_text(
        &self,
        conversation_id: &str,
        text: &SecretBytes,
        reply_to: Option<&str>,
    ) -> EmoResult<SentRef> {
        let psid = parse_psid_target(conversation_id)?;
        if !self.config.allows_psid(psid) {
            return Err(EmoError::NotPermitted);
        }
        let reply_to = reply_to.ok_or_else(|| {
            EmoError::InvalidInput(
                "Messenger safe-slice sends require an explicit reply message id".into(),
            )
        })?;
        validate_message_id(reply_to)?;
        let text = std::str::from_utf8(text.as_bytes())
            .map_err(|_| EmoError::InvalidInput("Messenger text must be UTF-8".into()))?;
        if text.is_empty() {
            return Err(EmoError::InvalidInput(
                "Messenger text must not be empty".into(),
            ));
        }
        if text.len() > DEFAULT_MAX_MESSAGE_BYTES {
            return Err(EmoError::MessageTooLarge {
                size: text.len(),
                limit: DEFAULT_MAX_MESSAGE_BYTES,
            });
        }
        let message_id = self.transport.send_text(psid, text, reply_to).await?;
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
            "Messenger attachment sends are not implemented in the safe outbound slice".into(),
        ))
    }

    async fn download_file(
        &self,
        _attachment: &AttachmentRef,
        _destination: &Path,
    ) -> EmoResult<u64> {
        Err(EmoError::Channel(
            "Messenger attachment downloads are not implemented in the safe outbound slice".into(),
        ))
    }
}

#[async_trait]
impl Channel for MessengerChannel {
    async fn connect(&self) -> EmoResult<()> {
        MessengerChannel::connect(self).await
    }

    fn info(&self) -> ChannelInfo {
        ChannelInfo {
            id: self.id().into(),
            display_name: "Messenger".into(),
            connected: self.connected.load(Ordering::SeqCst),
            degraded: false,
            can_send_text: true,
            can_send_file: false,
            can_download: false,
            readiness: None,
        }
    }
}

pub fn parse_psid_target(target: &str) -> EmoResult<&str> {
    let psid = target
        .strip_prefix("psid:")
        .ok_or_else(|| EmoError::InvalidInput("Messenger targets must use psid:<PSID>".into()))?;
    validate_numeric_id(psid, "Messenger PSID")?;
    Ok(psid)
}
