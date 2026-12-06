use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use emo_core::{MessageKind, SecretBytes};
use emo_webhook::{
    AckResponse, ConnectionProfile, ContentScope, EventAcceptance, RawWebhookRequest,
    VerifiedRequest, WebhookAdapter, WebhookCapability, WebhookEnvelope, WebhookEvent,
    WebhookListenerConfig, WebhookRegistry, WebhookReject, WebhookServer, opaque_ref,
    verify_hmac_sha256_hex,
};
use serde_json::Value;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::Notify;

const GATEWAY_TOKEN: &str = "synthetic-gateway-token";
const SIGNING_SECRET: &[u8] = b"synthetic-signing-secret";
const SECRET_ENV: &str = "EMO_WEBHOOK_HTTP_TEST_SIGNING_SECRET";
const TARGET: &str = "/v1/webhooks/douyin/conn-1";

struct Started {
    server: WebhookServer,
    path: PathBuf,
    _temp: TempDir,
}

fn ready_profile() -> ConnectionProfile {
    unsafe { std::env::set_var(SECRET_ENV, "synthetic-signing-secret") };
    let mut profile = ConnectionProfile::new("conn-1", "douyin", "enterprise", "mini_app");
    profile.enabled = true;
    profile.ingress.configured = true;
    profile.capabilities.verified = true;
    profile.capabilities.challenge = true;
    profile.capabilities.inbound_event = true;
    profile.signing_secret_env = Some(SECRET_ENV.into());
    profile.validate().unwrap();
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
        verify_timeout: Duration::from_secs(1),
        accept_timeout: Duration::from_secs(1),
    }
}

async fn start_server(registry: WebhookRegistry, queue_capacity: usize) -> Started {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("webhook.sock");
    let server = WebhookServer::start(listener_config(queue_capacity), registry, &path)
        .await
        .unwrap();
    Started {
        server,
        path,
        _temp: temp,
    }
}

async fn start_with_adapter(queue_capacity: usize) -> Started {
    let mut registry = WebhookRegistry::from_profiles(vec![ready_profile()]).unwrap();
    registry
        .register_adapter("conn-1", Arc::new(SyntheticAdapter))
        .unwrap();
    start_server(registry, queue_capacity).await
}

async fn start_with_limited_adapter(
    queue_capacity: usize,
    body_limit: Option<usize>,
    dedup: Option<emo_webhook::DedupConfig>,
) -> Started {
    let mut registry = WebhookRegistry::from_profiles(vec![ready_profile()]).unwrap();
    registry
        .register_adapter("conn-1", Arc::new(LimitedAdapter { body_limit, dedup }))
        .unwrap();
    start_server(registry, queue_capacity).await
}

fn signature(target: &str, body: &str) -> String {
    use hmac::{Hmac, Mac};
    let mut mac = Hmac::<sha2::Sha256>::new_from_slice(SIGNING_SECRET).unwrap();
    mac.update(target.as_bytes());
    mac.update(&[0]);
    mac.update(body.as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

async fn send_request(
    path: &Path,
    target: &str,
    token: Option<&str>,
    body: &str,
    signature: Option<&str>,
    extra_headers: &[(&str, &str)],
) -> (u16, HashMap<String, String>, Vec<u8>) {
    let mut stream = UnixStream::connect(path).await.unwrap();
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

    let mut response = BufReader::new(stream);
    let mut framed_response = Vec::new();
    let mut line = Vec::new();
    tokio::time::timeout(
        Duration::from_secs(2),
        response.read_until(b'\n', &mut line),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(
        !line.is_empty(),
        "server closed before sending an HTTP status line"
    );
    framed_response.extend_from_slice(&line);

    let mut content_length = None;
    loop {
        line.clear();
        tokio::time::timeout(
            Duration::from_secs(2),
            response.read_until(b'\n', &mut line),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(
            !line.is_empty(),
            "server closed before completing HTTP headers"
        );
        let is_end = line == b"\r\n";
        if !is_end
            && let Some((name, value)) = std::str::from_utf8(&line)
                .unwrap()
                .trim_end_matches("\r\n")
                .split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            content_length = Some(value.trim().parse::<usize>().unwrap());
        }
        framed_response.extend_from_slice(&line);
        if is_end {
            break;
        }
    }

    let content_length = content_length.expect("HTTP response must declare Content-Length");
    let body_start = framed_response.len();
    framed_response.resize(body_start + content_length, 0);
    tokio::time::timeout(
        Duration::from_secs(2),
        response.read_exact(&mut framed_response[body_start..]),
    )
    .await
    .unwrap()
    .unwrap();
    parse_response(&framed_response)
}

fn parse_response(response: &[u8]) -> (u16, HashMap<String, String>, Vec<u8>) {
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

async fn signed_request(path: &Path, event_id: &str) -> (u16, HashMap<String, String>, Vec<u8>) {
    let body = format!(
        "{{\n  \"event_id\": \"{event_id}\",\n  \"sender\": \"raw-sender-canary\",\n  \"conversation\": \"raw-conversation-canary\",\n  \"message\": \"raw-message-canary\"\n}}"
    );
    let signature = signature(TARGET, &body);
    send_request(
        path,
        TARGET,
        Some(GATEWAY_TOKEN),
        &body,
        Some(&signature),
        &[],
    )
    .await
}

async fn accept_one(server: &mut WebhookServer, acceptance: EventAcceptance) {
    let pending = server.inbound.recv().await.unwrap();
    assert!(pending.acceptance().try_start());
    pending.acceptance().finish(acceptance);
}

async fn accepted_request(
    server: &mut WebhookServer,
    path: &Path,
    event_id: &str,
) -> (u16, HashMap<String, String>, Vec<u8>) {
    let request = tokio::spawn({
        let path = path.to_path_buf();
        let event_id = event_id.to_owned();
        async move { signed_request(&path, &event_id).await }
    });
    accept_one(server, EventAcceptance::Accepted).await;
    request.await.unwrap()
}

struct SyntheticAdapter;

struct LimitedAdapter {
    body_limit: Option<usize>,
    dedup: Option<emo_webhook::DedupConfig>,
}

struct IgnoredEventAdapter;

struct SecondVerificationAdapter {
    verifications: Arc<AtomicUsize>,
    second_verified: Arc<Notify>,
}

#[async_trait]
impl WebhookAdapter for SecondVerificationAdapter {
    fn implemented_capabilities(&self) -> Vec<WebhookCapability> {
        SyntheticAdapter.implemented_capabilities()
    }

    async fn verify(
        &self,
        request: &RawWebhookRequest,
        profile: &ConnectionProfile,
    ) -> Result<VerifiedRequest, WebhookReject> {
        if self.verifications.fetch_add(1, Ordering::SeqCst) == 1 {
            self.second_verified.notify_one();
        }
        SyntheticAdapter.verify(request, profile).await
    }
}

#[async_trait]
impl WebhookAdapter for IgnoredEventAdapter {
    fn implemented_capabilities(&self) -> Vec<WebhookCapability> {
        vec![WebhookCapability::Challenge]
    }

    async fn verify(
        &self,
        _request: &RawWebhookRequest,
        _profile: &ConnectionProfile,
    ) -> Result<VerifiedRequest, WebhookReject> {
        Ok(VerifiedRequest::Ignored {
            ack: AckResponse::json(200, "{\"ok\":true}"),
        })
    }
}

#[async_trait]
impl WebhookAdapter for LimitedAdapter {
    fn implemented_capabilities(&self) -> Vec<WebhookCapability> {
        SyntheticAdapter.implemented_capabilities()
    }

    fn request_body_limit(&self) -> Option<usize> {
        self.body_limit
    }

    fn dedup_config(&self) -> Option<emo_webhook::DedupConfig> {
        self.dedup
    }

    async fn verify(
        &self,
        request: &RawWebhookRequest,
        profile: &ConnectionProfile,
    ) -> Result<VerifiedRequest, WebhookReject> {
        SyntheticAdapter.verify(request, profile).await
    }
}

#[async_trait]
impl WebhookAdapter for SyntheticAdapter {
    fn implemented_capabilities(&self) -> Vec<WebhookCapability> {
        vec![
            WebhookCapability::Challenge,
            WebhookCapability::InboundEvent,
        ]
    }

    async fn verify(
        &self,
        request: &RawWebhookRequest,
        profile: &ConnectionProfile,
    ) -> Result<VerifiedRequest, WebhookReject> {
        let supplied = request
            .header("x-test-signature")
            .ok_or(WebhookReject::Unauthorized)?;
        // This synthetic adapter authenticates the complete request target as
        // well as the body, proving query strings reach verification intact.
        let mut signed = Vec::new();
        signed.extend_from_slice(request.target.as_bytes());
        signed.push(0);
        signed.extend_from_slice(request.body.as_bytes());
        verify_hmac_sha256_hex(SIGNING_SECRET, &signed, supplied)?;
        if request.header("x-test-challenge") == Some(b"1") {
            return Ok(VerifiedRequest::Challenge {
                response: AckResponse::text(200, "challenge-ok"),
            });
        }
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

struct HungAdapter {
    started: Arc<Notify>,
}

#[async_trait]
impl WebhookAdapter for HungAdapter {
    fn implemented_capabilities(&self) -> Vec<WebhookCapability> {
        SyntheticAdapter.implemented_capabilities()
    }

    async fn verify(
        &self,
        request: &RawWebhookRequest,
        profile: &ConnectionProfile,
    ) -> Result<VerifiedRequest, WebhookReject> {
        if request
            .body
            .as_bytes()
            .windows(b"hang-forever".len())
            .any(|window| window == b"hang-forever")
        {
            self.started.notify_one();
            std::future::pending::<()>().await;
        }
        SyntheticAdapter.verify(request, profile).await
    }
}

#[tokio::test]
async fn adapter_body_limit_and_global_limit_are_enforced_before_body_read() {
    for (adapter_limit, global_limit, body_limit) in [
        (Some(32), 64 * 1024, 32),
        (None, 32, 32),
        (Some(64), 32, 32),
    ] {
        let mut registry = WebhookRegistry::from_profiles(vec![ready_profile()]).unwrap();
        registry
            .register_adapter(
                "conn-1",
                Arc::new(LimitedAdapter {
                    body_limit: adapter_limit,
                    dedup: None,
                }),
            )
            .unwrap();
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("webhook.sock");
        let mut config = listener_config(4);
        config.max_body_bytes = global_limit;
        let mut server = WebhookServer::start(config, registry, &path).await.unwrap();
        let oversized = format!(
            "{{\"event_id\":\"limit\",\"sender\":\"s\",\"conversation\":\"c\",\"message\":\"{}\"}}",
            "x".repeat(body_limit)
        );
        let (status, _, _) = send_request(
            &path,
            TARGET,
            Some(GATEWAY_TOKEN),
            &oversized,
            Some(&signature(TARGET, &oversized)),
            &[],
        )
        .await;
        assert_eq!(status, 400);
        assert!(server.inbound.try_recv().is_err());
        server.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn invalid_adapter_limits_do_not_replace_an_existing_socket() {
    for (body_limit, dedup) in [
        (Some(0), None),
        (Some(16 * 1024 * 1024 + 1), None),
        (
            None,
            Some(emo_webhook::DedupConfig {
                capacity: 0,
                ttl: Duration::from_secs(60),
            }),
        ),
        (
            None,
            Some(emo_webhook::DedupConfig {
                capacity: 128,
                ttl: Duration::ZERO,
            }),
        ),
    ] {
        let mut registry = WebhookRegistry::from_profiles(vec![ready_profile()]).unwrap();
        registry
            .register_adapter("conn-1", Arc::new(LimitedAdapter { body_limit, dedup }))
            .unwrap();
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("webhook.sock");
        std::os::unix::fs::symlink(temp.path(), &path).unwrap();
        assert!(
            WebhookServer::start(listener_config(4), registry, &path)
                .await
                .is_err()
        );
        assert!(
            std::fs::symlink_metadata(&path)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(std::fs::read_link(&path).unwrap(), temp.path());
    }
}

#[tokio::test]
async fn ignored_events_require_effective_inbound_capability() {
    let mut registry = WebhookRegistry::from_profiles(vec![ready_profile()]).unwrap();
    registry
        .register_adapter("conn-1", Arc::new(IgnoredEventAdapter))
        .unwrap();
    let started = start_server(registry, 4).await;
    let (status, _, _) =
        send_request(&started.path, TARGET, Some(GATEWAY_TOKEN), "{}", None, &[]).await;
    assert_eq!(status, 403);
    started.server.shutdown().await.unwrap();
}

#[tokio::test]
async fn per_connection_dedup_config_is_used_instead_of_listener_defaults() {
    let dedup = emo_webhook::DedupConfig {
        capacity: 1,
        ttl: Duration::from_secs(60),
    };
    let mut started = start_with_limited_adapter(4, None, Some(dedup)).await;
    let first = tokio::spawn({
        let path = started.path.clone();
        async move { signed_request(&path, "event-dedup-1").await }
    });
    let pending = started.server.inbound.recv().await.unwrap();
    assert!(pending.acceptance().try_start());

    // The adapter's capacity of one pins the pending event and backpressures a
    // different id; the listener default of four would admit the second event.
    assert_eq!(signed_request(&started.path, "event-dedup-2").await.0, 429);

    pending.acceptance().finish(EventAcceptance::Accepted);
    assert_eq!(first.await.unwrap().0, 200);
    started.server.shutdown().await.unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn accepted_completion_ready_after_deadline_is_acked_and_deduplicated() {
    let mut registry = WebhookRegistry::from_profiles(vec![ready_profile()]).unwrap();
    registry
        .register_adapter("conn-1", Arc::new(SyntheticAdapter))
        .unwrap();
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("webhook.sock");
    let mut config = listener_config(4);
    config.accept_timeout = Duration::from_millis(50);
    let mut server = WebhookServer::start(config, registry, &path).await.unwrap();

    let request = tokio::spawn({
        let path = path.clone();
        async move { signed_request(&path, "event-late-accept").await }
    });
    let pending = server.inbound.recv().await.unwrap();
    assert!(pending.acceptance().try_start());
    // Deliberately hold the current-thread executor so the completion is ready
    // after the deadline but before the timeout branch can poll its receiver.
    std::thread::sleep(Duration::from_millis(60));
    pending.acceptance().finish(EventAcceptance::Accepted);
    assert_eq!(request.await.unwrap().0, 200);
    let duplicate = tokio::spawn({
        let path = path.clone();
        async move { signed_request(&path, "event-late-accept").await }
    });
    assert_eq!(duplicate.await.unwrap().0, 200);
    server.shutdown().await.unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn inflight_duplicate_completion_ready_after_deadline_is_acked() {
    let mut registry = WebhookRegistry::from_profiles(vec![ready_profile()]).unwrap();
    let verifications = Arc::new(AtomicUsize::new(0));
    let second_verified = Arc::new(Notify::new());
    registry
        .register_adapter(
            "conn-1",
            Arc::new(SecondVerificationAdapter {
                verifications: Arc::clone(&verifications),
                second_verified: Arc::clone(&second_verified),
            }),
        )
        .unwrap();
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("webhook.sock");
    let mut config = listener_config(4);
    config.accept_timeout = Duration::from_millis(200);
    let mut server = WebhookServer::start(config, registry, &path).await.unwrap();

    let original = tokio::spawn({
        let path = path.clone();
        async move { signed_request(&path, "event-late-duplicate").await }
    });
    let pending = server.inbound.recv().await.unwrap();
    assert!(pending.acceptance().try_start());
    let duplicate = tokio::spawn({
        let path = path.clone();
        async move { signed_request(&path, "event-late-duplicate").await }
    });
    // The adapter notifies from inside the duplicate's verification task. On
    // this current-thread runtime that task then reserves its in-flight waiter
    // and yields before this test resumes.
    second_verified.notified().await;
    tokio::task::yield_now().await;
    std::thread::sleep(Duration::from_millis(210));
    pending.acceptance().finish(EventAcceptance::Accepted);
    assert_eq!(original.await.unwrap().0, 200);
    assert_eq!(duplicate.await.unwrap().0, 200);
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn listener_is_a_private_unix_socket_and_ack_follows_daemon_acceptance() {
    let mut started = start_with_adapter(4).await;
    assert_eq!(started.server.local_path(), started.path);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&started.path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    let (status, _, body) = accepted_request(&mut started.server, &started.path, "event-1").await;
    assert_eq!(status, 200);
    assert_eq!(body, b"{\"ok\":true}");
    started.server.shutdown().await.unwrap();
    assert!(!started.path.exists());
}

#[tokio::test]
async fn unknown_connection_and_missing_or_wrong_gateway_token_are_unauthorized() {
    let started = start_with_adapter(4).await;
    let (status, _, _) = send_request(
        &started.path,
        "/v1/webhooks/douyin/missing",
        None,
        "{}",
        None,
        &[],
    )
    .await;
    assert_eq!(status, 401);

    let (status, _, _) = send_request(&started.path, TARGET, None, "{}", None, &[]).await;
    assert_eq!(status, 401);
    let (status, _, _) = send_request(
        &started.path,
        TARGET,
        Some("wrong-token"),
        "{}",
        None,
        &[("X-Forwarded-For", "127.0.0.1")],
    )
    .await;
    assert_eq!(status, 401);
    started.server.shutdown().await.unwrap();
}

#[tokio::test]
async fn signature_and_payload_failures_are_distinct() {
    let started = start_with_adapter(4).await;
    let body =
        "{\"event_id\":\"event-1\",\"sender\":\"s\",\"conversation\":\"c\",\"message\":\"m\"}";
    let (status, _, _) = send_request(
        &started.path,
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
        &started.path,
        TARGET,
        Some(GATEWAY_TOKEN),
        invalid,
        Some(&signature(TARGET, invalid)),
        &[],
    )
    .await;
    assert_eq!(status, 400);
    started.server.shutdown().await.unwrap();
}

#[tokio::test]
async fn challenge_requires_a_valid_signature_and_effective_capability() {
    let mut started = start_with_adapter(4).await;
    let body = "{\"challenge\":\"synthetic\"}";
    for supplied in [None, Some("wrong-signature")] {
        let (status, _, _) = send_request(
            &started.path,
            TARGET,
            Some(GATEWAY_TOKEN),
            body,
            supplied,
            &[("X-Test-Challenge", "1")],
        )
        .await;
        assert_eq!(status, 401);
    }
    let (status, _, response_body) = send_request(
        &started.path,
        TARGET,
        Some(GATEWAY_TOKEN),
        body,
        Some(&signature(TARGET, body)),
        &[("X-Test-Challenge", "1")],
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(response_body, b"challenge-ok");
    assert!(started.server.inbound.try_recv().is_err());
    started.server.shutdown().await.unwrap();
}

#[tokio::test]
async fn query_string_is_preserved_for_signature_verification() {
    let mut started = start_with_adapter(4).await;
    let target = format!("{TARGET}?challenge=query-canary&timestamp=123");
    let body =
        "{\"event_id\":\"query-event\",\"sender\":\"s\",\"conversation\":\"c\",\"message\":\"m\"}";
    let (status, _, _) = send_request(
        &started.path,
        &target,
        Some(GATEWAY_TOKEN),
        body,
        Some(&signature(TARGET, body)),
        &[],
    )
    .await;
    assert_eq!(status, 401, "a body/path-only signature must fail");

    let request = tokio::spawn({
        let path = started.path.clone();
        let target = target.clone();
        let body = body.to_owned();
        async move {
            send_request(
                &path,
                &target,
                Some(GATEWAY_TOKEN),
                &body,
                Some(&signature(&target, &body)),
                &[],
            )
            .await
        }
    });
    accept_one(&mut started.server, EventAcceptance::Accepted).await;
    assert_eq!(request.await.unwrap().0, 200);
    started.server.shutdown().await.unwrap();
}

#[tokio::test]
async fn send_only_and_no_scope_profiles_reject_inbound_requests() {
    for send_only in [true, false] {
        let mut profile = ConnectionProfile::new("conn-1", "douyin", "enterprise", "mini_app");
        profile.enabled = true;
        profile.capabilities.verified = true;
        profile.signing_secret_env = Some(SECRET_ENV.into());
        if send_only {
            profile.capabilities.send_in_session = true;
        } else {
            profile.ingress.configured = true;
            profile.capabilities.inbound_event = true;
            profile.permissions.required_scopes = vec!["event.read".into()];
        }
        let mut registry = WebhookRegistry::from_profiles(vec![profile]).unwrap();
        registry
            .register_adapter("conn-1", Arc::new(SyntheticAdapter))
            .unwrap();
        let mut started = start_server(registry, 4).await;
        let body = "{\"event_id\":\"forbidden\",\"sender\":\"s\",\"conversation\":\"c\",\"message\":\"m\"}";
        let (status, _, response_body) = send_request(
            &started.path,
            TARGET,
            Some(GATEWAY_TOKEN),
            body,
            Some(&signature(TARGET, body)),
            &[],
        )
        .await;
        assert!(status >= 400, "status was {status}");
        if send_only {
            assert_eq!(status, 403);
            assert_eq!(response_body, b"{\"error\":\"capability_forbidden\"}");
        }
        assert!(started.server.inbound.try_recv().is_err());
        started.server.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn duplicates_are_acked_without_second_enqueue_after_acceptance() {
    let mut started = start_with_adapter(4).await;
    assert_eq!(
        accepted_request(&mut started.server, &started.path, "event-dup")
            .await
            .0,
        200
    );
    assert_eq!(signed_request(&started.path, "event-dup").await.0, 200);
    assert!(started.server.inbound.try_recv().is_err());
    started.server.shutdown().await.unwrap();
}

#[tokio::test]
async fn rejected_event_is_not_acked_and_retry_is_not_falsely_deduplicated() {
    let mut started = start_with_adapter(4).await;
    let first = tokio::spawn({
        let path = started.path.clone();
        async move { signed_request(&path, "event-retry").await }
    });
    let pending = started.server.inbound.recv().await.unwrap();
    assert!(!first.is_finished(), "ACK must wait for daemon acceptance");
    assert!(pending.acceptance().try_start());
    pending.acceptance().finish(EventAcceptance::Rejected);
    assert_eq!(first.await.unwrap().0, 403);

    let (status, _, body) =
        accepted_request(&mut started.server, &started.path, "event-retry").await;
    assert_eq!(status, 200);
    assert_eq!(body, b"{\"ok\":true}");
    started.server.shutdown().await.unwrap();
}

#[tokio::test]
async fn downstream_failure_is_retryable_and_not_falsely_deduplicated() {
    let mut started = start_with_adapter(4).await;
    let first = tokio::spawn({
        let path = started.path.clone();
        async move { signed_request(&path, "event-failure").await }
    });
    let pending = started.server.inbound.recv().await.unwrap();
    assert!(!first.is_finished(), "ACK must wait for daemon acceptance");
    assert!(pending.acceptance().try_start());
    pending.acceptance().finish(EventAcceptance::Failed);
    assert_eq!(first.await.unwrap().0, 503);

    assert_eq!(
        accepted_request(&mut started.server, &started.path, "event-failure")
            .await
            .0,
        200
    );
    started.server.shutdown().await.unwrap();
}

#[tokio::test]
async fn dropped_acceptance_completion_is_retryable_server_failure() {
    let mut started = start_with_adapter(4).await;
    let first = tokio::spawn({
        let path = started.path.clone();
        async move { signed_request(&path, "event-completion-drop").await }
    });
    let pending = started.server.inbound.recv().await.unwrap();
    drop(pending);
    assert_eq!(first.await.unwrap().0, 503);

    assert_eq!(
        accepted_request(&mut started.server, &started.path, "event-completion-drop")
            .await
            .0,
        200
    );
    started.server.shutdown().await.unwrap();
}

#[tokio::test]
async fn acceptance_timeout_is_retryable_and_rolls_back_dedup() {
    let mut registry = WebhookRegistry::from_profiles(vec![ready_profile()]).unwrap();
    registry
        .register_adapter("conn-1", Arc::new(SyntheticAdapter))
        .unwrap();
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("webhook.sock");
    let mut config = listener_config(4);
    config.accept_timeout = Duration::from_millis(50);
    let mut server = WebhookServer::start(config, registry, &path).await.unwrap();
    let first = tokio::spawn({
        let path = path.clone();
        async move { signed_request(&path, "event-timeout").await }
    });
    let pending = server.inbound.recv().await.unwrap();
    assert_eq!(first.await.unwrap().0, 503);
    assert!(!pending.acceptance().try_start());
    pending.acceptance().finish(EventAcceptance::Failed);

    let mut started = Started {
        server,
        path,
        _temp: temp,
    };
    assert_eq!(
        accepted_request(&mut started.server, &started.path, "event-timeout")
            .await
            .0,
        200
    );
    started.server.shutdown().await.unwrap();
}

#[tokio::test]
async fn in_flight_capacity_backpressures_new_ids_but_keeps_duplicate_pinned() {
    let mut registry = WebhookRegistry::from_profiles(vec![ready_profile()]).unwrap();
    registry
        .register_adapter("conn-1", Arc::new(SyntheticAdapter))
        .unwrap();
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("webhook.sock");
    let mut config = listener_config(4);
    config.dedup_capacity = 1;
    let mut server = WebhookServer::start(config, registry, &path).await.unwrap();

    let first = tokio::spawn({
        let path = path.clone();
        async move { signed_request(&path, "event-A").await }
    });
    let pending = server.inbound.recv().await.unwrap();
    let (status, _, body) = signed_request(&path, "event-B").await;
    assert_eq!(status, 429);
    assert_eq!(body, b"{\"error\":\"dedup_busy\"}");

    let duplicate = tokio::spawn({
        let path = path.clone();
        async move { signed_request(&path, "event-A").await }
    });
    tokio::task::yield_now().await;
    assert!(server.inbound.try_recv().is_err());
    assert!(!duplicate.is_finished());
    assert!(pending.acceptance().try_start());
    pending.acceptance().finish(EventAcceptance::Accepted);
    assert_eq!(first.await.unwrap().0, 200);
    assert_eq!(duplicate.await.unwrap().0, 200);
    assert!(server.inbound.try_recv().is_err());
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn timeout_after_pump_start_keeps_duplicate_in_flight_until_final_result() {
    let mut registry = WebhookRegistry::from_profiles(vec![ready_profile()]).unwrap();
    registry
        .register_adapter("conn-1", Arc::new(SyntheticAdapter))
        .unwrap();
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("webhook.sock");
    let mut config = listener_config(4);
    config.accept_timeout = Duration::from_millis(50);
    let mut server = WebhookServer::start(config, registry, &path).await.unwrap();
    let first = tokio::spawn({
        let path = path.clone();
        async move { signed_request(&path, "event-started-timeout").await }
    });
    let pending = server.inbound.recv().await.unwrap();
    assert!(pending.acceptance().try_start());
    assert_eq!(first.await.unwrap().0, 503);

    let duplicate = tokio::spawn({
        let path = path.clone();
        async move { signed_request(&path, "event-started-timeout").await }
    });
    tokio::task::yield_now().await;
    assert!(server.inbound.try_recv().is_err());
    assert!(!duplicate.is_finished());
    pending.acceptance().finish(EventAcceptance::Accepted);
    assert_eq!(duplicate.await.unwrap().0, 200);
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn concurrent_duplicate_waits_for_original_rejection_before_retrying() {
    let mut started = start_with_adapter(4).await;
    let first = tokio::spawn({
        let path = started.path.clone();
        async move { signed_request(&path, "event-concurrent").await }
    });
    let pending = started.server.inbound.recv().await.unwrap();
    let second = tokio::spawn({
        let path = started.path.clone();
        async move { signed_request(&path, "event-concurrent").await }
    });
    tokio::task::yield_now().await;
    assert!(
        !second.is_finished(),
        "duplicate must not ACK an in-flight event"
    );
    assert!(pending.acceptance().try_start());
    pending.acceptance().finish(EventAcceptance::Rejected);
    assert_eq!(first.await.unwrap().0, 403);
    accept_one(&mut started.server, EventAcceptance::Accepted).await;
    assert_eq!(second.await.unwrap().0, 200);
    started.server.shutdown().await.unwrap();
}

#[tokio::test]
async fn queue_full_is_retryable_and_does_not_leave_a_dedup_reservation() {
    let mut started = start_with_adapter(1).await;
    let first = tokio::spawn({
        let path = started.path.clone();
        async move { signed_request(&path, "event-1").await }
    });
    let first_pending = started.server.inbound.recv().await.unwrap();
    let second = tokio::spawn({
        let path = started.path.clone();
        async move { signed_request(&path, "event-2").await }
    });
    tokio::task::yield_now().await;
    let (status, headers, body) = signed_request(&started.path, "event-3").await;
    assert_eq!(status, 429);
    assert_eq!(headers.get("retry-after").map(String::as_str), Some("1"));
    assert_eq!(body, b"{\"error\":\"queue_full\"}");
    let second_pending = started.server.inbound.recv().await.unwrap();

    assert!(first_pending.acceptance().try_start());
    first_pending.acceptance().finish(EventAcceptance::Accepted);
    assert!(second_pending.acceptance().try_start());
    second_pending
        .acceptance()
        .finish(EventAcceptance::Accepted);
    assert_eq!(first.await.unwrap().0, 200);
    assert_eq!(second.await.unwrap().0, 200);
    assert_eq!(
        accepted_request(&mut started.server, &started.path, "event-3")
            .await
            .0,
        200
    );
    started.server.shutdown().await.unwrap();
}

#[tokio::test]
async fn hung_verifier_times_out_and_releases_its_connection_permit() {
    let mut registry = WebhookRegistry::from_profiles(vec![ready_profile()]).unwrap();
    let started_notify = Arc::new(Notify::new());
    registry
        .register_adapter(
            "conn-1",
            Arc::new(HungAdapter {
                started: Arc::clone(&started_notify),
            }),
        )
        .unwrap();
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("webhook.sock");
    let mut config = listener_config(4);
    config.max_concurrent_connections = 1;
    config.verify_timeout = Duration::from_millis(50);
    let mut server = WebhookServer::start(config, registry, &path).await.unwrap();

    let hang_body = "{\"event_id\":\"hang\",\"sender\":\"s\",\"conversation\":\"c\",\"message\":\"hang-forever\"}";
    let first = tokio::spawn({
        let path = path.clone();
        let hang_body = hang_body.to_owned();
        async move {
            send_request(
                &path,
                TARGET,
                Some(GATEWAY_TOKEN),
                &hang_body,
                Some(&signature(TARGET, &hang_body)),
                &[],
            )
            .await
        }
    });
    started_notify.notified().await;
    let (status, _, _) = send_request(
        &path,
        TARGET,
        Some(GATEWAY_TOKEN),
        "{}",
        Some(&signature(TARGET, "{}")),
        &[],
    )
    .await;
    assert_eq!(status, 503, "the busy semaphore must fail closed");
    assert_eq!(first.await.unwrap().0, 503, "verification must time out");
    assert_eq!(
        accepted_request(&mut server, &path, "after-timeout")
            .await
            .0,
        200,
        "the timed-out permit must be reusable"
    );
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn expect_continue_receives_interim_response_before_body() {
    let mut started = start_with_adapter(4).await;
    let body =
        "{\"event_id\":\"expect\",\"sender\":\"s\",\"conversation\":\"c\",\"message\":\"m\"}";
    let mut stream = UnixStream::connect(&started.path).await.unwrap();
    stream
        .write_all(
            format!(
                "POST {TARGET} HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nExpect: 100-continue\r\nX-Emo-Gateway-Token: {GATEWAY_TOKEN}\r\nX-Test-Signature: {}\r\nConnection: close\r\n\r\n",
                body.len(),
                signature(TARGET, body)
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let mut interim = [0_u8; 25];
    tokio::time::timeout(Duration::from_secs(1), stream.read_exact(&mut interim))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&interim, b"HTTP/1.1 100 Continue\r\n\r\n");
    stream.write_all(body.as_bytes()).await.unwrap();
    accept_one(&mut started.server, EventAcceptance::Accepted).await;
    let mut response = Vec::new();
    stream.read_to_end(&mut response).await.unwrap();
    assert_eq!(parse_response(&response).0, 200);
    started.server.shutdown().await.unwrap();
}

#[tokio::test]
async fn unsupported_expect_is_rejected_without_waiting_for_body() {
    let started = start_with_adapter(4).await;
    let mut stream = UnixStream::connect(&started.path).await.unwrap();
    stream
        .write_all(
            format!(
                "POST {TARGET} HTTP/1.1\r\nHost: localhost\r\nContent-Length: 10\r\nExpect: something-else\r\nConnection: close\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let mut response = Vec::new();
    tokio::time::timeout(Duration::from_secs(1), stream.read_to_end(&mut response))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(parse_response(&response).0, 400);
    started.server.shutdown().await.unwrap();
}

#[tokio::test]
async fn unavailable_adapter_or_listener_returns_503() {
    let registry = WebhookRegistry::from_profiles(vec![ready_profile()]).unwrap();
    let started = start_server(registry, 4).await;
    let body = "{}";
    let (status, _, response_body) = send_request(
        &started.path,
        TARGET,
        Some(GATEWAY_TOKEN),
        body,
        Some(&signature(TARGET, body)),
        &[],
    )
    .await;
    assert_eq!(status, 503);
    assert_eq!(response_body, b"{\"error\":\"unavailable\"}");
    started.server.shutdown().await.unwrap();

    let started = start_with_adapter(4).await;
    started.server.set_accepting(false);
    let (status, headers, _) =
        send_request(&started.path, TARGET, Some(GATEWAY_TOKEN), "{}", None, &[]).await;
    assert_eq!(status, 503);
    assert_eq!(headers.get("retry-after").map(String::as_str), Some("1"));
    started.server.shutdown().await.unwrap();
}

#[tokio::test]
async fn dropping_old_listener_does_not_unlink_replacement_socket() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("webhook.sock");
    let mut first_registry = WebhookRegistry::from_profiles(vec![ready_profile()]).unwrap();
    first_registry
        .register_adapter("conn-1", Arc::new(SyntheticAdapter))
        .unwrap();
    let first = WebhookServer::start(listener_config(8), first_registry, &path)
        .await
        .unwrap();
    // Simulate the home-lock owner removing the old pathname before rebinding.
    std::fs::remove_file(&path).unwrap();

    let mut registry = WebhookRegistry::from_profiles(vec![ready_profile()]).unwrap();
    registry
        .register_adapter("conn-1", Arc::new(SyntheticAdapter))
        .unwrap();
    let replacement = WebhookServer::start(listener_config(8), registry, &path)
        .await
        .unwrap();
    let replacement_identity = {
        use std::os::unix::fs::MetadataExt;
        let metadata = std::fs::metadata(&path).unwrap();
        (metadata.dev(), metadata.ino())
    };

    first.shutdown().await.unwrap();
    assert!(
        path.exists(),
        "old listener cleanup must not unlink replacement"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let metadata = std::fs::metadata(&path).unwrap();
        assert_eq!((metadata.dev(), metadata.ino()), replacement_identity);
    }
    replacement.shutdown().await.unwrap();
}

#[tokio::test]
async fn stale_socket_is_replaced_before_a_new_listener_binds() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("webhook.sock");
    let stale = tokio::net::UnixListener::bind(&path).unwrap();
    drop(stale);
    assert!(path.exists(), "a crashed listener can leave a socket file");
    let mut registry = WebhookRegistry::from_profiles(vec![ready_profile()]).unwrap();
    registry
        .register_adapter("conn-1", Arc::new(SyntheticAdapter))
        .unwrap();
    let mut server = WebhookServer::start(listener_config(4), registry, &path)
        .await
        .unwrap();
    assert_eq!(
        accepted_request(&mut server, &path, "after-crash").await.0,
        200
    );
    server.shutdown().await.unwrap();
}
