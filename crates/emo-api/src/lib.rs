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
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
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

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
            where
                D: serde::Deserializer<'de>,
            {
                let value = String::deserialize(deserializer)?;
                Self::new(value).map_err(serde::de::Error::custom)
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

fn validate_ref_value(name: &str, value: &str) -> Result<(), CollabError> {
    if value.is_empty() {
        return Err(CollabError::InvalidInput(format!(
            "{name} must not be empty"
        )));
    }
    if value.len() > MAX_REF_BYTES {
        return Err(CollabError::InvalidInput(format!("{name} is too long")));
    }
    Ok(())
}

fn validate_digest_value(name: &str, value: &str) -> Result<(), CollabError> {
    if value.len() != 64 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(CollabError::InvalidInput(format!(
            "{name} must be a SHA-256 hex digest"
        )));
    }
    Ok(())
}

/// Where a session's source message came from. References only.
#[derive(Debug, Clone, PartialEq, Eq)]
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

    pub fn validate(&self) -> Result<(), CollabError> {
        for (name, value) in [
            ("source channel", &self.channel),
            ("source conversation_id", &self.conversation_id),
            ("source message_id", &self.message_id),
        ] {
            validate_ref_value(name, value)?;
        }
        Ok(())
    }
}

impl Serialize for SourceRef {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeStruct;
        self.validate().map_err(serde::ser::Error::custom)?;
        let mut state = serializer.serialize_struct("SourceRef", 3)?;
        state.serialize_field("channel", &self.channel)?;
        state.serialize_field("conversation_id", &self.conversation_id)?;
        state.serialize_field("message_id", &self.message_id)?;
        state.end()
    }
}

impl<'de> Deserialize<'de> for SourceRef {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct Fields {
            channel: String,
            conversation_id: String,
            message_id: String,
        }
        let fields = Fields::deserialize(deserializer)?;
        let source = Self::new(fields.channel, fields.conversation_id, fields.message_id);
        source.validate().map_err(serde::de::Error::custom)?;
        Ok(source)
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
#[derive(Debug, Clone, PartialEq, Eq)]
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

impl DeliveryStatus {
    fn validate(&self) -> Result<(), CollabError> {
        validate_ref_value("delivery channel", &self.channel)?;
        validate_ref_value("delivery conversation_id", &self.conversation_id)?;
        validate_digest_value("delivery body_digest", &self.body_digest)?;
        match (self.state, &self.sent_ref) {
            (DeliveryState::Sent, Some(sent)) => {
                validate_ref_value("sent channel", &sent.channel)?;
                validate_ref_value("sent conversation_id", &sent.conversation_id)?;
                validate_ref_value("sent message_id", &sent.message_id)?;
                if sent.channel != self.channel || sent.conversation_id != self.conversation_id {
                    return Err(CollabError::DestinationMismatch);
                }
            }
            (DeliveryState::Sent, None) => {
                return Err(CollabError::InvalidInput(
                    "sent delivery must include a sent reference".into(),
                ));
            }
            (_, Some(_)) => {
                return Err(CollabError::InvalidInput(
                    "only a sent delivery may include a sent reference".into(),
                ));
            }
            (_, None) => {}
        }
        Ok(())
    }
}

impl Serialize for DeliveryStatus {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeStruct;
        self.validate().map_err(serde::ser::Error::custom)?;
        let mut state = serializer.serialize_struct("DeliveryStatus", 6)?;
        state.serialize_field("delivery_id", &self.delivery_id)?;
        state.serialize_field("channel", &self.channel)?;
        state.serialize_field("conversation_id", &self.conversation_id)?;
        state.serialize_field("body_digest", &self.body_digest)?;
        state.serialize_field("state", &self.state)?;
        state.serialize_field("sent_ref", &self.sent_ref)?;
        state.end()
    }
}

impl<'de> Deserialize<'de> for DeliveryStatus {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct Fields {
            delivery_id: DeliveryId,
            channel: String,
            conversation_id: String,
            body_digest: String,
            state: DeliveryState,
            sent_ref: Option<SentRef>,
        }
        let fields = Fields::deserialize(deserializer)?;
        let status = Self {
            delivery_id: fields.delivery_id,
            channel: fields.channel,
            conversation_id: fields.conversation_id,
            body_digest: fields.body_digest,
            state: fields.state,
            sent_ref: fields.sent_ref,
        };
        status.validate().map_err(serde::de::Error::custom)?;
        Ok(status)
    }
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
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalGrant {
    pub approval_id: ApprovalId,
    pub session_id: SessionId,
    pub delivery_id: DeliveryId,
    pub body_digest: String,
    pub approved_at: i64,
    pub expires_at: i64,
    pub consumed: bool,
}

impl ApprovalGrant {
    fn validate(&self) -> Result<(), CollabError> {
        validate_digest_value("approval body_digest", &self.body_digest)
    }
}

impl Serialize for ApprovalGrant {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeStruct;
        self.validate().map_err(serde::ser::Error::custom)?;
        let mut state = serializer.serialize_struct("ApprovalGrant", 7)?;
        state.serialize_field("approval_id", &self.approval_id)?;
        state.serialize_field("session_id", &self.session_id)?;
        state.serialize_field("delivery_id", &self.delivery_id)?;
        state.serialize_field("body_digest", &self.body_digest)?;
        state.serialize_field("approved_at", &self.approved_at)?;
        state.serialize_field("expires_at", &self.expires_at)?;
        state.serialize_field("consumed", &self.consumed)?;
        state.end()
    }
}

impl<'de> Deserialize<'de> for ApprovalGrant {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct Fields {
            approval_id: ApprovalId,
            session_id: SessionId,
            delivery_id: DeliveryId,
            body_digest: String,
            approved_at: i64,
            expires_at: i64,
            consumed: bool,
        }
        let fields = Fields::deserialize(deserializer)?;
        let grant = Self {
            approval_id: fields.approval_id,
            session_id: fields.session_id,
            delivery_id: fields.delivery_id,
            body_digest: fields.body_digest,
            approved_at: fields.approved_at,
            expires_at: fields.expires_at,
            consumed: fields.consumed,
        };
        grant.validate().map_err(serde::de::Error::custom)?;
        Ok(grant)
    }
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
        #[serde(default)]
        rejected: bool,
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
    fn wire_deserialization_rejects_invalid_refs_and_source_refs() {
        assert!(serde_json::from_str::<SessionId>("\"\"").is_err());
        assert!(
            serde_json::from_str::<OperationId>(&format!("\"{}\"", "x".repeat(MAX_REF_BYTES + 1)))
                .is_err()
        );
        assert!(
            serde_json::from_str::<SourceRef>(
                r#"{"channel":"","conversation_id":"conv","message_id":"msg"}"#
            )
            .is_err()
        );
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

use std::path::{Path, PathBuf};
use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use emo_core::{ChannelInfo, EmoError, Envelope as MessageEnvelope, MessageView, OutboundMessage};
use emo_daemon::{Command, EmoPaths, IpcClient, ResponseBody, RingStats, ensure_running};

/// Protocol version of the stable JSON envelope and the IPC protocol it rides
/// on. Bumped only for incompatible envelope changes.
pub const ENVELOPE_PROTOCOL: u32 = 1;

/// Stable CLI exit codes. `0` is success, `1` is an unexpected internal error.
pub mod exit {
    pub const SUCCESS: u8 = 0;
    pub const INTERNAL: u8 = 1;
    pub const USAGE: u8 = 2;
    pub const DENIED: u8 = 3;
    pub const NOT_FOUND: u8 = 4;
    pub const TIMEOUT: u8 = 5;
    pub const CANCELLED: u8 = 6;
    pub const LIMIT: u8 = 7;
    pub const UNAVAILABLE: u8 = 8;
}

/// The operation a client asked for. Used for request ids and for the
/// `operation` field of the JSON envelope.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Operation {
    Unknown,
    Setup,
    DaemonStatus,
    ChannelsList,
    MessagesRead,
    MessagesWait,
    MessagesCancel,
    MessagesSend,
    Doctor,
    DesktopStatus,
    DesktopConversations,
    DesktopConversation,
}

/// Stable JSON envelope. `data` and `error` are mutually exclusive.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Envelope<T> {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<T>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<ApiError>,
    pub meta: Meta,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Meta {
    pub protocol: u32,
    pub operation: Operation,
    pub request_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiError {
    pub code: String,
    pub message: String,
    pub retryable: bool,
}

/// The success payload of every shared operation.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Data {
    Status(StatusData),
    Channels {
        channels: Vec<ChannelInfo>,
    },
    Messages {
        messages: Vec<MessageView>,
    },
    /// Reference-only payload used by `recv --json --ids-only`. No plaintext or
    /// optional text field is serialized in this variant.
    MessageReferences {
        envelopes: Vec<MessageEnvelope>,
    },
    Wait {
        messages: Vec<MessageView>,
        timed_out: bool,
    },
    /// Reference-only wait payload. A reference-only response cannot be
    /// accidentally downgraded to the body-bearing `wait` payload.
    WaitReferences {
        envelopes: Vec<MessageEnvelope>,
        timed_out: bool,
    },
    WaitCancelled {
        wait_id: String,
        cancelled: bool,
    },
    Sent {
        sent: SentRef,
    },
    /// A prepared-but-not-yet-approved external email send. The payload holds
    /// an opaque server-issued handle only.
    EmailPrepared {
        prepared: emo_core::EmailPreparation,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatusData {
    pub started_unix_ms: i64,
    pub ring: RingStats,
    pub task_facts: usize,
    pub waiters: usize,
}

/// Which payload an outbound send carries. Exactly one variant is present.
///
/// The text variant keeps its body in a wiping owner so the shared layer never
/// holds a plaintext message body in ordinary memory.
#[derive(Debug, Clone)]
pub enum Outbound {
    Text(zeroize::Zeroizing<String>),
    /// A body that is not necessarily UTF-8 text, such as an email body with a
    /// binary attachment. The bytes stay in a wiping owner.
    Bytes(emo_core::SecretBytes),
    File {
        path: PathBuf,
        file_name: String,
    },
}

/// A normalized send request. The body is never logged and never persisted.
///
/// The `email` field carries the namespaced email request. It is `None` for
/// every non-email channel, and email sends without it are rejected by the
/// daemon.
#[derive(Debug, Clone)]
pub struct SendRequest {
    pub channel: String,
    pub conversation_id: String,
    pub outbound: Outbound,
    pub reply_to: Option<String>,
    /// Namespaced email request. Internal account ids and provider names are
    /// never accepted here.
    pub email: Option<serde_json::Value>,
    /// Exact display name of an explicitly chosen visible conversation.
    /// Required by personal WeChat text sends; ignored by other channels. It is
    /// UI text, never message content, and is never persisted.
    pub desktop_target_label: Option<String>,
}

/// One bounded page of messages plus the paging state the daemon reported.
#[derive(Debug, Clone, Default)]
pub struct MessagePage {
    pub messages: Vec<MessageView>,
    /// Opaque cursor for the next page when `overflow` is true.
    pub next_cursor: Option<String>,
    /// True when matching messages were omitted by the count or byte bound.
    pub overflow: bool,
}

/// A normalized read or wait request.
#[derive(Debug, Clone, Default)]
pub struct ReadRequest {
    pub conversation_id: Option<String>,
    pub after: Option<String>,
    pub limit: Option<usize>,
}

/// Result of a daemon-side wait. A deadline is a normal result, not a transport
/// failure, so `timed_out` is carried in the success payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaitOutcome {
    pub messages: Vec<MessageView>,
    pub timed_out: bool,
}

/// Default number of messages returned by a read or wait.
pub const DEFAULT_LIMIT: usize = 50;
/// Hard ceiling the daemon enforces on a read or wait result.
pub const MAX_LIMIT: usize = 100;
/// Longest wait the daemon accepts.
pub const MAX_WAIT: Duration = Duration::from_secs(300);

/// The shared application layer. One instance owns one IPC client.
pub struct Application {
    client: IpcClient,
    request_id: String,
}

impl Application {
    /// Connect to the resident daemon, starting it when it is not yet up.
    pub async fn connect(paths: &EmoPaths, operation: Operation) -> Result<Self, EmoError> {
        Self::connect_with_request_id(paths, operation, new_request_id(operation)).await
    }

    /// Connect while preserving a caller-generated envelope request id. The CLI
    /// uses this so a connection failure still has stable operation metadata.
    pub async fn connect_with_request_id(
        paths: &EmoPaths,
        _operation: Operation,
        request_id: impl Into<String>,
    ) -> Result<Self, EmoError> {
        Ok(Self {
            client: ensure_running(paths).await?,
            request_id: request_id.into(),
        })
    }

    /// Use an existing IPC client. Tests and adapters that already hold a
    /// client use this instead of `connect`.
    pub fn with_client(client: IpcClient, operation: Operation) -> Self {
        Self {
            client,
            request_id: new_request_id(operation),
        }
    }

    pub fn request_id(&self) -> &str {
        &self.request_id
    }

    pub async fn status(&self) -> Result<StatusData, EmoError> {
        match self.client.request(Command::Status).await? {
            ResponseBody::Status {
                started_unix_ms,
                ring,
                task_facts,
                waiters,
            } => Ok(StatusData {
                started_unix_ms,
                ring,
                task_facts,
                waiters,
            }),
            _ => Err(EmoError::Ipc("unexpected status response".into())),
        }
    }

    pub async fn channels(&self) -> Result<Vec<ChannelInfo>, EmoError> {
        match self.client.request(Command::ListChannels).await? {
            ResponseBody::Channels { channels } => Ok(channels),
            _ => Err(EmoError::Ipc("unexpected channels response".into())),
        }
    }

    /// Read one bounded page of messages.
    ///
    /// The daemon omits an individual message that exceeds the IPC line bound
    /// rather than truncating it. `next_cursor` names the last returned
    /// message so a caller can continue past an omitted message without an
    /// ambiguous partial result.
    pub async fn read(&self, request: &ReadRequest) -> Result<MessagePage, EmoError> {
        match self
            .client
            .request(Command::ReadMessages {
                conversation_id: request.conversation_id.clone(),
                after: request.after.clone(),
                limit: Some(limit_of(request)),
            })
            .await?
        {
            ResponseBody::Messages {
                messages,
                next_cursor,
                overflow,
            } => Ok(MessagePage {
                messages,
                next_cursor,
                overflow,
            }),
            _ => Err(EmoError::Ipc("unexpected read response".into())),
        }
    }

    /// Wait server-side for a matching message or the deadline with a generated
    /// wait id. Use [`Application::wait_with_id`] when another caller must be
    /// able to cancel the wait.
    pub async fn wait(
        &self,
        request: &ReadRequest,
        timeout: Duration,
    ) -> Result<WaitOutcome, EmoError> {
        self.wait_with_id(new_wait_id(), request, timeout).await
    }

    /// Wait server-side for a matching message or the deadline.
    ///
    /// The wait runs inside the daemon; the client does not poll. `wait_id` is
    /// caller-supplied so a separate CLI/MCP call can cancel the active wait.
    /// Timeouts above [`MAX_WAIT`] are clamped; a zero timeout is invalid.
    pub async fn wait_with_id(
        &self,
        wait_id: impl Into<String>,
        request: &ReadRequest,
        timeout: Duration,
    ) -> Result<WaitOutcome, EmoError> {
        let wait_id = wait_id.into();
        validate_wait_id(&wait_id)?;
        if timeout.is_zero() {
            return Err(EmoError::InvalidInput(
                "wait timeout must be positive".into(),
            ));
        }
        let timeout = timeout.min(MAX_WAIT);
        let response = self
            .client
            .request_with_timeout(
                Command::WaitMessages {
                    wait_id,
                    conversation_id: request.conversation_id.clone(),
                    after: request.after.clone(),
                    limit: Some(limit_of(request)),
                    timeout_ms: u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
                },
                timeout + Duration::from_secs(5),
            )
            .await
            .map_err(map_wait_disconnect)?;
        match response {
            ResponseBody::WaitResult {
                messages,
                timed_out,
            } => Ok(WaitOutcome {
                messages,
                timed_out,
            }),
            _ => Err(EmoError::Ipc("unexpected wait response".into())),
        }
    }

    /// Cancel an active wait. Returns `false` when the wait is already gone.
    pub async fn cancel(&self, wait_id: &str) -> Result<bool, EmoError> {
        validate_wait_id(wait_id)?;
        match self
            .client
            .request(Command::CancelWait {
                wait_id: wait_id.to_owned(),
            })
            .await?
        {
            ResponseBody::WaitCancelled { cancelled, .. } => Ok(cancelled),
            _ => Err(EmoError::Ipc("unexpected cancel response".into())),
        }
    }

    /// Send a message. The daemon owns the policy, the allowlist, the rate
    /// budget, and the send itself; the client cannot skip any of them.
    pub async fn send(&self, request: &SendRequest) -> Result<SentRef, EmoError> {
        let (body, file_name) = match &request.outbound {
            Outbound::Text(text) => (text.as_bytes().to_vec(), None),
            Outbound::Bytes(bytes) => (bytes.as_bytes().to_vec(), None),
            Outbound::File { path, file_name } => {
                let root = send_root()?;
                let outbound = OutboundMessage::file_with_root(
                    &request.channel,
                    &request.conversation_id,
                    path,
                    Some(&root),
                )?;
                (outbound.body.as_bytes().to_vec(), Some(file_name.clone()))
            }
        };
        let body_base64 = zeroize::Zeroizing::new(BASE64.encode(body));
        match self
            .client
            .request(Command::SendMessage {
                channel: request.channel.clone(),
                conversation_id: request.conversation_id.clone(),
                body_base64,
                file_name,
                reply_to: request.reply_to.clone(),
                email: request.email.clone(),
                desktop_target_label: request.desktop_target_label.clone(),
            })
            .await?
        {
            ResponseBody::Sent { sent } => Ok(sent),
            // The message was delivered; only the metadata-only task fact
            // failed to record. Treat it as success so callers do not retry a
            // send that already happened. The daemon body stays distinguishable
            // for callers that inspect `ResponseBody` directly.
            ResponseBody::SentButRecordingFailed { sent } => Ok(sent),
            _ => Err(EmoError::Ipc("unexpected send response".into())),
        }
    }

    /// Prepare a send on a channel that requires explicit human confirmation.
    ///
    /// Nothing is transmitted. The returned preview binds the approval to one
    /// exact target and body hash and carries a one-time confirmation code.
    pub async fn prepare_send(
        &self,
        request: &SendRequest,
    ) -> Result<emo_core::SendPreview, EmoError> {
        let body = match &request.outbound {
            Outbound::Text(text) => text.as_bytes().to_vec(),
            Outbound::Bytes(bytes) => bytes.as_bytes().to_vec(),
            Outbound::File { path, .. } => {
                let root = send_root()?;
                let outbound = OutboundMessage::file_with_root("", "", path, Some(&root))?;
                outbound.body.as_bytes().to_vec()
            }
        };
        let body_base64 = zeroize::Zeroizing::new(BASE64.encode(body));
        match self
            .client
            .request(Command::PrepareSend {
                channel: request.channel.clone(),
                conversation_id: request.conversation_id.clone(),
                body_base64,
            })
            .await?
        {
            ResponseBody::ApprovalPending { preview } => Ok(preview),
            _ => Err(EmoError::Ipc("unexpected prepare-send response".into())),
        }
    }

    /// Send a prepared message after a human confirmed it.
    ///
    /// The daemon re-validates the approval id, the confirmation code, the
    /// target, and the body hash, then consumes the one-time approval before
    /// any network I/O.
    pub async fn send_confirmed(
        &self,
        request: &SendRequest,
        approval_id: &str,
        confirmation_code: &str,
    ) -> Result<SentRef, EmoError> {
        let body = match &request.outbound {
            Outbound::Text(text) => text.as_bytes().to_vec(),
            Outbound::Bytes(bytes) => bytes.as_bytes().to_vec(),
            Outbound::File { path, .. } => {
                let root = send_root()?;
                let outbound = OutboundMessage::file_with_root("", "", path, Some(&root))?;
                outbound.body.as_bytes().to_vec()
            }
        };
        let body_base64 = zeroize::Zeroizing::new(BASE64.encode(body));
        match self
            .client
            .request(Command::SendMessageConfirmed {
                channel: request.channel.clone(),
                conversation_id: request.conversation_id.clone(),
                body_base64,
                approval_id: approval_id.to_owned(),
                confirmation_code: emo_core::SecretString::from_text(confirmation_code),
            })
            .await?
        {
            ResponseBody::Sent { sent } => Ok(sent),
            ResponseBody::SentButRecordingFailed { sent } => Ok(sent),
            _ => Err(EmoError::Ipc("unexpected confirmed send response".into())),
        }
    }

    /// Prepare an external email send without delivering it.
    ///
    /// Preparation binds the request, the body, and the attachment name to a
    /// short-lived server-owned pending send and returns an opaque handle. It
    /// performs no delivery and grants no approval: a later send still requires
    /// explicit per-send owner approval.
    pub async fn prepare_email(
        &self,
        request: &serde_json::Value,
        body: &emo_core::SecretBytes,
        file_name: Option<&str>,
    ) -> Result<emo_core::EmailPreparation, EmoError> {
        let body_base64 = body.to_base64_zeroizing();
        match self
            .client
            .request(Command::PrepareEmail {
                email: request.clone(),
                body_base64,
                file_name: file_name.map(str::to_owned),
            })
            .await?
        {
            ResponseBody::EmailPrepared { prepared } => Ok(prepared),
            _ => Err(EmoError::Ipc(
                "unexpected email preparation response".into(),
            )),
        }
    }

    /// Review one prepared external email send.
    ///
    /// The review is metadata only: it never returns a body, MIME bytes, an
    /// attachment payload, or an approval capability.
    pub async fn review_email(
        &self,
        draft: &str,
    ) -> Result<emo_core::EmailApprovalReview, EmoError> {
        match self
            .client
            .request(Command::ReviewEmail {
                draft: draft.to_owned(),
            })
            .await?
        {
            ResponseBody::EmailReview { review } => Ok(review),
            _ => Err(EmoError::Ipc("unexpected email review response".into())),
        }
    }
}

/// Directory that outbound file sends are restricted to. File sending is off
/// until the owner sets it explicitly.
pub fn send_root() -> Result<PathBuf, EmoError> {
    std::env::var_os("EMO_SEND_ROOT")
        .map(PathBuf::from)
        .ok_or_else(|| EmoError::InvalidInput("file send is disabled: set EMO_SEND_ROOT".into()))
}

/// Resolve a file argument into a file name plus the path that will be read.
/// The path is validated against the send root before it is used.
pub fn resolve_outbound_file(path: &Path) -> Result<(PathBuf, String), EmoError> {
    let root = send_root()?;
    let outbound = OutboundMessage::file_with_root("", "", path, Some(&root))?;
    let file_name = path
        .file_name()
        .and_then(|value| value.to_str())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| EmoError::InvalidInput("file path has no valid file name".into()))?
        .to_owned();
    drop(outbound);
    Ok((path.to_path_buf(), file_name))
}

/// Stable error code for an [`EmoError`]. The daemon's own classification is
/// preserved where it exists; every code is a fixed identifier so clients can
/// branch on it without parsing prose.
pub fn error_code(error: &EmoError) -> &'static str {
    match error {
        EmoError::InvalidInput(_) => "invalid_input",
        EmoError::MessageTooLarge { .. } => "message_too_large",
        EmoError::NotPermitted => "policy_denied",
        EmoError::BudgetExceeded { .. } => "rate_limited",
        EmoError::Unauthorized => "unauthorized",
        EmoError::NotFound => "not_found",
        EmoError::TimedOut => "timeout",
        EmoError::Cancelled => "cancelled",
        EmoError::WaiterLimit => "waiter_limit",
        EmoError::DaemonStopping => "daemon_stopping",
        EmoError::Unavailable => "daemon_unavailable",
        EmoError::DaemonIncompatible => "daemon_incompatible",
        // The email channel fails closed without an owner-provenance broker.
        // The code is stable so a client can branch on it without parsing prose.
        EmoError::HumanApprovalUnavailable => "human_approval_unavailable",
        // A channel that requires an explicit human confirmation refuses a
        // direct send. The code is stable so a client can branch on it.
        EmoError::SendConfirmationRequired => "send_confirmation_required",
        EmoError::InvalidSendConfirmation => "invalid_send_confirmation",
        // A channel that is not configured, or that cannot perform the
        // requested operation, is a stable, content-free condition.
        EmoError::ChannelUnavailable => "channel_unavailable",
        // A revoked channel grant is distinct from an unconfigured channel:
        // the caller must not silently re-approve it.
        EmoError::ChannelAuthorizationRevoked => "channel_authorization_revoked",
        // An unknown delivery outcome is never retryable and never re-approvable.
        EmoError::DeliveryOutcomeUnknown => "delivery_outcome_unknown",
        // The send succeeded but the metadata-only task fact was not recorded.
        EmoError::SentButRecordingFailed { .. } => "sent_but_recording_failed",
        EmoError::DesktopNotFound(_) => "desktop_not_found",
        EmoError::DesktopUnsupported => "desktop_unsupported",
        EmoError::DesktopInternal(_) => "desktop_internal",
        EmoError::Desktop { .. } => "desktop_error",
        EmoError::IpcDisconnected => "daemon_unavailable",
        EmoError::Ipc(_) => "ipc_error",
        EmoError::Channel(_) | EmoError::Io(_) | EmoError::Json(_) => "internal_error",
    }
}

/// Default error classification for callers without an operation context.
/// Prefer [`api_error_for`] at every adapter boundary.
pub fn api_error(error: &EmoError) -> ApiError {
    api_error_for(Operation::Unknown, error)
}

/// Operation-aware error classification. Send operations are never retryable:
/// a failure can be ambiguous after the daemon has handed the message to the
/// channel, and replay could duplicate a side effect. Other operations may retry
/// transient transport, shutdown, and bounded-resource failures.
pub fn api_error_for(operation: Operation, error: &EmoError) -> ApiError {
    let retryable = if operation == Operation::MessagesSend {
        false
    } else {
        matches!(
            error,
            EmoError::Unavailable
                | EmoError::IpcDisconnected
                | EmoError::TimedOut
                | EmoError::DaemonStopping
                | EmoError::Cancelled
                | EmoError::BudgetExceeded { .. }
                | EmoError::WaiterLimit
        )
    };
    ApiError {
        code: error_code(error).to_owned(),
        message: error.to_string(),
        retryable,
    }
}

/// Map an error onto the stable CLI exit code.
pub fn exit_code(error: &EmoError) -> u8 {
    match error {
        EmoError::InvalidInput(_) => exit::USAGE,
        EmoError::NotPermitted | EmoError::Unauthorized => exit::DENIED,
        // Approval is unavailable, not denied by policy. The send never
        // happened, so it is a usage problem rather than a permission one.
        EmoError::HumanApprovalUnavailable => exit::USAGE,
        // A required confirmation and a rejected confirmation are both usage
        // problems: the caller must prepare a fresh approval.
        EmoError::SendConfirmationRequired | EmoError::InvalidSendConfirmation => exit::USAGE,
        EmoError::NotFound | EmoError::DesktopNotFound(_) => exit::NOT_FOUND,
        EmoError::TimedOut => exit::TIMEOUT,
        EmoError::Cancelled => exit::CANCELLED,
        EmoError::WaiterLimit
        | EmoError::MessageTooLarge { .. }
        | EmoError::BudgetExceeded { .. } => exit::LIMIT,
        EmoError::Unavailable
        | EmoError::DaemonIncompatible
        | EmoError::IpcDisconnected
        | EmoError::DaemonStopping => exit::UNAVAILABLE,
        _ => exit::INTERNAL,
    }
}

pub fn success(operation: Operation, data: Data, request_id: impl Into<String>) -> Envelope<Data> {
    Envelope {
        ok: true,
        data: Some(data),
        error: None,
        meta: Meta {
            protocol: ENVELOPE_PROTOCOL,
            operation,
            request_id: request_id.into(),
        },
    }
}

pub fn failure(
    operation: Operation,
    error: &EmoError,
    request_id: impl Into<String>,
) -> Envelope<Data> {
    Envelope {
        ok: false,
        data: None,
        error: Some(api_error_for(operation, error)),
        meta: Meta {
            protocol: ENVELOPE_PROTOCOL,
            operation,
            request_id: request_id.into(),
        },
    }
}

fn limit_of(request: &ReadRequest) -> usize {
    request.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT)
}

/// A closed connection during a wait means the daemon went away.
fn map_wait_disconnect(error: EmoError) -> EmoError {
    match error {
        EmoError::IpcDisconnected => EmoError::DaemonStopping,
        other => other,
    }
}

/// Generate the request id used in the stable CLI envelope.
pub fn new_request_id(operation: Operation) -> String {
    let mut bytes = [0_u8; 8];
    use rand::RngCore;
    rand::rng().fill_bytes(&mut bytes);
    format!("{}-{}", operation_code(operation), hex::encode(bytes))
}

/// Generate a wait id suitable for [`Application::wait_with_id`].
pub fn new_wait_id() -> String {
    let mut bytes = [0_u8; 8];
    use rand::RngCore;
    rand::rng().fill_bytes(&mut bytes);
    format!("wait-{}", hex::encode(bytes))
}

fn validate_wait_id(wait_id: &str) -> Result<(), EmoError> {
    if wait_id.is_empty() || wait_id.len() > 128 {
        return Err(EmoError::InvalidInput(
            "wait_id must be 1..=128 bytes".into(),
        ));
    }
    Ok(())
}

fn operation_code(operation: Operation) -> &'static str {
    match operation {
        Operation::Unknown => "unknown",
        Operation::Setup => "setup",
        Operation::DaemonStatus => "status",
        Operation::ChannelsList => "channels",
        Operation::MessagesRead => "read",
        Operation::MessagesWait => "wait",
        Operation::MessagesCancel => "cancel-wait",
        Operation::MessagesSend => "send",
        Operation::Doctor => "doctor",
        Operation::DesktopStatus => "desktop-status",
        Operation::DesktopConversations => "desktop-conversations",
        Operation::DesktopConversation => "desktop-conversation",
    }
}

#[cfg(test)]
mod application_tests {
    use super::*;

    #[test]
    fn reference_only_payloads_never_serialize_message_views() {
        let message = MessageView {
            envelope: MessageEnvelope::new(
                "fake",
                "reference-only-conversation",
                "reference-only-message",
                "synthetic-sender",
                emo_core::MessageKind::Text,
                16,
                None,
                Vec::new(),
            ),
            text: Some("body-canary-7b29".into()),
            // The reference-only payload carries no email metadata.
            email: None,
        };
        let read = serde_json::to_value(success(
            Operation::MessagesRead,
            Data::MessageReferences {
                envelopes: vec![message.envelope.clone()],
            },
            "request-reference",
        ))
        .unwrap();
        let serialized = read.to_string();
        assert!(serialized.contains("reference-only-message"));
        assert!(!serialized.contains("body-canary-7b29"));
        assert!(read["data"]["envelopes"].is_array());
        assert!(read["data"].get("messages").is_none());

        let wait = serde_json::to_value(success(
            Operation::MessagesWait,
            Data::WaitReferences {
                envelopes: vec![message.envelope.clone()],
                timed_out: false,
            },
            "request-reference",
        ))
        .unwrap();
        let serialized = wait.to_string();
        assert!(!serialized.contains("body-canary-7b29"));
        assert_eq!(wait["data"]["kind"], "wait_references");
        assert_eq!(wait["data"]["timed_out"], false);
    }

    #[test]
    fn send_failures_are_never_retryable() {
        for error in [
            EmoError::Unavailable,
            EmoError::IpcDisconnected,
            EmoError::TimedOut,
            EmoError::DaemonStopping,
            EmoError::Cancelled,
            EmoError::BudgetExceeded { scope: "send" },
            EmoError::WaiterLimit,
            EmoError::InvalidInput("invalid send".into()),
            EmoError::Channel("ambiguous channel failure".into()),
        ] {
            assert!(!api_error_for(Operation::MessagesSend, &error).retryable);
        }
        assert!(api_error_for(Operation::MessagesRead, &EmoError::Unavailable).retryable);
        assert!(
            !api_error_for(
                Operation::MessagesRead,
                &EmoError::InvalidInput("bad cursor".into())
            )
            .retryable
        );
    }
}
