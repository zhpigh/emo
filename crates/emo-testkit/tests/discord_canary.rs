use std::io::Write;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use emo_channel_discord::{
    DiscordChannel, DiscordConfig, DiscordGatewayConnector, DiscordGatewaySession,
    DiscordTransport, GatewayConnectError, ResumeState,
};
use emo_core::{EmoResult, hash_bytes};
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

#[async_trait]
impl DiscordTransport for RecordingTransport {
    async fn send_text(
        &self,
        channel_id: &str,
        text: &str,
        reply_to: Option<&str>,
    ) -> EmoResult<String> {
        assert_eq!(channel_id, "223456789012345678");
        assert!(reply_to.is_none());
        self.sends.fetch_add(1, Ordering::SeqCst);
        self.last_size.store(text.len(), Ordering::SeqCst);
        *self.last_hash.lock().unwrap() = hash_bytes(text.as_bytes());
        Ok("987654321098765432".into())
    }
}

struct NoopConnector;

#[async_trait]
impl DiscordGatewayConnector for NoopConnector {
    async fn connect(
        &self,
        _resume: Option<&ResumeState>,
    ) -> Result<Box<dyn DiscordGatewaySession>, GatewayConnectError> {
        Err(GatewayConnectError::Recoverable(
            emo_core::EmoError::Channel("no network in tests".into()),
        ))
    }
}

fn make_channel(transport: Arc<RecordingTransport>) -> Arc<DiscordChannel> {
    DiscordChannel::with_connector(
        DiscordConfig::new("synthetic-discord-token-1234567890", true).unwrap(),
        transport,
        Arc::new(NoopConnector),
    )
    .unwrap()
}

#[tokio::test]
async fn discord_canary_does_not_reach_disk_after_send_receive_and_restart() {
    let capture = LogCapture::default();
    let make_writer = capture.clone();
    tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || make_writer.clone())
        .init();

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let paths = EmoPaths::from_home(root.join("user/.local/share/emo"));
    let canary = format!(
        "emo-discord-canary-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );

    let transport = Arc::new(RecordingTransport {
        sends: AtomicUsize::new(0),
        last_size: AtomicUsize::new(0),
        last_hash: Mutex::new(String::new()),
    });
    let channel = make_channel(Arc::clone(&transport));
    let handle = start(
        paths.clone(),
        ServerConfig {
            policy: emo_core::Policy {
                allow_send: true,
                allowed_channels: vec!["discord".into()],
                allowed_conversations: vec!["channel:223456789012345678".into()],
                ..Default::default()
            },
            ..Default::default()
        },
        vec![channel.clone()],
    )
    .await
    .unwrap();
    let client = IpcClient::new(&paths);
    assert!(channel.enqueue_event(
        "MESSAGE_CREATE",
        json!({
            "id": "123456789012345678",
            "channel_id": "223456789012345678",
            "type": 0,
            "author": {"id": "323456789012345678", "bot": false},
            "content": canary,
            "mentions": []
        })
    ));

    let mut read_body = String::new();
    for _ in 0..50 {
        let ResponseBody::Messages { messages, .. } = client
            .request(Command::ReadMessages {
                conversation_id: Some("channel:223456789012345678".into()),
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
    assert_eq!(
        read_body, canary,
        "the canary must traverse the Discord channel"
    );

    let outbound = format!("{canary}-outbound");
    let ResponseBody::Sent { .. } = client
        .request(Command::SendMessage {
            channel: "discord".into(),
            conversation_id: "channel:223456789012345678".into(),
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

    let channel_after_restart = make_channel(Arc::new(RecordingTransport {
        sends: AtomicUsize::new(0),
        last_size: AtomicUsize::new(0),
        last_hash: Mutex::new(String::new()),
    }));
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
            "Discord canary content persisted in {}",
            entry.path().display()
        );
    }
    assert!(
        scanned >= 2,
        "scan must include the database and captured log"
    );
}
