use std::io::Write;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use emo_channel_telegram::{TelegramChannel, TelegramConfig, TelegramTransport, TransportError};
use emo_core::hash_bytes;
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

#[derive(Default)]
struct RecordingTransport {
    sends: AtomicUsize,
    last_size: AtomicUsize,
    last_hash: Mutex<String>,
}

#[async_trait]
impl TelegramTransport for RecordingTransport {
    async fn get_updates(
        &self,
        _offset: Option<i64>,
        _timeout_seconds: u32,
    ) -> Result<Vec<serde_json::Value>, TransportError> {
        std::future::pending().await
    }

    async fn send_text(
        &self,
        chat_id: i64,
        text: &str,
        reply_to: Option<i64>,
        message_thread_id: Option<i64>,
    ) -> Result<String, TransportError> {
        assert_eq!(chat_id, 424242);
        assert_eq!(reply_to, None);
        assert_eq!(message_thread_id, None);
        self.sends.fetch_add(1, Ordering::SeqCst);
        self.last_size.store(text.len(), Ordering::SeqCst);
        *self.last_hash.lock().unwrap() = hash_bytes(text.as_bytes());
        Ok("telegram-canary-sent".into())
    }
}

fn channel(transport: Arc<RecordingTransport>) -> Arc<TelegramChannel> {
    TelegramChannel::with_transport(TelegramConfig::new("123456:fixture-secret"), transport)
        .unwrap()
}

#[tokio::test]
async fn telegram_canary_does_not_reach_disk_after_send_receive_and_restart() {
    let capture = LogCapture::default();
    let writer = capture.clone();
    tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .init();

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let paths = EmoPaths::from_home(root.join("user/.local/share/emo"));
    let canary = format!(
        "emo-telegram-canary-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let transport = Arc::new(RecordingTransport::default());
    let first = channel(Arc::clone(&transport));
    let handle = start(
        paths.clone(),
        ServerConfig {
            policy: emo_core::Policy {
                allow_send: true,
                allowed_channels: vec!["telegram".into()],
                allowed_conversations: vec!["chat:424242".into()],
                ..Default::default()
            },
            ..Default::default()
        },
        vec![first.clone()],
    )
    .await
    .unwrap();
    let client = IpcClient::new(&paths);
    assert!(first.enqueue_update(json!({
        "update_id": 1,
        "message": {
            "message_id": 7,
            "date": 1784599200,
            "chat": {"id": 424242, "type": "private"},
            "from": {"id": 424242, "is_bot": false},
            "text": canary
        }
    })));

    let mut received = String::new();
    for _ in 0..100 {
        let ResponseBody::Messages { messages, .. } = client
            .request(Command::ReadMessages {
                conversation_id: Some("chat:424242".into()),
                after: None,
                limit: Some(10),
            })
            .await
            .unwrap()
        else {
            panic!("expected messages");
        };
        if let Some(text) = messages.first().and_then(|message| message.text.as_deref()) {
            received = text.to_owned();
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(received, canary, "canary must traverse Telegram");

    let outbound = format!("{canary}-outbound");
    let ResponseBody::Sent { .. } = client
        .request(Command::SendMessage {
            channel: "telegram".into(),
            conversation_id: "chat:424242".into(),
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

    let second = channel(Arc::new(RecordingTransport::default()));
    let handle = start(paths, ServerConfig::default(), vec![second])
        .await
        .unwrap();
    handle.shutdown().await.unwrap();

    std::fs::create_dir_all(root.join("logs")).unwrap();
    std::fs::write(
        root.join("logs/daemon.log"),
        capture.0.lock().unwrap().as_slice(),
    )
    .unwrap();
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
            "Telegram canary persisted in {}",
            entry.path().display()
        );
    }
    assert!(scanned >= 2, "scan database and captured log");
}
