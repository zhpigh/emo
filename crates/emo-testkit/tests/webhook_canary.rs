use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use emo_core::{SecretBytes, now_unix_ms};
use emo_daemon::{Command, EmoPaths, IpcClient, ResponseBody, ServerConfig, start};
use emo_webhook::{
    AckResponse, ConnectionProfile, ConnectionStatus, ContentScope, RawWebhookRequest,
    VerifiedRequest, WebhookAdapter, WebhookCapability, WebhookConfig, WebhookEnvelope,
    WebhookEvent, WebhookListenerConfig, WebhookRegistry, WebhookReject, opaque_ref,
    verify_hmac_sha256_hex,
};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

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
        };
        Ok(VerifiedRequest::Event {
            event: Box::new(event),
            ack: AckResponse::json(200, "{\"ok\":true}"),
        })
    }
}

fn ready_profile() -> ConnectionProfile {
    let mut profile = ConnectionProfile::new("canary-conn", "douyin", "enterprise", "mini_app");
    profile.enabled = true;
    profile.ingress.configured = true;
    profile.capabilities.verified = true;
    profile.capabilities.inbound_event = true;
    profile.validate_and_normalize().unwrap();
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
        }),
    }
}

fn signature(body: &[u8]) -> String {
    use hmac::{Hmac, Mac};
    let mut mac = Hmac::<sha2::Sha256>::new_from_slice(SIGNING_SECRET).unwrap();
    mac.update(body);
    hex::encode(mac.finalize().into_bytes())
}

async fn post_canary(address: std::net::SocketAddr, body: &[u8]) -> u16 {
    let mut stream = TcpStream::connect(address).await.unwrap();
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
        Vec::new(),
    )
    .await
    .unwrap();
    let address = handle.webhook_addr.expect("webhook listener address");
    assert_eq!(address.ip().to_string(), "127.0.0.1");
    assert_ne!(address.port(), 0);

    let error = match start(
        paths,
        ServerConfig {
            webhook: webhook_config(),
            ..ServerConfig::default()
        },
        Vec::new(),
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
async fn webhook_port_is_published_privately_and_removed_on_shutdown() {
    let temp = tempfile::tempdir().unwrap();
    let paths = EmoPaths::from_home(temp.path().join("emo"));
    paths.prepare().unwrap();
    std::fs::write(paths.webhook_port(), b"stale-port").unwrap();

    let handle = start(
        paths.clone(),
        ServerConfig {
            webhook: webhook_config(),
            ..ServerConfig::default()
        },
        Vec::new(),
    )
    .await
    .unwrap();
    let address = handle.webhook_addr.expect("webhook listener address");
    let published = std::fs::read_to_string(&handle.webhook_port_path).unwrap();
    assert_eq!(published.parse::<u16>().unwrap(), address.port());
    assert_ne!(address.port(), 0);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&handle.webhook_port_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    handle.shutdown().await.unwrap();
    assert!(!paths.webhook_port().exists());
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
        Vec::new(),
    )
    .await
    .unwrap();
    let address = handle.webhook_addr.expect("webhook listener address");
    assert_eq!(post_canary(address, &body).await, 200);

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
