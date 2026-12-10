use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use emo_proto::{HostToPlugin, PROTOCOL_VERSION, PluginManifest, PluginToHost};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::process::Command;
use tokio::sync::Mutex;

const TEST_TOKEN: &str = "123456789:TEST_SECRET_TOKEN_CANARY_XYZ";

async fn read_http_request(
    stream: &mut tokio::net::TcpStream,
) -> Option<(String, String, Vec<u8>)> {
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    let header_end;
    loop {
        let n = stream.read(&mut buf).await.ok()?;
        if n == 0 {
            return None;
        }
        raw.extend_from_slice(&buf[..n]);
        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            header_end = pos + 4;
            break;
        }
        if raw.len() > 1024 * 1024 {
            return None;
        }
    }
    let headers = String::from_utf8_lossy(&raw[..header_end]).to_string();
    let first_line = headers.lines().next()?.to_string();
    let mut parts = first_line.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();
    let content_length = headers
        .lines()
        .find_map(|line| {
            let (k, v) = line.split_once(':')?;
            if k.eq_ignore_ascii_case("content-length") {
                v.trim().parse::<usize>().ok()
            } else {
                None
            }
        })
        .unwrap_or(0);

    while raw.len() < header_end + content_length {
        let n = stream.read(&mut buf).await.ok()?;
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&buf[..n]);
    }
    let body = raw[header_end..raw.len().min(header_end + content_length)].to_vec();
    Some((method, path, body))
}

async fn write_http_json(stream: &mut tokio::net::TcpStream, status: &str, body: &str) {
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(resp.as_bytes()).await;
    let _ = stream.flush().await;
}

async fn send_frame(stdin: &mut tokio::process::ChildStdin, frame: &HostToPlugin) {
    let mut bytes = serde_json::to_vec(frame).unwrap();
    bytes.push(b'\n');
    stdin.write_all(&bytes).await.unwrap();
    stdin.flush().await.unwrap();
}

async fn recv_frame(reader: &mut BufReader<tokio::process::ChildStdout>) -> PluginToHost {
    let mut line = String::new();
    let n = tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
        .await
        .expect("timed out reading plugin stdout")
        .unwrap();
    assert!(n > 0, "unexpected EOF from plugin stdout");
    assert!(
        !line.contains(TEST_TOKEN),
        "bot token leaked to plugin stdout!"
    );
    serde_json::from_str(line.trim()).unwrap()
}

#[test]
fn manifest_validates_against_plugin_contract() {
    let raw = include_str!("../plugin.json");
    let manifest: PluginManifest = serde_json::from_str(raw).unwrap();
    manifest.validate().unwrap();
    assert_eq!(manifest.id, "telegram");
    assert_eq!(manifest.channel_id, "telegram");
    assert_eq!(manifest.display_name, "Telegram");
    assert_eq!(manifest.protocol_version, PROTOCOL_VERSION);
    assert!(
        manifest
            .required_env
            .contains(&"EMO_TELEGRAM_BOT_TOKEN".to_owned())
    );
}

#[tokio::test]
async fn full_protocol_lifecycle_over_stdio_with_loopback_mock() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let sent_payloads: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let poll_count = Arc::new(AtomicUsize::new(0));
    let sent_clone = Arc::clone(&sent_payloads);
    let poll_clone = Arc::clone(&poll_count);

    let server = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let sent_clone = Arc::clone(&sent_clone);
            let poll_clone = Arc::clone(&poll_clone);
            tokio::spawn(async move {
                let Some((_method, path, body)) = read_http_request(&mut stream).await else {
                    return;
                };
                if path == format!("/bot{TEST_TOKEN}/getUpdates") {
                    let count = poll_clone.fetch_add(1, Ordering::SeqCst);
                    if count == 0 {
                        let payload = json!({
                            "ok": true,
                            "result": [{
                                "update_id": 500,
                                "message": {
                                    "message_id": 88,
                                    "date": 1710000000,
                                    "chat": {"id": 4242, "type": "private"},
                                    "from": {"id": 7777, "is_bot": false},
                                    "text": "hello from telegram"
                                }
                            }]
                        });
                        write_http_json(&mut stream, "200 OK", &payload.to_string()).await;
                    } else {
                        // Hold subsequent long polls briefly before returning empty.
                        tokio::time::sleep(Duration::from_millis(80)).await;
                        write_http_json(&mut stream, "200 OK", r#"{"ok":true,"result":[]}"#).await;
                    }
                } else if path == format!("/bot{TEST_TOKEN}/sendMessage") {
                    let json_body: Value = serde_json::from_slice(&body).unwrap();
                    sent_clone.lock().await.push(json_body);
                    write_http_json(
                        &mut stream,
                        "200 OK",
                        r#"{"ok":true,"result":{"message_id":999}}"#,
                    )
                    .await;
                } else {
                    write_http_json(
                        &mut stream,
                        "404 Not Found",
                        r#"{"ok":false,"error_code":404}"#,
                    )
                    .await;
                }
            });
        }
    });

    let bin = env!("CARGO_BIN_EXE_emo-plugin-telegram");
    let mut child = Command::new(bin)
        .env("EMO_TELEGRAM_BOT_TOKEN", TEST_TOKEN)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();

    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut stderr = child.stderr.take().unwrap();

    // 1. Hello handshake
    send_frame(
        &mut stdin,
        &HostToPlugin::Hello {
            protocol_version: PROTOCOL_VERSION,
            host_version: "0.2.0".into(),
        },
    )
    .await;
    match recv_frame(&mut stdout).await {
        PluginToHost::Hello {
            protocol_version,
            plugin_id,
            channel_id,
            display_name,
            capabilities,
            ..
        } => {
            assert_eq!(protocol_version, PROTOCOL_VERSION);
            assert_eq!(plugin_id, "telegram");
            assert_eq!(channel_id, "telegram");
            assert_eq!(display_name, "Telegram");
            assert!(capabilities.contains(&"receive_text".to_owned()));
            assert!(capabilities.contains(&"send_text".to_owned()));
        }
        other => panic!("expected Hello, got {other:?}"),
    }

    // 2. Connect to loopback mock server
    send_frame(
        &mut stdin,
        &HostToPlugin::Connect {
            channel_id: "telegram".into(),
            config: json!({
                "api_base": format!("http://{addr}"),
                "long_poll_seconds": 1,
                "max_reconnect_attempts": 3,
                "initial_backoff_ms": 10
            }),
        },
    )
    .await;

    // Receive Status(connected) and Inbound message
    let mut saw_connected = false;
    let mut saw_inbound = false;
    for _ in 0..4 {
        match recv_frame(&mut stdout).await {
            PluginToHost::Status { connected, .. } if connected => {
                saw_connected = true;
            }
            PluginToHost::Inbound { envelope, text } => {
                envelope.validate().unwrap();
                assert_eq!(envelope.source, "telegram");
                assert_eq!(envelope.conversation_id, "chat:4242");
                assert_eq!(envelope.message_id, "chat:4242:88");
                assert!(envelope.sender_hash.starts_with("sha256:"));
                assert!(!envelope.sender_hash.contains("7777"));
                assert_eq!(text, "hello from telegram");
                saw_inbound = true;
            }
            _ => {}
        }
        if saw_connected && saw_inbound {
            break;
        }
    }
    assert!(saw_connected, "expected connected status frame");
    assert!(saw_inbound, "expected inbound message frame");

    // 3. Status query
    send_frame(
        &mut stdin,
        &HostToPlugin::Status {
            request_id: "st-1".into(),
        },
    )
    .await;
    let status_reply = loop {
        let frame = recv_frame(&mut stdout).await;
        if matches!(&frame, PluginToHost::Status { request_id: Some(id), .. } if id == "st-1") {
            break frame;
        }
    };
    assert!(matches!(
        status_reply,
        PluginToHost::Status {
            connected: true,
            ..
        }
    ));

    // 4. Send outbound message
    send_frame(
        &mut stdin,
        &HostToPlugin::Send {
            request_id: "send-1".into(),
            conversation_id: "chat:4242".into(),
            text: "reply from emo".into(),
            reply_to: Some("chat:4242:88".into()),
        },
    )
    .await;
    let send_reply = loop {
        let frame = recv_frame(&mut stdout).await;
        if matches!(&frame, PluginToHost::SendResult { request_id, .. } if request_id == "send-1") {
            break frame;
        }
    };
    match send_reply {
        PluginToHost::SendResult {
            ok,
            message_id,
            error,
            ..
        } => {
            assert!(ok, "send failed: {error:?}");
            assert_eq!(message_id.as_deref(), Some("chat:4242:999"));
        }
        other => panic!("expected SendResult, got {other:?}"),
    }

    let sent = sent_payloads.lock().await;
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["chat_id"], json!(4242));
    assert_eq!(sent[0]["text"], json!("reply from emo"));
    assert_eq!(sent[0]["reply_parameters"]["message_id"], json!(88));

    // 5. Shutdown cleanly
    send_frame(
        &mut stdin,
        &HostToPlugin::Shutdown {
            reason: Some("test_complete".into()),
        },
    )
    .await;
    let shutdown_reply = loop {
        let frame = recv_frame(&mut stdout).await;
        if matches!(frame, PluginToHost::Shutdown { .. }) {
            break frame;
        }
    };
    assert_eq!(shutdown_reply, PluginToHost::Shutdown { ok: true });

    let status = tokio::time::timeout(Duration::from_secs(3), child.wait())
        .await
        .unwrap()
        .unwrap();
    assert!(status.success());

    let mut stderr_bytes = Vec::new();
    stderr.read_to_end(&mut stderr_bytes).await.unwrap();
    let stderr_str = String::from_utf8_lossy(&stderr_bytes);
    assert!(!stderr_str.contains(TEST_TOKEN));
    assert!(!stderr_str.contains("hello from telegram"));
    assert!(!stderr_str.contains("reply from emo"));

    server.abort();
}

#[tokio::test]
async fn bounded_reconnect_budget_exhausts_without_leaking_token_or_server_body() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_clone = Arc::clone(&attempts);

    let server = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let attempts_clone = Arc::clone(&attempts_clone);
            tokio::spawn(async move {
                let _ = read_http_request(&mut stream).await;
                attempts_clone.fetch_add(1, Ordering::SeqCst);
                let body = format!(
                    r#"{{"ok":false,"error_code":500,"description":"LEAK_CANARY {TEST_TOKEN}"}}"#
                );
                write_http_json(&mut stream, "500 Internal Server Error", &body).await;
            });
        }
    });

    let bin = env!("CARGO_BIN_EXE_emo-plugin-telegram");
    let mut child = Command::new(bin)
        .env("EMO_TELEGRAM_BOT_TOKEN", TEST_TOKEN)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();

    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    send_frame(
        &mut stdin,
        &HostToPlugin::Hello {
            protocol_version: PROTOCOL_VERSION,
            host_version: "0.2.0".into(),
        },
    )
    .await;
    let _ = recv_frame(&mut stdout).await;

    send_frame(
        &mut stdin,
        &HostToPlugin::Connect {
            channel_id: "telegram".into(),
            config: json!({
                "api_base": format!("http://{addr}"),
                "long_poll_seconds": 1,
                "max_reconnect_attempts": 3,
                "initial_backoff_ms": 10,
                "max_backoff_ms": 20
            }),
        },
    )
    .await;

    let mut exhausted = false;
    for _ in 0..10 {
        match recv_frame(&mut stdout).await {
            PluginToHost::Status {
                connected, detail, ..
            } => {
                assert!(!connected);
                if let Some(d) = detail {
                    assert!(!d.contains(TEST_TOKEN));
                    assert!(!d.contains("LEAK_CANARY"));
                    if d == "reconnect_budget_exhausted" {
                        exhausted = true;
                        break;
                    }
                }
            }
            other => panic!("unexpected frame: {other:?}"),
        }
    }
    assert!(exhausted, "expected reconnect_budget_exhausted status");
    assert_eq!(attempts.load(Ordering::SeqCst), 3);

    // Wait briefly to prove no further attempts happen after budget exhaustion.
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(attempts.load(Ordering::SeqCst), 3);

    send_frame(&mut stdin, &HostToPlugin::Shutdown { reason: None }).await;
    assert_eq!(
        recv_frame(&mut stdout).await,
        PluginToHost::Shutdown { ok: true }
    );
    let _ = child.wait().await;
    server.abort();
}
