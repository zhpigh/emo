use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use emo_plugin_feishu::frame::{self, Frame, Header};
use emo_proto::{HostToPlugin, PROTOCOL_VERSION, PluginManifest, PluginToHost};
use futures_util::{SinkExt, StreamExt};
use prost::Message as _;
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
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_emo-plugin-feishu"));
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
        let mut child = cmd.spawn().expect("spawn emo-plugin-feishu");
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
    assert_eq!(manifest.id, "feishu");
    assert_eq!(manifest.channel_id, "feishu");
    assert_eq!(manifest.display_name, "飞书");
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
        vec!["doc_read", "doc_create", "calendar_list", "locate_target"]
    );
    assert!(!manifest.actions[0].requires_approval);
    assert!(manifest.actions[1].requires_approval);
    assert!(!manifest.actions[2].requires_approval);
    assert!(!manifest.actions[3].requires_approval);
}

#[tokio::test]
async fn feishu_ws_and_rest_full_loopback_e2e_and_zero_leakage() {
    const APP_SECRET: &str = "FS_APP_SECRET_CANARY_99182";
    const TENANT_TOKEN: &str = "t-tenant_token_canary_77211";
    const INBOUND_CANARY: &str = "FS_INBOUND_BODY_CANARY_33814";
    const OUTBOUND_CANARY: &str = "FS_OUTBOUND_BODY_CANARY_22749";

    let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_addr = ws_listener.local_addr().unwrap();
    let ws_url = format!("ws://{ws_addr}/ws?service_id=7&device_id=mock_dev_1");

    let ack_received = Arc::new(Mutex::new(Option::<Value>::None));
    let ack_srv = Arc::clone(&ack_received);

    let ws_server = tokio::spawn(async move {
        let Ok((stream, _)) = ws_listener.accept().await else {
            return;
        };
        let mut ws = accept_async(stream).await.expect("accept ws");
        let event_json = json!({
            "schema": "2.0",
            "header": {
                "event_id": "evt_1",
                "event_type": "im.message.receive_v1"
            },
            "event": {
                "sender": {
                    "sender_id": { "open_id": "ou_sender_alice" }
                },
                "message": {
                    "message_id": "om_in_001",
                    "chat_id": "oc_chat_direct",
                    "chat_type": "p2p",
                    "message_type": "text",
                    "create_time": "1720000000123",
                    "content": serde_json::to_string(&json!({ "text": INBOUND_CANARY })).unwrap(),
                    "mentions": []
                }
            }
        });
        let push_frame = Frame {
            seq_id: 1,
            log_id: 10,
            service: 7,
            method: frame::DATA,
            headers: vec![
                Header {
                    key: frame::TYPE.into(),
                    value: "event".into(),
                },
                Header {
                    key: frame::MESSAGE_ID.into(),
                    value: "ws_msg_1".into(),
                },
                Header {
                    key: frame::TRACE_ID.into(),
                    value: "trace_1".into(),
                },
                Header {
                    key: frame::SUM.into(),
                    value: "1".into(),
                },
                Header {
                    key: frame::SEQ.into(),
                    value: "0".into(),
                },
            ],
            payload: Some(serde_json::to_vec(&event_json).unwrap()),
            ..Frame::default()
        };
        ws.send(WsMessage::Binary(push_frame.encode_to_vec().into()))
            .await
            .expect("send protobuf event");

        while let Some(Ok(msg)) = ws.next().await {
            if let WsMessage::Binary(bytes) = msg
                && let Ok(reply) = Frame::decode(bytes.as_ref())
                && reply.method == frame::DATA
                && let Some(payload) = reply.payload
                && let Ok(val) = serde_json::from_slice::<Value>(&payload)
            {
                *ack_srv.lock().await = Some(val);
                break;
            }
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    });

    let http_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http_addr = http_listener.local_addr().unwrap();
    let domain = format!("http://{http_addr}");

    let sent_reqs = Arc::new(Mutex::new(Vec::<CapturedRequest>::new()));
    let sent_srv = Arc::clone(&sent_reqs);
    let ws_url_for_http = ws_url.clone();

    let http_server = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = http_listener.accept().await else {
                break;
            };
            let sent = Arc::clone(&sent_srv);
            let ws_url = ws_url_for_http.clone();
            tokio::spawn(async move {
                let Some(req) = read_http_request(&mut stream).await else {
                    return;
                };
                if req.target == "/callback/ws/endpoint" {
                    let body: Value = serde_json::from_str(&req.body).unwrap();
                    assert_eq!(body["AppID"], "cli_feishu_test");
                    assert_eq!(body["AppSecret"], APP_SECRET);
                    write_http_json(
                        &mut stream,
                        "200 OK",
                        &json!({
                            "code": 0,
                            "msg": "ok",
                            "data": {
                                "URL": ws_url,
                                "ClientConfig": { "PingInterval": 120 }
                            }
                        }),
                    )
                    .await;
                } else if req.target == "/open-apis/auth/v3/tenant_access_token/internal" {
                    write_http_json(
                        &mut stream,
                        "200 OK",
                        &json!({
                            "code": 0,
                            "msg": "ok",
                            "tenant_access_token": TENANT_TOKEN,
                            "expire": 7200
                        }),
                    )
                    .await;
                } else if req.target.starts_with("/open-apis/im/v1/messages") {
                    assert_eq!(
                        req.headers.get("authorization").map(String::as_str),
                        Some(format!("Bearer {TENANT_TOKEN}").as_str())
                    );
                    sent.lock().await.push(req);
                    write_http_json(
                        &mut stream,
                        "200 OK",
                        &json!({
                            "code": 0,
                            "msg": "ok",
                            "data": { "message_id": "om_sent_901" }
                        }),
                    )
                    .await;
                } else {
                    write_http_json(&mut stream, "404 Not Found", &json!({"code": 404})).await;
                }
            });
        }
    });

    let home = tempfile::tempdir().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let mut proc = PluginProc::spawn(
        &[
            ("EMO_FEISHU_APP_ID", "cli_feishu_test"),
            ("EMO_FEISHU_APP_SECRET", APP_SECRET),
            ("EMO_FEISHU_DOMAIN", &domain),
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
            assert_eq!(plugin_id, "feishu");
            assert_eq!(channel_id, "feishu");
            assert_eq!(display_name, "飞书");
            assert!(capabilities.contains(&"receive_text".to_string()));
            assert!(capabilities.contains(&"send_text".to_string()));
        }
        other => panic!("expected Hello, got {other:?}"),
    }

    // 2. Connect + real WS protobuf inbound
    proc.send(&HostToPlugin::Connect {
        channel_id: "feishu".into(),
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
            assert_eq!(envelope.source, "feishu");
            assert_eq!(envelope.conversation_id, "oc_chat_direct");
            assert_eq!(envelope.message_id, "om_in_001");
            assert!(envelope.sender_hash.starts_with("sha256:"));
            assert_eq!(text, INBOUND_CANARY);
        }
        _ => unreachable!(),
    }

    tokio::time::sleep(Duration::from_millis(50)).await;
    let ack = ack_received.lock().await.clone();
    assert_eq!(ack, Some(json!({ "code": 200 })));

    // 3. Status
    proc.send(&HostToPlugin::Status {
        request_id: "st_fs_1".into(),
    })
    .await;
    let st = proc
        .recv_until(
            Duration::from_secs(5),
            |f| matches!(f, PluginToHost::Status { request_id: Some(id), .. } if id == "st_fs_1"),
        )
        .await;
    assert!(matches!(
        st,
        PluginToHost::Status {
            connected: true,
            ..
        }
    ));

    // 4. Outbound REST Send
    proc.send(&HostToPlugin::Send {
        request_id: "fs_send_1".into(),
        conversation_id: "oc_chat_direct".into(),
        text: OUTBOUND_CANARY.into(),
        reply_to: None,
    })
    .await;
    let send_res = proc
        .recv_until(
            Duration::from_secs(5),
            |f| matches!(f, PluginToHost::SendResult { request_id, .. } if request_id == "fs_send_1"),
        )
        .await;
    assert!(matches!(
        send_res,
        PluginToHost::SendResult {
            ok: true,
            message_id: Some(ref id),
            ..
        } if id == "om_sent_901"
    ));

    let captured = sent_reqs.lock().await;
    assert_eq!(captured.len(), 1);
    assert_eq!(
        captured[0].target,
        "/open-apis/im/v1/messages?receive_id_type=chat_id"
    );
    let sent_body: Value = serde_json::from_str(&captured[0].body).unwrap();
    assert_eq!(sent_body["receive_id"], "oc_chat_direct");
    assert_eq!(sent_body["msg_type"], "text");
    let content_inner: Value =
        serde_json::from_str(sent_body["content"].as_str().unwrap()).unwrap();
    assert_eq!(content_inner["text"], OUTBOUND_CANARY);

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
    for canary in [APP_SECRET, TENANT_TOKEN, INBOUND_CANARY, OUTBOUND_CANARY] {
        assert!(!stderr.contains(canary), "canary leaked to stderr");
    }
    assert_dir_has_no_canaries(
        home.path(),
        &[APP_SECRET, TENANT_TOKEN, INBOUND_CANARY, OUTBOUND_CANARY],
    );
    assert_dir_has_no_canaries(
        tmp.path(),
        &[APP_SECRET, TENANT_TOKEN, INBOUND_CANARY, OUTBOUND_CANARY],
    );
}

#[tokio::test]
async fn bounded_reconnect_budget_exhausts_on_transient_endpoint_failures() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let domain = format!("http://{addr}");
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
                    "200 OK",
                    &json!({ "code": 1, "msg": "system busy" }),
                )
                .await;
            });
        }
    });

    let home = tempfile::tempdir().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let mut proc = PluginProc::spawn(
        &[
            ("EMO_FEISHU_APP_ID", "cli_budget"),
            ("EMO_FEISHU_APP_SECRET", "sec_budget"),
            ("EMO_FEISHU_DOMAIN", &domain),
            ("EMO_FEISHU_MAX_RECONNECT_ATTEMPTS", "3"),
            ("EMO_FEISHU_RECONNECT_BASE_MS", "10"),
            ("EMO_FEISHU_RECONNECT_MAX_MS", "25"),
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
        channel_id: "feishu".into(),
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
async fn feishu_personal_user_oauth_zero_relogin_pull_multi_send_and_extensions() {
    const USER_TOKEN: &str = "u-feishu_personal_token_canary_8831";
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let domain = format!("http://{addr}");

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
                    .get("authorization")
                    .is_some_and(|v| v == &format!("Bearer {USER_TOKEN}"))
                {
                    auth_cnt.fetch_add(1, Ordering::SeqCst);
                }
                let path = req.target.as_str();
                let is_post = !req.body.is_empty();
                if path.starts_with("/open-apis/im/v1/chats") {
                    write_http_json(
                        &mut stream,
                        "200 OK",
                        &json!({
                            "code": 0,
                            "data": {
                                "items": [
                                    { "chat_id": "oc_grp_1", "name": "Product Team", "chat_mode": "group", "unread_count": 3 },
                                    { "chat_id": "oc_dm_1", "name": "Alice", "chat_mode": "p2p", "unread_count": 1 }
                                ]
                            }
                        }),
                    )
                    .await;
                } else if path.starts_with("/open-apis/contact/v3/users") {
                    write_http_json(
                        &mut stream,
                        "200 OK",
                        &json!({
                            "code": 0,
                            "data": {
                                "items": [
                                    { "open_id": "ou_alice_1", "name": "Alice Wang", "email": "alice@feishu.cn" }
                                ]
                            }
                        }),
                    )
                    .await;
                } else if !is_post && path.starts_with("/open-apis/im/v1/messages") {
                    write_http_json(
                        &mut stream,
                        "200 OK",
                        &json!({
                            "code": 0,
                            "data": {
                                "items": [
                                    {
                                        "message_id": "om_hist_1",
                                        "create_time": "1700000000000",
                                        "sender": { "id": "ou_alice_1" },
                                        "body": { "content": "{\"text\":\"hello feishu history\"}" }
                                    }
                                ]
                            }
                        }),
                    )
                    .await;
                } else if is_post && path.starts_with("/open-apis/im/v1/messages") {
                    let body: Value = serde_json::from_str(&req.body).unwrap_or(json!({}));
                    let mut g = sent.lock().await;
                    g.push((path.to_owned(), body));
                    let idx = g.len();
                    write_http_json(
                        &mut stream,
                        "200 OK",
                        &json!({ "code": 0, "data": { "message_id": format!("om_sent_{idx}") } }),
                    )
                    .await;
                } else if path == "/open-apis/docx/v1/documents/doxcn_123/raw_content" {
                    write_http_json(
                        &mut stream,
                        "200 OK",
                        &json!({ "code": 0, "data": { "content": "# Q4 Plan\nShip personal parity." } }),
                    )
                    .await;
                } else if is_post && path == "/open-apis/docx/v1/documents" {
                    write_http_json(
                        &mut stream,
                        "200 OK",
                        &json!({ "code": 0, "data": { "document": { "document_id": "doxcn_new_9", "title": "Spec" } } }),
                    )
                    .await;
                } else if path.starts_with("/open-apis/calendar/v4/calendars") {
                    write_http_json(
                        &mut stream,
                        "200 OK",
                        &json!({ "code": 0, "data": { "calendar_list": [{ "calendar_id": "cal_primary", "summary": "Personal" }] } }),
                    )
                    .await;
                } else {
                    write_http_json(&mut stream, "404 Not Found", &json!({ "code": 404 })).await;
                }
            });
        }
    });

    let home = tempfile::tempdir().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let mut proc = PluginProc::spawn(
        &[
            ("EMO_FEISHU_USER_ACCESS_TOKEN", USER_TOKEN),
            ("EMO_FEISHU_DOMAIN", &domain),
        ],
        home.path(),
        tmp.path(),
    );

    // 1. Hello advertises all capabilities + 4 actions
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
            assert_eq!(actions.len(), 4);
            assert!(
                actions
                    .iter()
                    .any(|a| a.name == "locate_target" && !a.requires_approval)
            );
        }
        other => panic!("expected Hello, got {other:?}"),
    }

    // 2. Zero-relogin Priority 1 (`lark-cli` detected) completes AuthStart immediately
    proc.send(&HostToPlugin::AuthStart {
        request_id: "auth-local".into(),
        params: json!({ "local_detected": "local_cli" }),
    })
    .await;
    match proc.recv(Duration::from_secs(5)).await {
        PluginToHost::AuthComplete {
            secrets, detail, ..
        } => {
            assert_eq!(
                secrets.get("EMO_FEISHU_MODE").map(String::as_str),
                Some("local_cli")
            );
            assert!(detail.unwrap().contains("zero re-login"));
        }
        other => panic!("expected local_cli AuthComplete, got {other:?}"),
    }

    // 3. Connect in pure User OAuth mode (no bot app_id/app_secret needed!)
    proc.send(&HostToPlugin::Connect {
        channel_id: "feishu".into(),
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

    // 4. ListConversations
    proc.send(&HostToPlugin::ListConversations {
        request_id: "c1".into(),
        limit: Some(20),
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
            assert_eq!(conversations[0].conversation_id, "oc_grp_1");
        }
        other => panic!("expected Conversations, got {other:?}"),
    }

    // 5. ListContacts (contacts + groups)
    proc.send(&HostToPlugin::ListContacts {
        request_id: "ct1".into(),
        query: None,
        limit: Some(20),
    })
    .await;
    match proc.recv(Duration::from_secs(5)).await {
        PluginToHost::Contacts {
            contacts, error, ..
        } => {
            assert!(error.is_none());
            assert_eq!(contacts.len(), 3);
        }
        other => panic!("expected Contacts, got {other:?}"),
    }

    // 6. FetchMessages (in-memory, validated Envelope)
    proc.send(&HostToPlugin::FetchMessages {
        request_id: "m1".into(),
        conversation_id: "oc_grp_1".into(),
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
            assert_eq!(messages[0].text.as_deref(), Some("hello feishu history"));
        }
        other => panic!("expected Messages, got {other:?}"),
    }

    // 7. Send multi-target (user open_id + group chat_id)
    proc.send(&HostToPlugin::Send {
        request_id: "s1".into(),
        conversation_id: "multi:user:ou_alice_1,group:oc_grp_1".into(),
        text: "hello personal feishu".into(),
        reply_to: None,
    })
    .await;
    match proc.recv(Duration::from_secs(5)).await {
        PluginToHost::SendResult { ok, message_id, .. } => {
            assert!(ok);
            assert_eq!(message_id.as_deref(), Some("om_sent_1,om_sent_2"));
        }
        other => panic!("expected SendResult, got {other:?}"),
    }
    assert_eq!(sent_calls.lock().await.len(), 2);

    // 8. Unique Feishu extension actions: doc.read, doc_create, calendar_list, locate_target
    for (rid, act, params) in [
        ("a1", "doc.read", json!({ "document_id": "doxcn_123" })),
        ("a2", "doc_create", json!({ "title": "Spec" })),
        ("a3", "calendar.list", json!({ "limit": 10 })),
        (
            "a4",
            "locate_target",
            json!({
                "target_kind": "conversation",
                "target_id": "oc_grp_1",
                "display_name": "Engineering",
                "mock_app": "Feishu",
                "mock_window": { "x": 120.0, "y": 60.0, "width": 1100.0, "height": 760.0 },
                "mock_boxes": [
                    { "text": "Engineering", "x": 0.09, "y": 0.22, "w": 0.12, "h": 0.022 }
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
                    assert_eq!(payload["precision"], json!("deep_link"));
                    assert_eq!(payload["app"], json!("Feishu"));
                }
            }
            other => panic!("expected ActionResult for {act}, got {other:?}"),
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
    assert!(!stderr.contains("hello feishu history"));
    server.abort();
}

#[tokio::test]
async fn permanent_endpoint_rejection_stops_immediately() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let domain = format!("http://{addr}");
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
                    "200 OK",
                    &json!({ "code": 1000040350, "msg": "exceed conn limit" }),
                )
                .await;
            });
        }
    });

    let home = tempfile::tempdir().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let mut proc = PluginProc::spawn(
        &[
            ("EMO_FEISHU_APP_ID", "cli_perm"),
            ("EMO_FEISHU_APP_SECRET", "sec_perm"),
            ("EMO_FEISHU_DOMAIN", &domain),
            ("EMO_FEISHU_MAX_RECONNECT_ATTEMPTS", "5"),
            ("EMO_FEISHU_RECONNECT_BASE_MS", "10"),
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
        channel_id: "feishu".into(),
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
