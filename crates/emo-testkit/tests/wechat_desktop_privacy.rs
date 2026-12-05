use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use emo_channel_wechat_desktop::{
    DesktopUi, UiObservation, VisibleConversation, VisibleTarget, WeChatDesktopChannel,
    config::WeChatDesktopConfig, target_id_for,
};
use emo_core::{
    AttachmentRef, Channel, ChannelSender, DesktopConnectorState, DesktopFailure,
    DesktopReasonCode, SecretBytes,
};
use emo_daemon::{Command, EmoPaths, IpcClient, ResponseBody, ServerConfig, start};
use tokio::time::timeout;

struct FakeDesktopUi {
    observation: UiObservation,
}

impl FakeDesktopUi {
    fn ready(label: &str) -> Self {
        let target_id = target_id_for(label);
        Self {
            observation: UiObservation {
                state: DesktopConnectorState::Ready,
                reason: DesktopReasonCode::None,
                app_version: Some("4.2.1".into()),
                conversations: vec![VisibleTarget {
                    target_id: target_id.clone(),
                    label: label.to_owned(),
                }],
                active: Some(VisibleConversation {
                    target_id,
                    label: label.to_owned(),
                    messages: vec![SecretBytes::from_text("body-that-must-not-persist")],
                    draft: SecretBytes::from_text(""),
                    send_control_available: false,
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

    fn set_draft(&self, _body: &SecretBytes) -> Result<(), DesktopFailure> {
        Err(DesktopFailure::new(
            DesktopConnectorState::Error,
            DesktopReasonCode::SendControlUnavailable,
        ))
    }

    fn click_send(&self) -> Result<(), DesktopFailure> {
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
            id: "wechat-desktop".into(),
            display_name: "fake".into(),
            connected: true,
            can_send_text: false,
            can_send_file: false,
            can_download: false,
        }
    }
}

fn channel(label: &str) -> Arc<WeChatDesktopChannel> {
    let config = WeChatDesktopConfig::new(
        "/Applications/WeChat.app",
        "4.2.1",
        Vec::new(),
        Duration::from_millis(250),
    );
    WeChatDesktopChannel::with_ui(config, Arc::new(FakeDesktopUi::ready(label)))
}

#[tokio::test]
async fn desktop_ipc_reports_state_and_target_mismatch_without_history() {
    let temp = tempfile::tempdir().unwrap();
    let paths = EmoPaths::from_home(temp.path().join("emo"));
    let target = target_id_for("Secret Contact");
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
            connector: "wechat-desktop".into(),
        })
        .await
        .unwrap()
    else {
        panic!("expected desktop status");
    };
    assert_eq!(status.state, DesktopConnectorState::Ready);
    assert!(!status.capabilities.send_text, "no allowlist means no send");

    let ResponseBody::DesktopConversations {
        conversations,
        error,
        ..
    } = client
        .request(Command::ListDesktopConversations {
            connector: "wechat-desktop".into(),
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
            connector: "wechat-desktop".into(),
            target_id: "wechat-desktop:wrong".into(),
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
async fn wechat_desktop_send_is_blocked_without_explicit_allowlist() {
    let channel = channel("Alice");
    let result = timeout(
        Duration::from_secs(1),
        ChannelSender::send_text(
            channel.as_ref(),
            &target_id_for("Alice"),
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
