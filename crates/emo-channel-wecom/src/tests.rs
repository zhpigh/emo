use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use emo_core::{
    AttachmentRef, Channel, ChannelSender, EmoError, EmoResult, EventSource, MessageKind,
    SecretBytes,
};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, mpsc};
use tokio_tungstenite::{accept_async, tungstenite::Message};

use super::channel::{MAX_MARKDOWN_BYTES, WecomChannel, parse_callback};
use super::config::{DEFAULT_WS_URL, ENV_BOT_ID, ENV_BOT_SECRET, ENV_WS_URL, WecomConfig};
use super::gateway::{
    GatewayCommand, GatewayEvent, WecomGatewayConnector, WecomGatewaySession, WecomStreamEvent,
    connect_session, decode_frame, run_gateway,
};
use super::transport::{Destination, GatewayTransport, SendTarget, WecomTransport};

const TEXT: &str = include_str!("../tests/fixtures/text.json");
const GROUP_MIXED: &str = include_str!("../tests/fixtures/group_mixed.json");
const ENTER_CHAT: &str = include_str!("../tests/fixtures/enter_chat.json");

fn fixture(value: &str) -> Value {
    serde_json::from_str(value).unwrap()
}

fn config() -> WecomConfig {
    WecomConfig::new("bot_test", "secret-value", DEFAULT_WS_URL)
}

struct MockTransport {
    texts: Mutex<Vec<(SendTarget, String)>>,
    files: AtomicUsize,
    downloads: AtomicUsize,
}

impl MockTransport {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            texts: Mutex::new(Vec::new()),
            files: AtomicUsize::new(0),
            downloads: AtomicUsize::new(0),
        })
    }
}

#[async_trait]
impl WecomTransport for MockTransport {
    async fn send_text(&self, target: SendTarget, text: &str) -> EmoResult<String> {
        self.texts
            .lock()
            .unwrap()
            .push((target.clone(), text.to_owned()));
        match target {
            SendTarget::Reply { req_id } => Ok(req_id),
            SendTarget::Proactive(_) => Ok("wecom-sent".into()),
        }
    }

    async fn send_file(
        &self,
        _target: SendTarget,
        _file_name: &str,
        _bytes: &SecretBytes,
    ) -> EmoResult<String> {
        self.files.fetch_add(1, Ordering::SeqCst);
        Ok("wecom-file".into())
    }

    async fn download_file(&self, _file_key: &str) -> EmoResult<Vec<u8>> {
        self.downloads.fetch_add(1, Ordering::SeqCst);
        Ok(b"wecom media".to_vec())
    }
}

struct NoopConnector;

#[async_trait]
impl WecomGatewayConnector for NoopConnector {
    async fn connect(
        &self,
        _commands: Arc<tokio::sync::Mutex<mpsc::Receiver<GatewayCommand>>>,
    ) -> EmoResult<Box<dyn WecomGatewaySession>> {
        Err(EmoError::Channel("no network in tests".into()))
    }
}

fn channel(transport: Arc<dyn WecomTransport>) -> Arc<WecomChannel> {
    WecomChannel::with_connector(config(), transport, Arc::new(NoopConnector)).unwrap()
}

#[test]
fn parses_recorded_text_without_exposing_the_body() {
    let payload = fixture(TEXT);
    let message = parse_callback(payload["cmd"].as_str().unwrap(), &payload["body"]).unwrap();

    assert_eq!(message.envelope.source, "wecom");
    assert_eq!(message.envelope.conversation_id, "user:user-one");
    assert_eq!(message.envelope.message_id, "wecom-msg-text-1");
    assert_eq!(message.envelope.kind, MessageKind::Text);
    assert_eq!(message.body.as_bytes(), b"hello from WeCom");
    assert_eq!(message.envelope.size, message.body.len());
    assert_eq!(message.envelope.timestamp, 1_784_599_200_000);
    assert!(message.attachments.is_empty());
    assert!(!format!("{:?}", message.body).contains("hello from WeCom"));
}

#[test]
fn parses_group_mixed_text_and_image_reference() {
    let payload = fixture(GROUP_MIXED);
    let message = parse_callback(payload["cmd"].as_str().unwrap(), &payload["body"]).unwrap();

    assert_eq!(message.envelope.conversation_id, "group:chat-group-1");
    assert_eq!(message.envelope.kind, MessageKind::Text);
    assert_eq!(message.body.as_bytes(), b"first line\nsecond line");
    assert_eq!(message.attachments.len(), 1);
    assert_eq!(
        message.attachments[0].file_key,
        "https://example.test/media/IMAGE_ID"
    );
    assert_eq!(message.attachments[0].file_type.as_deref(), Some("image"));
}

#[test]
fn drops_events_unknown_types_and_malformed_callbacks() {
    let text = fixture(TEXT);
    let body = text["body"].clone();
    let cmd = text["cmd"].as_str().unwrap();

    let event = fixture(ENTER_CHAT);
    assert!(parse_callback(event["cmd"].as_str().unwrap(), &event["body"]).is_none());
    assert!(
        parse_callback(
            "aibot_msg_callback",
            &json!({
                "msgid": "m", "chattype": "single", "from": { "userid": "u" }, "msgtype": "stream"
            })
        )
        .is_none()
    );
    assert!(parse_callback("aibot_msg_callback", &json!({
        "msgid": "m", "chattype": "single", "from": { "userid": "u" }, "msgtype": "future_type"
    }))
    .is_none());

    let mut missing_sender = body.clone();
    missing_sender["from"]
        .as_object_mut()
        .unwrap()
        .remove("userid");
    assert!(parse_callback(cmd, &missing_sender).is_none());

    let mut missing_group = body.clone();
    missing_group["chattype"] = json!("group");
    assert!(parse_callback(cmd, &missing_group).is_none());

    let mut oversized = body.clone();
    oversized["text"]["content"] = json!("a".repeat(default_max_message_bytes_plus_one()));
    assert!(parse_callback(cmd, &oversized).is_none());

    let mut unknown_chattype = body.clone();
    unknown_chattype["chattype"] = json!("worker");
    assert!(parse_callback(cmd, &unknown_chattype).is_none());

    let mut missing_chattype = body;
    missing_chattype.as_object_mut().unwrap().remove("chattype");
    assert!(parse_callback(cmd, &missing_chattype).is_none());
}

fn default_max_message_bytes_plus_one() -> usize {
    emo_core::DEFAULT_MAX_MESSAGE_BYTES + 1
}

#[tokio::test]
async fn channel_preserves_retries_and_keeps_reply_target_metadata_only() {
    let transport = MockTransport::new();
    let channel = channel(transport.clone());
    let payload = fixture(TEXT);
    let cmd = payload["cmd"].as_str().unwrap();
    let body = payload["body"].clone();
    let req_id = payload["headers"]["req_id"].as_str().unwrap();

    assert!(channel.enqueue_event(req_id, cmd, body.clone()));
    assert!(channel.enqueue_event(req_id, cmd, body));
    let first = channel.next_event().await.unwrap();
    let retry = tokio::time::timeout(Duration::from_millis(50), channel.next_event())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first.envelope.message_id, "wecom-msg-text-1");
    assert_eq!(retry.envelope.message_id, first.envelope.message_id);
    assert_eq!(
        channel
            .reply_target("wecom-msg-text-1", "user:user-one")
            .as_deref(),
        Some("CB_TEXT_1")
    );
    assert!(
        channel
            .reply_target("wecom-msg-text-1", "user:someone-else")
            .is_none()
    );
    assert!(channel.reply_target("unknown", "user:user-one").is_none());
    assert!(!format!("{:?}", channel.info()).contains("hello from WeCom"));
}

#[tokio::test]
async fn sends_reply_proactive_text_and_rejects_unsupported_operations() {
    let transport = MockTransport::new();
    let channel = channel(transport.clone());
    let payload = fixture(TEXT);
    assert!(channel.enqueue_event(
        payload["headers"]["req_id"].as_str().unwrap(),
        payload["cmd"].as_str().unwrap(),
        payload["body"].clone(),
    ));
    let _ = channel.next_event().await.unwrap();

    let reply = channel
        .send_text(
            "user:user-one",
            &SecretBytes::from_text("reply"),
            Some("wecom-msg-text-1"),
        )
        .await
        .unwrap();
    assert_eq!(reply.message_id, "CB_TEXT_1");
    assert_eq!(reply.size, 5);

    let push = channel
        .send_text("group:chat-group-1", &SecretBytes::from_text("push"), None)
        .await
        .unwrap();
    assert_eq!(push.message_id, "wecom-sent");

    {
        let texts = transport.texts.lock().unwrap();
        assert_eq!(
            texts[0].0,
            SendTarget::Reply {
                req_id: "CB_TEXT_1".into()
            }
        );
        assert_eq!(texts[0].1, "reply");
        assert_eq!(
            texts[1].0,
            SendTarget::Proactive(Destination::Group("chat-group-1".into()))
        );
        assert_eq!(texts[1].1, "push");
    }

    // A reply target from another conversation must not be used: doing so
    // would deliver to a conversation the caller did not address and bypass
    // the daemon's destination allowlist.
    let mismatched = channel
        .send_text(
            "user:other",
            &SecretBytes::from_text("not a reply"),
            Some("wecom-msg-text-1"),
        )
        .await
        .unwrap();
    assert_eq!(mismatched.message_id, "wecom-sent");
    assert_eq!(
        transport.texts.lock().unwrap()[2].0,
        SendTarget::Proactive(Destination::User("other".into()))
    );

    assert!(
        channel
            .send_text("user-one", &SecretBytes::from_text("reply"), None)
            .await
            .is_err()
    );
    assert!(
        channel
            .send_text(
                "user:user-one",
                &SecretBytes::from_text("x".repeat(MAX_MARKDOWN_BYTES + 1)),
                None,
            )
            .await
            .is_err()
    );
    assert!(
        channel
            .send_file(
                "user:user-one",
                "report.pdf",
                &SecretBytes::from_text("body"),
                None,
            )
            .await
            .is_err()
    );
    assert!(
        channel
            .download_file(
                &AttachmentRef {
                    file_key: "https://example.test/media/ID".into(),
                    file_name: None,
                    message_id: "wecom-msg-text-1".into(),
                    file_type: Some("image".into()),
                },
                Path::new("/tmp/should-not-be-written"),
            )
            .await
            .is_err()
    );
    assert_eq!(transport.files.load(Ordering::SeqCst), 0);
    assert_eq!(transport.downloads.load(Ordering::SeqCst), 0);
}

#[test]
fn config_is_env_only_validated_and_redacted() {
    assert_eq!(DEFAULT_WS_URL, "wss://openws.work.weixin.qq.com");
    assert!(super::config::validate_wss_url("wss://openws.work.weixin.qq.com/").is_ok());
    assert!(super::config::validate_wss_url("ws://openws.work.weixin.qq.com").is_err());
    assert!(super::config::validate_wss_url("wss://user:pass@openws.work.weixin.qq.com").is_err());
    assert!(super::config::validate_wss_url("wss://host/path?secret=x").is_err());
    assert!(super::config::validate_wss_url("wss://evil.example").is_err());
    assert!(super::config::validate_wss_url("wss://openws.work.weixin.qq.com:8443").is_err());
    assert!(super::config::validate_wss_url("wss://openws.work.weixin.qq.com/path").is_err());
    assert!(config().validate().is_ok());

    let rendered = format!("{:?}", config());
    assert!(rendered.contains("<redacted>"));
    assert!(!rendered.contains("secret-value"));

    // Environment reads are isolated from other tests by restoring the
    // previous values after every assertion.
    let previous_bot = std::env::var(ENV_BOT_ID).ok();
    let previous_secret = std::env::var(ENV_BOT_SECRET).ok();
    let previous_url = std::env::var(ENV_WS_URL).ok();

    unsafe {
        std::env::set_var(ENV_BOT_ID, "bot-env");
        std::env::set_var(ENV_BOT_SECRET, "secret-env");
        std::env::remove_var(ENV_WS_URL);
    }
    let from_env = WecomConfig::from_env().unwrap().unwrap();
    assert_eq!(from_env.bot_id(), "bot-env");
    assert_eq!(from_env.ws_url(), DEFAULT_WS_URL);

    unsafe {
        std::env::remove_var(ENV_BOT_SECRET);
    }
    assert!(WecomConfig::from_env().is_err());
    unsafe {
        std::env::remove_var(ENV_BOT_ID);
    }
    assert!(WecomConfig::from_env().unwrap().is_none());

    unsafe {
        if let Some(value) = previous_bot {
            std::env::set_var(ENV_BOT_ID, value);
        }
        if let Some(value) = previous_secret {
            std::env::set_var(ENV_BOT_SECRET, value);
        }
        if let Some(value) = previous_url {
            std::env::set_var(ENV_WS_URL, value);
        }
    }
}

struct ScriptedSession {
    events: VecDeque<WecomStreamEvent>,
}

#[async_trait]
impl WecomGatewaySession for ScriptedSession {
    async fn next(&mut self) -> EmoResult<WecomStreamEvent> {
        Ok(self
            .events
            .pop_front()
            .unwrap_or(WecomStreamEvent::Reconnect))
    }
}

struct ScriptedConnector {
    sessions: Mutex<VecDeque<VecDeque<WecomStreamEvent>>>,
    attempts: AtomicUsize,
}

#[async_trait]
impl WecomGatewayConnector for ScriptedConnector {
    async fn connect(
        &self,
        _commands: Arc<tokio::sync::Mutex<mpsc::Receiver<GatewayCommand>>>,
    ) -> EmoResult<Box<dyn WecomGatewaySession>> {
        self.attempts.fetch_add(1, Ordering::SeqCst);
        let events = self
            .sessions
            .lock()
            .unwrap()
            .pop_front()
            .ok_or_else(|| EmoError::Channel("no scripted session".into()))?;
        Ok(Box::new(ScriptedSession { events }))
    }
}

fn callback(cmd: &str, req_id: &str, body: Value) -> WecomStreamEvent {
    WecomStreamEvent::Callback(GatewayEvent {
        cmd: cmd.to_owned(),
        req_id: req_id.to_owned(),
        body,
    })
}

#[tokio::test]
async fn reconnects_deliver_callbacks_and_stop_cleanly() {
    let payload = fixture(TEXT);
    let event = callback(
        payload["cmd"].as_str().unwrap(),
        payload["headers"]["req_id"].as_str().unwrap(),
        payload["body"].clone(),
    );
    let connector = Arc::new(ScriptedConnector {
        sessions: Mutex::new(VecDeque::from([
            VecDeque::from([event.clone(), WecomStreamEvent::Reconnect]),
            VecDeque::from([event]),
        ])),
        attempts: AtomicUsize::new(0),
    });
    let (sender, mut receiver) = mpsc::channel(8);
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let connected = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (_tx, rx) = mpsc::channel(1);
    let task = tokio::spawn(run_gateway(
        connector.clone(),
        sender,
        connected.clone(),
        Arc::new(tokio::sync::Mutex::new(rx)),
        stop_rx,
        Duration::from_millis(1),
    ));

    for _ in 0..2 {
        let received = tokio::time::timeout(Duration::from_secs(1), receiver.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(received.cmd, "aibot_msg_callback");
        assert_eq!(received.body["msgid"], "wecom-msg-text-1");
    }
    assert!(connector.attempts.load(Ordering::SeqCst) >= 2);

    stop_tx.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .unwrap()
        .unwrap();
    assert!(!connected.load(Ordering::SeqCst));
}

#[tokio::test]
async fn construction_does_not_connect_and_connect_starts_gateway() {
    let connector = Arc::new(ScriptedConnector {
        sessions: Mutex::new(VecDeque::new()),
        attempts: AtomicUsize::new(0),
    });
    let channel = WecomChannel::with_connector(
        config(),
        MockTransport::new(),
        Arc::clone(&connector) as Arc<dyn WecomGatewayConnector>,
    )
    .unwrap();

    assert_eq!(channel.info().id, "wecom");
    assert_eq!(channel.info().display_name, "企业微信");
    assert!(channel.info().can_send_text);
    assert!(!channel.info().can_send_file);
    assert!(!channel.info().can_download);
    assert!(!channel.info().connected);
    assert_eq!(connector.attempts.load(Ordering::SeqCst), 0);

    channel.connect().await.unwrap();
    for _ in 0..100 {
        if connector.attempts.load(Ordering::SeqCst) > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(connector.attempts.load(Ordering::SeqCst), 1);
    channel.shutdown().await;
    assert!(!channel.info().connected);
}

// --- Loopback WSS server -------------------------------------------------

/// An in-process WebSocket server using the official tungstenite framing. The
/// client still exercises the real outbound connector (including subscribe,
/// ping, reply, and reconnect); the server exists only so tests need no
/// network credentials or public endpoint.
enum ScriptedFrame {
    Json(Value),
    Text(String),
}

struct LoopbackServer {
    listener: TcpListener,
    frames: Arc<Mutex<Vec<Value>>>,
    script: Arc<Mutex<VecDeque<ScriptedFrame>>>,
    connections: Arc<AtomicUsize>,
    fail_subscribe: Arc<AtomicUsize>,
    subscribe_acks: Arc<AtomicUsize>,
    gate_subscribe_ack: Arc<AtomicUsize>,
    release_subscribe_ack: Arc<Notify>,
}

impl LoopbackServer {
    async fn start(script: Vec<Value>) -> Self {
        Self {
            listener: TcpListener::bind("127.0.0.1:0").await.unwrap(),
            frames: Arc::new(Mutex::new(Vec::new())),
            script: Arc::new(Mutex::new(
                script.into_iter().map(ScriptedFrame::Json).collect(),
            )),
            connections: Arc::new(AtomicUsize::new(0)),
            fail_subscribe: Arc::new(AtomicUsize::new(0)),
            subscribe_acks: Arc::new(AtomicUsize::new(0)),
            gate_subscribe_ack: Arc::new(AtomicUsize::new(0)),
            release_subscribe_ack: Arc::new(Notify::new()),
        }
    }

    async fn serve(self: Arc<Self>) -> tokio::task::JoinHandle<()> {
        let server = self;
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = server.listener.accept().await else {
                    return;
                };
                server.connections.fetch_add(1, Ordering::SeqCst);
                let frames = Arc::clone(&server.frames);
                let script = Arc::clone(&server.script);
                let fail_subscribe = Arc::clone(&server.fail_subscribe);
                let subscribe_acks = Arc::clone(&server.subscribe_acks);
                let gate_subscribe_ack = Arc::clone(&server.gate_subscribe_ack);
                let release_subscribe_ack = Arc::clone(&server.release_subscribe_ack);
                tokio::spawn(async move {
                    let _ = serve_loopback(
                        stream,
                        frames,
                        script,
                        fail_subscribe,
                        subscribe_acks,
                        gate_subscribe_ack,
                        release_subscribe_ack,
                    )
                    .await;
                });
            }
        })
    }

    fn url(&self) -> String {
        format!("ws://{}", self.listener.local_addr().unwrap())
    }

    async fn wait_for_subscribe_ack(&self, count: usize) {
        tokio::time::timeout(Duration::from_secs(2), async {
            while self.subscribe_acks.load(Ordering::SeqCst) < count {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the expected subscribe acknowledgement must arrive");
    }

    async fn wait_for_gated_subscribe(&self, count: usize) {
        tokio::time::timeout(Duration::from_secs(2), async {
            while self.gate_subscribe_ack.load(Ordering::SeqCst) != count {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the expected subscribe must reach the acknowledgement gate");
    }
}

async fn serve_loopback(
    stream: TcpStream,
    frames: Arc<Mutex<Vec<Value>>>,
    script: Arc<Mutex<VecDeque<ScriptedFrame>>>,
    fail_subscribe: Arc<AtomicUsize>,
    subscribe_acks: Arc<AtomicUsize>,
    gate_subscribe_ack: Arc<AtomicUsize>,
    release_subscribe_ack: Arc<Notify>,
) -> EmoResult<()> {
    let mut socket = accept_async(stream)
        .await
        .map_err(|_| EmoError::Channel("loopback handshake failed".into()))?;
    loop {
        let frame = socket
            .next()
            .await
            .ok_or_else(|| EmoError::Channel("loopback closed".into()))?
            .map_err(|_| EmoError::Channel("loopback frame failed".into()))?;
        match frame {
            Message::Text(text) => {
                let value: Value = serde_json::from_str(&text)
                    .map_err(|_| EmoError::Channel("loopback frame is not JSON".into()))?;
                let cmd = value
                    .get("cmd")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let req_id = value
                    .pointer("/headers/req_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                frames.lock().unwrap().push(value.clone());
                if cmd == "aibot_subscribe" {
                    let body = json!({ "bot_id": "bot_test", "secret": "secret-value" });
                    assert_eq!(value["body"], body);
                }
                if matches!(
                    cmd.as_str(),
                    "aibot_subscribe" | "ping" | "aibot_respond_msg" | "aibot_send_msg"
                ) {
                    let should_fail_subscribe = if cmd == "aibot_subscribe" {
                        loop {
                            let remaining = fail_subscribe.load(Ordering::SeqCst);
                            if remaining == 0 {
                                break false;
                            }
                            if fail_subscribe
                                .compare_exchange(
                                    remaining,
                                    remaining - 1,
                                    Ordering::SeqCst,
                                    Ordering::SeqCst,
                                )
                                .is_ok()
                            {
                                break true;
                            }
                        }
                    } else {
                        false
                    };
                    let errcode = if should_fail_subscribe { 40001 } else { 0 };
                    let response = json!({
                        "headers": { "req_id": req_id },
                        "errcode": errcode,
                        "errmsg": "ok",
                    });
                    if cmd == "aibot_subscribe" {
                        let count = subscribe_acks.fetch_add(1, Ordering::SeqCst) + 1;
                        if count == gate_subscribe_ack.load(Ordering::SeqCst) {
                            release_subscribe_ack.notified().await;
                        }
                    }
                    socket
                        .send(Message::Text(
                            serde_json::to_string(&response).unwrap().into(),
                        ))
                        .await
                        .map_err(|_| EmoError::Channel("loopback send failed".into()))?;
                }
                let scripted = script.lock().unwrap().pop_front();
                if let Some(scripted) = scripted {
                    let text = match scripted {
                        ScriptedFrame::Json(value) => serde_json::to_string(&value).unwrap(),
                        ScriptedFrame::Text(text) => text,
                    };
                    socket
                        .send(Message::Text(text.into()))
                        .await
                        .map_err(|_| EmoError::Channel("loopback send failed".into()))?;
                }
            }
            Message::Close(_) => return Ok(()),
            _ => {}
        }
    }
}

struct LoopbackConnector {
    server: Arc<LoopbackServer>,
    _server_task: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl LoopbackConnector {
    fn new(server: Arc<LoopbackServer>) -> Self {
        Self {
            server,
            _server_task: tokio::sync::Mutex::new(None),
        }
    }

    async fn ensure_serving(&self) {
        let mut task = self._server_task.lock().await;
        if task.is_none() {
            *task = Some(Arc::clone(&self.server).serve().await);
        }
    }
}

#[async_trait]
impl WecomGatewayConnector for LoopbackConnector {
    async fn connect(
        &self,
        commands: Arc<tokio::sync::Mutex<mpsc::Receiver<GatewayCommand>>>,
    ) -> EmoResult<Box<dyn WecomGatewaySession>> {
        self.ensure_serving().await;
        let url = self.server.url();
        connect_session(
            &url,
            "bot_test",
            "secret-value",
            Duration::from_millis(50),
            commands,
        )
        .await
    }
}

#[tokio::test]
async fn loopback_wss_subscribes_pings_and_sends_over_one_socket() {
    let server = Arc::new(
        LoopbackServer::start(vec![json!({
            "cmd": "aibot_msg_callback",
            "headers": { "req_id": "CB_LOOPBACK" },
            "body": {
                "msgid": "wecom-loopback-1",
                "create_time": 1784599200,
                "aibotid": "bot-test",
                "chattype": "single",
                "from": { "userid": "user-loopback" },
                "msgtype": "text",
                "text": { "content": "loopback canary" }
            }
        })])
        .await,
    );
    let connector: Arc<dyn WecomGatewayConnector> =
        Arc::new(LoopbackConnector::new(Arc::clone(&server)));
    let channel = WecomChannel::with_gateway_connector(config(), connector).unwrap();
    channel.connect().await.unwrap();

    let message = tokio::time::timeout(Duration::from_secs(2), channel.next_event())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(message.body.as_bytes(), b"loopback canary");

    let sent = channel
        .send_text(
            "user:user-loopback",
            &SecretBytes::from_text("loopback reply"),
            Some("wecom-loopback-1"),
        )
        .await
        .unwrap();
    assert_eq!(sent.message_id, "CB_LOOPBACK");

    let frames = server.frames.lock().unwrap().clone();
    let cmds: Vec<&str> = frames
        .iter()
        .filter_map(|frame| frame.get("cmd").and_then(Value::as_str))
        .collect();
    assert_eq!(cmds[0], "aibot_subscribe");
    let reply = frames
        .iter()
        .find(|frame| frame.get("cmd").and_then(Value::as_str) == Some("aibot_respond_msg"))
        .expect("a passive reply frame");
    assert!(reply["headers"]["req_id"] == "CB_LOOPBACK" && reply["body"]["msgtype"] == "markdown");
    assert_eq!(server.connections.load(Ordering::SeqCst), 1);
    assert!(!format!("{frames:?}").contains("loopback canary"));

    channel.shutdown().await;
}

#[tokio::test]
async fn loopback_wss_ping_keepalive_and_disconnect_reconnect() {
    let disconnect = json!({
        "cmd": "aibot_event_callback",
        "headers": { "req_id": "CB_DISCONNECT" },
        "body": {
            "msgid": "wecom-event-disconnect",
            "create_time": 1784599200,
            "aibotid": "bot-test",
            "msgtype": "event",
            "event": { "eventtype": "disconnected_event" }
        }
    });
    let server = Arc::new(LoopbackServer::start(vec![disconnect.clone(), disconnect]).await);
    let connector: Arc<dyn WecomGatewayConnector> =
        Arc::new(LoopbackConnector::new(Arc::clone(&server)));
    let channel = WecomChannel::with_gateway_connector(config(), connector).unwrap();
    channel.connect().await.unwrap();

    for _ in 0..400 {
        if server.frames.lock().unwrap().iter().any(|frame| {
            frame
                .get("cmd")
                .and_then(Value::as_str)
                .is_some_and(|cmd| cmd == "ping")
        }) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    for _ in 0..400 {
        if server.connections.load(Ordering::SeqCst) >= 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let frames = server.frames.lock().unwrap().clone();
    assert!(
        frames
            .iter()
            .any(|frame| frame.get("cmd").and_then(Value::as_str) == Some("ping")),
        "a ping frame must be sent on the interval"
    );
    assert!(
        server.connections.load(Ordering::SeqCst) >= 2,
        "a disconnected_event must trigger a fresh subscribe"
    );
    assert!(
        frames
            .iter()
            .filter(|frame| frame.get("cmd").and_then(Value::as_str) == Some("aibot_subscribe"))
            .count()
            >= 2,
        "each connection must send a fresh subscribe"
    );
    channel.shutdown().await;
}

#[tokio::test]
async fn command_frames_with_cmd_and_errcode_ack_pending_requests() {
    let server = Arc::new(LoopbackServer::start(Vec::new()).await);
    let (command_sender, command_receiver) = mpsc::channel(8);
    let transport = GatewayTransport::new(command_sender);
    let connector: Arc<dyn WecomGatewayConnector> =
        Arc::new(LoopbackConnector::new(Arc::clone(&server)));
    let (event_sender, _events) = mpsc::channel(8);
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let task = tokio::spawn(run_gateway(
        connector,
        event_sender,
        Arc::new(AtomicBool::new(false)),
        Arc::new(tokio::sync::Mutex::new(command_receiver)),
        stop_rx,
        Duration::from_millis(10),
    ));

    let result = transport
        .send_text(
            SendTarget::Proactive(Destination::User("user-one".into())),
            "ack test",
        )
        .await;
    assert!(result.is_ok(), "cmd+errcode response must ack the command");

    let frames = server.frames.lock().unwrap().clone();
    assert!(
        frames
            .iter()
            .any(|frame| frame.get("cmd").and_then(Value::as_str) == Some("aibot_send_msg")),
        "proactive send frame was not written"
    );
    stop_tx.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn stale_response_with_multibyte_req_id_does_not_panic_or_kill_the_session() {
    // A stale response may carry any server-supplied `req_id`. Slicing it by
    // bytes used to panic on a multi-byte character and kill the gateway task
    // while the channel still reported itself as connected.
    let stale = json!({
        "headers": { "req_id": "stale-请求-🔑" },
        "errcode": 0,
        "errmsg": "ok",
    });
    let server = Arc::new(LoopbackServer::start(vec![stale]).await);
    let (command_sender, command_receiver) = mpsc::channel(8);
    let transport = GatewayTransport::new(command_sender);
    let connector: Arc<dyn WecomGatewayConnector> =
        Arc::new(LoopbackConnector::new(Arc::clone(&server)));
    let (event_sender, _events) = mpsc::channel(8);
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let connected = Arc::new(AtomicBool::new(false));
    let task = tokio::spawn(run_gateway(
        connector,
        event_sender,
        Arc::clone(&connected),
        Arc::new(tokio::sync::Mutex::new(command_receiver)),
        stop_rx,
        Duration::from_millis(10),
    ));

    // The session must survive the stale frame and still answer a command.
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        transport.send_text(
            SendTarget::Proactive(Destination::User("user-one".into())),
            "after stale frame",
        ),
    )
    .await
    .expect("the session must stay usable after a stale response");
    assert!(result.is_ok(), "the session must survive a stale response");
    assert!(connected.load(Ordering::SeqCst));

    stop_tx.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn malformed_frame_does_not_leave_a_stale_connected_state() {
    // A frame that is not JSON must not kill the gateway task or leave the
    // channel reporting itself as connected.
    let server = Arc::new(LoopbackServer::start(Vec::new()).await);
    let connector: Arc<dyn WecomGatewayConnector> =
        Arc::new(LoopbackConnector::new(Arc::clone(&server)));
    let channel = WecomChannel::with_gateway_connector(config(), connector).unwrap();
    channel.connect().await.unwrap();

    // Gate the second subscribe acknowledgement so the disconnected interval
    // cannot be skipped by the test. TCP accept alone does not mean subscribed.
    server.gate_subscribe_ack.store(2, Ordering::SeqCst);
    server.wait_for_subscribe_ack(1).await;
    tokio::time::timeout(Duration::from_secs(2), async {
        while !channel.info().connected {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the first subscribed session must become connected");
    assert!(channel.info().connected);

    // A malformed frame makes the session fail; the gateway reconnects.
    server
        .script
        .lock()
        .unwrap()
        .push_back(ScriptedFrame::Text("{not-json".into()));
    tokio::time::timeout(Duration::from_secs(2), async {
        while server.connections.load(Ordering::SeqCst) < 2 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the replacement TCP session must connect");
    server.wait_for_gated_subscribe(2).await;
    assert!(
        !channel.info().connected,
        "the malformed session must clear connected before the replacement subscribes"
    );

    server.release_subscribe_ack.notify_one();
    server.wait_for_subscribe_ack(2).await;
    tokio::time::timeout(Duration::from_secs(2), async {
        while !channel.info().connected {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the replacement subscribed session must become connected");
    assert!(channel.info().connected);
    channel.shutdown().await;
    assert!(!channel.info().connected);
}

#[tokio::test]
async fn a_panicking_session_clears_the_connected_state() {
    struct PanickingSession;

    #[async_trait]
    impl WecomGatewaySession for PanickingSession {
        async fn next(&mut self) -> EmoResult<WecomStreamEvent> {
            panic!("session panic");
        }
    }

    struct PanickingConnector {
        attempts: AtomicUsize,
    }

    #[async_trait]
    impl WecomGatewayConnector for PanickingConnector {
        async fn connect(
            &self,
            _commands: Arc<tokio::sync::Mutex<mpsc::Receiver<GatewayCommand>>>,
        ) -> EmoResult<Box<dyn WecomGatewaySession>> {
            self.attempts.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(PanickingSession))
        }
    }

    let connector = Arc::new(PanickingConnector {
        attempts: AtomicUsize::new(0),
    });
    let (sender, _events) = mpsc::channel(8);
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let connected = Arc::new(AtomicBool::new(false));
    let (_tx, rx) = mpsc::channel(1);
    let task = tokio::spawn(run_gateway(
        connector.clone(),
        sender,
        Arc::clone(&connected),
        Arc::new(tokio::sync::Mutex::new(rx)),
        stop_rx,
        Duration::from_millis(1),
    ));

    // The panic must be caught: the gateway reconnects instead of dying.
    for _ in 0..400 {
        if connector.attempts.load(Ordering::SeqCst) >= 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(
        connector.attempts.load(Ordering::SeqCst) >= 2,
        "a panicking session must trigger a reconnect"
    );

    stop_tx.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .unwrap()
        .unwrap();
    assert!(
        !connected.load(Ordering::SeqCst),
        "a dead gateway must not report a connected channel"
    );
}

#[tokio::test]
async fn loopback_wss_resubscribes_after_a_failed_subscribe() {
    let server = Arc::new(LoopbackServer::start(Vec::new()).await);
    server.fail_subscribe.store(1, Ordering::SeqCst);
    let connector: Arc<dyn WecomGatewayConnector> =
        Arc::new(LoopbackConnector::new(Arc::clone(&server)));
    let channel = WecomChannel::with_gateway_connector(config(), connector).unwrap();
    channel.connect().await.unwrap();

    for _ in 0..400 {
        let subscribes = server
            .frames
            .lock()
            .unwrap()
            .iter()
            .filter(|frame| frame.get("cmd").and_then(Value::as_str) == Some("aibot_subscribe"))
            .count();
        if subscribes >= 2 && server.connections.load(Ordering::SeqCst) >= 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let frames = server.frames.lock().unwrap().clone();
    assert!(
        frames
            .iter()
            .filter(|frame| frame.get("cmd").and_then(Value::as_str) == Some("aibot_subscribe"))
            .count()
            >= 2,
        "a transient subscribe failure must be followed by a fresh subscribe"
    );
    assert!(server.connections.load(Ordering::SeqCst) >= 2);
    drop(frames);
    channel.shutdown().await;
}

#[test]
fn frame_decoder_ignores_ping_and_rejects_malformed_json() {
    assert!(matches!(
        decode_frame(r#"{"cmd":"ping","headers":{"req_id":"p"}}"#).unwrap(),
        super::gateway::DecodedFrame::Ignore
    ));
    assert!(decode_frame("not json").is_err());
}
