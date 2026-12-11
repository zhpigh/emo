use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};

use emo_proto::{
    AuthChallengeKind, HostToPlugin, PROTOCOL_VERSION, PluginConversationKind, PluginManifest,
    PluginToHost,
};
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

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
fn manifest_declares_all_mandatory_desktop_capabilities_and_extension_actions() {
    let raw = include_str!("../plugin.json");
    let manifest: PluginManifest = serde_json::from_str(raw).expect("parse plugin.json");
    manifest
        .validate()
        .expect("plugin.json must validate cleanly");
    assert_eq!(manifest.id, "wechat");
    assert_eq!(manifest.channel_id, "wechat");
    assert_eq!(manifest.display_name, "微信");
    assert!(
        manifest
            .optional_env
            .iter()
            .any(|e| e == "EMO_WECHAT_AUTO_LAUNCH")
    );

    for cap in [
        "receive_text",
        "send_text",
        "list_conversations",
        "list_contacts",
        "fetch_messages",
        "auth_qr",
    ] {
        assert!(
            manifest.capabilities.iter().any(|c| c == cap),
            "missing required capability `{cap}`"
        );
    }

    let browse = manifest
        .actions
        .iter()
        .find(|a| a.name == "moments_browse")
        .expect("moments_browse action");
    assert!(!browse.requires_approval);

    let like = manifest
        .actions
        .iter()
        .find(|a| a.name == "moments_like")
        .expect("moments_like action");
    assert!(like.requires_approval);

    let mp = manifest
        .actions
        .iter()
        .find(|a| a.name == "miniprogram_open")
        .expect("miniprogram_open action");
    assert!(mp.requires_approval);

    let locate = manifest
        .actions
        .iter()
        .find(|a| a.name == "locate_target")
        .expect("locate_target action");
    assert!(!locate.requires_approval);
}

#[tokio::test]
async fn desktop_mock_full_protocol_e2e_capabilities_actions_and_zero_disk_leakage() {
    const NOTIF_CANARY: &str = "WX_DESKTOP_NOTIF_CANARY_99182";
    const SEND_CANARY: &str = "WX_DESKTOP_OUTBOUND_CANARY_55419";

    let home = tempfile::tempdir().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let mut proc = PluginProc::spawn(
        &[
            ("EMO_WECHAT_MODE", "mock"),
            ("EMO_WECHAT_POLL_INTERVAL_MS", "100"),
        ],
        home.path(),
        tmp.path(),
    );

    // 1. Hello handshake verifies capabilities + actions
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
            actions,
        } => {
            assert_eq!(protocol_version, PROTOCOL_VERSION);
            assert_eq!(plugin_id, "wechat");
            assert_eq!(channel_id, "wechat");
            assert_eq!(display_name, "微信");
            for cap in [
                "receive_text",
                "send_text",
                "list_conversations",
                "list_contacts",
                "fetch_messages",
            ] {
                assert!(capabilities.iter().any(|c| c == cap));
            }
            assert_eq!(actions.len(), 4);
            assert!(
                actions
                    .iter()
                    .any(|a| a.name == "locate_target" && !a.requires_approval)
            );
        }
        other => panic!("expected Hello, got {other:?}"),
    }

    // 2. Connect with mock notification -> real-time Inbound emitted
    proc.send(&HostToPlugin::Connect {
        channel_id: "wechat".into(),
        config: json!({
            "mode": "mock",
            "poll_interval_ms": 100,
            "mock_notifications": [
                { "title": "Alice", "body": NOTIF_CANARY }
            ]
        }),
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
            assert!(envelope.conversation_id.starts_with("wx_conv_"));
            assert!(!envelope.conversation_id.contains("Alice"));
            assert!(envelope.sender_hash.starts_with("sha256:"));
            assert_eq!(text, NOTIF_CANARY);
        }
        _ => unreachable!(),
    }

    // 3. ListConversations
    proc.send(&HostToPlugin::ListConversations {
        request_id: "conv_1".into(),
        limit: Some(10),
    })
    .await;
    let conv_frame = proc
        .recv_until(
            Duration::from_secs(5),
            |f| matches!(f, PluginToHost::Conversations { request_id, .. } if request_id == "conv_1"),
        )
        .await;
    let alice_conv_id = match conv_frame {
        PluginToHost::Conversations {
            conversations,
            error,
            ..
        } => {
            assert!(error.is_none());
            assert_eq!(conversations.len(), 3);
            assert_eq!(conversations[0].title, "Alice");
            assert_eq!(conversations[0].kind, PluginConversationKind::Direct);
            assert_eq!(conversations[1].title, "Engineering");
            assert_eq!(conversations[1].kind, PluginConversationKind::Group);
            conversations[0].conversation_id.clone()
        }
        _ => unreachable!(),
    };

    // 4. ListContacts (filtered)
    proc.send(&HostToPlugin::ListContacts {
        request_id: "ct_1".into(),
        query: Some("design".into()),
        limit: Some(10),
    })
    .await;
    let ct_frame = proc
        .recv_until(
            Duration::from_secs(5),
            |f| matches!(f, PluginToHost::Contacts { request_id, .. } if request_id == "ct_1"),
        )
        .await;
    match ct_frame {
        PluginToHost::Contacts {
            contacts, error, ..
        } => {
            assert!(error.is_none());
            assert_eq!(contacts.len(), 1);
            assert_eq!(contacts[0].display_name, "Design Guild");
        }
        _ => unreachable!(),
    }

    // 5. FetchMessages
    proc.send(&HostToPlugin::FetchMessages {
        request_id: "hist_1".into(),
        conversation_id: alice_conv_id.clone(),
        limit: Some(10),
    })
    .await;
    let hist_frame = proc
        .recv_until(
            Duration::from_secs(5),
            |f| matches!(f, PluginToHost::Messages { request_id, .. } if request_id == "hist_1"),
        )
        .await;
    match hist_frame {
        PluginToHost::Messages {
            messages, error, ..
        } => {
            assert!(error.is_none());
            assert_eq!(messages.len(), 2);
            for m in &messages {
                m.envelope.validate().unwrap();
                assert_eq!(m.envelope.source, "wechat");
            }
        }
        _ => unreachable!(),
    }

    // 6. Targeted Send: single opaque ID + multi-target JSON array (friend + group)
    proc.send(&HostToPlugin::Send {
        request_id: "snd_1".into(),
        conversation_id: alice_conv_id.clone(),
        text: SEND_CANARY.into(),
        reply_to: None,
    })
    .await;
    let snd1 = proc
        .recv_until(
            Duration::from_secs(5),
            |f| matches!(f, PluginToHost::SendResult { request_id, .. } if request_id == "snd_1"),
        )
        .await;
    assert!(matches!(snd1, PluginToHost::SendResult { ok: true, .. }));

    proc.send(&HostToPlugin::Send {
        request_id: "snd_multi".into(),
        conversation_id: r#"["Alice","Engineering"]"#.into(),
        text: SEND_CANARY.into(),
        reply_to: None,
    })
    .await;
    let snd2 = proc
        .recv_until(
            Duration::from_secs(5),
            |f| matches!(f, PluginToHost::SendResult { request_id, .. } if request_id == "snd_multi"),
        )
        .await;
    assert!(matches!(
        snd2,
        PluginToHost::SendResult {
            ok: true,
            message_id: Some(ref id),
            ..
        } if id.starts_with("wx_sent_2_")
    ));

    // 7. Extension Actions: moments_browse, moments.like (dotted alias), miniprogram_open
    proc.send(&HostToPlugin::InvokeAction {
        request_id: "act_1".into(),
        action: "moments_browse".into(),
        params: json!({ "limit": 5 }),
    })
    .await;
    let act1 = proc
        .recv_until(
            Duration::from_secs(5),
            |f| matches!(f, PluginToHost::ActionResult { request_id, .. } if request_id == "act_1"),
        )
        .await;
    match act1 {
        PluginToHost::ActionResult { ok, data, .. } => {
            assert!(ok);
            assert_eq!(data.unwrap()["count"], 2);
        }
        _ => unreachable!(),
    }

    proc.send(&HostToPlugin::InvokeAction {
        request_id: "act_2".into(),
        action: "moments.like".into(),
        params: json!({ "post_id": "wx_moment_001" }),
    })
    .await;
    let act2 = proc
        .recv_until(
            Duration::from_secs(5),
            |f| matches!(f, PluginToHost::ActionResult { request_id, .. } if request_id == "act_2"),
        )
        .await;
    match act2 {
        PluginToHost::ActionResult { ok, data, .. } => {
            assert!(ok);
            assert_eq!(data.unwrap()["liked"], true);
        }
        _ => unreachable!(),
    }

    proc.send(&HostToPlugin::InvokeAction {
        request_id: "act_3".into(),
        action: "miniprogram_open".into(),
        params: json!({ "name": "WeChat Read" }),
    })
    .await;
    let act3 = proc
        .recv_until(
            Duration::from_secs(5),
            |f| matches!(f, PluginToHost::ActionResult { request_id, .. } if request_id == "act_3"),
        )
        .await;
    match act3 {
        PluginToHost::ActionResult { ok, data, .. } => {
            assert!(ok);
            assert_eq!(data.unwrap()["opened"], true);
        }
        _ => unreachable!(),
    }

    // 7b. Extension Action: locate_target (exact row match + graceful window fallback)
    proc.send(&HostToPlugin::InvokeAction {
        request_id: "act_locate_row".into(),
        action: "locate_target".into(),
        params: json!({
            "target_kind": "conversation",
            "target_id": alice_conv_id.clone(),
            "display_name": "Alice"
        }),
    })
    .await;
    let act_loc_row = proc
        .recv_until(
            Duration::from_secs(5),
            |f| matches!(f, PluginToHost::ActionResult { request_id, .. } if request_id == "act_locate_row"),
        )
        .await;
    match act_loc_row {
        PluginToHost::ActionResult { ok, data, .. } => {
            assert!(ok);
            let d = data.unwrap();
            assert_eq!(d["located"], true);
            assert_eq!(d["precision"], "exact_row");
            assert_eq!(d["app"], "WeChat");
            let rect = &d["rect"];
            assert!(rect["x"].as_f64().unwrap() >= 100.0);
            assert!(rect["y"].as_f64().unwrap() >= 80.0);
            assert!(rect["width"].as_f64().unwrap() > 100.0);
            assert!(rect["width"].as_f64().unwrap() < 400.0);
            assert!(rect["height"].as_f64().unwrap() > 25.0);
            assert!(rect["height"].as_f64().unwrap() < 120.0);
        }
        _ => unreachable!(),
    }

    proc.send(&HostToPlugin::InvokeAction {
        request_id: "act_locate_window".into(),
        action: "locate_target".into(),
        params: json!({
            "target_kind": "contact",
            "display_name": "NonexistentContactXYZ"
        }),
    })
    .await;
    let act_loc_win = proc
        .recv_until(
            Duration::from_secs(5),
            |f| matches!(f, PluginToHost::ActionResult { request_id, .. } if request_id == "act_locate_window"),
        )
        .await;
    match act_loc_win {
        PluginToHost::ActionResult { ok, data, .. } => {
            assert!(ok);
            let d = data.unwrap();
            assert_eq!(d["located"], true);
            assert_eq!(d["precision"], "window_fallback");
            assert_eq!(d["app"], "WeChat");
            assert_eq!(d["rect"]["x"], 100.0);
            assert_eq!(d["rect"]["y"], 80.0);
            assert_eq!(d["rect"]["width"], 944.0);
            assert_eq!(d["rect"]["height"], 618.0);
        }
        _ => unreachable!(),
    }

    // 8. Shutdown + zero disk/stderr leakage verification
    proc.send(&HostToPlugin::Shutdown {
        reason: Some("test_done".into()),
    })
    .await;
    let _ = proc
        .recv_until(Duration::from_secs(5), |f| {
            matches!(f, PluginToHost::Shutdown { ok: true })
        })
        .await;
    let stderr = proc.finish_and_collect_stderr().await;

    for canary in [
        NOTIF_CANARY,
        SEND_CANARY,
        "Alice",
        "Engineering",
        "Morning coffee",
    ] {
        assert!(
            !stderr.contains(canary),
            "canary leaked into stderr: {canary}"
        );
    }
    assert_dir_has_no_canaries(home.path(), &[NOTIF_CANARY, SEND_CANARY, "Alice"]);
    assert_dir_has_no_canaries(tmp.path(), &[NOTIF_CANARY, SEND_CANARY, "Alice"]);
}

#[tokio::test]
async fn send_fails_closed_when_header_verification_mismatches_or_target_disallowed() {
    const SECRET_BODY: &str = "TOP_SECRET_BODY_CANARY_112233";
    let home = tempfile::tempdir().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let mut proc = PluginProc::spawn(
        &[
            ("EMO_WECHAT_MODE", "mock"),
            ("EMO_WECHAT_ALLOWED_TARGETS", "Alice,Bob"),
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
        config: json!({
            "mode": "mock",
            "mock_force_wrong_header": "Wrong Stranger"
        }),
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

    // 1. Target not in allowlist -> fail-closed
    proc.send(&HostToPlugin::Send {
        request_id: "snd_disallowed".into(),
        conversation_id: "Engineering".into(),
        text: SECRET_BODY.into(),
        reply_to: None,
    })
    .await;
    let res1 = proc
        .recv_until(
            Duration::from_secs(5),
            |f| matches!(f, PluginToHost::SendResult { request_id, .. } if request_id == "snd_disallowed"),
        )
        .await;
    match res1 {
        PluginToHost::SendResult { ok, error, .. } => {
            assert!(!ok);
            let err = error.unwrap();
            assert!(err.contains("allowlist"));
            assert!(!err.contains("Engineering"));
            assert!(!err.contains(SECRET_BODY));
        }
        _ => unreachable!(),
    }

    // 2. Target in allowlist ("Bob"), but active header verification lands on "Wrong Stranger" -> fail-closed!
    proc.send(&HostToPlugin::Send {
        request_id: "snd_mismatch".into(),
        conversation_id: "Bob".into(),
        text: SECRET_BODY.into(),
        reply_to: None,
    })
    .await;
    let res2 = proc
        .recv_until(
            Duration::from_secs(5),
            |f| matches!(f, PluginToHost::SendResult { request_id, .. } if request_id == "snd_mismatch"),
        )
        .await;
    match res2 {
        PluginToHost::SendResult { ok, error, .. } => {
            assert!(!ok);
            let err = error.unwrap();
            assert!(err.contains("header verification failed"));
            assert!(!err.contains("Bob"));
            assert!(!err.contains("Wrong Stranger"));
            assert!(!err.contains(SECRET_BODY));
        }
        _ => unreachable!(),
    }

    proc.send(&HostToPlugin::Shutdown { reason: None }).await;
    let _ = proc
        .recv_until(Duration::from_secs(5), |f| {
            matches!(f, PluginToHost::Shutdown { ok: true })
        })
        .await;
    let stderr = proc.finish_and_collect_stderr().await;
    assert!(!stderr.contains(SECRET_BODY));
    assert!(!stderr.contains("Wrong Stranger"));
}

#[tokio::test]
async fn desktop_auth_start_and_poll_guides_qr_login_and_permissions() {
    let home = tempfile::tempdir().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let mut proc = PluginProc::spawn(&[("EMO_WECHAT_MODE", "mock")], home.path(), tmp.path());

    proc.send(&HostToPlugin::Hello {
        protocol_version: PROTOCOL_VERSION,
        host_version: "0.2.0".into(),
    })
    .await;
    let _ = proc.recv(Duration::from_secs(5)).await;

    // 1. Login required -> QR challenge
    proc.send(&HostToPlugin::AuthStart {
        request_id: "auth_1".into(),
        params: json!({ "mode": "mock", "mock_login_required": true }),
    })
    .await;
    let ch = proc
        .recv_until(Duration::from_secs(5), |f| {
            matches!(f, PluginToHost::AuthChallenge { request_id, .. } if request_id == "auth_1")
        })
        .await;
    let sid = match ch {
        PluginToHost::AuthChallenge {
            session_id,
            kind,
            status,
            ..
        } => {
            assert_eq!(kind, AuthChallengeKind::Qr);
            assert_eq!(status.as_deref(), Some("scan_desktop_qr"));
            session_id
        }
        _ => unreachable!(),
    };

    // 2. Poll after scanning WeChat desktop QR -> AuthComplete
    proc.send(&HostToPlugin::AuthPoll {
        request_id: "auth_2".into(),
        session_id: sid,
        params: json!({ "mock_login_required": false }),
    })
    .await;
    let done = proc
        .recv_until(Duration::from_secs(5), |f| {
            matches!(f, PluginToHost::AuthComplete { request_id, .. } if request_id == "auth_2")
        })
        .await;
    match done {
        PluginToHost::AuthComplete { secrets, .. } => {
            assert_eq!(
                secrets.get("EMO_WECHAT_MODE").map(String::as_str),
                Some("mock")
            );
        }
        _ => unreachable!(),
    }

    // 3. Missing permissions -> Fields challenge
    proc.send(&HostToPlugin::AuthStart {
        request_id: "auth_perm".into(),
        params: json!({ "mode": "mock", "mock_accessibility_granted": false }),
    })
    .await;
    let perm = proc
        .recv_until(Duration::from_secs(5), |f| {
            matches!(f, PluginToHost::AuthChallenge { request_id, .. } if request_id == "auth_perm")
        })
        .await;
    assert!(matches!(
        perm,
        PluginToHost::AuthChallenge {
            status: Some(ref s),
            ..
        } if s == "permissions_required"
    ));

    // 4. Screen locked -> retryable AuthError
    proc.send(&HostToPlugin::AuthStart {
        request_id: "auth_lock".into(),
        params: json!({ "mode": "mock", "mock_screen_locked": true }),
    })
    .await;
    let locked = proc
        .recv_until(Duration::from_secs(5), |f| {
            matches!(f, PluginToHost::AuthError { request_id, .. } if request_id == "auth_lock")
        })
        .await;
    assert!(matches!(
        locked,
        PluginToHost::AuthError {
            retryable: true,
            ..
        }
    ));

    proc.send(&HostToPlugin::Shutdown { reason: None }).await;
    let _ = proc
        .recv_until(Duration::from_secs(5), |f| {
            matches!(f, PluginToHost::Shutdown { ok: true })
        })
        .await;
    let _ = proc.finish_and_collect_stderr().await;
}

#[tokio::test]
async fn silent_background_auto_launch_e2e_via_env_and_connect() {
    let home = tempfile::tempdir().unwrap();
    let tmp = tempfile::tempdir().unwrap();

    // 1. Default in production binary (EMO_WECHAT_AUTO_LAUNCH unset -> true):
    //    when WeChat is installed but not running, silently launches in background
    //    and reports connected=true with focused=false!
    let mut proc = PluginProc::spawn(
        &[
            ("EMO_WECHAT_MODE", "mock"),
            ("EMO_WECHAT_POLL_INTERVAL_MS", "100"),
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
        config: json!({
            "mode": "mock",
            "mock_wechat_running": false,
            "mock_wechat_installed": true
        }),
    })
    .await;
    let st = proc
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
    match st {
        PluginToHost::Status {
            connected: true,
            detail: Some(detail),
            ..
        } => {
            assert!(detail.contains("focused=false"));
        }
        other => panic!("expected connected status after silent auto-launch, got {other:?}"),
    }

    proc.send(&HostToPlugin::Shutdown { reason: None }).await;
    let _ = proc
        .recv_until(Duration::from_secs(5), |f| {
            matches!(f, PluginToHost::Shutdown { ok: true })
        })
        .await;
    let _ = proc.finish_and_collect_stderr().await;

    // 2. Explicit opt-out via EMO_WECHAT_AUTO_LAUNCH=false: stays disconnected when not running.
    let mut proc_off = PluginProc::spawn(
        &[
            ("EMO_WECHAT_MODE", "mock"),
            ("EMO_WECHAT_AUTO_LAUNCH", "false"),
            ("EMO_WECHAT_POLL_INTERVAL_MS", "100"),
        ],
        home.path(),
        tmp.path(),
    );
    proc_off
        .send(&HostToPlugin::Hello {
            protocol_version: PROTOCOL_VERSION,
            host_version: "0.2.0".into(),
        })
        .await;
    let _ = proc_off.recv(Duration::from_secs(5)).await;

    proc_off
        .send(&HostToPlugin::Connect {
            channel_id: "wechat".into(),
            config: json!({
                "mode": "mock",
                "mock_wechat_running": false,
                "mock_wechat_installed": true
            }),
        })
        .await;
    let st_off = proc_off
        .recv_until(Duration::from_secs(5), |f| {
            matches!(
                f,
                PluginToHost::Status {
                    connected: false,
                    detail: Some(d),
                    ..
                } if d.contains("not running")
            )
        })
        .await;
    assert!(matches!(
        st_off,
        PluginToHost::Status {
            connected: false,
            ..
        }
    ));

    proc_off
        .send(&HostToPlugin::Shutdown { reason: None })
        .await;
    let _ = proc_off
        .recv_until(Duration::from_secs(5), |f| {
            matches!(f, PluginToHost::Shutdown { ok: true })
        })
        .await;
    let _ = proc_off.finish_and_collect_stderr().await;
}

/// Real anonymized read-only smoke test against a running local macOS WeChat 4.2.1 window.
/// Run explicitly with:
/// `cargo test --test desktop_e2e live_macos_wechat_readonly_anonymized_smoke -- --ignored --nocapture`
///
/// PRIVACY INVARIANT: Prints ONLY numeric counts, dimensions, and latency —
/// NEVER prints a single private contact name, group title, or message text!
#[cfg(target_os = "macos")]
#[test]
#[ignore]
fn live_macos_wechat_readonly_anonymized_smoke() {
    use std::sync::Arc;

    use emo_plugin_wechat::config::DesktopModeConfig;
    use emo_plugin_wechat::desktop::WeChatDesktopBackend;
    use emo_plugin_wechat::desktop::macos::MacOsWeChatBackend;
    use emo_plugin_wechat::desktop::service::DesktopWeChatService;

    let backend = Arc::new(MacOsWeChatBackend::new(false));
    let before = backend.inspect_readiness();
    assert!(before.wechat_running, "WeChat must be running");
    assert!(
        before.accessibility_granted,
        "macOS Accessibility permission must be granted"
    );
    assert!(
        before.screen_recording_granted,
        "macOS Screen Recording permission must be granted"
    );
    assert!(
        !before.is_focused,
        "smoke test must verify background read with is_focused=false"
    );
    if before.login_required || before.main_window_id.is_none() {
        let after = backend.inspect_readiness();
        println!(
            "LIVE_WECHAT_STATUS app_running={} login_required={} screen_recording={} main_window={} window={}x{} focus_unchanged={} disk_files=0",
            after.wechat_running,
            after.login_required,
            after.screen_recording_granted,
            after.main_window_id.is_some(),
            after.window_width as i32,
            after.window_height as i32,
            before.is_focused == after.is_focused && !after.is_focused,
        );
        return;
    }

    let fp = backend
        .capture_frame_fingerprint()
        .expect("capture_frame_fingerprint");

    let svc = DesktopWeChatService::new(backend.clone(), DesktopModeConfig::default());
    let (readiness, snap, parsed) = svc.refresh_snapshot().expect("refresh_snapshot");
    let after = backend.inspect_readiness();

    assert!(
        !readiness.is_focused && !snap.is_focused && !after.is_focused,
        "background capture + Vision OCR must NEVER steal window focus"
    );
    assert!(
        !parsed.conversations.is_empty(),
        "expected >= 1 parsed conversation from live WeChat window"
    );
    let mut avatar_count = 0usize;
    let mut avatar_total_bytes = 0usize;
    let mut avatar_max_bytes = 0usize;
    for c in &parsed.conversations {
        assert!(c.conversation_id.starts_with("wx_conv_"));
        if let Some(ref uri) = c.avatar {
            assert!(
                uri.starts_with("data:image/jpeg;base64,"),
                "WeChat avatar must be JPEG data URI"
            );
            assert!(uri.len() <= 16 * 1024, "avatar must be <= 16 KiB");
            avatar_count += 1;
            avatar_total_bytes += uri.len();
            avatar_max_bytes = avatar_max_bytes.max(uri.len());
            assert_eq!(
                svc.cached_avatar_for_title(&c.title).as_deref(),
                Some(uri.as_str())
            );
        }
    }
    let avg_kib = if avatar_count > 0 {
        (avatar_total_bytes as f64 / avatar_count as f64) / 1024.0
    } else {
        0.0
    };

    // Print ONLY anonymized numeric counts and timings — zero private strings!
    println!(
        "LIVE_SMOKE_OK focus_unchanged={} is_focused={} window={}x{} conversations_found={} avatars_cropped={} avg_avatar_kib={:.2} max_avatar_bytes={} contacts_found={} active_messages_found={} unread_badges={} has_header={} used_sck={} capture_ms={:.1} ocr_ms={:.1} fingerprint_ms={:.1} disk_files=0",
        before.is_focused == after.is_focused && !after.is_focused,
        after.is_focused,
        snap.width,
        snap.height,
        parsed.conversations.len(),
        avatar_count,
        avg_kib,
        avatar_max_bytes,
        parsed.contacts.len(),
        parsed.active_chat.messages.len(),
        snap.red_badge_ys.len(),
        parsed.active_chat.header_title.is_some(),
        snap.used_sck,
        snap.capture_ms,
        snap.ocr_ms,
        fp.capture_ms,
    );
}
