use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use emo_proto::{
    AuthChallengeKind, HostToPlugin, PROTOCOL_VERSION, PluginContactKind, PluginConversationKind,
    PluginManifest, PluginToHost,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::process::Command;
use tokio::sync::Mutex;

const API_HASH_CANARY: &str = "deadbeef0123456789abcdef01234567";

struct MockMtprotoState {
    sent: Mutex<Vec<Value>>,
    actions: Mutex<Vec<Value>>,
    updates_served: AtomicUsize,
    fail_updates: bool,
    auth_polls: AtomicUsize,
}

async fn spawn_mock_mtproto(state: Arc<MockMtprotoState>) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let handle = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let state = Arc::clone(&state);
            tokio::spawn(async move {
                let mut raw = Vec::new();
                let mut buf = [0u8; 4096];
                let mut expected_total = None;
                loop {
                    let Ok(n) = stream.read(&mut buf).await else {
                        return;
                    };
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&buf[..n]);
                    if expected_total.is_none()
                        && let Some(sep) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        let hdr = std::str::from_utf8(&raw[..sep]).unwrap_or("");
                        let cl = hdr
                            .lines()
                            .find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                k.eq_ignore_ascii_case("content-length")
                                    .then(|| v.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                            .unwrap_or(0);
                        expected_total = Some(sep + 4 + cl);
                    }
                    if let Some(total) = expected_total
                        && raw.len() >= total
                    {
                        break;
                    }
                }
                let Some(sep) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
                    return;
                };
                let hdr = std::str::from_utf8(&raw[..sep]).unwrap_or("");
                let path = hdr
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                let body: Value =
                    serde_json::from_slice(&raw[sep + 4..]).unwrap_or_else(|_| json!({}));

                let (status, resp) = match path {
                    "/mtproto/auth/start" => {
                        let method = body.get("method").and_then(Value::as_str).unwrap_or("qr");
                        if method == "qr" {
                            (200, json!({ "kind": "qr", "qr_token": "tg-qr-xyz-123" }))
                        } else {
                            (200, json!({ "kind": "phone" }))
                        }
                    }
                    "/mtproto/auth/poll" => {
                        let method = body.get("method").and_then(Value::as_str).unwrap_or("qr");
                        let n = state.auth_polls.fetch_add(1, Ordering::SeqCst);
                        if method == "phone" {
                            if body.get("password").and_then(Value::as_str) == Some("cloud-2fa") {
                                (200, json!({ "status": "complete" }))
                            } else if body.get("code").and_then(Value::as_str) == Some("54321") {
                                (200, json!({ "status": "needs_2fa" }))
                            } else {
                                (200, json!({ "status": "pending" }))
                            }
                        } else if n >= 1 {
                            (200, json!({ "status": "complete" }))
                        } else {
                            (200, json!({ "status": "pending" }))
                        }
                    }
                    "/mtproto/updates" => {
                        if state.fail_updates {
                            (503, json!({ "error": format!("fail {API_HASH_CANARY}") }))
                        } else {
                            let served = state.updates_served.fetch_add(1, Ordering::SeqCst);
                            if served == 0 {
                                (
                                    200,
                                    json!({
                                        "next_cursor": 1,
                                        "updates": [{
                                            "conversation_id": "user:1001",
                                            "message_id": "user:1001:55",
                                            "sender_id": "1001",
                                            "timestamp_ms": 1_700_000_000_000i64,
                                            "text": "hello personal mtproto",
                                            "mentions": ["@me"]
                                        }]
                                    }),
                                )
                            } else {
                                (200, json!({ "next_cursor": 1, "updates": [] }))
                            }
                        }
                    }
                    "/mtproto/list_conversations" => (
                        200,
                        json!({
                            "conversations": [
                                {
                                    "conversation_id": "user:1001",
                                    "title": "Alice",
                                    "kind": "direct",
                                    "unread_count": 2,
                                    "last_activity_ms": 1_700_000_000_000i64
                                },
                                {
                                    "conversation_id": "group:-5001",
                                    "title": "Core Eng",
                                    "kind": "group",
                                    "unread_count": 5,
                                    "last_activity_ms": 1_700_000_001_000i64
                                }
                            ]
                        }),
                    ),
                    "/mtproto/list_contacts" => {
                        let q = body
                            .get("query")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_ascii_lowercase();
                        let all = vec![
                            json!({
                                "contact_id": "user:1001",
                                "display_name": "Alice Chen",
                                "kind": "friend",
                                "handle": "@alice"
                            }),
                            json!({
                                "contact_id": "group:-5001",
                                "display_name": "Core Eng",
                                "kind": "group",
                                "handle": null
                            }),
                        ];
                        let filtered: Vec<Value> = all
                            .into_iter()
                            .filter(|c| {
                                q.is_empty()
                                    || c["display_name"]
                                        .as_str()
                                        .unwrap_or("")
                                        .to_ascii_lowercase()
                                        .contains(&q)
                            })
                            .collect();
                        (200, json!({ "contacts": filtered }))
                    }
                    "/mtproto/fetch_messages" => (
                        200,
                        json!({
                            "messages": [
                                {
                                    "message_id": "user:1001:54",
                                    "sender_id": "1001",
                                    "timestamp_ms": 1_699_999_999_000i64,
                                    "text": "earlier message in memory"
                                },
                                {
                                    "message_id": "user:1001:55",
                                    "sender_id": "1001",
                                    "timestamp_ms": 1_700_000_000_000i64,
                                    "text": "hello personal mtproto"
                                }
                            ]
                        }),
                    ),
                    "/mtproto/send" => {
                        let mut guard = state.sent.lock().await;
                        guard.push(body.clone());
                        let idx = guard.len();
                        let target = body["target"].as_str().unwrap_or("user:0");
                        (
                            200,
                            json!({
                                "message_id": format!("{target}:{idx}"),
                                "timestamp_ms": 1_700_000_010_000i64
                            }),
                        )
                    }
                    "/mtproto/action" => {
                        state.actions.lock().await.push(body.clone());
                        let action = body["action"].as_str().unwrap_or("");
                        match action {
                            "message_react" => {
                                (200, json!({ "ok": true, "data": { "reacted": true } }))
                            }
                            "chat_pin" => (200, json!({ "ok": true, "data": { "pinned": true } })),
                            "channel_search" => (
                                200,
                                json!({
                                    "ok": true,
                                    "data": { "results": [{ "title": "Rust News", "kind": "channel" }] }
                                }),
                            ),
                            _ => (200, json!({ "ok": false, "error": "unknown action" })),
                        }
                    }
                    _ => (404, json!({ "error": "not found" })),
                };

                let payload = serde_json::to_vec(&resp).unwrap();
                let header = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                let _ = stream.write_all(header.as_bytes()).await;
                let _ = stream.write_all(&payload).await;
                let _ = stream.flush().await;
            });
        }
    });
    (addr, handle)
}

async fn write_frame(stdin: &mut tokio::process::ChildStdin, frame: &HostToPlugin) {
    let mut bytes = serde_json::to_vec(frame).unwrap();
    bytes.push(b'\n');
    stdin.write_all(&bytes).await.unwrap();
    stdin.flush().await.unwrap();
}

async fn read_frame(reader: &mut BufReader<tokio::process::ChildStdout>) -> PluginToHost {
    let mut line = String::new();
    let n = tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
        .await
        .expect("timed out waiting for plugin frame")
        .unwrap();
    assert!(n > 0, "plugin stdout closed unexpectedly");
    serde_json::from_str(&line).unwrap()
}

#[test]
fn plugin_json_passes_manifest_validation() {
    let manifest: PluginManifest = serde_json::from_str(include_str!("../plugin.json")).unwrap();
    manifest.validate().unwrap();
}

#[tokio::test]
async fn e2e_personal_mtproto_all_capabilities_auth_and_actions() {
    let state = Arc::new(MockMtprotoState {
        sent: Mutex::new(Vec::new()),
        actions: Mutex::new(Vec::new()),
        updates_served: AtomicUsize::new(0),
        fail_updates: false,
        auth_polls: AtomicUsize::new(0),
    });
    let (addr, server) = spawn_mock_mtproto(Arc::clone(&state)).await;

    let mut child = Command::new(env!("CARGO_BIN_EXE_emo-plugin-telegram"))
        .env("EMO_TELEGRAM_API_ID", "998877")
        .env("EMO_TELEGRAM_API_HASH", API_HASH_CANARY)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    // 1. Hello handshake verifies capabilities + Platform-Unique PluginActionSpecs
    write_frame(
        &mut stdin,
        &HostToPlugin::Hello {
            protocol_version: PROTOCOL_VERSION,
            host_version: "0.2.0".into(),
        },
    )
    .await;
    match read_frame(&mut stdout).await {
        PluginToHost::Hello {
            plugin_id,
            capabilities,
            actions,
            ..
        } => {
            assert_eq!(plugin_id, "telegram");
            assert!(capabilities.iter().any(|c| c == "list_contacts"));
            assert!(capabilities.iter().any(|c| c == "list_conversations"));
            assert!(capabilities.iter().any(|c| c == "fetch_messages"));
            assert!(capabilities.iter().any(|c| c == "auth_qr"));
            assert_eq!(actions.len(), 3);
        }
        other => panic!("expected Hello, got {other:?}"),
    }

    // 2. AuthStart/AuthPoll QR flow
    write_frame(
        &mut stdin,
        &HostToPlugin::AuthStart {
            request_id: "auth-qr-1".into(),
            params: json!({
                "mode": "mtproto",
                "api_id": "998877",
                "api_hash": API_HASH_CANARY,
                "auth_method": "qr",
                "loopback_addr": addr
            }),
        },
    )
    .await;
    let sid = match read_frame(&mut stdout).await {
        PluginToHost::AuthChallenge {
            kind,
            session_id,
            qr_url,
            ..
        } => {
            assert_eq!(kind, AuthChallengeKind::Qr);
            assert!(qr_url.unwrap().starts_with("tg://login?token="));
            session_id
        }
        other => panic!("expected QR AuthChallenge, got {other:?}"),
    };
    write_frame(
        &mut stdin,
        &HostToPlugin::AuthPoll {
            request_id: "auth-qr-2".into(),
            session_id: sid.clone(),
            params: json!({}),
        },
    )
    .await;
    assert!(matches!(
        read_frame(&mut stdout).await,
        PluginToHost::AuthChallenge {
            kind: AuthChallengeKind::Qr,
            ..
        }
    ));
    write_frame(
        &mut stdin,
        &HostToPlugin::AuthPoll {
            request_id: "auth-qr-3".into(),
            session_id: sid,
            params: json!({}),
        },
    )
    .await;
    match read_frame(&mut stdout).await {
        PluginToHost::AuthComplete { secrets, .. } => {
            assert_eq!(
                secrets.get("EMO_TELEGRAM_MODE").map(String::as_str),
                Some("mtproto")
            );
            assert!(secrets.contains_key("EMO_TELEGRAM_SESSION"));
        }
        other => panic!("expected AuthComplete, got {other:?}"),
    }

    // 3. AuthStart/AuthPoll Phone + Code + 2FA flow
    write_frame(
        &mut stdin,
        &HostToPlugin::AuthStart {
            request_id: "auth-ph-1".into(),
            params: json!({
                "mode": "mtproto",
                "api_id": "998877",
                "api_hash": API_HASH_CANARY,
                "auth_method": "phone",
                "phone": "+14155550100",
                "loopback_addr": addr
            }),
        },
    )
    .await;
    let ph_sid = match read_frame(&mut stdout).await {
        PluginToHost::AuthChallenge {
            kind, session_id, ..
        } => {
            assert_eq!(kind, AuthChallengeKind::Fields);
            session_id
        }
        other => panic!("expected Fields challenge for phone code, got {other:?}"),
    };
    write_frame(
        &mut stdin,
        &HostToPlugin::AuthPoll {
            request_id: "auth-ph-2".into(),
            session_id: ph_sid.clone(),
            params: json!({ "code": "54321" }),
        },
    )
    .await;
    match read_frame(&mut stdout).await {
        PluginToHost::AuthChallenge { status, .. } => {
            assert_eq!(status.as_deref(), Some("awaiting_2fa"));
        }
        other => panic!("expected 2FA challenge, got {other:?}"),
    }
    write_frame(
        &mut stdin,
        &HostToPlugin::AuthPoll {
            request_id: "auth-ph-3".into(),
            session_id: ph_sid,
            params: json!({ "password": "cloud-2fa" }),
        },
    )
    .await;
    assert!(matches!(
        read_frame(&mut stdout).await,
        PluginToHost::AuthComplete { .. }
    ));

    // 4. Connect & receive real-time Inbound update
    write_frame(
        &mut stdin,
        &HostToPlugin::Connect {
            channel_id: "telegram".into(),
            config: json!({ "loopback_addr": addr }),
        },
    )
    .await;
    let mut saw_connected = false;
    let mut saw_inbound = false;
    for _ in 0..4 {
        match read_frame(&mut stdout).await {
            PluginToHost::Status {
                connected: true, ..
            } => saw_connected = true,
            PluginToHost::Inbound { envelope, text } => {
                assert_eq!(envelope.source, "telegram");
                assert_eq!(envelope.conversation_id, "user:1001");
                assert!(envelope.sender_hash.starts_with("sha256:"));
                assert_eq!(text, "hello personal mtproto");
                saw_inbound = true;
            }
            _ => {}
        }
        if saw_connected && saw_inbound {
            break;
        }
    }
    assert!(saw_connected && saw_inbound);

    // 5. ListConversations
    write_frame(
        &mut stdin,
        &HostToPlugin::ListConversations {
            request_id: "conv-1".into(),
            limit: Some(10),
        },
    )
    .await;
    match read_frame(&mut stdout).await {
        PluginToHost::Conversations {
            conversations,
            error,
            ..
        } => {
            assert!(error.is_none());
            assert_eq!(conversations.len(), 2);
            assert_eq!(conversations[0].kind, PluginConversationKind::Direct);
            assert_eq!(conversations[0].unread_count, 2);
            assert_eq!(conversations[1].kind, PluginConversationKind::Group);
        }
        other => panic!("expected Conversations, got {other:?}"),
    }

    // 6. ListContacts (all + filtered)
    write_frame(
        &mut stdin,
        &HostToPlugin::ListContacts {
            request_id: "ct-1".into(),
            query: Some("Alice".into()),
            limit: Some(10),
        },
    )
    .await;
    match read_frame(&mut stdout).await {
        PluginToHost::Contacts {
            contacts, error, ..
        } => {
            assert!(error.is_none());
            assert_eq!(contacts.len(), 1);
            assert_eq!(contacts[0].kind, PluginContactKind::Friend);
            assert_eq!(contacts[0].handle.as_deref(), Some("@alice"));
        }
        other => panic!("expected Contacts, got {other:?}"),
    }

    // 7. FetchMessages (in-memory, validated Envelope)
    write_frame(
        &mut stdin,
        &HostToPlugin::FetchMessages {
            request_id: "hist-1".into(),
            conversation_id: "user:1001".into(),
            limit: Some(10),
        },
    )
    .await;
    match read_frame(&mut stdout).await {
        PluginToHost::Messages {
            messages, error, ..
        } => {
            assert!(error.is_none());
            assert_eq!(messages.len(), 2);
            assert_eq!(messages[0].envelope.source, "telegram");
            assert!(messages[0].envelope.validate().is_ok());
        }
        other => panic!("expected Messages, got {other:?}"),
    }

    // 8. Send single user, group, and multi-target
    for (req_id, target) in [
        ("s-single", "user:1001"),
        ("s-group", "group:-5001"),
        ("s-multi", "multi:user:1001,group:-5001"),
    ] {
        write_frame(
            &mut stdin,
            &HostToPlugin::Send {
                request_id: req_id.into(),
                conversation_id: target.into(),
                text: "outbound personal message".into(),
                reply_to: None,
            },
        )
        .await;
        match read_frame(&mut stdout).await {
            PluginToHost::SendResult { ok, message_id, .. } => {
                assert!(ok);
                assert!(message_id.is_some());
            }
            other => panic!("expected SendResult, got {other:?}"),
        }
    }
    assert_eq!(state.sent.lock().await.len(), 4);

    // 9. Unique extension actions (both snake_case and dotted alias)
    for (req_id, action, params) in [
        (
            "act-1",
            "message.react",
            json!({ "conversation_id": "user:1001", "message_id": 55, "emoji": "👍" }),
        ),
        (
            "act-2",
            "chat_pin",
            json!({ "conversation_id": "group:-5001", "message_id": 12 }),
        ),
        ("act-3", "channel_search", json!({ "query": "Rust" })),
    ] {
        write_frame(
            &mut stdin,
            &HostToPlugin::InvokeAction {
                request_id: req_id.into(),
                action: action.into(),
                params,
            },
        )
        .await;
        match read_frame(&mut stdout).await {
            PluginToHost::ActionResult { ok, data, .. } => {
                assert!(ok, "action {action} failed");
                assert!(data.is_some());
            }
            other => panic!("expected ActionResult, got {other:?}"),
        }
    }
    assert_eq!(state.actions.lock().await.len(), 3);

    // 10. Shutdown cleanly
    write_frame(&mut stdin, &HostToPlugin::Shutdown { reason: None }).await;
    assert!(matches!(
        read_frame(&mut stdout).await,
        PluginToHost::Shutdown { ok: true }
    ));

    drop(stdin);
    let output = child.wait_with_output().await.unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains(API_HASH_CANARY));
    assert!(!stderr.contains("hello personal mtproto"));
    server.abort();
}

#[tokio::test]
async fn e2e_zero_relogin_desktop_auto_detection_and_reconnect_budget() {
    // Part A: Zero-relogin Priority 1 desktop auto-detection completes AuthStart with ZERO credentials!
    let mut child = Command::new(env!("CARGO_BIN_EXE_emo-plugin-telegram"))
        .env_remove("EMO_TELEGRAM_API_ID")
        .env_remove("EMO_TELEGRAM_API_HASH")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    write_frame(
        &mut stdin,
        &HostToPlugin::AuthStart {
            request_id: "auto-1".into(),
            params: json!({ "desktop_available": true }),
        },
    )
    .await;
    match read_frame(&mut stdout).await {
        PluginToHost::AuthComplete {
            secrets, detail, ..
        } => {
            assert_eq!(
                secrets.get("EMO_TELEGRAM_MODE").map(String::as_str),
                Some("desktop")
            );
            assert!(detail.unwrap().contains("zero re-login"));
        }
        other => panic!("expected zero-relogin AuthComplete, got {other:?}"),
    }

    write_frame(
        &mut stdin,
        &HostToPlugin::Connect {
            channel_id: "telegram".into(),
            config: json!({ "desktop_available": true }),
        },
    )
    .await;
    match read_frame(&mut stdout).await {
        PluginToHost::Status {
            connected: true,
            detail,
            ..
        } => {
            assert!(detail.unwrap().contains("desktop"));
        }
        other => panic!("expected desktop connected status, got {other:?}"),
    }

    write_frame(&mut stdin, &HostToPlugin::Shutdown { reason: None }).await;
    let _ = read_frame(&mut stdout).await;
    drop(stdin);
    let _ = child.wait().await;

    // Part B: Bounded reconnect exhaustion never leaks API hash canary.
    let fail_state = Arc::new(MockMtprotoState {
        sent: Mutex::new(Vec::new()),
        actions: Mutex::new(Vec::new()),
        updates_served: AtomicUsize::new(0),
        fail_updates: true,
        auth_polls: AtomicUsize::new(0),
    });
    let (addr, server) = spawn_mock_mtproto(fail_state).await;
    let mut child = Command::new(env!("CARGO_BIN_EXE_emo-plugin-telegram"))
        .env("EMO_TELEGRAM_API_ID", "998877")
        .env("EMO_TELEGRAM_API_HASH", API_HASH_CANARY)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    write_frame(
        &mut stdin,
        &HostToPlugin::Connect {
            channel_id: "telegram".into(),
            config: json!({
                "loopback_addr": addr,
                "max_reconnect_attempts": 2,
                "initial_backoff_ms": 5,
                "max_backoff_ms": 10
            }),
        },
    )
    .await;
    let mut saw_exhausted = false;
    for _ in 0..5 {
        if let PluginToHost::Status {
            connected: false,
            detail: Some(detail),
            ..
        } = read_frame(&mut stdout).await
        {
            assert!(!detail.contains(API_HASH_CANARY));
            if detail == "reconnect_budget_exhausted" {
                saw_exhausted = true;
                break;
            }
        }
    }
    assert!(saw_exhausted);
    write_frame(&mut stdin, &HostToPlugin::Shutdown { reason: None }).await;
    let _ = read_frame(&mut stdout).await;
    drop(stdin);
    let _ = child.wait().await;
    server.abort();
}
