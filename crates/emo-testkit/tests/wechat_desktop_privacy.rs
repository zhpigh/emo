use std::path::PathBuf;
use std::process::{Command as ProcessCommand, Stdio};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use emo_channel_wechat_desktop::{
    DesktopUi, UiObservation, VisibleConversation, VisibleTarget, WeChatDesktopChannel,
    config::WeChatDesktopConfig, readiness::ComposerStatus, target_id_for,
};
use emo_core::{
    AttachmentRef, Channel, ChannelSender, DesktopConnectorState, DesktopFailure,
    DesktopReasonCode, Policy, SecretBytes,
};
use emo_daemon::{Command, EmoPaths, IpcClient, ResponseBody, ServerConfig, start};
use tokio::time::timeout;

const IDENTITY: &str = "contact-identity";

struct FakeDesktopUi {
    observation: UiObservation,
}

impl FakeDesktopUi {
    fn ready_with_body(label: &str, body: &str) -> Self {
        let target_id = target_id_for(label, Some(IDENTITY));
        let identity = Some(IDENTITY.to_owned());
        Self {
            observation: UiObservation {
                state: DesktopConnectorState::Ready,
                reason: DesktopReasonCode::None,
                app_version: Some("4.2.1".into()),
                locked: false,
                trusted: true,
                app_running: true,
                traversal: emo_channel_wechat_desktop::readiness::AxTraversalStatus::Complete,
                node_count: 3,
                visible_row_count: 1,
                composer_status: ComposerStatus::Empty,
                send_control_count: 1,
                conversations: vec![VisibleTarget {
                    target_id: target_id.clone(),
                    label: label.to_owned(),
                    identity: identity.clone(),
                }],
                active: Some(VisibleConversation {
                    target_id,
                    label: label.to_owned(),
                    identity,
                    messages: vec![SecretBytes::from_text(body)],
                    draft: SecretBytes::from_text(""),
                    send_control_available: true,
                }),
            },
        }
    }
}

#[async_trait]
impl DesktopUi for FakeDesktopUi {
    fn observe(&self) -> UiObservation {
        self.observation.clone()
    }

    fn set_draft(&self, _target_id: &str, _body: &SecretBytes) -> Result<(), DesktopFailure> {
        Err(DesktopFailure::new(
            DesktopConnectorState::Error,
            DesktopReasonCode::SendControlUnavailable,
        ))
    }

    fn click_send(
        &self,
        _target_id: &str,
        _expected_draft: &SecretBytes,
    ) -> Result<(), DesktopFailure> {
        Err(DesktopFailure::new(
            DesktopConnectorState::Error,
            DesktopReasonCode::SendControlUnavailable,
        ))
    }

    fn clear_draft(&self, _target_id: &str) -> Result<(), DesktopFailure> {
        Err(DesktopFailure::new(
            DesktopConnectorState::Error,
            DesktopReasonCode::SendControlUnavailable,
        ))
    }
}

#[async_trait]
impl ChannelSender for FakeDesktopUi {
    async fn send_text(
        &self,
        _conversation_id: &str,
        _text: &SecretBytes,
        _reply_to: Option<&str>,
    ) -> emo_core::EmoResult<emo_core::SentRef> {
        Err(emo_core::EmoError::DesktopUnsupported)
    }

    async fn send_file(
        &self,
        _conversation_id: &str,
        _file_name: &str,
        _bytes: &SecretBytes,
        _reply_to: Option<&str>,
    ) -> emo_core::EmoResult<emo_core::SentRef> {
        Err(emo_core::EmoError::DesktopUnsupported)
    }

    async fn download_file(
        &self,
        _attachment: &AttachmentRef,
        _destination: &std::path::Path,
    ) -> emo_core::EmoResult<u64> {
        Err(emo_core::EmoError::DesktopUnsupported)
    }
}

#[async_trait]
impl emo_core::EventSource for FakeDesktopUi {
    fn id(&self) -> &str {
        "fake-desktop-ui"
    }

    async fn next_event(&self) -> Option<emo_core::InboundMessage> {
        None
    }
}

#[async_trait]
impl Channel for FakeDesktopUi {
    fn info(&self) -> emo_core::ChannelInfo {
        emo_core::ChannelInfo {
            id: "wechat".into(),
            display_name: "fake".into(),
            connected: true,
            degraded: false,
            can_send_text: false,
            can_send_file: false,
            can_download: false,
            readiness: None,
        }
    }
}

fn channel(label: &str) -> Arc<WeChatDesktopChannel> {
    channel_with_body(label, "body-that-must-not-persist")
}

fn channel_with_body(label: &str, body: &str) -> Arc<WeChatDesktopChannel> {
    channel_with_body_and_allowlist(label, body, Vec::new())
}

fn channel_with_body_and_allowlist(
    label: &str,
    body: &str,
    allowed: Vec<String>,
) -> Arc<WeChatDesktopChannel> {
    let config = WeChatDesktopConfig::new(
        "/Applications/WeChat.app",
        "4.2.1",
        allowed,
        Duration::from_millis(250),
    )
    .expect("test version prefix must be valid");
    WeChatDesktopChannel::with_ui(
        config,
        Arc::new(FakeDesktopUi::ready_with_body(label, body)),
    )
}

#[tokio::test]
async fn desktop_ipc_reports_state_and_target_mismatch_without_history() {
    let temp = tempfile::tempdir().unwrap();
    let paths = EmoPaths::from_home(temp.path().join("emo"));
    let target = target_id_for("Secret Contact", Some(IDENTITY));
    let handle = start(
        paths.clone(),
        ServerConfig::default(),
        vec![channel("Secret Contact")],
    )
    .await
    .unwrap();
    let client = IpcClient::new(&paths);

    let ResponseBody::DesktopStatus { status } = client
        .request(Command::DesktopStatus {
            connector: "wechat".into(),
        })
        .await
        .unwrap()
    else {
        panic!("expected desktop status");
    };
    assert_eq!(status.state, DesktopConnectorState::Ready);
    assert!(!status.capabilities.send_text, "no allowlist means no send");
    let diagnostics = status
        .diagnostics
        .as_ref()
        .expect("daemon desktop status must expose process-specific diagnostics");
    // The daemon-side provenance of `observer_process_id` is pinned by
    // `desktop_status_observer_pid_comes_from_the_daemon_process`, which
    // proves it with a client in a separate OS process.
    assert!(diagnostics.send_structure_ready);
    let rendered = serde_json::to_string(&status).unwrap();
    for canary in ["Secret Contact", IDENTITY, "body-that-must-not-persist"] {
        assert!(
            !rendered.contains(canary),
            "desktop status diagnostics leaked UI content: {canary}"
        );
    }

    let ResponseBody::DesktopConversations {
        conversations,
        error,
        ..
    } = client
        .request(Command::ListDesktopConversations {
            connector: "wechat".into(),
        })
        .await
        .unwrap()
    else {
        panic!("expected conversations");
    };
    assert!(error.is_none());
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].target_id, target);

    let ResponseBody::DesktopConversation {
        conversation,
        error,
        ..
    } = client
        .request(Command::ReadDesktopConversation {
            connector: "wechat".into(),
            target_id: "wechat:wrong".into(),
        })
        .await
        .unwrap()
    else {
        panic!("expected conversation");
    };
    assert!(conversation.is_none());
    assert_eq!(
        error.unwrap().reason,
        DesktopReasonCode::ActiveTargetMismatch
    );

    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn visible_wechat_body_is_read_but_never_persisted() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let paths = EmoPaths::from_home(root.join("emo"));
    let canary = format!(
        "wechat-canary-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let label = format!("contact-{canary}");
    let target = target_id_for(&label, Some(IDENTITY));
    let handle = start(
        paths.clone(),
        ServerConfig::default(),
        vec![channel_with_body(&label, &canary)],
    )
    .await
    .unwrap();
    let client = IpcClient::new(&paths);
    let ResponseBody::DesktopConversation {
        conversation,
        error,
        ..
    } = client
        .request(Command::ReadDesktopConversation {
            connector: "wechat".into(),
            target_id: target,
        })
        .await
        .unwrap()
    else {
        panic!("expected conversation");
    };
    assert!(error.is_none());
    let conversation = conversation.unwrap();
    assert_eq!(
        conversation.messages[0].text.as_deref(),
        Some(canary.as_str())
    );
    handle.shutdown().await.unwrap();

    // The home must be free again immediately after shutdown, with no waiting
    // and no retry. The daemon releases its home lock explicitly, so a
    // duplicate of the locked descriptor inherited by a child between `fork`
    // and `exec` cannot keep the home locked after shutdown.
    let handle = start(
        paths,
        ServerConfig::default(),
        vec![channel_with_body(&label, &canary)],
    )
    .await
    .expect("the home must be free immediately after shutdown");
    handle.shutdown().await.unwrap();

    for entry in walkdir::WalkDir::new(root) {
        let entry = entry.unwrap();
        if !entry.file_type().is_file() {
            continue;
        }
        let bytes = std::fs::read(entry.path()).unwrap();
        for needle in [canary.as_str(), label.as_str()] {
            assert!(
                !bytes
                    .windows(needle.len())
                    .any(|window| window == needle.as_bytes()),
                "UI content persisted in {}",
                entry.path().display()
            );
        }
    }
}

#[tokio::test]
async fn desktop_send_path_never_persists_the_outbound_body() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let paths = EmoPaths::from_home(root.join("emo"));
    let label = format!("send-contact-{}", std::process::id());
    let target = target_id_for(&label, Some(IDENTITY));
    let body = "desktop-send-canary-that-must-not-persist";
    let handle = start(
        paths.clone(),
        ServerConfig {
            policy: Policy {
                allow_send: true,
                ..Policy::default()
            },
            ..ServerConfig::default()
        },
        vec![channel_with_body_and_allowlist(
            &label,
            body,
            vec![target.clone()],
        )],
    )
    .await
    .unwrap();
    let client = IpcClient::new(&paths);
    let error = client
        .request(Command::SendMessage {
            channel: "wechat".into(),
            conversation_id: target,
            body_base64: base64::engine::general_purpose::STANDARD
                .encode(body.as_bytes())
                .into(),
            file_name: None,
            reply_to: None,
            email: None,
            desktop_target_label: Some(label.clone()),
        })
        .await
        .unwrap_err();

    // The fake UI refuses the draft write, so the verified send must fail
    // closed and the outbound body must never reach disk.
    assert!(
        error.to_string().contains("SendControlUnavailable"),
        "{error}"
    );
    handle.shutdown().await.unwrap();

    for entry in walkdir::WalkDir::new(root) {
        let entry = entry.unwrap();
        if !entry.file_type().is_file() {
            continue;
        }
        let bytes = std::fs::read(entry.path()).unwrap();
        for needle in [body, label.as_str()] {
            assert!(
                !bytes
                    .windows(needle.len())
                    .any(|window| window == needle.as_bytes()),
                "outbound UI content persisted in {}",
                entry.path().display()
            );
        }
    }
}

#[tokio::test]
async fn wecom_channel_id_is_not_accepted_as_personal_wechat() {
    let temp = tempfile::tempdir().unwrap();
    let paths = EmoPaths::from_home(temp.path().join("emo"));
    let handle = start(
        paths.clone(),
        ServerConfig::default(),
        vec![channel("Alice")],
    )
    .await
    .unwrap();
    let client = IpcClient::new(&paths);

    let error = client
        .request(Command::DesktopStatus {
            connector: "wecom".into(),
        })
        .await
        .unwrap_err();
    assert!(error.to_string().contains("desktop connector"), "{error}");

    let ResponseBody::Channels { channels } = client.request(Command::ListChannels).await.unwrap()
    else {
        panic!("expected channels");
    };
    let wechat = channels
        .iter()
        .find(|channel| channel.id == "wechat")
        .unwrap();
    assert_eq!(wechat.display_name, "微信");
    // PR #6 adds a real WeCom channel on main; it must remain distinct from
    // the personal-account WeChat desktop connector, never an alias for it.
    if let Some(wecom) = channels.iter().find(|channel| channel.id == "wecom") {
        assert_eq!(wecom.display_name, "企业微信");
        assert_ne!(wecom.display_name, wechat.display_name);
    }

    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn wechat_desktop_send_is_blocked_without_explicit_allowlist() {
    let channel = channel("Alice");
    let result = timeout(
        Duration::from_secs(1),
        ChannelSender::send_text(
            channel.as_ref(),
            &target_id_for("Alice", Some(IDENTITY)),
            &SecretBytes::from_text("not sent"),
            None,
        ),
    )
    .await
    .unwrap();
    assert!(matches!(
        result,
        Err(emo_core::EmoError::Desktop {
            reason: DesktopReasonCode::SendTargetNotAllowed,
            ..
        })
    ));
}

/// Marker prefix for the client report printed by the helper process.
const CLIENT_REPORT_PREFIX: &str = "EMO_TESTKIT_DESKTOP_CLIENT_REPORT ";

/// Helper process for `desktop_status_observer_pid_comes_from_the_daemon_process`.
///
/// This test binary is re-executed as a separate OS process that acts as the
/// IPC client. Outside that re-execution the environment variable is absent
/// and the test returns immediately.
#[test]
fn desktop_status_client_helper() {
    let Ok(home) = std::env::var("EMO_TESTKIT_DESKTOP_HOME") else {
        return;
    };
    let paths = EmoPaths::from_home(PathBuf::from(home));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("the client helper must build a runtime");
    let client = IpcClient::new(&paths);
    let response = runtime
        .block_on(client.request(Command::DesktopStatus {
            connector: "wechat".into(),
        }))
        .expect("the client helper must receive a desktop status");
    let ResponseBody::DesktopStatus { status } = response else {
        panic!("expected desktop status");
    };
    let observed = status
        .diagnostics
        .as_ref()
        .expect("daemon desktop status must expose process-specific diagnostics")
        .observer_process_id;
    println!("{CLIENT_REPORT_PREFIX}{observed} {}", std::process::id());
}

#[tokio::test]
async fn desktop_status_observer_pid_comes_from_the_daemon_process() {
    let temp = tempfile::tempdir().unwrap();
    let paths = EmoPaths::from_home(temp.path().join("emo"));
    let handle = start(
        paths.clone(),
        ServerConfig::default(),
        vec![channel("Secret Contact")],
    )
    .await
    .unwrap();

    // The daemon owns the fake AX UI and stays in this test process. The IPC
    // client runs in a separate OS process, so the reported observer PID can
    // only have been produced by the daemon side: it must equal this
    // process, differ from the client's PID, and the client PID must differ
    // from the daemon PID.
    let child = ProcessCommand::new(std::env::current_exe().expect("test binary path"))
        .args([
            "--exact",
            "desktop_status_client_helper",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("EMO_TESTKIT_DESKTOP_HOME", paths.root.as_path())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the client helper must start");
    let client_pid = child.id();
    let output = tokio::task::spawn_blocking(move || child.wait_with_output())
        .await
        .expect("the client helper must finish")
        .expect("the client helper must produce output");
    assert!(
        output.status.success(),
        "the client helper failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    // The test harness prints the test name without a trailing newline, so the
    // helper's report can share a line with harness output.
    let report = stdout
        .lines()
        .find_map(|line| line.split_once(CLIENT_REPORT_PREFIX).map(|(_, rest)| rest))
        .unwrap_or_else(|| {
            panic!(
                "the client helper must report the observed PID\nstdout:\n{stdout}\nstderr:\n{}",
                String::from_utf8_lossy(&output.stderr)
            )
        });
    let mut fields = report.split_whitespace();
    let observed: u32 = fields
        .next()
        .expect("the observed PID")
        .parse()
        .expect("the observed PID must be a number");
    let reported_client_pid: u32 = fields
        .next()
        .expect("the client PID")
        .parse()
        .expect("the client PID must be a number");
    assert_eq!(
        reported_client_pid, client_pid,
        "the helper must report its own process id"
    );
    assert_ne!(
        client_pid,
        std::process::id() as u32,
        "the client must be a distinct process from the daemon"
    );
    assert_eq!(
        observed,
        std::process::id() as u32,
        "the diagnostic must be produced by the daemon process"
    );
    assert_ne!(
        observed, client_pid,
        "the client PID must not be reported as the daemon observer"
    );

    handle.shutdown().await.unwrap();
}
