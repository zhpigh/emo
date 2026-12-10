use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use emo_plugin_whatsapp::ingress::sign_payload;
use emo_proto::{HostToPlugin, PROTOCOL_VERSION, PluginManifest, PluginToHost};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::process::Command;
use tokio::sync::Mutex;

const TEST_ACCESS_TOKEN: &str = "EAA_WHATSAPP_ACCESS_CANARY_SECRET";
const TEST_PHONE_NUMBER_ID: &str = "106540352242922";
const TEST_APP_SECRET: &str = "WHATSAPP_APP_SECRET_CANARY_KEY";
const TEST_VERIFY_TOKEN: &str = "WHATSAPP_VERIFY_CANARY";
const TEST_SENDER_PHONE: &str = "8613812345678";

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
    assert!(!line.contains(TEST_ACCESS_TOKEN), "access token leaked!");
    assert!(!line.contains(TEST_APP_SECRET), "app secret leaked!");
    assert!(!line.contains(TEST_SENDER_PHONE), "raw phone leaked!");
    serde_json::from_str(line.trim()).unwrap()
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

#[test]
fn manifest_validates_against_plugin_contract() {
    let raw = include_str!("../plugin.json");
    let manifest: PluginManifest = serde_json::from_str(raw).unwrap();
    manifest.validate().unwrap();
    assert_eq!(manifest.id, "whatsapp");
    assert_eq!(manifest.channel_id, "whatsapp");
    assert_eq!(manifest.display_name, "WhatsApp");
    assert_eq!(manifest.protocol_version, PROTOCOL_VERSION);
    assert!(
        manifest
            .required_env
            .contains(&"EMO_WHATSAPP_ACCESS_TOKEN".to_owned())
    );
    assert!(
        manifest
            .required_env
            .contains(&"EMO_WHATSAPP_PHONE_NUMBER_ID".to_owned())
    );
    assert!(
        manifest
            .required_env
            .contains(&"EMO_WHATSAPP_APP_SECRET".to_owned())
    );
}

#[tokio::test]
async fn full_signed_loopback_ingress_and_cloud_api_outbound_lifecycle() {
    // Mock Meta Graph API server on loopback
    let graph_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let graph_addr = graph_listener.local_addr().unwrap();
    let sent_calls: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let sent_clone = Arc::clone(&sent_calls);

    let graph_server = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = graph_listener.accept().await else {
                break;
            };
            let sent_clone = Arc::clone(&sent_clone);
            tokio::spawn(async move {
                let Some((_method, path, headers, body)) = read_http_request(&mut stream).await
                else {
                    return;
                };
                assert_eq!(path, format!("/v27.0/{TEST_PHONE_NUMBER_ID}/messages"));
                assert!(headers.contains(&format!("Bearer {TEST_ACCESS_TOKEN}")));
                let payload: Value = serde_json::from_slice(&body).unwrap();
                sent_clone.lock().await.push(payload);
                let resp = json!({
                    "messaging_product": "whatsapp",
                    "contacts": [{"input": TEST_SENDER_PHONE, "wa_id": TEST_SENDER_PHONE}],
                    "messages": [{"id": "wamid.OUTBOUND_999", "message_status": "accepted"}]
                });
                write_http_json(&mut stream, "200 OK", &resp.to_string()).await;
            });
        }
    });

    // Reserve an unused loopback port for the plugin's signed ingress seam.
    let probe = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ingress_addr = probe.local_addr().unwrap();
    drop(probe);

    let bin = env!("CARGO_BIN_EXE_emo-plugin-whatsapp");
    let mut child = Command::new(bin)
        .env("EMO_WHATSAPP_ACCESS_TOKEN", TEST_ACCESS_TOKEN)
        .env("EMO_WHATSAPP_PHONE_NUMBER_ID", TEST_PHONE_NUMBER_ID)
        .env("EMO_WHATSAPP_APP_SECRET", TEST_APP_SECRET)
        .env("EMO_WHATSAPP_VERIFY_TOKEN", TEST_VERIFY_TOKEN)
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
            ..
        } => {
            assert_eq!(protocol_version, PROTOCOL_VERSION);
            assert_eq!(plugin_id, "whatsapp");
            assert_eq!(channel_id, "whatsapp");
            assert_eq!(display_name, "WhatsApp");
        }
        other => panic!("expected Hello, got {other:?}"),
    }

    // 2. Connect with loopback ingress + loopback Graph API mock
    send_frame(
        &mut stdin,
        &HostToPlugin::Connect {
            channel_id: "whatsapp".into(),
            config: json!({
                "api_base": format!("http://{graph_addr}"),
                "ingress_addr": ingress_addr.to_string(),
                "max_retry_attempts": 3,
                "initial_backoff_ms": 10
            }),
        },
    )
    .await;
    match recv_frame(&mut stdout).await {
        PluginToHost::Status { connected, .. } => assert!(connected),
        other => panic!("expected connected Status, got {other:?}"),
    }

    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    // 2a. GET challenge verification on loopback ingress
    let verify_resp = client
        .get(format!(
            "http://{ingress_addr}/webhook?hub.mode=subscribe&hub.verify_token={TEST_VERIFY_TOKEN}&hub.challenge=CHAL123"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(verify_resp.status().as_u16(), 200);
    assert_eq!(verify_resp.text().await.unwrap(), "CHAL123");

    // 2b. Unsigned POST must fail closed (401)
    let inbound_payload = json!({
        "object": "whatsapp_business_account",
        "entry": [{
            "changes": [{
                "field": "messages",
                "value": {
                    "messaging_product": "whatsapp",
                    "metadata": {"phone_number_id": TEST_PHONE_NUMBER_ID},
                    "messages": [{
                        "id": "wamid.INBOUND_42",
                        "from": TEST_SENDER_PHONE,
                        "timestamp": now_secs().to_string(),
                        "type": "text",
                        "text": {"body": "hello via signed whatsapp ingress"}
                    }]
                }
            }]
        }]
    });
    let body_bytes = serde_json::to_vec(&inbound_payload).unwrap();
    let bad_resp = client
        .post(format!("http://{ingress_addr}/webhook"))
        .header("x-hub-signature-256", "sha256=deadbeef")
        .body(body_bytes.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(bad_resp.status().as_u16(), 401);

    // 2c. Validly signed POST emits PluginToHost::Inbound with opaque contact ref
    let sig = sign_payload(TEST_APP_SECRET.as_bytes(), &body_bytes);
    let ok_resp = client
        .post(format!("http://{ingress_addr}/webhook"))
        .header("x-hub-signature-256", sig)
        .body(body_bytes)
        .send()
        .await
        .unwrap();
    assert_eq!(ok_resp.status().as_u16(), 200);

    let opaque_conv_id = match recv_frame(&mut stdout).await {
        PluginToHost::Inbound { envelope, text } => {
            envelope.validate().unwrap();
            assert_eq!(envelope.source, "whatsapp");
            assert!(envelope.conversation_id.starts_with("contact:"));
            assert!(!envelope.conversation_id.contains(TEST_SENDER_PHONE));
            assert!(envelope.sender_hash.starts_with("sha256:"));
            assert!(!envelope.sender_hash.contains(TEST_SENDER_PHONE));
            assert_eq!(envelope.message_id, "wamid.INBOUND_42");
            assert_eq!(text, "hello via signed whatsapp ingress");
            envelope.conversation_id
        }
        other => panic!("expected Inbound, got {other:?}"),
    };

    // 3. Status query
    send_frame(
        &mut stdin,
        &HostToPlugin::Status {
            request_id: "st-1".into(),
        },
    )
    .await;
    assert!(matches!(
        recv_frame(&mut stdout).await,
        PluginToHost::Status {
            request_id: Some(ref id),
            connected: true,
            ..
        } if id == "st-1"
    ));

    // 4. Send reply to opaque contact ref -> resolves internally to TEST_SENDER_PHONE
    send_frame(
        &mut stdin,
        &HostToPlugin::Send {
            request_id: "send-1".into(),
            conversation_id: opaque_conv_id,
            text: "whatsapp reply from emo".into(),
            reply_to: Some("wamid.INBOUND_42".into()),
        },
    )
    .await;
    match recv_frame(&mut stdout).await {
        PluginToHost::SendResult {
            request_id,
            ok,
            message_id,
            error,
            ..
        } => {
            assert_eq!(request_id, "send-1");
            assert!(ok, "send failed: {error:?}");
            assert_eq!(message_id.as_deref(), Some("wamid.OUTBOUND_999"));
        }
        other => panic!("expected SendResult, got {other:?}"),
    }

    let calls = sent_calls.lock().await;
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["to"], json!(TEST_SENDER_PHONE));
    assert_eq!(calls[0]["text"]["body"], json!("whatsapp reply from emo"));
    assert_eq!(calls[0]["context"]["message_id"], json!("wamid.INBOUND_42"));

    // 5. Shutdown cleanly
    send_frame(&mut stdin, &HostToPlugin::Shutdown { reason: None }).await;
    assert_eq!(
        recv_frame(&mut stdout).await,
        PluginToHost::Shutdown { ok: true }
    );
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
    assert!(!stderr_str.contains(TEST_ACCESS_TOKEN));
    assert!(!stderr_str.contains(TEST_APP_SECRET));
    assert!(!stderr_str.contains(TEST_SENDER_PHONE));
    assert!(!stderr_str.contains("hello via signed whatsapp ingress"));

    graph_server.abort();
}

#[tokio::test]
async fn bounded_retry_budget_stops_on_persistent_503_without_leaking_secrets() {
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
                    r#"{{"error":{{"message":"LEAK_CANARY {TEST_ACCESS_TOKEN} {TEST_SENDER_PHONE}"}}}}"#
                );
                write_http_json(&mut stream, "503 Service Unavailable", &body).await;
            });
        }
    });

    let bin = env!("CARGO_BIN_EXE_emo-plugin-whatsapp");
    let mut child = Command::new(bin)
        .env("EMO_WHATSAPP_ACCESS_TOKEN", TEST_ACCESS_TOKEN)
        .env("EMO_WHATSAPP_PHONE_NUMBER_ID", TEST_PHONE_NUMBER_ID)
        .env("EMO_WHATSAPP_APP_SECRET", TEST_APP_SECRET)
        .env(
            "EMO_WHATSAPP_ALLOWED_RECIPIENTS",
            format!("phone:{TEST_SENDER_PHONE}"),
        )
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
            channel_id: "whatsapp".into(),
            config: json!({
                "api_base": format!("http://{addr}"),
                "max_retry_attempts": 3,
                "initial_backoff_ms": 10,
                "max_backoff_ms": 20
            }),
        },
    )
    .await;
    let _ = recv_frame(&mut stdout).await;

    send_frame(
        &mut stdin,
        &HostToPlugin::Send {
            request_id: "retry-1".into(),
            conversation_id: format!("phone:{TEST_SENDER_PHONE}"),
            text: "test bounded retry".into(),
            reply_to: None,
        },
    )
    .await;

    match recv_frame(&mut stdout).await {
        PluginToHost::SendResult {
            request_id,
            ok,
            error,
            ..
        } => {
            assert_eq!(request_id, "retry-1");
            assert!(!ok);
            let err = error.unwrap();
            assert!(!err.contains("LEAK_CANARY"));
            assert!(!err.contains(TEST_ACCESS_TOKEN));
            assert!(!err.contains(TEST_SENDER_PHONE));
        }
        other => panic!("expected failed SendResult, got {other:?}"),
    }
    assert_eq!(attempts.load(Ordering::SeqCst), 3);

    send_frame(&mut stdin, &HostToPlugin::Shutdown { reason: None }).await;
    assert_eq!(
        recv_frame(&mut stdout).await,
        PluginToHost::Shutdown { ok: true }
    );
    let _ = child.wait().await;
    server.abort();
}
