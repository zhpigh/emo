use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use emo_proto::{HostToPlugin, PROTOCOL_VERSION, PluginManifest, PluginToHost};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::process::Command;
use tokio::sync::Mutex;
use tokio_tungstenite::tungstenite::Message;

const TEST_APP_TOKEN: &str = "xapp-1-TEST_APP_SECRET_CANARY_ABC";
const TEST_BOT_TOKEN: &str = "xoxb-1-TEST_BOT_SECRET_CANARY_XYZ";

async fn read_http_request(
    stream: &mut tokio::net::TcpStream,
) -> Option<(String, String, String, Vec<u8>)> {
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
    Some((method, path, headers, body))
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
    assert!(!line.contains(TEST_APP_TOKEN), "app token leaked!");
    assert!(!line.contains(TEST_BOT_TOKEN), "bot token leaked!");
    serde_json::from_str(line.trim()).unwrap()
}

#[test]
fn manifest_validates_against_plugin_contract() {
    let raw = include_str!("../plugin.json");
    let manifest: PluginManifest = serde_json::from_str(raw).unwrap();
    manifest.validate().unwrap();
    assert_eq!(manifest.id, "slack");
    assert_eq!(manifest.channel_id, "slack");
    assert_eq!(manifest.display_name, "Slack");
    assert_eq!(manifest.protocol_version, PROTOCOL_VERSION);
    assert!(
        manifest
            .required_env
            .contains(&"EMO_SLACK_APP_TOKEN".to_owned())
    );
    assert!(
        manifest
            .required_env
            .contains(&"EMO_SLACK_BOT_TOKEN".to_owned())
    );
}

#[tokio::test]
async fn full_socket_mode_and_web_api_lifecycle_over_stdio() {
    let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_addr = ws_listener.local_addr().unwrap();
    let acks: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let acks_clone = Arc::clone(&acks);

    let ws_server = tokio::spawn(async move {
        if let Ok((stream, _)) = ws_listener.accept().await {
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            ws.send(Message::Text(json!({"type": "hello"}).to_string().into()))
                .await
                .unwrap();
            let event = json!({
                "type": "events_api",
                "envelope_id": "env-slack-42",
                "payload": {
                    "event_id": "Ev9001",
                    "event": {
                        "type": "message",
                        "channel": "C777",
                        "user": "U888",
                        "text": "hello from slack socket mode",
                        "ts": "1710000000.123456"
                    }
                }
            });
            ws.send(Message::Text(event.to_string().into()))
                .await
                .unwrap();

            // Wait for acknowledgement from plugin
            if let Some(Ok(Message::Text(ack_txt))) = ws.next().await {
                let parsed: Value = serde_json::from_str(&ack_txt).unwrap();
                if let Some(id) = parsed.get("envelope_id").and_then(Value::as_str) {
                    acks_clone.lock().await.push(id.to_owned());
                }
            }
            // Keep socket alive until test ends
            while ws.next().await.is_some() {}
        }
    });

    let http_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http_addr = http_listener.local_addr().unwrap();
    let sent_calls: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let sent_clone = Arc::clone(&sent_calls);

    let http_server = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = http_listener.accept().await else {
                break;
            };
            let sent_clone = Arc::clone(&sent_clone);
            tokio::spawn(async move {
                let Some((_method, path, headers, body)) = read_http_request(&mut stream).await
                else {
                    return;
                };
                if path == "/api/apps.connections.open" {
                    assert!(headers.contains(&format!("Bearer {TEST_APP_TOKEN}")));
                    let resp = json!({
                        "ok": true,
                        "url": format!("ws://{ws_addr}/ws")
                    });
                    write_http_json(&mut stream, "200 OK", &resp.to_string()).await;
                } else if path == "/api/chat.postMessage" {
                    assert!(headers.contains(&format!("Bearer {TEST_BOT_TOKEN}")));
                    let payload: Value = serde_json::from_slice(&body).unwrap();
                    sent_clone.lock().await.push(payload);
                    write_http_json(
                        &mut stream,
                        "200 OK",
                        r#"{"ok":true,"ts":"1710000005.000001"}"#,
                    )
                    .await;
                } else {
                    write_http_json(
                        &mut stream,
                        "404 Not Found",
                        r#"{"ok":false,"error":"not_found"}"#,
                    )
                    .await;
                }
            });
        }
    });

    let bin = env!("CARGO_BIN_EXE_emo-plugin-slack");
    let mut child = Command::new(bin)
        .env("EMO_SLACK_APP_TOKEN", TEST_APP_TOKEN)
        .env("EMO_SLACK_BOT_TOKEN", TEST_BOT_TOKEN)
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
            assert_eq!(plugin_id, "slack");
            assert_eq!(channel_id, "slack");
            assert_eq!(display_name, "Slack");
            assert!(capabilities.contains(&"receive_text".to_owned()));
            assert!(capabilities.contains(&"send_text".to_owned()));
        }
        other => panic!("expected Hello, got {other:?}"),
    }

    // 2. Connect
    send_frame(
        &mut stdin,
        &HostToPlugin::Connect {
            channel_id: "slack".into(),
            config: json!({
                "api_base": format!("http://{http_addr}/api"),
                "max_reconnect_attempts": 3,
                "initial_backoff_ms": 10
            }),
        },
    )
    .await;

    let mut saw_connected = false;
    let mut saw_inbound = false;
    for _ in 0..4 {
        match recv_frame(&mut stdout).await {
            PluginToHost::Status { connected, .. } if connected => saw_connected = true,
            PluginToHost::Inbound { envelope, text } => {
                envelope.validate().unwrap();
                assert_eq!(envelope.source, "slack");
                assert_eq!(envelope.conversation_id, "channel:C777");
                assert_eq!(envelope.message_id, "Ev9001");
                assert!(envelope.sender_hash.starts_with("sha256:"));
                assert!(!envelope.sender_hash.contains("U888"));
                assert_eq!(text, "hello from slack socket mode");
                saw_inbound = true;
            }
            _ => {}
        }
        if saw_connected && saw_inbound {
            break;
        }
    }
    assert!(saw_connected);
    assert!(saw_inbound);

    tokio::time::timeout(Duration::from_secs(2), async {
        while acks.lock().await.is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("expected Socket Mode envelope ack");
    assert_eq!(acks.lock().await.as_slice(), &["env-slack-42"]);

    // 3. Status query
    send_frame(
        &mut stdin,
        &HostToPlugin::Status {
            request_id: "st-1".into(),
        },
    )
    .await;
    let st = loop {
        let f = recv_frame(&mut stdout).await;
        if matches!(&f, PluginToHost::Status { request_id: Some(id), .. } if id == "st-1") {
            break f;
        }
    };
    assert!(matches!(
        st,
        PluginToHost::Status {
            connected: true,
            ..
        }
    ));

    // 4. Send reply referencing event_id Ev9001 -> resolves to thread_ts 1710000000.123456
    send_frame(
        &mut stdin,
        &HostToPlugin::Send {
            request_id: "send-1".into(),
            conversation_id: "channel:C777".into(),
            text: "slack threaded reply".into(),
            reply_to: Some("Ev9001".into()),
        },
    )
    .await;
    let send_res = loop {
        let f = recv_frame(&mut stdout).await;
        if matches!(&f, PluginToHost::SendResult { request_id, .. } if request_id == "send-1") {
            break f;
        }
    };
    match send_res {
        PluginToHost::SendResult {
            ok,
            message_id,
            error,
            ..
        } => {
            assert!(ok, "send failed: {error:?}");
            assert_eq!(message_id.as_deref(), Some("1710000005.000001"));
        }
        other => panic!("expected SendResult, got {other:?}"),
    }

    let calls = sent_calls.lock().await;
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["channel"], json!("C777"));
    assert_eq!(calls[0]["text"], json!("slack threaded reply"));
    assert_eq!(calls[0]["thread_ts"], json!("1710000000.123456"));

    // 5. Shutdown cleanly
    send_frame(&mut stdin, &HostToPlugin::Shutdown { reason: None }).await;
    let shutdown = loop {
        let f = recv_frame(&mut stdout).await;
        if matches!(f, PluginToHost::Shutdown { .. }) {
            break f;
        }
    };
    assert_eq!(shutdown, PluginToHost::Shutdown { ok: true });
    assert!(
        tokio::time::timeout(Duration::from_secs(3), child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );

    let mut stderr_bytes = Vec::new();
    stderr.read_to_end(&mut stderr_bytes).await.unwrap();
    let stderr_str = String::from_utf8_lossy(&stderr_bytes);
    assert!(!stderr_str.contains(TEST_APP_TOKEN));
    assert!(!stderr_str.contains(TEST_BOT_TOKEN));
    assert!(!stderr_str.contains("hello from slack socket mode"));

    ws_server.abort();
    http_server.abort();
}

#[tokio::test]
async fn bounded_reconnect_budget_exhausts_cleanly() {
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
                let body = format!(r#"{{"ok":false,"error":"LEAK_CANARY {TEST_APP_TOKEN}"}}"#);
                write_http_json(&mut stream, "200 OK", &body).await;
            });
        }
    });

    let bin = env!("CARGO_BIN_EXE_emo-plugin-slack");
    let mut child = Command::new(bin)
        .env("EMO_SLACK_APP_TOKEN", TEST_APP_TOKEN)
        .env("EMO_SLACK_BOT_TOKEN", TEST_BOT_TOKEN)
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
            channel_id: "slack".into(),
            config: json!({
                "api_base": format!("http://{addr}/api"),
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
                    assert!(!d.contains("LEAK_CANARY"));
                    assert!(!d.contains(TEST_APP_TOKEN));
                    if d == "reconnect_budget_exhausted" {
                        exhausted = true;
                        break;
                    }
                }
            }
            other => panic!("unexpected frame: {other:?}"),
        }
    }
    assert!(exhausted);
    assert_eq!(attempts.load(Ordering::SeqCst), 3);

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
