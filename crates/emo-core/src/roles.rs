//! Bot & Agent Role Layer Orchestration Primitives.
//!
//! Design:
//! - **Bot** (`RoleKind::Bot`, always `RoleLifecycle::Persistent`):
//!   Long-lived assistant owned by the user (with zero-friction default `"emo 助理"`).
//!   Owns Role-layer memory, binds to a Downstream Engine (or account default), and
//!   can decompose complex goals into child `Agent` tasks.
//! - **Agent** (`RoleKind::Agent`):
//!   - `Persistent` specialist Agent: retains its own Role-layer memory across invocations
//!     (e.g., "法务审查专员", "财报分析专员").
//!   - `Ephemeral` worker Agent: uses pure-RAM working context (zeroized on completion) and
//!     rolls up valuable distilled learnings back into its parent Bot / Entity memory!

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::CoreError;
use crate::memory::{
    DistilledMemoryCandidate, MemoryDistiller, MemoryItem, MemoryLayer, MemorySourceKind,
};
use crate::security::generate_hex_token;

pub const DEFAULT_BOT_ID: &str = "default-emo-bot";
pub const DEFAULT_BOT_NAME: &str = "emo 助理";
pub const DEFAULT_BOT_MISSION: &str =
    "默认通用助理，协助处理日常跨渠道沟通、待办跟进与个人偏好记忆";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoleKind {
    Bot,
    Agent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoleLifecycle {
    Persistent,
    Ephemeral,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoleReplyPolicy {
    RequireApproval,
    AutoReply,
    ManualOnly,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleSpec {
    pub id: String,
    pub name: String,
    pub role_kind: RoleKind,
    pub lifecycle: RoleLifecycle,
    pub parent_bot_id: Option<String>,
    pub engine_id: Option<String>,
    pub mission: String,
    pub reply_policy: RoleReplyPolicy,
    pub is_default_bot: bool,
}

impl RoleSpec {
    pub fn validate(&self) -> Result<(), CoreError> {
        if self.id.trim().is_empty() {
            return Err(CoreError::InvalidInput("role id must not be empty".into()));
        }
        if self.name.trim().is_empty() {
            return Err(CoreError::InvalidInput(
                "role name must not be empty".into(),
            ));
        }
        if self.mission.trim().is_empty() || self.mission.chars().count() > 280 {
            return Err(CoreError::InvalidInput(
                "role mission must be 1..=280 chars".into(),
            ));
        }
        if self.role_kind == RoleKind::Bot {
            if self.lifecycle != RoleLifecycle::Persistent {
                return Err(CoreError::InvalidInput(
                    "bot roles must be persistent".into(),
                ));
            }
            if self.parent_bot_id.is_some() {
                return Err(CoreError::InvalidInput(
                    "bot roles cannot have a parent_bot_id".into(),
                ));
            }
        } else if self.is_default_bot {
            return Err(CoreError::InvalidInput(
                "only a bot role can be marked is_default_bot".into(),
            ));
        }
        Ok(())
    }
}

/// Zero-friction built-in default Bot (`emo 助理`) so beginners work out of the box on Day 1.
pub fn default_emo_bot() -> RoleSpec {
    RoleSpec {
        id: DEFAULT_BOT_ID.to_string(),
        name: DEFAULT_BOT_NAME.to_string(),
        role_kind: RoleKind::Bot,
        lifecycle: RoleLifecycle::Persistent,
        parent_bot_id: None,
        engine_id: None,
        mission: DEFAULT_BOT_MISSION.to_string(),
        reply_policy: RoleReplyPolicy::RequireApproval,
        is_default_bot: true,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentTaskState {
    Running,
    Completed,
    Failed,
    Canceled,
}

/// Live in-memory child Agent execution context spawned by a parent Bot.
/// `ephemeral_working_notes` live strictly in RAM (`Zeroizing<String>`) and are wiped on completion.
pub struct AgentTask {
    pub task_id: String,
    pub account_id: String,
    pub parent_bot_id: String,
    pub agent: RoleSpec,
    pub entity_id: Option<String>,
    pub objective: String,
    pub ephemeral_working_notes: Vec<Zeroizing<String>>,
    pub state: AgentTaskState,
    pub created_at_ms: i64,
    pub completed_at_ms: Option<i64>,
}

/// Result of completing a child Agent task and rolling up distilled cognitive learnings.
#[derive(Debug, Clone, PartialEq)]
pub struct AgentRollupOutcome {
    pub task_id: String,
    pub parent_bot_id: String,
    pub agent_id: String,
    pub agent_lifecycle: RoleLifecycle,
    /// Materialized structured memory items ready for `FactStore::upsert_cognitive_memory`.
    pub rolled_up_memories: Vec<MemoryItem>,
    pub ephemeral_context_cleared: bool,
}

/// Pure-Rust in-memory orchestrator for Bots, persistent specialist Agents, and ephemeral worker Agents.
#[derive(Default)]
pub struct RoleOrchestrator {
    roles: BTreeMap<String, RoleSpec>,
    tasks: BTreeMap<String, AgentTask>,
}

impl RoleOrchestrator {
    /// Creates an orchestrator pre-seeded with the built-in zero-friction `emo 助理` Bot.
    pub fn with_default_bot() -> Self {
        let mut orch = Self::default();
        let bot = default_emo_bot();
        orch.roles.insert(bot.id.clone(), bot);
        orch
    }

    pub fn register_role(&mut self, role: RoleSpec) -> Result<(), CoreError> {
        role.validate()?;
        if role.is_default_bot {
            for existing in self.roles.values_mut() {
                existing.is_default_bot = false;
            }
        }
        self.roles.insert(role.id.clone(), role);
        Ok(())
    }

    pub fn get_role(&self, role_id: &str) -> Option<&RoleSpec> {
        self.roles.get(role_id)
    }

    pub fn default_bot(&self) -> Option<&RoleSpec> {
        self.roles
            .values()
            .find(|r| r.role_kind == RoleKind::Bot && r.is_default_bot)
            .or_else(|| self.roles.values().find(|r| r.role_kind == RoleKind::Bot))
    }

    pub fn list_roles(&self, kind: Option<RoleKind>) -> Vec<&RoleSpec> {
        self.roles
            .values()
            .filter(|r| kind.is_none_or(|k| r.role_kind == k))
            .collect()
    }

    /// Resolves effective engine ID: role's own `engine_id` > parent Bot's `engine_id` > account default.
    pub fn resolve_engine_id<'a>(
        &'a self,
        role_id: &str,
        account_default_engine_id: Option<&'a str>,
    ) -> Option<&'a str> {
        let role = self.roles.get(role_id)?;
        if let Some(ref eid) = role.engine_id {
            return Some(eid.as_str());
        }
        if let Some(ref parent_id) = role.parent_bot_id
            && let Some(parent) = self.roles.get(parent_id)
            && let Some(ref peid) = parent.engine_id
        {
            return Some(peid.as_str());
        }
        account_default_engine_id
    }

    /// Spawns a child Agent task (either a registered persistent specialist or an ephemeral worker)
    /// under an existing parent Bot.
    pub fn spawn_child_agent(
        &mut self,
        account_id: &str,
        parent_bot_id: &str,
        mut agent: RoleSpec,
        entity_id: Option<String>,
        objective: impl Into<String>,
        now_ms: i64,
    ) -> Result<String, CoreError> {
        let Some(parent) = self.roles.get(parent_bot_id) else {
            return Err(CoreError::ActorNotFound);
        };
        if parent.role_kind != RoleKind::Bot {
            return Err(CoreError::InvalidInput(
                "only a bot role may spawn child agent tasks".into(),
            ));
        }
        if agent.role_kind != RoleKind::Agent {
            return Err(CoreError::InvalidInput(
                "spawn_child_agent requires RoleKind::Agent".into(),
            ));
        }
        agent.parent_bot_id = Some(parent_bot_id.to_string());
        agent.validate()?;

        let objective = objective.into();
        if objective.trim().is_empty() {
            return Err(CoreError::InvalidInput(
                "agent task objective must not be empty".into(),
            ));
        }

        if agent.lifecycle == RoleLifecycle::Persistent {
            self.roles.insert(agent.id.clone(), agent.clone());
        }

        let task_id = format!("atask_{}", generate_hex_token(8));
        self.tasks.insert(
            task_id.clone(),
            AgentTask {
                task_id: task_id.clone(),
                account_id: account_id.to_string(),
                parent_bot_id: parent_bot_id.to_string(),
                agent,
                entity_id,
                objective,
                ephemeral_working_notes: Vec::new(),
                state: AgentTaskState::Running,
                created_at_ms: now_ms,
                completed_at_ms: None,
            },
        );
        Ok(task_id)
    }

    /// Appends a transient working note into RAM (`Zeroizing<String>`) for a running Agent task.
    pub fn append_ephemeral_note(&mut self, task_id: &str, note: String) -> Result<(), CoreError> {
        let task = self.tasks.get_mut(task_id).ok_or(CoreError::StepNotFound)?;
        if task.state != AgentTaskState::Running {
            return Err(CoreError::InvalidTransition);
        }
        task.ephemeral_working_notes.push(Zeroizing::new(note));
        Ok(())
    }

    pub fn get_task(&self, task_id: &str) -> Option<&AgentTask> {
        self.tasks.get(task_id)
    }

    /// Completes a child Agent task, wipes its ephemeral RAM working notes, and rolls up
    /// distilled cognitive memories:
    /// - For `Ephemeral` Agents: `Role`-layer learnings roll up to `parent_bot_id` (`AgentRollup`).
    /// - For `Persistent` Agents: `Role`-layer learnings persist under the specialist `agent.id`.
    /// - `Entity` learnings respect `entity_incognito` (0 memories emitted when incognito).
    pub fn complete_agent_task(
        &mut self,
        task_id: &str,
        distilled: &[DistilledMemoryCandidate],
        entity_incognito: bool,
        now_ms: i64,
    ) -> Result<AgentRollupOutcome, CoreError> {
        let task = self.tasks.get_mut(task_id).ok_or(CoreError::StepNotFound)?;
        if task.state != AgentTaskState::Running {
            return Err(CoreError::InvalidTransition);
        }

        let target_role_owner = match task.agent.lifecycle {
            RoleLifecycle::Ephemeral => task.parent_bot_id.as_str(),
            RoleLifecycle::Persistent => task.agent.id.as_str(),
        };

        let rolled_up_memories = MemoryDistiller::materialize_for_upsert(
            distilled,
            &task.account_id,
            target_role_owner,
            task.entity_id.as_deref(),
            entity_incognito,
            MemorySourceKind::AgentRollup,
            now_ms,
        );

        // Explicitly drop/zeroize all RAM-only working context on completion.
        let had_notes = !task.ephemeral_working_notes.is_empty();
        task.ephemeral_working_notes.clear();
        task.state = AgentTaskState::Completed;
        task.completed_at_ms = Some(now_ms);

        // Sanity: ephemeral agent role learnings must never point to an ephemeral agent id.
        debug_assert!(
            task.agent.lifecycle == RoleLifecycle::Persistent
                || rolled_up_memories
                    .iter()
                    .all(|m| m.layer != MemoryLayer::Role || m.owner_id == task.parent_bot_id)
        );

        Ok(AgentRollupOutcome {
            task_id: task.task_id.clone(),
            parent_bot_id: task.parent_bot_id.clone(),
            agent_id: task.agent.id.clone(),
            agent_lifecycle: task.agent.lifecycle,
            rolled_up_memories,
            ephemeral_context_cleared: had_notes
                || task.agent.lifecycle == RoleLifecycle::Ephemeral,
        })
    }
}
