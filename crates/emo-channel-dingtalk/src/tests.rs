use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use emo_core::{AttachmentRef, ChannelSender, EventSource, MessageKind, SecretBytes};
use serde_json::{Value, json};

use super::channel::{DingTalkChannel, parse_callback, safe_file_name};
use super::config::DingTalkConfig;
use super::stream::{
    CallbackEvent, DingTalkStreamConnector, DingTalkStreamSession, StreamEvent, ack_frame,
    decode_stream_frame, run_stream,
};
use super::transport::{Destination, DingTalkTransport, parse_destination};

const TEXT_FIXTURE: &str = include_str!("../tests/fixtures/callback_text.json");
const GROUP_FILE_FIXTURE: &str = include_str!("../tests/fixtures/callback_group_file.json");

#[derive(Default)]
struct MockTransport {
    sent_text: Mutex<Vec<(Destination, String)>>,
    sent_files: Mutex<Vec<(Destination, String, usize)>>,
    downloads: Mutex<Vec<String>>,
}

#[async_trait]
impl DingTalkTransport for MockTransport {
    async fn send_text(&self, destination: Destination, text: &str) -> emo_core::EmoResult<String> {
        self.sent_text
            .lock()
            .unwrap()
            .push((destination, text.to_owned()));
        Ok("dt-sent-text".into())
    }

    async fn send_file(
        &self,
        destination: Destination,
        file_name: &str,
        bytes: &SecretBytes,
    ) -> emo_core::EmoResult<String> {
        self.sent_files
            .lock()
            .unwrap()
            .push((destination, file_name.to_owned(), bytes.len()));
        Ok("dt-sent-file".into())
    }

    async fn download_file(&self, download_code: &str) -> emo_core::EmoResult<Vec<u8>> {
        self.downloads
            .lock()
            .unwrap()
            .push(download_code.to_owned());
        Ok(b"recorded DingTalk file body".to_vec())
    }
}

struct NoopConnector;

#[async_trait]
impl DingTalkStreamConnector for NoopConnector {
    async fn connect(&self) -> emo_core::EmoResult<Box<dyn DingTalkStreamSession>> {
        Err(emo_core::EmoError::Channel("no network in tests".into()))
    }
}

fn config() -> DingTalkConfig {
    DingTalkConfig::new("ding_client", "secret", "https://api.dingtalk.com")
        .with_robot_code("ding_robot")
}

fn channel(transport: Arc<MockTransport>) -> Arc<DingTalkChannel> {
    DingTalkChannel::with_connector(config(), transport, Arc::new(NoopConnector)).unwrap()
}

fn fixture(value: &str) -> Value {
    serde_json::from_str(value).unwrap()
}

#[test]
fn parses_recorded_direct_text_without_exposing_body() {
    let message = parse_callback(&fixture(TEXT_FIXTURE)).unwrap();
    assert_eq!(message.envelope.source, "dingtalk");
    assert_eq!(message.envelope.conversation_id, "user:staff_1");
    assert_eq!(message.envelope.message_id, "msg_dingtalk_1");
    assert_eq!(message.envelope.kind, MessageKind::Text);
    assert_eq!(message.body.as_bytes(), b"hello from DingTalk");
    assert_eq!(message.envelope.size, message.body.len());
    assert_eq!(message.envelope.timestamp, 1_720_000_000_123);
    assert!(!format!("{:?}", message.body).contains("hello from DingTalk"));
}

#[test]
fn accepts_group_files_only_when_the_bot_was_mentioned() {
    let payload = fixture(GROUP_FILE_FIXTURE);
    let message = parse_callback(&payload).unwrap();
    assert_eq!(message.envelope.conversation_id, "group:cid-group");
    assert_eq!(message.envelope.kind, MessageKind::File);
    assert_eq!(message.envelope.timestamp, 1_720_000_000_456);
    assert_eq!(message.envelope.mentions, vec!["bot_user"]);
    assert_eq!(message.attachments.len(), 1);
    assert_eq!(message.attachments[0].file_key, "download-code-file");
    assert_eq!(
        message.attachments[0].file_name.as_deref(),
        Some("report.pdf")
    );

    let mut no_flag = payload.clone();
    no_flag["isInAtList"] = json!(false);
    assert!(parse_callback(&no_flag).is_none());

    let mut wrong_at = payload.clone();
    wrong_at["atUsers"] = json!([{ "dingtalkId": "someone_else" }]);
    assert!(parse_callback(&wrong_at).is_none());

    let mut no_at_users = payload;
    no_at_users.as_object_mut().unwrap().remove("atUsers");
    assert!(parse_callback(&no_at_users).is_none());
}

#[test]
fn rejects_self_messages_and_unknown_conversation_types() {
    let mut payload = fixture(TEXT_FIXTURE);
    payload["senderStaffId"] = json!("bot_user");
    assert!(parse_callback(&payload).is_none());

    let mut payload = fixture(TEXT_FIXTURE);
    payload["conversationType"] = json!("9");
    assert!(parse_callback(&payload).is_none());
}

#[test]
fn normalizes_rich_text_and_picture_attachments() {
    let payload = json!({
        "conversationId": "cid-direct",
        "conversationType": "1",
        "msgId": "msg_rich",
        "senderStaffId": "staff_3",
        "chatbotUserId": "bot_user",
        "createAt": 1_720_000_000_789_i64,
        "msgtype": "richText",
        "content": {
            "richText": [
                { "text": "look " },
                { "downloadCode": "download-code-image" },
                { "text": "here" }
            ]
        }
    });
    let message = parse_callback(&payload).unwrap();
    assert_eq!(message.envelope.kind, MessageKind::Text);
    assert_eq!(message.body.as_bytes(), b"look here");
    assert_eq!(message.attachments.len(), 1);
    assert_eq!(message.attachments[0].file_type.as_deref(), Some("image"));
}

#[test]
fn keeps_a_group_file_when_the_provider_file_name_has_control_characters() {
    let mut payload = fixture(GROUP_FILE_FIXTURE);
    payload["content"]["fileName"] = json!("re\u{0007}port\n.pdf");

    let message = parse_callback(&payload).expect("control characters must not drop the file");
    assert_eq!(message.envelope.conversation_id, "group:cid-group");
    assert_eq!(message.envelope.kind, MessageKind::File);
    assert_eq!(message.envelope.mentions, vec!["bot_user"]);
    assert_eq!(message.attachments.len(), 1);
    assert_eq!(message.attachments[0].file_key, "download-code-file");
    assert_eq!(
        message.attachments[0].file_name.as_deref(),
        Some("report.pdf")
    );
}

#[test]
fn keeps_a_group_file_when_the_provider_file_name_exceeds_the_metadata_bound() {
    let mut payload = fixture(GROUP_FILE_FIXTURE);
    payload["content"]["fileName"] = json!("a".repeat(5_000));

    let message = parse_callback(&payload).expect("an overlong file name must not drop the file");
    assert_eq!(message.envelope.conversation_id, "group:cid-group");
    assert_eq!(message.envelope.kind, MessageKind::File);
    assert_eq!(message.envelope.mentions, vec!["bot_user"]);
    assert_eq!(message.attachments.len(), 1);
    assert_eq!(message.attachments[0].file_key, "download-code-file");
    assert!(message.attachments[0].file_name.is_none());
    assert_eq!(message.attachments[0].file_type.as_deref(), Some("file"));
}

#[test]
fn keeps_a_group_file_when_the_provider_download_code_is_empty() {
    let mut payload = fixture(GROUP_FILE_FIXTURE);
    payload["content"]["downloadCode"] = json!("");

    // There is no usable attachment reference to retain, but the callback is
    // still a real message in this conversation. Delivering it without the
    // unusable attachment preserves the conversation metadata and mention.
    let message =
        parse_callback(&payload).expect("an empty download code must not drop the message");
    assert_eq!(message.envelope.conversation_id, "group:cid-group");
    assert_eq!(message.envelope.kind, MessageKind::File);
    assert_eq!(message.envelope.mentions, vec!["bot_user"]);
    assert!(message.attachments.is_empty());
}

#[test]
fn callback_classification_distinguishes_filters_from_malformed_drops() {
    use super::channel::{CallbackDropReason, CallbackOutcome, parse_callback_outcome};

    let mut self_message = fixture(TEXT_FIXTURE);
    self_message["senderStaffId"] = json!("bot_user");
    assert!(matches!(
        parse_callback_outcome(&self_message),
        CallbackOutcome::Ignore
    ));

    let mut not_mentioned = fixture(GROUP_FILE_FIXTURE);
    not_mentioned["isInAtList"] = json!(false);
    assert!(matches!(
        parse_callback_outcome(&not_mentioned),
        CallbackOutcome::Ignore
    ));

    let malformed = json!({ "msgtype": "text" });
    assert!(matches!(
        parse_callback_outcome(&malformed),
        CallbackOutcome::Drop(CallbackDropReason::Malformed)
    ));
}

#[tokio::test]
async fn dropped_callbacks_are_counted_without_the_message_body() {
    let channel = channel(Arc::new(MockTransport::default()));
    assert!(channel.enqueue_callback(
        "frame-malformed",
        json!({ "msgtype": "text", "text": { "content": "private body" } })
    ));
    assert!(
        tokio::time::timeout(Duration::from_millis(50), channel.next_event())
            .await
            .is_err()
    );
    assert_eq!(channel.dropped_event_count(), 1);

    // A callback deliberately filtered for this bot is not a malformed drop.
    let mut not_mentioned = fixture(GROUP_FILE_FIXTURE);
    not_mentioned["isInAtList"] = json!(false);
    assert!(channel.enqueue_callback("frame-ignored", not_mentioned));
    assert!(
        tokio::time::timeout(Duration::from_millis(50), channel.next_event())
            .await
            .is_err()
    );
    assert_eq!(channel.dropped_event_count(), 1);
}

#[tokio::test]
async fn channel_deduplicates_retried_callbacks() {
    let channel = channel(Arc::new(MockTransport::default()));
    assert!(channel.enqueue_callback("frame-1", fixture(TEXT_FIXTURE)));
    assert!(channel.enqueue_callback("frame-1", fixture(TEXT_FIXTURE)));
    let first = channel.next_event().await.unwrap();
    assert_eq!(first.envelope.message_id, "msg_dingtalk_1");
    assert!(
        tokio::time::timeout(Duration::from_millis(50), channel.next_event())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn sends_text_files_and_downloads_attachments() {
    let transport = Arc::new(MockTransport::default());
    let channel = channel(Arc::clone(&transport));
    let sent = channel
        .send_text("user:staff_1", &SecretBytes::from_text("reply"), None)
        .await
        .unwrap();
    assert_eq!(sent.message_id, "dt-sent-text");
    assert_eq!(
        transport.sent_text.lock().unwrap().as_slice(),
        &[(Destination::User("staff_1".into()), "reply".to_owned())]
    );

    let sent_file = channel
        .send_file(
            "group:cid-group",
            "../../unsafe\nname.txt",
            &SecretBytes::new(vec![1_u8, 2, 3]),
            None,
        )
        .await
        .unwrap();
    assert_eq!(sent_file.size, 3);
    {
        let files = transport.sent_files.lock().unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].0, Destination::Group("cid-group".into()));
        assert_eq!(files[0].1, "unsafe_name.txt");
    }

    assert!(
        channel
            .send_text("cid-group", &SecretBytes::from_text("reply"), None)
            .await
            .is_err()
    );

    let directory = tempfile::tempdir().unwrap();
    let destination = directory.path().join("download.bin");
    let attachment = AttachmentRef {
        file_key: "download-code-file".into(),
        file_name: Some("report.pdf".into()),
        message_id: "msg_dingtalk_2".into(),
        file_type: Some("file".into()),
    };
    let written = channel
        .download_file(&attachment, &destination)
        .await
        .unwrap();
    assert_eq!(written, 27);
    assert_eq!(
        tokio::fs::read(&destination).await.unwrap(),
        b"recorded DingTalk file body"
    );
    assert_eq!(
        transport.downloads.lock().unwrap().as_slice(),
        &["download-code-file".to_owned()]
    );
    assert!(
        channel
            .download_file(&attachment, &destination)
            .await
            .is_err()
    );
}

#[test]
fn destination_ids_require_an_explicit_kind() {
    assert_eq!(
        parse_destination("user:staff_1").unwrap(),
        Destination::User("staff_1".into())
    );
    assert_eq!(
        parse_destination("group:cid-group").unwrap(),
        Destination::Group("cid-group".into())
    );
    assert!(parse_destination("staff_1").is_err());
    assert!(parse_destination("team:staff_1").is_err());
    assert!(parse_destination("user:").is_err());
    assert!(parse_destination("user:a:b").is_err());
    assert_eq!(safe_file_name(""), "attachment.bin");
}

#[test]
fn stream_frames_are_decoded_and_acknowledged() {
    let frame = json!({
        "data": serde_json::to_string(&fixture(TEXT_FIXTURE)).unwrap(),
        "headers": {
            "messageId": "frame-1",
            "topic": "/v1.0/im/bot/messages/get",
            "contentType": "application/json",
            "time": "1793898634773"
        },
        "specVersion": "1.0",
        "type": "CALLBACK"
    });
    let decoded = decode_stream_frame(&serde_json::to_string(&frame).unwrap()).unwrap();
    match decoded {
        super::stream::DecodedFrame::Callback(callback) => {
            assert_eq!(callback.stream_message_id, "frame-1");
            assert_eq!(callback.data["msgId"], "msg_dingtalk_1");
        }
        other => panic!("expected callback, got {other:?}"),
    }

    let ack = ack_frame("frame-1", json!({ "response": null })).unwrap();
    let ack: Value = serde_json::from_str(&ack).unwrap();
    assert_eq!(ack["code"], 200);
    assert_eq!(ack["headers"]["messageId"], "frame-1");
    assert_eq!(ack["headers"]["contentType"], "application/json");
}

struct ScriptedSession {
    events: VecDeque<StreamEvent>,
}

#[async_trait]
impl DingTalkStreamSession for ScriptedSession {
    async fn next(&mut self) -> emo_core::EmoResult<StreamEvent> {
        Ok(self.events.pop_front().unwrap_or(StreamEvent::Disconnected))
    }
}

struct ScriptedConnector {
    sessions: Mutex<VecDeque<VecDeque<StreamEvent>>>,
    attempts: AtomicUsize,
}

impl ScriptedConnector {
    fn new(sessions: Vec<VecDeque<StreamEvent>>) -> Self {
        Self {
            sessions: Mutex::new(sessions.into()),
            attempts: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl DingTalkStreamConnector for ScriptedConnector {
    async fn connect(&self) -> emo_core::EmoResult<Box<dyn DingTalkStreamSession>> {
        self.attempts.fetch_add(1, Ordering::SeqCst);
        let events = self
            .sessions
            .lock()
            .unwrap()
            .pop_front()
            .ok_or_else(|| emo_core::EmoError::Channel("no scripted session".into()))?;
        Ok(Box::new(ScriptedSession { events }))
    }
}

#[tokio::test]
async fn reconnects_after_disconnect_and_delivers_callbacks() {
    let callback = || {
        StreamEvent::Callback(CallbackEvent {
            stream_message_id: "frame".into(),
            data: fixture(TEXT_FIXTURE),
        })
    };
    let connector = Arc::new(ScriptedConnector::new(vec![
        VecDeque::from([callback(), StreamEvent::Disconnected]),
        VecDeque::from([callback(), StreamEvent::Disconnected]),
    ]));
    let (sender, mut receiver) = tokio::sync::mpsc::channel(8);
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let connected = Arc::new(AtomicBool::new(false));
    let task = tokio::spawn(run_stream(
        connector.clone(),
        sender,
        connected,
        stop_rx,
        Duration::from_millis(1),
    ));

    let first = tokio::time::timeout(Duration::from_secs(1), receiver.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first.data["msgId"], "msg_dingtalk_1");
    let second = tokio::time::timeout(Duration::from_secs(1), receiver.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(second.data["msgId"], "msg_dingtalk_1");
    assert!(connector.attempts.load(Ordering::SeqCst) >= 2);

    stop_tx.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn failed_stream_connections_retry_until_shutdown() {
    struct FailingConnector(AtomicUsize);

    #[async_trait]
    impl DingTalkStreamConnector for FailingConnector {
        async fn connect(&self) -> emo_core::EmoResult<Box<dyn DingTalkStreamSession>> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Err(emo_core::EmoError::Channel("registration failed".into()))
        }
    }

    let connector = Arc::new(FailingConnector(AtomicUsize::new(0)));
    let (sender, _receiver) = tokio::sync::mpsc::channel(1);
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let connected = Arc::new(AtomicBool::new(true));
    let task = tokio::spawn(run_stream(
        connector.clone(),
        sender,
        Arc::clone(&connected),
        stop_rx,
        Duration::from_millis(1),
    ));
    tokio::time::sleep(Duration::from_millis(20)).await;
    stop_tx.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .unwrap()
        .unwrap();
    assert!(connector.0.load(Ordering::SeqCst) >= 2);
    assert!(!connected.load(Ordering::SeqCst));
}
