//! Offline contract tests between the real Telegram adapter and an
//! official-shape Bot API fake.
//!
//! The fake is reached only through the crate's documented `TelegramTransport`
//! seam (`TelegramChannel::with_transport`). It sends and receives the official
//! Bot API envelope (`ok` / `result` / `error_code`) and parses responses with
//! the crate's real `parse_api_response`. No socket is opened, no credential is
//! read, and the synthetic token and markers below never leave this process.
//!
//! The HTTP request layer is intentionally not exercised: production requests
//! are pinned to `https://api.telegram.org` and the crate accepts no base-URL
//! override. Request-body shape and response parsing are covered by the crate's
//! unit tests; these tests exercise the adapter against the transport boundary.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use emo_channel_telegram::{
    TelegramChannel, TelegramConfig, TelegramTransport, TransportError, parse_api_response,
};
use emo_core::{Channel, ChannelSender, EmoError, EventSource, SecretBytes};
use serde_json::{Value, json};

const TOKEN: &str = "123456:emo-contract-secret";
const INBOUND_MARKER: &str = "EMO-TELEGRAM-CONTRACT-INBOUND-MARKER";
const REPLY_MARKER: &str = "EMO-TELEGRAM-CONTRACT-REPLY-MARKER";
const FIRST_SENT_MESSAGE_ID: i64 = 9001;
const UNAUTHORIZED_BODY: &[u8] =
    br#"{"ok":false,"error_code":401,"description":"Unauthorized synthetic contract response"}"#;

#[derive(Clone, Debug, PartialEq, Eq)]
struct SendRequest {
    chat_id: i64,
    text: String,
    reply_to: Option<i64>,
    message_thread_id: Option<i64>,
}

struct FakeBotApiState {
    updates: VecDeque<Vec<u8>>,
    update_calls: Vec<(Option<i64>, u32)>,
    sends: Vec<SendRequest>,
    send_attempts: usize,
    authorized: bool,
    next_message_id: i64,
}

impl Default for FakeBotApiState {
    fn default() -> Self {
        Self {
            updates: VecDeque::new(),
            update_calls: Vec::new(),
            sends: Vec::new(),
            send_attempts: 0,
            authorized: false,
            next_message_id: FIRST_SENT_MESSAGE_ID,
        }
    }
}

struct FakeBotApi {
    state: Mutex<FakeBotApiState>,
}

impl FakeBotApi {
    fn authorized() -> Self {
        Self {
            state: Mutex::new(FakeBotApiState {
                authorized: true,
                ..FakeBotApiState::default()
            }),
        }
    }

    fn unauthorized() -> Self {
        Self {
            state: Mutex::new(FakeBotApiState::default()),
        }
    }

    fn queue_updates(&self, updates: &[Value]) {
        let body = serde_json::to_vec(&json!({"ok": true, "result": updates}))
            .expect("official update envelope must serialize");
        self.state.lock().unwrap().updates.push_back(body);
    }

    fn update_calls(&self) -> Vec<(Option<i64>, u32)> {
        self.state.lock().unwrap().update_calls.clone()
    }

    fn sends(&self) -> Vec<SendRequest> {
        self.state.lock().unwrap().sends.clone()
    }

    fn send_attempts(&self) -> usize {
        self.state.lock().unwrap().send_attempts
    }
}

fn official_error(body: &[u8], status: u16) -> TransportError {
    match parse_api_response(status, None, body) {
        Ok(_) => TransportError::Malformed,
        Err(error) => error,
    }
}

fn official_result(body: &[u8]) -> Result<Vec<Value>, TransportError> {
    let envelope = parse_api_response(200, None, body)?;
    envelope
        .get("result")
        .and_then(Value::as_array)
        .cloned()
        .ok_or(TransportError::Malformed)
}

#[async_trait]
impl TelegramTransport for FakeBotApi {
    async fn get_updates(
        &self,
        offset: Option<i64>,
        timeout_seconds: u32,
    ) -> Result<Vec<Value>, TransportError> {
        let body = {
            let mut state = self.state.lock().unwrap();
            state.update_calls.push((offset, timeout_seconds));
            if !state.authorized {
                return Err(official_error(UNAUTHORIZED_BODY, 401));
            }
            state.updates.pop_front()
        };
        match body {
            Some(body) => official_result(&body),
            None => std::future::pending().await,
        }
    }

    async fn send_text(
        &self,
        chat_id: i64,
        text: &str,
        reply_to: Option<i64>,
        message_thread_id: Option<i64>,
    ) -> Result<String, TransportError> {
        let response = {
            let mut state = self.state.lock().unwrap();
            state.send_attempts += 1;
            if !state.authorized {
                Err(official_error(UNAUTHORIZED_BODY, 401))
            } else {
                state.sends.push(SendRequest {
                    chat_id,
                    text: text.to_owned(),
                    reply_to,
                    message_thread_id,
                });
                let message_id = state.next_message_id;
                state.next_message_id += 1;
                Ok(serde_json::to_vec(&json!({
                    "ok": true,
                    "result": {
                        "message_id": message_id,
                        "date": 1_784_599_205_i64,
                        "chat": {"id": chat_id, "type": "private"},
                        "text": text
                    }
                }))
                .expect("official send envelope must serialize"))
            }
        };
        let body = response?;
        let envelope = parse_api_response(200, None, &body)?;
        envelope
            .pointer("/result/message_id")
            .and_then(Value::as_i64)
            .map(|id| id.to_string())
            .ok_or(TransportError::Malformed)
    }
}

fn channel(fake: &Arc<FakeBotApi>) -> Arc<TelegramChannel> {
    let transport: Arc<dyn TelegramTransport> = fake.clone();
    TelegramChannel::with_transport(TelegramConfig::new(TOKEN), transport).unwrap()
}

#[tokio::test]
async fn receive_and_reply_cross_the_official_bot_api_contract() {
    let fake = Arc::new(FakeBotApi::authorized());
    let mut update: Value =
        serde_json::from_str(include_str!("fixtures/private_text.json")).unwrap();
    update["message"]["text"] = json!(INBOUND_MARKER);
    fake.queue_updates(&[update]);

    let channel = channel(&fake);
    channel.connect().await.unwrap();

    let inbound = tokio::time::timeout(Duration::from_secs(2), channel.next_event())
        .await
        .expect("the official update envelope must reach the adapter")
        .expect("the adapter must normalize the private text message");
    assert_eq!(inbound.body.as_bytes(), INBOUND_MARKER.as_bytes());
    assert_eq!(inbound.envelope.source, "telegram");
    assert_eq!(inbound.envelope.conversation_id, "chat:424242");
    assert_eq!(inbound.envelope.message_id, "chat:424242:7");
    assert!(
        !format!("{inbound:?}").contains(INBOUND_MARKER),
        "inbound debug output must redact the body"
    );

    let sent = channel
        .send_text(
            &inbound.envelope.conversation_id,
            &SecretBytes::from_text(REPLY_MARKER),
            Some(inbound.envelope.message_id.as_str()),
        )
        .await
        .unwrap();
    assert_eq!(sent.channel, "telegram");
    assert_eq!(sent.conversation_id, "chat:424242");
    assert_eq!(sent.message_id, FIRST_SENT_MESSAGE_ID.to_string());
    assert_eq!(sent.size, REPLY_MARKER.len());
    assert!(
        !format!("{sent:?}").contains(REPLY_MARKER),
        "sent metadata must not contain the body"
    );

    assert_eq!(
        fake.sends(),
        vec![SendRequest {
            chat_id: 424242,
            text: REPLY_MARKER.into(),
            reply_to: Some(7),
            message_thread_id: None,
        }]
    );

    for _ in 0..100 {
        if fake
            .update_calls()
            .iter()
            .any(|(offset, _)| *offset == Some(101))
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let calls = fake.update_calls();
    assert_eq!(calls[0], (None, 30));
    assert!(
        calls.iter().any(|(offset, _)| *offset == Some(101)),
        "the adapter must advance the offset after delivering the batch: {calls:?}"
    );

    channel.shutdown().await;
}

#[tokio::test]
async fn unauthorized_service_rejects_send_explicitly_without_echoing_the_body() {
    let fake = Arc::new(FakeBotApi::unauthorized());
    let channel = channel(&fake);

    let error = channel
        .send_text("chat:424242", &SecretBytes::from_text(REPLY_MARKER), None)
        .await
        .unwrap_err();
    match &error {
        EmoError::Channel(message) => {
            assert!(message.contains("401"), "unexpected error: {message}")
        }
        other => panic!("expected an explicit channel rejection, got {other:?}"),
    }
    assert!(
        !error.to_string().contains(REPLY_MARKER),
        "the rejection must not echo the outbound body"
    );
    assert!(
        fake.sends().is_empty(),
        "a rejected send is not a sent message"
    );
    assert_eq!(fake.send_attempts(), 1);
}

#[tokio::test]
async fn unauthorized_poll_emits_no_message_and_never_reports_connected() {
    let fake = Arc::new(FakeBotApi::unauthorized());
    let channel = channel(&fake);
    channel.connect().await.unwrap();

    for _ in 0..100 {
        if !fake.update_calls().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(
        !fake.update_calls().is_empty(),
        "the poller must attempt the official getUpdates call"
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(100), channel.next_event())
            .await
            .is_err(),
        "an unauthorized poll must not emit an inbound message"
    );
    assert!(
        !channel.info().connected,
        "a rejected poll is not connected"
    );

    channel.shutdown().await;
}

#[test]
fn invalid_local_authorization_is_rejected_before_any_service_call() {
    let fake = Arc::new(FakeBotApi::authorized());
    let transport: Arc<dyn TelegramTransport> = fake.clone();
    match TelegramChannel::with_transport(TelegramConfig::new("not-a-botfather-token"), transport) {
        Err(EmoError::InvalidInput(message)) => {
            assert!(
                message.contains("numeric-id:secret"),
                "unexpected error: {message}"
            );
        }
        Err(other) => panic!("unexpected error: {other}"),
        Ok(_) => panic!("an invalid token must be rejected locally"),
    }
    assert!(fake.update_calls().is_empty());
    assert_eq!(fake.send_attempts(), 0);
}
