use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use emo_proto::{HostToPlugin, PROTOCOL_VERSION, PluginManifest, PluginToHost};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;
use tokio_tungstenite::accept_async;
use tokio_tungstenite::tungstenite::Message as WsMessage;

struct PluginProc {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
}

impl PluginProc {
    fn spawn(envs: &[(&str, &str)], home: &Path, tmp: &Path) -> Self {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_emo-plugin-dingtalk"));
        cmd.env_clear()
            .env("HOME", home)
            .env("TMPDIR", tmp)
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        for (k, v) in envs {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().expect("spawn emo-plugin-dingtalk");
        let stdin = Some(child.stdin.take().unwrap());
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Self {
            child,
            stdin,
            stdout,
        }
    }

    async fn send(&mut self, frame: &HostToPlugin) {
        let mut bytes = serde_json::to_vec(frame).unwrap();
        bytes.push(b'\n');
        let stdin = self.stdin.as_mut().expect("stdin open");
        stdin.write_all(&bytes).await.unwrap();
        stdin.flush().await.unwrap();
    }

    async fn recv(&mut self, timeout: Duration) -> PluginToHost {
        let mut line = String::new();
        let n = tokio::time::timeout(timeout, self.stdout.read_line(&mut line))
            .await
            .expect("timed out reading plugin stdout")
            .expect("read stdout line");
        assert!(n > 0, "unexpected EOF from plugin stdout");
        serde_json::from_str(line.trim()).expect("valid PluginToHost NDJSON")
    }

    async fn recv_until<F>(&mut self, timeout: Duration, mut pred: F) -> PluginToHost
    where
        F: FnMut(&PluginToHost) -> bool,
    {
        let start = Instant::now();
        loop {
            let remaining = timeout
                .checked_sub(start.elapsed())
                .expect("timed out waiting for matching plugin frame");
            let frame = self.recv(remaining).await;
            if pred(&frame) {
                return frame;
            }
        }
    }

    async fn finish_and_collect_stderr(mut self) -> String {
        drop(self.stdin.take());
        let mut stderr = String::new();
        if let Some(mut err) = self.child.stderr.take() {
            let _ = err.read_to_string(&mut stderr).await;
        }
        let status = tokio::time::timeout(Duration::from_secs(5), self.child.wait())
            .await
            .expect("timed out waiting for plugin exit")
            .expect("wait plugin");
        assert!(status.success(), "plugin exited non-zero: {status}");
        stderr
    }
}

#[derive(Debug, Clone)]
struct CapturedRequest {
    target: String,
    headers: HashMap<String, String>,
    body: String,
}

async fn read_http_request(stream: &mut TcpStream) -> Option<CapturedRequest> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let header_end = loop {
        let n = stream.read(&mut tmp).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = head.split("\r\n");
    let first = lines.next()?;
    let target = first.split_whitespace().nth(1)?.to_string();
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    let content_len: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    while buf.len() < header_end + content_len {
        let n = stream.read(&mut tmp).await.ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    let body = String::from_utf8_lossy(&buf[header_end..header_end + content_len]).to_string();
    Some(CapturedRequest {
        target,
        headers,
        body,
    })
}

async fn write_http_json(stream: &mut TcpStream, status: &str, body: &Value) {
    let payload = serde_json::to_vec(body).unwrap();
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        payload.len()
    );
    let _ = stream.write_all(resp.as_bytes()).await;
    let _ = stream.write_all(&payload).await;
    let _ = stream.flush().await;
}

fn assert_dir_has_no_canaries(dir: &Path, canaries: &[&str]) {
    if !dir.exists() {
        return;
    }
    for entry in std::fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        if path.is_dir() {
            assert_dir_has_no_canaries(&path, canaries);
        } else if let Ok(bytes) = std::fs::read(&path) {
            let text = String::from_utf8_lossy(&bytes);
            for canary in canaries {
                assert!(
                    !text.contains(canary),
                    "canary leaked to disk at {}",
                    path.display()
                );
            }
        }
    }
}

#[test]
fn manifest_passes_validation() {
    let raw = include_str!("../plugin.json");
    let manifest: PluginManifest = serde_json::from_str(raw).expect("parse plugin.json");
    manifest.validate().expect("manifest must validate");
    assert_eq!(manifest.id, "dingtalk");
    assert_eq!(manifest.channel_id, "dingtalk");
    assert_eq!(manifest.display_name, "钉钉");
    assert!(manifest.required_env.is_empty());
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
        vec!["todo_create", "approval_list", "locate_target"]
    );
    assert!(manifest.actions[0].requires_approval);
    assert!(!manifest.actions[1].requires_approval);
    assert!(!manifest.actions[2].requires_approval);
}

#[tokio::test]
async fn dingtalk_stream_and_openapi_full_loopback_e2e_and_zero_leakage() {
    const CLIENT_SECRET: &str = "DT_CLIENT_SECRET_CANARY_88213";
    const ACCESS_TOKEN: &str = "dt_oauth_token_canary_55419";
    const STREAM_TICKET: &str = "dt_stream_ticket_canary_77102";
    const INBOUND_CANARY: &str = "DT_INBOUND_BODY_CANARY_41982";
    const OUTBOUND_USER_CANARY: &str = "DT_OUTBOUND_USER_CANARY_61823";
    const OUTBOUND_GROUP_CANARY: &str = "DT_OUTBOUND_GROUP_CANARY_91827";

    let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_addr = ws_listener.local_addr().unwrap();
    let ws_endpoint = format!("ws://{ws_addr}/stream");

    let ack_received = Arc::new(Mutex::new(Option::<Value>::None));
    let ack_srv = Arc::clone(&ack_received);

    let ws_server = tokio::spawn(async move {
        let Ok((stream, _)) = ws_listener.accept().await else {
            return;
        };
        let mut ws = accept_async(stream).await.expect("accept ws");
        let callback_data = json!({
            "conversationId": "cid_direct_1",
            "conversationType": "1",
            "msgId": "dt_msg_in_1",
            "senderId": "ext_alice",
            "senderStaffId": "staff_alice",
            "chatbotUserId": "bot_dt_1",
            "createAt": 1720000000123i64,
            "msgtype": "text",
            "text": { "content": INBOUND_CANARY },
            "atUsers": [],
            "isInAtList": false
        });
        let stream_frame = json!({
            "type": "CALLBACK",
            "headers": {
                "topic": "/v1.0/im/bot/messages/get",
                "messageId": "stream_msg_1",
                "contentType": "application/json"
            },
            "data": serde_json::to_string(&callback_data).unwrap()
        });
        ws.send(WsMessage::Text(stream_frame.to_string().into()))
            .await
            .expect("send stream callback");

        while let Some(Ok(msg)) = ws.next().await {
            if let WsMessage::Text(txt) = msg
                && let Ok(val) = serde_json::from_str::<Value>(&txt)
            {
                *ack_srv.lock().await = Some(val);
                break;
            }
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    });

    let http_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http_addr = http_listener.local_addr().unwrap();
    let api_base = format!("http://{http_addr}");

    let sent_reqs = Arc::new(Mutex::new(Vec::<CapturedRequest>::new()));
    let sent_srv = Arc::clone(&sent_reqs);
    let ws_ep_for_http = ws_endpoint.clone();

    let http_server = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = http_listener.accept().await else {
                break;
            };
            let sent = Arc::clone(&sent_srv);
            let ws_ep = ws_ep_for_http.clone();
            tokio::spawn(async move {
                let Some(req) = read_http_request(&mut stream).await else {
                    return;
                };
                if req.target == "/v1.0/gateway/connections/open" {
                    let body: Value = serde_json::from_str(&req.body).unwrap();
                    assert_eq!(body["clientId"], "ding_test_client");
                    assert_eq!(body["clientSecret"], CLIENT_SECRET);
                    write_http_json(
                        &mut stream,
                        "200 OK",
                        &json!({
                            "endpoint": ws_ep,
                            "ticket": STREAM_TICKET
                        }),
                    )
                    .await;
                } else if req.target == "/v1.0/oauth2/accessToken" {
                    let body: Value = serde_json::from_str(&req.body).unwrap();
                    assert_eq!(body["appKey"], "ding_test_client");
                    assert_eq!(body["appSecret"], CLIENT_SECRET);
                    write_http_json(
                        &mut stream,
                        "200 OK",
                        &json!({
                            "accessToken": ACCESS_TOKEN,
                            "expireIn": 7200
                        }),
                    )
                    .await;
                } else if req.target == "/v1.0/robot/oToMessages/batchSend" {
                    assert_eq!(
                        req.headers
                            .get("x-acs-dingtalk-access-token")
                            .map(String::as_str),
                        Some(ACCESS_TOKEN)
                    );
                    sent.lock().await.push(req);
                    write_http_json(
                        &mut stream,
                        "200 OK",
                        &json!({ "processQueryKey": "pqk_user_1" }),
                    )
                    .await;
                } else if req.target == "/v1.0/robot/groupMessages/send" {
                    assert_eq!(
                        req.headers
                            .get("x-acs-dingtalk-access-token")
                            .map(String::as_str),
                        Some(ACCESS_TOKEN)
                    );
                    sent.lock().await.push(req);
                    write_http_json(
                        &mut stream,
                        "200 OK",
                        &json!({ "processQueryKey": "pqk_group_1" }),
                    )
                    .await;
                } else {
                    write_http_json(&mut stream, "404 Not Found", &json!({"code": "NotFound"}))
                        .await;
                }
            });
        }
    });

    let home = tempfile::tempdir().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let mut proc = PluginProc::spawn(
        &[
            ("EMO_DINGTALK_CLIENT_ID", "ding_test_client"),
            ("EMO_DINGTALK_CLIENT_SECRET", CLIENT_SECRET),
            ("EMO_DINGTALK_ROBOT_CODE", "robot_code_1"),
            ("EMO_DINGTALK_API_BASE", &api_base),
        ],
        home.path(),
        tmp.path(),
    );

    // 1. Hello
    proc.send(&HostToPlugin::Hello {
        protocol_version: PROTOCOL_VERSION,
        host_version: "0.2.0".into(),
    })
    .await;
    match proc.recv(Duration::from_secs(5)).await {
        PluginToHost::Hello {
            protocol_version,
            plugin_id,
            channel_id,
            display_name,
            capabilities,
            ..
        } => {
            assert_eq!(protocol_version, PROTOCOL_VERSION);
            assert_eq!(plugin_id, "dingtalk");
            assert_eq!(channel_id, "dingtalk");
            assert_eq!(display_name, "钉钉");
            assert!(capabilities.contains(&"receive_text".to_string()));
            assert!(capabilities.contains(&"send_text".to_string()));
        }
        other => panic!("expected Hello, got {other:?}"),
    }

    // 2. Connect + Stream WS inbound
    proc.send(&HostToPlugin::Connect {
        channel_id: "dingtalk".into(),
        config: json!({}),
    })
    .await;
    let inbound = proc
        .recv_until(Duration::from_secs(5), |f| {
            matches!(f, PluginToHost::Inbound { .. })
        })
        .await;
    match inbound {
        PluginToHost::Inbound { envelope, text } => {
            envelope.validate().unwrap();
            assert_eq!(envelope.source, "dingtalk");
            assert_eq!(envelope.conversation_id, "user:staff_alice");
            assert_eq!(envelope.message_id, "dt_msg_in_1");
            assert!(envelope.sender_hash.starts_with("sha256:"));
            assert_eq!(text, INBOUND_CANARY);
        }
        _ => unreachable!(),
    }

    tokio::time::sleep(Duration::from_millis(50)).await;
    let ack = ack_received.lock().await.clone().expect("stream ACK");
    assert_eq!(ack["code"], 200);
    assert_eq!(ack["headers"]["messageId"], "stream_msg_1");

    // 3. Status
    proc.send(&HostToPlugin::Status {
        request_id: "st_dt_1".into(),
    })
    .await;
    let st = proc
        .recv_until(
            Duration::from_secs(5),
            |f| matches!(f, PluginToHost::Status { request_id: Some(id), .. } if id == "st_dt_1"),
        )
        .await;
    assert!(matches!(
        st,
        PluginToHost::Status {
            connected: true,
            ..
        }
    ));

    // 4a. Outbound Send to 1:1 user
    proc.send(&HostToPlugin::Send {
        request_id: "dt_send_user".into(),
        conversation_id: "user:staff_alice".into(),
        text: OUTBOUND_USER_CANARY.into(),
        reply_to: None,
    })
    .await;
    let res_u = proc
        .recv_until(
            Duration::from_secs(5),
            |f| matches!(f, PluginToHost::SendResult { request_id, .. } if request_id == "dt_send_user"),
        )
        .await;
    assert!(matches!(
        res_u,
        PluginToHost::SendResult {
            ok: true,
            message_id: Some(ref id),
            ..
        } if id == "pqk_user_1"
    ));

    // 4b. Outbound Send to group
    proc.send(&HostToPlugin::Send {
        request_id: "dt_send_group".into(),
        conversation_id: "group:cid_team_1".into(),
        text: OUTBOUND_GROUP_CANARY.into(),
        reply_to: None,
    })
    .await;
    let res_g = proc
        .recv_until(
            Duration::from_secs(5),
            |f| matches!(f, PluginToHost::SendResult { request_id, .. } if request_id == "dt_send_group"),
        )
        .await;
    assert!(matches!(
        res_g,
        PluginToHost::SendResult {
            ok: true,
            message_id: Some(ref id),
            ..
        } if id == "pqk_group_1"
    ));

    let captured = sent_reqs.lock().await;
    assert_eq!(captured.len(), 2);
    let user_body: Value = serde_json::from_str(&captured[0].body).unwrap();
    assert_eq!(user_body["robotCode"], "robot_code_1");
    assert_eq!(user_body["userIds"], json!(["staff_alice"]));
    let group_body: Value = serde_json::from_str(&captured[1].body).unwrap();
    assert_eq!(group_body["openConversationId"], "cid_team_1");

    // 5. Shutdown
    proc.send(&HostToPlugin::Shutdown { reason: None }).await;
    let _ = proc
        .recv_until(Duration::from_secs(5), |f| {
            matches!(f, PluginToHost::Shutdown { ok: true })
        })
        .await;
    let stderr = proc.finish_and_collect_stderr().await;
    ws_server.abort();
    http_server.abort();

    // 6. Zero body & secret leakage
    for canary in [
        CLIENT_SECRET,
        ACCESS_TOKEN,
        STREAM_TICKET,
        INBOUND_CANARY,
        OUTBOUND_USER_CANARY,
        OUTBOUND_GROUP_CANARY,
    ] {
        assert!(!stderr.contains(canary), "canary leaked to stderr");
    }
    assert_dir_has_no_canaries(
        home.path(),
        &[
            CLIENT_SECRET,
            ACCESS_TOKEN,
            INBOUND_CANARY,
            OUTBOUND_USER_CANARY,
            OUTBOUND_GROUP_CANARY,
        ],
    );
    assert_dir_has_no_canaries(
        tmp.path(),
        &[
            CLIENT_SECRET,
            ACCESS_TOKEN,
            INBOUND_CANARY,
            OUTBOUND_USER_CANARY,
            OUTBOUND_GROUP_CANARY,
        ],
    );
}

#[tokio::test]
async fn bounded_reconnect_budget_exhausts_on_transient_registration_errors() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let api_base = format!("http://{addr}");
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&hits);

    let server = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let hits = Arc::clone(&hits_srv);
            tokio::spawn(async move {
                let Some(_req) = read_http_request(&mut stream).await else {
                    return;
                };
                hits.fetch_add(1, Ordering::SeqCst);
                write_http_json(
                    &mut stream,
                    "503 Service Unavailable",
                    &json!({ "code": "ServiceUnavailable" }),
                )
                .await;
            });
        }
    });

    let home = tempfile::tempdir().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let mut proc = PluginProc::spawn(
        &[
            ("EMO_DINGTALK_CLIENT_ID", "ding_budget"),
            ("EMO_DINGTALK_CLIENT_SECRET", "sec_budget"),
            ("EMO_DINGTALK_API_BASE", &api_base),
            ("EMO_DINGTALK_MAX_RECONNECT_ATTEMPTS", "3"),
            ("EMO_DINGTALK_RECONNECT_BASE_MS", "10"),
            ("EMO_DINGTALK_RECONNECT_MAX_MS", "25"),
        ],
        home.path(),
        tmp.path(),
    );

    proc.send(&HostToPlugin::Hello {
        protocol_version: PROTOCOL_VERSION,
        host_version: "0.2.0".into(),
    })
    .await;
    let _ = proc.recv(Duration::from_secs(5)).await;

    proc.send(&HostToPlugin::Connect {
        channel_id: "dingtalk".into(),
        config: json!({}),
    })
    .await;

    let exhausted = proc
        .recv_until(Duration::from_secs(5), |f| {
            matches!(
                f,
                PluginToHost::Status {
                    connected: false,
                    detail: Some(d),
                    ..
                } if d.contains("reconnect_budget_exhausted")
            )
        })
        .await;
    assert!(matches!(
        exhausted,
        PluginToHost::Status {
            connected: false,
            ..
        }
    ));
    assert_eq!(hits.load(Ordering::SeqCst), 4);
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(hits.load(Ordering::SeqCst), 4);

    proc.send(&HostToPlugin::Shutdown { reason: None }).await;
    let _ = proc
        .recv_until(Duration::from_secs(5), |f| {
            matches!(f, PluginToHost::Shutdown { ok: true })
        })
        .await;
    let _ = proc.finish_and_collect_stderr().await;
    server.abort();
}

#[tokio::test]
async fn permanent_auth_rejection_stops_without_retrying() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let api_base = format!("http://{addr}");
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&hits);

    let server = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let hits = Arc::clone(&hits_srv);
            tokio::spawn(async move {
                let Some(_req) = read_http_request(&mut stream).await else {
                    return;
                };
                hits.fetch_add(1, Ordering::SeqCst);
                write_http_json(
                    &mut stream,
                    "401 Unauthorized",
                    &json!({ "code": "InvalidClient" }),
                )
                .await;
            });
        }
    });

    let home = tempfile::tempdir().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let mut proc = PluginProc::spawn(
        &[
            ("EMO_DINGTALK_CLIENT_ID", "ding_unauth"),
            ("EMO_DINGTALK_CLIENT_SECRET", "sec_unauth"),
            ("EMO_DINGTALK_API_BASE", &api_base),
            ("EMO_DINGTALK_MAX_RECONNECT_ATTEMPTS", "5"),
            ("EMO_DINGTALK_RECONNECT_BASE_MS", "10"),
        ],
        home.path(),
        tmp.path(),
    );

    proc.send(&HostToPlugin::Hello {
        protocol_version: PROTOCOL_VERSION,
        host_version: "0.2.0".into(),
    })
    .await;
    let _ = proc.recv(Duration::from_secs(5)).await;

    proc.send(&HostToPlugin::Connect {
        channel_id: "dingtalk".into(),
        config: json!({}),
    })
    .await;

    let rejected = proc
        .recv_until(Duration::from_secs(5), |f| {
            matches!(
                f,
                PluginToHost::Status {
                    connected: false,
                    detail: Some(d),
                    ..
                } if d.contains("permanent_rejected")
            )
        })
        .await;
    assert!(matches!(
        rejected,
        PluginToHost::Status {
            connected: false,
            ..
        }
    ));
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    proc.send(&HostToPlugin::Shutdown { reason: None }).await;
    let _ = proc
        .recv_until(Duration::from_secs(5), |f| {
            matches!(f, PluginToHost::Shutdown { ok: true })
        })
        .await;
    let _ = proc.finish_and_collect_stderr().await;
    server.abort();
}

#[tokio::test]
async fn dingtalk_personal_user_mode_zero_relogin_pull_multi_send_and_extensions() {
    const USER_TOKEN: &str = "dt_user_oauth_canary_6642";
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let api_base = format!("http://{addr}");

    let sent_calls = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
    let sent_srv = Arc::clone(&sent_calls);
    let saw_user_auth = Arc::new(AtomicUsize::new(0));
    let auth_srv = Arc::clone(&saw_user_auth);

    let server = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let sent = Arc::clone(&sent_srv);
            let auth_cnt = Arc::clone(&auth_srv);
            tokio::spawn(async move {
                let Some(req) = read_http_request(&mut stream).await else {
                    return;
                };
                if req
                    .headers
                    .get("x-acs-dingtalk-access-token")
                    .is_some_and(|v| v == USER_TOKEN)
                {
                    auth_cnt.fetch_add(1, Ordering::SeqCst);
                }
                let path = req.target.as_str();
                if path.starts_with("/v1.0/im/conversations/cid_grp_1/messages") {
                    write_http_json(
                        &mut stream,
                        "200 OK",
                        &json!({
                            "messages": [
                                {
                                    "msgId": "dt_m1",
                                    "senderId": "staff_alice",
                                    "createAt": 1700000000000i64,
                                    "text": "hello dingtalk history"
                                }
                            ]
                        }),
                    )
                    .await;
                } else if path.starts_with("/v1.0/im/conversations") {
                    write_http_json(
                        &mut stream,
                        "200 OK",
                        &json!({
                            "conversations": [
                                { "openConversationId": "cid_grp_1", "title": "Eng Group", "conversationType": "2", "unreadCount": 4 },
                                { "openConversationId": "staff_alice", "title": "Alice", "conversationType": "1", "unreadCount": 1 }
                            ]
                        }),
                    )
                    .await;
                } else if path.starts_with("/v1.0/contact/users") {
                    write_http_json(
                        &mut stream,
                        "200 OK",
                        &json!({
                            "users": [
                                { "userId": "staff_alice", "name": "Alice Li", "email": "alice@dingtalk.com" },
                                { "userId": "staff_bob", "name": "Bob Zhou", "email": "bob@dingtalk.com" }
                            ]
                        }),
                    )
                    .await;
                } else if path == "/v1.0/robot/oToMessages/batchSend"
                    || path == "/v1.0/robot/groupMessages/send"
                {
                    let body: Value = serde_json::from_str(&req.body).unwrap_or(json!({}));
                    let mut g = sent.lock().await;
                    g.push((path.to_owned(), body));
                    let idx = g.len();
                    write_http_json(
                        &mut stream,
                        "200 OK",
                        &json!({ "processQueryKey": format!("dt_sent_{idx}") }),
                    )
                    .await;
                } else if path == "/v1.0/todo/users/union_me/tasks" {
                    write_http_json(
                        &mut stream,
                        "200 OK",
                        &json!({ "id": "todo_99", "subject": "Review PR" }),
                    )
                    .await;
                } else if path == "/v1.0/workflow/processes/instanceIds/query" {
                    write_http_json(
                        &mut stream,
                        "200 OK",
                        &json!({ "result": { "list": ["proc_inst_1", "proc_inst_2"] } }),
                    )
                    .await;
                } else {
                    write_http_json(&mut stream, "404 Not Found", &json!({ "code": "404" })).await;
                }
            });
        }
    });

    let home = tempfile::tempdir().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let mut proc = PluginProc::spawn(
        &[
            ("EMO_DINGTALK_USER_ACCESS_TOKEN", USER_TOKEN),
            ("EMO_DINGTALK_UNION_ID", "union_me"),
            ("EMO_DINGTALK_API_BASE", &api_base),
        ],
        home.path(),
        tmp.path(),
    );

    // 1. Hello handshake
    proc.send(&HostToPlugin::Hello {
        protocol_version: PROTOCOL_VERSION,
        host_version: "0.2.0".into(),
    })
    .await;
    match proc.recv(Duration::from_secs(5)).await {
        PluginToHost::Hello {
            capabilities,
            actions,
            ..
        } => {
            assert!(capabilities.iter().any(|c| c == "list_contacts"));
            assert!(capabilities.iter().any(|c| c == "list_conversations"));
            assert!(capabilities.iter().any(|c| c == "fetch_messages"));
            assert_eq!(actions.len(), 3);
            assert!(
                actions
                    .iter()
                    .any(|a| a.name == "locate_target" && !a.requires_approval)
            );
        }
        other => panic!("expected Hello, got {other:?}"),
    }

    // 2. Zero-relogin Priority 1 desktop auto-detection
    proc.send(&HostToPlugin::AuthStart {
        request_id: "dt-auto".into(),
        params: json!({ "desktop_available": true }),
    })
    .await;
    match proc.recv(Duration::from_secs(5)).await {
        PluginToHost::AuthComplete {
            secrets, detail, ..
        } => {
            assert_eq!(
                secrets.get("EMO_DINGTALK_MODE").map(String::as_str),
                Some("desktop")
            );
            assert!(detail.unwrap().contains("zero re-login"));
        }
        other => panic!("expected desktop AuthComplete, got {other:?}"),
    }

    // 3. Connect in User OAuth mode
    proc.send(&HostToPlugin::Connect {
        channel_id: "dingtalk".into(),
        config: json!({ "mode": "oauth_api" }),
    })
    .await;
    let _ = proc
        .recv_until(Duration::from_secs(5), |f| {
            matches!(
                f,
                PluginToHost::Status {
                    connected: true,
                    ..
                }
            )
        })
        .await;

    // 4. ListConversations, ListContacts, FetchMessages
    proc.send(&HostToPlugin::ListConversations {
        request_id: "c1".into(),
        limit: Some(10),
    })
    .await;
    match proc.recv(Duration::from_secs(5)).await {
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

    proc.send(&HostToPlugin::ListContacts {
        request_id: "ct1".into(),
        query: Some("Alice".into()),
        limit: Some(10),
    })
    .await;
    match proc.recv(Duration::from_secs(5)).await {
        PluginToHost::Contacts {
            contacts, error, ..
        } => {
            assert!(error.is_none());
            assert_eq!(contacts.len(), 1);
            assert_eq!(contacts[0].contact_id, "user:staff_alice");
        }
        other => panic!("expected Contacts, got {other:?}"),
    }

    proc.send(&HostToPlugin::FetchMessages {
        request_id: "m1".into(),
        conversation_id: "group:cid_grp_1".into(),
        limit: Some(10),
    })
    .await;
    match proc.recv(Duration::from_secs(5)).await {
        PluginToHost::Messages {
            messages, error, ..
        } => {
            assert!(error.is_none());
            assert_eq!(messages.len(), 1);
            assert!(messages[0].envelope.validate().is_ok());
            assert_eq!(messages[0].text.as_deref(), Some("hello dingtalk history"));
        }
        other => panic!("expected Messages, got {other:?}"),
    }

    // 5. Send multi-target (2 users batched + 1 group)
    proc.send(&HostToPlugin::Send {
        request_id: "s1".into(),
        conversation_id: "multi:user:staff_alice,user:staff_bob,group:cid_grp_1".into(),
        text: "hello multi dingtalk".into(),
        reply_to: None,
    })
    .await;
    match proc.recv(Duration::from_secs(5)).await {
        PluginToHost::SendResult { ok, message_id, .. } => {
            assert!(ok);
            assert_eq!(message_id.as_deref(), Some("dt_sent_1,dt_sent_2"));
        }
        other => panic!("expected SendResult, got {other:?}"),
    }
    assert_eq!(sent_calls.lock().await.len(), 2);

    // 6. Unique extension actions: todo.create, approval_list, locate_target
    for (rid, act, params) in [
        ("a1", "todo.create", json!({ "subject": "Review PR" })),
        ("a2", "approval_list", json!({ "limit": 10 })),
        (
            "a3",
            "locate_target",
            json!({
                "target_kind": "conversation",
                "display_name": "Alice Chen",
                "mock_window": { "x": 100.0, "y": 60.0, "width": 1200.0, "height": 800.0 },
                "mock_boxes": [
                    { "text": "Alice Chen", "x": 0.177, "y": 0.214, "w": 0.06, "h": 0.02 }
                ]
            }),
        ),
    ] {
        proc.send(&HostToPlugin::InvokeAction {
            request_id: rid.into(),
            action: act.into(),
            params,
        })
        .await;
        match proc.recv(Duration::from_secs(5)).await {
            PluginToHost::ActionResult { ok, data, .. } => {
                assert!(ok, "action {act} failed");
                let payload = data.expect("expected data payload");
                if act == "locate_target" {
                    assert_eq!(payload["located"], json!(true));
                    assert_eq!(payload["precision"], json!("exact_row"));
                    assert_eq!(payload["app"], json!("DingTalk"));
                }
            }
            other => panic!("expected ActionResult, got {other:?}"),
        }
    }

    assert!(saw_user_auth.load(Ordering::SeqCst) >= 7);

    proc.send(&HostToPlugin::Shutdown { reason: None }).await;
    let _ = proc
        .recv_until(Duration::from_secs(5), |f| {
            matches!(f, PluginToHost::Shutdown { ok: true })
        })
        .await;
    let stderr = proc.finish_and_collect_stderr().await;
    assert!(!stderr.contains(USER_TOKEN));
    assert!(!stderr.contains("hello dingtalk history"));
    server.abort();
}
