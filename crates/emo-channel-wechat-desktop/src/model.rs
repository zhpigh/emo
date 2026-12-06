use std::fmt;

use emo_core::{
    DesktopCapabilities, DesktopConnectorState, DesktopFailure, DesktopReasonCode, DesktopStatus,
    SecretBytes,
};

use crate::readiness::ComposerStatus;

/// One UI-observed conversation. `label` is untrusted accessibility text and
/// must never be logged or persisted.
#[derive(Clone, PartialEq, Eq)]
pub struct VisibleTarget {
    pub target_id: String,
    pub label: String,
    /// Opaque accessibility identity supplied by the client, never a display
    /// name. `None` means the row cannot be distinguished from a lookalike
    /// conversation, so sending is refused.
    pub identity: Option<String>,
}

impl fmt::Debug for VisibleTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VisibleTarget")
            .field("target_id", &self.target_id)
            .field("label_len", &self.label.len())
            .field("identity_stable", &self.identity.is_some())
            .finish()
    }
}

/// The currently visible conversation. Message bodies and the draft exist only
/// in this in-memory value.
#[derive(Clone, PartialEq, Eq)]
pub struct VisibleConversation {
    pub target_id: String,
    pub label: String,
    /// Same opaque client identity as [`VisibleTarget::identity`]. Sending is
    /// refused when this is absent.
    pub identity: Option<String>,
    pub messages: Vec<SecretBytes>,
    pub draft: SecretBytes,
    pub send_control_available: bool,
}

impl fmt::Debug for VisibleConversation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VisibleConversation")
            .field("target_id", &self.target_id)
            .field("label_len", &self.label.len())
            .field("identity_stable", &self.identity.is_some())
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
    /// Number of sidebar rows observed before filtering rows without text.
    pub visible_row_count: usize,
    /// Composer state observed in the selected conversation, if any.
    pub composer_status: ComposerStatus,
    pub conversations: Vec<VisibleTarget>,
    pub active: Option<VisibleConversation>,
}

impl fmt::Debug for UiObservation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UiObservation")
            .field("state", &self.state)
            .field("reason", &self.reason)
            .field("app_version", &self.app_version)
            .field("visible_row_count", &self.visible_row_count)
            .field("composer_status", &self.composer_status)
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
            visible_row_count: 0,
            composer_status: ComposerStatus::Absent,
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

    /// Replace the composer text, but only after re-verifying inside the same
    /// accessibility snapshot that the active conversation is `target_id`.
    fn set_draft(&self, target_id: &str, body: &SecretBytes) -> Result<(), DesktopFailure>;

    /// Activate the send control, but only after re-verifying inside the same
    /// accessibility snapshot that the active conversation is `target_id` and
    /// that the composer still contains exactly `expected_draft`. The contract
    /// is fail-closed: an implementation must press nothing on any mismatch.
    fn click_send(
        &self,
        target_id: &str,
        expected_draft: &SecretBytes,
    ) -> Result<(), DesktopFailure>;

    /// Clear the composer only if the active conversation still matches
    /// `target_id`; never erase a draft belonging to another conversation.
    fn clear_draft(&self, target_id: &str) -> Result<(), DesktopFailure>;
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

/// Stable target id. A display label is attacker-controlled (a contact can
/// rename themselves, any group member can rename a group), so sending also
/// requires the client-supplied accessibility identity. When it is present the
/// id commits to both; when it is absent the label-only id is still returned
/// for listing, but the connector refuses to send to it.
pub fn target_id_for(label: &str, identity: Option<&str>) -> String {
    let normalized = label.trim();
    let mut material = Vec::with_capacity(normalized.len() + identity.map_or(0, str::len) + 1);
    material.extend_from_slice(normalized.as_bytes());
    material.push(0);
    if let Some(identity) = identity {
        material.extend_from_slice(identity.as_bytes());
    }
    let hash = emo_core::hash_bytes(&material);
    format!("wechat:{}", &hash[..24])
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
