use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use emo_core::Policy;
use emo_daemon::{Command, EmoPaths, IpcClient, ResponseBody, ServerConfig, start};
use emo_testkit::FakeChannel;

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

#[tokio::test]
async fn canary_does_not_reach_disk_after_send_receive_and_restart() {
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
        "emo-canary-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );

    let (channel, injector) = FakeChannel::new();
    let handle = start(
        paths.clone(),
        ServerConfig {
            policy: Policy {
                allow_send: true,
                ..Policy::default()
            },
            ..ServerConfig::default()
        },
        vec![Arc::new(channel)],
    )
    .await
    .unwrap();
    let client = IpcClient::new(&paths);

    injector
        .inject_text("canary-conversation", "canary-message", &canary)
        .unwrap();
    let mut read_body = String::new();
    for _ in 0..50 {
        let ResponseBody::Messages { messages, .. } = client
            .request(Command::ReadMessages {
                conversation_id: Some("canary-conversation".into()),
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
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(
        read_body, canary,
        "the canary must have traversed the daemon"
    );

    let ResponseBody::Sent { .. } = client
        .request(Command::SendMessage {
            channel: "fake".into(),
            conversation_id: "canary-conversation".into(),
            body_base64: BASE64
                .encode(format!("{canary}-outbound").as_bytes())
                .into(),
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
    handle.shutdown().await.unwrap();

    let (channel_after_restart, _) = FakeChannel::new();
    let handle = start(
        paths,
        ServerConfig::default(),
        vec![Arc::new(channel_after_restart)],
    )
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
            "canary content persisted in {}",
            entry.path().display()
        );
    }
    assert!(
        scanned >= 2,
        "scan must include the database and captured log"
    );
}
