use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use emo_core::{
    AttachmentRef, Channel, ChannelSender, DEFAULT_MAX_MESSAGE_BYTES, EmoError, EventSource,
    SecretBytes,
};

use super::channel::MessengerChannel;
use super::config::{MessengerConfig, RECEIVE_REASON_CODE};
use super::transport::{MessengerTransport, TransportError};

#[derive(Debug, PartialEq, Eq)]
struct SentCall {
    psid: String,
    text: String,
    reply_to: String,
}

#[derive(Default)]
struct MockTransport {
    calls: Mutex<Vec<SentCall>>,
}

#[async_trait]
impl MessengerTransport for MockTransport {
    async fn send_text(
        &self,
        psid: &str,
        text: &str,
        reply_to: &str,
    ) -> Result<String, TransportError> {
        self.calls.lock().unwrap().push(SentCall {
            psid: psid.into(),
            text: text.into(),
            reply_to: reply_to.into(),
        });
        Ok("mid.fixture-channel".into())
    }
}

fn channel() -> (
    std::sync::Arc<MessengerChannel>,
    std::sync::Arc<MockTransport>,
) {
    let config = MessengerConfig::new(
        "fixture-page-token",
        "123456789",
        "111222333,444555666",
        true,
    )
    .unwrap();
    let transport = std::sync::Arc::new(MockTransport::default());
    let channel = MessengerChannel::with_transport(config, transport.clone()).unwrap();
    (channel, transport)
}

#[tokio::test]
async fn sends_only_authorized_text_replies() {
    let (channel, transport) = channel();
    let sent = channel
        .send_text(
            "psid:111222333",
            &SecretBytes::from_text("fixture text"),
            Some("mid.123_abc"),
        )
        .await
        .unwrap();
    assert_eq!(sent.channel, "messenger");
    assert_eq!(sent.conversation_id, "psid:111222333");
    assert_eq!(sent.message_id, "mid.fixture-channel");
    assert_eq!(sent.size, "fixture text".len());
    assert_eq!(
        *transport.calls.lock().unwrap(),
        vec![SentCall {
            psid: "111222333".into(),
            text: "fixture text".into(),
            reply_to: "mid.123_abc".into(),
        }]
    );
}

#[tokio::test]
async fn rejects_unauthorized_or_malformed_targets_before_transport() {
    let (channel, transport) = channel();
    assert!(matches!(
        channel
            .send_text(
                "psid:999999999",
                &SecretBytes::from_text("fixture"),
                Some("mid.1")
            )
            .await,
        Err(EmoError::NotPermitted)
    ));
    for target in ["111222333", "psid:", "psid:abc"] {
        assert!(matches!(
            channel
                .send_text(target, &SecretBytes::from_text("fixture"), Some("mid.1"))
                .await,
            Err(EmoError::InvalidInput(message))
                if message == "Messenger targets must use psid:<PSID>"
        ));
    }
    assert!(transport.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn requires_reply_and_validates_text_without_network() {
    let (channel, transport) = channel();
    assert!(
        channel
            .send_text("psid:111222333", &SecretBytes::from_text("fixture"), None)
            .await
            .is_err()
    );
    assert!(
        channel
            .send_text(
                "psid:111222333",
                &SecretBytes::from_text("fixture"),
                Some("bad mid")
            )
            .await
            .is_err()
    );
    assert!(
        channel
            .send_text(
                "psid:111222333",
                &SecretBytes::new(vec![0xff]),
                Some("mid.1")
            )
            .await
            .is_err()
    );
    assert!(
        channel
            .send_text("psid:111222333", &SecretBytes::from_text(""), Some("mid.1"))
            .await
            .is_err()
    );
    let oversized = channel
        .send_text(
            "psid:111222333",
            &SecretBytes::new(vec![b'x'; DEFAULT_MAX_MESSAGE_BYTES + 1]),
            Some("mid.1"),
        )
        .await;
    match oversized {
        Err(EmoError::MessageTooLarge { size, limit }) => assert_eq!(
            (size, limit),
            (DEFAULT_MAX_MESSAGE_BYTES + 1, DEFAULT_MAX_MESSAGE_BYTES)
        ),
        other => panic!("expected MessageTooLarge, got {other:?}"),
    }
    assert!(transport.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn attachments_and_receive_fail_closed() {
    let (channel, _) = channel();
    assert!(
        channel
            .send_file(
                "psid:111222333",
                "fixture.txt",
                &SecretBytes::from_text("fixture"),
                Some("mid.1")
            )
            .await
            .is_err()
    );
    assert!(
        channel
            .download_file(
                &AttachmentRef {
                    file_key: "fixture-key".into(),
                    file_name: Some("fixture.txt".into()),
                    message_id: "mid.1".into(),
                    file_type: Some("file".into()),
                },
                std::path::Path::new("/tmp/emo-messenger-fixture-download"),
            )
            .await
            .is_err()
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(20), channel.next_event())
            .await
            .is_err()
    );
    let readiness = channel.readiness();
    assert!(readiness.outbound_configured);
    assert!(readiness.send_authorized);
    assert!(!readiness.receive_available);
    assert_eq!(readiness.receive_reason_code, RECEIVE_REASON_CODE);
}

#[tokio::test]
async fn connect_is_local_idempotent_and_does_not_imply_receive() {
    let (channel, transport) = channel();
    assert!(!channel.info().connected);
    channel.connect().await.unwrap();
    channel.connect().await.unwrap();
    let info = channel.info();
    assert!(info.connected);
    assert!(info.can_send_text);
    assert!(!info.can_send_file);
    assert!(!info.can_download);
    assert!(!channel.readiness().receive_available);
    assert!(transport.calls.lock().unwrap().is_empty());
    channel.shutdown().await;
    assert!(!channel.info().connected);
}
