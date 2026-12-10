//! Pure in-memory domain engines for emo v2:
//! - Bounded message ring buffer (message bodies wiped via `Zeroizing`, never persisted)
//! - Unified single-use send approval engine (channel + canonical target + SHA-256 + TTL)
//! - Stage 2 session authority, server-side visibility, and atomic AI-to-AI handoff

pub mod approval;
pub mod collab;
pub mod ring;
pub mod security;

pub use approval::{
    ApprovalEngine, ConsumedApproval, DEFAULT_APPROVAL_TTL_MS, MAX_APPROVAL_TTL_MS,
};
pub use collab::CollabEngine;
pub use ring::{DEFAULT_MAX_BYTES, DEFAULT_MAX_MESSAGES, RingBuffer, RingEntry};
pub use security::{
    canonical_target, constant_time_eq, generate_hex_token, now_unix_ms, sha256_hex,
};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CoreError {
    #[error("invalid input: {0}")]
    InvalidInput(String),
    #[error("approval not found")]
    ApprovalNotFound,
    #[error("approval was already consumed")]
    ApprovalReplayed,
    #[error("approval was rejected")]
    ApprovalRejected,
    #[error("approval expired")]
    ApprovalExpired,
    #[error("approval binding mismatch")]
    ApprovalBindingMismatch,
    #[error("session not found")]
    SessionNotFound,
    #[error("visibility or authorization denied")]
    Forbidden,
    #[error("invalid session state transition")]
    InvalidTransition,
    #[error("session revision conflict")]
    RevisionConflict,
}

impl CoreError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidInput(_) => "invalid_input",
            Self::ApprovalNotFound => "approval_not_found",
            Self::ApprovalReplayed => "approval_replayed",
            Self::ApprovalRejected => "approval_rejected",
            Self::ApprovalExpired => "approval_expired",
            Self::ApprovalBindingMismatch => "approval_binding_mismatch",
            Self::SessionNotFound => "session_not_found",
            Self::Forbidden => "forbidden",
            Self::InvalidTransition => "invalid_transition",
            Self::RevisionConflict => "revision_conflict",
        }
    }
}
