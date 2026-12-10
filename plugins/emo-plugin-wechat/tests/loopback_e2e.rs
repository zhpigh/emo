use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use emo_proto::{HostToPlugin, PROTOCOL_VERSION, PluginManifest, PluginToHost};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;

struct PluginProc {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
}

impl PluginProc {
    fn spawn(envs: &[(&str, &str)], home: &Path, tmp: &Path) -> Self {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_emo-plugin-wechat"));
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
        let mut child = cmd.spawn().expect("spawn emo-plugin-wechat");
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
    method: String,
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
    let mut parts = first.split_whitespace();
    let method = parts.next()?.to_string();
    let target = parts.next()?.to_string();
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
        method,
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
fn manifest_validates_and_never_exposes_internal_codenames() {
    let raw = include_str!("../plugin.json");
    let manifest: PluginManifest = serde_json::from_str(raw).expect("parse plugin.json");
    manifest.validate().expect("manifest must pass validate()");
    assert_eq!(manifest.id, "wechat");
    assert_eq!(manifest.channel_id, "wechat");
    assert_eq!(manifest.display_name, "微信");
    assert!(!manifest.display_name.to_ascii_lowercase().contains("ilink"));
    assert!(!manifest.id.to_ascii_lowercase().contains("ilink"));
    assert!(!manifest.channel_id.to_ascii_lowercase().contains("ilink"));
}

#[tokio::test]
async fn default_transport_full_loopback_e2e_and_zero_leakage() {
    const SECRET_TOKEN: &str = "WX_SECRET_TOKEN_CANARY_88412";
    const INBOUND_CANARY: &str = "WX_INBOUND_BODY_CANARY_77109";
    const OUTBOUND_CANARY: &str = "WX_OUTBOUND_BODY_CANARY_66203";
    const CTX_TOKEN: &str = "ctx_tok_session_42";

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");

    let poll_calls = Arc::new(AtomicUsize::new(0));
    let sent_requests = Arc::new(Mutex::new(Vec::<CapturedRequest>::new()));
    let poll_calls_srv = Arc::clone(&poll_calls);
    let sent_srv = Arc::clone(&sent_requests);

    let server = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let poll_calls = Arc::clone(&poll_calls_srv);
            let sent = Arc::clone(&sent_srv);
            tokio::spawn(async move {
                let Some(req) = read_http_request(&mut stream).await else {
                    return;
                };
                if req.target.starts_with("/ilink/bot/getupdates") {
                    assert_eq!(req.method, "POST");
                    assert_eq!(
                        req.headers.get("authorization").map(String::as_str),
                        Some(format!("Bearer {SECRET_TOKEN}").as_str())
                    );
                    assert_eq!(
                        req.headers.get("authorizationtype").map(String::as_str),
                        Some("ilink_bot_token")
                    );
                    assert!(req.headers.contains_key("x-wechat-uin"));
                    let n = poll_calls.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        write_http_json(
                            &mut stream,
                            "200 OK",
                            &json!({
                                "ret": 0,
                                "get_updates_buf": "cursor_1",
                                "msgs": [{
                                    "message_id": 9007199254740993u64,
                                    "from_user_id": "wx_user_alice",
                                    "message_type": 1,
                                    "create_time_ms": 1720000000123i64,
                                    "context_token": CTX_TOKEN,
                                    "item_list": [{
                                        "type": 1,
                                        "text_item": { "text": INBOUND_CANARY }
                                    }]
                                }]
                            }),
                        )
                        .await;
                    } else {
                        tokio::time::sleep(Duration::from_millis(80)).await;
                        write_http_json(
                            &mut stream,
                            "200 OK",
                            &json!({ "ret": 0, "get_updates_buf": "cursor_1", "msgs": [] }),
                        )
                        .await;
                    }
                } else if req.target.starts_with("/ilink/bot/sendmessage") {
                    assert_eq!(req.method, "POST");
                    sent.lock().await.push(req);
                    write_http_json(
                        &mut stream,
                        "200 OK",
                        &json!({ "ret": 0, "message_id": "wx_sent_001" }),
                    )
                    .await;
                } else {
                    write_http_json(&mut stream, "404 Not Found", &json!({"ret": 404})).await;
                }
            });
        }
    });

    let home = tempfile::tempdir().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let mut proc = PluginProc::spawn(
        &[
            ("EMO_WECHAT_TOKEN", SECRET_TOKEN),
            ("EMO_WECHAT_USER_ID", "wx_owner"),
            ("EMO_WECHAT_BASE_URL", &base_url),
            ("EMO_WECHAT_POLL_TIMEOUT_MS", "2000"),
            ("EMO_WECHAT_REQUEST_TIMEOUT_MS", "2000"),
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
            protocol_version,
            plugin_id,
            channel_id,
            display_name,
            capabilities,
            ..
        } => {
            assert_eq!(protocol_version, PROTOCOL_VERSION);
            assert_eq!(plugin_id, "wechat");
            assert_eq!(channel_id, "wechat");
            assert_eq!(display_name, "微信");
            assert!(capabilities.contains(&"receive_text".to_string()));
            assert!(capabilities.contains(&"send_text".to_string()));
        }
        other => panic!("expected Hello, got {other:?}"),
    }

    // 2. Connect + Inbound
    proc.send(&HostToPlugin::Connect {
        channel_id: "wechat".into(),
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
            assert_eq!(envelope.source, "wechat");
            assert_eq!(envelope.conversation_id, "wx_user_alice");
            assert_eq!(envelope.message_id, "9007199254740993");
            assert!(envelope.sender_hash.starts_with("sha256:"));
            assert_eq!(text, INBOUND_CANARY);
        }
        _ => unreachable!(),
    }

    // 3. Status check (bounded poll so busy CI runners cannot race transient status transitions)
    let status_deadline = Instant::now() + Duration::from_secs(5);
    let mut attempt = 0u32;
    let st = loop {
        attempt += 1;
        let req_id = format!("st_{attempt}");
        proc.send(&HostToPlugin::Status {
            request_id: req_id.clone(),
        })
        .await;
        let remaining = status_deadline
            .checked_duration_since(Instant::now())
            .expect("timed out waiting for Status connected: true");
        let resp = proc
            .recv_until(
                remaining,
                |f| matches!(f, PluginToHost::Status { request_id: Some(id), .. } if id == &req_id),
            )
            .await;
        if matches!(
            resp,
            PluginToHost::Status {
                connected: true,
                ..
            }
        ) {
            break resp;
        }
        assert!(
            Instant::now() < status_deadline,
            "expected Status connected: true before deadline, last status={resp:?}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    };
    assert!(
        matches!(
            st,
            PluginToHost::Status {
                connected: true,
                ..
            }
        ),
        "expected connected status, got {st:?}"
    );

    // 4. Outbound Send
    proc.send(&HostToPlugin::Send {
        request_id: "send_1".into(),
        conversation_id: "wx_user_alice".into(),
        text: OUTBOUND_CANARY.into(),
        reply_to: None,
    })
    .await;
    let send_res = proc
        .recv_until(
            Duration::from_secs(5),
            |f| matches!(f, PluginToHost::SendResult { request_id, .. } if request_id == "send_1"),
        )
        .await;
    match send_res {
        PluginToHost::SendResult {
            ok,
            message_id,
            error,
            ..
        } => {
            assert!(ok, "expected ok send, got error={error:?}");
            assert_eq!(message_id.as_deref(), Some("wx_sent_001"));
        }
        _ => unreachable!(),
    }

    let captured = sent_requests.lock().await;
    assert_eq!(captured.len(), 1);
    let sent_json: Value = serde_json::from_str(&captured[0].body).unwrap();
    assert_eq!(sent_json["msg"]["to_user_id"], "wx_user_alice");
    assert_eq!(sent_json["msg"]["context_token"], CTX_TOKEN);
    assert_eq!(
        sent_json["msg"]["item_list"][0]["text_item"]["text"],
        OUTBOUND_CANARY
    );

    // 5. Shutdown
    proc.send(&HostToPlugin::Shutdown {
        reason: Some("test_done".into()),
    })
    .await;
    let shut = proc
        .recv_until(Duration::from_secs(5), |f| {
            matches!(f, PluginToHost::Shutdown { ok: true })
        })
        .await;
    assert!(matches!(shut, PluginToHost::Shutdown { ok: true }));

    let stderr = proc.finish_and_collect_stderr().await;
    server.abort();

    // 6. Zero body & secret leakage in logs or disk.
    for canary in [SECRET_TOKEN, INBOUND_CANARY, OUTBOUND_CANARY, CTX_TOKEN] {
        assert!(
            !stderr.contains(canary),
            "canary leaked into stderr: {canary}"
        );
    }
    assert_dir_has_no_canaries(
        home.path(),
        &[SECRET_TOKEN, INBOUND_CANARY, OUTBOUND_CANARY],
    );
    assert_dir_has_no_canaries(tmp.path(), &[SECRET_TOKEN, INBOUND_CANARY, OUTBOUND_CANARY]);
}

#[tokio::test]
async fn kf_transport_mode_loopback_e2e_inside_single_wechat_plugin() {
    const CORP_SECRET: &str = "KF_SECRET_CANARY_33199";
    const CALLBACK_TOKEN: &str = "KfCbToken123456";
    const ACCESS_TOKEN: &str = "kf_access_token_live_777";
    const INBOUND_CANARY: &str = "KF_INBOUND_BODY_CANARY_55123";
    const OUTBOUND_CANARY: &str = "KF_OUTBOUND_BODY_CANARY_44981";

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let api_base = format!("http://{addr}");

    let sync_calls = Arc::new(AtomicUsize::new(0));
    let sent_bodies = Arc::new(Mutex::new(Vec::<Value>::new()));
    let sync_srv = Arc::clone(&sync_calls);
    let sent_srv = Arc::clone(&sent_bodies);

    let server = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let sync_calls = Arc::clone(&sync_srv);
            let sent = Arc::clone(&sent_srv);
            tokio::spawn(async move {
                let Some(req) = read_http_request(&mut stream).await else {
                    return;
                };
                if req.target.starts_with("/cgi-bin/gettoken") {
                    assert_eq!(req.method, "GET");
                    assert!(req.target.contains("corpid=ww_test_corp"));
                    assert!(req.target.contains(&format!("corpsecret={CORP_SECRET}")));
                    write_http_json(
                        &mut stream,
                        "200 OK",
                        &json!({
                            "errcode": 0,
                            "errmsg": "ok",
                            "access_token": ACCESS_TOKEN,
                            "expires_in": 7200
                        }),
                    )
                    .await;
                } else if req.target.starts_with("/cgi-bin/kf/sync_msg") {
                    assert!(req.target.contains(&format!("access_token={ACCESS_TOKEN}")));
                    let n = sync_calls.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        write_http_json(
                            &mut stream,
                            "200 OK",
                            &json!({
                                "errcode": 0,
                                "errmsg": "ok",
                                "next_cursor": "kf_cur_1",
                                "has_more": 0,
                                "msg_list": [{
                                    "msgid": "kf_in_001",
                                    "open_kfid": "wk_open_kfid_1",
                                    "external_userid": "wm_customer_bob",
                                    "send_time": 1720000001i64,
                                    "origin": 3,
                                    "msgtype": "text",
                                    "text": { "content": INBOUND_CANARY }
                                }]
                            }),
                        )
                        .await;
                    } else {
                        write_http_json(
                            &mut stream,
                            "200 OK",
                            &json!({
                                "errcode": 0,
                                "errmsg": "ok",
                                "next_cursor": "kf_cur_1",
                                "has_more": 0,
                                "msg_list": []
                            }),
                        )
                        .await;
                    }
                } else if req.target.starts_with("/cgi-bin/kf/send_msg") {
                    assert!(req.target.contains(&format!("access_token={ACCESS_TOKEN}")));
                    let payload: Value = serde_json::from_str(&req.body).unwrap();
                    sent.lock().await.push(payload);
                    write_http_json(
                        &mut stream,
                        "200 OK",
                        &json!({ "errcode": 0, "errmsg": "ok", "msgid": "kf_sent_001" }),
                    )
                    .await;
                } else {
                    write_http_json(&mut stream, "404 Not Found", &json!({"errcode": 404})).await;
                }
            });
        }
    });

    let home = tempfile::tempdir().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let mut proc = PluginProc::spawn(
        &[
            ("EMO_WECHAT_TRANSPORT", "kf"),
            ("EMO_WECHAT_KF_CORP_ID", "ww_test_corp"),
            ("EMO_WECHAT_KF_CORP_SECRET", CORP_SECRET),
            ("EMO_WECHAT_KF_CALLBACK_TOKEN", CALLBACK_TOKEN),
            ("EMO_WECHAT_KF_OPEN_KF_ID", "wk_open_kfid_1"),
            ("EMO_WECHAT_KF_API_BASE", &api_base),
            ("EMO_WECHAT_KF_POLL_INTERVAL_MS", "50"),
        ],
        home.path(),
        tmp.path(),
    );

    proc.send(&HostToPlugin::Hello {
        protocol_version: PROTOCOL_VERSION,
        host_version: "0.2.0".into(),
    })
    .await;
    let hello = proc.recv(Duration::from_secs(5)).await;
    assert!(matches!(
        hello,
        PluginToHost::Hello {
            ref channel_id,
            ref display_name,
            ..
        } if channel_id == "wechat" && display_name == "微信"
    ));

    proc.send(&HostToPlugin::Connect {
        channel_id: "wechat".into(),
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
            assert_eq!(envelope.source, "wechat");
            assert_eq!(envelope.conversation_id, "wm_customer_bob");
            assert_eq!(envelope.message_id, "kf_in_001");
            assert_eq!(text, INBOUND_CANARY);
        }
        _ => unreachable!(),
    }

    proc.send(&HostToPlugin::Send {
        request_id: "kf_send_1".into(),
        conversation_id: "wm_customer_bob".into(),
        text: OUTBOUND_CANARY.into(),
        reply_to: None,
    })
    .await;
    let send_res = proc
        .recv_until(
            Duration::from_secs(5),
            |f| matches!(f, PluginToHost::SendResult { request_id, .. } if request_id == "kf_send_1"),
        )
        .await;
    assert!(matches!(
        send_res,
        PluginToHost::SendResult {
            ok: true,
            message_id: Some(ref id),
            ..
        } if id == "kf_sent_001"
    ));

    let sent = sent_bodies.lock().await;
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["touser"], "wm_customer_bob");
    assert_eq!(sent[0]["open_kfid"], "wk_open_kfid_1");
    assert_eq!(sent[0]["text"]["content"], OUTBOUND_CANARY);

    proc.send(&HostToPlugin::Shutdown { reason: None }).await;
    let _ = proc
        .recv_until(Duration::from_secs(5), |f| {
            matches!(f, PluginToHost::Shutdown { ok: true })
        })
        .await;
    let stderr = proc.finish_and_collect_stderr().await;
    server.abort();

    for canary in [
        CORP_SECRET,
        CALLBACK_TOKEN,
        ACCESS_TOKEN,
        INBOUND_CANARY,
        OUTBOUND_CANARY,
    ] {
        assert!(!stderr.contains(canary), "secret/body leaked to stderr");
    }
    assert_dir_has_no_canaries(home.path(), &[CORP_SECRET, INBOUND_CANARY, OUTBOUND_CANARY]);
    assert_dir_has_no_canaries(tmp.path(), &[CORP_SECRET, INBOUND_CANARY, OUTBOUND_CANARY]);
}

#[tokio::test]
async fn bounded_reconnect_budget_exhausts_and_stops_cleanly() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");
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
                    &json!({ "ret": 503 }),
                )
                .await;
            });
        }
    });

    let home = tempfile::tempdir().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let mut proc = PluginProc::spawn(
        &[
            ("EMO_WECHAT_TOKEN", "tok_budget_test"),
            ("EMO_WECHAT_BASE_URL", &base_url),
            ("EMO_WECHAT_MAX_RECONNECT_ATTEMPTS", "3"),
            ("EMO_WECHAT_RECONNECT_BASE_MS", "10"),
            ("EMO_WECHAT_RECONNECT_MAX_MS", "25"),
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
        channel_id: "wechat".into(),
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
async fn permanent_auth_revocation_stops_immediately_without_retries() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");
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
                write_http_json(&mut stream, "200 OK", &json!({ "ret": -14 })).await;
            });
        }
    });

    let home = tempfile::tempdir().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let mut proc = PluginProc::spawn(
        &[
            ("EMO_WECHAT_TOKEN", "tok_revoked_test"),
            ("EMO_WECHAT_BASE_URL", &base_url),
            ("EMO_WECHAT_MAX_RECONNECT_ATTEMPTS", "5"),
            ("EMO_WECHAT_RECONNECT_BASE_MS", "10"),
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
        channel_id: "wechat".into(),
        config: json!({}),
    })
    .await;

    let revoked = proc
        .recv_until(Duration::from_secs(5), |f| {
            matches!(
                f,
                PluginToHost::Status {
                    connected: false,
                    detail: Some(d),
                    ..
                } if d.contains("authorization_revoked")
            )
        })
        .await;
    assert!(matches!(
        revoked,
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
async fn wechat_plugin_generic_auth_start_and_poll_qr_flow_against_mock_server() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");
    let poll_calls = Arc::new(AtomicUsize::new(0));
    let poll_calls_srv = Arc::clone(&poll_calls);

    let server = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let poll_calls = Arc::clone(&poll_calls_srv);
            tokio::spawn(async move {
                let Some(req) = read_http_request(&mut stream).await else {
                    return;
                };
                if req.target.starts_with("/ilink/bot/get_bot_qrcode") {
                    write_http_json(
                        &mut stream,
                        "200 OK",
                        &json!({
                            "qrcode": "mock_qr_handle_abc123",
                            "qrcode_img_content": "https://weixin.qq.com/x/mock-qr-abc123"
                        }),
                    )
                    .await;
                    return;
                }
                if req.target.starts_with("/ilink/bot/get_qrcode_status") {
                    let n = poll_calls.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        write_http_json(&mut stream, "200 OK", &json!({ "status": "scaned" }))
                            .await;
                    } else {
                        write_http_json(
                            &mut stream,
                            "200 OK",
                            &json!({
                                "status": "confirmed",
                                "bot_token": "WECHAT_QR_CONFIRMED_TOKEN_777",
                                "ilink_user_id": "wx_user_owner",
                                "ilink_bot_id": "wx_bot_001"
                            }),
                        )
                        .await;
                    }
                    return;
                }
                write_http_json(&mut stream, "404 Not Found", &json!({})).await;
            });
        }
    });

    let home = tempfile::tempdir().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let mut proc = PluginProc::spawn(&[], home.path(), tmp.path());

    proc.send(&HostToPlugin::Hello {
        protocol_version: PROTOCOL_VERSION,
        host_version: "0.2.0".into(),
    })
    .await;
    let hello = proc.recv(Duration::from_secs(5)).await;
    match hello {
        PluginToHost::Hello { capabilities, .. } => {
            assert!(capabilities.iter().any(|c| c == "auth_qr"));
        }
        other => panic!("expected Hello, got {other:?}"),
    }

    proc.send(&HostToPlugin::AuthStart {
        request_id: "req_qr_1".into(),
        params: json!({ "base_url": base_url }),
    })
    .await;
    let session_id = match proc.recv(Duration::from_secs(5)).await {
        PluginToHost::AuthChallenge {
            request_id,
            session_id,
            qr_url,
            status,
            ..
        } => {
            assert_eq!(request_id, "req_qr_1");
            assert_eq!(status.as_deref(), Some("wait"));
            assert_eq!(
                qr_url.as_deref(),
                Some("https://weixin.qq.com/x/mock-qr-abc123")
            );
            session_id
        }
        other => panic!("expected AuthChallenge, got {other:?}"),
    };

    // First poll -> scanned
    proc.send(&HostToPlugin::AuthPoll {
        request_id: "req_qr_2".into(),
        session_id: session_id.clone(),
        params: json!({}),
    })
    .await;
    match proc.recv(Duration::from_secs(5)).await {
        PluginToHost::AuthChallenge { status, .. } => {
            assert_eq!(status.as_deref(), Some("scanned"));
        }
        other => panic!("expected scanned AuthChallenge, got {other:?}"),
    }

    // Second poll -> confirmed with bot_token in secrets map
    proc.send(&HostToPlugin::AuthPoll {
        request_id: "req_qr_3".into(),
        session_id,
        params: json!({}),
    })
    .await;
    match proc.recv(Duration::from_secs(5)).await {
        PluginToHost::AuthComplete { secrets, .. } => {
            assert_eq!(
                secrets.get("EMO_WECHAT_TOKEN").map(String::as_str),
                Some("WECHAT_QR_CONFIRMED_TOKEN_777")
            );
            assert_eq!(
                secrets.get("EMO_WECHAT_USER_ID").map(String::as_str),
                Some("wx_user_owner")
            );
            assert_eq!(
                secrets.get("EMO_WECHAT_BOT_ID").map(String::as_str),
                Some("wx_bot_001")
            );
        }
        other => panic!("expected AuthComplete, got {other:?}"),
    }

    proc.send(&HostToPlugin::Shutdown { reason: None }).await;
    let _ = proc
        .recv_until(Duration::from_secs(5), |f| {
            matches!(f, PluginToHost::Shutdown { ok: true })
        })
        .await;
    let _ = proc.finish_and_collect_stderr().await;
    server.abort();
}
