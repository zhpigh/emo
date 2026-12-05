use std::fmt;

use emo_core::{
    DesktopCapabilities, DesktopConnectorState, DesktopFailure, DesktopReasonCode, DesktopStatus,
    SecretBytes,
};

/// One UI-observed conversation. `label` is untrusted accessibility text and
/// must never be logged or persisted.
#[derive(Clone, PartialEq, Eq)]
pub struct VisibleTarget {
    pub target_id: String,
    pub label: String,
}

impl fmt::Debug for VisibleTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VisibleTarget")
            .field("target_id", &self.target_id)
            .field("label_len", &self.label.len())
            .finish()
    }
}

/// The currently visible conversation. Message bodies and the draft exist only
/// in this in-memory value.
#[derive(Clone, PartialEq, Eq)]
pub struct VisibleConversation {
    pub target_id: String,
    pub label: String,
    pub messages: Vec<SecretBytes>,
    pub draft: SecretBytes,
    pub send_control_available: bool,
}

impl fmt::Debug for VisibleConversation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VisibleConversation")
            .field("target_id", &self.target_id)
            .field("label_len", &self.label.len())
            .field("message_count", &self.messages.len())
            .field("draft_len", &self.draft.len())
            .field("send_control_available", &self.send_control_available)
            .finish()
    }
}

/// A complete accessibility observation. Implementations must set `state`
/// honestly; an empty `conversations` list while `state == Ready` means the
/// visible tree genuinely had no recognizable conversations, not that a
/// blocked state was hidden.
#[derive(Clone, PartialEq, Eq)]
pub struct UiObservation {
    pub state: DesktopConnectorState,
    pub reason: DesktopReasonCode,
    pub app_version: Option<String>,
    pub conversations: Vec<VisibleTarget>,
    pub active: Option<VisibleConversation>,
}

impl fmt::Debug for UiObservation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UiObservation")
            .field("state", &self.state)
            .field("reason", &self.reason)
            .field("app_version", &self.app_version)
            .field("conversations", &self.conversations)
            .field("active", &self.active)
            .finish()
    }
}

impl UiObservation {
    pub fn blocked(state: DesktopConnectorState, reason: DesktopReasonCode) -> Self {
        Self {
            state,
            reason,
            app_version: None,
            conversations: Vec::new(),
            active: None,
        }
    }

    pub fn failure(&self) -> DesktopFailure {
        DesktopFailure::new(self.state, self.reason)
    }
}

/// Platform-specific accessibility access. All methods must be fail-closed.
pub trait DesktopUi: Send + Sync {
    fn observe(&self) -> UiObservation;

    /// Replace the composer text. The caller re-observes and verifies the
    /// exact draft before clicking send.
    fn set_draft(&self, body: &SecretBytes) -> Result<(), DesktopFailure>;

    /// Activate the send control. The caller verifies target, draft, and the
    /// post-send draft-cleared state.
    fn click_send(&self) -> Result<(), DesktopFailure>;
}

pub fn status_from(
    connector: &str,
    observation: &UiObservation,
    send_allowlist_configured: bool,
) -> DesktopStatus {
    let capabilities = match observation.state {
        DesktopConnectorState::Ready => DesktopCapabilities::ready(send_allowlist_configured),
        _ => DesktopCapabilities::none(),
    };
    DesktopStatus::new(
        connector,
        observation.state,
        observation.reason,
        capabilities,
        observation.app_version.clone(),
    )
}

pub fn target_id_for(label: &str) -> String {
    let normalized = label.trim();
    let hash = emo_core::hash_bytes(normalized.as_bytes());
    format!("wechat-desktop:{}", &hash[..24])
}

pub fn sanitize_ui_text(value: &str, max_chars: usize) -> Option<String> {
    let cleaned: String = value
        .chars()
        .filter(|character| !character.is_control() || matches!(character, '\n' | '\t'))
        .take(max_chars)
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}
