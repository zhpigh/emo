use serde::{Deserialize, Serialize};

/// Default per-conversation auto-reply circuit breaker limit (turns per 60-second sliding window).
pub const DEFAULT_MAX_AUTO_TURNS_PER_MIN: u32 = 6;

/// Upper bound on configurable `max_auto_turns_per_min` to prevent runaway loops.
pub const MAX_AUTO_TURNS_PER_MIN: u32 = 60;

/// Default maximum consecutive AI-to-AI / bot hops allowed within the 60-second sliding window
/// before the anti-loop circuit breaker trips and degrades safely to `require_approval`.
pub const DEFAULT_MAX_AI_TO_AI_HOPS: u32 = 4;

fn default_max_auto_turns_per_min() -> u32 {
    DEFAULT_MAX_AUTO_TURNS_PER_MIN
}

/// Outbound AI reply policy for a responder rule.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResponderPolicy {
    /// Stage AI outbound replies in `ApprovalEngine` pending explicit human approval (default).
    #[default]
    RequireApproval,
    /// Automatically dispatch replies from the matching AI Harness subject to anti-loop circuit breaker
    /// and mandatory Stage 2 Auto-Surface on the Managed Platform Roster.
    AutoReply,
    /// Disable AI replies completely for this target (fail closed).
    ManualOnly,
}

impl ResponderPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RequireApproval => "require_approval",
            Self::AutoReply => "auto_reply",
            Self::ManualOnly => "manual_only",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "require_approval" | "require-approval" => Some(Self::RequireApproval),
            "auto_reply" | "auto-reply" => Some(Self::AutoReply),
            "manual_only" | "manual-only" => Some(Self::ManualOnly),
            _ => None,
        }
    }
}

/// Precedence scope for a cascading AI responder rule (`Conversation > Group/Contact > Global`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResponderScope {
    Global,
    Contact,
    Group,
    Conversation,
}

impl ResponderScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::Contact => "contact",
            Self::Group => "group",
            Self::Conversation => "conversation",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "global" => Some(Self::Global),
            "contact" => Some(Self::Contact),
            "group" => Some(Self::Group),
            "conversation" => Some(Self::Conversation),
            _ => None,
        }
    }
}

/// Metadata-only cascading AI responder rule.
/// Strictly zero message bodies — carries only scope, routing ids, harness/model names, and policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResponderRule {
    pub scope: ResponderScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_id: Option<String>,
    pub harness: String,
    pub model: String,
    #[serde(default)]
    pub policy: ResponderPolicy,
    #[serde(default = "default_max_auto_turns_per_min")]
    pub max_auto_turns_per_min: u32,
    pub updated_at_ms: i64,
}

/// Resolved effective AI responder for a target after cascading `Conversation > Group/Contact > Global`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectiveResponder {
    pub harness: String,
    pub model: String,
    pub policy: ResponderPolicy,
    pub matched_scope: ResponderScope,
    pub max_auto_turns_per_min: u32,
}

impl Default for EffectiveResponder {
    fn default() -> Self {
        Self {
            harness: String::new(),
            model: String::new(),
            policy: ResponderPolicy::RequireApproval,
            matched_scope: ResponderScope::Global,
            max_auto_turns_per_min: DEFAULT_MAX_AUTO_TURNS_PER_MIN,
        }
    }
}

/// Kind of metadata-only cascading AI responder routing or anti-loop circuit-breaker event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResponderEventKind {
    /// Inbound routed under `manual_only` (zero automated AI takeover).
    ManualOnly,
    /// Inbound routed under `require_approval` (auto-surfaced in Roster, pending harness draft & human approval).
    RequireApprovalPending,
    /// Inbound routed under `auto_reply` (auto-surfaced in Roster, eligible for configured harness).
    AutoReplyRouted,
    /// Outbound auto-reply dispatched directly under `auto_reply`.
    AutoReplySent,
    /// Anti-loop circuit breaker tripped (rate limit, self-echo, or AI-to-AI hop limit);
    /// safely degraded to `require_approval` with human notice.
    CircuitBreakerTripped,
}

/// Strictly metadata-only cascading AI responder routing & circuit-breaker event.
/// Kept strictly in daemon RAM ring buffer — NEVER carries message bodies, previews, or secrets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResponderEvent {
    pub event_id: String,
    pub kind: ResponderEventKind,
    pub channel: String,
    pub conversation_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender_hash: Option<String>,
    pub matched_scope: ResponderScope,
    pub policy: ResponderPolicy,
    /// Effective enforced policy after anti-loop circuit breaker degradation (`require_approval` when tripped).
    pub effective_policy: ResponderPolicy,
    pub harness: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub takeover_identity: Option<String>,
    pub auto_surfaced: bool,
    pub circuit_breaker_tripped: bool,
    pub turns_in_window: u32,
    pub max_auto_turns_per_min: u32,
    pub ai_hop_count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub timestamp_ms: i64,
}

/// Active per-conversation anti-loop circuit breaker state (strictly metadata-only, in RAM).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CircuitBreakerStatus {
    pub channel: String,
    pub conversation_id: String,
    pub harness: String,
    pub model: String,
    pub reason: String,
    pub fallback_policy: ResponderPolicy,
    pub turns_in_window: u32,
    pub max_auto_turns_per_min: u32,
    pub ai_hop_count: u32,
    pub tripped_at_ms: i64,
    pub expires_at_ms: i64,
}
