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
            assert_eq!(actions.len(), 5);
            assert!(
                actions
                    .iter()
                    .any(|a| a.name == "locate_target" && !a.requires_approval)
            );
            assert!(
                actions
                    .iter()
                    .any(|a| a.name == "harness.catalog" && !a.requires_approval)
            );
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

    send_host(
        &mut stdin,
        &HostToPlugin::InvokeAction {
            request_id: "r_loc".into(),
            action: "locate_target".into(),
            params: json!({
                "target_kind": "conversation",
                "target_id": "sess_codex_42",
                "display_name": "Codex · PR #42",
                "mock_app": "Orca",
                "mock_window": { "x": 80.0, "y": 40.0, "width": 1400.0, "height": 900.0 }
            }),
        },
    );
    match read_plugin(&mut stdout) {
        PluginToHost::ActionResult { ok, data, .. } => {
            assert!(ok);
            let payload = data.unwrap();
            assert_eq!(payload["located"], json!(true));
            assert_eq!(payload["precision"], json!("exact_window"));
            assert_eq!(payload["app"], json!("Orca"));
            assert_eq!(payload["rect"]["width"], json!(1400.0));
        }
        other => panic!("expected ActionResult for locate_target, got {other:?}"),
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

#[cfg(unix)]
#[test]
fn local_auto_discovery_surfaces_harnesses_locate_target_and_zero_disk_writes() {
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Command, Stdio};

    use emo_proto::{HostToPlugin, PluginToHost};
    use serde_json::json;

    const PROMPT_CANARY: &str = "PRIVATE_CLI_PROMPT_CANARY_88412";
    const BODY_CANARY: &str = "HARNESS_LOCAL_BODY_CANARY_55129";

    let emo_home = tempfile::tempdir().unwrap();
    let sock_dir = emo_home.path().join("run/harness");
    std::fs::create_dir_all(&sock_dir).unwrap();
    // Place an inactive bridge socket file under $EMO_HOME/run/harness/*.sock to verify metadata discovery.
    let sock_file = sock_dir.join("gemini-live.sock");
    std::fs::write(&sock_file, b"").unwrap();

    let mock_ps = format!(
        "\
100 1 /Applications/Orca.app/Contents/MacOS/Orca /Applications/Orca.app/Contents/MacOS/Orca
201 100 zsh -zsh
301 201 codex /opt/homebrew/bin/codex --model gpt-5.4 -p {PROMPT_CANARY}
302 201 node node /usr/local/lib/node_modules/@anthropic-ai/claude-code/cli.js --model claude-sonnet-4-5
303 201 language_server_macos /Applications/Orca.app/Contents/Resources/agy-sessions/language_server_macos
304 1 /Applications/Antigravity.app/Contents/MacOS/Antigravity /Applications/Antigravity.app/Contents/MacOS/Antigravity
305 304 language_server /Applications/Antigravity.app/Contents/Resources/bin/language_server --standalone --override_ide_name antigravity
306 304 Antigravity /Applications/Antigravity.app/Contents/Frameworks/Antigravity.app --type=renderer
307 201 agy /Users/dev/.local/bin/agy acp --cwd /Users/dev/orca/workspaces/emo/penguin --app-data-dir /Users/dev/Library/Application Support/orca/agy-sessions/a20e54be50f4
"
    );

    let bin = env!("CARGO_BIN_EXE_emo-plugin-harness");
    let mut child = Command::new(bin)
        .env("EMO_HARNESS_MODE", "auto")
        .env("EMO_HARNESS_CHANNEL", "harness")
        .env("EMO_HOME", emo_home.path())
        .env("EMO_HARNESS_DISCOVERY_DIRS", &sock_dir)
        .env("EMO_HARNESS_MOCK_PS", &mock_ps)
        .env("EMO_HARNESS_MOCK_LOCATE", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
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
            channel_id,
            actions,
            ..
        } => {
            assert_eq!(channel_id, "harness");
            assert_eq!(actions.len(), 5);
            assert!(
                actions
                    .iter()
                    .any(|a| a.name == "locate_target" && !a.requires_approval)
            );
            assert!(
                actions
                    .iter()
                    .any(|a| a.name == "harness.catalog" && !a.requires_approval)
            );
        }
        other => panic!("expected Hello, got {other:?}"),
    }

    send_host(
        &mut stdin,
        &HostToPlugin::Connect {
            channel_id: "harness".into(),
            config: json!({}),
        },
    );

    send_host(
        &mut stdin,
        &HostToPlugin::ListConversations {
            request_id: "c1".into(),
            limit: Some(20),
        },
    );
    match read_plugin(&mut stdout) {
        PluginToHost::Conversations { conversations, .. } => {
            let ids: Vec<&str> = conversations
                .iter()
                .map(|c| c.conversation_id.as_str())
                .collect();
            assert!(
                ids.contains(&"local:codex:pid-301"),
                "missing codex: {ids:?}"
            );
            assert!(
                ids.contains(&"local:claude-code:pid-302"),
                "missing claude-code: {ids:?}"
            );
            assert!(
                ids.contains(&"local:antigravity:pid-303"),
                "missing antigravity: {ids:?}"
            );
            assert!(
                ids.contains(&"bridge:gemini:gemini-live"),
                "missing gemini bridge sock: {ids:?}"
            );
            assert!(
                ids.contains(&"local:antigravity:pid-304"),
                "missing Antigravity.app main process: {ids:?}"
            );
            assert!(
                !ids.contains(&"local:antigravity:pid-305"),
                "child language_server under Antigravity.app must be deduplicated: {ids:?}"
            );
            assert!(
                !ids.contains(&"local:antigravity:pid-306"),
                "Electron renderer helper must be filtered out: {ids:?}"
            );
            assert!(
                ids.contains(&"local:antigravity:pid-307"),
                "missing agy workspace session: {ids:?}"
            );
            let mut seen_titles = std::collections::HashSet::new();
            for conv in &conversations {
                assert!(
                    !conv.title.contains(PROMPT_CANARY),
                    "prompt args must never appear in discovered conversation title"
                );
                let low = conv.title.to_ascii_lowercase();
                assert!(
                    !low.starts_with("antigravity · antigravity")
                        && !low.starts_with("codex · codex")
                        && !low.starts_with("claude code · claude code")
                        && !low.starts_with("gemini · gemini"),
                    "duplicate harness prefix must never appear in conversation title: {}",
                    conv.title
                );
                assert!(
                    seen_titles.insert(conv.title.clone()),
                    "every discovered conversation must have a distinct title (collision on `{}`)",
                    conv.title
                );
                let av = conv
                    .avatar
                    .as_deref()
                    .expect("harness conversation must include sanitized avatar");
                assert!(
                    av.starts_with("data:image/png;base64,")
                        || av.starts_with("data:image/svg+xml;base64,"),
                    "unexpected avatar prefix: {}",
                    &av[..av.len().min(32)]
                );
                assert_eq!(emo_proto::sanitize_avatar_data_uri(av).as_deref(), Some(av));
                assert!(av.len() <= emo_proto::MAX_AVATAR_DATA_URI_BYTES);
            }
            let agy_ws = conversations
                .iter()
                .find(|c| c.conversation_id == "local:antigravity:pid-307")
                .expect("agy workspace session");
            assert_eq!(agy_ws.title, "emo · penguin");
            let agy_app = conversations
                .iter()
                .find(|c| c.conversation_id == "local:antigravity:pid-304")
                .expect("Antigravity.app session");
            assert_eq!(agy_app.title, "Antigravity");
        }
        other => panic!("expected Conversations, got {other:?}"),
    }

    send_host(
        &mut stdin,
        &HostToPlugin::ListContacts {
            request_id: "ct1".into(),
            query: None,
            limit: Some(20),
        },
    );
    match read_plugin(&mut stdout) {
        PluginToHost::Contacts { contacts, .. } => {
            let handles: Vec<&str> = contacts
                .iter()
                .filter_map(|c| c.handle.as_deref())
                .collect();
            assert!(handles.iter().any(|h| h.starts_with("codex")));
            assert!(handles.iter().any(|h| h.starts_with("claude-code")));
            assert!(handles.iter().any(|h| h.starts_with("antigravity")));
            assert!(handles.iter().any(|h| h.starts_with("gemini")));
            for ct in &contacts {
                assert!(!ct.display_name.contains(PROMPT_CANARY));
                let av = ct
                    .avatar
                    .as_deref()
                    .expect("harness contact must include sanitized avatar");
                assert!(
                    av.starts_with("data:image/png;base64,")
                        || av.starts_with("data:image/svg+xml;base64,"),
                    "unexpected avatar prefix: {}",
                    &av[..av.len().min(32)]
                );
                assert_eq!(emo_proto::sanitize_avatar_data_uri(av).as_deref(), Some(av));
                assert!(av.len() <= emo_proto::MAX_AVATAR_DATA_URI_BYTES);
            }
        }
        other => panic!("expected Contacts, got {other:?}"),
    }

    // Verify `harness.catalog` returns sanitized RAM-only icons for local AI Harnesses
    send_host(
        &mut stdin,
        &HostToPlugin::InvokeAction {
            request_id: "cat1".into(),
            action: "harness.catalog".into(),
            params: json!({}),
        },
    );
    match read_plugin(&mut stdout) {
        PluginToHost::ActionResult {
            request_id,
            ok,
            data,
            ..
        } => {
            assert_eq!(request_id, "cat1");
            assert!(ok);
            let harnesses = data
                .as_ref()
                .and_then(|d| d["harnesses"].as_array())
                .expect("harness.catalog returns harnesses array");
            assert!(harnesses.len() >= 10);
            for h in harnesses {
                let icon = h["icon"].as_str().expect("catalog entry has icon");
                assert_eq!(
                    emo_proto::sanitize_avatar_data_uri(icon).as_deref(),
                    Some(icon)
                );
            }
        }
        other => panic!("expected ActionResult for harness.catalog, got {other:?}"),
    }

    // Send & fetch local RAM-only message
    send_host(
        &mut stdin,
        &HostToPlugin::Send {
            request_id: "s1".into(),
            conversation_id: "local:codex:pid-301".into(),
            text: BODY_CANARY.into(),
            reply_to: None,
        },
    );
    match read_plugin(&mut stdout) {
        PluginToHost::SendResult { ok, .. } => assert!(ok),
        other => panic!("expected SendResult, got {other:?}"),
    }

    send_host(
        &mut stdin,
        &HostToPlugin::FetchMessages {
            request_id: "f1".into(),
            conversation_id: "local:codex:pid-301".into(),
            limit: Some(10),
        },
    );
    match read_plugin(&mut stdout) {
        PluginToHost::Messages { messages, .. } => {
            assert_eq!(messages.len(), 1);
            assert_eq!(messages[0].text.as_deref(), Some(BODY_CANARY));
        }
        other => panic!("expected Messages, got {other:?}"),
    }

    // Invoke locate_target on discovered Orca-hosted Codex session
    send_host(
        &mut stdin,
        &HostToPlugin::InvokeAction {
            request_id: "loc1".into(),
            action: "locate_target".into(),
            params: json!({
                "target_kind": "conversation",
                "target_id": "local:codex:pid-301"
            }),
        },
    );
    match read_plugin(&mut stdout) {
        PluginToHost::ActionResult { ok, data, .. } => {
            assert!(ok);
            let payload = data.unwrap();
            assert_eq!(payload["located"], json!(true));
            assert_eq!(payload["precision"], json!("exact_window"));
            assert_eq!(payload["app"], json!("Orca"));
            assert!(payload["rect"]["width"].as_f64().unwrap() >= 16.0);
        }
        other => panic!("expected ActionResult for locate_target, got {other:?}"),
    }

    send_host(&mut stdin, &HostToPlugin::Shutdown { reason: None });
    let _ = read_plugin(&mut stdout);
    drop(stdin);
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!stderr.contains(BODY_CANARY));
    assert!(!stderr.contains(PROMPT_CANARY));

    // Confirm ZERO message bodies or extra files written anywhere under $EMO_HOME
    fn walk_files(dir: &std::path::Path, acc: &mut Vec<std::path::PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let p = entry.path();
            if p.is_dir() {
                walk_files(&p, acc);
            } else {
                acc.push(p);
            }
        }
    }
    let mut files = Vec::new();
    walk_files(emo_home.path(), &mut files);
    assert_eq!(
        files,
        vec![sock_file],
        "emo-plugin-harness must not create any files under EMO_HOME"
    );
    for f in files {
        let bytes = std::fs::read(&f).unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(!text.contains(BODY_CANARY));
        assert!(!text.contains(PROMPT_CANARY));
    }
}
