use std::io::Write;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use emo_channel_teams::{
    ActivityFrame, ConnectError, Destination, TeamsChannel, TeamsConnector, TeamsSocketSession,
    TeamsTransport,
};
use emo_core::{EmoResult, Policy, hash_bytes};
use emo_daemon::{Command, EmoPaths, IpcClient, ResponseBody, ServerConfig, start};
use serde_json::json;
use tokio::sync::Notify;

const TARGET: &str = "https://smba.trafficmanager.net/amer|conversation:19:test@thread.tacv2";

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
struct RecordingTransport(Mutex<Vec<String>>);
#[async_trait]
impl TeamsTransport for RecordingTransport {
    async fn send_text(&self, destination: Destination, text: &str) -> EmoResult<String> {
        assert_eq!(destination.to_string(), TARGET);
        self.0.lock().unwrap().push(hash_bytes(text.as_bytes()));
        Ok("sent-1".into())
    }
}

struct Session(Mutex<Option<ActivityFrame>>);
#[async_trait]
impl TeamsSocketSession for Session {
    async fn next_activity(&self) -> EmoResult<Option<ActivityFrame>> {
        if let Some(activity) = self.0.lock().unwrap().take() {
            Ok(Some(activity))
        } else {
            std::future::pending().await
        }
    }
    async fn acknowledge(&self, _: &ActivityFrame, status: u16) -> EmoResult<()> {
        assert_eq!(status, 200);
        Ok(())
    }
}

#[derive(Default)]
struct Connector {
    calls: AtomicUsize,
    opened: Notify,
    activity: Mutex<Option<ActivityFrame>>,
}
#[async_trait]
impl TeamsConnector for Connector {
    async fn connect(
        &self,
        replaces: Option<&str>,
    ) -> Result<Arc<dyn TeamsSocketSession>, ConnectError> {
        assert!(replaces.is_none());
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.opened.notify_one();
        Ok(Arc::new(Session(Mutex::new(
            self.activity.lock().unwrap().take(),
        ))))
    }
}

#[tokio::test]
async fn teams_connects_after_lock_and_round_trips_without_persistence() {
    let capture = LogCapture::default();
    let writer = capture.clone();
    tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .init();
    let temp = tempfile::tempdir().unwrap();
    let paths = EmoPaths::from_home(temp.path().join("home"));
    let marker = format!(
        "teams-canary-{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let connector = Arc::new(Connector {
        activity: Mutex::new(Some(ActivityFrame::new(
            json!({"payload":{
                "type":"message","id":"inbound-1","from":{"id":"29:sender"},
                "serviceUrl":"https://smba.trafficmanager.net/amer/",
                "conversation":{"id":"19:test@thread.tacv2"},"text":marker
            }}),
            Some("1".into()),
        ))),
        ..Connector::default()
    });
    let transport = Arc::new(RecordingTransport::default());
    let channel = TeamsChannel::with_transport_and_connector(transport.clone(), connector.clone());
    assert_eq!(connector.calls.load(Ordering::SeqCst), 0);
    let config = ServerConfig {
        policy: Policy {
            allow_send: true,
            allowed_channels: vec!["teams".into()],
            allowed_conversations: vec![TARGET.into()],
            ..Policy::default()
        },
        ..ServerConfig::default()
    };
    let handle = start(paths.clone(), config, vec![channel]).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), connector.opened.notified())
        .await
        .unwrap();
    let blocked = Arc::new(Connector::default());
    let blocked_channel =
        TeamsChannel::with_transport_and_connector(transport.clone(), blocked.clone());
    match start(
        paths.clone(),
        ServerConfig::default(),
        vec![blocked_channel],
    )
    .await
    {
        Ok(_) => panic!("second daemon acquired the lock"),
        Err(error) => assert!(error.to_string().contains("already running")),
    }
    assert_eq!(connector.calls.load(Ordering::SeqCst), 1);
    assert_eq!(blocked.calls.load(Ordering::SeqCst), 0);

    let client = IpcClient::new(&paths);
    let ResponseBody::Channels { channels } = client.request(Command::ListChannels).await.unwrap()
    else {
        panic!("expected channels");
    };
    assert!(channels[0].connected && channels[0].can_send_text);
    assert!(!channels[0].can_send_file && !channels[0].can_download);
    let read = || Command::ReadMessages {
        conversation_id: Some(TARGET.into()),
        after: None,
        limit: Some(10),
    };
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let ResponseBody::Messages { messages, .. } = client.request(read()).await.unwrap()
            else {
                panic!("expected messages");
            };
            if let Some(message) = messages.first() {
                assert!(
                    message.text.as_deref() == Some(marker.as_str()),
                    "inbound text changed"
                );
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let send = |target: &str| Command::SendMessage {
        channel: "teams".into(),
        conversation_id: target.into(),
        body_base64: zeroize::Zeroizing::new(BASE64.encode(marker.as_bytes())),
        file_name: None,
        reply_to: None,
        email: None,

        desktop_target_label: None,
    };
    assert!(
        client
            .request(send(
                "https://smba.trafficmanager.net/amer|conversation:other"
            ))
            .await
            .is_err()
    );
    let ResponseBody::Sent { sent } = client.request(send(TARGET)).await.unwrap() else {
        panic!("expected sent reference");
    };
    assert_eq!(sent.message_id, "sent-1");
    assert_eq!(sent.conversation_id, TARGET);
    assert_eq!(
        transport.0.lock().unwrap().as_slice(),
        &[hash_bytes(marker.as_bytes())]
    );
    assert!(
        client
            .request(Command::SendMessage {
                channel: "teams".into(),
                conversation_id: TARGET.into(),
                body_base64: zeroize::Zeroizing::new(BASE64.encode(marker.as_bytes())),
                file_name: None,
                reply_to: Some("inbound-1".into()),
                email: None,

                desktop_target_label: None,
            })
            .await
            .is_err(),
        "Teams reply_to must fail closed through raw IPC"
    );
    assert_eq!(
        transport.0.lock().unwrap().as_slice(),
        &[hash_bytes(marker.as_bytes())],
        "rejected reply reached the transport"
    );
    handle.shutdown().await.unwrap();

    let channel = TeamsChannel::with_transport_and_connector(transport, blocked.clone());
    let handle = start(paths.clone(), ServerConfig::default(), vec![channel])
        .await
        .unwrap();
    assert!(
        IpcClient::new(&paths).request(send(TARGET)).await.is_err(),
        "default policy must deny sending"
    );
    let ResponseBody::Messages { messages, .. } =
        IpcClient::new(&paths).request(read()).await.unwrap()
    else {
        panic!("expected messages");
    };
    assert!(messages.is_empty());
    handle.shutdown().await.unwrap();

    let absent = |bytes: &[u8]| {
        !bytes
            .windows(marker.len())
            .any(|chunk| chunk == marker.as_bytes())
    };
    assert!(absent(&capture.0.lock().unwrap()), "message leaked to logs");
    let mut scanned = 0;
    for entry in walkdir::WalkDir::new(temp.path()) {
        let entry = entry.unwrap();
        if entry.file_type().is_file() {
            scanned += 1;
            assert!(
                absent(&std::fs::read(entry.path()).unwrap()),
                "message persisted in {}",
                entry.path().display()
            );
        }
    }
    assert!(scanned > 0 && paths.database().exists());
}
