use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};

use emo_proto::{
    Actor, ActorKind, ApprovalMetadata, ApprovalState, ChannelStatus, ClaimedStep, Goal,
    GoalBudget, GoalState, GoalStep, GoalStepSpec, GoalView, Handoff, ReceiptStatus,
    RegisteredActor, Session, SessionState, StepReceipt, StepState, Visibility,
    validate_action_name,
};
use serde_json::Value;
use zeroize::Zeroizing;

use crate::security::{canonical_target, generate_hex_token, sha256_hex};
use crate::{ApprovalEngine, CollabEngine, CoreError};

pub const DEFAULT_ACTOR_TTL_MS: u64 = 60_000;
pub const MAX_ACTOR_TTL_MS: u64 = 3_600_000;
pub const DEFAULT_ACTOR_LATENCY_MS: u32 = 50;
pub const DEFAULT_ACTOR_MAX_CONCURRENCY: u32 = 4;
pub const MAX_GOAL_STEPS: usize = 64;
const MAX_STORED_GOALS: usize = 512;
const MAX_ERROR_CODE_BYTES: usize = 64;

/// Transient in-memory goal & step payloads. Never persisted to disk.
/// Removed and zeroized immediately when a goal enters a terminal state
/// (`Completed`, `CircuitBroken`, or `Canceled`).
struct GoalSecrets {
    description: Zeroizing<String>,
    step_inputs: HashMap<String, Zeroizing<String>>,
    step_action_params: HashMap<String, Zeroizing<String>>,
    step_outputs: HashMap<String, Zeroizing<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteDecision {
    pub actor_id: String,
    pub channel: Option<String>,
    pub target: Option<String>,
}

/// Pure result of a Stage 3 dispatch/receipt/approval-closure state transition.
/// `emo-daemon` persists only the metadata fields returned here to `FactStore`.
#[derive(Debug, Clone)]
pub struct DispatchOutcome {
    pub goal: Goal,
    pub topological_order: Vec<String>,
    pub dispatched_steps: Vec<GoalStep>,
    pub created_or_updated_sessions: Vec<Session>,
    pub recorded_handoffs: Vec<Handoff>,
    pub receipt: Option<StepReceipt>,
    pub receipts: Vec<StepReceipt>,
    pub pending_approval: Option<ApprovalMetadata>,
    pub pending_approvals: Vec<ApprovalMetadata>,
    pub retried: bool,
    pub circuit_broken: bool,
    pub routing_blocked: bool,
}

impl DispatchOutcome {
    fn new(goal: Goal) -> Self {
        Self {
            goal,
            topological_order: Vec::new(),
            dispatched_steps: Vec::new(),
            created_or_updated_sessions: Vec::new(),
            recorded_handoffs: Vec::new(),
            receipt: None,
            receipts: Vec::new(),
            pending_approval: None,
            pending_approvals: Vec::new(),
            retried: false,
            circuit_broken: false,
            routing_blocked: false,
        }
    }
}

/// Stage 3 autonomous goal decomposition, live AI actor registry,
/// deterministic routing engine, execution closure, and circuit breaker.
#[derive(Default)]
pub struct DispatchEngine {
    actors: HashMap<String, RegisteredActor>,
    goals: HashMap<String, Goal>,
    goal_order: Vec<String>,
    secrets: HashMap<String, GoalSecrets>,
}

impl DispatchEngine {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers or refreshes heartbeat for an AI actor.
    /// Agents may only register/update their own `caller.id`; the human owner may register any actor.
    #[allow(clippy::too_many_arguments)]
    pub fn register_actor(
        &mut self,
        caller: &Actor,
        actor_id: Option<String>,
        display_name: Option<String>,
        capabilities: Vec<String>,
        channels: Vec<String>,
        latency_ms: Option<u32>,
        max_concurrency: Option<u32>,
        available: Option<bool>,
        ttl_ms: Option<u64>,
        now_ms: i64,
    ) -> Result<RegisteredActor, CoreError> {
        let target_id = match caller.kind {
            ActorKind::Agent => {
                if let Some(req_id) = actor_id {
                    let req_id = canonical_target(&req_id)?;
                    if req_id != caller.id {
                        return Err(CoreError::Forbidden);
                    }
                    req_id
                } else {
                    canonical_target(&caller.id)?
                }
            }
            ActorKind::Human => {
                let raw = actor_id.ok_or_else(|| {
                    CoreError::InvalidInput("actor_id is required to register an AI actor".into())
                })?;
                canonical_target(&raw)?
            }
        };

        let caps = normalize_tags(capabilities)?;
        let chs = normalize_tags(channels)?;
        let active_steps = self
            .actors
            .get(&target_id)
            .map(|existing| existing.active_steps)
            .unwrap_or(0);
        let avail = available.unwrap_or(true);
        let ttl = ttl_ms
            .unwrap_or(DEFAULT_ACTOR_TTL_MS)
            .clamp(1_000, MAX_ACTOR_TTL_MS);
        let max_conc = max_concurrency
            .unwrap_or(DEFAULT_ACTOR_MAX_CONCURRENCY)
            .max(1);
        let latency = latency_ms.unwrap_or(DEFAULT_ACTOR_LATENCY_MS);

        let record = RegisteredActor {
            actor_id: target_id.clone(),
            display_name: display_name
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
            capabilities: caps,
            channels: chs,
            latency_ms: latency,
            max_concurrency: max_conc,
            active_steps,
            available: avail,
            healthy: avail,
            last_heartbeat_ms: now_ms,
            ttl_ms: ttl,
        };
        self.actors.insert(target_id, record.clone());
        Ok(record)
    }

    /// Lists all registered AI actors with live heartbeat health evaluated at `now_ms`.
    pub fn list_actors(&self, now_ms: i64) -> Vec<RegisteredActor> {
        let mut out: Vec<RegisteredActor> = self
            .actors
            .values()
            .map(|a| {
                let mut cloned = a.clone();
                cloned.healthy = is_actor_healthy(a, now_ms);
                cloned
            })
            .collect();
        out.sort_by(|a, b| a.actor_id.cmp(&b.actor_id));
        out
    }

    /// Deterministic router selecting the best eligible AI actor + channel + target
    /// for a ready step based on capability match, health, least-loaded, and fastest latency.
    /// Fails closed if no eligible channel or actor exists.
    pub fn select_route(
        &self,
        step: &GoalStep,
        goal: &Goal,
        channels: &[ChannelStatus],
        now_ms: i64,
    ) -> Result<RouteDecision, CoreError> {
        let selected_target = step.target.clone().or_else(|| goal.target.clone());
        let requested_channel = step.channel.as_deref().or(goal.channel.as_deref());

        let selected_channel = if let Some(ch_id) = requested_channel {
            let found = channels
                .iter()
                .find(|c| c.channel_id == ch_id && c.connected && c.enabled);
            let Some(ch) = found else {
                return Err(CoreError::NoEligibleChannel);
            };
            if step.outbound_delivery && !ch.capabilities.iter().any(|cap| cap == "send_text") {
                return Err(CoreError::NoEligibleChannel);
            }
            Some(ch.channel_id.clone())
        } else if step.outbound_delivery {
            let mut eligible_channels: Vec<&ChannelStatus> = channels
                .iter()
                .filter(|c| {
                    c.connected && c.enabled && c.capabilities.iter().any(|cap| cap == "send_text")
                })
                .collect();
            eligible_channels.sort_by(|a, b| a.channel_id.cmp(&b.channel_id));
            let Some(first) = eligible_channels.first() else {
                return Err(CoreError::NoEligibleChannel);
            };
            Some(first.channel_id.clone())
        } else {
            let mut connected: Vec<&ChannelStatus> = channels
                .iter()
                .filter(|c| c.connected && c.enabled)
                .collect();
            connected.sort_by(|a, b| a.channel_id.cmp(&b.channel_id));
            let first = connected.first().map(|c| c.channel_id.clone());
            if step.plugin_action.is_some() && first.is_none() {
                return Err(CoreError::NoEligibleChannel);
            }
            first
        };

        let mut eligible_actors: Vec<&RegisteredActor> = self
            .actors
            .values()
            .filter(|actor| {
                is_actor_healthy(actor, now_ms)
                    && actor.active_steps < actor.max_concurrency
                    && step
                        .required_capabilities
                        .iter()
                        .all(|req| actor.capabilities.iter().any(|c| c == req))
                    && match selected_channel.as_deref() {
                        Some(ch) if !actor.channels.is_empty() => {
                            actor.channels.iter().any(|c| c == ch)
                        }
                        _ => true,
                    }
            })
            .collect();

        // Deterministic total order:
        // 1. Least loaded (`active_steps`)
        // 2. Lowest declared latency (`latency_ms`)
        // 3. Tightest capability specialization (`capabilities.len()`)
        // 4. Lexicographic `actor_id`
        eligible_actors.sort_by(|a, b| {
            (
                a.active_steps,
                a.latency_ms,
                a.capabilities.len(),
                a.actor_id.as_str(),
            )
                .cmp(&(
                    b.active_steps,
                    b.latency_ms,
                    b.capabilities.len(),
                    b.actor_id.as_str(),
                ))
        });

        let best = eligible_actors.first().ok_or(CoreError::NoEligibleActor)?;
        Ok(RouteDecision {
            actor_id: best.actor_id.clone(),
            channel: selected_channel,
            target: selected_target,
        })
    }

    /// Creates a new goal with validated DAG dependencies and budget.
    /// Description and step inputs stay strictly in memory (`Zeroizing<String>`).
    #[allow(clippy::too_many_arguments)]
    pub fn create_goal(
        &mut self,
        owner: &Actor,
        description: String,
        channel: Option<String>,
        target: Option<String>,
        step_specs: Vec<GoalStepSpec>,
        budget: Option<GoalBudget>,
        now_ms: i64,
    ) -> Result<Goal, CoreError> {
        if owner.kind != ActorKind::Human {
            return Err(CoreError::Forbidden);
        }
        if description.trim().is_empty() {
            return Err(CoreError::InvalidInput(
                "goal description must not be empty".into(),
            ));
        }
        if step_specs.is_empty() {
            return Err(CoreError::InvalidInput(
                "goal must contain at least one step".into(),
            ));
        }
        if step_specs.len() > MAX_GOAL_STEPS {
            return Err(CoreError::InvalidInput(format!(
                "goal exceeds maximum of {MAX_GOAL_STEPS} steps"
            )));
        }

        let budget = budget.unwrap_or_default();
        if budget.max_steps == 0 {
            return Err(CoreError::InvalidInput(
                "budget.max_steps must be at least 1".into(),
            ));
        }
        if budget.timeout_ms < 1_000 {
            return Err(CoreError::InvalidInput(
                "budget.timeout_ms must be at least 1000ms".into(),
            ));
        }

        let goal_channel = match channel {
            Some(ch) => Some(canonical_target(&ch)?),
            None => None,
        };
        let goal_target = match target {
            Some(tgt) => Some(canonical_target(&tgt)?),
            None => None,
        };

        let mut seen_ids = BTreeSet::new();
        let mut step_inputs = HashMap::new();
        let mut step_action_params = HashMap::new();
        let mut steps = Vec::with_capacity(step_specs.len());

        for spec in step_specs {
            let step_id = canonical_target(&spec.step_id)?;
            if !seen_ids.insert(step_id.clone()) {
                return Err(CoreError::InvalidInput(format!(
                    "duplicate step_id `{step_id}`"
                )));
            }
            let step_channel = match spec.channel {
                Some(ch) => Some(canonical_target(&ch)?),
                None => None,
            };
            let step_target = match spec.target {
                Some(tgt) => Some(canonical_target(&tgt)?),
                None => None,
            };
            let plugin_action = match spec.plugin_action {
                Some(act) => {
                    let trimmed = act.trim().to_string();
                    if trimmed.is_empty() {
                        None
                    } else {
                        validate_action_name("plugin_action", &trimmed)
                            .map_err(|e| CoreError::InvalidInput(e.to_string()))?;
                        Some(trimmed)
                    }
                }
                None => None,
            };
            if spec.action_params.is_some() && plugin_action.is_none() {
                return Err(CoreError::InvalidInput(format!(
                    "step `{step_id}` specifies action_params without plugin_action"
                )));
            }
            if let Some(params_val) = spec.action_params {
                let encoded = serde_json::to_string(&params_val)
                    .map_err(|e| CoreError::InvalidInput(format!("invalid action_params: {e}")))?;
                step_action_params.insert(step_id.clone(), Zeroizing::new(encoded));
            }
            if spec.outbound_delivery && step_target.is_none() && goal_target.is_none() {
                return Err(CoreError::InvalidInput(format!(
                    "outbound delivery step `{step_id}` requires a target conversation"
                )));
            }
            let deps = normalize_tags(spec.depends_on)?;
            let req_caps = normalize_tags(spec.required_capabilities)?;
            let input_sha256 = sha256_hex(spec.input.as_bytes());
            let input_bytes = spec.input.len();
            if !spec.input.is_empty() {
                step_inputs.insert(step_id.clone(), Zeroizing::new(spec.input));
            }
            steps.push(GoalStep {
                step_id,
                state: StepState::Pending,
                depends_on: deps,
                required_capabilities: req_caps,
                channel: step_channel,
                target: step_target,
                outbound_delivery: spec.outbound_delivery,
                plugin_action,
                assigned_actor_id: None,
                selected_channel: None,
                selected_target: None,
                session_id: None,
                handoff_id: None,
                approval_id: None,
                input_sha256,
                input_bytes,
                attempts: 0,
                max_retries: spec.max_retries,
                dispatched_at_ms: None,
                claimed_at_ms: None,
                completed_at_ms: None,
                last_receipt: None,
            });
        }

        validate_step_dag(&steps)?;

        let goal_id = format!("goal_{}", generate_hex_token(12));
        let description_sha256 = sha256_hex(description.as_bytes());
        let description_bytes = description.len();
        let deadline_ms = now_ms.saturating_add(budget.timeout_ms as i64);

        let goal = Goal {
            goal_id: goal_id.clone(),
            owner_actor_id: owner.id.clone(),
            state: GoalState::Pending,
            channel: goal_channel,
            target: goal_target,
            session_id: None,
            description_sha256,
            description_bytes,
            budget,
            total_dispatches: 0,
            total_failures: 0,
            circuit_breaker_reason: None,
            steps,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
            deadline_ms,
            completed_at_ms: None,
        };

        self.secrets.insert(
            goal_id.clone(),
            GoalSecrets {
                description: Zeroizing::new(description),
                step_inputs,
                step_action_params,
                step_outputs: HashMap::new(),
            },
        );
        self.goals.insert(goal_id.clone(), goal.clone());
        self.goal_order.push(goal_id);
        self.evict_old_goals();
        Ok(goal)
    }

    /// Evaluates deadlines on all active goals and trips the circuit breaker on expiry.
    /// Returns goals that transitioned to `CircuitBroken` so daemon can persist metadata.
    pub fn check_timeouts(&mut self, now_ms: i64) -> Vec<Goal> {
        let expired_ids: Vec<String> = self
            .goals
            .values()
            .filter(|g| {
                !g.state.is_terminal() && g.state != GoalState::Pending && now_ms > g.deadline_ms
            })
            .map(|g| g.goal_id.clone())
            .collect();

        let mut updated = Vec::new();
        for gid in expired_ids {
            if let Some(goal) = self.trip_circuit_breaker(&gid, "timeout_exceeded", now_ms) {
                updated.push(goal);
            }
        }
        updated
    }

    /// Lists goals (metadata only). Optionally filtered by `GoalState`.
    pub fn list_goals(&mut self, state: Option<GoalState>, now_ms: i64) -> Vec<Goal> {
        let _ = self.check_timeouts(now_ms);
        self.goal_order
            .iter()
            .rev()
            .filter_map(|id| self.goals.get(id))
            .filter(|g| state.is_none_or(|wanted| g.state == wanted))
            .cloned()
            .collect()
    }

    /// Returns a goal view; ephemeral in-memory `description` is exposed ONLY to the human owner
    /// and becomes `None` once zeroized on terminal state.
    pub fn get_goal(
        &mut self,
        caller: &Actor,
        goal_id: &str,
        now_ms: i64,
    ) -> Result<GoalView, CoreError> {
        let _ = self.check_timeouts(now_ms);
        let goal = self
            .goals
            .get(goal_id)
            .ok_or(CoreError::GoalNotFound)?
            .clone();
        let description = if caller.kind == ActorKind::Human {
            self.secrets.get(goal_id).map(|s| s.description.to_string())
        } else {
            None
        };
        Ok(GoalView { goal, description })
    }

    /// Dispatches all currently ready steps of a goal via the deterministic router,
    /// creating or handing off a linked Stage 2 `Session`.
    /// Fails closed if no eligible actor/channel exists for ready steps.
    pub fn dispatch_goal(
        &mut self,
        caller: &Actor,
        goal_id: &str,
        channels: &[ChannelStatus],
        collab: &mut CollabEngine,
        now_ms: i64,
    ) -> Result<DispatchOutcome, CoreError> {
        if caller.kind != ActorKind::Human {
            return Err(CoreError::Forbidden);
        }
        let _ = self.check_timeouts(now_ms);

        let goal_snapshot = self
            .goals
            .get(goal_id)
            .ok_or(CoreError::GoalNotFound)?
            .clone();
        if goal_snapshot.state == GoalState::CircuitBroken {
            return Err(CoreError::CircuitBroken(
                goal_snapshot
                    .circuit_breaker_reason
                    .unwrap_or_else(|| "circuit_broken".into()),
            ));
        }
        if goal_snapshot.state.is_terminal() {
            return Err(CoreError::InvalidTransition);
        }
        if now_ms > goal_snapshot.deadline_ms {
            let broken = self
                .trip_circuit_breaker(goal_id, "timeout_exceeded", now_ms)
                .expect("goal exists");
            let mut out = DispatchOutcome::new(broken);
            out.circuit_broken = true;
            return Ok(out);
        }

        let ready_indices = find_ready_step_indices(&goal_snapshot);
        if ready_indices.is_empty() {
            return Ok(DispatchOutcome::new(goal_snapshot));
        }

        // Fail closed before mutating goal state if the first ready step cannot be routed.
        let first_step = &goal_snapshot.steps[ready_indices[0]];
        self.select_route(first_step, &goal_snapshot, channels, now_ms)?;

        let mut outcome = DispatchOutcome::new(goal_snapshot);
        self.dispatch_ready_steps(goal_id, channels, collab, now_ms, &mut outcome);
        if let Some(latest) = self.goals.get(goal_id) {
            outcome.goal = latest.clone();
        }
        Ok(outcome)
    }

    /// Autonomously advances a Stage 3 Goal DAG in validated topological order:
    /// 1. Validates DAG acyclicity fail-closed (`CoreError::CyclicDependencies`).
    /// 2. Matches each ready step against registered online Harness actors by
    ///    `required_capabilities`, channel affinity, load, and latency.
    /// 3. Automatically claims and advances non-outbound compute steps while
    ///    recording metadata-only `StepReceipt`s.
    /// 4. Halts and stages explicit `ApprovalEngine` gates for ANY step with
    ///    `outbound_delivery: true` or a `plugin_action` declaring `requires_approval: true`
    ///    (NEVER bypassing explicit human approval).
    /// 5. Creates/hands off linked Stage 2 sessions so `emo-daemon` guarantees
    ///    Stage 2 Auto-Surface on unpinned target conversations.
    #[allow(clippy::too_many_arguments)]
    pub fn run_goal(
        &mut self,
        caller: &Actor,
        goal_id: &str,
        channels: &[ChannelStatus],
        action_approval_requirements: &HashMap<(String, String), bool>,
        collab: &mut CollabEngine,
        approvals: &mut ApprovalEngine,
        now_ms: i64,
    ) -> Result<DispatchOutcome, CoreError> {
        if caller.kind != ActorKind::Human {
            return Err(CoreError::Forbidden);
        }
        let _ = self.check_timeouts(now_ms);

        let goal_snapshot = self
            .goals
            .get(goal_id)
            .ok_or(CoreError::GoalNotFound)?
            .clone();
        if goal_snapshot.state == GoalState::CircuitBroken {
            return Err(CoreError::CircuitBroken(
                goal_snapshot
                    .circuit_breaker_reason
                    .unwrap_or_else(|| "circuit_broken".into()),
            ));
        }
        if goal_snapshot.state.is_terminal() {
            return Err(CoreError::InvalidTransition);
        }

        // Validate DAG acyclicity fail-closed and capture deterministic topological order.
        let topo_order = validate_step_dag(&goal_snapshot.steps)?;

        if now_ms > goal_snapshot.deadline_ms {
            let broken = self
                .trip_circuit_breaker(goal_id, "timeout_exceeded", now_ms)
                .expect("goal exists");
            let mut out = DispatchOutcome::new(broken);
            out.topological_order = topo_order;
            out.circuit_broken = true;
            return Ok(out);
        }

        let mut outcome = DispatchOutcome::new(goal_snapshot);
        outcome.topological_order = topo_order.clone();

        let id_to_idx: HashMap<String, usize> = outcome
            .goal
            .steps
            .iter()
            .enumerate()
            .map(|(i, s)| (s.step_id.clone(), i))
            .collect();
        let topo_indices: Vec<usize> = topo_order
            .iter()
            .filter_map(|sid| id_to_idx.get(sid).copied())
            .collect();

        let max_iterations = outcome
            .goal
            .budget
            .max_steps
            .saturating_add(outcome.goal.steps.len() as u32)
            .max(1);

        for _ in 0..max_iterations {
            let goal_cur = match self.goals.get(goal_id) {
                Some(g) if !g.state.is_terminal() => g.clone(),
                _ => break,
            };

            let completed_ids: BTreeSet<&str> = goal_cur
                .steps
                .iter()
                .filter(|s| s.state == StepState::Completed)
                .map(|s| s.step_id.as_str())
                .collect();

            // Select actionable steps in strict topological order:
            // already-dispatched steps plus ready steps whose dependencies are all completed.
            let actionable: Vec<usize> = topo_indices
                .iter()
                .copied()
                .filter(|&idx| {
                    let s = &goal_cur.steps[idx];
                    s.state == StepState::Dispatched
                        || (matches!(s.state, StepState::Pending | StepState::Ready)
                            && s.depends_on
                                .iter()
                                .all(|dep| completed_ids.contains(dep.as_str())))
                })
                .collect();

            if actionable.is_empty() {
                break;
            }

            let mut progressed = false;

            for step_idx in actionable {
                let goal_snap = match self.goals.get(goal_id) {
                    Some(g) if !g.state.is_terminal() => g.clone(),
                    _ => break,
                };
                if now_ms > goal_snap.deadline_ms {
                    self.trip_circuit_breaker(goal_id, "timeout_exceeded", now_ms);
                    outcome.circuit_broken = true;
                    break;
                }

                // Dispatch if Pending or Ready.
                if matches!(
                    goal_snap.steps[step_idx].state,
                    StepState::Pending | StepState::Ready
                ) {
                    if goal_snap.total_dispatches >= goal_snap.budget.max_steps {
                        self.trip_circuit_breaker(goal_id, "max_steps_exceeded", now_ms);
                        outcome.circuit_broken = true;
                        break;
                    }
                    let step_snap = &goal_snap.steps[step_idx];
                    match self.select_route(step_snap, &goal_snap, channels, now_ms) {
                        Ok(route) => {
                            let dispatched = self.apply_dispatch(
                                goal_id,
                                step_idx,
                                route,
                                collab,
                                now_ms,
                                &mut outcome,
                            );
                            outcome.dispatched_steps.push(dispatched);
                        }
                        Err(err) => {
                            if let Some(goal) = self.goals.get_mut(goal_id) {
                                goal.steps[step_idx].state = StepState::Ready;
                                goal.updated_at_ms = now_ms;
                            }
                            outcome.routing_blocked = true;
                            if outcome.dispatched_steps.is_empty() && outcome.receipts.is_empty() {
                                return Err(err);
                            }
                            continue;
                        }
                    }
                }

                // Step is now Dispatched: claim it and advance or gate on explicit approval.
                let (
                    step_id,
                    attempt,
                    assigned_actor,
                    is_outbound,
                    step_plugin_action,
                    sel_channel,
                    sel_target,
                    step_sess,
                    depends_on,
                ) = {
                    let goal = self.goals.get_mut(goal_id).expect("goal exists");
                    let step = &mut goal.steps[step_idx];
                    if step.state != StepState::Dispatched {
                        continue;
                    }
                    step.claimed_at_ms.get_or_insert(now_ms);
                    goal.updated_at_ms = now_ms;
                    let Some(aid) = step.assigned_actor_id.clone() else {
                        continue;
                    };
                    (
                        step.step_id.clone(),
                        step.attempts,
                        aid,
                        step.outbound_delivery,
                        step.plugin_action.clone(),
                        step.selected_channel.clone(),
                        step.selected_target.clone(),
                        step.session_id.clone(),
                        step.depends_on.clone(),
                    )
                };

                let mut action_requires_approval = false;
                if let Some(ref action_name) = step_plugin_action {
                    let ch_name = sel_channel.as_deref().unwrap_or("");
                    match action_approval_requirements
                        .get(&(ch_name.to_string(), action_name.clone()))
                    {
                        Some(&req) => action_requires_approval = req,
                        None => {
                            if let Some(actor) = self.actors.get_mut(&assigned_actor) {
                                actor.active_steps = actor.active_steps.saturating_sub(1);
                            }
                            return Err(CoreError::InvalidInput(format!(
                                "plugin `{ch_name}` does not declare extension action `{action_name}`"
                            )));
                        }
                    }
                }

                if let Some(ref action_name) = step_plugin_action
                    && action_requires_approval
                {
                    let ch = sel_channel.ok_or(CoreError::NoEligibleChannel)?;
                    let tgt = sel_target.unwrap_or_else(|| format!("action:{action_name}"));
                    let params_json = self
                        .secrets
                        .get(goal_id)
                        .and_then(|s| s.step_action_params.get(&step_id))
                        .map(|z| z.to_string())
                        .unwrap_or_else(|| "{}".to_string());

                    let approval_meta = approvals.prepare_plugin_action(
                        &ch,
                        &tgt,
                        action_name,
                        params_json,
                        step_sess,
                        &assigned_actor,
                        None,
                        now_ms,
                    )?;
                    let receipt = StepReceipt {
                        receipt_id: format!("rcp_{}", generate_hex_token(12)),
                        goal_id: goal_id.to_string(),
                        step_id: step_id.clone(),
                        actor_id: assigned_actor.clone(),
                        attempt,
                        status: ReceiptStatus::Completed,
                        output_sha256: Some(approval_meta.body_sha256.clone()),
                        output_bytes: approval_meta.body_bytes,
                        error_code: None,
                        recorded_at_ms: now_ms,
                    };

                    if let Some(actor) = self.actors.get_mut(&assigned_actor) {
                        actor.active_steps = actor.active_steps.saturating_sub(1);
                        actor.last_heartbeat_ms = now_ms;
                    }
                    {
                        let goal = self.goals.get_mut(goal_id).expect("goal exists");
                        let step = &mut goal.steps[step_idx];
                        step.last_receipt = Some(receipt.clone());
                        step.approval_id = Some(approval_meta.approval_id.clone());
                        step.state = StepState::AwaitingApproval;
                        goal.state = GoalState::AwaitingApproval;
                        goal.updated_at_ms = now_ms;
                    }
                    outcome.receipt = Some(receipt.clone());
                    outcome.receipts.push(receipt);
                    outcome.pending_approval = Some(approval_meta.clone());
                    outcome.pending_approvals.push(approval_meta);
                    continue;
                }

                if is_outbound {
                    let ch = sel_channel.ok_or(CoreError::NoEligibleChannel)?;
                    let tgt = sel_target.ok_or_else(|| {
                        CoreError::InvalidInput("outbound step missing target".into())
                    })?;
                    let outbound_text = self
                        .secrets
                        .get(goal_id)
                        .and_then(|s| {
                            s.step_inputs
                                .get(&step_id)
                                .map(|z| z.to_string())
                                .filter(|t| !t.is_empty())
                                .or_else(|| {
                                    let joined: Vec<String> = depends_on
                                        .iter()
                                        .filter_map(|dep| s.step_outputs.get(dep))
                                        .map(|z| z.to_string())
                                        .filter(|t| !t.is_empty())
                                        .collect();
                                    if joined.is_empty() {
                                        None
                                    } else {
                                        Some(joined.join("\n"))
                                    }
                                })
                                .or_else(|| {
                                    let d = s.description.to_string();
                                    if d.is_empty() { None } else { Some(d) }
                                })
                        })
                        .ok_or_else(|| {
                            CoreError::InvalidInput(
                                "outbound delivery step requires non-empty text".into(),
                            )
                        })?;

                    let approval_meta = approvals.prepare(
                        &ch,
                        &tgt,
                        outbound_text,
                        None,
                        step_sess,
                        &assigned_actor,
                        None,
                        now_ms,
                    )?;
                    let receipt = StepReceipt {
                        receipt_id: format!("rcp_{}", generate_hex_token(12)),
                        goal_id: goal_id.to_string(),
                        step_id: step_id.clone(),
                        actor_id: assigned_actor.clone(),
                        attempt,
                        status: ReceiptStatus::Completed,
                        output_sha256: Some(approval_meta.body_sha256.clone()),
                        output_bytes: approval_meta.body_bytes,
                        error_code: None,
                        recorded_at_ms: now_ms,
                    };

                    if let Some(actor) = self.actors.get_mut(&assigned_actor) {
                        actor.active_steps = actor.active_steps.saturating_sub(1);
                        actor.last_heartbeat_ms = now_ms;
                    }
                    {
                        let goal = self.goals.get_mut(goal_id).expect("goal exists");
                        let step = &mut goal.steps[step_idx];
                        step.last_receipt = Some(receipt.clone());
                        step.approval_id = Some(approval_meta.approval_id.clone());
                        step.state = StepState::AwaitingApproval;
                        goal.state = GoalState::AwaitingApproval;
                        goal.updated_at_ms = now_ms;
                    }
                    outcome.receipt = Some(receipt.clone());
                    outcome.receipts.push(receipt);
                    outcome.pending_approval = Some(approval_meta.clone());
                    outcome.pending_approvals.push(approval_meta);
                    continue;
                }

                // Non-outbound compute step: compute ephemeral in-memory output, record metadata receipt,
                // mark Completed, release actor slot, and continue advancing DAG!
                let ephemeral_output = self
                    .secrets
                    .get(goal_id)
                    .and_then(|s| s.step_inputs.get(&step_id).map(|z| z.to_string()))
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| format!("completed:{step_id}:by:{assigned_actor}"));
                let out_sha = sha256_hex(ephemeral_output.as_bytes());
                let out_bytes = ephemeral_output.len();
                if let Some(secrets) = self.secrets.get_mut(goal_id) {
                    secrets
                        .step_outputs
                        .insert(step_id.clone(), Zeroizing::new(ephemeral_output));
                }

                let receipt = StepReceipt {
                    receipt_id: format!("rcp_{}", generate_hex_token(12)),
                    goal_id: goal_id.to_string(),
                    step_id: step_id.clone(),
                    actor_id: assigned_actor.clone(),
                    attempt,
                    status: ReceiptStatus::Completed,
                    output_sha256: Some(out_sha),
                    output_bytes: out_bytes,
                    error_code: None,
                    recorded_at_ms: now_ms,
                };

                if let Some(actor) = self.actors.get_mut(&assigned_actor) {
                    actor.active_steps = actor.active_steps.saturating_sub(1);
                    actor.last_heartbeat_ms = now_ms;
                }
                {
                    let goal = self.goals.get_mut(goal_id).expect("goal exists");
                    let step = &mut goal.steps[step_idx];
                    step.last_receipt = Some(receipt.clone());
                    step.state = StepState::Completed;
                    step.completed_at_ms = Some(now_ms);
                    goal.updated_at_ms = now_ms;
                }
                outcome.receipt = Some(receipt.clone());
                outcome.receipts.push(receipt);
                progressed = true;
            }

            let all_completed = self
                .goals
                .get(goal_id)
                .is_some_and(|g| g.steps.iter().all(|s| s.state == StepState::Completed));
            if all_completed {
                if let Some(goal) = self.goals.get_mut(goal_id) {
                    goal.state = GoalState::Completed;
                    goal.completed_at_ms = Some(now_ms);
                    goal.updated_at_ms = now_ms;
                }
                self.secrets.remove(goal_id);
                break;
            }

            if !progressed || outcome.circuit_broken {
                break;
            }
        }

        if let Some(latest) = self.goals.get(goal_id) {
            outcome.goal = latest.clone();
        }
        Ok(outcome)
    }

    /// Claims a dispatched step assigned to `caller.id` (server-enforced).
    /// Returns ephemeral in-memory step input and completed upstream outputs ONLY to the assigned actor.
    pub fn claim_goal_step(
        &mut self,
        caller: &Actor,
        goal_id: Option<&str>,
        step_id: Option<&str>,
        now_ms: i64,
    ) -> Result<Option<ClaimedStep>, CoreError> {
        let _ = self.check_timeouts(now_ms);

        // Prefer unclaimed dispatched steps first, then fall back to already-claimed dispatched steps.
        let mut candidate: Option<(String, usize, bool)> = None;
        for gid in &self.goal_order {
            if let Some(filter_gid) = goal_id
                && gid != filter_gid
            {
                continue;
            }
            let Some(goal) = self.goals.get(gid) else {
                continue;
            };
            if goal.state != GoalState::Running {
                continue;
            }
            for (idx, step) in goal.steps.iter().enumerate() {
                if let Some(filter_sid) = step_id
                    && step.step_id != filter_sid
                {
                    continue;
                }
                if step.state == StepState::Dispatched
                    && step.assigned_actor_id.as_deref() == Some(caller.id.as_str())
                {
                    let unclaimed = step.claimed_at_ms.is_none();
                    if unclaimed {
                        candidate = Some((gid.clone(), idx, true));
                        break;
                    } else if candidate.is_none() {
                        candidate = Some((gid.clone(), idx, false));
                    }
                }
            }
            if candidate.as_ref().is_some_and(|c| c.2) {
                break;
            }
        }

        let Some((gid, step_idx, _)) = candidate else {
            return Ok(None);
        };

        let goal = self.goals.get_mut(&gid).expect("goal exists");
        let step = &mut goal.steps[step_idx];
        step.claimed_at_ms.get_or_insert(now_ms);
        goal.updated_at_ms = now_ms;
        let step_clone = step.clone();

        let (goal_description, input, action_params, upstream_outputs) =
            if let Some(secrets) = self.secrets.get(&gid) {
                let mut upstream = BTreeMap::new();
                for dep in &step_clone.depends_on {
                    if let Some(val) = secrets.step_outputs.get(dep) {
                        upstream.insert(dep.clone(), val.to_string());
                    }
                }
                let parsed_params = secrets
                    .step_action_params
                    .get(&step_clone.step_id)
                    .and_then(|raw| serde_json::from_str::<Value>(raw).ok());
                (
                    Some(secrets.description.to_string()),
                    secrets
                        .step_inputs
                        .get(&step_clone.step_id)
                        .map(|s| s.to_string()),
                    parsed_params,
                    upstream,
                )
            } else {
                (None, None, None, BTreeMap::new())
            };

        Ok(Some(ClaimedStep {
            goal_id: gid,
            step: step_clone,
            goal_description,
            input,
            action_params,
            upstream_outputs,
        }))
    }

    /// Returns `(selected_channel, plugin_action)` for a goal step so the daemon
    /// can query plugin action approval requirements before closing a step receipt.
    pub fn get_step_action_context(
        &self,
        goal_id: &str,
        step_id: &str,
    ) -> Option<(Option<String>, Option<String>)> {
        let goal = self.goals.get(goal_id)?;
        let step = goal.steps.iter().find(|s| s.step_id == step_id)?;
        Some((step.selected_channel.clone(), step.plugin_action.clone()))
    }

    /// Reports a step execution receipt (`completed` or `failed`) from the assigned actor.
    /// - On `completed` for a compute step: stores ephemeral output in memory, advances DAG,
    ///   autonomously routes downstream steps with Stage 2 session handoff, or completes & zeroizes goal.
    /// - On `completed` for an `outbound_delivery` step: stages a single-use human approval via
    ///   `ApprovalEngine` (NEVER silently auto-sends) and sets goal/step to `awaiting_approval`.
    /// - On `failed`: automatically retries up to `max_retries` within budget, or trips the
    ///   circuit breaker (`circuit_broken`) deterministically with zero runaway loops.
    #[allow(clippy::too_many_arguments)]
    pub fn report_step_receipt(
        &mut self,
        caller: &Actor,
        goal_id: &str,
        step_id: &str,
        status: ReceiptStatus,
        output: Option<String>,
        outbound_text: Option<String>,
        action_params: Option<Value>,
        action_requires_approval: bool,
        approval_id: Option<String>,
        error_code: Option<String>,
        channels: &[ChannelStatus],
        collab: &mut CollabEngine,
        approvals: &mut ApprovalEngine,
        now_ms: i64,
    ) -> Result<DispatchOutcome, CoreError> {
        let _ = self.check_timeouts(now_ms);

        let (
            step_idx,
            attempt,
            assigned_actor,
            is_outbound,
            step_plugin_action,
            sel_channel,
            sel_target,
            step_sess,
        ) = {
            let goal = self.goals.get(goal_id).ok_or(CoreError::GoalNotFound)?;
            if goal.state == GoalState::CircuitBroken {
                return Err(CoreError::CircuitBroken(
                    goal.circuit_breaker_reason
                        .clone()
                        .unwrap_or_else(|| "circuit_broken".into()),
                ));
            }
            if goal.state.is_terminal() {
                return Err(CoreError::InvalidTransition);
            }
            let (idx, step) = goal
                .steps
                .iter()
                .enumerate()
                .find(|(_, s)| s.step_id == step_id)
                .ok_or(CoreError::StepNotFound)?;
            if step.state != StepState::Dispatched {
                return Err(CoreError::InvalidTransition);
            }
            if step.assigned_actor_id.as_deref() != Some(caller.id.as_str()) {
                return Err(CoreError::Forbidden);
            }
            (
                idx,
                step.attempts,
                caller.id.clone(),
                step.outbound_delivery,
                step.plugin_action.clone(),
                step.selected_channel.clone(),
                step.selected_target.clone(),
                step.session_id.clone(),
            )
        };

        let sanitized_err = match error_code {
            Some(code) if !code.trim().is_empty() => {
                let c = canonical_target(&code)?;
                if c.len() > MAX_ERROR_CODE_BYTES {
                    return Err(CoreError::InvalidInput(
                        "error_code exceeds max 64 bytes".into(),
                    ));
                }
                Some(c)
            }
            _ => None,
        };

        let payload_for_hash = outbound_text.as_deref().or(output.as_deref());
        let (output_sha256, output_bytes) = match payload_for_hash {
            Some(text) if !text.is_empty() => (Some(sha256_hex(text.as_bytes())), text.len()),
            _ => (None, 0),
        };

        let receipt = StepReceipt {
            receipt_id: format!("rcp_{}", generate_hex_token(12)),
            goal_id: goal_id.to_string(),
            step_id: step_id.to_string(),
            actor_id: assigned_actor.clone(),
            attempt,
            status,
            output_sha256,
            output_bytes,
            error_code: sanitized_err,
            recorded_at_ms: now_ms,
        };

        // Release actor slot for this finished attempt.
        if let Some(actor) = self.actors.get_mut(&assigned_actor) {
            actor.active_steps = actor.active_steps.saturating_sub(1);
            actor.last_heartbeat_ms = now_ms;
        }

        let mut outcome = DispatchOutcome::new(self.goals.get(goal_id).unwrap().clone());
        outcome.receipt = Some(receipt.clone());

        match status {
            ReceiptStatus::Completed => {
                if let Some(ref action_name) = step_plugin_action
                    && action_requires_approval
                {
                    let ch = sel_channel.ok_or(CoreError::NoEligibleChannel)?;
                    let tgt = sel_target.unwrap_or_else(|| format!("action:{action_name}"));

                    let approval_meta = if let Some(aid) = approval_id {
                        let meta = approvals
                            .get_metadata(&aid, now_ms)
                            .ok_or(CoreError::ApprovalNotFound)?;
                        if meta.channel != ch
                            || meta.plugin_action.as_deref() != Some(action_name.as_str())
                        {
                            return Err(CoreError::ApprovalBindingMismatch);
                        }
                        if meta.state != ApprovalState::Pending
                            && meta.state != ApprovalState::Approved
                        {
                            return Err(CoreError::InvalidTransition);
                        }
                        meta
                    } else {
                        let params_json = if let Some(override_params) = action_params {
                            serde_json::to_string(&override_params).map_err(|e| {
                                CoreError::InvalidInput(format!("invalid action_params: {e}"))
                            })?
                        } else if let Some(stored) = self
                            .secrets
                            .get(goal_id)
                            .and_then(|s| s.step_action_params.get(step_id))
                        {
                            stored.to_string()
                        } else {
                            "{}".to_string()
                        };
                        approvals.prepare_plugin_action(
                            &ch,
                            &tgt,
                            action_name,
                            params_json,
                            step_sess,
                            &caller.id,
                            None,
                            now_ms,
                        )?
                    };

                    let already_executed = approval_meta.state == ApprovalState::Approved
                        && approval_meta.sent_message_id.is_some();

                    {
                        let goal = self.goals.get_mut(goal_id).expect("goal exists");
                        let step = &mut goal.steps[step_idx];
                        step.last_receipt = Some(receipt);
                        step.approval_id = Some(approval_meta.approval_id.clone());
                        if already_executed {
                            step.state = StepState::Completed;
                            step.completed_at_ms = Some(now_ms);
                        } else {
                            step.state = StepState::AwaitingApproval;
                            goal.state = GoalState::AwaitingApproval;
                        }
                        goal.updated_at_ms = now_ms;
                    }

                    if already_executed {
                        self.advance_after_step_completed(
                            goal_id,
                            channels,
                            collab,
                            now_ms,
                            &mut outcome,
                        );
                    } else {
                        outcome.pending_approval = Some(approval_meta);
                    }
                } else if is_outbound {
                    let ch = sel_channel.ok_or(CoreError::NoEligibleChannel)?;
                    let tgt = sel_target.ok_or_else(|| {
                        CoreError::InvalidInput("outbound step missing target".into())
                    })?;

                    let approval_meta = if let Some(aid) = approval_id {
                        let meta = approvals
                            .get_metadata(&aid, now_ms)
                            .ok_or(CoreError::ApprovalNotFound)?;
                        if meta.channel != ch || meta.target != tgt {
                            return Err(CoreError::ApprovalBindingMismatch);
                        }
                        if meta.state != ApprovalState::Pending
                            && meta.state != ApprovalState::Approved
                        {
                            return Err(CoreError::InvalidTransition);
                        }
                        meta
                    } else {
                        let text = outbound_text
                            .filter(|s| !s.is_empty())
                            .or_else(|| output.clone().filter(|s| !s.is_empty()))
                            .or_else(|| {
                                self.secrets
                                    .get(goal_id)
                                    .and_then(|s| s.step_inputs.get(step_id))
                                    .map(|z| z.to_string())
                            })
                            .ok_or_else(|| {
                                CoreError::InvalidInput(
                                    "outbound delivery step requires non-empty text".into(),
                                )
                            })?;
                        approvals
                            .prepare(&ch, &tgt, text, None, step_sess, &caller.id, None, now_ms)?
                    };

                    let already_sent = approval_meta.state == ApprovalState::Approved
                        && approval_meta.sent_message_id.is_some();

                    {
                        let goal = self.goals.get_mut(goal_id).expect("goal exists");
                        let step = &mut goal.steps[step_idx];
                        step.last_receipt = Some(receipt);
                        step.approval_id = Some(approval_meta.approval_id.clone());
                        if already_sent {
                            step.state = StepState::Completed;
                            step.completed_at_ms = Some(now_ms);
                        } else {
                            step.state = StepState::AwaitingApproval;
                            goal.state = GoalState::AwaitingApproval;
                        }
                        goal.updated_at_ms = now_ms;
                    }

                    if already_sent {
                        self.advance_after_step_completed(
                            goal_id,
                            channels,
                            collab,
                            now_ms,
                            &mut outcome,
                        );
                    } else {
                        outcome.pending_approval = Some(approval_meta);
                    }
                } else {
                    if let Some(out_text) = output
                        && !out_text.is_empty()
                        && let Some(secrets) = self.secrets.get_mut(goal_id)
                    {
                        secrets
                            .step_outputs
                            .insert(step_id.to_string(), Zeroizing::new(out_text));
                    }
                    {
                        let goal = self.goals.get_mut(goal_id).expect("goal exists");
                        let step = &mut goal.steps[step_idx];
                        step.last_receipt = Some(receipt);
                        step.state = StepState::Completed;
                        step.completed_at_ms = Some(now_ms);
                        goal.updated_at_ms = now_ms;
                    }
                    self.advance_after_step_completed(
                        goal_id,
                        channels,
                        collab,
                        now_ms,
                        &mut outcome,
                    );
                }
            }
            ReceiptStatus::Failed => {
                let (max_retries, attempts_used, total_dispatches, max_steps, deadline_ms) = {
                    let goal = self.goals.get_mut(goal_id).expect("goal exists");
                    goal.total_failures += 1;
                    goal.updated_at_ms = now_ms;
                    let step = &mut goal.steps[step_idx];
                    step.last_receipt = Some(receipt);
                    let eff_retries = step.max_retries.unwrap_or(goal.budget.max_retries);
                    (
                        eff_retries,
                        step.attempts,
                        goal.total_dispatches,
                        goal.budget.max_steps,
                        goal.deadline_ms,
                    )
                };

                // Initial attempt = 1; up to `max_retries` retries => max total attempts = 1 + max_retries.
                // So if `attempts_used > max_retries`, retry budget is exhausted!
                if attempts_used > max_retries {
                    if let Some(goal) = self.goals.get_mut(goal_id) {
                        goal.steps[step_idx].state = StepState::Failed;
                    }
                    self.trip_circuit_breaker(goal_id, "max_retries_exceeded", now_ms);
                    outcome.circuit_broken = true;
                } else if total_dispatches >= max_steps {
                    if let Some(goal) = self.goals.get_mut(goal_id) {
                        goal.steps[step_idx].state = StepState::Failed;
                    }
                    self.trip_circuit_breaker(goal_id, "max_steps_exceeded", now_ms);
                    outcome.circuit_broken = true;
                } else if now_ms > deadline_ms {
                    if let Some(goal) = self.goals.get_mut(goal_id) {
                        goal.steps[step_idx].state = StepState::Failed;
                    }
                    self.trip_circuit_breaker(goal_id, "timeout_exceeded", now_ms);
                    outcome.circuit_broken = true;
                } else {
                    let goal_snap = self.goals.get(goal_id).expect("goal exists").clone();
                    let step_snap = &goal_snap.steps[step_idx];
                    match self.select_route(step_snap, &goal_snap, channels, now_ms) {
                        Ok(route) => {
                            let dispatched = self.apply_dispatch(
                                goal_id,
                                step_idx,
                                route,
                                collab,
                                now_ms,
                                &mut outcome,
                            );
                            outcome.retried = true;
                            outcome.dispatched_steps.push(dispatched);
                        }
                        Err(_) => {
                            if let Some(goal) = self.goals.get_mut(goal_id) {
                                goal.steps[step_idx].state = StepState::Failed;
                            }
                            self.trip_circuit_breaker(goal_id, "no_eligible_actor", now_ms);
                            outcome.circuit_broken = true;
                        }
                    }
                }
            }
        }

        outcome.goal = self.goals.get(goal_id).expect("goal exists").clone();
        Ok(outcome)
    }

    /// Completes or trips a goal step waiting on a human outbound-send approval.
    pub fn on_approval_resolved(
        &mut self,
        approval_id: &str,
        approved_and_sent: bool,
        channels: &[ChannelStatus],
        collab: &mut CollabEngine,
        now_ms: i64,
    ) -> Option<DispatchOutcome> {
        let found = self.goals.iter().find_map(|(gid, goal)| {
            if goal.state.is_terminal() {
                return None;
            }
            goal.steps.iter().enumerate().find_map(|(idx, step)| {
                if step.state == StepState::AwaitingApproval
                    && step.approval_id.as_deref() == Some(approval_id)
                {
                    Some((gid.clone(), idx))
                } else {
                    None
                }
            })
        });

        let (goal_id, step_idx) = found?;
        let mut outcome = DispatchOutcome::new(self.goals.get(&goal_id)?.clone());

        if approved_and_sent {
            {
                let goal = self.goals.get_mut(&goal_id)?;
                let step = &mut goal.steps[step_idx];
                step.state = StepState::Completed;
                step.completed_at_ms = Some(now_ms);
                goal.state = GoalState::Running;
                goal.updated_at_ms = now_ms;
            }
            self.advance_after_step_completed(&goal_id, channels, collab, now_ms, &mut outcome);
        } else {
            {
                let goal = self.goals.get_mut(&goal_id)?;
                goal.steps[step_idx].state = StepState::Failed;
                goal.total_failures += 1;
            }
            self.trip_circuit_breaker(&goal_id, "approval_rejected", now_ms);
            outcome.circuit_broken = true;
        }

        outcome.goal = self.goals.get(&goal_id)?.clone();
        Some(outcome)
    }

    /// Cancels a non-terminal goal, releases any actor slots, and immediately zeroizes
    /// all in-memory goal description & step payloads.
    pub fn cancel_goal(
        &mut self,
        caller: &Actor,
        goal_id: &str,
        now_ms: i64,
    ) -> Result<Goal, CoreError> {
        if caller.kind != ActorKind::Human {
            return Err(CoreError::Forbidden);
        }
        let goal = self.goals.get_mut(goal_id).ok_or(CoreError::GoalNotFound)?;
        if goal.state.is_terminal() {
            return Err(CoreError::InvalidTransition);
        }
        let mut release_actors = Vec::new();
        for step in &mut goal.steps {
            if step.state == StepState::Dispatched
                && let Some(aid) = &step.assigned_actor_id
            {
                release_actors.push(aid.clone());
            }
            if step.state != StepState::Completed && step.state != StepState::Failed {
                step.state = StepState::Canceled;
            }
        }
        goal.state = GoalState::Canceled;
        goal.completed_at_ms = Some(now_ms);
        goal.updated_at_ms = now_ms;
        let out = goal.clone();

        for aid in release_actors {
            if let Some(actor) = self.actors.get_mut(&aid) {
                actor.active_steps = actor.active_steps.saturating_sub(1);
            }
        }
        // Immediately wipe in-memory description & step payloads.
        self.secrets.remove(goal_id);
        Ok(out)
    }

    /// Returns whether in-memory payloads for `goal_id` are currently held.
    /// Useful for unit tests verifying immediate zeroization on terminal states.
    pub fn has_in_memory_payloads(&self, goal_id: &str) -> bool {
        self.secrets.contains_key(goal_id)
    }

    fn advance_after_step_completed(
        &mut self,
        goal_id: &str,
        channels: &[ChannelStatus],
        collab: &mut CollabEngine,
        now_ms: i64,
        outcome: &mut DispatchOutcome,
    ) {
        let all_completed = self
            .goals
            .get(goal_id)
            .is_some_and(|g| g.steps.iter().all(|s| s.state == StepState::Completed));
        if all_completed {
            if let Some(goal) = self.goals.get_mut(goal_id) {
                goal.state = GoalState::Completed;
                goal.completed_at_ms = Some(now_ms);
                goal.updated_at_ms = now_ms;
            }
            // Immediately zeroize all ephemeral goal/step payloads on completion.
            self.secrets.remove(goal_id);
            return;
        }

        self.dispatch_ready_steps(goal_id, channels, collab, now_ms, outcome);
    }

    fn dispatch_ready_steps(
        &mut self,
        goal_id: &str,
        channels: &[ChannelStatus],
        collab: &mut CollabEngine,
        now_ms: i64,
        outcome: &mut DispatchOutcome,
    ) {
        loop {
            let goal_snap = match self.goals.get(goal_id) {
                Some(g) if !g.state.is_terminal() => g.clone(),
                _ => break,
            };
            let ready = find_ready_step_indices(&goal_snap);
            if ready.is_empty() {
                break;
            }

            let mut progressed = false;
            for step_idx in ready {
                let goal_cur = self.goals.get(goal_id).expect("goal exists").clone();
                if now_ms > goal_cur.deadline_ms {
                    self.trip_circuit_breaker(goal_id, "timeout_exceeded", now_ms);
                    outcome.circuit_broken = true;
                    return;
                }
                if goal_cur.total_dispatches >= goal_cur.budget.max_steps {
                    self.trip_circuit_breaker(goal_id, "max_steps_exceeded", now_ms);
                    outcome.circuit_broken = true;
                    return;
                }

                let step_snap = &goal_cur.steps[step_idx];
                match self.select_route(step_snap, &goal_cur, channels, now_ms) {
                    Ok(route) => {
                        let dispatched =
                            self.apply_dispatch(goal_id, step_idx, route, collab, now_ms, outcome);
                        outcome.dispatched_steps.push(dispatched);
                        progressed = true;
                    }
                    Err(_) => {
                        // Fail closed: leave step Ready/Pending without assigning an ineligible actor.
                        if let Some(goal) = self.goals.get_mut(goal_id) {
                            goal.steps[step_idx].state = StepState::Ready;
                            goal.updated_at_ms = now_ms;
                        }
                        outcome.routing_blocked = true;
                    }
                }
            }
            if !progressed {
                break;
            }
        }
    }

    fn apply_dispatch(
        &mut self,
        goal_id: &str,
        step_idx: usize,
        route: RouteDecision,
        collab: &mut CollabEngine,
        now_ms: i64,
        outcome: &mut DispatchOutcome,
    ) -> GoalStep {
        let (owner_id, existing_goal_session) = {
            let g = self.goals.get(goal_id).expect("goal exists");
            (g.owner_actor_id.clone(), g.session_id.clone())
        };

        let mut linked_session_id = existing_goal_session.clone();
        let mut linked_handoff_id: Option<String> = None;

        if let (Some(ch), Some(tgt)) = (&route.channel, &route.target) {
            let owner = Actor {
                id: owner_id,
                kind: ActorKind::Human,
                display_name: None,
            };
            match existing_goal_session {
                None => {
                    if let Ok(session) = collab.create_session(
                        &owner,
                        ch,
                        tgt,
                        Some(route.actor_id.clone()),
                        Some(Visibility::SourceBody),
                        now_ms,
                    ) {
                        linked_session_id = Some(session.session_id.clone());
                        if let Some(g) = self.goals.get_mut(goal_id) {
                            g.session_id = Some(session.session_id.clone());
                        }
                        outcome.created_or_updated_sessions.push(session);
                    }
                }
                Some(ref sid) => {
                    let reuse = collab.get_session(sid).and_then(|s| {
                        if s.state != SessionState::Resolved
                            && s.channel == *ch
                            && s.conversation_id == *tgt
                        {
                            Some((s.assigned_actor_id.clone(), s.revision))
                        } else {
                            None
                        }
                    });
                    if let Some((current_actor, rev)) = reuse {
                        if current_actor.as_deref() != Some(route.actor_id.as_str())
                            && let Ok((updated_sess, handoff)) = collab.handoff_session(
                                &owner,
                                sid,
                                &route.actor_id,
                                Some(Visibility::SourceBody),
                                Some(rev),
                                None,
                                now_ms,
                            )
                        {
                            linked_handoff_id = Some(handoff.handoff_id.clone());
                            outcome.created_or_updated_sessions.push(updated_sess);
                            outcome.recorded_handoffs.push(handoff);
                        }
                    } else if let Ok(session) = collab.create_session(
                        &owner,
                        ch,
                        tgt,
                        Some(route.actor_id.clone()),
                        Some(Visibility::SourceBody),
                        now_ms,
                    ) {
                        linked_session_id = Some(session.session_id.clone());
                        outcome.created_or_updated_sessions.push(session);
                    }
                }
            }
        }

        if let Some(actor) = self.actors.get_mut(&route.actor_id) {
            actor.active_steps += 1;
        }

        let goal = self.goals.get_mut(goal_id).expect("goal exists");
        goal.state = GoalState::Running;
        goal.total_dispatches += 1;
        goal.updated_at_ms = now_ms;

        let step = &mut goal.steps[step_idx];
        step.state = StepState::Dispatched;
        step.assigned_actor_id = Some(route.actor_id);
        step.selected_channel = route.channel;
        step.selected_target = route.target;
        step.session_id = linked_session_id;
        step.handoff_id = linked_handoff_id;
        step.attempts += 1;
        step.dispatched_at_ms = Some(now_ms);
        step.claimed_at_ms = None;
        step.clone()
    }

    fn trip_circuit_breaker(&mut self, goal_id: &str, reason: &str, now_ms: i64) -> Option<Goal> {
        let mut release_actors = Vec::new();
        let out = {
            let goal = self.goals.get_mut(goal_id)?;
            for step in &mut goal.steps {
                if step.state == StepState::Dispatched
                    && let Some(aid) = &step.assigned_actor_id
                {
                    release_actors.push(aid.clone());
                }
                if matches!(
                    step.state,
                    StepState::Pending
                        | StepState::Ready
                        | StepState::Dispatched
                        | StepState::AwaitingApproval
                ) {
                    step.state = StepState::Canceled;
                }
            }
            goal.state = GoalState::CircuitBroken;
            goal.circuit_breaker_reason = Some(reason.to_string());
            goal.completed_at_ms = Some(now_ms);
            goal.updated_at_ms = now_ms;
            goal.clone()
        };

        for aid in release_actors {
            if let Some(actor) = self.actors.get_mut(&aid) {
                actor.active_steps = actor.active_steps.saturating_sub(1);
            }
        }
        // Immediately wipe in-memory goal & step payloads when circuit breaker trips.
        self.secrets.remove(goal_id);
        Some(out)
    }

    fn evict_old_goals(&mut self) {
        while self.goal_order.len() > MAX_STORED_GOALS {
            let old = self.goal_order.remove(0);
            self.goals.remove(&old);
            self.secrets.remove(&old);
        }
    }
}

fn is_actor_healthy(actor: &RegisteredActor, now_ms: i64) -> bool {
    actor.available && now_ms.saturating_sub(actor.last_heartbeat_ms) <= actor.ttl_ms as i64
}

fn normalize_tags(raw: Vec<String>) -> Result<Vec<String>, CoreError> {
    let mut set = BTreeSet::new();
    for item in raw {
        let trimmed = item.trim();
        if trimmed.is_empty() {
            continue;
        }
        let clean = canonical_target(trimmed)?;
        set.insert(clean);
    }
    Ok(set.into_iter().collect())
}

fn validate_step_dag(steps: &[GoalStep]) -> Result<Vec<String>, CoreError> {
    let id_to_idx: HashMap<&str, usize> = steps
        .iter()
        .enumerate()
        .map(|(i, s)| (s.step_id.as_str(), i))
        .collect();

    let mut indegree = vec![0usize; steps.len()];
    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); steps.len()];

    for (idx, step) in steps.iter().enumerate() {
        for dep in &step.depends_on {
            if dep == &step.step_id {
                return Err(CoreError::CyclicDependencies);
            }
            let Some(&dep_idx) = id_to_idx.get(dep.as_str()) else {
                return Err(CoreError::InvalidInput(format!(
                    "step `{}` depends on unknown step `{dep}`",
                    step.step_id
                )));
            };
            adj[dep_idx].push(idx);
            indegree[idx] += 1;
        }
    }

    let mut queue = VecDeque::new();
    for (idx, &deg) in indegree.iter().enumerate() {
        if deg == 0 {
            queue.push_back(idx);
        }
    }

    let mut order = Vec::with_capacity(steps.len());
    while let Some(u) = queue.pop_front() {
        order.push(steps[u].step_id.clone());
        for &v in &adj[u] {
            indegree[v] -= 1;
            if indegree[v] == 0 {
                queue.push_back(v);
            }
        }
    }

    if order.len() != steps.len() {
        return Err(CoreError::CyclicDependencies);
    }
    Ok(order)
}

fn find_ready_step_indices(goal: &Goal) -> Vec<usize> {
    let completed: BTreeSet<&str> = goal
        .steps
        .iter()
        .filter(|s| s.state == StepState::Completed)
        .map(|s| s.step_id.as_str())
        .collect();

    goal.steps
        .iter()
        .enumerate()
        .filter(|(_, s)| {
            matches!(s.state, StepState::Pending | StepState::Ready)
                && s.depends_on.iter().all(|d| completed.contains(d.as_str()))
        })
        .map(|(idx, _)| idx)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn loopback_channel(connected: bool) -> ChannelStatus {
        ChannelStatus {
            channel_id: "loopback".into(),
            plugin_id: "loopback".into(),
            display_name: "Loopback".into(),
            connected,
            enabled: true,
            capabilities: vec!["receive_text".into(), "send_text".into()],
            last_error: None,
            icon: None,
        }
    }

    #[test]
    fn cyclic_dependencies_are_rejected_fail_closed() {
        let mut engine = DispatchEngine::new();
        let human = Actor::human();
        let err = engine
            .create_goal(
                &human,
                "cyclic goal".into(),
                None,
                None,
                vec![
                    GoalStepSpec {
                        step_id: "a".into(),
                        depends_on: vec!["b".into()],
                        required_capabilities: vec![],
                        channel: None,
                        target: None,
                        outbound_delivery: false,
                        plugin_action: None,
                        action_params: None,
                        max_retries: None,
                        input: String::new(),
                    },
                    GoalStepSpec {
                        step_id: "b".into(),
                        depends_on: vec!["a".into()],
                        required_capabilities: vec![],
                        channel: None,
                        target: None,
                        outbound_delivery: false,
                        plugin_action: None,
                        action_params: None,
                        max_retries: None,
                        input: String::new(),
                    },
                ],
                None,
                1_000,
            )
            .unwrap_err();
        assert_eq!(err, CoreError::CyclicDependencies);
    }

    #[test]
    fn deterministic_router_prefers_healthy_least_loaded_fastest_actor() {
        let mut engine = DispatchEngine::new();
        let human = Actor::human();
        let channels = vec![loopback_channel(true)];

        // Register three actors with `analyze` capability.
        engine
            .register_actor(
                &Actor::agent("ai-slow"),
                None,
                None,
                vec!["analyze".into()],
                vec![],
                Some(200),
                Some(2),
                Some(true),
                Some(30_000),
                1_000,
            )
            .unwrap();
        engine
            .register_actor(
                &Actor::agent("ai-fast"),
                None,
                None,
                vec!["analyze".into()],
                vec![],
                Some(15),
                Some(2),
                Some(true),
                Some(30_000),
                1_000,
            )
            .unwrap();
        engine
            .register_actor(
                &Actor::agent("ai-stale"),
                None,
                None,
                vec!["analyze".into()],
                vec![],
                Some(5),
                Some(2),
                Some(true),
                Some(1_000),
                1_000,
            )
            .unwrap();

        let goal = engine
            .create_goal(
                &human,
                "route test".into(),
                Some("loopback".into()),
                Some("conv_1".into()),
                vec![GoalStepSpec {
                    step_id: "s1".into(),
                    depends_on: vec![],
                    required_capabilities: vec!["analyze".into()],
                    channel: None,
                    target: None,
                    outbound_delivery: false,
                    plugin_action: None,
                    action_params: None,
                    max_retries: None,
                    input: "secret".into(),
                }],
                None,
                5_000,
            )
            .unwrap();

        // At t=5000, ai-stale (ttl 1000 from t=1000) is unhealthy -> picks ai-fast over ai-slow!
        let route = engine
            .select_route(&goal.steps[0], &goal, &channels, 5_000)
            .unwrap();
        assert_eq!(route.actor_id, "ai-fast");
        assert_eq!(route.channel.as_deref(), Some("loopback"));
        assert_eq!(route.target.as_deref(), Some("conv_1"));

        // Fail closed when required capability has no matching actor.
        let mut unmatched_step = goal.steps[0].clone();
        unmatched_step.required_capabilities = vec!["nonexistent".into()];
        assert_eq!(
            engine.select_route(&unmatched_step, &goal, &channels, 5_000),
            Err(CoreError::NoEligibleActor)
        );

        // Fail closed when required channel is offline.
        assert_eq!(
            engine.select_route(&goal.steps[0], &goal, &[loopback_channel(false)], 5_000),
            Err(CoreError::NoEligibleChannel)
        );
    }

    #[test]
    fn autonomous_two_step_handoff_approval_and_zeroization_closure() {
        let mut engine = DispatchEngine::new();
        let mut collab = CollabEngine::new();
        let mut approvals = ApprovalEngine::new();
        let human = Actor::human();
        let ai_a = Actor::agent("ai-a");
        let ai_b = Actor::agent("ai-b");
        let channels = vec![loopback_channel(true)];

        engine
            .register_actor(
                &ai_a,
                None,
                None,
                vec!["research".into()],
                vec![],
                Some(20),
                Some(2),
                Some(true),
                None,
                1_000,
            )
            .unwrap();
        engine
            .register_actor(
                &ai_b,
                None,
                None,
                vec!["deliver".into()],
                vec![],
                Some(25),
                Some(2),
                Some(true),
                None,
                1_000,
            )
            .unwrap();

        let goal = engine
            .create_goal(
                &human,
                "goal secret desc".into(),
                Some("loopback".into()),
                Some("conv_goal".into()),
                vec![
                    GoalStepSpec {
                        step_id: "s1".into(),
                        depends_on: vec![],
                        required_capabilities: vec!["research".into()],
                        channel: None,
                        target: None,
                        outbound_delivery: false,
                        plugin_action: None,
                        action_params: None,
                        max_retries: None,
                        input: "step1 secret".into(),
                    },
                    GoalStepSpec {
                        step_id: "s2".into(),
                        depends_on: vec!["s1".into()],
                        required_capabilities: vec!["deliver".into()],
                        channel: None,
                        target: None,
                        outbound_delivery: true,
                        plugin_action: None,
                        action_params: None,
                        max_retries: None,
                        input: "step2 secret".into(),
                    },
                ],
                None,
                1_000,
            )
            .unwrap();

        assert!(engine.has_in_memory_payloads(&goal.goal_id));

        let disp = engine
            .dispatch_goal(&human, &goal.goal_id, &channels, &mut collab, 1_100)
            .unwrap();
        assert_eq!(disp.dispatched_steps.len(), 1);
        assert_eq!(
            disp.dispatched_steps[0].assigned_actor_id.as_deref(),
            Some("ai-a")
        );
        assert!(disp.goal.session_id.is_some());

        // AI-B cannot claim AI-A's step.
        assert!(
            engine
                .claim_goal_step(&ai_b, None, None, 1_200)
                .unwrap()
                .is_none()
        );
        // AI-A claims s1.
        let claimed1 = engine
            .claim_goal_step(&ai_a, None, None, 1_200)
            .unwrap()
            .unwrap();
        assert_eq!(claimed1.step.step_id, "s1");
        assert_eq!(claimed1.input.as_deref(), Some("step1 secret"));

        // AI-A completes s1 -> router automatically dispatches s2 to AI-B via Stage 2 handoff!
        let rec1 = engine
            .report_step_receipt(
                &ai_a,
                &goal.goal_id,
                "s1",
                ReceiptStatus::Completed,
                Some("analysis brief".into()),
                None,
                None,
                false,
                None,
                None,
                &channels,
                &mut collab,
                &mut approvals,
                1_300,
            )
            .unwrap();
        assert_eq!(rec1.dispatched_steps.len(), 1);
        assert_eq!(rec1.dispatched_steps[0].step_id, "s2");
        assert_eq!(
            rec1.dispatched_steps[0].assigned_actor_id.as_deref(),
            Some("ai-b")
        );
        assert_eq!(rec1.recorded_handoffs.len(), 1);
        assert_eq!(rec1.recorded_handoffs[0].from_actor, "ai-a");
        assert_eq!(rec1.recorded_handoffs[0].to_actor, "ai-b");

        // AI-B claims s2 and sees upstream output from s1.
        let claimed2 = engine
            .claim_goal_step(&ai_b, None, None, 1_400)
            .unwrap()
            .unwrap();
        assert_eq!(claimed2.step.step_id, "s2");
        assert_eq!(
            claimed2.upstream_outputs.get("s1").map(String::as_str),
            Some("analysis brief")
        );

        // AI-B reports completion of outbound step -> stages pending human approval, NEVER auto-sends!
        let rec2 = engine
            .report_step_receipt(
                &ai_b,
                &goal.goal_id,
                "s2",
                ReceiptStatus::Completed,
                Some("final message to user".into()),
                None,
                None,
                false,
                None,
                None,
                &channels,
                &mut collab,
                &mut approvals,
                1_500,
            )
            .unwrap();
        assert_eq!(rec2.goal.state, GoalState::AwaitingApproval);
        let pending = rec2.pending_approval.expect("pending approval staged");
        assert_eq!(pending.state, ApprovalState::Pending);

        // Human approves & sends -> goal completes and immediately zeroizes in-memory payloads!
        let consumed = approvals
            .consume_for_send(&pending.approval_id, "human", None, 1_600)
            .unwrap();
        assert_eq!(consumed.body.as_str(), "final message to user");
        let done = engine
            .on_approval_resolved(&pending.approval_id, true, &channels, &mut collab, 1_650)
            .unwrap();
        assert_eq!(done.goal.state, GoalState::Completed);
        assert!(!engine.has_in_memory_payloads(&goal.goal_id));
    }

    #[test]
    fn repeated_failure_trips_circuit_breaker_without_runaway_retries() {
        let mut engine = DispatchEngine::new();
        let mut collab = CollabEngine::new();
        let mut approvals = ApprovalEngine::new();
        let human = Actor::human();
        let ai_a = Actor::agent("ai-a");
        let channels = vec![loopback_channel(true)];

        engine
            .register_actor(
                &ai_a,
                None,
                None,
                vec!["flaky".into()],
                vec![],
                Some(10),
                Some(2),
                Some(true),
                None,
                1_000,
            )
            .unwrap();

        let goal = engine
            .create_goal(
                &human,
                "flaky goal".into(),
                None,
                None,
                vec![GoalStepSpec {
                    step_id: "s1".into(),
                    depends_on: vec![],
                    required_capabilities: vec!["flaky".into()],
                    channel: None,
                    target: None,
                    outbound_delivery: false,
                    plugin_action: None,
                    action_params: None,
                    max_retries: None,
                    input: "secret".into(),
                }],
                Some(GoalBudget {
                    max_steps: 10,
                    max_retries: 2,
                    timeout_ms: 60_000,
                }),
                1_000,
            )
            .unwrap();

        engine
            .dispatch_goal(&human, &goal.goal_id, &channels, &mut collab, 1_100)
            .unwrap();

        // Attempt 1 fails -> retry 1 (attempt 2)
        let r1 = engine
            .report_step_receipt(
                &ai_a,
                &goal.goal_id,
                "s1",
                ReceiptStatus::Failed,
                None,
                None,
                None,
                false,
                None,
                Some("err_1".into()),
                &channels,
                &mut collab,
                &mut approvals,
                1_200,
            )
            .unwrap();
        assert!(r1.retried);
        assert!(!r1.circuit_broken);
        assert_eq!(r1.goal.steps[0].attempts, 2);

        // Attempt 2 fails -> retry 2 (attempt 3)
        let r2 = engine
            .report_step_receipt(
                &ai_a,
                &goal.goal_id,
                "s1",
                ReceiptStatus::Failed,
                None,
                None,
                None,
                false,
                None,
                Some("err_2".into()),
                &channels,
                &mut collab,
                &mut approvals,
                1_300,
            )
            .unwrap();
        assert!(r2.retried);
        assert!(!r2.circuit_broken);
        assert_eq!(r2.goal.steps[0].attempts, 3);

        // Attempt 3 fails -> circuit breaker trips! Zero runaway retries, payloads zeroized.
        let r3 = engine
            .report_step_receipt(
                &ai_a,
                &goal.goal_id,
                "s1",
                ReceiptStatus::Failed,
                None,
                None,
                None,
                false,
                None,
                Some("err_3".into()),
                &channels,
                &mut collab,
                &mut approvals,
                1_400,
            )
            .unwrap();
        assert!(!r3.retried);
        assert!(r3.circuit_broken);
        assert_eq!(r3.goal.state, GoalState::CircuitBroken);
        assert_eq!(
            r3.goal.circuit_breaker_reason.as_deref(),
            Some("max_retries_exceeded")
        );
        assert_eq!(r3.goal.total_dispatches, 3);
        assert_eq!(r3.goal.total_failures, 3);
        assert!(!engine.has_in_memory_payloads(&goal.goal_id));

        // Further dispatch attempts fail closed with CircuitBroken.
        let again = engine.dispatch_goal(&human, &goal.goal_id, &channels, &mut collab, 1_500);
        assert!(matches!(again, Err(CoreError::CircuitBroken(_))));
    }

    #[test]
    fn privileged_plugin_action_step_routes_through_approval_and_zeroizes() {
        let mut engine = DispatchEngine::new();
        let mut collab = CollabEngine::new();
        let mut approvals = ApprovalEngine::new();
        let human = Actor::human();
        let ai_b = Actor::agent("ai-b");
        let channels = vec![loopback_channel(true)];

        engine
            .register_actor(
                &ai_b,
                None,
                None,
                vec!["publish".into()],
                vec!["loopback".into()],
                Some(10),
                Some(2),
                Some(true),
                None,
                1_000,
            )
            .unwrap();

        let goal = engine
            .create_goal(
                &human,
                "publish release note".into(),
                Some("loopback".into()),
                Some("conv_pub".into()),
                vec![GoalStepSpec {
                    step_id: "s-pub".into(),
                    depends_on: vec![],
                    required_capabilities: vec!["publish".into()],
                    channel: None,
                    target: None,
                    outbound_delivery: false,
                    plugin_action: Some("publish_ext".into()),
                    action_params: Some(serde_json::json!({ "title": "SECRET_RELEASE_TITLE" })),
                    max_retries: None,
                    input: String::new(),
                }],
                None,
                1_000,
            )
            .unwrap();
        assert_eq!(goal.steps[0].plugin_action.as_deref(), Some("publish_ext"));

        engine
            .dispatch_goal(&human, &goal.goal_id, &channels, &mut collab, 1_100)
            .unwrap();

        let claimed = engine
            .claim_goal_step(&ai_b, Some(&goal.goal_id), None, 1_200)
            .unwrap()
            .unwrap();
        assert_eq!(claimed.step.plugin_action.as_deref(), Some("publish_ext"));
        assert_eq!(
            claimed.action_params,
            Some(serde_json::json!({ "title": "SECRET_RELEASE_TITLE" }))
        );

        let rec = engine
            .report_step_receipt(
                &ai_b,
                &goal.goal_id,
                "s-pub",
                ReceiptStatus::Completed,
                None,
                None,
                None,
                true, // requires_approval == true
                None,
                None,
                &channels,
                &mut collab,
                &mut approvals,
                1_300,
            )
            .unwrap();
        assert_eq!(rec.goal.state, GoalState::AwaitingApproval);
        let pending = rec.pending_approval.expect("plugin action approval staged");
        assert_eq!(pending.plugin_action.as_deref(), Some("publish_ext"));
        assert_eq!(pending.state, ApprovalState::Pending);

        let consumed = approvals
            .consume_for_send(&pending.approval_id, "human", None, 1_400)
            .unwrap();
        assert_eq!(consumed.meta.plugin_action.as_deref(), Some("publish_ext"));
        assert!(consumed.body.contains("SECRET_RELEASE_TITLE"));

        let done = engine
            .on_approval_resolved(&pending.approval_id, true, &channels, &mut collab, 1_450)
            .unwrap();
        assert_eq!(done.goal.state, GoalState::Completed);
        assert!(!engine.has_in_memory_payloads(&goal.goal_id));
    }

    #[test]
    fn run_goal_autonomously_advances_dag_across_actors_and_halts_at_outbound_approval() {
        let mut engine = DispatchEngine::new();
        let mut collab = CollabEngine::new();
        let mut approvals = ApprovalEngine::new();
        let human = Actor::human();
        let channels = vec![loopback_channel(true)];

        engine
            .register_actor(
                &Actor::agent("claude-code"),
                None,
                Some("Claude Code".into()),
                vec!["analyze".into()],
                vec!["loopback".into()],
                Some(12),
                Some(2),
                Some(true),
                Some(60_000),
                1_000,
            )
            .unwrap();
        engine
            .register_actor(
                &Actor::agent("codex"),
                None,
                Some("Codex".into()),
                vec!["review".into(), "deliver".into()],
                vec!["loopback".into()],
                Some(18),
                Some(2),
                Some(true),
                Some(60_000),
                1_000,
            )
            .unwrap();

        let goal = engine
            .create_goal(
                &human,
                "Stage 3 multi-step autonomous DAG".into(),
                Some("loopback".into()),
                Some("conv_dag_1".into()),
                vec![
                    GoalStepSpec {
                        step_id: "step-1".into(),
                        depends_on: vec![],
                        required_capabilities: vec!["analyze".into()],
                        channel: None,
                        target: None,
                        outbound_delivery: false,
                        plugin_action: None,
                        action_params: None,
                        max_retries: None,
                        input: "Analyze inbound issue".into(),
                    },
                    GoalStepSpec {
                        step_id: "step-2".into(),
                        depends_on: vec!["step-1".into()],
                        required_capabilities: vec!["review".into()],
                        channel: None,
                        target: None,
                        outbound_delivery: false,
                        plugin_action: None,
                        action_params: None,
                        max_retries: None,
                        input: "Review proposed resolution".into(),
                    },
                    GoalStepSpec {
                        step_id: "step-3".into(),
                        depends_on: vec!["step-2".into()],
                        required_capabilities: vec!["deliver".into()],
                        channel: None,
                        target: None,
                        outbound_delivery: true,
                        plugin_action: None,
                        action_params: None,
                        max_retries: None,
                        input: "Final approved reply to customer".into(),
                    },
                ],
                None,
                1_100,
            )
            .unwrap();

        let run = engine
            .run_goal(
                &human,
                &goal.goal_id,
                &channels,
                &HashMap::new(),
                &mut collab,
                &mut approvals,
                1_200,
            )
            .unwrap();

        assert_eq!(run.topological_order, vec!["step-1", "step-2", "step-3"]);
        assert_eq!(run.goal.state, GoalState::AwaitingApproval);
        assert_eq!(run.receipts.len(), 3);
        assert_eq!(run.pending_approvals.len(), 1);
        assert_eq!(run.goal.steps[0].state, StepState::Completed);
        assert_eq!(
            run.goal.steps[0].assigned_actor_id.as_deref(),
            Some("claude-code")
        );
        assert_eq!(run.goal.steps[1].state, StepState::Completed);
        assert_eq!(
            run.goal.steps[1].assigned_actor_id.as_deref(),
            Some("codex")
        );
        assert_eq!(run.goal.steps[2].state, StepState::AwaitingApproval);
        assert_eq!(
            run.goal.steps[2].assigned_actor_id.as_deref(),
            Some("codex")
        );
        assert!(!run.recorded_handoffs.is_empty());

        let pending = &run.pending_approvals[0];
        let consumed = approvals
            .consume_for_send(&pending.approval_id, "human", None, 1_300)
            .unwrap();
        assert_eq!(&*consumed.body, "Final approved reply to customer");

        let done = engine
            .on_approval_resolved(&pending.approval_id, true, &channels, &mut collab, 1_350)
            .unwrap();
        assert_eq!(done.goal.state, GoalState::Completed);
        assert!(!engine.has_in_memory_payloads(&goal.goal_id));
    }
}
