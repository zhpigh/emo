use std::io::Write;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use emo_channel_viber::{TransportError, ViberChannel, ViberConfig, ViberTransport};
use emo_core::{Channel, Policy, hash_bytes};
use emo_daemon::{Command, EmoPaths, IpcClient, ResponseBody, ServerConfig, start};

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
    readiness_calls: AtomicUsize,
    sends: AtomicUsize,
    last_size: AtomicUsize,
    last_hash: Mutex<String>,
}

#[async_trait]
impl ViberTransport for RecordingTransport {
    async fn account_info(&self) -> Result<(), TransportError> {
        self.readiness_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn send_text(
        &self,
        receiver: &str,
        sender_name: &str,
        text: &str,
    ) -> Result<String, TransportError> {
        assert_eq!(receiver, "viber-user-123=");
        assert_eq!(sender_name, "emo");
        self.sends.fetch_add(1, Ordering::SeqCst);
        self.last_size.store(text.len(), Ordering::SeqCst);
        *self.last_hash.lock().unwrap() = hash_bytes(text.as_bytes());
        Ok("viber-canary-sent".into())
    }
}

fn channel(transport: Arc<RecordingTransport>) -> Arc<ViberChannel> {
    ViberChannel::with_transport(
        ViberConfig::new("fixture-secret", "emo", vec!["viber-user-123=".to_owned()]),
        transport,
    )
    .unwrap()
}

#[tokio::test]
async fn viber_outbound_canary_does_not_reach_disk_after_send_and_restart() {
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
        "emo-viber-canary-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let canary_base64 = BASE64.encode(canary.as_bytes());
    let transport = Arc::new(RecordingTransport::default());
    let first = channel(Arc::clone(&transport));
    let handle = start(
        paths.clone(),
        ServerConfig {
            policy: Policy {
                allow_send: true,
                allowed_channels: vec!["viber".into()],
                allowed_conversations: vec!["user:viber-user-123=".into()],
                ..Policy::default()
            },
            ..ServerConfig::default()
        },
        vec![first.clone()],
    )
    .await
    .unwrap();
    assert_eq!(transport.readiness_calls.load(Ordering::SeqCst), 1);
    assert!(first.info().connected);

    let sent = match client_send(&paths, &canary).await {
        ResponseBody::Sent { sent } => sent,
        _ => panic!("expected sent response"),
    };
    assert_eq!(sent.message_id, "viber-canary-sent");
    assert_eq!(transport.sends.load(Ordering::SeqCst), 1);
    assert_eq!(transport.last_size.load(Ordering::SeqCst), canary.len());
    assert_eq!(
        *transport.last_hash.lock().unwrap(),
        hash_bytes(canary.as_bytes())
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
            "Viber canary persisted in {}",
            entry.path().display()
        );
        assert!(
            !bytes
                .windows(canary_base64.len())
                .any(|window| window == canary_base64.as_bytes()),
            "Base64-encoded Viber canary persisted in {}",
            entry.path().display()
        );
    }
    assert!(scanned >= 2, "scan database and captured log");
}

async fn client_send(paths: &EmoPaths, canary: &str) -> ResponseBody {
    IpcClient::new(paths)
        .request(Command::SendMessage {
            channel: "viber".into(),
            conversation_id: "user:viber-user-123=".into(),
            body_base64: BASE64.encode(canary.as_bytes()).into(),
            file_name: None,
            reply_to: None,
            email: None,

            desktop_target_label: None,
        })
        .await
        .unwrap()
}
