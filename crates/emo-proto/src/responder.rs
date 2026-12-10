use serde::{Deserialize, Serialize};

/// Default per-conversation auto-reply circuit breaker limit (turns per 60-second sliding window).
pub const DEFAULT_MAX_AUTO_TURNS_PER_MIN: u32 = 6;

/// Upper bound on configurable `max_auto_turns_per_min` to prevent runaway loops.
pub const MAX_AUTO_TURNS_PER_MIN: u32 = 60;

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
