use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use emo_channel_wechat_desktop::{
    DesktopUi, UiObservation, VisibleConversation, VisibleTarget, WeChatDesktopChannel,
    config::WeChatDesktopConfig, readiness::ComposerStatus, target_id_for,
};
use emo_core::{DesktopConnectorState, DesktopFailure, DesktopReasonCode, SecretBytes};
use emo_daemon::{EmoPaths, ServerConfig, start};

struct CountingUi {
    observes: AtomicUsize,
    observation: UiObservation,
}

impl CountingUi {
    fn new() -> Arc<Self> {
        let label = "lock-order";
        let identity = Some("lock-order-identity");
        let target_id = target_id_for(label, identity);
        Arc::new(Self {
            observes: AtomicUsize::new(0),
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
                    label: label.into(),
                    identity: identity.map(str::to_owned),
                }],
                active: Some(VisibleConversation {
                    target_id,
                    label: label.into(),
                    identity: identity.map(str::to_owned),
                    messages: vec![SecretBytes::from_text("visible")],
                    draft: SecretBytes::from_text(""),
                    send_control_available: true,
                }),
            },
        })
    }

    fn count(&self) -> usize {
        self.observes.load(Ordering::SeqCst)
    }
}

impl DesktopUi for CountingUi {
    fn observe(&self) -> UiObservation {
        self.observes.fetch_add(1, Ordering::SeqCst);
        self.observation.clone()
    }

    fn set_draft(&self, _target_id: &str, _body: &SecretBytes) -> Result<(), DesktopFailure> {
        Ok(())
    }

    fn click_send(
        &self,
        _target_id: &str,
        _expected_draft: &SecretBytes,
    ) -> Result<(), DesktopFailure> {
        Ok(())
    }

    fn clear_draft(&self, _target_id: &str) -> Result<(), DesktopFailure> {
        Ok(())
    }
}

fn channel(ui: &Arc<CountingUi>) -> Arc<WeChatDesktopChannel> {
    let config = WeChatDesktopConfig::new(
        "/Applications/WeChat.app",
        "4.2.1",
        vec![target_id_for("lock-order", Some("lock-order-identity"))],
        Duration::from_millis(250),
    )
    .expect("test version prefix must be valid");
    WeChatDesktopChannel::with_ui(config, Arc::clone(ui) as Arc<dyn DesktopUi>)
}

async fn wait_for_observe(ui: &CountingUi) {
    for _ in 0..100 {
        if ui.count() > 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the lock owner never observed the desktop UI");
}

#[tokio::test]
async fn desktop_ui_is_observed_only_after_the_exclusive_daemon_lock() {
    let temp = tempfile::tempdir().unwrap();
    let paths = EmoPaths::from_home(temp.path().join("emo"));

    let first_ui = CountingUi::new();
    let handle = start(
        paths.clone(),
        ServerConfig::default(),
        vec![channel(&first_ui)],
    )
    .await
    .unwrap();
    wait_for_observe(&first_ui).await;

    let second_ui = CountingUi::new();
    let error = match start(
        paths.clone(),
        ServerConfig::default(),
        vec![channel(&second_ui)],
    )
    .await
    {
        Ok(_) => panic!("a second daemon must not acquire the same home"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("already running"));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        second_ui.count(),
        0,
        "a daemon that lost the lock must not touch the WeChat accessibility tree"
    );

    handle.shutdown().await.unwrap();
}
