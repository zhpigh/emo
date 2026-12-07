use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use emo_channel_wechat_desktop::{
    DesktopUi, UiObservation, VisibleConversation, VisibleTarget, WeChatDesktopChannel,
    config::WeChatDesktopConfig, readiness::ComposerStatus,
};
use emo_core::{DesktopConnectorState, DesktopFailure, DesktopReasonCode, SecretBytes};

use emo_daemon::{EmoPaths, ServerConfig, start};

struct FakeUi {
    observation: UiObservation,
}

#[async_trait::async_trait]
impl DesktopUi for FakeUi {
    fn observe(&self) -> UiObservation {
        self.observation.clone()
    }
    fn set_draft(&self, _target_id: &str, _body: &SecretBytes) -> Result<(), DesktopFailure> {
        Err(DesktopFailure::new(
            DesktopConnectorState::Error,
            DesktopReasonCode::SendControlUnavailable,
        ))
    }
    fn click_send(&self, _target_id: &str, _expected: &SecretBytes) -> Result<(), DesktopFailure> {
        Err(DesktopFailure::new(
            DesktopConnectorState::Error,
            DesktopReasonCode::SendControlUnavailable,
        ))
    }
    fn clear_draft(&self, _target_id: &str) -> Result<(), DesktopFailure> {
        Ok(())
    }
}

/// Run a real CLI client as a distinct OS process and return its PID along
/// with the parsed output. The daemon stays in the test process.
async fn run_cli(home: &Path, args: &[&str]) -> (i32, u32, String, String) {
    let child = tokio::process::Command::new(env!("CARGO_BIN_EXE_emo"))
        .arg("--home")
        .arg(home)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("the emo CLI binary must start");
    let client_pid = child.id().expect("the CLI client must have a process id");
    let output = child
        .wait_with_output()
        .await
        .expect("the emo CLI must exit");
    (
        output.status.code().unwrap_or(-1),
        client_pid,
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

#[tokio::test]
async fn cli_desktop_commands_expose_read_view_without_persisting_bodies() {
    let temp = tempfile::tempdir().unwrap();
    let paths = EmoPaths::from_home(temp.path().join("emo"));
    let handle = start(
        paths.clone(),
        ServerConfig::default(),
        vec![fake_channel(true)],
    )
    .await
    .unwrap();

    // The daemon owns the fake AX UI and stays in this test process. The CLI
    // client is a separate OS process, so a daemon-side observer PID must
    // equal this process and must differ from the client's PID. A client-side
    // population of the field would fail both assertions.
    let (code, client_pid, stdout, stderr) = run_cli(
        paths.root.as_path(),
        &["desktop-status", "--connector", "wechat"],
    )
    .await;
    assert_eq!(code, 0, "desktop-status failed: {stderr}");
    assert_ne!(
        client_pid,
        std::process::id(),
        "the CLI client must be a distinct process from the daemon"
    );
    let status: serde_json::Value =
        serde_json::from_str(&stdout).expect("desktop status JSON from the CLI");
    assert_eq!(status["connector"], "wechat");
    let diagnostics = &status["diagnostics"];
    let observed_pid = diagnostics["observer_process_id"]
        .as_u64()
        .expect("desktop status must expose a daemon-process observer PID");
    assert_eq!(
        observed_pid,
        std::process::id() as u64,
        "the diagnostic must be produced by the daemon process"
    );
    assert_ne!(
        observed_pid, client_pid as u64,
        "the client PID must not be reported as the daemon observer"
    );
    assert_eq!(diagnostics["send_structure_ready"], true);
    for canary in ["cli-contact", "cli-identity", "cli-canary"] {
        assert!(
            !stdout.contains(canary),
            "desktop status diagnostics leaked UI content: {canary}"
        );
    }

    let (code, _, stdout, stderr) = run_cli(
        paths.root.as_path(),
        &["desktop-conversations", "--connector", "wechat"],
    )
    .await;
    assert_eq!(code, 0, "desktop-conversations failed: {stderr}");
    let list: serde_json::Value =
        serde_json::from_str(&stdout).expect("desktop conversations JSON from the CLI");
    assert_eq!(list["status"]["connector"], "wechat");

    let (code, _, stdout, stderr) = run_cli(
        paths.root.as_path(),
        &[
            "desktop-conversation",
            "--connector",
            "wechat",
            "--target",
            "wechat:unknown",
        ],
    )
    .await;
    assert_eq!(code, 1, "unknown target must fail: {stderr}");
    let read: serde_json::Value =
        serde_json::from_str(&stdout).expect("desktop conversation JSON from the CLI");
    assert_eq!(read["status"]["connector"], "wechat");
    assert!(read["conversation"].is_null());
    assert!(read["error"].is_object());

    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn paused_desktop_list_and_read_fail_with_redacted_cli_json() {
    let temp = tempfile::tempdir().unwrap();
    let paths = EmoPaths::from_home(temp.path().join("emo"));
    let handle = start(
        paths.clone(),
        ServerConfig::default(),
        vec![fake_channel(false)],
    )
    .await
    .unwrap();
    for (args, field, empty) in [
        (
            &["desktop-conversations"][..],
            "conversations",
            serde_json::json!([]),
        ),
        (
            &["desktop-conversation", "--target", "fixture-private-target"][..],
            "conversation",
            serde_json::Value::Null,
        ),
    ] {
        let (code, _, stdout, stderr) = run_cli(&paths.root, args).await;
        assert_eq!(code, 1, "blocked desktop operation must fail: {stderr}");
        let result: serde_json::Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(result[field], empty);
        assert_eq!(result["status"]["reason"], "desktop_operations_paused");
        assert_eq!(result["error"]["reason"], "desktop_operations_paused");
        assert!(!stdout.contains("fixture-private-target"));
    }
    handle.shutdown().await.unwrap();
}

fn fake_channel(ready: bool) -> Arc<WeChatDesktopChannel> {
    let target_id = "wechat:cli-target".to_owned();
    let observation = UiObservation {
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
            label: "cli-contact".into(),
            identity: Some("cli-identity".into()),
        }],
        active: Some(VisibleConversation {
            target_id,
            label: "cli-contact".into(),
            identity: Some("cli-identity".into()),
            messages: vec![SecretBytes::from_text("cli-canary")],
            draft: SecretBytes::from_text(""),
            send_control_available: true,
        }),
    };
    let config = WeChatDesktopConfig::new(
        "/Applications/WeChat.app",
        "4.2.1",
        Vec::new(),
        Duration::from_millis(250),
    )
    .expect("test version prefix must be valid");
    WeChatDesktopChannel::with_ui(
        config,
        Arc::new(FakeUi {
            observation: if ready {
                observation
            } else {
                UiObservation::blocked(
                    DesktopConnectorState::Error,
                    DesktopReasonCode::DesktopOperationsPaused,
                )
            },
        }) as Arc<dyn DesktopUi>,
    )
}
