use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Lifecycle state of a Stage 3 autonomous goal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoalState {
    Pending,
    Running,
    AwaitingApproval,
    Completed,
    CircuitBroken,
    Canceled,
}

impl GoalState {
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::CircuitBroken | Self::Canceled)
    }
}

/// Lifecycle state of an individual step within a goal DAG.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepState {
    Pending,
    Ready,
    Dispatched,
    AwaitingApproval,
    Completed,
    Failed,
    Canceled,
}

/// Execution outcome reported by an AI actor for a dispatched step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReceiptStatus {
    Completed,
    Failed,
}

/// Hard execution budget enforced by the Stage 3 circuit breaker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalBudget {
    pub max_steps: u32,
    pub max_retries: u32,
    pub timeout_ms: u64,
}

impl Default for GoalBudget {
    fn default() -> Self {
        Self {
            max_steps: 16,
            max_retries: 2,
            timeout_ms: 300_000,
        }
    }
}

/// Ephemeral step specification submitted over IPC when creating a goal.
/// `input` stays strictly in daemon memory (Zeroizing) and is never persisted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalStepSpec {
    pub step_id: String,
    #[serde(default)]
    pub depends_on: Vec<String>,
    #[serde(default)]
    pub required_capabilities: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(default)]
    pub outbound_delivery: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin_action: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_params: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_retries: Option<u32>,
    #[serde(default)]
    pub input: String,
}

/// Metadata-only execution receipt for a goal step attempt.
/// Never carries raw output text or message bodies.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepReceipt {
    pub receipt_id: String,
    pub goal_id: String,
    pub step_id: String,
    pub actor_id: String,
    pub attempt: u32,
    pub status: ReceiptStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_sha256: Option<String>,
    pub output_bytes: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    pub recorded_at_ms: i64,
}

/// Metadata-only goal step record. Step inputs and outputs never live here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalStep {
    pub step_id: String,
    pub state: StepState,
    #[serde(default)]
    pub depends_on: Vec<String>,
    #[serde(default)]
    pub required_capabilities: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    pub outbound_delivery: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin_action: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assigned_actor_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected_channel: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected_target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_id: Option<String>,
    pub input_sha256: String,
    pub input_bytes: usize,
    pub attempts: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_retries: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispatched_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claimed_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_receipt: Option<StepReceipt>,
}

/// Metadata-only autonomous goal record. Never holds descriptions or step text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Goal {
    pub goal_id: String,
    pub owner_actor_id: String,
    pub state: GoalState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub description_sha256: String,
    pub description_bytes: usize,
    pub budget: GoalBudget,
    pub total_dispatches: u32,
    pub total_failures: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub circuit_breaker_reason: Option<String>,
    pub steps: Vec<GoalStep>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    pub deadline_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at_ms: Option<i64>,
}

/// Live AI actor registration with capability tags, latency hint, and heartbeat.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegisteredActor {
    pub actor_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub channels: Vec<String>,
    pub latency_ms: u32,
    pub max_concurrency: u32,
    pub active_steps: u32,
    pub available: bool,
    pub healthy: bool,
    pub last_heartbeat_ms: i64,
    pub ttl_ms: u64,
}

/// Ephemeral in-memory view returned to an AI actor claiming its assigned step.
/// Never persisted to disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaimedStep {
    pub goal_id: String,
    pub step: GoalStep,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal_description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_params: Option<Value>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub upstream_outputs: BTreeMap<String, String>,
}

/// Ephemeral in-memory view returned to the human owner inspecting a goal.
/// `description` is `None` once the goal reaches a terminal state and is zeroized.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalView {
    pub goal: Goal,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}
