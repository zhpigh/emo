//! Pure in-memory domain engines for emo v2:
//! - Bounded message ring buffer (message bodies wiped via `Zeroizing`, never persisted)
//! - Unified single-use send approval engine (channel + canonical target + SHA-256 + TTL)
//! - Stage 2 session authority, server-side visibility, and atomic AI-to-AI handoff
//! - Stage 3 goal decomposition, autonomous actor routing, execution closure, and circuit breaker

pub mod approval;
pub mod collab;
pub mod dispatch;
pub mod engine;
pub mod memory;
pub mod responder;
pub mod ring;
pub mod roles;
pub mod roster;
pub mod security;

pub use approval::{
    ApprovalEngine, ConsumedApproval, DEFAULT_APPROVAL_TTL_MS, MAX_APPROVAL_TTL_MS,
};
pub use collab::CollabEngine;
pub use dispatch::{
    DEFAULT_ACTOR_LATENCY_MS, DEFAULT_ACTOR_MAX_CONCURRENCY, DEFAULT_ACTOR_TTL_MS, DispatchEngine,
    DispatchOutcome, MAX_ACTOR_TTL_MS, MAX_GOAL_STEPS, RouteDecision,
};
pub use engine::{
    ApiDialect, CliInvocationPlan, DEFAULT_ENGINE_TIMEOUT_MS, DetectedCli, DownstreamEngineSpec,
    EngineKind, ExecutionRequest, ExecutionResponse, ExternalBotBridgeDescriptor, HttpRequestSpec,
    KNOWN_LOCAL_CLIS, MAX_CLI_STDERR_BYTES, MAX_CLI_STDOUT_BYTES, build_cli_invocation,
    build_external_api_request, detect_local_clis, detect_local_clis_in_path, execute_local_cli,
    infer_api_dialect, parse_external_api_response,
};
pub use memory::{
    AssembledContext, ContextAssemblyRequest, ContextBudget, DistillApplyReport,
    DistilledMemoryCandidate, MAX_FACT_KEY_CHARS, MAX_FACT_SUMMARY_CHARS, MemoryCategory,
    MemoryDistiller, MemoryItem, MemoryLayer, MemorySourceKind, MemoryStatus, RamTurn,
    assemble_context, estimate_tokens,
};
pub use responder::{
    AUTO_REPLY_WINDOW_MS, InboundRoutingDecision, MAX_RESPONDER_EVENTS, ResponderEngine,
};
pub use ring::{DEFAULT_MAX_BYTES, DEFAULT_MAX_MESSAGES, RingBuffer, RingEntry};
pub use roles::{
    AgentRollupOutcome, AgentTask, AgentTaskState, DEFAULT_BOT_ID, DEFAULT_BOT_MISSION,
    DEFAULT_BOT_NAME, RoleKind, RoleLifecycle, RoleOrchestrator, RoleReplyPolicy, RoleSpec,
    default_emo_bot,
};
pub use roster::{RosterEngine, RosterSyncOutcome, UnpinOutcome};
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
    #[error("goal not found")]
    GoalNotFound,
    #[error("goal step not found")]
    StepNotFound,
    #[error("actor not found")]
    ActorNotFound,
    #[error("no eligible AI actor available for step routing")]
    NoEligibleActor,
    #[error("no eligible connected channel available for step routing")]
    NoEligibleChannel,
    #[error("goal circuit breaker tripped: {0}")]
    CircuitBroken(String),
    #[error("goal step dependencies contain a cycle")]
    CyclicDependencies,
    #[error("manual_only: AI replies disabled for this target")]
    ManualOnly,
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
            Self::GoalNotFound => "goal_not_found",
            Self::StepNotFound => "step_not_found",
            Self::ActorNotFound => "actor_not_found",
            Self::NoEligibleActor => "no_eligible_actor",
            Self::NoEligibleChannel => "no_eligible_channel",
            Self::CircuitBroken(_) => "circuit_broken",
            Self::CyclicDependencies => "cyclic_dependencies",
            Self::ManualOnly => "manual_only",
        }
    }
}
