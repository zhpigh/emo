use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use emo_core::{ChannelSender, EmoError, EventSource, SecretBytes};

use crate::channel::MastodonChannel;
use crate::config::{DEFAULT_POLL_INTERVAL_MS, MastodonConfig};
use crate::normalize::{NotificationPage, StatusVisibility};
use crate::transport::{MastodonTransport, TransportError};

const NOTIFICATIONS_FIXTURE: &str = include_str!("../tests/fixtures/notifications.json");

struct FakeTransport {
    pages: Mutex<VecDeque<Result<NotificationPage, TransportError>>>,
    requests: Mutex<Vec<Option<String>>>,
    sends: Mutex<Vec<(String, String, String)>>,
}

#[async_trait]
impl MastodonTransport for FakeTransport {
    async fn mention_notifications(
        &self,
        max_id: Option<&str>,
    ) -> Result<NotificationPage, TransportError> {
        self.requests
            .lock()
            .unwrap()
            .push(max_id.map(str::to_owned));
        self.pages.lock().unwrap().pop_front().unwrap_or_else(|| {
            Ok(NotificationPage {
                notifications: Vec::new(),
                next_max_id: None,
            })
        })
    }

    async fn create_status(
        &self,
        text: &str,
        reply_to: &str,
        visibility: &str,
    ) -> Result<String, TransportError> {
        self.sends.lock().unwrap().push((
            text.to_owned(),
            reply_to.to_owned(),
            visibility.to_owned(),
        ));
        Ok("1000".into())
    }
}

fn fake_transport(pages: Vec<Result<NotificationPage, TransportError>>) -> Arc<FakeTransport> {
    Arc::new(FakeTransport {
        pages: Mutex::new(pages.into()),
        requests: Mutex::new(Vec::new()),
        sends: Mutex::new(Vec::new()),
    })
}

fn config(allow_send: bool, accounts: &[&str]) -> MastodonConfig {
    MastodonConfig::new(
        "https://mastodon.example",
        "synthetic-token",
        allow_send,
        StatusVisibility::Unlisted,
        accounts.iter().map(|id| (*id).to_owned()),
        Duration::from_millis(DEFAULT_POLL_INTERVAL_MS),
    )
}

#[tokio::test]
async fn fixtures_parse_and_normalize_without_network_or_persistence() {
    let value: serde_json::Value = serde_json::from_str(NOTIFICATIONS_FIXTURE).unwrap();
    let page =
        crate::transport::parse_notifications_bytes(NOTIFICATIONS_FIXTURE.as_bytes()).unwrap();
    assert_eq!(value.as_array().unwrap().len(), 2);
    assert_eq!(page.notifications.len(), 1);
    let transport = fake_transport(vec![Ok(page)]);
    let channel = MastodonChannel::with_transport(config(false, &[]), transport.clone()).unwrap();
    channel.connect().await.unwrap();
    let event = tokio::time::timeout(Duration::from_secs(1), channel.next_event())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(event.envelope.conversation_id, "mention:7");
    assert_eq!(event.envelope.message_id, "mention:7:99");
    assert_eq!(event.envelope.sender_hash.len(), 64);
    assert_eq!(event.envelope.mentions, ["8"]);
    assert_eq!(event.body.as_bytes(), b"Hello from a fixture");
    assert!(!format!("{event:?}").contains("Hello from a fixture"));
    assert_eq!(transport.requests.lock().unwrap().as_slice(), &[None]);
    channel.shutdown().await;
}

#[tokio::test]
async fn sends_use_the_documented_form_and_explicit_visibility() {
    let transport = fake_transport(Vec::new());
    let channel = MastodonChannel::with_transport(config(true, &["7"]), transport.clone()).unwrap();
    assert!(matches!(
        channel
            .send_text(
                "mention:7",
                &SecretBytes::from_text("synthetic outbound"),
                Some("mention:7:fabricated")
            )
            .await,
        Err(EmoError::NotPermitted)
    ));
    assert!(
        channel.enqueue_notification(crate::normalize::MastodonNotification {
            id: "1".into(),
            status_id: "99".into(),
            account_id: "7".into(),
            body: zeroize::Zeroizing::new("synthetic inbound".into()),
            reply_to: None,
            mentions: Vec::new(),
            created_at_ms: 1_796_560_496_000,
        })
    );
    assert!(
        !channel.enqueue_notification(crate::normalize::MastodonNotification {
            id: "1".into(),
            status_id: "fabricated".into(),
            account_id: "7".into(),
            body: zeroize::Zeroizing::new("duplicate synthetic inbound".into()),
            reply_to: None,
            mentions: Vec::new(),
            created_at_ms: 1_796_560_496_000,
        })
    );
    assert!(matches!(
        channel
            .send_text(
                "mention:7",
                &SecretBytes::from_text("synthetic outbound"),
                Some("mention:7:fabricated")
            )
            .await,
        Err(EmoError::NotPermitted)
    ));
    let sent = channel
        .send_text(
            "mention:7",
            &SecretBytes::from_text("synthetic outbound"),
            Some("mention:7:99"),
        )
        .await
        .unwrap();
    assert_eq!(sent.channel, "mastodon");
    assert_eq!(sent.message_id, "1000");
    assert_eq!(
        transport.sends.lock().unwrap().as_slice(),
        &[(
            "synthetic outbound".to_owned(),
            "99".to_owned(),
            "unlisted".to_owned()
        )]
    );
    assert!(matches!(
        channel
            .send_file("mention:7", "x", &SecretBytes::from_text("x"), None)
            .await,
        Err(EmoError::Channel(_))
    ));
}
