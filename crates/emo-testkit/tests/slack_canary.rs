use std::io::Write;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use emo_channel_slack::{
    Destination, SlackChannel, SlackConfig, SlackConnector, SlackFrame, SlackTransport,
};
use emo_core::{EmoError, EmoResult, hash_bytes};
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

struct NoopConnector;
#[async_trait]
impl SlackConnector for NoopConnector {
    async fn open_url(&self) -> EmoResult<String> {
        Err(EmoError::Channel("no network in tests".into()))
    }
}

struct RecordingTransport {
    sends: AtomicUsize,
    hash: Mutex<String>,
}
#[async_trait]
impl SlackTransport for RecordingTransport {
    async fn send_text(
        &self,
        destination: Destination,
        text: &str,
        _thread_ts: Option<&str>,
    ) -> EmoResult<String> {
        assert_eq!(destination, Destination::Channel("C_CANARY".into()));
        self.sends.fetch_add(1, Ordering::SeqCst);
        *self.hash.lock().unwrap() = hash_bytes(text.as_bytes());
        Ok("1710000000.123456".into())
    }
}

fn channel() -> (Arc<SlackChannel>, Arc<RecordingTransport>) {
    let transport = Arc::new(RecordingTransport {
        sends: AtomicUsize::new(0),
        hash: Mutex::new(String::new()),
    });
    let channel = SlackChannel::with_transport_and_connector(
        SlackConfig::new("xapp-test", "xoxb-test"),
        transport.clone(),
        Arc::new(NoopConnector),
    )
    .unwrap();
    (channel, transport)
}

#[tokio::test]
async fn slack_canary_does_not_reach_disk_after_receive_send_and_restart() {
    let capture = LogCapture::default();
    let writer = capture.clone();
    tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .init();
    let temp = tempfile::tempdir().unwrap();
    let paths = EmoPaths::from_home(temp.path().join("home"));
    let canary = format!(
        "emo-slack-canary-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let (slack, transport) = channel();
    let handle = start(
        paths.clone(),
        ServerConfig {
            policy: emo_core::Policy {
                allow_send: true,
                allowed_channels: vec!["slack".into()],
                allowed_conversations: vec!["channel:C_CANARY".into()],
                ..Default::default()
            },
            ..Default::default()
        },
        vec![slack.clone()],
    )
    .await
    .unwrap();
    let frame = json!({
        "type":"events_api", "envelope_id":"env-canary",
        "payload":{"event_id":"Ev-canary","event":{
            "type":"app_mention","user":"U_CANARY","channel":"C_CANARY",
            "ts":"1710000000.000001","text":canary
        }}
    });
    assert!(slack.enqueue_event(SlackFrame(frame)));
    let client = IpcClient::new(&paths);
    let mut received = String::new();
    for _ in 0..100 {
        let ResponseBody::Messages { messages, .. } = client
            .request(Command::ReadMessages {
                conversation_id: Some("channel:C_CANARY".into()),
                after: None,
                limit: Some(10),
            })
            .await
            .unwrap()
        else {
            panic!("expected messages")
        };
        if let Some(text) = messages.first().and_then(|message| message.text.as_deref()) {
            received = text.to_owned();
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(received, canary);
    let outbound = format!("{canary}-outbound");
    let ResponseBody::Sent { sent } = client
        .request(Command::SendMessage {
            channel: "slack".into(),
            conversation_id: "channel:C_CANARY".into(),
            body_base64: BASE64.encode(outbound.as_bytes()).into(),
            file_name: None,
            reply_to: None,
            email: None,

            desktop_target_label: None,
        })
        .await
        .unwrap()
    else {
        panic!("expected sent")
    };
    assert_eq!(sent.message_id, "1710000000.123456");
    assert_eq!(transport.sends.load(Ordering::SeqCst), 1);
    assert_eq!(
        *transport.hash.lock().unwrap(),
        hash_bytes(outbound.as_bytes())
    );
    handle.shutdown().await.unwrap();
    let (slack, _) = channel();
    let handle = start(paths, ServerConfig::default(), vec![slack])
        .await
        .unwrap();
    handle.shutdown().await.unwrap();
    std::fs::write(
        temp.path().join("captured.log"),
        capture.0.lock().unwrap().as_slice(),
    )
    .unwrap();

    let mut scanned = 0;
    for entry in walkdir::WalkDir::new(temp.path()) {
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
            "Slack canary persisted in {}",
            entry.path().display()
        );
    }
    assert!(
        scanned >= 2,
        "scan must include the database and captured log"
    );
}
