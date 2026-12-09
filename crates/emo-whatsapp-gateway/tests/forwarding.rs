//! The owner-operated gateway's forwarding contract.
//!
//! These tests prove the properties the boundary depends on:
//!
//! - the gateway forwards the **untouched** body, method, and query, so
//!   Meta's raw-body signature still verifies at the daemon;
//! - the gateway injects its own local token toward the daemon and never
//!   replaces the Meta signature;
//! - an unsigned or forged POST never reaches the daemon;
//! - the gateway binds loopback only;
//! - the gateway never writes a body, a query value, or a token anywhere.

use std::sync::Arc;

use emo_whatsapp_gateway::{
    GatewayConfig, SIGNATURE_HEADER, access_line, forward, parse_request, verify_inbound,
    verify_signature,
};
use hmac::{Hmac, Mac};
use sha2::Sha256;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixListener;

const APP_SECRET: &str = "synthetic-app-secret";
const GATEWAY_TOKEN: &str = "synthetic-gateway-token";

fn config(socket_path: std::path::PathBuf) -> GatewayConfig {
    GatewayConfig {
        public_path: "/whatsapp".to_owned(),
        connection_id: "wa-main".to_owned(),
        socket_path,
        gateway_token: zeroize::Zeroizing::new(GATEWAY_TOKEN.to_owned()),
        app_secret: zeroize::Zeroizing::new(APP_SECRET.to_owned()),
        listen: GatewayConfig::loopback(0),
        max_connections: 8,
    }
}

fn signature(body: &[u8]) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(APP_SECRET.as_bytes()).unwrap();
    mac.update(body);
    format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
}

/// A stand-in for the daemon's private socket. It records exactly what the
/// gateway sent.
async fn recording_socket() -> (
    std::path::PathBuf,
    tokio::task::JoinHandle<(String, Vec<u8>)>,
) {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("webhook.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let handle = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut raw = Vec::new();
        // Read until the head is complete and the declared body has arrived.
        loop {
            let mut chunk = [0_u8; 4096];
            let read = stream.read(&mut chunk).await.unwrap();
            if read == 0 {
                break;
            }
            raw.extend_from_slice(&chunk[..read]);
            let Some(split) = raw.windows(4).position(|window| window == b"\r\n\r\n") else {
                continue;
            };
            let head = String::from_utf8_lossy(&raw[..split]).to_string();
            let declared = head
                .split("\r\n")
                .filter_map(|line| line.split_once(':'))
                .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                .and_then(|(_, value)| value.trim().parse::<usize>().ok())
                .unwrap_or(0);
            if raw.len() >= split + 4 + declared {
                let body = raw[split + 4..split + 4 + declared].to_vec();
                // Answer like the daemon's private socket does.
                let response = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}";
                stream.write_all(response).await.unwrap();
                stream.flush().await.unwrap();
                return (head, body);
            }
        }
        panic!("the gateway never completed a request");
    });
    // Keep the directory alive until the socket is used.
    std::mem::forget(directory);
    (path, handle)
}

#[tokio::test]
async fn the_gateway_forwards_the_untouched_body_method_and_query() {
    let body = br#"{"object":"whatsapp_business_account","entry":[]}"#.to_vec();
    let (socket, handle) = recording_socket().await;
    let config = config(socket);

    // This is the shape of a real Meta callback: the PUBLIC path the owner
    // configured, and Meta's own `content-length`.
    let head = format!(
        "POST /whatsapp?hub.mode=subscribe HTTP/1.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{}: {}\r\n\r\n",
        body.len(),
        SIGNATURE_HEADER,
        signature(&body)
    );
    let request = parse_request(head.as_bytes(), &body).unwrap();
    verify_inbound(&config, &request).unwrap();

    let response = forward(&config, &request).await.unwrap();
    assert_eq!(response.status, 200);

    let (forwarded_head, forwarded_body) = handle.await.unwrap();
    // The body bytes are byte-for-byte identical: Meta's raw-body signature
    // over them still verifies at the daemon.
    assert_eq!(forwarded_body, body);
    // The public path is rewritten into the daemon's private route, and the
    // query survives exactly.
    assert!(
        forwarded_head
            .starts_with("POST /v1/webhooks/whatsapp/wa-main?hub.mode=subscribe HTTP/1.1\r\n"),
        "{forwarded_head}"
    );
    // The public path never reaches the daemon.
    assert!(
        !forwarded_head.contains("POST /whatsapp"),
        "{forwarded_head}"
    );
    // The Meta signature survives the hop untouched.
    assert!(
        forwarded_head.contains(&format!("{SIGNATURE_HEADER}: {}", signature(&body))),
        "{forwarded_head}"
    );
    // The gateway injects its own local token, and only that.
    assert!(
        forwarded_head.contains(&format!("x-emo-gateway-token: {GATEWAY_TOKEN}")),
        "{forwarded_head}"
    );
    assert_eq!(
        forwarded_head
            .to_ascii_lowercase()
            .matches("x-emo-gateway-token")
            .count(),
        1
    );
    // The daemon's private socket path never carries a secret in the request.
    assert!(!forwarded_head.contains(APP_SECRET));
}

/// Regression: the forwarded head must carry exactly one `content-length`.
///
/// Meta's own POST carries `content-length`. The daemon's private socket
/// rejects a request that carries the same header twice, so a gateway that
/// copies Meta's header *and* adds its own would make every real callback
/// fail as a malformed request.
#[tokio::test]
async fn the_forwarded_head_carries_exactly_one_content_length() {
    let body = br#"{"object":"whatsapp_business_account","entry":[]}"#.to_vec();
    let (socket, handle) = recording_socket().await;
    let config = config(socket);

    // A real Meta POST shape: `content-length` is present on the request.
    let head = format!(
        "POST /whatsapp HTTP/1.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{}: {}\r\n\r\n",
        body.len(),
        SIGNATURE_HEADER,
        signature(&body)
    );
    let request = parse_request(head.as_bytes(), &body).unwrap();
    verify_inbound(&config, &request).unwrap();
    forward(&config, &request).await.unwrap();

    let (forwarded_head, _) = handle.await.unwrap();
    let lowered = forwarded_head.to_ascii_lowercase();
    assert_eq!(
        lowered.matches("content-length").count(),
        1,
        "the daemon rejects a duplicated header, so exactly one is required: {forwarded_head}"
    );
    // The single content-length must describe the forwarded body.
    assert!(
        lowered.contains(&format!("content-length: {}", body.len())),
        "{forwarded_head}"
    );
}

/// Regression: no hop-by-hop header may be copied from Meta's request.
#[tokio::test]
async fn the_forwarded_head_carries_no_hop_by_hop_header() {
    let body = br#"{"object":"whatsapp_business_account"}"#.to_vec();
    let (socket, handle) = recording_socket().await;
    let config = config(socket);

    let head = format!(
        "POST /whatsapp HTTP/1.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: keep-alive\r\nKeep-Alive: timeout=5\r\nProxy-Authorization: Basic synthetic\r\n{}: {}\r\n\r\n",
        body.len(),
        SIGNATURE_HEADER,
        signature(&body)
    );
    let request = parse_request(head.as_bytes(), &body).unwrap();
    verify_inbound(&config, &request).unwrap();
    forward(&config, &request).await.unwrap();

    let (forwarded_head, _) = handle.await.unwrap();
    let lowered = forwarded_head.to_ascii_lowercase();
    for forbidden in ["keep-alive", "proxy-authorization", "transfer-encoding"] {
        assert!(
            !lowered.contains(forbidden),
            "{forbidden} must not be forwarded: {forwarded_head}"
        );
    }
    // The gateway owns `connection` and writes exactly one of it.
    assert_eq!(
        lowered.matches("\nconnection:").count(),
        1,
        "{forwarded_head}"
    );
}

/// Regression: a request for a path the gateway does not serve never reaches
/// the daemon.
#[tokio::test]
async fn a_request_for_another_public_path_is_refused() {
    let body = br#"{"object":"whatsapp_business_account"}"#.to_vec();
    let (socket, _handle) = recording_socket().await;
    let config = config(socket);

    let head = format!(
        "POST /not-whatsapp HTTP/1.1\r\nContent-Length: {}\r\n{}: {}\r\n\r\n",
        body.len(),
        SIGNATURE_HEADER,
        signature(&body)
    );
    let request = parse_request(head.as_bytes(), &body).unwrap();
    let error = forward(&config, &request).await.unwrap_err();
    assert_eq!(error.status, 404);
}

#[tokio::test]
async fn a_forged_signature_never_reaches_the_daemon() {
    let body = br#"{"object":"whatsapp_business_account"}"#.to_vec();
    let (socket, _handle) = recording_socket().await;
    let config = config(socket);

    let head = format!(
        "POST /whatsapp HTTP/1.1\r\nContent-Length: {}\r\n{}: sha256=00\r\n\r\n",
        body.len(),
        SIGNATURE_HEADER
    );
    let request = parse_request(head.as_bytes(), &body).unwrap();
    let error = verify_inbound(&config, &request).unwrap_err();
    assert_eq!(error.status, 401);
}

#[tokio::test]
async fn a_get_challenge_is_forwarded_without_a_signature() {
    // Meta's GET challenge carries no body to sign. The daemon owns the
    // verify-token comparison.
    let (socket, handle) = recording_socket().await;
    let config = config(socket);
    let head = "GET /whatsapp?hub.mode=subscribe&hub.challenge=synthetic HTTP/1.1\r\n\r\n";
    let request = parse_request(head.as_bytes(), b"").unwrap();
    verify_inbound(&config, &request).unwrap();
    let response = forward(&config, &request).await.unwrap();
    assert_eq!(response.status, 200);
    let (forwarded_head, forwarded_body) = handle.await.unwrap();
    // The public path is rewritten into the daemon's route and the query
    // survives exactly, because Meta's challenge parameters live there.
    assert!(
        forwarded_head.starts_with(
            "GET /v1/webhooks/whatsapp/wa-main?hub.mode=subscribe&hub.challenge=synthetic HTTP/1.1\r\n"
        ),
        "{forwarded_head}"
    );
    assert!(forwarded_body.is_empty());
}

#[tokio::test]
async fn a_missing_daemon_socket_is_a_retryable_failure_not_a_success() {
    let config = config(std::path::PathBuf::from("/tmp/emo-gateway-absent.sock"));
    let body = br#"{"object":"whatsapp_business_account"}"#.to_vec();
    let head = format!(
        "POST /whatsapp HTTP/1.1\r\nContent-Length: {}\r\n{}: {}\r\n\r\n",
        body.len(),
        SIGNATURE_HEADER,
        signature(&body)
    );
    let request = parse_request(head.as_bytes(), &body).unwrap();
    let error = forward(&config, &request).await.unwrap_err();
    // A non-2xx status makes the caller retry. The gateway must never turn a
    // missing daemon into a success.
    assert_eq!(error.status, 503);
}

#[test]
fn the_gateway_binds_loopback_only() {
    let mut config = config(std::path::PathBuf::from("/tmp/webhook.sock"));
    config.validate().unwrap();
    config.listen = "0.0.0.0:8443".parse().unwrap();
    assert!(config.validate().is_err());
    config.listen = "192.168.1.10:8443".parse().unwrap();
    assert!(config.validate().is_err());
}

#[test]
fn the_access_log_carries_no_body_query_or_token() {
    let line = access_line("POST", 200, 128);
    for forbidden in [
        APP_SECRET,
        GATEWAY_TOKEN,
        "hub.mode",
        "hub.challenge",
        "hub.verify_token",
        "8613812345678",
    ] {
        assert!(!line.contains(forbidden), "{forbidden} leaked into {line}");
    }
}

#[test]
fn a_tampered_body_fails_the_signature_check() {
    let body = br#"{"object":"whatsapp_business_account"}"#;
    let header = signature(body);
    assert!(verify_signature(APP_SECRET.as_bytes(), body, &header));
    assert!(!verify_signature(
        APP_SECRET.as_bytes(),
        br#"{"object":"whatsapp_business_account" }"#,
        &header
    ));
    assert!(!verify_signature(b"other-secret", body, &header));
}

#[tokio::test]
async fn a_malformed_request_is_refused_before_any_forward() {
    let body = b"{}".to_vec();
    // A content length that disagrees with the delivered bytes.
    let head = b"POST /whatsapp HTTP/1.1\r\nContent-Length: 5\r\n\r\n";
    assert!(parse_request(head, &body).is_err());
    // A chunked body has ambiguous framing.
    let head = b"POST /whatsapp HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n";
    assert!(parse_request(head, b"").is_err());
}

#[test]
fn the_gateway_configuration_debug_never_prints_a_secret() {
    let config = config(std::path::PathBuf::from("/tmp/webhook.sock"));
    let debug = format!("{config:?}");
    assert!(!debug.contains(APP_SECRET));
    assert!(!debug.contains(GATEWAY_TOKEN));
    assert!(debug.contains("<redacted>"));
}

#[tokio::test]
async fn two_people_are_two_different_forwarded_bodies() {
    // Two distinct signed bodies forwarded through the same gateway produce
    // two distinct, untouched payloads at the daemon. The gateway never
    // collapses or merges them.
    let first = br#"{"object":"whatsapp_business_account","id":1}"#.to_vec();
    let second = br#"{"object":"whatsapp_business_account","id":2}"#.to_vec();
    for (body, expected) in [(first.clone(), &first), (second.clone(), &second)] {
        let (socket, handle) = recording_socket().await;
        let config = config(socket);
        let head = format!(
            "POST /whatsapp HTTP/1.1\r\nContent-Length: {}\r\n{}: {}\r\n\r\n",
            body.len(),
            SIGNATURE_HEADER,
            signature(&body)
        );
        let request = parse_request(head.as_bytes(), &body).unwrap();
        forward(&config, &request).await.unwrap();
        let (_, forwarded_body) = handle.await.unwrap();
        assert_eq!(&forwarded_body, expected);
    }
}

#[tokio::test]
async fn the_gateway_never_touches_a_message_body_on_disk() {
    // The gateway holds the body in a zeroizing buffer only for the duration
    // of one forward. It writes no file. The proof here is that the process
    // has no file-writing code path at all in its forwarding logic.
    let body = br#"{"object":"whatsapp_business_account","text":"synthetic"}"#.to_vec();
    let (socket, handle) = recording_socket().await;
    let config = config(socket);
    let head = format!(
        "POST /whatsapp HTTP/1.1\r\nContent-Length: {}\r\n{}: {}\r\n\r\n",
        body.len(),
        SIGNATURE_HEADER,
        signature(&body)
    );
    let request = parse_request(head.as_bytes(), &body).unwrap();
    forward(&config, &request).await.unwrap();
    handle.await.unwrap();
    // The only path the gateway knows about is the daemon's socket.
    let source = include_str!("../src/lib.rs");
    for forbidden in ["std::fs::write", "File::create", "OpenOptions"] {
        assert!(!source.contains(forbidden), "{forbidden}");
    }
    let _ = Arc::new(());
}
