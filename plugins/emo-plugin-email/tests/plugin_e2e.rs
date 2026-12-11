use std::io::Cursor;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use emo_proto::{HostToPlugin, PROTOCOL_VERSION, PluginManifest, PluginToHost};
use rcgen::generate_simple_self_signed;
use rustls::ServerConfig;
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::process::Command;
use tokio::sync::Mutex;
use tokio_rustls::TlsAcceptor;

const TEST_ADDRESS: &str = "agent.user@gmail.com";
const TEST_CREDENTIAL: &str = "EMAIL_APP_PASSWORD_CANARY_987";

fn make_loopback_tls() -> (String, TlsAcceptor) {
    let cert = generate_simple_self_signed(vec!["localhost".into(), "127.0.0.1".into()]).unwrap();
    let cert_pem = cert.cert.pem();
    let key_pem = cert.key_pair.serialize_pem();

    let certs: Vec<_> = rustls_pemfile::certs(&mut Cursor::new(cert_pem.as_bytes()))
        .map(|r| r.unwrap())
        .collect();
    let key = rustls_pemfile::private_key(&mut Cursor::new(key_pem.as_bytes()))
        .unwrap()
        .unwrap();

    let server_cfg = ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(certs, key)
    .unwrap();

    (cert_pem, TlsAcceptor::from(Arc::new(server_cfg)))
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
    assert!(!line.contains(TEST_CREDENTIAL), "email credential leaked!");
    serde_json::from_str(line.trim()).unwrap()
}

#[test]
fn manifest_validates_against_plugin_contract() {
    let raw = include_str!("../plugin.json");
    let manifest: PluginManifest = serde_json::from_str(raw).unwrap();
    manifest.validate().unwrap();
    assert_eq!(manifest.id, "email");
    assert_eq!(manifest.channel_id, "email");
    assert_eq!(manifest.display_name, "邮件");
    assert_eq!(manifest.protocol_version, PROTOCOL_VERSION);
    assert!(manifest.required_env.is_empty());
    assert!(
        manifest
            .optional_env
            .contains(&"EMO_EMAIL_ADDRESS".to_owned())
    );
    assert!(
        manifest
            .optional_env
            .contains(&"EMO_EMAIL_CREDENTIAL".to_owned())
    );
    for cap in [
        "receive_text",
        "send_text",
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
            "folder_list",
            "message_mark_read",
            "message_archive",
            "locate_target"
        ]
    );
    assert!(!manifest.actions[0].requires_approval);
    assert!(manifest.actions[1].requires_approval);
    assert!(manifest.actions[2].requires_approval);
    assert!(!manifest.actions[3].requires_approval);
}

#[tokio::test]
async fn full_tls_imap_inbound_and_starttls_smtp_outbound_lifecycle() {
    let (ca_pem, acceptor) = make_loopback_tls();

    // 1. Mock Implicit-TLS IMAP server on loopback
    let imap_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let imap_addr = imap_listener.local_addr().unwrap();
    let imap_acceptor = acceptor.clone();

    let raw_email = concat!(
        "From: Alice <alice@example.com>\r\n",
        "To: agent.user@gmail.com\r\n",
        "Subject: Weekly Sync\r\n",
        "Message-ID: <orig-100@example.com>\r\n",
        "Content-Type: text/plain; charset=utf-8\r\n",
        "\r\n",
        "Hello via TLS IMAP!"
    );

    let imap_server = tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = imap_listener.accept().await else {
                break;
            };
            let acceptor = imap_acceptor.clone();
            tokio::spawn(async move {
                let Ok(tls) = acceptor.accept(tcp).await else {
                    return;
                };
                let mut reader = BufReader::new(tls);
                let _ = reader
                    .get_mut()
                    .write_all(b"* OK Mock IMAP4rev1 Ready\r\n")
                    .await;
                let mut line = String::new();
                loop {
                    line.clear();
                    let Ok(n) = reader.read_line(&mut line).await else {
                        break;
                    };
                    if n == 0 {
                        break;
                    }
                    let trimmed = line.trim();
                    let mut parts = trimmed.splitn(2, ' ');
                    let tag = parts.next().unwrap_or("A000");
                    let cmd = parts.next().unwrap_or("");
                    if cmd.starts_with("LOGIN ") {
                        let _ = reader
                            .get_mut()
                            .write_all(format!("{tag} OK LOGIN completed\r\n").as_bytes())
                            .await;
                    } else if cmd.starts_with("EXAMINE ") {
                        let resp = format!(
                            "* OK [UIDVALIDITY 42] UIDs valid\r\n* OK [UIDNEXT 11] Predicted next UID\r\n{tag} OK [READ-ONLY] EXAMINE completed\r\n"
                        );
                        let _ = reader.get_mut().write_all(resp.as_bytes()).await;
                    } else if cmd.starts_with("UID SEARCH ") {
                        let resp = format!("* SEARCH 10\r\n{tag} OK SEARCH completed\r\n");
                        let _ = reader.get_mut().write_all(resp.as_bytes()).await;
                    } else if cmd.starts_with("UID FETCH 10 ") {
                        let resp = format!(
                            "* 1 FETCH (UID 10 BODY[] {{{}}}\r\n{raw_email})\r\n{tag} OK FETCH completed\r\n",
                            raw_email.len()
                        );
                        let _ = reader.get_mut().write_all(resp.as_bytes()).await;
                    } else if cmd.starts_with("LOGOUT") {
                        let _ = reader
                            .get_mut()
                            .write_all(format!("* BYE\r\n{tag} OK LOGOUT\r\n").as_bytes())
                            .await;
                        break;
                    } else {
                        let _ = reader
                            .get_mut()
                            .write_all(format!("{tag} BAD unknown\r\n").as_bytes())
                            .await;
                    }
                    let _ = reader.get_mut().flush().await;
                }
            });
        }
    });

    // 2. Mock STARTTLS SMTP server on loopback
    let smtp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let smtp_addr = smtp_listener.local_addr().unwrap();
    let smtp_acceptor = acceptor.clone();
    let captured_smtp: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_clone = Arc::clone(&captured_smtp);

    let smtp_server = tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = smtp_listener.accept().await else {
                break;
            };
            let acceptor = smtp_acceptor.clone();
            let captured_clone = Arc::clone(&captured_clone);
            tokio::spawn(async move {
                let mut plain = BufReader::new(tcp);
                let _ = plain.get_mut().write_all(b"220 mock.smtp ESMTP\r\n").await;
                let mut line = String::new();
                // Pre-STARTTLS EHLO + STARTTLS
                let _ = plain.read_line(&mut line).await;
                let _ = plain
                    .get_mut()
                    .write_all(b"250-mock.smtp\r\n250 STARTTLS\r\n")
                    .await;
                line.clear();
                let _ = plain.read_line(&mut line).await;
                assert!(line.trim().eq_ignore_ascii_case("STARTTLS"));
                let _ = plain.get_mut().write_all(b"220 Ready for TLS\r\n").await;
                let _ = plain.get_mut().flush().await;

                let tcp = plain.into_inner();
                let Ok(tls) = acceptor.accept(tcp).await else {
                    return;
                };
                let mut reader = BufReader::new(tls);
                let mut rcpt = String::new();
                let mut data_buf = String::new();
                let mut in_data = false;

                loop {
                    line.clear();
                    let Ok(n) = reader.read_line(&mut line).await else {
                        break;
                    };
                    if n == 0 {
                        break;
                    }
                    if in_data {
                        if line == ".\r\n" || line == ".\n" {
                            in_data = false;
                            captured_clone
                                .lock()
                                .await
                                .push((rcpt.clone(), data_buf.clone()));
                            let _ = reader.get_mut().write_all(b"250 Queued\r\n").await;
                        } else {
                            data_buf.push_str(&line);
                        }
                    } else {
                        let cmd = line.trim();
                        if cmd.starts_with("EHLO ") {
                            let _ = reader
                                .get_mut()
                                .write_all(b"250-mock.smtp\r\n250 AUTH PLAIN\r\n")
                                .await;
                        } else if cmd.starts_with("AUTH PLAIN ") {
                            let _ = reader.get_mut().write_all(b"235 Auth OK\r\n").await;
                        } else if cmd.starts_with("MAIL FROM:") {
                            let _ = reader.get_mut().write_all(b"250 OK\r\n").await;
                        } else if cmd.starts_with("RCPT TO:") {
                            rcpt = cmd.to_owned();
                            let _ = reader.get_mut().write_all(b"250 OK\r\n").await;
                        } else if cmd == "DATA" {
                            in_data = true;
                            let _ = reader
                                .get_mut()
                                .write_all(b"354 Start mail input\r\n")
                                .await;
                        } else if cmd == "QUIT" {
                            let _ = reader.get_mut().write_all(b"221 Bye\r\n").await;
                            break;
                        }
                    }
                    let _ = reader.get_mut().flush().await;
                }
            });
        }
    });

    let isolated_dir =
        std::env::temp_dir().join(format!("emo-plugin-email-zero-disk-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&isolated_dir);
    std::fs::create_dir_all(&isolated_dir).unwrap();

    let bin = env!("CARGO_BIN_EXE_emo-plugin-email");
    let mut child = Command::new(bin)
        .env("HOME", &isolated_dir)
        .env("TMPDIR", &isolated_dir)
        .env("EMO_EMAIL_ADDRESS", TEST_ADDRESS)
        .env("EMO_EMAIL_CREDENTIAL", TEST_CREDENTIAL)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();

    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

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
            assert_eq!(plugin_id, "email");
            assert_eq!(channel_id, "email");
            assert_eq!(display_name, "邮件");
        }
        other => panic!("expected Hello, got {other:?}"),
    }

    // 2. Connect to loopback TLS IMAP + STARTTLS SMTP mocks
    send_frame(
        &mut stdin,
        &HostToPlugin::Connect {
            channel_id: "email".into(),
            config: json!({
                "imap_host": "127.0.0.1",
                "imap_port": imap_addr.port(),
                "imap_security": "implicit_tls",
                "smtp_host": "127.0.0.1",
                "smtp_port": smtp_addr.port(),
                "smtp_security": "starttls",
                "test_ca_pem": ca_pem,
                "initial_uid": 1,
                "poll_ms": 200
            }),
        },
    )
    .await;

    let mut saw_connected = false;
    let mut thread_conv_id = None;
    for _ in 0..4 {
        match recv_frame(&mut stdout).await {
            PluginToHost::Status { connected, .. } if connected => saw_connected = true,
            PluginToHost::Inbound { envelope, text } => {
                envelope.validate().unwrap();
                assert_eq!(envelope.source, "email");
                assert!(envelope.conversation_id.starts_with("thread:"));
                assert_eq!(envelope.message_id, "orig-100@example.com");
                assert!(envelope.sender_hash.starts_with("sha256:"));
                assert!(!envelope.sender_hash.contains("alice@example.com"));
                assert_eq!(text, "Hello via TLS IMAP!");
                thread_conv_id = Some(envelope.conversation_id);
            }
            _ => {}
        }
        if saw_connected && thread_conv_id.is_some() {
            break;
        }
    }
    assert!(saw_connected);
    let thread_conv_id = thread_conv_id.expect("expected inbound email");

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

    // 4. Reply on thread:<id> -> SMTP STARTTLS sends threaded reply to alice@example.com
    send_frame(
        &mut stdin,
        &HostToPlugin::Send {
            request_id: "send-1".into(),
            conversation_id: thread_conv_id,
            text: "Reply from emo over STARTTLS".into(),
            reply_to: None,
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
            assert!(ok, "SMTP send failed: {error:?}");
            assert!(message_id.unwrap().contains("@gmail.com"));
        }
        other => panic!("expected SendResult, got {other:?}"),
    }

    let sent = captured_smtp.lock().await;
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].0, "RCPT TO:<alice@example.com>");
    assert!(sent[0].1.contains("Subject: Re: Weekly Sync"));
    assert!(sent[0].1.contains("In-Reply-To: <orig-100@example.com>"));
    assert!(sent[0].1.contains("Reply from emo over STARTTLS"));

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

    imap_server.abort();
    smtp_server.abort();

    // Prove zero message body / state disk persistence.
    let entries: Vec<_> = std::fs::read_dir(&isolated_dir).unwrap().collect();
    assert!(
        entries.is_empty(),
        "email plugin wrote unexpected files to disk: {entries:?}"
    );
    let _ = std::fs::remove_dir_all(&isolated_dir);
}

#[tokio::test]
async fn bounded_reconnect_budget_exhausts_when_imap_unreachable() {
    let (ca_pem, _) = make_loopback_tls();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_clone = Arc::clone(&attempts);

    // Immediately drop every TCP connection so TLS handshake fails cleanly.
    let server = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            attempts_clone.fetch_add(1, Ordering::SeqCst);
            drop(stream);
        }
    });

    let isolated_dir = std::env::temp_dir().join(format!(
        "emo-plugin-email-reconnect-zero-disk-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&isolated_dir);
    std::fs::create_dir_all(&isolated_dir).unwrap();

    let bin = env!("CARGO_BIN_EXE_emo-plugin-email");
    let mut child = Command::new(bin)
        .env("HOME", &isolated_dir)
        .env("TMPDIR", &isolated_dir)
        .env("EMO_EMAIL_ADDRESS", TEST_ADDRESS)
        .env("EMO_EMAIL_CREDENTIAL", TEST_CREDENTIAL)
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
            channel_id: "email".into(),
            config: json!({
                "imap_host": "127.0.0.1",
                "imap_port": addr.port(),
                "imap_security": "implicit_tls",
                "smtp_host": "127.0.0.1",
                "smtp_port": addr.port(),
                "smtp_security": "implicit_tls",
                "test_ca_pem": ca_pem,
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
                    assert!(!d.contains(TEST_CREDENTIAL));
                    assert!(!d.contains(TEST_ADDRESS));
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
    let entries: Vec<_> = std::fs::read_dir(&isolated_dir).unwrap().collect();
    assert!(entries.is_empty());
    let _ = std::fs::remove_dir_all(&isolated_dir);
}

#[tokio::test]
async fn email_plugin_generic_auth_discovers_provider_and_completes_secrets() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_emo-plugin-email"))
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn email plugin");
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
    match recv_frame(&mut stdout).await {
        PluginToHost::Hello { capabilities, .. } => {
            assert!(capabilities.iter().any(|c| c == "auth_discover"));
        }
        other => panic!("expected Hello, got {other:?}"),
    }

    // Step 1: start with address only -> auto-discovers Gmail and asks for credential.
    send_frame(
        &mut stdin,
        &HostToPlugin::AuthStart {
            request_id: "em_1".into(),
            params: serde_json::json!({ "address": "alice@gmail.com" }),
        },
    )
    .await;
    let sid = match recv_frame(&mut stdout).await {
        PluginToHost::AuthChallenge {
            session_id,
            fields,
            detail,
            ..
        } => {
            assert_eq!(fields.len(), 1);
            assert_eq!(fields[0].key, "credential");
            assert!(fields[0].secret);
            assert!(detail.unwrap().contains("imap.gmail.com"));
            session_id
        }
        other => panic!("expected AuthChallenge, got {other:?}"),
    };

    // Step 2: submit credential -> returns complete secrets with auto-discovered IMAP/SMTP.
    send_frame(
        &mut stdin,
        &HostToPlugin::AuthPoll {
            request_id: "em_2".into(),
            session_id: sid,
            params: serde_json::json!({ "credential": "APP_PASS_XYZ_999" }),
        },
    )
    .await;
    match recv_frame(&mut stdout).await {
        PluginToHost::AuthComplete { secrets, .. } => {
            assert_eq!(
                secrets.get("EMO_EMAIL_ADDRESS").map(String::as_str),
                Some("alice@gmail.com")
            );
            assert_eq!(
                secrets.get("EMO_EMAIL_CREDENTIAL").map(String::as_str),
                Some("APP_PASS_XYZ_999")
            );
            assert_eq!(
                secrets.get("EMO_EMAIL_PROVIDER").map(String::as_str),
                Some("gmail")
            );
            assert_eq!(
                secrets.get("EMO_EMAIL_IMAP_HOST").map(String::as_str),
                Some("imap.gmail.com")
            );
            assert_eq!(
                secrets.get("EMO_EMAIL_IMAP_PORT").map(String::as_str),
                Some("993")
            );
            assert_eq!(
                secrets.get("EMO_EMAIL_SMTP_HOST").map(String::as_str),
                Some("smtp.gmail.com")
            );
            assert_eq!(
                secrets.get("EMO_EMAIL_SMTP_PORT").map(String::as_str),
                Some("465")
            );
        }
        other => panic!("expected AuthComplete, got {other:?}"),
    }

    send_frame(&mut stdin, &HostToPlugin::Shutdown { reason: None }).await;
    assert_eq!(
        recv_frame(&mut stdout).await,
        PluginToHost::Shutdown { ok: true }
    );
    let _ = child.wait().await;
}

#[test]
fn discovers_enterprise_mail_providers_and_mx_srv_records() {
    use emo_plugin_email::{
        ProviderId, SecurityMode, discover_email, infer_provider_from_mx_records,
        parse_srv_endpoint,
    };

    assert_eq!(
        discover_email("alice@feishu.cn", None).unwrap().provider,
        ProviderId::FeishuMail
    );
    assert_eq!(
        discover_email("ops@qiye.aliyun.com", None)
            .unwrap()
            .provider,
        ProviderId::AliyunEnterprise
    );
    assert_eq!(
        discover_email("bob@yeah.net", None).unwrap().provider,
        ProviderId::NeteaseYeah
    );
    assert_eq!(
        infer_provider_from_mx_records(&["mx1.feishu.cn."]),
        Some(ProviderId::FeishuMail)
    );
    assert_eq!(
        infer_provider_from_mx_records(&["mxbiz1.qq.com."]),
        Some(ProviderId::TencentExmail)
    );
    assert_eq!(
        infer_provider_from_mx_records(&["mxn.mxhichina.com."]),
        Some(ProviderId::AliyunEnterprise)
    );
    assert_eq!(
        infer_provider_from_mx_records(&["hzmx01.mxmail.netease.com", "mx.qiye.163.com"]),
        Some(ProviderId::NeteaseEnterprise)
    );
    let srv = parse_srv_endpoint("0 1 993 imap.corp.example.", SecurityMode::ImplicitTls).unwrap();
    assert_eq!(srv.host, "imap.corp.example");
    assert_eq!(srv.port, 993);
}

#[tokio::test]
async fn imap_idle_push_pull_capabilities_multi_cc_send_and_actions() {
    let (ca_pem, acceptor) = make_loopback_tls();
    let imap_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let imap_addr = imap_listener.local_addr().unwrap();
    let imap_acceptor = acceptor.clone();

    let marked_read = Arc::new(AtomicUsize::new(0));
    let archived = Arc::new(AtomicUsize::new(0));
    let idle_entered = Arc::new(AtomicUsize::new(0));
    let mr = Arc::clone(&marked_read);
    let ar = Arc::clone(&archived);
    let ie = Arc::clone(&idle_entered);

    let msg_1 = concat!(
        "From: Alice <alice@example.com>\r\n",
        "To: agent.user@gmail.com, bob@example.com\r\n",
        "Cc: carol@example.com\r\n",
        "Subject: Q4 Launch\r\n",
        "Message-ID: <m1@example.com>\r\n",
        "Content-Type: text/plain; charset=utf-8\r\n",
        "\r\n",
        "First message in mailbox"
    );
    let msg_2 = concat!(
        "From: Bob <bob@example.com>\r\n",
        "To: agent.user@gmail.com\r\n",
        "Subject: Re: Q4 Launch\r\n",
        "Message-ID: <m2@example.com>\r\n",
        "In-Reply-To: <m1@example.com>\r\n",
        "Content-Type: text/plain; charset=utf-8\r\n",
        "\r\n",
        "Pushed live via IMAP IDLE!"
    );

    let imap_server = tokio::spawn(async move {
        let idle_pushed = Arc::new(AtomicUsize::new(0));
        loop {
            let Ok((tcp, _)) = imap_listener.accept().await else {
                break;
            };
            let acceptor = imap_acceptor.clone();
            let mr = Arc::clone(&mr);
            let ar = Arc::clone(&ar);
            let ie = Arc::clone(&ie);
            let pushed = Arc::clone(&idle_pushed);
            tokio::spawn(async move {
                let Ok(tls) = acceptor.accept(tcp).await else {
                    return;
                };
                let mut reader = BufReader::new(tls);
                let _ = reader.get_mut().write_all(b"* OK Mock IDLE IMAP\r\n").await;
                let mut line = String::new();
                loop {
                    line.clear();
                    let Ok(n) = reader.read_line(&mut line).await else {
                        break;
                    };
                    if n == 0 {
                        break;
                    }
                    let trimmed = line.trim();
                    let mut parts = trimmed.splitn(2, ' ');
                    let tag = parts.next().unwrap_or("A000");
                    let cmd = parts.next().unwrap_or("");
                    if cmd.starts_with("LOGIN ") {
                        let _ = reader
                            .get_mut()
                            .write_all(format!("{tag} OK LOGIN\r\n").as_bytes())
                            .await;
                    } else if cmd == "CAPABILITY" {
                        let _ = reader
                            .get_mut()
                            .write_all(
                                format!("* CAPABILITY IMAP4rev1 IDLE\r\n{tag} OK CAPABILITY\r\n")
                                    .as_bytes(),
                            )
                            .await;
                    } else if cmd.starts_with("EXAMINE ") || cmd.starts_with("SELECT ") {
                        let _ = reader
                            .get_mut()
                            .write_all(
                                format!(
                                    "* OK [UIDVALIDITY 7] ok\r\n* OK [UIDNEXT 2] ok\r\n{tag} OK SELECT\r\n"
                                )
                                .as_bytes(),
                            )
                            .await;
                    } else if cmd == "IDLE" {
                        ie.fetch_add(1, Ordering::SeqCst);
                        let _ = reader.get_mut().write_all(b"+ idling\r\n").await;
                        if pushed.fetch_add(1, Ordering::SeqCst) == 0 {
                            let _ = reader.get_mut().write_all(b"* 2 EXISTS\r\n").await;
                        }
                        let mut done_line = String::new();
                        let _ = reader.read_line(&mut done_line).await; // DONE
                        let _ = reader
                            .get_mut()
                            .write_all(format!("{tag} OK IDLE terminated\r\n").as_bytes())
                            .await;
                    } else if cmd == "UID SEARCH ALL" {
                        let _ = reader
                            .get_mut()
                            .write_all(format!("* SEARCH 1 2\r\n{tag} OK SEARCH\r\n").as_bytes())
                            .await;
                    } else if cmd.starts_with("UID SEARCH UID ") {
                        let has_2 = pushed.load(Ordering::SeqCst) > 0;
                        let uids = if has_2 && cmd.contains("2:") {
                            "2"
                        } else if cmd.contains("1:") {
                            "1"
                        } else {
                            ""
                        };
                        let resp = if uids.is_empty() {
                            format!("* SEARCH\r\n{tag} OK SEARCH\r\n")
                        } else {
                            format!("* SEARCH {uids}\r\n{tag} OK SEARCH\r\n")
                        };
                        let _ = reader.get_mut().write_all(resp.as_bytes()).await;
                    } else if cmd.starts_with("UID FETCH 1 ") {
                        let resp = format!(
                            "* 1 FETCH (UID 1 FLAGS () BODY[] {{{}}}\r\n{msg_1})\r\n{tag} OK FETCH\r\n",
                            msg_1.len()
                        );
                        let _ = reader.get_mut().write_all(resp.as_bytes()).await;
                    } else if cmd.starts_with("UID FETCH 2 ") {
                        let resp = format!(
                            "* 2 FETCH (UID 2 FLAGS () BODY[] {{{}}}\r\n{msg_2})\r\n{tag} OK FETCH\r\n",
                            msg_2.len()
                        );
                        let _ = reader.get_mut().write_all(resp.as_bytes()).await;
                    } else if cmd.starts_with("LIST ") {
                        let resp = format!(
                            "* LIST (\\HasNoChildren) \"/\" \"INBOX\"\r\n* LIST (\\Archive) \"/\" \"Archive\"\r\n{tag} OK LIST\r\n"
                        );
                        let _ = reader.get_mut().write_all(resp.as_bytes()).await;
                    } else if cmd.starts_with("UID STORE ") && cmd.contains("\\Seen") {
                        mr.fetch_add(1, Ordering::SeqCst);
                        let _ = reader
                            .get_mut()
                            .write_all(format!("{tag} OK STORE\r\n").as_bytes())
                            .await;
                    } else if cmd.starts_with("UID COPY ") {
                        ar.fetch_add(1, Ordering::SeqCst);
                        let _ = reader
                            .get_mut()
                            .write_all(format!("{tag} OK COPY\r\n").as_bytes())
                            .await;
                    } else if cmd.starts_with("UID STORE ") || cmd == "EXPUNGE" {
                        let _ = reader
                            .get_mut()
                            .write_all(format!("{tag} OK DONE\r\n").as_bytes())
                            .await;
                    } else if cmd.starts_with("LOGOUT") {
                        let _ = reader
                            .get_mut()
                            .write_all(format!("* BYE\r\n{tag} OK LOGOUT\r\n").as_bytes())
                            .await;
                        break;
                    } else {
                        let _ = reader
                            .get_mut()
                            .write_all(format!("{tag} BAD unknown\r\n").as_bytes())
                            .await;
                    }
                }
            });
        }
    });

    // Mock Implicit-TLS SMTP server capturing multi-recipient RCPT TO + CC header
    let smtp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let smtp_addr = smtp_listener.local_addr().unwrap();
    let smtp_acceptor = acceptor.clone();
    let smtp_rcpts = Arc::new(Mutex::new(Vec::<String>::new()));
    let smtp_rcpts_srv = Arc::clone(&smtp_rcpts);
    let smtp_server = tokio::spawn(async move {
        if let Ok((tcp, _)) = smtp_listener.accept().await
            && let Ok(tls) = smtp_acceptor.accept(tcp).await
        {
            let mut reader = BufReader::new(tls);
            let _ = reader.get_mut().write_all(b"220 mock-smtp\r\n").await;
            let mut line = String::new();
            let mut in_data = false;
            loop {
                line.clear();
                let Ok(n) = reader.read_line(&mut line).await else {
                    break;
                };
                if n == 0 {
                    break;
                }
                let t = line.trim();
                if in_data {
                    if t == "." {
                        in_data = false;
                        let _ = reader.get_mut().write_all(b"250 Queued\r\n").await;
                    }
                } else if t.starts_with("EHLO") || t.starts_with("MAIL FROM") {
                    let _ = reader.get_mut().write_all(b"250 OK\r\n").await;
                } else if t.starts_with("AUTH ") {
                    let _ = reader.get_mut().write_all(b"235 OK\r\n").await;
                } else if t.starts_with("RCPT TO:") {
                    smtp_rcpts_srv.lock().await.push(t.to_owned());
                    let _ = reader.get_mut().write_all(b"250 OK\r\n").await;
                } else if t == "DATA" {
                    in_data = true;
                    let _ = reader.get_mut().write_all(b"354 Go\r\n").await;
                } else if t == "QUIT" {
                    let _ = reader.get_mut().write_all(b"221 Bye\r\n").await;
                    break;
                }
            }
        }
    });

    let mut child = Command::new(env!("CARGO_BIN_EXE_emo-plugin-email"))
        .env("EMO_EMAIL_ADDRESS", TEST_ADDRESS)
        .env("EMO_EMAIL_CREDENTIAL", TEST_CREDENTIAL)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    // Zero-perception local reuse AuthStart test
    send_frame(
        &mut stdin,
        &HostToPlugin::AuthStart {
            request_id: "loc-1".into(),
            params: json!({ "local_mail_detected": "apple_mail" }),
        },
    )
    .await;
    match recv_frame(&mut stdout).await {
        PluginToHost::AuthComplete {
            secrets, detail, ..
        } => {
            assert_eq!(
                secrets.get("EMO_EMAIL_MODE").map(String::as_str),
                Some("local_mail")
            );
            assert!(detail.unwrap().contains("zero re-login"));
        }
        other => panic!("expected local_mail AuthComplete, got {other:?}"),
    }

    // Connect IMAP IDLE + SMTP
    send_frame(
        &mut stdin,
        &HostToPlugin::Connect {
            channel_id: "email".into(),
            config: json!({
                "mode": "imap_smtp",
                "imap_host": "127.0.0.1",
                "imap_port": imap_addr.port(),
                "imap_security": "implicit_tls",
                "smtp_host": "127.0.0.1",
                "smtp_port": smtp_addr.port(),
                "smtp_security": "implicit_tls",
                "test_ca_pem": ca_pem,
                "initial_uid": 1,
                "poll_ms": 200
            }),
        },
    )
    .await;

    let mut thread_id = String::new();
    let mut saw_idle_msg = false;
    for _ in 0..8 {
        match recv_frame(&mut stdout).await {
            PluginToHost::Inbound { envelope, text } => {
                thread_id = envelope.conversation_id.clone();
                if text.contains("IMAP IDLE") {
                    saw_idle_msg = true;
                    break;
                }
            }
            PluginToHost::Status { .. } => {}
            other => panic!("unexpected frame: {other:?}"),
        }
    }
    assert!(saw_idle_msg, "expected live message pushed via IMAP IDLE");
    assert!(idle_entered.load(Ordering::SeqCst) >= 1);

    // ListContacts
    send_frame(
        &mut stdin,
        &HostToPlugin::ListContacts {
            request_id: "ct-1".into(),
            query: None,
            limit: Some(10),
        },
    )
    .await;
    match recv_frame(&mut stdout).await {
        PluginToHost::Contacts {
            contacts, error, ..
        } => {
            assert!(error.is_none());
            assert!(contacts.len() >= 2);
        }
        other => panic!("expected Contacts, got {other:?}"),
    }

    // ListConversations
    send_frame(
        &mut stdin,
        &HostToPlugin::ListConversations {
            request_id: "cv-1".into(),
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
            assert!(!conversations.is_empty());
        }
        other => panic!("expected Conversations, got {other:?}"),
    }

    // FetchMessages
    send_frame(
        &mut stdin,
        &HostToPlugin::FetchMessages {
            request_id: "fm-1".into(),
            conversation_id: thread_id.clone(),
            limit: Some(10),
        },
    )
    .await;
    match recv_frame(&mut stdout).await {
        PluginToHost::Messages {
            messages, error, ..
        } => {
            assert!(error.is_none());
            assert_eq!(messages.len(), 2);
            assert!(messages[0].envelope.validate().is_ok());
        }
        other => panic!("expected Messages, got {other:?}"),
    }

    // Send multi-recipient + CC
    send_frame(
        &mut stdin,
        &HostToPlugin::Send {
            request_id: "snd-1".into(),
            conversation_id: "mailto:alice@example.com,bob@example.com;cc=carol@example.com".into(),
            text: "Hello multi + cc!".into(),
            reply_to: None,
        },
    )
    .await;
    match recv_frame(&mut stdout).await {
        PluginToHost::SendResult { ok, .. } => assert!(ok),
        other => panic!("expected SendResult, got {other:?}"),
    }
    assert_eq!(smtp_rcpts.lock().await.len(), 3);

    // Extension actions: folder_list, message_mark_read (dotted alias), message_archive
    send_frame(
        &mut stdin,
        &HostToPlugin::InvokeAction {
            request_id: "a1".into(),
            action: "folder.list".into(),
            params: json!({}),
        },
    )
    .await;
    match recv_frame(&mut stdout).await {
        PluginToHost::ActionResult { ok, data, .. } => {
            assert!(ok);
            assert_eq!(data.unwrap()["folders"], json!(["Archive", "INBOX"]));
        }
        other => panic!("expected ActionResult, got {other:?}"),
    }

    send_frame(
        &mut stdin,
        &HostToPlugin::InvokeAction {
            request_id: "a2".into(),
            action: "message.mark_read".into(),
            params: json!({ "uid": 1 }),
        },
    )
    .await;
    assert!(matches!(
        recv_frame(&mut stdout).await,
        PluginToHost::ActionResult { ok: true, .. }
    ));
    assert_eq!(marked_read.load(Ordering::SeqCst), 1);

    send_frame(
        &mut stdin,
        &HostToPlugin::InvokeAction {
            request_id: "a3".into(),
            action: "message_archive".into(),
            params: json!({ "uid": 2, "archive_folder": "Archive" }),
        },
    )
    .await;
    assert!(matches!(
        recv_frame(&mut stdout).await,
        PluginToHost::ActionResult { ok: true, .. }
    ));
    assert_eq!(archived.load(Ordering::SeqCst), 1);

    send_frame(
        &mut stdin,
        &HostToPlugin::InvokeAction {
            request_id: "a4".into(),
            action: "locate_target".into(),
            params: json!({
                "target_kind": "conversation",
                "display_name": "Weekly Sync",
                "mock_window": { "x": 140.0, "y": 72.0, "width": 1180.0, "height": 780.0 }
            }),
        },
    )
    .await;
    match recv_frame(&mut stdout).await {
        PluginToHost::ActionResult { ok, data, .. } => {
            assert!(ok);
            let payload = data.expect("expected locate_target payload");
            assert_eq!(payload["located"], json!(true));
            assert_eq!(payload["precision"], json!("exact_message"));
            assert_eq!(payload["app"], json!("Mail"));
            assert_eq!(payload["rect"]["width"], json!(1180.0));
        }
        other => panic!("expected ActionResult for locate_target, got {other:?}"),
    }

    send_frame(&mut stdin, &HostToPlugin::Shutdown { reason: None }).await;
    let _ = recv_frame(&mut stdout).await;
    let _ = child.wait().await;
    imap_server.abort();
    smtp_server.abort();
}
