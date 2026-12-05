use std::collections::HashMap;
use std::os::unix::fs::FileTypeExt;
use std::time::Duration;

use emo_channel_xiaohongshu::register;
use emo_core::SecretBytes;
use emo_webhook::{
    ConnectionProfile, ConnectionStatus, WebhookCapability, WebhookListenerConfig, WebhookRegistry,
    WebhookServer,
};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

const TOKEN_ENV: &str = "EMO_XIAOHONGSHU_HTTP_TEST_TOKEN";
const TOKEN: &str = "synthetic-token";
const GATEWAY_TOKEN: &str = "synthetic-gateway-token";
const TARGET: &str = "/v1/webhooks/xiaohongshu/main?signature=6ff3dfca30b1b58268d81ebbc82c59c34ed17f77&timestamp=1700000000&nonce=nonce&echostr=challenge-value";

fn profile() -> ConnectionProfile {
    let mut profile = ConnectionProfile::new("main", "xiaohongshu", "enterprise", "mini_app");
    profile.enabled = true;
    profile.ingress.configured = true;
    profile.capabilities.verified = true;
    profile.capabilities.challenge = true;
    // Requesting operations the adapter does not implement must not make them
    // effective. Attachment parents are present so profile validation succeeds.
    profile.capabilities.inbound_event = true;
    profile.capabilities.send_in_session = true;
    profile.capabilities.attachment_receive = true;
    profile.capabilities.attachment_send = true;
    profile.signing_secret_env = Some(TOKEN_ENV.into());
    profile.validate().unwrap();
    profile
}

async fn request(
    path: &std::path::Path,
    method: &str,
    target: &str,
    body: &str,
) -> (u16, HashMap<String, String>, Vec<u8>) {
    let mut stream = UnixStream::connect(path).await.unwrap();
    let request = format!(
        "{method} {target} HTTP/1.1\r\nHost: localhost\r\nX-Emo-Gateway-Token: {GATEWAY_TOKEN}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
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
    let headers: HashMap<String, String> = lines
        .map(|line| {
            let (name, value) = line.split_once(':').unwrap();
            (name.to_ascii_lowercase(), value.trim().to_owned())
        })
        .collect();
    let content_length = headers
        .get("content-length")
        .map(|value| value.parse::<usize>().unwrap())
        .unwrap_or(0);
    let body = response[header_end + 4..header_end + 4 + content_length].to_vec();
    (status, headers, body)
}

#[tokio::test]
async fn private_socket_serves_only_verified_challenges_and_rejects_callbacks() {
    unsafe { std::env::set_var(TOKEN_ENV, TOKEN) };
    let temp = TempDir::new().unwrap();
    let socket = temp.path().join("webhook.sock");
    let configured_profile = profile();
    let mut registry = WebhookRegistry::from_profiles(vec![configured_profile.clone()]).unwrap();
    register(&mut registry).unwrap();

    let diagnostic = registry.diagnostic("main").unwrap();
    assert_eq!(diagnostic.status, ConnectionStatus::Ready);
    assert_eq!(
        diagnostic.effective_capabilities,
        vec![WebhookCapability::Challenge]
    );
    assert!(!format!("{diagnostic:?}").contains(TOKEN));

    let listener = WebhookListenerConfig {
        gateway_token: SecretBytes::from_text(GATEWAY_TOKEN),
        max_body_bytes: 64 * 1024,
        ..WebhookListenerConfig::default()
    };
    let mut server = WebhookServer::start(listener, registry, &socket)
        .await
        .unwrap();
    let _inbound = server.take_inbound();

    let (status, _, body) = request(&socket, "GET", TARGET, "").await;
    assert_eq!(status, 200);
    assert_eq!(body, b"challenge-value");

    let invalid_target = TARGET.replace("signature=6ff3", "signature=ff37");
    let (status, _, body) = request(&socket, "GET", &invalid_target, "").await;
    assert_eq!(status, 401);
    assert!(
        !body
            .windows(b"challenge-value".len())
            .any(|window| window == b"challenge-value")
    );

    let ciphertext = "synthetic-ciphertext-not-a-real-platform-body";
    let (status, _, body) = request(&socket, "POST", TARGET, ciphertext).await;
    assert_eq!(status, 400);
    assert_eq!(body, b"{\"error\":\"bad_request\"}");
    assert!(!String::from_utf8_lossy(&body).contains("success"));

    server.shutdown().await.unwrap();
    for entry in std::fs::read_dir(temp.path()).unwrap() {
        let entry = entry.unwrap();
        assert!(
            entry.file_type().unwrap().is_socket(),
            "unexpected persisted artifact: {}",
            entry.path().display()
        );
    }
}
