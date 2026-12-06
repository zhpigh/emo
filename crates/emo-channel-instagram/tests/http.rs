use std::time::Duration;

use emo_channel_instagram::{
    HttpTransport, InstagramConfig, InstagramTransport, MAX_RESPONSE_BYTES, TransportError,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

fn config() -> InstagramConfig {
    InstagramConfig::new("page-1", "fixture-token", vec!["igsid-1".into()], true).unwrap()
}

/// The request line of a captured HTTP request, without the query string.
fn request_line(headers: &str) -> &str {
    headers.lines().next().unwrap_or_default()
}

/// Look up one header value from a captured HTTP request.
fn header_value(headers: &str, name: &str) -> Option<String> {
    headers.lines().skip(1).find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.eq_ignore_ascii_case(name)
            .then(|| value.trim().to_owned())
    })
}

async fn read_request(stream: &mut TcpStream) -> (String, Vec<u8>) {
    let mut bytes = Vec::new();
    let header_end = loop {
        let mut buffer = [0_u8; 1024];
        let count = stream.read(&mut buffer).await.unwrap();
        assert_ne!(count, 0, "request ended before headers");
        bytes.extend_from_slice(&buffer[..count]);
        if let Some(position) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
            break position + 4;
        }
    };
    let headers = String::from_utf8_lossy(&bytes[..header_end]).into_owned();
    let content_length = headers
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().unwrap())
        })
        .unwrap_or(0);
    while bytes.len() < header_end + content_length {
        let mut buffer = [0_u8; 1024];
        let count = stream.read(&mut buffer).await.unwrap();
        assert_ne!(count, 0, "request ended before body");
        bytes.extend_from_slice(&buffer[..count]);
    }
    (
        headers,
        bytes[header_end..header_end + content_length].to_vec(),
    )
}

async fn write_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
    extra_headers: &str,
) {
    let headers = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n{extra_headers}\r\n",
        body.len()
    );
    stream.write_all(headers.as_bytes()).await.unwrap();
    stream.write_all(body).await.unwrap();
    stream.flush().await.unwrap();
}

#[tokio::test]
async fn loopback_mock_receives_official_endpoint_shape_and_auth() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
            .await
            .unwrap()
            .unwrap();
        let request = read_request(&mut stream).await;
        let response = include_str!("fixtures/send_success.json");
        write_response(
            &mut stream,
            "200 OK",
            "application/json",
            response.as_bytes(),
            "",
        )
        .await;
        request
    });
    let transport =
        HttpTransport::with_base_for_tests(config(), &format!("http://{address}")).unwrap();
    let message_id = transport
        .send_text("page-1", "igsid-1", "synthetic body", None)
        .await
        .unwrap();
    let (headers, body) = server.await.unwrap();

    assert_eq!(message_id, "mid.1");
    assert_eq!(
        request_line(&headers),
        "POST /v27.0/page-1/messages HTTP/1.1"
    );
    assert!(!headers.contains("access_token"));
    assert_eq!(
        header_value(&headers, "authorization").as_deref(),
        Some("Bearer fixture-token")
    );
    let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(request["recipient"]["id"], "igsid-1");
    assert_eq!(request["messaging_type"], "RESPONSE");
    assert_eq!(request["message"]["text"], "synthetic body");
}

#[tokio::test]
async fn reply_to_is_sent_only_as_a_validated_message_reference() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
            .await
            .unwrap()
            .unwrap();
        let request = read_request(&mut stream).await;
        write_response(
            &mut stream,
            "200 OK",
            "application/json",
            include_str!("fixtures/send_success.json").as_bytes(),
            "",
        )
        .await;
        request
    });
    let transport =
        HttpTransport::with_base_for_tests(config(), &format!("http://{address}")).unwrap();
    transport
        .send_text("page-1", "igsid-1", "synthetic body", Some("mid.parent"))
        .await
        .unwrap();
    let (headers, body) = server.await.unwrap();
    assert_eq!(
        request_line(&headers),
        "POST /v27.0/page-1/messages HTTP/1.1"
    );
    assert!(!headers.contains("access_token"));
    assert_eq!(
        header_value(&headers, "authorization").as_deref(),
        Some("Bearer fixture-token")
    );
    let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(request["message"]["reply_to"]["mid"], "mid.parent");
}

#[tokio::test]
async fn attachment_upload_and_send_use_memory_only_official_request_shapes() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut upload_stream, _) =
            tokio::time::timeout(Duration::from_secs(5), listener.accept())
                .await
                .unwrap()
                .unwrap();
        let upload = read_request(&mut upload_stream).await;
        write_response(
            &mut upload_stream,
            "200 OK",
            "application/json",
            br#"{"attachment_id":"attachment-1"}"#,
            "",
        )
        .await;
        let (mut send_stream, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
            .await
            .unwrap()
            .unwrap();
        let send = read_request(&mut send_stream).await;
        write_response(
            &mut send_stream,
            "200 OK",
            "application/json",
            include_str!("fixtures/send_success.json").as_bytes(),
            "",
        )
        .await;
        (upload, send)
    });
    let config = config().with_attachment_send_authorized(true);
    let transport =
        HttpTransport::with_base_for_tests(config, &format!("http://{address}")).unwrap();
    let message_id = transport
        .send_attachment(
            "page-1",
            "igsid-1",
            "fixture.pdf",
            b"synthetic attachment",
            "file",
            Some("mid.parent"),
        )
        .await
        .unwrap();
    assert_eq!(message_id, "mid.1");
    let ((upload_headers, upload_body), (send_headers, send_body)) = server.await.unwrap();
    assert_eq!(
        request_line(&upload_headers),
        "POST /v27.0/page-1/message_attachments HTTP/1.1"
    );
    assert!(!upload_headers.contains("access_token"));
    assert_eq!(
        header_value(&upload_headers, "authorization").as_deref(),
        Some("Bearer fixture-token")
    );
    assert!(
        upload_headers
            .to_ascii_lowercase()
            .contains("multipart/form-data")
    );
    let upload = String::from_utf8_lossy(&upload_body);
    assert!(upload.contains("name=\"platform\""));
    assert!(upload.contains("instagram"));
    assert!(upload.contains("name=\"message\""));
    assert!(upload.contains("\"type\":\"file\""));
    assert!(
        upload.contains("\"is_reusable\":false"),
        "the upload message carries is_reusable next to payload"
    );
    assert!(
        upload.contains("\"payload\":{}"),
        "is_reusable is not a payload field"
    );
    assert!(upload.contains("name=\"filedata\""));
    assert!(upload.contains("filename=\"fixture.pdf\""));
    assert!(upload.contains("synthetic attachment"));
    assert_eq!(
        request_line(&send_headers),
        "POST /v27.0/page-1/messages HTTP/1.1"
    );
    assert!(!send_headers.contains("access_token"));
    assert_eq!(
        header_value(&send_headers, "authorization").as_deref(),
        Some("Bearer fixture-token")
    );
    let send: serde_json::Value = serde_json::from_slice(&send_body).unwrap();
    assert_eq!(send["message"]["attachment"]["type"], "MEDIA_SHARE");
    assert_eq!(
        send["message"]["attachment"]["payload"]["attachment_id"],
        "attachment-1"
    );
    assert_eq!(send["message"]["reply_to"]["mid"], "mid.parent");
}

#[tokio::test]
async fn environment_proxy_is_bypassed() {
    const CHILD_MARKER: &str = "EMO_INSTAGRAM_PROXY_TEST_CHILD";
    if std::env::var_os(CHILD_MARKER).is_some() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
                .await
                .unwrap()
                .unwrap();
            let request = read_request(&mut stream).await;
            let response = include_str!("fixtures/send_success.json");
            write_response(
                &mut stream,
                "200 OK",
                "application/json",
                response.as_bytes(),
                "",
            )
            .await;
            request
        });
        let transport =
            HttpTransport::with_base_for_tests(config(), &format!("http://{address}")).unwrap();
        let message_id = transport
            .send_text("page-1", "igsid-1", "synthetic body", None)
            .await
            .unwrap();
        let (headers, _) = server.await.unwrap();
        assert_eq!(message_id, "mid.1");
        assert_eq!(
            request_line(&headers),
            "POST /v27.0/page-1/messages HTTP/1.1"
        );
        return;
    }

    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "environment_proxy_is_bypassed", "--nocapture"])
        .env(CHILD_MARKER, "1")
        .env("HTTP_PROXY", "http://127.0.0.1:9")
        .env("HTTPS_PROXY", "http://127.0.0.1:9")
        .env("ALL_PROXY", "http://127.0.0.1:9")
        .env("http_proxy", "http://127.0.0.1:9")
        .env("https_proxy", "http://127.0.0.1:9")
        .env("all_proxy", "http://127.0.0.1:9")
        .env("NO_PROXY", "none.invalid")
        .env("no_proxy", "none.invalid")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "proxy-bypass child failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test]
async fn provider_error_details_are_not_exposed() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
            .await
            .unwrap()
            .unwrap();
        let _ = read_request(&mut stream).await;
        let response = include_str!("fixtures/send_error.json");
        write_response(
            &mut stream,
            "401 Unauthorized",
            "application/json",
            response.as_bytes(),
            "",
        )
        .await;
    });
    let transport =
        HttpTransport::with_base_for_tests(config(), &format!("http://{address}")).unwrap();
    let error = transport
        .send_text("page-1", "igsid-1", "synthetic body", None)
        .await
        .unwrap_err();
    server.await.unwrap();

    assert_eq!(error, TransportError::Permission);
    assert!(!error.to_string().contains("provider detail"));
    assert!(!error.to_string().contains("fixture-token"));
}

#[tokio::test]
async fn graph_rate_limit_errors_are_classified_without_provider_details() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
            .await
            .unwrap()
            .unwrap();
        let _ = read_request(&mut stream).await;
        write_response(
            &mut stream,
            "400 Bad Request",
            "application/json",
            br#"{"error":{"message":"synthetic provider detail","code":613}}"#,
            "Retry-After: 7\r\n",
        )
        .await;
    });
    let transport =
        HttpTransport::with_base_for_tests(config(), &format!("http://{address}")).unwrap();
    let error = transport
        .send_text("page-1", "igsid-1", "synthetic body", None)
        .await
        .unwrap_err();
    server.await.unwrap();

    assert_eq!(
        error,
        TransportError::RateLimited {
            retry_after: Duration::from_secs(7)
        }
    );
    assert!(!error.to_string().contains("provider detail"));
}

#[tokio::test]
async fn oversized_responses_fail_closed() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
            .await
            .unwrap()
            .unwrap();
        let _ = read_request(&mut stream).await;
        let response = vec![b'x'; MAX_RESPONSE_BYTES + 1];
        write_response(&mut stream, "200 OK", "application/json", &response, "").await;
    });
    let transport =
        HttpTransport::with_base_for_tests(config(), &format!("http://{address}")).unwrap();
    let error = transport
        .send_text("page-1", "igsid-1", "synthetic body", None)
        .await
        .unwrap_err();
    server.await.unwrap();

    assert_eq!(error, TransportError::ResponseTooLarge);
}

#[tokio::test]
async fn redirects_are_not_followed() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
            .await
            .unwrap()
            .unwrap();
        let _ = read_request(&mut stream).await;
        write_response(
            &mut stream,
            "302 Found",
            "text/plain",
            b"",
            "Location: http://127.0.0.1:9/redirected\r\n",
        )
        .await;
    });
    let transport =
        HttpTransport::with_base_for_tests(config(), &format!("http://{address}")).unwrap();
    let error = transport
        .send_text("page-1", "igsid-1", "synthetic body", None)
        .await
        .unwrap_err();
    server.await.unwrap();

    assert_eq!(error, TransportError::Http { status: 302 });
}
