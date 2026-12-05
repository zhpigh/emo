use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use emo_core::SecretBytes;
use emo_webhook::{
    AckResponse, ConnectionProfile, ContentScope, RawWebhookRequest, VerifiedRequest,
    WebhookAdapter, WebhookCapability, WebhookEnvelope, WebhookEvent, WebhookListenerConfig,
    WebhookRegistry, WebhookReject, WebhookServer, opaque_ref, verify_hmac_sha256_hex,
};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const GATEWAY_TOKEN: &str = "synthetic-gateway-token";
const SIGNING_SECRET: &[u8] = b"synthetic-signing-secret";
const TARGET: &str = "/v1/webhooks/douyin/conn-1";

fn ready_profile() -> ConnectionProfile {
    let mut profile = ConnectionProfile::new("conn-1", "douyin", "enterprise", "mini_app");
    profile.enabled = true;
    profile.ingress.configured = true;
    profile.capabilities.verified = true;
    profile.capabilities.challenge = true;
    profile.capabilities.inbound_event = true;
    profile.validate_and_normalize().unwrap();
    profile
}

fn listener_config(queue_capacity: usize) -> WebhookListenerConfig {
    WebhookListenerConfig {
        gateway_token: SecretBytes::from_text(GATEWAY_TOKEN),
        queue_capacity,
        max_body_bytes: 64 * 1024,
        dedup_capacity: 128,
        dedup_ttl: Duration::from_secs(60),
        max_concurrent_connections: 8,
    }
}

async fn start_with_adapter(queue_capacity: usize) -> (WebhookServer, SocketAddr) {
    let mut registry = WebhookRegistry::from_profiles(vec![ready_profile()]).unwrap();
    registry
        .register_adapter("conn-1", Arc::new(SyntheticAdapter))
        .unwrap();
    let server = WebhookServer::start(listener_config(queue_capacity), registry)
        .await
        .unwrap();
    let address = server.local_addr();
    (server, address)
}

fn signature(body: &str) -> String {
    use hmac::{Hmac, Mac};
    let mut mac = Hmac::<sha2::Sha256>::new_from_slice(SIGNING_SECRET).unwrap();
    mac.update(body.as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

async fn send_request(
    address: SocketAddr,
    target: &str,
    token: Option<&str>,
    body: &str,
    signature: Option<&str>,
    extra_headers: &[(&str, &str)],
) -> (u16, HashMap<String, String>, Vec<u8>) {
    let mut stream = TcpStream::connect(address).await.unwrap();
    let mut request = format!(
        "POST {target} HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    if let Some(token) = token {
        request.push_str(&format!("X-Emo-Gateway-Token: {token}\r\n"));
    }
    if let Some(signature) = signature {
        request.push_str(&format!("X-Test-Signature: {signature}\r\n"));
    }
    for (name, value) in extra_headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    request.push_str("\r\n");
    request.push_str(body);
    stream.write_all(request.as_bytes()).await.unwrap();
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
    let header_text = std::str::from_utf8(&response[..header_end]).unwrap();
    let mut lines = header_text.split("\r\n");
    let status = lines
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let mut headers = HashMap::new();
    for line in lines {
        let (name, value) = line.split_once(':').unwrap();
        headers.insert(name.to_ascii_lowercase(), value.trim().to_owned());
    }
    let body = response[header_end + 4..].to_vec();
    (status, headers, body)
}

async fn signed_request(
    address: SocketAddr,
    event_id: &str,
) -> (u16, HashMap<String, String>, Vec<u8>) {
    let body = format!(
        "{{\n  \"event_id\": \"{event_id}\",\n  \"sender\": \"raw-sender-canary\",\n  \"conversation\": \"raw-conversation-canary\",\n  \"message\": \"raw-message-canary\"\n}}"
    );
    let signature = signature(&body);
    send_request(
        address,
        TARGET,
        Some(GATEWAY_TOKEN),
        &body,
        Some(&signature),
        &[],
    )
    .await
}

struct SyntheticAdapter;

#[async_trait]
impl WebhookAdapter for SyntheticAdapter {
    async fn verify(
        &self,
        request: &RawWebhookRequest,
        profile: &ConnectionProfile,
    ) -> Result<VerifiedRequest, WebhookReject> {
        if request.header("x-test-challenge") == Some(b"1") {
            return Ok(VerifiedRequest::Challenge {
                response: AckResponse::text(200, "challenge-ok"),
            });
        }
        let supplied = request
            .header("x-test-signature")
            .ok_or(WebhookReject::Unauthorized)?;
        verify_hmac_sha256_hex(SIGNING_SECRET, request.body.as_bytes(), supplied)?;
        let payload: Value = serde_json::from_slice(request.body.as_bytes())
            .map_err(|_| WebhookReject::BadPayload)?;
        let event_id = payload
            .get("event_id")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty() && value.len() <= 128)
            .ok_or(WebhookReject::BadPayload)?;
        let sender = payload
            .get("sender")
            .and_then(Value::as_str)
            .ok_or(WebhookReject::BadPayload)?;
        let conversation = payload
            .get("conversation")
            .and_then(Value::as_str)
            .ok_or(WebhookReject::BadPayload)?;
        let message = payload
            .get("message")
            .and_then(Value::as_str)
            .ok_or(WebhookReject::BadPayload)?;
        let event = WebhookEvent {
            envelope: WebhookEnvelope {
                channel: profile.channel.clone(),
                connection_id: profile.connection_id.clone(),
                event_id: opaque_ref(SIGNING_SECRET, "event", event_id),
                event_type: "message.received".into(),
                occurred_at: 1,
                received_at: 2,
                sender_ref: Some(opaque_ref(SIGNING_SECRET, "sender", sender)),
                conversation_ref: Some(opaque_ref(SIGNING_SECRET, "conversation", conversation)),
                message_ref: Some(opaque_ref(SIGNING_SECRET, "message", message)),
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

struct BarrierAdapter {
    inner: SyntheticAdapter,
    barrier: Arc<tokio::sync::Barrier>,
    arrivals: Arc<std::sync::atomic::AtomicUsize>,
}

#[async_trait]
impl WebhookAdapter for BarrierAdapter {
    async fn verify(
        &self,
        request: &RawWebhookRequest,
        profile: &ConnectionProfile,
    ) -> Result<VerifiedRequest, WebhookReject> {
        if request
            .body
            .as_bytes()
            .windows(b"event-concurrent".len())
            .any(|window| window == b"event-concurrent")
        {
            let arrival = self
                .arrivals
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if arrival < 2 {
                self.barrier.wait().await;
            }
        }
        self.inner.verify(request, profile).await
    }
}

#[tokio::test]
async fn listener_is_loopback_only_and_ack_follows_enqueue() {
    let (mut server, address) = start_with_adapter(4).await;
    assert_eq!(address.ip().to_string(), "127.0.0.1");
    assert!(address.ip().is_loopback());
    assert_ne!(address.port(), 0, "the OS must select an ephemeral port");

    let (status, _, body) = signed_request(address, "event-1").await;
    assert_eq!(status, 200);
    assert_eq!(body, b"{\"ok\":true}");
    let event = server.inbound.recv().await.unwrap();
    assert_eq!(event.envelope.connection_id, "conn-1");
    assert!(
        event
            .envelope
            .sender_ref
            .as_ref()
            .unwrap()
            .starts_with("opaque_")
    );
    assert!(String::from_utf8_lossy(event.body.as_bytes()).contains("raw-sender-canary"));
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn unknown_connection_and_missing_or_wrong_gateway_token_are_unauthorized() {
    let (server, address) = start_with_adapter(4).await;
    let (status, _, _) = send_request(
        address,
        "/v1/webhooks/douyin/missing",
        None,
        "{}",
        None,
        &[],
    )
    .await;
    assert_eq!(status, 401);

    let (status, _, _) = send_request(address, TARGET, None, "{}", None, &[]).await;
    assert_eq!(status, 401);
    let (status, _, _) = send_request(
        address,
        TARGET,
        Some("wrong-token"),
        "{}",
        None,
        &[("X-Forwarded-For", "127.0.0.1")],
    )
    .await;
    assert_eq!(status, 401);
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn signature_and_payload_failures_are_distinct() {
    let (server, address) = start_with_adapter(4).await;
    let body =
        "{\"event_id\":\"event-1\",\"sender\":\"s\",\"conversation\":\"c\",\"message\":\"m\"}";
    let (status, _, _) = send_request(
        address,
        TARGET,
        Some(GATEWAY_TOKEN),
        body,
        Some("not-a-signature"),
        &[],
    )
    .await;
    assert_eq!(status, 401);

    let invalid = "not-json";
    let (status, _, _) = send_request(
        address,
        TARGET,
        Some(GATEWAY_TOKEN),
        invalid,
        Some(&signature(invalid)),
        &[],
    )
    .await;
    assert_eq!(status, 400);
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn challenge_is_answered_after_verification() {
    let (mut server, address) = start_with_adapter(4).await;
    let body = "{\"challenge\":\"synthetic\"}";
    let (status, _, response_body) = send_request(
        address,
        TARGET,
        Some(GATEWAY_TOKEN),
        body,
        Some(&signature(body)),
        &[("X-Test-Challenge", "1")],
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(response_body, b"challenge-ok");
    assert!(server.inbound.try_recv().is_err());
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn duplicates_are_acked_without_second_enqueue() {
    let (mut server, address) = start_with_adapter(4).await;
    assert_eq!(signed_request(address, "event-dup").await.0, 200);
    assert!(server.inbound.recv().await.is_some());
    assert_eq!(signed_request(address, "event-dup").await.0, 200);
    assert!(server.inbound.try_recv().is_err());
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn queue_full_is_retryable_and_does_not_leave_a_dedup_reservation() {
    let (mut server, address) = start_with_adapter(1).await;
    assert_eq!(signed_request(address, "event-1").await.0, 200);
    let (status, headers, body) = signed_request(address, "event-2").await;
    assert_eq!(status, 429);
    assert_eq!(headers.get("retry-after").map(String::as_str), Some("1"));
    assert_eq!(body, b"{\"error\":\"queue_full\"}");

    assert!(server.inbound.recv().await.is_some());
    assert_eq!(signed_request(address, "event-2").await.0, 200);
    assert!(server.inbound.recv().await.is_some());
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn concurrent_duplicate_cannot_ack_before_failed_enqueue_rolls_back() {
    let mut registry = WebhookRegistry::from_profiles(vec![ready_profile()]).unwrap();
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let arrivals = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    registry
        .register_adapter(
            "conn-1",
            Arc::new(BarrierAdapter {
                inner: SyntheticAdapter,
                barrier: Arc::clone(&barrier),
                arrivals: Arc::clone(&arrivals),
            }),
        )
        .unwrap();
    let mut server = WebhookServer::start(listener_config(1), registry)
        .await
        .unwrap();
    let address = server.local_addr();
    assert_eq!(signed_request(address, "event-0").await.0, 200);

    let (first, second) = tokio::join!(
        signed_request(address, "event-concurrent"),
        signed_request(address, "event-concurrent"),
    );
    assert_eq!(first.0, 429);
    assert_eq!(second.0, 429);
    assert!(server.inbound.recv().await.is_some());
    assert_eq!(signed_request(address, "event-concurrent").await.0, 200);
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn unavailable_adapter_or_listener_returns_503() {
    let registry = WebhookRegistry::from_profiles(vec![ready_profile()]).unwrap();
    let server = WebhookServer::start(listener_config(4), registry)
        .await
        .unwrap();
    let address = server.local_addr();
    let body = "{}";
    let (status, _, response_body) = send_request(
        address,
        TARGET,
        Some(GATEWAY_TOKEN),
        body,
        Some(&signature(body)),
        &[],
    )
    .await;
    assert_eq!(status, 503);
    assert_eq!(response_body, b"{\"error\":\"unavailable\"}");
    server.shutdown().await.unwrap();

    let (server, address) = start_with_adapter(4).await;
    server.set_accepting(false);
    let (status, headers, _) =
        send_request(address, TARGET, Some(GATEWAY_TOKEN), "{}", None, &[]).await;
    assert_eq!(status, 503);
    assert_eq!(headers.get("retry-after").map(String::as_str), Some("1"));
    server.shutdown().await.unwrap();
}
