use std::sync::Arc;
use std::time::Duration;

use emo_channel_wechat_desktop::{
    DesktopUi, UiObservation, VisibleConversation, VisibleTarget, WeChatDesktopChannel,
    config::WeChatDesktopConfig, readiness::ComposerStatus,
};
use emo_core::{DesktopConnectorState, DesktopFailure, DesktopReasonCode, SecretBytes};
use emo_daemon::IpcClient;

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

#[tokio::test]
async fn cli_desktop_commands_expose_read_view_without_persisting_bodies() {
    let temp = tempfile::tempdir().unwrap();
    let paths = EmoPaths::from_home(temp.path().join("emo"));
    let handle = start(paths.clone(), ServerConfig::default(), vec![fake_channel()])
        .await
        .unwrap();

    // The tests call the same IPC commands the CLI desktop subcommands use,
    // avoiding a subprocess daemon startup that would race this in-process one.
    let client = IpcClient::new(&paths);
    let status = client
        .request(emo_daemon::Command::DesktopStatus {
            connector: "wechat".into(),
        })
        .await
        .unwrap();
    let emo_daemon::ResponseBody::DesktopStatus { status } = status else {
        panic!("expected desktop status");
    };
    assert_eq!(status.connector, "wechat");
    let diagnostics = status
        .diagnostics
        .as_ref()
        .expect("CLI desktop status must expose daemon-process diagnostics");
    assert_eq!(diagnostics.observer_process_id, std::process::id());
    assert!(diagnostics.send_structure_ready);
    let rendered = serde_json::to_string(&status).unwrap();
    for canary in ["cli-contact", "cli-identity", "cli-canary"] {
        assert!(
            !rendered.contains(canary),
            "desktop status diagnostics leaked UI content: {canary}"
        );
    }

    let list = client
        .request(emo_daemon::Command::ListDesktopConversations {
            connector: "wechat".into(),
        })
        .await
        .unwrap();
    let emo_daemon::ResponseBody::DesktopConversations { status, .. } = list else {
        panic!("expected desktop conversations");
    };
    assert_eq!(status.connector, "wechat");

    let read = client
        .request(emo_daemon::Command::ReadDesktopConversation {
            connector: "wechat".into(),
            target_id: "wechat:unknown".into(),
        })
        .await
        .unwrap();
    let emo_daemon::ResponseBody::DesktopConversation {
        status,
        conversation,
        error,
    } = read
    else {
        panic!("expected desktop conversation");
    };
    assert_eq!(status.connector, "wechat");
    assert!(conversation.is_none());
    assert!(error.is_some());

    handle.shutdown().await.unwrap();
}

fn fake_channel() -> Arc<WeChatDesktopChannel> {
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
            send_control_available: false,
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
        Arc::new(FakeUi { observation }) as Arc<dyn DesktopUi>,
    )
}
