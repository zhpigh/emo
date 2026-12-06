use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use emo_core::{
    AttachmentRef, Channel, ChannelSender, EmoError, EmoResult, EventSource, MessageKind,
    SecretBytes,
};
use serde_json::{Value, json};

use super::channel::{QqChannel, parse_event, parse_rfc3339_millis, safe_file_name};
use super::config::QqConfig;
use super::gateway::{
    QqGatewayConnector, QqGatewaySession, QqStreamEvent, ResumeState, run_gateway,
};
use super::transport::{Destination, QqTransport, parse_destination};

const C2C_TEXT: &str = include_str!("../tests/fixtures/c2c_text.json");
const GROUP_TEXT: &str = include_str!("../tests/fixtures/group_text.json");
const GROUP_IMAGE: &str = include_str!("../tests/fixtures/group_image.json");
const GROUP_FILE: &str = include_str!("../tests/fixtures/group_file.json");

type SentText = (Destination, String, Option<String>, u32);
type SentFile = (Destination, String, usize, Option<String>, u32);

#[derive(Default)]
struct MockTransport {
    sent_text: Mutex<Vec<SentText>>,
    sent_files: Mutex<Vec<SentFile>>,
    downloads: Mutex<Vec<String>>,
}

#[async_trait]
impl QqTransport for MockTransport {
    async fn send_text(
        &self,
        destination: Destination,
        text: &str,
        reply_to: Option<&str>,
        msg_seq: u32,
    ) -> EmoResult<String> {
        self.sent_text.lock().unwrap().push((
            destination,
            text.to_owned(),
            reply_to.map(str::to_owned),
            msg_seq,
        ));
        Ok("qq-sent-text".into())
    }

    async fn send_file(
        &self,
        destination: Destination,
        file_name: &str,
        bytes: &SecretBytes,
        reply_to: Option<&str>,
        msg_seq: u32,
    ) -> EmoResult<String> {
        self.sent_files.lock().unwrap().push((
            destination,
            file_name.to_owned(),
            bytes.len(),
            reply_to.map(str::to_owned),
            msg_seq,
        ));
        Ok("qq-sent-file".into())
    }

    async fn download_file(&self, url: &str) -> EmoResult<Vec<u8>> {
        self.downloads.lock().unwrap().push(url.to_owned());
        Ok(b"recorded QQ file body".to_vec())
    }
}

struct NoopConnector;

#[async_trait]
impl QqGatewayConnector for NoopConnector {
    async fn connect(&self, _resume: Option<&ResumeState>) -> EmoResult<Box<dyn QqGatewaySession>> {
        Err(EmoError::Channel("no network in tests".into()))
    }
}

fn config() -> QqConfig {
    QqConfig::new(
        "qq_app",
        "secret",
        "https://api.sgroup.qq.com",
        "https://bots.qq.com/app/getAppAccessToken",
    )
}

fn channel(transport: Arc<MockTransport>) -> Arc<QqChannel> {
    QqChannel::with_connector(config(), transport, Arc::new(NoopConnector)).unwrap()
}

fn fixture(value: &str) -> Value {
    serde_json::from_str(value).unwrap()
}

/// Return `(event type, data)` the way the gateway dispatches a fixture.
fn recorded(value: &str) -> (String, Value) {
    let payload = fixture(value);
    (
        payload["t"].as_str().unwrap().to_owned(),
        payload["d"].clone(),
    )
}

#[test]
fn parses_recorded_c2c_text_without_exposing_the_body() {
    let (event_type, data) = recorded(C2C_TEXT);
    let message = parse_event(&event_type, &data).unwrap();

    assert_eq!(message.envelope.source, "qq");
    assert_eq!(message.envelope.conversation_id, "user:USER_OPENID_1");
    assert_eq!(message.envelope.message_id, "ROBOT1.0_msg_c2c_1");
    assert_eq!(message.envelope.kind, MessageKind::Text);
    assert_eq!(message.body.as_bytes(), b"hello from QQ C2C");
    assert_eq!(message.envelope.size, message.body.len());
    assert_eq!(message.envelope.timestamp, 1_784_599_200_000);
    assert!(message.envelope.mentions.is_empty());
    assert!(message.attachments.is_empty());
    assert!(!format!("{:?}", message.body).contains("hello from QQ C2C"));
}

#[test]
fn parses_recorded_group_mention_with_mentions_and_utc_timestamp() {
    let (event_type, data) = recorded(GROUP_TEXT);
    let message = parse_event(&event_type, &data).unwrap();

    assert_eq!(message.envelope.conversation_id, "group:GROUP_OPENID_1");
    assert_eq!(message.envelope.kind, MessageKind::Text);
    assert_eq!(message.body.as_bytes(), b"hello from QQ group");
    assert_eq!(message.envelope.timestamp, 1_784_628_060_123);
    assert_eq!(message.envelope.mentions, vec!["MEMBER_OTHER"]);
}

#[test]
fn classifies_image_and_file_attachments() {
    let (event_type, data) = recorded(GROUP_IMAGE);
    let image = parse_event(&event_type, &data).unwrap();
    assert_eq!(image.envelope.kind, MessageKind::Image);
    assert!(image.body.is_empty());
    assert_eq!(image.attachments.len(), 1);
    assert_eq!(
        image.attachments[0].file_key,
        "https://cdn.example.com/picture.png?signature=example"
    );
    assert_eq!(
        image.attachments[0].file_name.as_deref(),
        Some("picture.png")
    );
    assert_eq!(image.attachments[0].file_type.as_deref(), Some("image/png"));

    let (event_type, data) = recorded(GROUP_FILE);
    let file = parse_event(&event_type, &data).unwrap();
    assert_eq!(file.envelope.kind, MessageKind::File);
    assert_eq!(file.attachments[0].file_name.as_deref(), Some("report.pdf"));
    assert_eq!(
        file.attachments[0].file_type.as_deref(),
        Some("application/pdf")
    );
}

#[test]
fn long_provider_attachment_metadata_does_not_drop_the_message() {
    let (event_type, mut data) = recorded(GROUP_FILE);
    // Three UTF-8 bytes per character: 720 bytes in total, well over the old
    // 255-byte file-name cap. The office MIME type is 71 bytes, over the old
    // 64-byte cap.
    let file_name = "季度报告".repeat(60);
    let file_type =
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document".to_owned();
    assert!(file_name.len() > 255);
    assert!(file_type.len() > 64);
    data["attachments"][0]["filename"] = json!(file_name);
    data["attachments"][0]["content_type"] = json!(file_type);

    let message = parse_event(&event_type, &data)
        .expect("long provider file name and MIME type must not drop the message");
    assert!(message.validate().is_ok());
    assert_eq!(message.attachments.len(), 1);
    assert_eq!(
        message.attachments[0].file_name.as_deref(),
        Some(file_name.as_str())
    );
    assert_eq!(
        message.attachments[0].file_type.as_deref(),
        Some(file_type.as_str())
    );
}

#[test]
fn rejects_bot_unknown_malformed_and_group_wide_events() {
    let (event_type, data) = recorded(C2C_TEXT);

    let mut from_bot = data.clone();
    from_bot["author"]["bot"] = json!(true);
    assert!(parse_event(&event_type, &from_bot).is_none());

    assert!(parse_event("GROUP_MESSAGE_CREATE", &data).is_none());
    assert!(parse_event("MESSAGE_CREATE", &data).is_none());

    let mut missing_id = data.clone();
    missing_id.as_object_mut().unwrap().remove("id");
    assert!(parse_event(&event_type, &missing_id).is_none());

    let mut missing_author = data.clone();
    missing_author["author"]
        .as_object_mut()
        .unwrap()
        .remove("user_openid");
    assert!(parse_event(&event_type, &missing_author).is_none());

    let mut empty_content = data.clone();
    empty_content["content"] = json!("");
    empty_content["attachments"] = json!([]);
    let empty = parse_event(&event_type, &empty_content).unwrap();
    assert_eq!(empty.envelope.kind, MessageKind::Unsupported);

    let mut oversized = data;
    oversized["content"] = json!("a".repeat(emo_core::DEFAULT_MAX_MESSAGE_BYTES + 1));
    assert!(parse_event(&event_type, &oversized).is_none());
}

#[tokio::test]
async fn channel_deduplicates_retried_events() {
    let channel = channel(Arc::new(MockTransport::default()));
    let (event_type, data) = recorded(C2C_TEXT);
    assert!(channel.enqueue_event(&event_type, data.clone()));
    assert!(channel.enqueue_event(&event_type, data));

    let first = channel.next_event().await.unwrap();
    assert_eq!(first.envelope.message_id, "ROBOT1.0_msg_c2c_1");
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
        .send_text(
            "user:USER_OPENID_1",
            &SecretBytes::from_text("reply"),
            Some("ROBOT1.0_msg_c2c_1"),
        )
        .await
        .unwrap();
    assert_eq!(sent.message_id, "qq-sent-text");
    assert_eq!(sent.channel, "qq");
    assert_eq!(sent.size, 5);

    let replied_again = channel
        .send_text(
            "user:USER_OPENID_1",
            &SecretBytes::from_text("again"),
            Some("ROBOT1.0_msg_c2c_1"),
        )
        .await
        .unwrap();
    assert_eq!(replied_again.message_id, "qq-sent-text");
    {
        let texts = transport.sent_text.lock().unwrap();
        assert_eq!(texts.len(), 2);
        assert_eq!(texts[0].0, Destination::User("USER_OPENID_1".into()));
        assert_eq!(texts[0].1, "reply");
        assert_eq!(texts[0].2.as_deref(), Some("ROBOT1.0_msg_c2c_1"));
        // Passive replies need a fresh msg_seq per reply to the same msg_id.
        assert_eq!(texts[0].3, 1);
        assert_eq!(texts[1].3, 2);
    }

    let sent_file = channel
        .send_file(
            "group:GROUP_OPENID_FILE",
            "../../unsafe\nname.txt",
            &SecretBytes::new(vec![1_u8, 2, 3]),
            None,
        )
        .await
        .unwrap();
    assert_eq!(sent_file.message_id, "qq-sent-file");
    assert_eq!(sent_file.size, 3);
    {
        let files = transport.sent_files.lock().unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].0, Destination::Group("GROUP_OPENID_FILE".into()));
        assert_eq!(files[0].1, "unsafe_name.txt");
        assert_eq!(files[0].2, 3);
    }

    // A raw openid must never be routed to either endpoint.
    assert!(
        channel
            .send_text("USER_OPENID_1", &SecretBytes::from_text("reply"), None)
            .await
            .is_err()
    );

    let directory = tempfile::tempdir().unwrap();
    let destination = directory.path().join("download.bin");
    let attachment = AttachmentRef {
        file_key: "https://cdn.example.com/report.pdf?signature=secret".into(),
        file_name: Some("report.pdf".into()),
        message_id: "ROBOT1.0_msg_group_file".into(),
        file_type: Some("application/pdf".into()),
    };
    let written = channel
        .download_file(&attachment, &destination)
        .await
        .unwrap();
    assert_eq!(written, b"recorded QQ file body".len() as u64);
    assert_eq!(
        tokio::fs::read(&destination).await.unwrap(),
        b"recorded QQ file body"
    );
    assert_eq!(
        transport.downloads.lock().unwrap().as_slice(),
        std::slice::from_ref(&attachment.file_key)
    );
    // Never overwrite an existing download destination.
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
        parse_destination("user:USER_OPENID_1").unwrap(),
        Destination::User("USER_OPENID_1".into())
    );
    assert_eq!(
        parse_destination("group:GROUP_OPENID_1").unwrap(),
        Destination::Group("GROUP_OPENID_1".into())
    );
    assert!(parse_destination("USER_OPENID_1").is_err());
    assert!(parse_destination("channel:USER_OPENID_1").is_err());
    assert!(parse_destination("user:").is_err());
    assert!(parse_destination("user:a:b").is_err());
}

#[test]
fn timestamps_are_parsed_without_extra_dependencies() {
    assert_eq!(parse_rfc3339_millis("1970-01-01T00:00:00Z"), Some(0));
    assert_eq!(
        parse_rfc3339_millis("2026-07-21T10:00:00+08:00"),
        Some(1_784_599_200_000)
    );
    assert_eq!(
        parse_rfc3339_millis("2026-07-21T10:01:00.123Z"),
        Some(1_784_628_060_123)
    );
    assert!(parse_rfc3339_millis("2024-02-29T00:00:00Z").is_some());
    assert!(parse_rfc3339_millis("2023-02-29T00:00:00Z").is_none());
    assert!(parse_rfc3339_millis("2026-13-01T00:00:00Z").is_none());
    assert!(parse_rfc3339_millis("2026-07-21T24:00:00Z").is_none());
    assert!(parse_rfc3339_millis("2026-07-21T10:00:00").is_none());
    assert!(parse_rfc3339_millis("not a timestamp").is_none());
}

#[test]
fn file_names_are_reduced_to_a_safe_basename() {
    assert_eq!(safe_file_name("../../etc/passwd"), "passwd");
    // On Unix a backslash is not a path separator, so it is neutralized rather
    // than treated as a directory boundary.
    assert_eq!(safe_file_name("dir\\file.txt"), "dir_file.txt");
    assert_eq!(safe_file_name("bad\nname.txt"), "bad_name.txt");
    assert_eq!(safe_file_name(""), "attachment.bin");
}

#[test]
fn debug_output_redacts_the_client_secret() {
    let rendered = format!("{:?}", config());
    assert!(rendered.contains("<redacted>"));
    assert!(!rendered.contains("\"secret\""));
}

struct ScriptedSession {
    session_id: String,
    last_seq: Option<i64>,
    events: VecDeque<QqStreamEvent>,
}

#[async_trait]
impl QqGatewaySession for ScriptedSession {
    fn session_id(&self) -> &str {
        &self.session_id
    }

    fn last_seq(&self) -> Option<i64> {
        self.last_seq
    }

    async fn next(&mut self) -> EmoResult<QqStreamEvent> {
        Ok(self
            .events
            .pop_front()
            .unwrap_or(QqStreamEvent::Reconnect { resume: false }))
    }
}

struct ScriptedConnector {
    sessions: Mutex<VecDeque<VecDeque<QqStreamEvent>>>,
    attempts: AtomicUsize,
    resumes: Mutex<Vec<Option<ResumeState>>>,
}

impl ScriptedConnector {
    fn new(sessions: Vec<VecDeque<QqStreamEvent>>) -> Self {
        Self {
            sessions: Mutex::new(sessions.into()),
            attempts: AtomicUsize::new(0),
            resumes: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl QqGatewayConnector for ScriptedConnector {
    async fn connect(&self, resume: Option<&ResumeState>) -> EmoResult<Box<dyn QqGatewaySession>> {
        let attempt = self.attempts.fetch_add(1, Ordering::SeqCst);
        self.resumes.lock().unwrap().push(resume.cloned());
        let events = self
            .sessions
            .lock()
            .unwrap()
            .pop_front()
            .ok_or_else(|| EmoError::Channel("no scripted session".into()))?;
        Ok(Box::new(ScriptedSession {
            session_id: format!("session-{attempt}"),
            last_seq: Some(attempt as i64 + 1),
            events,
        }))
    }
}

#[tokio::test]
async fn reconnects_with_resume_state_and_delivers_dispatches() {
    let dispatch = || QqStreamEvent::Dispatch {
        event_type: "C2C_MESSAGE_CREATE".into(),
        data: fixture(C2C_TEXT)["d"].clone(),
    };
    let connector = Arc::new(ScriptedConnector::new(vec![
        VecDeque::from([dispatch(), QqStreamEvent::Reconnect { resume: true }]),
        VecDeque::from([dispatch(), QqStreamEvent::Reconnect { resume: true }]),
    ]));
    let (sender, mut receiver) = tokio::sync::mpsc::channel(8);
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let connected = Arc::new(AtomicBool::new(false));
    let task = tokio::spawn(run_gateway(
        connector.clone(),
        sender,
        Arc::clone(&connected),
        stop_rx,
        Duration::from_millis(1),
    ));

    let first = tokio::time::timeout(Duration::from_secs(1), receiver.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first.event_type, "C2C_MESSAGE_CREATE");
    assert_eq!(first.data["id"], "ROBOT1.0_msg_c2c_1");
    let second = tokio::time::timeout(Duration::from_secs(1), receiver.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(second.event_type, "C2C_MESSAGE_CREATE");
    assert!(connector.attempts.load(Ordering::SeqCst) >= 2);

    // The second attempt must resume the first session at its last sequence
    // rather than silently starting a fresh IDENTIFY.
    {
        let resumes = connector.resumes.lock().unwrap();
        assert!(resumes[0].is_none());
        let resumed = resumes[1].as_ref().expect("second attempt resumes");
        assert_eq!(resumed.session_id, "session-0");
        assert_eq!(resumed.seq, Some(1));
    }

    stop_tx.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn failed_connections_retry_until_shutdown() {
    struct FailingConnector(AtomicUsize);

    #[async_trait]
    impl QqGatewayConnector for FailingConnector {
        async fn connect(
            &self,
            _resume: Option<&ResumeState>,
        ) -> EmoResult<Box<dyn QqGatewaySession>> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Err(EmoError::Channel("gateway registration failed".into()))
        }
    }

    let connector = Arc::new(FailingConnector(AtomicUsize::new(0)));
    let (sender, _receiver) = tokio::sync::mpsc::channel(1);
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let connected = Arc::new(AtomicBool::new(true));
    let task = tokio::spawn(run_gateway(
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

struct PendingSession;

#[async_trait]
impl QqGatewaySession for PendingSession {
    fn session_id(&self) -> &str {
        "pending"
    }

    fn last_seq(&self) -> Option<i64> {
        None
    }

    async fn next(&mut self) -> EmoResult<QqStreamEvent> {
        std::future::pending().await
    }
}

struct CountingConnector {
    attempts: AtomicUsize,
}

#[async_trait]
impl QqGatewayConnector for CountingConnector {
    async fn connect(&self, _resume: Option<&ResumeState>) -> EmoResult<Box<dyn QqGatewaySession>> {
        self.attempts.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(PendingSession))
    }
}

#[tokio::test]
async fn construction_does_not_connect_and_connect_starts_the_gateway() {
    let connector = Arc::new(CountingConnector {
        attempts: AtomicUsize::new(0),
    });
    let channel = QqChannel::with_connector(
        config(),
        Arc::new(MockTransport::default()),
        connector.clone(),
    )
    .unwrap();

    let info = channel.info();
    assert_eq!(info.id, "qq");
    assert_eq!(info.display_name, "QQ");
    assert!(info.can_send_text);
    assert!(info.can_send_file);
    assert!(info.can_download);
    assert!(!info.connected);
    assert_eq!(connector.attempts.load(Ordering::SeqCst), 0);

    channel.connect().await.unwrap();
    for _ in 0..100 {
        if connector.attempts.load(Ordering::SeqCst) > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(connector.attempts.load(Ordering::SeqCst), 1);
    assert!(channel.info().connected);

    channel.shutdown().await;
    assert!(!channel.info().connected);
    // Shutdown must not start a second gateway connection.
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(connector.attempts.load(Ordering::SeqCst), 1);
}
