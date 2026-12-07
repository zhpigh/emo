use std::io::Write;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use emo_channel_qq::{
    Destination, QqChannel, QqConfig, QqGatewayConnector, QqGatewaySession, QqTransport,
    ResumeState,
};
use emo_core::{Policy, SecretBytes, hash_bytes};
use emo_daemon::{Command, EmoPaths, IpcClient, ResponseBody, ServerConfig, start};
use serde_json::json;

#[derive(Clone, Default)]
struct LogCapture(Arc<Mutex<Vec<u8>>>);

impl Write for LogCapture {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct RecordingTransport {
    sends: AtomicUsize,
    last_size: AtomicUsize,
    last_hash: Mutex<String>,
}

impl RecordingTransport {
    fn new() -> Self {
        Self {
            sends: AtomicUsize::new(0),
            last_size: AtomicUsize::new(0),
            last_hash: Mutex::new(String::new()),
        }
    }
}

#[async_trait]
impl QqTransport for RecordingTransport {
    async fn send_text(
        &self,
        destination: Destination,
        text: &str,
        reply_to: Option<&str>,
        msg_seq: u32,
    ) -> emo_core::EmoResult<String> {
        assert_eq!(destination, Destination::User("USER_OPENID_1".into()));
        assert!(reply_to.is_none());
        assert_eq!(msg_seq, 1);
        self.sends.fetch_add(1, Ordering::SeqCst);
        self.last_size.store(text.len(), Ordering::SeqCst);
        *self.last_hash.lock().unwrap() = hash_bytes(text.as_bytes());
        Ok("qq-canary-sent".into())
    }

    async fn send_file(
        &self,
        _destination: Destination,
        _file_name: &str,
        _bytes: &SecretBytes,
        _reply_to: Option<&str>,
        _msg_seq: u32,
    ) -> emo_core::EmoResult<String> {
        unreachable!("the canary test sends text only")
    }

    async fn download_file(&self, _url: &str) -> emo_core::EmoResult<Vec<u8>> {
        unreachable!("the canary test does not download")
    }
}

struct NoopConnector;

#[async_trait]
impl QqGatewayConnector for NoopConnector {
    async fn connect(
        &self,
        _resume: Option<&ResumeState>,
    ) -> emo_core::EmoResult<Box<dyn QqGatewaySession>> {
        Err(emo_core::EmoError::Channel("no network in tests".into()))
    }
}

fn make_channel(transport: Arc<RecordingTransport>) -> Arc<QqChannel> {
    QqChannel::with_connector(
        QqConfig::new(
            "qq_test",
            "secret",
            "https://api.sgroup.qq.com",
            "https://bots.qq.com/app/getAppAccessToken",
        ),
        transport,
        Arc::new(NoopConnector),
    )
    .unwrap()
}

#[tokio::test]
async fn qq_canary_does_not_reach_disk_after_send_receive_and_restart() {
    let capture = LogCapture::default();
    let make_writer = capture.clone();
    tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || make_writer.clone())
        .init();

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let paths = EmoPaths::from_home(root.join("user").join(".local/share/emo"));
    let canary = format!(
        "emo-qq-canary-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );

    let transport = Arc::new(RecordingTransport::new());
    let channel = make_channel(Arc::clone(&transport));
    let handle = start(
        paths.clone(),
        ServerConfig {
            policy: Policy {
                allow_send: true,
                ..Policy::default()
            },
            ..ServerConfig::default()
        },
        vec![channel.clone()],
    )
    .await
    .unwrap();
    let client = IpcClient::new(&paths);
    assert!(channel.enqueue_event(
        "C2C_MESSAGE_CREATE",
        json!({
            "id": "qq-msg-canary",
            "author": {
                "user_openid": "USER_OPENID_1",
                "bot": false
            },
            "content": canary,
            "timestamp": "2026-07-21T10:00:00+08:00",
            "attachments": [],
            "mentions": []
        }),
    ));

    let mut read_body = String::new();
    for _ in 0..50 {
        let ResponseBody::Messages { messages, .. } = client
            .request(Command::ReadMessages {
                conversation_id: Some("user:USER_OPENID_1".into()),
                after: None,
                limit: Some(10),
            })
            .await
            .unwrap()
        else {
            panic!("expected messages");
        };
        if let Some(text) = messages.first().and_then(|message| message.text.as_deref()) {
            read_body = text.to_owned();
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(read_body, canary, "the canary must traverse the QQ channel");

    let outbound = format!("{canary}-outbound");
    let ResponseBody::Sent { .. } = client
        .request(Command::SendMessage {
            channel: "qq".into(),
            conversation_id: "user:USER_OPENID_1".into(),
            body_base64: BASE64.encode(outbound.as_bytes()).into(),
            file_name: None,
            reply_to: None,
            email: None,

            desktop_target_label: None,
        })
        .await
        .unwrap()
    else {
        panic!("expected sent");
    };
    assert_eq!(transport.sends.load(Ordering::SeqCst), 1);
    assert_eq!(transport.last_size.load(Ordering::SeqCst), outbound.len());
    assert_eq!(
        *transport.last_hash.lock().unwrap(),
        hash_bytes(outbound.as_bytes())
    );
    handle.shutdown().await.unwrap();

    let channel_after_restart = make_channel(Arc::new(RecordingTransport::new()));
    let handle = start(paths, ServerConfig::default(), vec![channel_after_restart])
        .await
        .unwrap();
    handle.shutdown().await.unwrap();

    std::fs::create_dir_all(root.join("logs")).unwrap();
    let log_path = root.join("logs/daemon.log");
    std::fs::write(&log_path, capture.0.lock().unwrap().as_slice()).unwrap();

    let mut scanned = 0;
    for entry in walkdir::WalkDir::new(root) {
        let entry = entry.unwrap();
        if !entry.file_type().is_file() {
            continue;
        }
        scanned += 1;
        let bytes = std::fs::read(entry.path()).unwrap();
        assert!(
            !bytes
                .windows(canary.len())
                .any(|window| window == canary.as_bytes()),
            "QQ canary content persisted in {}",
            entry.path().display()
        );
    }
    assert!(
        scanned >= 2,
        "scan must include the database and captured log"
    );
}
