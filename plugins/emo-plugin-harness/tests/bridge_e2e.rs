#[cfg(unix)]
#[test]
fn bidirectional_bridge_over_unix_socket_end_to_end() {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;
    use std::process::{Command, Stdio};
    use std::sync::{Arc, Mutex};

    use emo_proto::{HostToPlugin, PluginToHost};
    use serde_json::{Value, json};

    let temp = tempfile::tempdir().unwrap();
    let sock_path = temp.path().join("codex-bridge.sock");
    let listener = UnixListener::bind(&sock_path).unwrap();

    let received_by_bridge = Arc::new(Mutex::new(Vec::<Value>::new()));
    let recv_clone = Arc::clone(&received_by_bridge);

    let bridge_thread = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut writer = stream.try_clone().unwrap();
        let mut reader = BufReader::new(stream);

        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let hello: Value = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(hello["type"], json!("hello"));
        assert_eq!(hello["channel_id"], json!("codex"));

        let bridge_hello = json!({
            "type": "hello",
            "harness": "codex",
            "model": "gpt-5.3-codex",
            "sessions": [{
                "session_id": "sess_codex_42",
                "title": "Codex · PR #42",
                "harness": "codex",
                "model": "gpt-5.3-codex",
                "kind": "direct"
            }]
        });
        writeln!(writer, "{bridge_hello}").unwrap();
        let inbound = json!({
            "type": "inbound",
            "conversation_id": "sess_codex_42",
            "sender": "codex",
            "text": "BRIDGE_INBOUND_CANARY_42",
            "message_id": "cx_msg_1"
        });
        writeln!(writer, "{inbound}").unwrap();
        writer.flush().unwrap();

        loop {
            line.clear();
            let n = reader.read_line(&mut line).unwrap_or(0);
            if n == 0 {
                break;
            }
            let frame: Value = serde_json::from_str(line.trim()).unwrap();
            recv_clone.lock().unwrap().push(frame.clone());
            match frame["type"].as_str() {
                Some("send") => {
                    let ack = json!({
                        "type": "send_ack",
                        "request_id": frame["request_id"],
                        "ok": true,
                        "message_id": "cx_out_1",
                        "timestamp_ms": 1700000001000i64
                    });
                    writeln!(writer, "{ack}").unwrap();
                    writer.flush().unwrap();
                }
                Some("action") => {
                    let res = json!({
                        "type": "action_result",
                        "request_id": frame["request_id"],
                        "ok": true,
                        "data": { "bridged_action": frame["action"], "ok": true }
                    });
                    writeln!(writer, "{res}").unwrap();
                    writer.flush().unwrap();
                }
                _ => {}
            }
        }
    });

    let bin = env!("CARGO_BIN_EXE_emo-plugin-harness");
    let mut child = Command::new(bin)
        .env("EMO_HARNESS_MODE", "bridge")
        .env("EMO_HARNESS_CHANNEL", "codex")
        .env("EMO_HARNESS_BRIDGE_SOCK", &sock_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    let send_host = |w: &mut std::process::ChildStdin, frame: &HostToPlugin| {
        let line = serde_json::to_string(frame).unwrap();
        writeln!(w, "{line}").unwrap();
        w.flush().unwrap();
    };
    let read_plugin = |r: &mut BufReader<std::process::ChildStdout>| -> PluginToHost {
        loop {
            let mut s = String::new();
            r.read_line(&mut s).unwrap();
            let frame: PluginToHost = serde_json::from_str(s.trim()).unwrap();
            if matches!(
                frame,
                PluginToHost::Status {
                    request_id: None,
                    ..
                }
            ) {
                continue;
            }
            return frame;
        }
    };

    send_host(
        &mut stdin,
        &HostToPlugin::Hello {
            protocol_version: 1,
            host_version: "0.2.0".into(),
        },
    );
    match read_plugin(&mut stdout) {
        PluginToHost::Hello {
            plugin_id,
            channel_id,
            actions,
            ..
        } => {
            assert_eq!(plugin_id, "codex");
            assert_eq!(channel_id, "codex");
            assert_eq!(actions.len(), 3);
        }
        other => panic!("expected Hello, got {other:?}"),
    }

    send_host(
        &mut stdin,
        &HostToPlugin::Connect {
            channel_id: "codex".into(),
            config: json!({}),
        },
    );

    let mut saw_inbound = false;
    for _ in 0..10 {
        match read_plugin(&mut stdout) {
            PluginToHost::Inbound { envelope, text } => {
                assert_eq!(envelope.source, "codex");
                assert_eq!(envelope.conversation_id, "sess_codex_42");
                assert_eq!(text, "BRIDGE_INBOUND_CANARY_42");
                saw_inbound = true;
                break;
            }
            PluginToHost::Status { .. } => continue,
            other => panic!("unexpected frame: {other:?}"),
        }
    }
    assert!(saw_inbound, "expected Inbound frame from Codex bridge");

    send_host(
        &mut stdin,
        &HostToPlugin::ListConversations {
            request_id: "r_conv".into(),
            limit: Some(10),
        },
    );
    match read_plugin(&mut stdout) {
        PluginToHost::Conversations { conversations, .. } => {
            assert_eq!(conversations.len(), 1);
            assert_eq!(conversations[0].conversation_id, "sess_codex_42");
        }
        other => panic!("expected Conversations, got {other:?}"),
    }

    send_host(
        &mut stdin,
        &HostToPlugin::ListContacts {
            request_id: "r_ct".into(),
            query: None,
            limit: Some(10),
        },
    );
    match read_plugin(&mut stdout) {
        PluginToHost::Contacts { contacts, .. } => {
            assert_eq!(contacts.len(), 1);
            assert_eq!(contacts[0].contact_id, "sess_codex_42");
        }
        other => panic!("expected Contacts, got {other:?}"),
    }

    send_host(
        &mut stdin,
        &HostToPlugin::FetchMessages {
            request_id: "r_hist".into(),
            conversation_id: "sess_codex_42".into(),
            limit: Some(10),
        },
    );
    match read_plugin(&mut stdout) {
        PluginToHost::Messages { messages, .. } => {
            assert_eq!(messages.len(), 1);
            assert_eq!(
                messages[0].text.as_deref(),
                Some("BRIDGE_INBOUND_CANARY_42")
            );
        }
        other => panic!("expected Messages, got {other:?}"),
    }

    send_host(
        &mut stdin,
        &HostToPlugin::Send {
            request_id: "r_send".into(),
            conversation_id: "sess_codex_42".into(),
            text: "HUMAN_REPLY_CANARY_99".into(),
            reply_to: None,
        },
    );
    match read_plugin(&mut stdout) {
        PluginToHost::SendResult { ok, message_id, .. } => {
            assert!(ok);
            assert_eq!(message_id.as_deref(), Some("cx_out_1"));
        }
        other => panic!("expected SendResult, got {other:?}"),
    }

    send_host(
        &mut stdin,
        &HostToPlugin::InvokeAction {
            request_id: "r_act".into(),
            action: "session.switch_model".into(),
            params: json!({ "conversation_id": "sess_codex_42", "model": "gpt-5.4" }),
        },
    );
    match read_plugin(&mut stdout) {
        PluginToHost::ActionResult { ok, data, .. } => {
            assert!(ok);
            assert_eq!(
                data.unwrap()["bridged_action"],
                json!("session.switch_model")
            );
        }
        other => panic!("expected ActionResult, got {other:?}"),
    }

    send_host(&mut stdin, &HostToPlugin::Shutdown { reason: None });
    let _ = read_plugin(&mut stdout);
    drop(stdin);
    let status = child.wait().unwrap();
    assert!(status.success());

    let _ = bridge_thread.join();
    let recvd = received_by_bridge.lock().unwrap();
    assert!(recvd.iter().any(|f| {
        f["type"] == json!("send")
            && f["conversation_id"] == json!("sess_codex_42")
            && f["text"] == json!("HUMAN_REPLY_CANARY_99")
    }));
}
