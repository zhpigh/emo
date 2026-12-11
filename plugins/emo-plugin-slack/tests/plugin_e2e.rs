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
    assert!(manifest.required_env.is_empty());
    assert!(
        manifest
            .optional_env
            .contains(&"EMO_SLACK_USER_TOKEN".to_owned())
    );
    assert!(
        manifest
            .optional_env
            .contains(&"EMO_SLACK_APP_TOKEN".to_owned())
    );
    assert!(
        manifest
            .optional_env
            .contains(&"EMO_SLACK_BOT_TOKEN".to_owned())
    );
    for cap in [
        "receive_text",
        "send_text",
        "auth_oauth",
        "auth_discover",
        "list_conversations",
        "list_contacts",
        "fetch_messages",
    ] {
        assert!(manifest.capabilities.iter().any(|c| c == cap));
    }
    let actions: Vec<&str> = manifest.actions.iter().map(|a| a.name.as_str()).collect();
    assert_eq!(
        actions,
        vec![
            "reaction_add",
            "thread_reply",
            "channel_members",
            "locate_target"
        ]
    );
    assert!(manifest.actions[0].requires_approval);
    assert!(manifest.actions[1].requires_approval);
    assert!(!manifest.actions[2].requires_approval);
    assert!(!manifest.actions[3].requires_approval);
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

#[tokio::test]
async fn personal_xoxp_user_token_zero_relogin_pull_multi_send_and_extensions() {
    const USER_TOKEN: &str = "xoxp-personal-user-canary-5521";
    let api_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api_addr = api_listener.local_addr().unwrap();

    let sent_calls = Arc::new(Mutex::new(Vec::<(String, serde_json::Value)>::new()));
    let sent_srv = Arc::clone(&sent_calls);
    let saw_user_auth = Arc::new(AtomicUsize::new(0));
    let auth_srv = Arc::clone(&saw_user_auth);

    let server = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = api_listener.accept().await else {
                break;
            };
            let sent = Arc::clone(&sent_srv);
            let auth_cnt = Arc::clone(&auth_srv);
            tokio::spawn(async move {
                let Some((_method, path, auth, body)) = read_http_request(&mut stream).await else {
                    return;
                };
                if auth.contains(&format!("Bearer {USER_TOKEN}")) {
                    auth_cnt.fetch_add(1, Ordering::SeqCst);
                }
                if path.starts_with("/api/conversations.list") {
                    write_http_json(
                        &mut stream,
                        "200 OK",
                        &json!({
                            "ok": true,
                            "channels": [
                                { "id": "C100", "name": "general", "is_channel": true, "unread_count_display": 2 },
                                { "id": "D200", "user": "U_ALICE", "is_im": true, "unread_count_display": 1 }
                            ]
                        })
                        .to_string(),
                    )
                    .await;
                } else if path.starts_with("/api/users.list") {
                    write_http_json(
                        &mut stream,
                        "200 OK",
                        &json!({
                            "ok": true,
                            "members": [
                                { "id": "U_ALICE", "name": "alice", "real_name": "Alice Kim", "deleted": false, "is_bot": false },
                                { "id": "U_BOT", "name": "bot", "real_name": "Bot", "deleted": false, "is_bot": true }
                            ]
                        })
                        .to_string(),
                    )
                    .await;
                } else if path.starts_with("/api/conversations.history") {
                    write_http_json(
                        &mut stream,
                        "200 OK",
                        &json!({
                            "ok": true,
                            "messages": [
                                { "ts": "1700000000.000100", "user": "U_ALICE", "text": "hello slack history" }
                            ]
                        })
                        .to_string(),
                    )
                    .await;
                } else if path == "/api/conversations.open" {
                    write_http_json(
                        &mut stream,
                        "200 OK",
                        &json!({ "ok": true, "channel": { "id": "D_OPENED_1" } }).to_string(),
                    )
                    .await;
                } else if path == "/api/chat.postMessage" {
                    let parsed: serde_json::Value =
                        serde_json::from_slice(&body).unwrap_or_else(|_| json!({}));
                    let mut g = sent.lock().await;
                    g.push((path, parsed));
                    let idx = g.len();
                    write_http_json(
                        &mut stream,
                        "200 OK",
                        &json!({ "ok": true, "ts": format!("170000000{idx}.000100") }).to_string(),
                    )
                    .await;
                } else if path == "/api/reactions.add" {
                    write_http_json(&mut stream, "200 OK", &json!({ "ok": true }).to_string())
                        .await;
                } else if path.starts_with("/api/conversations.members") {
                    write_http_json(
                        &mut stream,
                        "200 OK",
                        &json!({ "ok": true, "members": ["U_ALICE", "U_BOB"] }).to_string(),
                    )
                    .await;
                } else {
                    write_http_json(
                        &mut stream,
                        "404 Not Found",
                        &json!({ "ok": false, "error": "not_found" }).to_string(),
                    )
                    .await;
                }
            });
        }
    });

    let mut child = Command::new(env!("CARGO_BIN_EXE_emo-plugin-slack"))
        .env_clear()
        .env("EMO_SLACK_USER_TOKEN", USER_TOKEN)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    // 1. Hello handshake verifies capabilities + 4 extension actions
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
            capabilities,
            actions,
            ..
        } => {
            assert!(capabilities.iter().any(|c| c == "list_contacts"));
            assert!(capabilities.iter().any(|c| c == "list_conversations"));
            assert!(capabilities.iter().any(|c| c == "fetch_messages"));
            assert_eq!(actions.len(), 4);
            assert!(
                actions
                    .iter()
                    .any(|a| a.name == "locate_target" && !a.requires_approval)
            );
        }
        other => panic!("expected Hello, got {other:?}"),
    }

    // 2. Zero-relogin Priority 1 desktop auto-detection
    send_frame(
        &mut stdin,
        &HostToPlugin::AuthStart {
            request_id: "sl-auto".into(),
            params: json!({ "desktop_available": true }),
        },
    )
    .await;
    match recv_frame(&mut stdout).await {
        PluginToHost::AuthComplete {
            secrets, detail, ..
        } => {
            assert_eq!(
                secrets.get("EMO_SLACK_MODE").map(String::as_str),
                Some("desktop")
            );
            assert!(detail.unwrap().contains("zero re-login"));
        }
        other => panic!("expected desktop AuthComplete, got {other:?}"),
    }

    // 3. Connect in pure personal xoxp- user token mode (no xapp- required!)
    send_frame(
        &mut stdin,
        &HostToPlugin::Connect {
            channel_id: "slack".into(),
            config: json!({
                "mode": "user_api",
                "api_base": format!("http://127.0.0.1:{}/api", api_addr.port())
            }),
        },
    )
    .await;
    match recv_frame(&mut stdout).await {
        PluginToHost::Status {
            connected: true, ..
        } => {}
        other => panic!("expected connected Status, got {other:?}"),
    }

    // 4. ListConversations, ListContacts, FetchMessages
    send_frame(
        &mut stdin,
        &HostToPlugin::ListConversations {
            request_id: "c1".into(),
            limit: Some(10),
        },
    )
    .await;
    match recv_frame(&mut stdout).await {
        PluginToHost::Conversations {
            conversations,
            error,
            ..
        } => {
            assert!(error.is_none());
            assert_eq!(conversations.len(), 2);
        }
        other => panic!("expected Conversations, got {other:?}"),
    }

    send_frame(
        &mut stdin,
        &HostToPlugin::ListContacts {
            request_id: "ct1".into(),
            query: Some("Kim".into()),
            limit: Some(10),
        },
    )
    .await;
    match recv_frame(&mut stdout).await {
        PluginToHost::Contacts {
            contacts, error, ..
        } => {
            assert!(error.is_none());
            assert_eq!(contacts.len(), 1);
            assert_eq!(contacts[0].contact_id, "user:U_ALICE");
        }
        other => panic!("expected Contacts, got {other:?}"),
    }

    send_frame(
        &mut stdin,
        &HostToPlugin::FetchMessages {
            request_id: "m1".into(),
            conversation_id: "channel:C100".into(),
            limit: Some(10),
        },
    )
    .await;
    match recv_frame(&mut stdout).await {
        PluginToHost::Messages {
            messages, error, ..
        } => {
            assert!(error.is_none());
            assert_eq!(messages.len(), 1);
            assert!(messages[0].envelope.validate().is_ok());
            assert_eq!(messages[0].text.as_deref(), Some("hello slack history"));
        }
        other => panic!("expected Messages, got {other:?}"),
    }

    // 5. Send multi-target (channel + user DM opened automatically via conversations.open)
    send_frame(
        &mut stdin,
        &HostToPlugin::Send {
            request_id: "s1".into(),
            conversation_id: "multi:channel:C100,user:U_ALICE".into(),
            text: "hello personal slack".into(),
            reply_to: None,
        },
    )
    .await;
    match recv_frame(&mut stdout).await {
        PluginToHost::SendResult { ok, message_id, .. } => {
            assert!(ok);
            assert!(message_id.unwrap().contains(','));
        }
        other => panic!("expected SendResult, got {other:?}"),
    }
    assert_eq!(sent_calls.lock().await.len(), 2);

    // 6. Unique extension actions: reaction.add, thread_reply, channel.members, locate_target
    for (rid, act, params) in [
        (
            "a1",
            "reaction.add",
            json!({ "channel": "channel:C100", "timestamp": "1700000000.000100", "name": "thumbsup" }),
        ),
        (
            "a2",
            "thread_reply",
            json!({ "conversation_id": "channel:C100", "thread_ts": "1700000000.000100", "text": "thread answer" }),
        ),
        (
            "a3",
            "channel.members",
            json!({ "channel": "channel:C100" }),
        ),
        (
            "a4",
            "locate_target",
            json!({
                "target_kind": "conversation",
                "display_name": "#engineering",
                "mock_window": { "x": 120.0, "y": 80.0, "width": 1280.0, "height": 840.0 },
                "mock_boxes": [
                    { "text": "Channels", "x": 0.059, "y": 0.36, "w": 0.06, "h": 0.020 },
                    { "text": "# engineering", "x": 0.065, "y": 0.46, "w": 0.09, "h": 0.020 }
                ]
            }),
        ),
    ] {
        send_frame(
            &mut stdin,
            &HostToPlugin::InvokeAction {
                request_id: rid.into(),
                action: act.into(),
                params,
            },
        )
        .await;
        match recv_frame(&mut stdout).await {
            PluginToHost::ActionResult { ok, data, .. } => {
                assert!(ok, "action {act} failed");
                let payload = data.expect("expected data payload");
                if act == "locate_target" {
                    assert_eq!(payload["located"], json!(true));
                    assert_eq!(payload["precision"], json!("exact_row"));
                    assert_eq!(payload["app"], json!("Slack"));
                }
            }
            other => panic!("expected ActionResult for {act}, got {other:?}"),
        }
    }

    assert!(saw_user_auth.load(Ordering::SeqCst) >= 8);

    send_frame(&mut stdin, &HostToPlugin::Shutdown { reason: None }).await;
    assert_eq!(
        recv_frame(&mut stdout).await,
        PluginToHost::Shutdown { ok: true }
    );
    drop(stdin);
    let output = child.wait_with_output().await.unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains(USER_TOKEN));
    assert!(!stderr.contains("hello slack history"));
    server.abort();
}
