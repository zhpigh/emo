use std::fmt;

use emo_core::{
    DesktopCapabilities, DesktopConnectorState, DesktopDiagnosticGate, DesktopFailure,
    DesktopGateStatus, DesktopReasonCode, DesktopStatus, DesktopStructuralDiagnostics, SecretBytes,
};

use crate::readiness::{
    AxReadinessInput, AxTraversalStatus, ComposerStatus, GateStatus, evaluate as evaluate_readiness,
};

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
    pub locked: bool,
    pub trusted: bool,
    pub app_running: bool,
    pub traversal: AxTraversalStatus,
    pub node_count: usize,
    /// Number of sidebar rows observed before filtering rows without text.
    pub visible_row_count: usize,
    /// Composer state observed in the selected conversation, if any.
    pub composer_status: ComposerStatus,
    /// Number of send controls collected in the observed tree. This is the
    /// real count, not a boolean projection: zero, one, two and three controls
    /// must be distinguishable in diagnostics. Metadata only; no labels.
    pub send_control_count: usize,
    pub conversations: Vec<VisibleTarget>,
    pub active: Option<VisibleConversation>,
}

impl fmt::Debug for UiObservation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UiObservation")
            .field("state", &self.state)
            .field("reason", &self.reason)
            .field("app_version", &self.app_version)
            .field("locked", &self.locked)
            .field("trusted", &self.trusted)
            .field("app_running", &self.app_running)
            .field("traversal", &self.traversal)
            .field("node_count", &self.node_count)
            .field("visible_row_count", &self.visible_row_count)
            .field("composer_status", &self.composer_status)
            .field("send_control_count", &self.send_control_count)
            .field("conversations", &self.conversations)
            .field("active", &self.active)
            .finish()
    }
}

impl UiObservation {
    pub fn blocked(state: DesktopConnectorState, reason: DesktopReasonCode) -> Self {
        Self::blocked_with_context(
            state,
            reason,
            None,
            state == DesktopConnectorState::Locked,
            false,
            false,
            0,
            AxTraversalStatus::NotAttempted,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn blocked_with_context(
        state: DesktopConnectorState,
        reason: DesktopReasonCode,
        app_version: Option<String>,
        locked: bool,
        trusted: bool,
        app_running: bool,
        node_count: usize,
        traversal: AxTraversalStatus,
    ) -> Self {
        Self {
            state,
            reason,
            app_version,
            locked,
            trusted,
            app_running,
            traversal,
            node_count,
            visible_row_count: 0,
            composer_status: ComposerStatus::Absent,
            send_control_count: 0,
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

    /// Whether the daemon should poll this adapter for inbound messages.
    fn polls_for_messages(&self) -> bool {
        true
    }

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
    supported_version_prefix: &str,
    operations_enabled: bool,
) -> DesktopStatus {
    let operations_paused =
        observation.state == DesktopConnectorState::Ready && !operations_enabled;
    let capabilities = if operations_paused {
        DesktopCapabilities::none()
    } else {
        match observation.state {
            DesktopConnectorState::Ready => DesktopCapabilities::ready(send_allowlist_configured),
            _ => DesktopCapabilities::none(),
        }
    };
    let identity_count = observation
        .conversations
        .iter()
        .filter(|target| target.identity.is_some())
        .count();
    let selected_count = usize::from(observation.active.is_some());
    // Keep the readiness gate on the existing boolean contract: exactly one
    // available control in the active conversation is required, and any
    // ambiguity still fails closed. The diagnostic below reports the real
    // collected count so zero, one, two and three controls remain distinguishable.
    let gated_send_controls = usize::from(
        observation
            .active
            .as_ref()
            .is_some_and(|active| active.send_control_available),
    );
    let composer_empty = match observation.composer_status {
        ComposerStatus::Empty => Some(true),
        ComposerStatus::NonEmpty => Some(false),
        ComposerStatus::Absent | ComposerStatus::Unreadable | ComposerStatus::Ambiguous => None,
    };
    let readiness = evaluate_readiness(AxReadinessInput {
        state_ready: observation.state == DesktopConnectorState::Ready,
        locked: observation.locked,
        trusted: observation.trusted,
        app_running: observation.app_running,
        app_version: observation.app_version.as_deref(),
        supported_version_prefix,
        traversal: observation.traversal,
        node_count: observation.node_count,
        visible_row_count: observation.visible_row_count,
        conversation_count: observation.conversations.len(),
        identity_count,
        selected_count,
        composer_status: observation.composer_status,
        send_controls: gated_send_controls,
    });
    let diagnostics = DesktopStructuralDiagnostics {
        observer_process_id: std::process::id(),
        traversal: observation.traversal,
        ax_tree_complete: observation.traversal == AxTraversalStatus::Complete
            && observation.node_count > 0,
        node_count: observation.node_count,
        visible_row_count: observation.visible_row_count,
        conversation_count: observation.conversations.len(),
        identity_count,
        selected_count,
        composer_empty,
        send_control_count: observation.send_control_count,
        send_structure_ready: readiness.send_structure_ready,
        gates: readiness
            .gates
            .into_iter()
            .map(|gate| DesktopDiagnosticGate {
                name: gate.name.to_owned(),
                status: match gate.status {
                    GateStatus::Pass => DesktopGateStatus::Pass,
                    GateStatus::Blocked => DesktopGateStatus::Blocked,
                    GateStatus::Unverified => DesktopGateStatus::Unverified,
                },
            })
            .collect(),
    };
    DesktopStatus::new(
        connector,
        observation.state,
        if operations_paused {
            DesktopReasonCode::DesktopOperationsPaused
        } else {
            observation.reason
        },
        capabilities,
        observation.app_version.clone(),
    )
    .with_diagnostics(diagnostics)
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
