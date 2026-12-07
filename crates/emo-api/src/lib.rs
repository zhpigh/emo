//! Shared, serializable collaboration contract for emo's second stage.
//!
//! This crate owns wire types and a deterministic, offline reference model of
//! the local collaboration state machine. It owns no channel connection, no
//! store, and no policy authority: the resident daemon remains the only
//! process that owns channels, sessions, approvals, and destination policy.
//!
//! The contract is metadata only. Session facts, handoff facts, and
//! operations carry references, states, revisions, and timestamps. Message
//! bodies never appear in a serializable type: transient payloads are
//! [`emo_core::SecretBytes`] values that deliberately have no `Serialize`
//! implementation, so no serializer can write a body to disk.

pub mod session;

use std::fmt;

use emo_core::SentRef;
use serde::{Deserialize, Serialize};

/// Version of the collaboration contract. Additive, backward-compatible
/// changes keep this number; incompatible wire changes bump it.
pub const COLLAB_CONTRACT_VERSION: u32 = 1;

/// Maximum length in bytes of any opaque reference carried by this contract.
pub const MAX_REF_BYTES: usize = 128;

/// Stable, content-free failure categories for collaboration operations.
///
/// Messages are diagnostic prose and are not part of the machine contract.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CollabError {
    #[error("session not found")]
    SessionNotFound,
    #[error("actor is not enrolled")]
    ActorNotEnrolled,
    #[error("actor was revoked")]
    ActorRevoked,
    #[error("actor may not see this session")]
    VisibilityDenied,
    #[error("operation is not valid for the current session state")]
    InvalidTransition,
    #[error("session revision does not match")]
    RevisionConflict,
    #[error("handoff is not addressed to this actor")]
    HandoffNotTarget,
    #[error("handoff expired")]
    HandoffExpired,
    #[error("handoff was not found")]
    HandoffNotFound,
    #[error("the referenced input is no longer available in memory")]
    InputUnavailable,
    #[error("owner approval is required for this operation")]
    ApprovalRequired,
    #[error("owner approval was already consumed")]
    ApprovalReplayed,
    #[error("owner approval expired")]
    ApprovalExpired,
    #[error("owner approval does not match this operation")]
    ApprovalBindingMismatch,
    #[error("session expired")]
    SessionExpired,
    #[error("delivery outcome is unknown; do not retry automatically")]
    DeliveryOutcomeUnknown,
    #[error("operation id was already used for a different operation")]
    OperationIdReused,
    #[error("the collaboration contract version is unsupported")]
    UnsupportedContract,
    #[error("the delivery destination does not match the session source")]
    DestinationMismatch,
    #[error("invalid input: {0}")]
    InvalidInput(String),
    #[error("internal error: {0}")]
    Internal(String),
}

impl CollabError {
    /// Stable machine-readable code. Callers match on this, never on prose.
    pub fn code(&self) -> &'static str {
        match self {
            Self::SessionNotFound => "session_not_found",
            Self::ActorNotEnrolled => "actor_not_enrolled",
            Self::ActorRevoked => "actor_revoked",
            Self::VisibilityDenied => "visibility_denied",
            Self::InvalidTransition => "invalid_transition",
            Self::RevisionConflict => "revision_conflict",
            Self::HandoffNotTarget => "handoff_not_target",
            Self::HandoffExpired => "handoff_expired",
            Self::HandoffNotFound => "handoff_not_found",
            Self::InputUnavailable => "input_unavailable",
            Self::ApprovalRequired => "approval_required",
            Self::ApprovalReplayed => "approval_replayed",
            Self::ApprovalExpired => "approval_expired",
            Self::ApprovalBindingMismatch => "approval_binding_mismatch",
            Self::SessionExpired => "session_expired",
            Self::DeliveryOutcomeUnknown => "delivery_outcome_unknown",
            Self::DestinationMismatch => "destination_mismatch",
            Self::OperationIdReused => "operation_id_reused",
            Self::UnsupportedContract => "unsupported_contract",
            Self::InvalidInput(_) => "invalid_input",
            Self::Internal(_) => "internal_error",
        }
    }

    /// True when retrying the same operation could succeed without any
    /// operator action. A revoked actor, a replayed approval, and an unknown
    /// delivery outcome are never retryable.
    pub fn retryable(&self) -> bool {
        matches!(self, Self::Internal(_))
    }
}

macro_rules! opaque_ref {
    ($name:ident) => {
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(String);

        impl $name {
            /// Build a reference from an untrusted string. Empty and oversized
            /// values are rejected so a caller cannot inject unbounded
            /// identifiers into a session record.
            pub fn new(value: impl Into<String>) -> Result<Self, CollabError> {
                let value = value.into();
                if value.is_empty() {
                    return Err(CollabError::InvalidInput(
                        "reference must not be empty".into(),
                    ));
                }
                if value.len() > MAX_REF_BYTES {
                    return Err(CollabError::InvalidInput("reference is too long".into()));
                }
                Ok(Self(value))
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str(&self.0)
            }
        }
    };
}

opaque_ref!(SessionId);
opaque_ref!(HandoffId);
opaque_ref!(ActorId);
opaque_ref!(OperationId);
opaque_ref!(PayloadId);
opaque_ref!(DeliveryId);
opaque_ref!(ApprovalId);

/// Who a local actor is. The contract never claims to identify a human
/// across machines; the owner actor exists only inside one local runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActorKind {
    /// The local owner who enrolled the actors and approves external sends.
    HumanOwner,
    /// A local Harness client, identified by its registered adapter id plus a
    /// per-instance nonce.
    Harness,
}

/// What kind of local actor participates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActorScope {
    /// The owner sees session metadata and may read the source body.
    Owner,
    /// The current assignee sees session metadata and the source body.
    Assignee,
    /// An explicitly listed participant sees session metadata only.
    Participant,
    /// The addressee of a handoff sees metadata only until the handoff is
    /// accepted; afterwards it sees the source body and its own handoff
    /// payload.
    HandoffTarget,
    /// An enrolled actor that is not a participant of this session.
    Observer,
}

/// Which parts of a session an actor may observe.
///
/// The scope is a lower bound. A body is only readable through an explicit
/// `read_source_body` call that re-checks visibility at the time of the read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Visibility {
    /// Session metadata: identifiers, state, revision, and timestamps.
    Metadata,
    /// Metadata plus the transient body of the referenced source message.
    SourceBody,
    /// Metadata, source body, and the payload of one accepted handoff.
    HandoffPayload,
}

/// Where a session's source message came from. References only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceRef {
    pub channel: String,
    pub conversation_id: String,
    pub message_id: String,
}

impl SourceRef {
    pub fn new(
        channel: impl Into<String>,
        conversation_id: impl Into<String>,
        message_id: impl Into<String>,
    ) -> Self {
        Self {
            channel: channel.into(),
            conversation_id: conversation_id.into(),
            message_id: message_id.into(),
        }
    }
}

/// The persisted shape of one collaboration session.
///
/// Every field is a reference, a state, a revision, or a timestamp. There is
/// no goal, title, summary, transcript, prompt, result, body, filename,
/// mention, or raw event field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionFacts {
    pub session_id: SessionId,
    pub source: SourceRef,
    pub owner: ActorId,
    pub assignee: Option<ActorId>,
    pub participants: Vec<ActorId>,
    pub state: SessionState,
    pub revision: u64,
    pub created_at: i64,
    pub updated_at: i64,
    pub deadline_at: Option<i64>,
    pub last_handoff: Option<HandoffId>,
    pub delivery: Option<DeliveryStatus>,
}

/// The persisted shape of one handoff.
///
/// The handoff body is not a field: it is a transient payload identified by
/// [`PayloadId`] and exists only in memory for the lifetime of the handoff.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoffFacts {
    pub handoff_id: HandoffId,
    pub session_id: SessionId,
    pub from_actor: ActorId,
    pub to_actor: ActorId,
    pub source_refs: Vec<SourceRef>,
    pub expected_output: ExpectedOutput,
    pub deadline_at: Option<i64>,
    pub created_at: i64,
    pub expires_at: i64,
    pub state: HandoffState,
    pub revision: u64,
}

/// What the receiving actor is expected to return.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExpectedOutput {
    /// A short text result for the owner to review.
    Text,
}

/// Lifecycle of a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionState {
    /// Created by the owner; no actor has been assigned yet.
    Proposed,
    /// One actor is the assignee.
    Assigned,
    /// A result is waiting for the owner's approval of an external send.
    AwaitingApproval,
    /// The owner approved a delivery and the delivery was recorded.
    Resolved,
    /// The session cannot continue without operator action.
    Blocked,
    /// The session outlived its deadline.
    Expired,
    /// The owner cancelled the session.
    Cancelled,
}

impl SessionState {
    pub fn code(self) -> &'static str {
        match self {
            Self::Proposed => "proposed",
            Self::Assigned => "assigned",
            Self::AwaitingApproval => "awaiting_approval",
            Self::Resolved => "resolved",
            Self::Blocked => "blocked",
            Self::Expired => "expired",
            Self::Cancelled => "cancelled",
        }
    }

    /// True when no further transition is allowed.
    pub fn terminal(self) -> bool {
        matches!(
            self,
            Self::Resolved | Self::Blocked | Self::Expired | Self::Cancelled
        )
    }
}

/// Lifecycle of one handoff.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HandoffState {
    /// Proposed by the current assignee; the target has not accepted it.
    Proposed,
    /// The target accepted the handoff and may read its payload.
    Accepted,
    /// The target returned a result to the owner.
    Returned,
    /// The target declined the handoff.
    Declined,
    /// The handoff outlived its deadline.
    Expired,
    /// The owner cancelled the handoff.
    Cancelled,
}

/// Metadata of one outbound delivery proposal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryStatus {
    pub delivery_id: DeliveryId,
    pub channel: String,
    pub conversation_id: String,
    /// Digest of the proposed body, used to bind an owner approval to exactly
    /// one body. The body itself is never stored here.
    pub body_digest: String,
    pub state: DeliveryState,
    pub sent_ref: Option<SentRef>,
}

/// Lifecycle of one delivery proposal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryState {
    /// The proposal exists; no owner approval has been granted.
    Proposed,
    /// The owner approved this exact operation.
    Approved,
    /// The delivery was attempted and its outcome is unknown.
    Unknown,
    /// The platform accepted the delivery.
    Sent,
    /// The delivery was refused before reaching the platform.
    Rejected,
}

/// Metadata of one owner approval. The approval material itself is
/// memory-only and single-use; this record carries no secret.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalGrant {
    pub approval_id: ApprovalId,
    pub session_id: SessionId,
    pub delivery_id: DeliveryId,
    pub body_digest: String,
    pub approved_at: i64,
    pub expires_at: i64,
    pub consumed: bool,
}

/// A revisioned collaboration operation.
///
/// Every mutating operation carries the caller's `expected_revision`. The
/// authority compares it with the current session revision and rejects a
/// mismatch with [`CollabError::RevisionConflict`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
pub enum CollabOperation {
    /// Owner creates a session for one inbound source message.
    CreateSession {
        session_id: SessionId,
        source: SourceRef,
        deadline_at: Option<i64>,
    },
    /// Owner assigns the current actor.
    Assign {
        session_id: SessionId,
        actor: ActorId,
    },
    /// Owner adds a participant that may observe metadata.
    AddParticipant {
        session_id: SessionId,
        actor: ActorId,
    },
    /// Current assignee proposes a handoff to another actor.
    ProposeHandoff {
        session_id: SessionId,
        handoff_id: HandoffId,
        to_actor: ActorId,
        payload_id: PayloadId,
        deadline_at: Option<i64>,
    },
    /// The addressed actor accepts the handoff.
    AcceptHandoff {
        session_id: SessionId,
        handoff_id: HandoffId,
    },
    /// The addressed actor returns a result to the owner.
    ReturnHandoff {
        session_id: SessionId,
        handoff_id: HandoffId,
        payload_id: PayloadId,
    },
    /// The addressed actor declines the handoff.
    DeclineHandoff {
        session_id: SessionId,
        handoff_id: HandoffId,
    },
    /// The owner proposes an external delivery of a transient body.
    ProposeDelivery {
        session_id: SessionId,
        delivery_id: DeliveryId,
        payload_id: PayloadId,
        channel: String,
        conversation_id: String,
    },
    /// The owner approves exactly one delivery operation.
    ApproveDelivery {
        session_id: SessionId,
        delivery_id: DeliveryId,
    },
    /// The owner consumes the approval for the approved delivery.
    ConsumeApproval {
        session_id: SessionId,
        delivery_id: DeliveryId,
    },
    /// The daemon records the platform's delivery result.
    RecordDelivery {
        session_id: SessionId,
        delivery_id: DeliveryId,
        sent: Option<SentRef>,
        unknown: bool,
    },
    /// The owner resolves the session.
    ResolveSession { session_id: SessionId },
    /// The owner blocks the session pending operator action.
    BlockSession { session_id: SessionId },
    /// The owner cancels the session and any open handoff.
    CancelSession { session_id: SessionId },
}

/// One request envelope. The caller identity is carried as a field, but a
/// production daemon must replace it with the identity bound to the
/// connection and must never trust a caller-supplied actor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CollabRequest {
    pub contract: u32,
    pub operation_id: OperationId,
    pub actor: ActorId,
    pub expected_revision: Option<u64>,
    pub operation: CollabOperation,
}

/// The result of one successful collaboration operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CollabResult {
    /// The session metadata, filtered for the calling actor's visibility.
    Session {
        facts: Box<SessionFacts>,
        visibility: Visibility,
    },
    /// The handoff metadata.
    Handoff { facts: HandoffFacts },
    /// The owner approval record.
    Approval { grant: ApprovalGrant },
    /// The delivery metadata.
    Delivery { status: DeliveryStatus },
    /// The operation completed and changed nothing else.
    Acknowledged,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refs_reject_empty_and_oversized_values() {
        assert!(SessionId::new("").is_err());
        assert!(SessionId::new("x".repeat(MAX_REF_BYTES)).is_ok());
        assert!(SessionId::new("x".repeat(MAX_REF_BYTES + 1)).is_err());
    }

    #[test]
    fn error_codes_are_stable_and_content_free() {
        let errors = [
            CollabError::SessionNotFound,
            CollabError::ActorNotEnrolled,
            CollabError::ActorRevoked,
            CollabError::VisibilityDenied,
            CollabError::InvalidTransition,
            CollabError::RevisionConflict,
            CollabError::HandoffNotTarget,
            CollabError::HandoffExpired,
            CollabError::InputUnavailable,
            CollabError::ApprovalRequired,
            CollabError::ApprovalReplayed,
            CollabError::ActorRevoked,
            CollabError::SessionExpired,
            CollabError::DeliveryOutcomeUnknown,
            CollabError::UnsupportedContract,
        ];
        for error in errors {
            let code = error.code();
            assert!(!code.is_empty());
            assert!(
                code.chars()
                    .all(|character| character.is_ascii_lowercase() || character == '_')
            );
        }
    }

    #[test]
    fn approval_replay_and_unknown_delivery_are_not_retryable() {
        assert!(!CollabError::ApprovalReplayed.retryable());
        assert!(!CollabError::DeliveryOutcomeUnknown.retryable());
        assert!(!CollabError::ActorRevoked.retryable());
        assert!(CollabError::Internal("x".into()).retryable());
    }
}
