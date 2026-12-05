use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use emo_core::{Channel, ChannelSender, EventSource, MessageKind, SecretBytes};
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};

use super::channel::{
    EVENT_QUEUE_CAPACITY, TelegramChannel, parse_chat_id, parse_message_ref, parse_update,
    run_poll_loop,
};
use super::config::TelegramConfig;
use super::transport::{TelegramTransport, TransportError};

const PRIVATE: &str = include_str!("../tests/fixtures/private_text.json");
const GROUP: &str = include_str!("../tests/fixtures/group_reply_text.json");

fn fixture(value: &str) -> Value {
    serde_json::from_str(value).unwrap()
}

#[derive(Default)]
struct MockTransport {
    script: Mutex<VecDeque<Result<Vec<Value>, TransportError>>>,
    polls: Mutex<Vec<(Option<i64>, u32)>>,
    sends: Mutex<Vec<(i64, String, Option<i64>)>>,
}

impl MockTransport {
    fn scripted(script: Vec<Result<Vec<Value>, TransportError>>) -> Self {
        Self {
            script: Mutex::new(script.into()),
            ..Self::default()
        }
    }
}

#[async_trait]
impl TelegramTransport for MockTransport {
    async fn get_updates(
        &self,
        offset: Option<i64>,
        timeout_seconds: u32,
    ) -> Result<Vec<Value>, TransportError> {
        self.polls.lock().unwrap().push((offset, timeout_seconds));
        let scripted = self.script.lock().unwrap().pop_front();
        match scripted {
            Some(result) => result,
            None => std::future::pending().await,
        }
    }

    async fn send_text(
        &self,
        chat_id: i64,
        text: &str,
        reply_to: Option<i64>,
    ) -> Result<String, TransportError> {
        self.sends
            .lock()
            .unwrap()
            .push((chat_id, text.to_owned(), reply_to));
        Ok("99".into())
    }
}

fn config() -> TelegramConfig {
    TelegramConfig::new("123456:fixture-secret")
}

fn channel(transport: Arc<MockTransport>) -> Arc<TelegramChannel> {
    TelegramChannel::with_transport(config(), transport).unwrap()
}

#[test]
fn parses_private_text_with_chat_scoped_identifiers() {
    let message = parse_update(&fixture(PRIVATE)).unwrap();
    assert_eq!(message.envelope.source, "telegram");
    assert_eq!(message.envelope.conversation_id, "chat:424242");
    assert_eq!(message.envelope.message_id, "chat:424242:7");
    assert_eq!(message.envelope.kind, MessageKind::Text);
    assert_eq!(message.envelope.timestamp, 1_784_599_200_000);
    assert_eq!(message.body.as_bytes(), b"hello from Telegram private");
    assert_eq!(message.envelope.size, message.body.len());
    assert!(message.envelope.reply_to.is_none());
    assert!(message.attachments.is_empty());
    assert!(!format!("{:?}", message.body).contains("hello from Telegram"));
}

#[test]
fn parses_group_reply_and_unicode_mentions() {
    let message = parse_update(&fixture(GROUP)).unwrap();
    assert_eq!(message.envelope.conversation_id, "chat:-1001234567890");
    assert_eq!(
        message.envelope.reply_to.as_deref(),
        Some("chat:-1001234567890:6")
    );
    assert_eq!(message.envelope.mentions, vec!["@fixture_bot", "515151"]);
}

#[test]
fn rejects_bots_media_unsupported_chats_and_malformed_ids() {
    let original = fixture(PRIVATE);
    let mut bot = original.clone();
    bot["message"]["from"]["is_bot"] = json!(true);
    assert!(parse_update(&bot).is_none());

    let mut media = original.clone();
    media["message"].as_object_mut().unwrap().remove("text");
    media["message"]["photo"] = json!([{ "file_id": "not-read" }]);
    assert!(parse_update(&media).is_none());

    let mut channel_post = original.clone();
    channel_post["message"]["chat"]["type"] = json!("channel");
    assert!(parse_update(&channel_post).is_none());

    let mut malformed = original;
    malformed["message"]["message_id"] = json!(0);
    assert!(parse_update(&malformed).is_none());
}

#[tokio::test]
async fn deduplicates_retried_updates_and_keeps_a_bounded_queue() {
    let first_channel = channel(Arc::new(MockTransport::default()));
    let update = fixture(PRIVATE);
    assert!(first_channel.enqueue_update(update.clone()));
    assert!(first_channel.enqueue_update(update));
    let first = first_channel.next_event().await.unwrap();
    assert_eq!(first.envelope.message_id, "chat:424242:7");
    assert!(
        tokio::time::timeout(Duration::from_millis(30), first_channel.next_event())
            .await
            .is_err()
    );

    let bounded_channel = channel(Arc::new(MockTransport::default()));
    for id in 0..EVENT_QUEUE_CAPACITY {
        assert!(bounded_channel.enqueue_update(json!({"update_id": id})));
    }
    assert!(!bounded_channel.enqueue_update(json!({"update_id": EVENT_QUEUE_CAPACITY})));
}

#[tokio::test]
async fn sends_text_and_scoped_replies_without_accepting_raw_targets() {
    let transport = Arc::new(MockTransport::default());
    let channel = channel(Arc::clone(&transport));
    let sent = channel
        .send_text(
            "chat:-1001234567890",
            &SecretBytes::from_text("reply"),
            Some("chat:-1001234567890:8"),
        )
        .await
        .unwrap();
    assert_eq!(sent.message_id, "99");
    assert_eq!(sent.channel, "telegram");
    assert_eq!(sent.size, 5);
    assert_eq!(
        *transport.sends.lock().unwrap(),
        vec![(-1001234567890, "reply".into(), Some(8))]
    );
    assert!(
        channel
            .send_text("424242", &SecretBytes::from_text("reply"), None)
            .await
            .is_err()
    );
    assert!(
        channel
            .send_text(
                "chat:-1001234567890",
                &SecretBytes::from_text("reply"),
                Some("chat:424242:8")
            )
            .await
            .is_err()
    );
    assert!(
        channel
            .send_text(
                "chat:424242",
                &SecretBytes::from_text("x".repeat(4097)),
                None
            )
            .await
            .is_err()
    );
}

#[test]
fn destination_and_reply_parsing_is_strict() {
    assert_eq!(parse_chat_id("chat:-100123").unwrap(), -100123);
    for invalid in ["-100123", "chat:0", "chat:1:2", "chat:abc", "chat:1\n"] {
        assert!(parse_chat_id(invalid).is_err());
    }
    assert_eq!(
        parse_message_ref("chat:-100123:8", "chat:-100123").unwrap(),
        8
    );
    assert!(parse_message_ref("chat:-100123:8", "chat:99").is_err());
    assert!(parse_message_ref("chat:-100123:0", "chat:-100123").is_err());
}

#[tokio::test]
async fn polling_advances_offset_and_reconnects_after_rate_limit() {
    let transport = Arc::new(MockTransport::scripted(vec![
        Err(TransportError::RateLimited {
            retry_after: Duration::from_millis(20),
        }),
        Ok(vec![fixture(PRIVATE), fixture(GROUP)]),
        Ok(vec![
            fixture(GROUP),
            json!({"update_id": 102, "message": {}}),
        ]),
    ]));
    let (sender, mut receiver) = mpsc::channel(8);
    let (stop_tx, stop_rx) = watch::channel(false);
    let connected = Arc::new(AtomicBool::new(false));
    let started = Instant::now();
    let task = tokio::spawn(run_poll_loop(
        Arc::clone(&transport) as Arc<dyn TelegramTransport>,
        sender,
        Arc::clone(&connected),
        stop_rx,
        Duration::from_millis(1),
    ));

    let _first = receiver.recv().await.unwrap();
    let _second = receiver.recv().await.unwrap();
    let _third = receiver.recv().await.unwrap();
    let _fourth = receiver.recv().await.unwrap();
    for _ in 0..100 {
        if transport.polls.lock().unwrap().len() == 4 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(started.elapsed() >= Duration::from_millis(20));
    assert_eq!(
        *transport.polls.lock().unwrap(),
        vec![(None, 30), (None, 30), (Some(102), 30), (Some(103), 30)]
    );
    assert!(connected.load(Ordering::SeqCst));
    stop_tx.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .unwrap()
        .unwrap();
    assert!(!connected.load(Ordering::SeqCst));
}

#[tokio::test]
async fn construction_is_offline_and_connect_starts_one_poller() {
    struct CountingTransport(AtomicUsize);

    #[async_trait]
    impl TelegramTransport for CountingTransport {
        async fn get_updates(
            &self,
            _offset: Option<i64>,
            _timeout_seconds: u32,
        ) -> Result<Vec<Value>, TransportError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            std::future::pending().await
        }

        async fn send_text(
            &self,
            _chat_id: i64,
            _text: &str,
            _reply_to: Option<i64>,
        ) -> Result<String, TransportError> {
            unreachable!()
        }
    }

    let transport = Arc::new(CountingTransport(AtomicUsize::new(0)));
    let channel = TelegramChannel::with_transport(config(), transport.clone()).unwrap();
    let trait_channel: Arc<dyn Channel> = channel.clone();
    assert_eq!(transport.0.load(Ordering::SeqCst), 0);
    assert!(!trait_channel.info().connected);
    trait_channel.connect().await.unwrap();
    trait_channel.connect().await.unwrap();
    for _ in 0..100 {
        if transport.0.load(Ordering::SeqCst) == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(transport.0.load(Ordering::SeqCst), 1);
    trait_channel.shutdown().await;
    assert!(!trait_channel.info().connected);
}
