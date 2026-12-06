use std::io::Write;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use emo_core::{
    AttachmentRef, ChannelInfo, EmoError, EmoResult, EventSource, MessageKind, SecretBytes,
    SentRef, now_unix_ms,
};
use emo_daemon::{Command, EmoPaths, IpcClient, ResponseBody, ServerConfig, start};
use emo_webhook::{
    AckResponse, ConnectionProfile, ConnectionStatus, ContentScope, RawWebhookRequest,
    VerifiedRequest, WebhookAdapter, WebhookCapability, WebhookConfig, WebhookEnvelope,
    WebhookEvent, WebhookListenerConfig, WebhookRegistry, WebhookReject, opaque_ref,
    verify_hmac_sha256_hex,
};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

const GATEWAY_TOKEN: &str = "webhook-canary-gateway-token";
const SIGNING_SECRET: &[u8] = b"webhook-canary-signing-secret";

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

struct CanaryAdapter;

#[async_trait]
impl WebhookAdapter for CanaryAdapter {
    fn implemented_capabilities(&self) -> Vec<WebhookCapability> {
        vec![WebhookCapability::InboundEvent]
    }

    async fn verify(
        &self,
        request: &RawWebhookRequest,
        profile: &ConnectionProfile,
    ) -> Result<VerifiedRequest, WebhookReject> {
        let signature = request
            .header("x-test-signature")
            .ok_or(WebhookReject::Unauthorized)?;
        verify_hmac_sha256_hex(SIGNING_SECRET, request.body.as_bytes(), signature)?;
        let event = WebhookEvent {
            envelope: WebhookEnvelope {
                channel: profile.channel.clone(),
                connection_id: profile.connection_id.clone(),
                event_id: opaque_ref(SIGNING_SECRET, "event", "canary-event"),
                event_type: "message.received".into(),
                occurred_at: now_unix_ms(),
                received_at: now_unix_ms(),
                sender_ref: Some(opaque_ref(SIGNING_SECRET, "sender", "canary-sender")),
                conversation_ref: Some(opaque_ref(
                    SIGNING_SECRET,
                    "conversation",
                    "canary-conversation",
                )),
                message_ref: Some(opaque_ref(SIGNING_SECRET, "message", "canary-message")),
                content_scope: ContentScope::MemoryOnly,
                capabilities: vec![WebhookCapability::InboundEvent],
            },
            body: SecretBytes::new(request.body.as_bytes().to_vec()),
            kind: MessageKind::Text,
            reply_to: None,
            attachments: Vec::new(),
        };
        Ok(VerifiedRequest::Event {
            event: Box::new(event),
            ack: AckResponse::json(200, "{\"ok\":true}"),
        })
    }
}

struct CanaryChannel;

#[async_trait::async_trait]
impl emo_core::EventSource for CanaryChannel {
    fn id(&self) -> &str {
        "douyin"
    }

    async fn next_event(&self) -> Option<emo_core::InboundMessage> {
        std::future::pending().await
    }
}

#[async_trait::async_trait]
impl emo_core::ChannelSender for CanaryChannel {
    async fn send_text(
        &self,
        _conversation_id: &str,
        _text: &SecretBytes,
        _reply_to: Option<&str>,
    ) -> EmoResult<SentRef> {
        Err(EmoError::Channel("canary channel does not send".into()))
    }

    async fn send_file(
        &self,
        _conversation_id: &str,
        _file_name: &str,
        _bytes: &SecretBytes,
        _reply_to: Option<&str>,
    ) -> EmoResult<SentRef> {
        Err(EmoError::Channel("canary channel does not send".into()))
    }

    async fn download_file(
        &self,
        _attachment: &AttachmentRef,
        _destination: &Path,
    ) -> EmoResult<u64> {
        Err(EmoError::Channel("canary channel does not download".into()))
    }
}

impl emo_core::Channel for CanaryChannel {
    fn info(&self) -> ChannelInfo {
        ChannelInfo {
            id: self.id().into(),
            display_name: "Canary channel".into(),
            connected: true,
            can_send_text: false,
            can_send_file: false,
            can_download: false,
        }
    }
}

fn ready_profile() -> ConnectionProfile {
    let mut profile = ConnectionProfile::new("canary-conn", "douyin", "enterprise", "mini_app");
    profile.enabled = true;
    profile.ingress.configured = true;
    profile.capabilities.verified = true;
    profile.capabilities.inbound_event = true;
    profile.signing_secret_env = Some("EMO_WEBHOOK_CANARY_SIGNING_SECRET".into());
    unsafe { std::env::set_var("EMO_WEBHOOK_CANARY_SIGNING_SECRET", "synthetic") };
    profile.validate().unwrap();
    profile
}

fn webhook_config() -> WebhookConfig {
    let mut registry = WebhookRegistry::from_profiles(vec![ready_profile()]).unwrap();
    registry
        .register_adapter("canary-conn", Arc::new(CanaryAdapter))
        .unwrap();
    WebhookConfig {
        registry,
        listener: Some(WebhookListenerConfig {
            gateway_token: SecretBytes::from_text(GATEWAY_TOKEN),
            queue_capacity: 8,
            max_body_bytes: 64 * 1024,
            dedup_capacity: 32,
            dedup_ttl: Duration::from_secs(60),
            max_concurrent_connections: 4,
            verify_timeout: Duration::from_secs(1),
            accept_timeout: Duration::from_secs(1),
        }),
    }
}

fn canary_channels() -> Vec<Arc<dyn emo_core::Channel>> {
    vec![Arc::new(CanaryChannel)]
}

fn signature(body: &[u8]) -> String {
    use hmac::{Hmac, Mac};
    let mut mac = Hmac::<sha2::Sha256>::new_from_slice(SIGNING_SECRET).unwrap();
    mac.update(body);
    hex::encode(mac.finalize().into_bytes())
}

async fn post_canary(path: &Path, body: &[u8]) -> u16 {
    let mut stream = UnixStream::connect(path).await.unwrap();
    let request = format!(
        "POST /v1/webhooks/douyin/canary-conn HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nX-Emo-Gateway-Token: {GATEWAY_TOKEN}\r\nX-Test-Signature: {}\r\nConnection: close\r\n\r\n",
        body.len(),
        signature(body)
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    stream.write_all(body).await.unwrap();
    stream.flush().await.unwrap();
    let mut response = Vec::new();
    tokio::time::timeout(Duration::from_secs(2), stream.read_to_end(&mut response))
        .await
        .unwrap()
        .unwrap();
    let header_end = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .unwrap();
    let status_line = std::str::from_utf8(&response[..header_end])
        .unwrap()
        .lines()
        .next()
        .unwrap();
    status_line
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap()
}

#[tokio::test]
async fn webhook_listener_waits_for_the_exclusive_daemon_lock() {
    let temp = tempfile::tempdir().unwrap();
    let paths = EmoPaths::from_home(temp.path().join("emo"));
    let handle = start(
        paths.clone(),
        ServerConfig {
            webhook: webhook_config(),
            ..ServerConfig::default()
        },
        canary_channels(),
    )
    .await
    .unwrap();
    let socket = handle
        .webhook_socket
        .clone()
        .expect("webhook listener socket");
    assert_eq!(socket, paths.webhook_socket());
    assert!(socket.exists());

    let error = match start(
        paths,
        ServerConfig {
            webhook: webhook_config(),
            ..ServerConfig::default()
        },
        canary_channels(),
    )
    .await
    {
        Ok(_) => panic!("a second daemon must not acquire the same home"),
        Err(error) => error,
    };
    assert!(
        error.to_string().contains("already running"),
        "the home lock must fail before a competing listener bind"
    );
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn webhook_socket_replaces_stale_crash_state_and_is_removed_on_shutdown() {
    let temp = tempfile::tempdir().unwrap();
    let paths = EmoPaths::from_home(temp.path().join("emo"));
    paths.prepare().unwrap();
    let stale = tokio::net::UnixListener::bind(paths.webhook_socket()).unwrap();
    drop(stale);
    assert!(paths.webhook_socket().exists());

    let handle = start(
        paths.clone(),
        ServerConfig {
            webhook: webhook_config(),
            ..ServerConfig::default()
        },
        canary_channels(),
    )
    .await
    .unwrap();
    let socket = handle
        .webhook_socket
        .clone()
        .expect("webhook listener socket");
    assert_eq!(socket, paths.webhook_socket());
    assert!(!paths.run_dir().join("webhook-port").exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&socket).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let run_mode = std::fs::metadata(paths.run_dir())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(run_mode, 0o700);
    }

    handle.shutdown().await.unwrap();
    assert!(!paths.webhook_socket().exists());
}

#[tokio::test]
async fn ring_capacity_rejection_is_not_acked_stored_or_deduplicated() {
    let temp = tempfile::tempdir().unwrap();
    let paths = EmoPaths::from_home(temp.path().join("emo"));
    let handle = start(
        paths.clone(),
        ServerConfig {
            ring: emo_daemon::RingConfig {
                max_bytes: 1,
                ..emo_daemon::RingConfig::default()
            },
            webhook: webhook_config(),
            ..ServerConfig::default()
        },
        canary_channels(),
    )
    .await
    .unwrap();
    let socket = handle.webhook_socket.as_ref().unwrap();
    assert_eq!(post_canary(socket, b"two").await, 403);

    let client = IpcClient::new(&paths);
    let ResponseBody::Status {
        ring, task_facts, ..
    } = client.request(Command::Status).await.unwrap()
    else {
        panic!("expected status");
    };
    assert_eq!(ring.messages, 0);
    assert_eq!(task_facts, 0);

    // The same event id is retried; it must still reach the daemon rejection,
    // rather than being ACKed from a committed dedup entry.
    assert_eq!(post_canary(socket, b"two").await, 403);
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn daemon_policy_rejection_is_not_acked_or_retained() {
    let temp = tempfile::tempdir().unwrap();
    let paths = EmoPaths::from_home(temp.path().join("emo"));
    let handle = start(
        paths.clone(),
        ServerConfig {
            policy: emo_core::Policy {
                max_message_bytes: 1,
                ..emo_core::Policy::default()
            },
            webhook: webhook_config(),
            ..ServerConfig::default()
        },
        canary_channels(),
    )
    .await
    .unwrap();
    let socket = handle
        .webhook_socket
        .as_ref()
        .expect("webhook listener socket");
    assert_eq!(post_canary(socket, b"policy-rejected-body").await, 403);

    let client = IpcClient::new(&paths);
    let ResponseBody::Messages { messages } = client
        .request(Command::ReadMessages {
            conversation_id: None,
            after: None,
            limit: Some(10),
        })
        .await
        .unwrap()
    else {
        panic!("expected messages");
    };
    assert!(messages.is_empty());
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn webhook_canary_stays_in_memory_through_daemon_and_restart() {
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
        "emo-webhook-canary-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let body = json!({ "message": canary }).to_string().into_bytes();

    let handle = start(
        paths.clone(),
        ServerConfig {
            webhook: webhook_config(),
            ..ServerConfig::default()
        },
        canary_channels(),
    )
    .await
    .unwrap();
    let socket = handle
        .webhook_socket
        .as_ref()
        .expect("webhook listener socket");
    assert_eq!(post_canary(socket, &body).await, 200);

    let client = IpcClient::new(&paths);
    let mut traversed = false;
    for _ in 0..50 {
        let ResponseBody::Messages { messages } = client
            .request(Command::ReadMessages {
                conversation_id: None,
                after: None,
                limit: Some(10),
            })
            .await
            .unwrap()
        else {
            panic!("expected messages");
        };
        if messages.iter().any(|message| {
            message
                .text
                .as_deref()
                .is_some_and(|text| text.contains(&canary))
        }) {
            traversed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(traversed, "webhook canary did not traverse the daemon");

    let ResponseBody::Connections { connections } =
        client.request(Command::ListConnections).await.unwrap()
    else {
        panic!("expected connections");
    };
    assert_eq!(connections.len(), 1);
    assert_eq!(connections[0].status, ConnectionStatus::Ready);
    let diagnostic = serde_json::to_value(&connections[0]).unwrap();
    assert_eq!(diagnostic["status"], "ready");
    assert!(diagnostic["profile"].get("status").is_none());
    assert!(diagnostic["profile"].get("reason").is_none());
    handle.shutdown().await.unwrap();

    let restarted = start(paths, ServerConfig::default(), Vec::new())
        .await
        .unwrap();
    restarted.shutdown().await.unwrap();

    let canary_bytes = canary.as_bytes();
    assert!(
        !capture
            .0
            .lock()
            .unwrap()
            .windows(canary_bytes.len())
            .any(|window| window == canary_bytes),
        "webhook canary content reached captured logs"
    );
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
                .windows(canary_bytes.len())
                .any(|window| window == canary_bytes),
            "webhook canary content persisted in {}",
            entry.path().display()
        );
    }
    assert!(scanned >= 1, "scan must include the task-fact database");
}
