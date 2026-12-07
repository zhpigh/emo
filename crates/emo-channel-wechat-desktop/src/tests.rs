use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use emo_core::{
    Channel, ChannelReadiness, ChannelSender, DesktopConnector, DesktopConnectorState,
    DesktopReasonCode, EventSource, SecretBytes,
};
use tokio::time::timeout;

use super::channel::WeChatDesktopChannel;
use super::config::WeChatDesktopConfig;
use super::model::{DesktopUi, UiObservation, VisibleConversation, VisibleTarget, target_id_for};

const IDENTITY: &str = "stable-identity";

#[derive(Clone, Copy, PartialEq, Eq)]
enum SetMode {
    Exact,
    Drop,
    Replace,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SendBubble {
    AppendExact,
    AppendWrong,
    AppendExactTwice,
    None,
}

#[derive(Clone, PartialEq, Eq)]
enum ClickEffect {
    None,
    SwitchTarget(String),
    LoseActive,
    Block(DesktopConnectorState, DesktopReasonCode),
}

struct FakeState {
    observation: UiObservation,
    draft: SecretBytes,
    set_mode: SetMode,
    set_calls: usize,
    click_calls: usize,
    switch_after_set: Option<String>,
    click_draft_override: Option<SecretBytes>,
    send_bubble: SendBubble,
    click_effect: ClickEffect,
}

struct FakeUi {
    state: Mutex<FakeState>,
    observations: AtomicUsize,
}

impl FakeUi {
    fn ready(label: &str, messages: &[&str]) -> Arc<Self> {
        Self::ready_with_identity(label, Some(IDENTITY), messages)
    }

    fn ready_without_identity(label: &str, messages: &[&str]) -> Arc<Self> {
        Self::ready_with_identity(label, None, messages)
    }

    fn ready_with_identity(label: &str, identity: Option<&str>, messages: &[&str]) -> Arc<Self> {
        let target_id = target_id_for(label, identity);
        let active = VisibleConversation {
            target_id: target_id.clone(),
            label: label.to_owned(),
            identity: identity.map(str::to_owned),
            messages: messages
                .iter()
                .map(|message| SecretBytes::from_text(*message))
                .collect(),
            draft: SecretBytes::from_text(""),
            send_control_available: true,
        };
        Arc::new(Self {
            state: Mutex::new(FakeState {
                observation: UiObservation {
                    state: DesktopConnectorState::Ready,
                    reason: DesktopReasonCode::None,
                    app_version: Some("4.2.1".into()),
                    locked: false,
                    trusted: true,
                    app_running: true,
                    traversal: crate::readiness::AxTraversalStatus::Complete,
                    node_count: 3,
                    visible_row_count: 1,
                    composer_status: crate::readiness::ComposerStatus::Empty,
                    send_control_count: 1,
                    conversations: vec![VisibleTarget {
                        target_id,
                        label: label.to_owned(),
                        identity: identity.map(str::to_owned),
                    }],
                    active: Some(active),
                },
                draft: SecretBytes::from_text(""),
                set_mode: SetMode::Exact,
                set_calls: 0,
                click_calls: 0,
                switch_after_set: None,
                click_draft_override: None,
                send_bubble: SendBubble::AppendExact,
                click_effect: ClickEffect::None,
            }),
            observations: AtomicUsize::new(0),
        })
    }

    fn set_observation(&self, observation: UiObservation) {
        self.state.lock().unwrap().observation = observation;
    }

    /// Ready observation whose tree collected `count` send controls. The
    /// per-conversation availability flag mirrors the connector: a control is
    /// available only when exactly one was collected.
    fn ready_with_send_control_count(count: usize) -> Arc<Self> {
        let ui = Self::ready("send-control-count-contact", &[]);
        let mut state = ui.state.lock().unwrap();
        state.observation.send_control_count = count;
        if let Some(active) = state.observation.active.as_mut() {
            active.send_control_available = count == 1;
        }
        drop(state);
        ui
    }

    fn blocked(state: DesktopConnectorState, reason: DesktopReasonCode) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(FakeState {
                observation: UiObservation::blocked(state, reason),
                draft: SecretBytes::from_text(""),
                set_mode: SetMode::Exact,
                set_calls: 0,
                click_calls: 0,
                switch_after_set: None,
                click_draft_override: None,
                send_bubble: SendBubble::AppendExact,
                click_effect: ClickEffect::None,
            }),
            observations: AtomicUsize::new(0),
        })
    }

    fn set_mode(&self, mode: SetMode) {
        self.state.lock().unwrap().set_mode = mode;
    }

    fn switch_target_after_set(&self, target_id: String) {
        self.state.lock().unwrap().switch_after_set = Some(target_id);
    }

    fn replace_draft_before_click(&self, draft: &str) {
        self.state.lock().unwrap().click_draft_override = Some(SecretBytes::from_text(draft));
    }

    fn set_send_bubble(&self, bubble: SendBubble) {
        self.state.lock().unwrap().send_bubble = bubble;
    }

    fn set_click_effect(&self, effect: ClickEffect) {
        self.state.lock().unwrap().click_effect = effect;
    }

    fn add_duplicate_target(&self, label: &str, identity: &str) {
        self.state
            .lock()
            .unwrap()
            .observation
            .conversations
            .push(VisibleTarget {
                target_id: target_id_for(label, Some(identity)),
                label: label.to_owned(),
                identity: Some(identity.to_owned()),
            });
    }

    fn counts(&self) -> (usize, usize) {
        let state = self.state.lock().unwrap();
        (state.set_calls, state.click_calls)
    }
}

impl DesktopUi for FakeUi {
    fn observe(&self) -> UiObservation {
        self.observations.fetch_add(1, Ordering::SeqCst);
        let mut state = self.state.lock().unwrap();
        let draft = state.draft.clone();
        if let Some(active) = state.observation.active.as_mut() {
            active.draft = draft.clone();
        }
        state.observation.composer_status = if draft.is_empty() {
            crate::readiness::ComposerStatus::Empty
        } else {
            crate::readiness::ComposerStatus::NonEmpty
        };
        state.observation.clone()
    }

    fn set_draft(
        &self,
        target_id: &str,
        body: &SecretBytes,
    ) -> Result<(), emo_core::DesktopFailure> {
        let mut state = self.state.lock().unwrap();
        if state
            .observation
            .active
            .as_ref()
            .map(|active| active.target_id.as_str())
            != Some(target_id)
        {
            return Err(emo_core::DesktopFailure::new(
                DesktopConnectorState::Error,
                DesktopReasonCode::ActiveTargetMismatch,
            ));
        }
        state.set_calls += 1;
        match state.set_mode {
            SetMode::Exact => state.draft = body.clone(),
            SetMode::Drop => {}
            SetMode::Replace => state.draft = SecretBytes::from_text("replaced-by-ui"),
        }
        if let Some(target) = state.switch_after_set.take()
            && let Some(active) = state.observation.active.as_mut()
        {
            active.target_id = target;
        }
        Ok(())
    }

    fn click_send(
        &self,
        target_id: &str,
        expected_draft: &SecretBytes,
    ) -> Result<(), emo_core::DesktopFailure> {
        let mut state = self.state.lock().unwrap();
        if state
            .observation
            .active
            .as_ref()
            .map(|active| active.target_id.as_str())
            != Some(target_id)
        {
            return Err(emo_core::DesktopFailure::new(
                DesktopConnectorState::Error,
                DesktopReasonCode::ActiveTargetMismatch,
            ));
        }
        if let Some(override_draft) = state.click_draft_override.take() {
            state.draft = override_draft;
        }
        if state.draft.as_bytes() != expected_draft.as_bytes() {
            return Err(emo_core::DesktopFailure::new(
                DesktopConnectorState::Error,
                DesktopReasonCode::DraftMismatch,
            ));
        }
        state.click_calls += 1;
        state.draft = SecretBytes::from_text("");
        let bubble = state.send_bubble;
        let effect = state.click_effect.clone();
        if let Some(active) = state.observation.active.as_mut() {
            match bubble {
                SendBubble::AppendExact => active.messages.push(expected_draft.clone()),
                SendBubble::AppendWrong => active
                    .messages
                    .push(SecretBytes::from_text("unexpected bubble")),
                SendBubble::AppendExactTwice => {
                    active.messages.push(expected_draft.clone());
                    active.messages.push(expected_draft.clone());
                }
                SendBubble::None => {}
            }
        }
        match effect {
            ClickEffect::None => {}
            ClickEffect::SwitchTarget(target_id) => {
                if let Some(active) = state.observation.active.as_mut() {
                    active.target_id = target_id;
                }
            }
            ClickEffect::LoseActive => {
                state.observation.active = None;
            }
            ClickEffect::Block(new_state, reason) => {
                state.observation.state = new_state;
                state.observation.reason = reason;
            }
        }
        Ok(())
    }

    fn clear_draft(&self, target_id: &str) -> Result<(), emo_core::DesktopFailure> {
        let mut state = self.state.lock().unwrap();
        if state
            .observation
            .active
            .as_ref()
            .map(|active| active.target_id.as_str())
            != Some(target_id)
        {
            return Err(emo_core::DesktopFailure::new(
                DesktopConnectorState::Error,
                DesktopReasonCode::ActiveTargetMismatch,
            ));
        }
        state.set_calls += 1;
        state.draft = SecretBytes::from_text("");
        Ok(())
    }
}

fn config(allowed: &[&str]) -> WeChatDesktopConfig {
    WeChatDesktopConfig::new(
        "/Applications/WeChat.app",
        "4.2.",
        allowed.iter().map(|value| (*value).to_owned()),
        Duration::from_millis(250),
    )
    .expect("test version prefix must be valid")
}

fn channel(ui: &Arc<FakeUi>, allowed: &[&str]) -> Arc<WeChatDesktopChannel> {
    WeChatDesktopChannel::with_ui(config(allowed), Arc::clone(ui) as Arc<dyn DesktopUi>)
}

#[test]
fn ready_state_exposes_capabilities_but_requires_send_allowlist() {
    let ui = FakeUi::ready("Alice", &["hello"]);
    let closed = channel(&ui, &[]);
    let status = DesktopConnector::status(closed.as_ref());
    assert_eq!(status.state, DesktopConnectorState::Ready);
    assert!(status.capabilities.list_visible_conversations);
    assert!(status.capabilities.read_visible_conversation);
    assert!(!status.capabilities.send_text);

    let open = channel(&ui, &["wechat:any"]);
    let status = DesktopConnector::status(open.as_ref());
    assert!(status.capabilities.send_text);
}

#[test]
fn desktop_status_diagnostics_are_process_specific_and_metadata_only() {
    let label = "diagnostic-contact-canary";
    let body = "diagnostic-body-canary";
    let ui = FakeUi::ready(label, &[body]);
    let channel = channel(&ui, &[]);
    let status = DesktopConnector::status(channel.as_ref());
    let diagnostics = status
        .diagnostics
        .as_ref()
        .expect("ready status must expose diagnostics");

    assert_eq!(diagnostics.observer_process_id, std::process::id());
    assert_eq!(
        diagnostics.traversal,
        crate::readiness::AxTraversalStatus::Complete
    );
    assert!(diagnostics.ax_tree_complete);
    assert_eq!(diagnostics.node_count, 3);
    assert_eq!(diagnostics.visible_row_count, 1);
    assert_eq!(diagnostics.conversation_count, 1);
    assert_eq!(diagnostics.identity_count, 1);
    assert_eq!(diagnostics.selected_count, 1);
    assert_eq!(diagnostics.composer_empty, Some(true));
    assert_eq!(diagnostics.send_control_count, 1);
    assert!(diagnostics.send_structure_ready);
    assert!(
        diagnostics
            .gates
            .iter()
            .all(|gate| { gate.status == emo_core::DesktopGateStatus::Pass })
    );

    for rendered in [
        format!("{status:?}"),
        serde_json::to_string(&status).unwrap(),
    ] {
        assert!(!rendered.contains(label));
        assert!(!rendered.contains(body));
        assert!(!rendered.contains(IDENTITY));
    }
}

#[test]
fn send_control_count_reports_the_real_number_and_the_gate_requires_exactly_one() {
    for count in [0_usize, 1, 2, 3] {
        let ui = FakeUi::ready_with_send_control_count(count);
        let channel = channel(&ui, &[]);
        let status = DesktopConnector::status(channel.as_ref());
        let diagnostics = status
            .diagnostics
            .as_ref()
            .expect("status must expose structural diagnostics");

        assert_eq!(
            diagnostics.send_control_count, count,
            "diagnostic must report the collected count for {count} controls"
        );
        let gate = diagnostics
            .gates
            .iter()
            .find(|gate| gate.name == "one_send_control")
            .expect("send-control gate must be present");
        if count == 1 {
            assert_eq!(gate.status, emo_core::DesktopGateStatus::Pass);
            assert!(diagnostics.send_structure_ready);
        } else {
            assert_eq!(gate.status, emo_core::DesktopGateStatus::Blocked);
            assert!(
                !diagnostics.send_structure_ready,
                "{count} send controls must never satisfy the exactly-one gate"
            );
        }
    }
}

#[test]
fn incomplete_traversal_blocks_daemon_structural_diagnostics() {
    let ui = FakeUi::ready("Alice", &["hello"]);
    let mut observation = ui.observe();
    observation.traversal = crate::readiness::AxTraversalStatus::NodeBudgetExhausted;
    ui.set_observation(observation);
    let channel = channel(&ui, &[]);
    let status = DesktopConnector::status(channel.as_ref());
    let diagnostics = status
        .diagnostics
        .expect("blocked status must expose diagnostics");

    assert_eq!(diagnostics.observer_process_id, std::process::id());
    assert!(!diagnostics.ax_tree_complete);
    assert!(!diagnostics.send_structure_ready);
    assert!(diagnostics.gates.iter().any(|gate| {
        gate.name == "ax_tree_complete" && gate.status == emo_core::DesktopGateStatus::Blocked
    }));
}

#[test]
fn blocked_states_are_reported_instead_of_empty_results() {
    for (state, reason) in [
        (
            DesktopConnectorState::NeedsPermission,
            DesktopReasonCode::AccessibilityPermissionDenied,
        ),
        (
            DesktopConnectorState::AppNotRunning,
            DesktopReasonCode::AppNotRunning,
        ),
        (
            DesktopConnectorState::Locked,
            DesktopReasonCode::ScreenLocked,
        ),
        (
            DesktopConnectorState::UnsupportedVersion,
            DesktopReasonCode::UnsupportedAppVersion,
        ),
        (
            DesktopConnectorState::Error,
            DesktopReasonCode::UiStructureUnrecognized,
        ),
    ] {
        let ui = FakeUi::blocked(state, reason);
        let channel = channel(&ui, &["wechat:any"]);
        let status = DesktopConnector::status(channel.as_ref());
        assert_eq!(status.state, state);
        assert_eq!(status.reason, reason);
        assert!(!status.capabilities.list_visible_conversations);
        let failure = DesktopConnector::list_visible_conversations(channel.as_ref()).unwrap_err();
        assert_eq!(failure.state, state);
        assert_eq!(failure.reason, reason);
        let failure = channel
            .send_text_verified_explicit("wechat:any", "any", &SecretBytes::from_text("reply"))
            .unwrap_err();
        assert_eq!(failure.state, state);
        assert_eq!(failure.reason, reason);
        assert_eq!(
            ui.counts(),
            (0, 0),
            "a blocked connector must not touch the UI"
        );
    }
}

#[test]
fn connector_states_transition_and_are_rechecked_after_unlock() {
    let ui = FakeUi::ready("Alice", &["hello"]);
    let target = target_id_for("Alice", Some(IDENTITY));
    let channel = channel(&ui, &[&target]);

    let ready = ui.state.lock().unwrap().observation.clone();
    ui.state.lock().unwrap().observation = UiObservation::blocked(
        DesktopConnectorState::Locked,
        DesktopReasonCode::ScreenLocked,
    );
    assert_eq!(
        DesktopConnector::status(channel.as_ref()).state,
        DesktopConnectorState::Locked
    );
    assert!(DesktopConnector::read_visible_conversation(channel.as_ref()).is_err());

    ui.state.lock().unwrap().observation = UiObservation::blocked(
        DesktopConnectorState::NeedsPermission,
        DesktopReasonCode::AccessibilityPermissionDenied,
    );
    assert_eq!(
        DesktopConnector::status(channel.as_ref()).state,
        DesktopConnectorState::NeedsPermission
    );

    ui.set_observation(ready.clone());
    let status = DesktopConnector::status(channel.as_ref());
    assert_eq!(status.state, DesktopConnectorState::Ready);
    assert_eq!(status.app_version.as_deref(), Some("4.2.1"));
    assert_eq!(
        DesktopConnector::read_visible_conversation(channel.as_ref())
            .unwrap()
            .messages
            .len(),
        1
    );

    let mut unsupported = ready;
    unsupported.state = DesktopConnectorState::UnsupportedVersion;
    unsupported.reason = DesktopReasonCode::UnsupportedAppVersion;
    unsupported.active = None;
    ui.set_observation(unsupported);
    assert_eq!(
        DesktopConnector::status(channel.as_ref()).state,
        DesktopConnectorState::UnsupportedVersion
    );
}

#[test]
fn target_verification_is_fail_closed() {
    let ui = FakeUi::ready("Alice", &["hello"]);
    let target = target_id_for("Alice", Some(IDENTITY));
    let channel = channel(&ui, &[&target]);
    let sent = channel
        .send_text_verified(&target, "Alice", &SecretBytes::from_text("reply"))
        .unwrap();
    assert_eq!(sent.channel, "wechat");
    assert_eq!(sent.conversation_id, target);

    let wrong = target_id_for("Bob", Some(IDENTITY));
    let failure = channel
        .send_text_verified(&wrong, "Alice", &SecretBytes::from_text("reply"))
        .unwrap_err();
    assert_eq!(failure.reason, DesktopReasonCode::SendTargetNotAllowed);
    let (sets, clicks) = ui.counts();
    assert_eq!(
        (sets, clicks),
        (1, 1),
        "the rejected target must not touch the UI"
    );
}

#[test]
fn active_target_mismatch_fails_before_writing_the_draft() {
    let ui = FakeUi::ready("Alice", &["hello"]);
    let target = target_id_for("Alice", Some(IDENTITY));
    let channel = channel(&ui, &[&target]);
    let mut observation = ui.state.lock().unwrap().observation.clone();
    observation.active.as_mut().unwrap().target_id = target_id_for("Bob", Some(IDENTITY));
    ui.state.lock().unwrap().observation = observation;
    let failure = channel
        .send_text_verified(&target, "Alice", &SecretBytes::from_text("reply"))
        .unwrap_err();
    assert_eq!(failure.reason, DesktopReasonCode::ActiveTargetMismatch);
    assert_eq!(ui.counts(), (0, 0));
}

#[test]
fn existing_unrelated_draft_is_not_overwritten() {
    let ui = FakeUi::ready("Alice", &["hello"]);
    ui.state.lock().unwrap().draft = SecretBytes::from_text("user was typing");
    let target = target_id_for("Alice", Some(IDENTITY));
    let channel = channel(&ui, &[&target]);
    let failure = channel
        .send_text_verified(&target, "Alice", &SecretBytes::from_text("reply"))
        .unwrap_err();
    assert_eq!(failure.reason, DesktopReasonCode::DraftNotEmpty);
    assert_eq!(ui.counts(), (0, 0));
}

#[test]
fn exact_draft_is_verified_before_send() {
    let ui = FakeUi::ready("Alice", &["hello"]);
    ui.set_mode(SetMode::Replace);
    let target = target_id_for("Alice", Some(IDENTITY));
    let channel = channel(&ui, &[&target]);
    let failure = channel
        .send_text_verified(&target, "Alice", &SecretBytes::from_text("reply"))
        .unwrap_err();
    assert_eq!(failure.reason, DesktopReasonCode::DraftMismatch);
    let (sets, clicks) = ui.counts();
    assert!(sets >= 1, "the composer was inspected");
    assert_eq!(clicks, 0, "send must not be clicked when the draft differs");
}

#[test]
fn draft_that_does_not_arrive_fails_closed() {
    let ui = FakeUi::ready("Alice", &["hello"]);
    ui.set_mode(SetMode::Drop);
    let target = target_id_for("Alice", Some(IDENTITY));
    let channel = channel(&ui, &[&target]);
    let failure = channel
        .send_text_verified(&target, "Alice", &SecretBytes::from_text("reply"))
        .unwrap_err();
    assert_eq!(failure.reason, DesktopReasonCode::DraftMismatch);
    assert_eq!(ui.counts().1, 0);
}

#[test]
fn target_switch_after_writing_the_draft_prevents_send() {
    let ui = FakeUi::ready("Alice", &["hello"]);
    let target = target_id_for("Alice", Some(IDENTITY));
    ui.switch_target_after_set(target_id_for("Bob", Some(IDENTITY)));
    let channel = channel(&ui, &[&target]);
    let failure = channel
        .send_text_verified(&target, "Alice", &SecretBytes::from_text("reply"))
        .unwrap_err();
    assert!(
        matches!(
            failure.reason,
            DesktopReasonCode::DraftMismatch | DesktopReasonCode::ActiveTargetMismatch
        ),
        "a switched conversation must not be sent to: {:?}",
        failure.reason
    );
    assert_eq!(
        ui.counts().1,
        0,
        "send must not be pressed after the target changed"
    );
}

#[test]
fn draft_change_between_verification_and_press_prevents_send() {
    let ui = FakeUi::ready("Alice", &["hello"]);
    let target = target_id_for("Alice", Some(IDENTITY));
    ui.replace_draft_before_click("someone-else-draft");
    let channel = channel(&ui, &[&target]);
    let failure = channel
        .send_text_verified(&target, "Alice", &SecretBytes::from_text("reply"))
        .unwrap_err();
    assert_eq!(failure.reason, DesktopReasonCode::DraftMismatch);
    assert_eq!(ui.counts().1, 0);
}

#[test]
fn send_requires_a_single_available_send_control() {
    let ui = FakeUi::ready("Alice", &["hello"]);
    ui.state
        .lock()
        .unwrap()
        .observation
        .active
        .as_mut()
        .unwrap()
        .send_control_available = false;
    let target = target_id_for("Alice", Some(IDENTITY));
    let channel = channel(&ui, &[&target]);
    let failure = channel
        .send_text_verified(&target, "Alice", &SecretBytes::from_text("reply"))
        .unwrap_err();
    assert_eq!(failure.reason, DesktopReasonCode::SendControlUnavailable);
    assert_eq!(ui.counts(), (0, 0));
}

#[test]
fn list_and_read_expose_hashed_targets_without_debugging_labels() {
    let ui = FakeUi::ready("Secret Contact", &["body must stay in memory"]);
    let channel = channel(&ui, &[]);
    let targets = DesktopConnector::list_visible_conversations(channel.as_ref()).unwrap();
    assert_eq!(targets.len(), 1);
    assert!(targets[0].target_id.starts_with("wechat:"));
    assert!(!format!("{:?}", targets[0]).contains("Secret Contact"));

    let view = DesktopConnector::read_visible_conversation(channel.as_ref()).unwrap();
    assert_eq!(view.messages.len(), 1);
    assert_eq!(
        view.messages[0].text.as_deref(),
        Some("body must stay in memory")
    );
    let debug = format!("{view:?}");
    assert!(!debug.contains("Secret Contact"));
    assert!(!debug.contains("body must stay in memory"));
    assert!(debug.contains("redacted"));
}

#[test]
fn sending_uses_the_channel_sender_contract() {
    let ui = FakeUi::ready("Alice", &["hello"]);
    let target = target_id_for("Alice", Some(IDENTITY));
    let channel = channel(&ui, &[&target]);
    let sent = tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(emo_core::ChannelSender::send_text(
            channel.as_ref(),
            &target,
            &SecretBytes::from_text("reply"),
            None,
        ))
        .unwrap();
    assert_eq!(sent.size, 5);
}

#[test]
fn channel_sender_does_not_bypass_the_send_allowlist() {
    let ui = FakeUi::ready("Alice", &["hello"]);
    let target = target_id_for("Alice", Some(IDENTITY));
    let channel = channel(&ui, &[]);
    let error = tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(emo_core::ChannelSender::send_text(
            channel.as_ref(),
            &target,
            &SecretBytes::from_text("reply"),
            None,
        ))
        .unwrap_err();
    match error {
        emo_core::EmoError::Desktop { state, reason } => {
            assert_eq!(state, DesktopConnectorState::Error);
            assert_eq!(reason, DesktopReasonCode::SendTargetNotAllowed);
        }
        other => panic!("unexpected error: {other:?}"),
    }
    assert_eq!(ui.counts(), (0, 0));
}

#[test]
fn channel_info_marks_unsupported_operations() {
    let ui = FakeUi::ready("Alice", &["hello"]);
    let target = target_id_for("Alice", Some(IDENTITY));
    let channel = channel(&ui, &[&target]);
    let info = Channel::info(channel.as_ref());
    assert!(info.connected);
    assert!(info.can_send_text);
    assert!(!info.can_send_file);
    assert!(!info.can_download);
}

#[test]
fn production_constructor_reports_paused_operations() {
    let ui = FakeUi::ready("Alice", &["synthetic body"]);
    let target = target_id_for("Alice", Some(IDENTITY));
    let channel =
        WeChatDesktopChannel::new(config(&[&target]), Arc::clone(&ui) as Arc<dyn DesktopUi>);
    let status = DesktopConnector::status(channel.as_ref());
    assert_eq!(status.state, DesktopConnectorState::Ready);
    assert_eq!(status.reason, DesktopReasonCode::DesktopOperationsPaused);
    let info = channel.info();
    assert!(!info.connected);
    assert!(info.degraded);
    assert_eq!(
        info.readiness,
        Some(ChannelReadiness::ImplementedButUnverified)
    );
    assert!(!status.capabilities.list_visible_conversations);
    assert!(!status.capabilities.read_visible_conversation);
    assert!(!status.capabilities.send_text);
    let failure = DesktopConnector::list_visible_conversations(channel.as_ref()).unwrap_err();
    assert_eq!(failure.reason, DesktopReasonCode::DesktopOperationsPaused);
    let read = DesktopConnector::read_visible_conversation(channel.as_ref()).unwrap_err();
    assert_eq!(read.reason, DesktopReasonCode::DesktopOperationsPaused);
    let send = tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(ChannelSender::send_text(
            channel.as_ref(),
            &target,
            &SecretBytes::from_text("synthetic body"),
            None,
        ))
        .unwrap_err();
    assert!(matches!(
        send,
        emo_core::EmoError::Desktop {
            reason: DesktopReasonCode::DesktopOperationsPaused,
            ..
        }
    ));
    let event = tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(async { timeout(Duration::from_secs(1), channel.next_event()).await })
        .unwrap();
    assert!(event.is_none());
}

#[test]
fn observation_redacts_ui_text() {
    let ui = FakeUi::ready("Secret Contact", &["top secret body"]);
    let debug = format!("{:?}", ui.observe());
    assert!(!debug.contains("Secret Contact"));
    assert!(!debug.contains("top secret body"));
    assert!(debug.contains("label_len"));
}

#[test]
fn target_ids_are_stable_hashes_and_trim_whitespace() {
    assert_eq!(
        target_id_for(" Alice ", Some(IDENTITY)),
        target_id_for("Alice", Some(IDENTITY))
    );
    assert_ne!(
        target_id_for("Alice", Some(IDENTITY)),
        target_id_for("Bob", Some(IDENTITY))
    );
    assert_ne!(
        target_id_for("Alice", Some("identity-a")),
        target_id_for("Alice", Some("identity-b")),
        "a lookalike label must not share an allowlist id"
    );
    assert!(!target_id_for("Alice", Some(IDENTITY)).contains("Alice"));
}

#[tokio::test]
async fn repeated_observations_do_not_redeliver_visible_messages() {
    let ui = FakeUi::ready("Alice", &["stable body"]);
    let channel = channel(&ui, &[]);

    let first = timeout(Duration::from_secs(2), channel.next_event())
        .await
        .unwrap()
        .expect("the first visible message must be delivered");
    assert!(
        timeout(Duration::from_millis(750), channel.next_event())
            .await
            .is_err(),
        "the same visible message must not redeliver"
    );

    let mut changed = ui.state.lock().unwrap().observation.clone();
    changed.active.as_mut().unwrap().messages = vec![SecretBytes::from_text("new body")];
    ui.set_observation(changed);

    let next = timeout(Duration::from_secs(2), channel.next_event())
        .await
        .unwrap()
        .expect("a changed visible message must be delivered");
    assert_ne!(next.envelope.message_id, first.envelope.message_id);
}

#[tokio::test]
async fn visible_reorder_and_drop_from_top_do_not_redeliver() {
    let ui = FakeUi::ready("Alice", &["A", "B", "C", "D"]);
    let channel = channel(&ui, &[]);
    for _ in 0..4 {
        let event = timeout(Duration::from_secs(2), channel.next_event())
            .await
            .unwrap()
            .expect("A, B, C and D must be delivered once");
        assert!(event.envelope.message_id.starts_with("visible-"));
    }

    fn set_messages(ui: &FakeUi, messages: &[&str]) {
        let mut observation = ui.state.lock().unwrap().observation.clone();
        observation.active.as_mut().unwrap().messages = messages
            .iter()
            .map(|body| SecretBytes::from_text(*body))
            .collect();
        ui.set_observation(observation);
    }

    set_messages(&ui, &["B", "C", "D"]);
    assert!(
        timeout(Duration::from_millis(750), channel.next_event())
            .await
            .is_err(),
        "dropping A from the top must not redeliver the rest"
    );

    set_messages(&ui, &["D", "C", "B"]);
    assert!(
        timeout(Duration::from_millis(750), channel.next_event())
            .await
            .is_err(),
        "reordering visible messages must not redeliver them"
    );
}

#[tokio::test]
async fn same_slot_a_to_b_to_a_is_delivered_twice_with_distinct_ids() {
    let ui = FakeUi::ready("Alice", &["A"]);
    let channel = channel(&ui, &[]);
    let first = timeout(Duration::from_secs(2), channel.next_event())
        .await
        .unwrap()
        .unwrap();

    let mut observation = ui.state.lock().unwrap().observation.clone();
    observation.active.as_mut().unwrap().messages = vec![SecretBytes::from_text("B")];
    ui.set_observation(observation);
    let second = timeout(Duration::from_secs(2), channel.next_event())
        .await
        .unwrap()
        .unwrap();

    let mut observation = ui.state.lock().unwrap().observation.clone();
    observation.active.as_mut().unwrap().messages = vec![SecretBytes::from_text("A")];
    ui.set_observation(observation);
    let third = timeout(Duration::from_secs(2), channel.next_event())
        .await
        .unwrap()
        .unwrap();

    let ids = [
        first.envelope.message_id,
        second.envelope.message_id,
        third.envelope.message_id,
    ];
    assert_eq!(
        ids.iter().collect::<std::collections::HashSet<_>>().len(),
        3
    );
}

#[test]
fn read_view_uses_requested_target_and_distinct_opaque_ids() {
    let ui = FakeUi::ready("Alice", &["A", "A", "B"]);
    let channel = channel(&ui, &[]);
    let target = target_id_for("Alice", Some(IDENTITY));
    let view = DesktopConnector::read_visible_conversation(channel.as_ref()).unwrap();
    assert_eq!(view.target_id, target);
    assert_eq!(view.messages.len(), 3);
    let ids: Vec<_> = view
        .messages
        .iter()
        .map(|message| &message.envelope.message_id)
        .collect();
    assert_eq!(
        ids.iter().collect::<std::collections::HashSet<_>>().len(),
        3
    );
    for message in &view.messages {
        assert_eq!(message.envelope.conversation_id, target);
    }
}

#[test]
fn label_only_targets_are_listed_but_cannot_send() {
    let ui = FakeUi::ready_without_identity("Alice", &["hello"]);
    let target = target_id_for("Alice", None);
    let channel = channel(&ui, &[&target]);
    let status = DesktopConnector::status(channel.as_ref());
    assert!(status.capabilities.list_visible_conversations);
    assert!(
        !status.capabilities.send_text,
        "no stable client identity means send must not be advertised"
    );
    let failure = channel
        .send_text_verified(&target, "Alice", &SecretBytes::from_text("reply"))
        .unwrap_err();
    assert_eq!(failure.reason, DesktopReasonCode::UnstableTargetIdentity);
    assert_eq!(ui.counts(), (0, 0));
}

#[test]
fn explicit_target_is_sent_only_to_the_matching_conversation() {
    let ui = FakeUi::ready("Alice", &["hello"]);
    let target = target_id_for("Alice", Some(IDENTITY));
    let channel = channel(&ui, &[&target]);
    let sent = channel
        .send_text_verified_explicit(&target, "  Alice  ", &SecretBytes::from_text("reply"))
        .unwrap();
    assert_eq!(sent.conversation_id, target);
    assert_eq!(
        ui.state
            .lock()
            .unwrap()
            .observation
            .active
            .as_ref()
            .unwrap()
            .messages
            .len(),
        2,
        "the fixture must show the newly appended outgoing bubble"
    );
}

#[test]
fn missing_visible_target_is_rejected_before_touching_the_ui() {
    let ui = FakeUi::ready("Alice", &["hello"]);
    ui.state.lock().unwrap().observation.conversations.clear();
    let target = target_id_for("Alice", Some(IDENTITY));
    let channel = channel(&ui, &[&target]);
    let failure = channel
        .send_text_verified_explicit(&target, "Alice", &SecretBytes::from_text("reply"))
        .unwrap_err();
    assert_eq!(failure.reason, DesktopReasonCode::DesktopTargetNotFound);
    assert_eq!(ui.counts(), (0, 0));
}

#[test]
fn duplicate_display_label_is_rejected_before_touching_the_ui() {
    let ui = FakeUi::ready("Alice", &["hello"]);
    ui.add_duplicate_target("Alice", "other-identity");
    let target = target_id_for("Alice", Some(IDENTITY));
    let channel = channel(&ui, &[&target]);
    let failure = channel
        .send_text_verified_explicit(&target, "Alice", &SecretBytes::from_text("reply"))
        .unwrap_err();
    assert_eq!(failure.reason, DesktopReasonCode::DesktopTargetAmbiguous);
    assert_eq!(ui.counts(), (0, 0));
}

#[test]
fn unknown_caller_label_is_not_found_before_active_mismatch() {
    // The UI is Ready and the requested id is the active conversation, but the
    // caller's label names no visible row. Name resolution runs first, so this
    // reaches DesktopTargetNotFound on a real observation.
    let ui = FakeUi::ready("Alice", &["hello"]);
    let target = target_id_for("Alice", Some(IDENTITY));
    let channel = channel(&ui, &[&target]);
    let failure = channel
        .send_text_verified_explicit(&target, "Bob", &SecretBytes::from_text("reply"))
        .unwrap_err();
    assert_eq!(failure.reason, DesktopReasonCode::DesktopTargetNotFound);
    assert_eq!(ui.counts(), (0, 0));
}

#[test]
fn empty_caller_label_is_rejected_as_a_missing_explicit_target() {
    let ui = FakeUi::ready("Alice", &["hello"]);
    let target = target_id_for("Alice", Some(IDENTITY));
    let channel = channel(&ui, &[&target]);
    let failure = channel
        .send_text_verified_explicit(&target, "   ", &SecretBytes::from_text("reply"))
        .unwrap_err();
    assert_eq!(
        failure.reason,
        DesktopReasonCode::ExplicitTargetLabelRequired
    );
    assert_eq!(ui.counts(), (0, 0));
}

#[test]
fn caller_id_must_match_the_label_owner() {
    let ui = FakeUi::ready("Alice", &["hello"]);
    let expected = target_id_for("Alice", Some(IDENTITY));
    let lookalike = target_id_for("Alice", Some("other-identity"));
    let channel = channel(&ui, &[&expected, &lookalike]);
    let failure = channel
        .send_text_verified_explicit(&lookalike, "Alice", &SecretBytes::from_text("reply"))
        .unwrap_err();
    assert_eq!(failure.reason, DesktopReasonCode::ActiveTargetMismatch);
    assert_eq!(ui.counts(), (0, 0));
}

#[test]
fn post_press_unconfirmed_is_distinct_from_pre_press_rejection() {
    let pre_ui = FakeUi::ready("Alice", &["hello"]);
    pre_ui.add_duplicate_target("Alice", "other-identity");
    let target = target_id_for("Alice", Some(IDENTITY));
    let pre_channel = channel(&pre_ui, &[&target]);
    let pre_press = pre_channel
        .send_text_verified_explicit(&target, "Alice", &SecretBytes::from_text("reply"))
        .unwrap_err();
    assert_eq!(pre_press.reason, DesktopReasonCode::DesktopTargetAmbiguous);

    let post_ui = FakeUi::ready("Alice", &["hello"]);
    post_ui.set_click_effect(ClickEffect::LoseActive);
    let post_channel = channel(&post_ui, &[&target]);
    let post_press = post_channel
        .send_text_verified_explicit(&target, "Alice", &SecretBytes::from_text("reply"))
        .unwrap_err();
    assert_eq!(
        post_press.reason,
        DesktopReasonCode::SendConfirmationMissing
    );
    assert_ne!(post_press.reason, pre_press.reason);
    assert_ne!(post_press.reason, DesktopReasonCode::NoActiveConversation);
    assert_eq!(post_ui.counts().1, 1, "the press did happen");
}

#[test]
fn missing_outgoing_bubble_is_not_reported_as_sent() {
    let ui = FakeUi::ready("Alice", &["hello"]);
    ui.set_send_bubble(SendBubble::None);
    let target = target_id_for("Alice", Some(IDENTITY));
    let channel = channel(&ui, &[&target]);
    let failure = channel
        .send_text_verified_explicit(&target, "Alice", &SecretBytes::from_text("reply"))
        .unwrap_err();
    assert_eq!(failure.reason, DesktopReasonCode::SendConfirmationMissing);
    assert_ne!(failure.reason, DesktopReasonCode::SendUnverified);
    assert_ne!(failure.reason, DesktopReasonCode::SendTargetNotAllowed);
    assert_eq!(ui.counts().1, 1, "the press happened but is not proof");
}

#[test]
fn wrong_outgoing_bubble_is_not_reported_as_sent() {
    let ui = FakeUi::ready("Alice", &["hello"]);
    ui.set_send_bubble(SendBubble::AppendWrong);
    let target = target_id_for("Alice", Some(IDENTITY));
    let channel = channel(&ui, &[&target]);
    let failure = channel
        .send_text_verified_explicit(&target, "Alice", &SecretBytes::from_text("reply"))
        .unwrap_err();
    assert_eq!(failure.reason, DesktopReasonCode::SendConfirmationMissing);
}

#[test]
fn multiple_new_bubbles_are_not_a_unique_confirmation() {
    let ui = FakeUi::ready("Alice", &["hello"]);
    ui.set_send_bubble(SendBubble::AppendExactTwice);
    let target = target_id_for("Alice", Some(IDENTITY));
    let channel = channel(&ui, &[&target]);
    let failure = channel
        .send_text_verified_explicit(&target, "Alice", &SecretBytes::from_text("reply"))
        .unwrap_err();
    assert_eq!(failure.reason, DesktopReasonCode::SendConfirmationMissing);
}

#[test]
fn losing_focus_after_press_is_not_reported_as_sent() {
    let ui = FakeUi::ready("Alice", &["hello"]);
    ui.set_click_effect(ClickEffect::LoseActive);
    let target = target_id_for("Alice", Some(IDENTITY));
    let channel = channel(&ui, &[&target]);
    let failure = channel
        .send_text_verified_explicit(&target, "Alice", &SecretBytes::from_text("reply"))
        .unwrap_err();
    assert_eq!(failure.reason, DesktopReasonCode::SendConfirmationMissing);
    assert_ne!(failure.reason, DesktopReasonCode::NoActiveConversation);
    assert_eq!(ui.counts().1, 1);
}

#[test]
fn target_switch_after_press_is_not_reported_as_sent() {
    let ui = FakeUi::ready("Alice", &["hello"]);
    ui.set_click_effect(ClickEffect::SwitchTarget(target_id_for(
        "Bob",
        Some(IDENTITY),
    )));
    let target = target_id_for("Alice", Some(IDENTITY));
    let channel = channel(&ui, &[&target]);
    let failure = channel
        .send_text_verified_explicit(&target, "Alice", &SecretBytes::from_text("reply"))
        .unwrap_err();
    assert_eq!(failure.reason, DesktopReasonCode::SendConfirmationMissing);
    assert_ne!(failure.reason, DesktopReasonCode::ActiveTargetMismatch);
    assert_eq!(ui.counts().1, 1);
}

#[test]
fn state_change_after_press_is_not_reported_as_sent() {
    let ui = FakeUi::ready("Alice", &["hello"]);
    ui.set_click_effect(ClickEffect::Block(
        DesktopConnectorState::Locked,
        DesktopReasonCode::ScreenLocked,
    ));
    let target = target_id_for("Alice", Some(IDENTITY));
    let channel = channel(&ui, &[&target]);
    let failure = channel
        .send_text_verified_explicit(&target, "Alice", &SecretBytes::from_text("reply"))
        .unwrap_err();
    assert_eq!(failure.state, DesktopConnectorState::Locked);
    assert_eq!(failure.reason, DesktopReasonCode::SendConfirmationMissing);
    assert_ne!(failure.reason, DesktopReasonCode::ScreenLocked);
    assert_eq!(ui.counts().1, 1);
}

#[test]
fn send_failure_does_not_echo_the_label_or_body() {
    let ui = FakeUi::ready("Secret Contact", &["hello"]);
    ui.set_send_bubble(SendBubble::AppendWrong);
    let target = target_id_for("Secret Contact", Some(IDENTITY));
    let channel = channel(&ui, &[&target]);
    let failure = channel
        .send_text_verified_explicit(
            &target,
            "Secret Contact",
            &SecretBytes::from_text("secret body"),
        )
        .unwrap_err();
    let debug = format!("{failure:?}");
    assert!(!debug.contains("Secret Contact"));
    assert!(!debug.contains("secret body"));
    assert_eq!(failure.reason, DesktopReasonCode::SendConfirmationMissing);
}
