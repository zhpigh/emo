use std::collections::{BTreeMap, HashMap, VecDeque};

use emo_proto::{
    CircuitBreakerStatus, DEFAULT_MAX_AI_TO_AI_HOPS, DEFAULT_MAX_AUTO_TURNS_PER_MIN,
    EffectiveResponder, MAX_AUTO_TURNS_PER_MIN, ResponderEvent, ResponderEventKind,
    ResponderPolicy, ResponderRule, ResponderScope,
};

use crate::CoreError;
use crate::security::{canonical_target, generate_hex_token, sha256_hex};

/// Sliding window for the anti-AI-loop auto-reply circuit breaker (60 seconds).
pub const AUTO_REPLY_WINDOW_MS: i64 = 60_000;

/// Maximum metadata-only responder routing & circuit-breaker events kept in RAM.
pub const MAX_RESPONDER_EVENTS: usize = 200;

#[derive(Debug, Clone)]
struct InboundFingerprint {
    sender_hash: String,
    body_sha256: String,
    timestamp_ms: i64,
}

/// Pure result of evaluating a live inbound message through the two-level cascading
/// AI responder and anti-loop circuit breaker. Strictly metadata-only (zero message bodies).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InboundRoutingDecision {
    pub effective: EffectiveResponder,
    /// Actual enforced policy (`RequireApproval` when circuit breaker trips under `AutoReply`).
    pub effective_policy: ResponderPolicy,
    pub takeover_identity: Option<String>,
    pub should_auto_surface: bool,
    pub circuit_breaker_tripped: bool,
    pub event: Option<ResponderEvent>,
}

/// Two-level cascading AI Responder engine + in-memory anti-AI-loop circuit breaker.
///
/// Precedence resolution: `Conversation > Group/Contact > Global`.
/// Zero message bodies are stored: self-echo loop detection uses SHA-256 hashes only in RAM.
#[derive(Default)]
pub struct ResponderEngine {
    rules: BTreeMap<(ResponderScope, String, String), ResponderRule>,
    /// In-memory sliding 60s window of auto-reply timestamps per `(channel, conversation_id)`.
    auto_reply_turns: HashMap<(String, String), VecDeque<i64>>,
    /// In-memory sliding 60s window of `(timestamp_ms, body_sha256)` of recent auto-sent messages.
    recent_auto_hashes: HashMap<(String, String), VecDeque<(i64, String)>>,
    /// In-memory sliding 60s window of AI-to-AI / bot inbound hop timestamps per `(channel, conversation_id)`.
    ai_hop_timestamps: HashMap<(String, String), VecDeque<i64>>,
    /// Active tripped anti-loop circuit breakers per `(channel, conversation_id)` (in RAM only).
    circuit_breakers: HashMap<(String, String), CircuitBreakerStatus>,
    /// Bounded metadata-only ring buffer of recent inbound routing & circuit-breaker events (in RAM only).
    events: VecDeque<ResponderEvent>,
    /// In-memory fingerprint of the latest inbound message per `(channel, conversation_id)`.
    last_inbound: HashMap<(String, String), InboundFingerprint>,
}

impl ResponderEngine {
    pub fn new() -> Self {
        Self::default()
    }

    /// Loads persisted metadata-only responder rules from `facts.db` at daemon start.
    pub fn load(&mut self, rules: Vec<ResponderRule>) {
        self.rules.clear();
        for rule in rules {
            let key = rule_key(
                rule.scope,
                rule.channel.as_deref(),
                rule.target_id.as_deref(),
            );
            self.rules.insert(key, rule);
        }
    }

    pub fn set_global(
        &mut self,
        harness: &str,
        model: &str,
        policy: ResponderPolicy,
        max_auto_turns_per_min: Option<u32>,
        now_ms: i64,
    ) -> Result<ResponderRule, CoreError> {
        let harness = sanitize_label("harness", harness)?;
        let model = sanitize_label("model", model)?;
        let max_turns = validate_max_turns(max_auto_turns_per_min)?;
        let rule = ResponderRule {
            scope: ResponderScope::Global,
            channel: None,
            target_id: None,
            harness,
            model,
            policy,
            max_auto_turns_per_min: max_turns,
            updated_at_ms: now_ms,
        };
        self.rules.insert(
            (ResponderScope::Global, String::new(), String::new()),
            rule.clone(),
        );
        Ok(rule)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn set_target(
        &mut self,
        scope: ResponderScope,
        channel: &str,
        target_id: &str,
        harness: &str,
        model: &str,
        policy: ResponderPolicy,
        max_auto_turns_per_min: Option<u32>,
        now_ms: i64,
    ) -> Result<ResponderRule, CoreError> {
        if scope == ResponderScope::Global {
            return Err(CoreError::InvalidInput(
                "set_target requires scope conversation, contact, or group (use set_global for global)".into(),
            ));
        }
        let channel = canonical_target(channel)?;
        let target_id = canonical_target(target_id)?;
        let harness = sanitize_label("harness", harness)?;
        let model = sanitize_label("model", model)?;
        let max_turns = validate_max_turns(max_auto_turns_per_min)?;
        let rule = ResponderRule {
            scope,
            channel: Some(channel.clone()),
            target_id: Some(target_id.clone()),
            harness,
            model,
            policy,
            max_auto_turns_per_min: max_turns,
            updated_at_ms: now_ms,
        };
        self.rules
            .insert((scope, channel.clone(), target_id.clone()), rule.clone());
        // Updating a target rule resets any stale tripped breaker for that conversation.
        self.circuit_breakers.remove(&(channel, target_id));
        Ok(rule)
    }

    pub fn clear_target(
        &mut self,
        scope: ResponderScope,
        channel: &str,
        target_id: &str,
    ) -> Result<bool, CoreError> {
        if scope == ResponderScope::Global {
            return Err(CoreError::InvalidInput(
                "clear_target requires scope conversation, contact, or group".into(),
            ));
        }
        let channel = canonical_target(channel)?;
        let target_id = canonical_target(target_id)?;
        self.circuit_breakers
            .remove(&(channel.clone(), target_id.clone()));
        Ok(self.rules.remove(&(scope, channel, target_id)).is_some())
    }

    pub fn get_rule(
        &self,
        scope: ResponderScope,
        channel: Option<&str>,
        target_id: Option<&str>,
    ) -> Option<&ResponderRule> {
        let key = rule_key(scope, channel, target_id);
        self.rules.get(&key)
    }

    pub fn list(&self, channel: Option<&str>) -> Vec<ResponderRule> {
        self.rules
            .values()
            .filter(|r| match channel {
                Some(ch) if !ch.is_empty() => {
                    r.scope == ResponderScope::Global || r.channel.as_deref() == Some(ch)
                }
                _ => true,
            })
            .cloned()
            .collect()
    }

    /// Resolves the effective responder with strict cascading precedence:
    /// `Conversation > Group / Contact > Global`.
    /// If no rule exists at any level, defaults to `policy = RequireApproval`, empty harness/model.
    pub fn resolve(
        &self,
        channel: Option<&str>,
        conversation_id: Option<&str>,
        contact_id: Option<&str>,
        group_id: Option<&str>,
    ) -> EffectiveResponder {
        let ch = channel.map(str::trim).filter(|s| !s.is_empty());
        let conv = conversation_id.map(str::trim).filter(|s| !s.is_empty());
        let contact = contact_id.map(str::trim).filter(|s| !s.is_empty());
        let group = group_id.map(str::trim).filter(|s| !s.is_empty());

        if let Some(ch) = ch {
            // 1. Conversation scope (highest precedence)
            if let Some(conv_id) = conv
                && let Some(rule) = self.rules.get(&(
                    ResponderScope::Conversation,
                    ch.to_string(),
                    conv_id.to_string(),
                ))
            {
                return to_effective(rule);
            }

            // 2. Explicit Group or Contact scope
            if let Some(gid) = group
                && let Some(rule) =
                    self.rules
                        .get(&(ResponderScope::Group, ch.to_string(), gid.to_string()))
            {
                return to_effective(rule);
            }
            if let Some(cid) = contact
                && let Some(rule) =
                    self.rules
                        .get(&(ResponderScope::Contact, ch.to_string(), cid.to_string()))
            {
                return to_effective(rule);
            }

            // 2b. Fallback Group or Contact rule keyed by conversation_id (e.g., DM conv_id == contact_id or group chat conv_id == group_id)
            if let Some(conv_id) = conv {
                if let Some(rule) =
                    self.rules
                        .get(&(ResponderScope::Group, ch.to_string(), conv_id.to_string()))
                {
                    return to_effective(rule);
                }
                if let Some(rule) =
                    self.rules
                        .get(&(ResponderScope::Contact, ch.to_string(), conv_id.to_string()))
                {
                    return to_effective(rule);
                }
            }
        }

        // 3. Global scope
        if let Some(rule) = self
            .rules
            .get(&(ResponderScope::Global, String::new(), String::new()))
        {
            return to_effective(rule);
        }

        EffectiveResponder::default()
    }

    /// Convenience alias for resolving cascading responder rules on live inbound events:
    /// `Conversation > Group/Contact > Global`.
    pub fn resolve_responder(
        &self,
        channel: &str,
        conversation_id: &str,
        contact_id: Option<&str>,
    ) -> EffectiveResponder {
        self.resolve(Some(channel), Some(conversation_id), contact_id, None)
    }

    /// Records the hash-only fingerprint of an inbound message in RAM for self-echo loop detection.
    pub fn record_inbound_fingerprint(
        &mut self,
        channel: &str,
        conversation_id: &str,
        sender_hash: &str,
        text: &str,
        now_ms: i64,
    ) {
        let key = (channel.to_string(), conversation_id.to_string());
        self.last_inbound.insert(
            key,
            InboundFingerprint {
                sender_hash: sender_hash.to_string(),
                body_sha256: sha256_hex(text.as_bytes()),
                timestamp_ms: now_ms,
            },
        );
    }

    /// Evaluates a live inbound event through the two-level cascading AI responder
    /// (`Conversation > Group/Contact > Global`) and the in-memory Anti-Loop Circuit Breaker.
    ///
    /// - `manual_only`: surfaces normally with zero automated AI takeover.
    /// - `require_approval` (with configured harness): instructs caller to auto-surface
    ///   in Platform Roster (`should_auto_surface = true`) and records a metadata-only
    ///   pending dispatch notification event.
    /// - `auto_reply` (with configured harness): enforces self-echo guard, sliding 60s
    ///   `max_auto_turns_per_min` rate cap, and AI-to-AI hop counter (`DEFAULT_MAX_AI_TO_AI_HOPS`).
    ///   When any guard trips, records `circuit_breaker_tripped` and degrades safely to
    ///   `require_approval` with mandatory Roster auto-surface.
    ///
    /// Strictly zero message bodies are persisted or stored in events.
    #[allow(clippy::too_many_arguments)]
    pub fn evaluate_inbound(
        &mut self,
        channel: &str,
        conversation_id: &str,
        message_id: &str,
        sender_hash: &str,
        text: &str,
        known_ai_actors: &[String],
        now_ms: i64,
    ) -> InboundRoutingDecision {
        let body_sha256 = sha256_hex(text.as_bytes());
        let key = (channel.to_string(), conversation_id.to_string());
        self.last_inbound.insert(
            key.clone(),
            InboundFingerprint {
                sender_hash: sender_hash.to_string(),
                body_sha256: body_sha256.clone(),
                timestamp_ms: now_ms,
            },
        );

        let effective = self.resolve_responder(channel, conversation_id, Some(sender_hash));

        // Explicit `manual_only`: zero automated AI takeover.
        if effective.policy == ResponderPolicy::ManualOnly {
            let ev = self.push_event(ResponderEvent {
                event_id: format!("rev_{}", generate_hex_token(8)),
                kind: ResponderEventKind::ManualOnly,
                channel: channel.to_string(),
                conversation_id: conversation_id.to_string(),
                message_id: Some(message_id.to_string()),
                sender_hash: Some(sender_hash.to_string()),
                matched_scope: effective.matched_scope,
                policy: ResponderPolicy::ManualOnly,
                effective_policy: ResponderPolicy::ManualOnly,
                harness: effective.harness.clone(),
                model: effective.model.clone(),
                takeover_identity: None,
                auto_surfaced: false,
                circuit_breaker_tripped: false,
                turns_in_window: 0,
                max_auto_turns_per_min: effective.max_auto_turns_per_min,
                ai_hop_count: 0,
                reason: Some("manual_only_policy".into()),
                timestamp_ms: now_ms,
            });
            return InboundRoutingDecision {
                effective,
                effective_policy: ResponderPolicy::ManualOnly,
                takeover_identity: None,
                should_auto_surface: false,
                circuit_breaker_tripped: false,
                event: Some(ev),
            };
        }

        // Unconfigured default (no harness configured at any cascading level):
        // surface normally without automated takeover.
        if effective.harness.trim().is_empty() {
            return InboundRoutingDecision {
                effective,
                effective_policy: ResponderPolicy::RequireApproval,
                takeover_identity: None,
                should_auto_surface: false,
                circuit_breaker_tripped: false,
                event: None,
            };
        }

        let identity =
            Self::takeover_identity(&effective.harness, &effective.model, &effective.harness);

        if effective.policy == ResponderPolicy::RequireApproval {
            let ev = self.push_event(ResponderEvent {
                event_id: format!("rev_{}", generate_hex_token(8)),
                kind: ResponderEventKind::RequireApprovalPending,
                channel: channel.to_string(),
                conversation_id: conversation_id.to_string(),
                message_id: Some(message_id.to_string()),
                sender_hash: Some(sender_hash.to_string()),
                matched_scope: effective.matched_scope,
                policy: ResponderPolicy::RequireApproval,
                effective_policy: ResponderPolicy::RequireApproval,
                harness: effective.harness.clone(),
                model: effective.model.clone(),
                takeover_identity: Some(identity.clone()),
                auto_surfaced: true,
                circuit_breaker_tripped: false,
                turns_in_window: 0,
                max_auto_turns_per_min: effective.max_auto_turns_per_min,
                ai_hop_count: 0,
                reason: Some("pending_harness_dispatch_and_human_approval".into()),
                timestamp_ms: now_ms,
            });
            return InboundRoutingDecision {
                effective,
                effective_policy: ResponderPolicy::RequireApproval,
                takeover_identity: Some(identity),
                should_auto_surface: true,
                circuit_breaker_tripped: false,
                event: Some(ev),
            };
        }

        // Policy == AutoReply: enforce Anti-Loop Circuit Breaker!
        self.prune_window(&key, now_ms);

        let is_self_sender = sender_matches_self(
            sender_hash,
            &effective.harness,
            &effective.harness,
            &effective.model,
        );
        let is_echo_body = self
            .recent_auto_hashes
            .get(&key)
            .is_some_and(|q| q.iter().any(|(_, h)| h == &body_sha256));
        let is_ai_peer =
            !is_self_sender && is_known_ai_sender(sender_hash, known_ai_actors, &self.rules);

        let ai_hop_count = if is_ai_peer {
            let hops = self.ai_hop_timestamps.entry(key.clone()).or_default();
            hops.push_back(now_ms);
            hops.len() as u32
        } else {
            self.ai_hop_timestamps
                .get(&key)
                .map(|q| q.len() as u32)
                .unwrap_or(0)
        };

        let turns_in_window = self
            .auto_reply_turns
            .get(&key)
            .map(|q| q.len() as u32)
            .unwrap_or(0);

        let trip_reason: Option<String> = if is_self_sender {
            Some("self_echo_sender".into())
        } else if is_echo_body {
            Some("self_echo_body".into())
        } else if let Some(existing_cb) = self.circuit_breakers.get(&key)
            && existing_cb.expires_at_ms > now_ms
        {
            Some(existing_cb.reason.clone())
        } else if turns_in_window >= effective.max_auto_turns_per_min {
            Some("rate_limit_exceeded".into())
        } else if is_ai_peer && ai_hop_count >= DEFAULT_MAX_AI_TO_AI_HOPS {
            Some("ai_hop_limit_exceeded".into())
        } else {
            None
        };

        if let Some(reason) = trip_reason {
            self.record_tripped_breaker(
                channel,
                conversation_id,
                &effective.harness,
                &effective.model,
                &reason,
                turns_in_window,
                effective.max_auto_turns_per_min,
                ai_hop_count,
                now_ms,
            );
            let ev = self.push_event(ResponderEvent {
                event_id: format!("rev_{}", generate_hex_token(8)),
                kind: ResponderEventKind::CircuitBreakerTripped,
                channel: channel.to_string(),
                conversation_id: conversation_id.to_string(),
                message_id: Some(message_id.to_string()),
                sender_hash: Some(sender_hash.to_string()),
                matched_scope: effective.matched_scope,
                policy: ResponderPolicy::AutoReply,
                effective_policy: ResponderPolicy::RequireApproval,
                harness: effective.harness.clone(),
                model: effective.model.clone(),
                takeover_identity: Some(identity.clone()),
                auto_surfaced: true,
                circuit_breaker_tripped: true,
                turns_in_window,
                max_auto_turns_per_min: effective.max_auto_turns_per_min,
                ai_hop_count,
                reason: Some(reason),
                timestamp_ms: now_ms,
            });
            return InboundRoutingDecision {
                effective,
                effective_policy: ResponderPolicy::RequireApproval,
                takeover_identity: Some(identity),
                should_auto_surface: true,
                circuit_breaker_tripped: true,
                event: Some(ev),
            };
        }

        let ev = self.push_event(ResponderEvent {
            event_id: format!("rev_{}", generate_hex_token(8)),
            kind: ResponderEventKind::AutoReplyRouted,
            channel: channel.to_string(),
            conversation_id: conversation_id.to_string(),
            message_id: Some(message_id.to_string()),
            sender_hash: Some(sender_hash.to_string()),
            matched_scope: effective.matched_scope,
            policy: ResponderPolicy::AutoReply,
            effective_policy: ResponderPolicy::AutoReply,
            harness: effective.harness.clone(),
            model: effective.model.clone(),
            takeover_identity: Some(identity.clone()),
            auto_surfaced: true,
            circuit_breaker_tripped: false,
            turns_in_window,
            max_auto_turns_per_min: effective.max_auto_turns_per_min,
            ai_hop_count,
            reason: None,
            timestamp_ms: now_ms,
        });

        InboundRoutingDecision {
            effective,
            effective_policy: ResponderPolicy::AutoReply,
            takeover_identity: Some(identity),
            should_auto_surface: true,
            circuit_breaker_tripped: false,
            event: Some(ev),
        }
    }

    /// Anti-AI-loop circuit breaker:
    /// 1. Rejects auto-reply if a conversation circuit breaker is already active within the 60s window.
    /// 2. Rejects self-echo loops (when the latest inbound message on `(channel, conversation_id)`
    ///    was authored by this same responder or echoes a message auto-sent within the 60s window).
    /// 3. Enforces the sliding 60-second `max_auto_turns_per_min` turn cap per `(channel, conversation_id)`.
    ///
    /// Records a metadata-only `ResponderEvent` on both allowed turns and breaker trips.
    /// Returns the updated turn count within the active 60s window.
    #[allow(clippy::too_many_arguments)]
    pub fn check_and_record_auto_reply(
        &mut self,
        channel: &str,
        conversation_id: &str,
        actor_id: &str,
        harness: &str,
        model: &str,
        text: &str,
        max_auto_turns_per_min: u32,
        now_ms: i64,
    ) -> Result<u32, CoreError> {
        let key = (channel.to_string(), conversation_id.to_string());
        let cutoff = now_ms.saturating_sub(AUTO_REPLY_WINDOW_MS);
        self.prune_window(&key, now_ms);

        let turns_in_window = self
            .auto_reply_turns
            .get(&key)
            .map(|q| q.len() as u32)
            .unwrap_or(0);
        let ai_hop_count = self
            .ai_hop_timestamps
            .get(&key)
            .map(|q| q.len() as u32)
            .unwrap_or(0);
        let identity = Self::takeover_identity(harness, model, actor_id);
        let matched_scope = self
            .resolve(Some(channel), Some(conversation_id), None, None)
            .matched_scope;

        // If breaker was already tripped on this conversation inside the active 60s window, fail closed.
        if let Some(active_cb) = self.circuit_breakers.get(&key).cloned()
            && active_cb.expires_at_ms > now_ms
        {
            self.push_event(ResponderEvent {
                event_id: format!("rev_{}", generate_hex_token(8)),
                kind: ResponderEventKind::CircuitBreakerTripped,
                channel: channel.to_string(),
                conversation_id: conversation_id.to_string(),
                message_id: None,
                sender_hash: Some(actor_id.to_string()),
                matched_scope,
                policy: ResponderPolicy::AutoReply,
                effective_policy: ResponderPolicy::RequireApproval,
                harness: harness.to_string(),
                model: model.to_string(),
                takeover_identity: Some(identity),
                auto_surfaced: true,
                circuit_breaker_tripped: true,
                turns_in_window,
                max_auto_turns_per_min,
                ai_hop_count,
                reason: Some(active_cb.reason.clone()),
                timestamp_ms: now_ms,
            });
            return Err(CoreError::CircuitBroken(format!(
                "auto-reply circuit breaker active for {channel}/{conversation_id} ({}); degraded to require_approval",
                active_cb.reason
            )));
        }

        // Check self-echo loop against latest inbound fingerprint.
        if let Some(last) = self.last_inbound.get(&key).cloned()
            && last.timestamp_ms > cutoff
        {
            if sender_matches_self(&last.sender_hash, actor_id, harness, model) {
                let reason = "self_echo_sender";
                self.record_tripped_breaker(
                    channel,
                    conversation_id,
                    harness,
                    model,
                    reason,
                    turns_in_window,
                    max_auto_turns_per_min,
                    ai_hop_count,
                    now_ms,
                );
                self.push_event(ResponderEvent {
                    event_id: format!("rev_{}", generate_hex_token(8)),
                    kind: ResponderEventKind::CircuitBreakerTripped,
                    channel: channel.to_string(),
                    conversation_id: conversation_id.to_string(),
                    message_id: None,
                    sender_hash: Some(last.sender_hash.clone()),
                    matched_scope,
                    policy: ResponderPolicy::AutoReply,
                    effective_policy: ResponderPolicy::RequireApproval,
                    harness: harness.to_string(),
                    model: model.to_string(),
                    takeover_identity: Some(identity),
                    auto_surfaced: true,
                    circuit_breaker_tripped: true,
                    turns_in_window,
                    max_auto_turns_per_min,
                    ai_hop_count,
                    reason: Some(reason.into()),
                    timestamp_ms: now_ms,
                });
                return Err(CoreError::CircuitBroken(format!(
                    "auto-reply self-echo loop detected for {channel}/{conversation_id}: inbound sender matches responder `{actor_id}`"
                )));
            }
            if self
                .recent_auto_hashes
                .get(&key)
                .is_some_and(|q| q.iter().any(|(_, hash)| hash == &last.body_sha256))
            {
                let reason = "self_echo_body";
                self.record_tripped_breaker(
                    channel,
                    conversation_id,
                    harness,
                    model,
                    reason,
                    turns_in_window,
                    max_auto_turns_per_min,
                    ai_hop_count,
                    now_ms,
                );
                self.push_event(ResponderEvent {
                    event_id: format!("rev_{}", generate_hex_token(8)),
                    kind: ResponderEventKind::CircuitBreakerTripped,
                    channel: channel.to_string(),
                    conversation_id: conversation_id.to_string(),
                    message_id: None,
                    sender_hash: Some(last.sender_hash.clone()),
                    matched_scope,
                    policy: ResponderPolicy::AutoReply,
                    effective_policy: ResponderPolicy::RequireApproval,
                    harness: harness.to_string(),
                    model: model.to_string(),
                    takeover_identity: Some(identity),
                    auto_surfaced: true,
                    circuit_breaker_tripped: true,
                    turns_in_window,
                    max_auto_turns_per_min,
                    ai_hop_count,
                    reason: Some(reason.into()),
                    timestamp_ms: now_ms,
                });
                return Err(CoreError::CircuitBroken(format!(
                    "auto-reply self-echo loop detected for {channel}/{conversation_id}: inbound message echoes recent auto-reply"
                )));
            }
        }

        // Check sliding 60-second turn rate cap.
        if turns_in_window >= max_auto_turns_per_min {
            let reason = "rate_limit_exceeded";
            self.record_tripped_breaker(
                channel,
                conversation_id,
                harness,
                model,
                reason,
                turns_in_window,
                max_auto_turns_per_min,
                ai_hop_count,
                now_ms,
            );
            self.push_event(ResponderEvent {
                event_id: format!("rev_{}", generate_hex_token(8)),
                kind: ResponderEventKind::CircuitBreakerTripped,
                channel: channel.to_string(),
                conversation_id: conversation_id.to_string(),
                message_id: None,
                sender_hash: Some(actor_id.to_string()),
                matched_scope,
                policy: ResponderPolicy::AutoReply,
                effective_policy: ResponderPolicy::RequireApproval,
                harness: harness.to_string(),
                model: model.to_string(),
                takeover_identity: Some(identity),
                auto_surfaced: true,
                circuit_breaker_tripped: true,
                turns_in_window,
                max_auto_turns_per_min,
                ai_hop_count,
                reason: Some(reason.into()),
                timestamp_ms: now_ms,
            });
            return Err(CoreError::CircuitBroken(format!(
                "auto-reply circuit breaker tripped for {channel}/{conversation_id}: reached max_auto_turns_per_min={max_auto_turns_per_min}"
            )));
        }

        let turns = self.auto_reply_turns.entry(key.clone()).or_default();
        turns.push_back(now_ms);
        let updated_turns = turns.len() as u32;
        self.recent_auto_hashes
            .entry(key)
            .or_default()
            .push_back((now_ms, sha256_hex(text.as_bytes())));

        self.push_event(ResponderEvent {
            event_id: format!("rev_{}", generate_hex_token(8)),
            kind: ResponderEventKind::AutoReplySent,
            channel: channel.to_string(),
            conversation_id: conversation_id.to_string(),
            message_id: None,
            sender_hash: Some(actor_id.to_string()),
            matched_scope,
            policy: ResponderPolicy::AutoReply,
            effective_policy: ResponderPolicy::AutoReply,
            harness: harness.to_string(),
            model: model.to_string(),
            takeover_identity: Some(identity),
            auto_surfaced: true,
            circuit_breaker_tripped: false,
            turns_in_window: updated_turns,
            max_auto_turns_per_min,
            ai_hop_count,
            reason: None,
            timestamp_ms: now_ms,
        });

        Ok(updated_turns)
    }

    /// Lists recent metadata-only inbound routing & circuit-breaker events (newest first).
    pub fn list_events(
        &self,
        channel: Option<&str>,
        conversation_id: Option<&str>,
        limit: Option<usize>,
    ) -> Vec<ResponderEvent> {
        let cap = limit.unwrap_or(50).min(MAX_RESPONDER_EVENTS);
        self.events
            .iter()
            .rev()
            .filter(|ev| {
                if let Some(ch) = channel
                    && !ch.is_empty()
                    && ev.channel != ch
                {
                    return false;
                }
                if let Some(conv) = conversation_id
                    && !conv.is_empty()
                    && ev.conversation_id != conv
                {
                    return false;
                }
                true
            })
            .take(cap)
            .cloned()
            .collect()
    }

    /// Lists currently active (unexpired) anti-loop circuit breakers (metadata only).
    pub fn active_circuit_breakers(
        &mut self,
        channel: Option<&str>,
        conversation_id: Option<&str>,
        now_ms: i64,
    ) -> Vec<CircuitBreakerStatus> {
        self.circuit_breakers
            .retain(|_, cb| cb.expires_at_ms > now_ms);
        let mut out: Vec<CircuitBreakerStatus> = self
            .circuit_breakers
            .values()
            .filter(|cb| {
                if let Some(ch) = channel
                    && !ch.is_empty()
                    && cb.channel != ch
                {
                    return false;
                }
                if let Some(conv) = conversation_id
                    && !conv.is_empty()
                    && cb.conversation_id != conv
                {
                    return false;
                }
                true
            })
            .cloned()
            .collect();
        out.sort_by(|a, b| {
            b.tripped_at_ms
                .cmp(&a.tripped_at_ms)
                .then_with(|| a.channel.cmp(&b.channel))
                .then_with(|| a.conversation_id.cmp(&b.conversation_id))
        });
        out
    }

    /// Returns active circuit breaker status for `(channel, conversation_id)` if currently tripped.
    pub fn active_breaker_for(
        &self,
        channel: &str,
        conversation_id: &str,
        now_ms: i64,
    ) -> Option<CircuitBreakerStatus> {
        self.circuit_breakers
            .get(&(channel.to_string(), conversation_id.to_string()))
            .filter(|cb| cb.expires_at_ms > now_ms)
            .cloned()
    }

    /// Clears any active circuit breaker on `(channel, conversation_id)` (e.g., on human intervention).
    pub fn clear_circuit_breaker(&mut self, channel: &str, conversation_id: &str) -> bool {
        let key = (channel.to_string(), conversation_id.to_string());
        self.ai_hop_timestamps.remove(&key);
        self.circuit_breakers.remove(&key).is_some()
    }

    fn prune_window(&mut self, key: &(String, String), now_ms: i64) {
        let cutoff = now_ms.saturating_sub(AUTO_REPLY_WINDOW_MS);
        if let Some(hashes) = self.recent_auto_hashes.get_mut(key) {
            while hashes.front().is_some_and(|(ts, _)| *ts <= cutoff) {
                hashes.pop_front();
            }
        }
        if let Some(turns) = self.auto_reply_turns.get_mut(key) {
            while turns.front().is_some_and(|&ts| ts <= cutoff) {
                turns.pop_front();
            }
        }
        if let Some(hops) = self.ai_hop_timestamps.get_mut(key) {
            while hops.front().is_some_and(|&ts| ts <= cutoff) {
                hops.pop_front();
            }
        }
        if self
            .circuit_breakers
            .get(key)
            .is_some_and(|cb| cb.expires_at_ms <= now_ms)
        {
            self.circuit_breakers.remove(key);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn record_tripped_breaker(
        &mut self,
        channel: &str,
        conversation_id: &str,
        harness: &str,
        model: &str,
        reason: &str,
        turns_in_window: u32,
        max_auto_turns_per_min: u32,
        ai_hop_count: u32,
        now_ms: i64,
    ) {
        self.circuit_breakers.insert(
            (channel.to_string(), conversation_id.to_string()),
            CircuitBreakerStatus {
                channel: channel.to_string(),
                conversation_id: conversation_id.to_string(),
                harness: harness.to_string(),
                model: model.to_string(),
                reason: reason.to_string(),
                fallback_policy: ResponderPolicy::RequireApproval,
                turns_in_window,
                max_auto_turns_per_min,
                ai_hop_count,
                tripped_at_ms: now_ms,
                expires_at_ms: now_ms.saturating_add(AUTO_REPLY_WINDOW_MS),
            },
        );
    }

    fn push_event(&mut self, ev: ResponderEvent) -> ResponderEvent {
        self.events.push_back(ev.clone());
        while self.events.len() > MAX_RESPONDER_EVENTS {
            self.events.pop_front();
        }
        ev
    }

    /// Returns true if `actor_id` matches the configured `harness` identity
    /// (exact case-insensitive match or `<harness>/<model>` / `<harness>:<instance>` prefix).
    pub fn actor_matches_harness(actor_id: &str, harness: &str) -> bool {
        let a = actor_id.trim().to_ascii_lowercase();
        let h = harness.trim().to_ascii_lowercase();
        if a.is_empty() || h.is_empty() {
            return false;
        }
        a == h || a.starts_with(&format!("{h}/")) || a.starts_with(&format!("{h}:"))
    }

    /// Formats the Stage 2 Managed Platform Roster active takeover identity badge
    /// (e.g. `gemini/gemini-2.5-pro`).
    pub fn takeover_identity(harness: &str, model: &str, fallback_actor: &str) -> String {
        let h = harness.trim();
        let m = model.trim();
        let a = fallback_actor.trim();
        match (!h.is_empty(), !m.is_empty()) {
            (true, true) => format!("{h}/{m}"),
            (true, false) => h.to_string(),
            (false, true) if !a.is_empty() => format!("{a}/{m}"),
            _ => a.to_string(),
        }
    }
}

fn rule_key(
    scope: ResponderScope,
    channel: Option<&str>,
    target_id: Option<&str>,
) -> (ResponderScope, String, String) {
    if scope == ResponderScope::Global {
        (ResponderScope::Global, String::new(), String::new())
    } else {
        (
            scope,
            channel.unwrap_or("").trim().to_string(),
            target_id.unwrap_or("").trim().to_string(),
        )
    }
}

fn to_effective(rule: &ResponderRule) -> EffectiveResponder {
    EffectiveResponder {
        harness: rule.harness.clone(),
        model: rule.model.clone(),
        policy: rule.policy,
        matched_scope: rule.scope,
        max_auto_turns_per_min: rule.max_auto_turns_per_min,
    }
}

fn sanitize_label(field: &str, raw: &str) -> Result<String, CoreError> {
    let trimmed = raw.trim();
    if trimmed.len() > 128 || trimmed.chars().any(char::is_control) {
        return Err(CoreError::InvalidInput(format!(
            "{field} must be <= 128 bytes without control characters"
        )));
    }
    Ok(trimmed.to_string())
}

fn validate_max_turns(max_auto_turns_per_min: Option<u32>) -> Result<u32, CoreError> {
    let val = max_auto_turns_per_min.unwrap_or(DEFAULT_MAX_AUTO_TURNS_PER_MIN);
    if val > MAX_AUTO_TURNS_PER_MIN {
        return Err(CoreError::InvalidInput(format!(
            "max_auto_turns_per_min must be <= {MAX_AUTO_TURNS_PER_MIN}"
        )));
    }
    Ok(val)
}

fn is_known_ai_sender(
    sender_hash: &str,
    known_ai_actors: &[String],
    rules: &BTreeMap<(ResponderScope, String, String), ResponderRule>,
) -> bool {
    let s = sender_hash.trim().to_ascii_lowercase();
    if s.is_empty() || s == "human" {
        return false;
    }
    if s.starts_with("ai-")
        || s.starts_with("bot-")
        || s.starts_with("bot:")
        || s.starts_with("harness:")
    {
        return true;
    }
    for actor in known_ai_actors {
        let a = actor.trim().to_ascii_lowercase();
        if !a.is_empty()
            && (s == a || s.starts_with(&format!("{a}/")) || s.starts_with(&format!("{a}:")))
        {
            return true;
        }
    }
    for rule in rules.values() {
        let h = rule.harness.trim().to_ascii_lowercase();
        if !h.is_empty()
            && (s == h || s.starts_with(&format!("{h}/")) || s.starts_with(&format!("{h}:")))
        {
            return true;
        }
    }
    false
}

fn sender_matches_self(sender_hash: &str, actor_id: &str, harness: &str, model: &str) -> bool {
    let s = sender_hash.trim().to_ascii_lowercase();
    if s.is_empty() {
        return false;
    }
    let a = actor_id.trim().to_ascii_lowercase();
    if !a.is_empty() && s == a {
        return true;
    }
    let h = harness.trim().to_ascii_lowercase();
    if !h.is_empty() {
        if s == h {
            return true;
        }
        let m = model.trim().to_ascii_lowercase();
        if !m.is_empty() && s == format!("{h}/{m}") {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_to_require_approval_when_unconfigured() {
        let engine = ResponderEngine::new();
        let eff = engine.resolve(Some("codex"), Some("conv_1"), None, None);
        assert_eq!(eff.policy, ResponderPolicy::RequireApproval);
        assert_eq!(eff.matched_scope, ResponderScope::Global);
        assert_eq!(eff.harness, "");
        assert_eq!(eff.model, "");
        assert_eq!(eff.max_auto_turns_per_min, DEFAULT_MAX_AUTO_TURNS_PER_MIN);
    }

    #[test]
    fn cascading_precedence_conversation_over_group_contact_over_global() {
        let mut engine = ResponderEngine::new();
        engine
            .set_global(
                "claude-code",
                "claude-sonnet-4-6",
                ResponderPolicy::RequireApproval,
                Some(6),
                1000,
            )
            .unwrap();

        // Only Global set -> matches Global.
        let eff_global = engine.resolve(Some("codex"), Some("conv_1"), Some("user_a"), None);
        assert_eq!(eff_global.matched_scope, ResponderScope::Global);
        assert_eq!(eff_global.harness, "claude-code");
        assert_eq!(eff_global.policy, ResponderPolicy::RequireApproval);

        // Add Contact rule -> beats Global.
        engine
            .set_target(
                ResponderScope::Contact,
                "codex",
                "user_a",
                "codex",
                "gpt-5.3-codex",
                ResponderPolicy::ManualOnly,
                Some(4),
                2000,
            )
            .unwrap();
        let eff_contact = engine.resolve(Some("codex"), Some("conv_1"), Some("user_a"), None);
        assert_eq!(eff_contact.matched_scope, ResponderScope::Contact);
        assert_eq!(eff_contact.harness, "codex");
        assert_eq!(eff_contact.policy, ResponderPolicy::ManualOnly);

        // Add Group rule -> beats Global for group target.
        engine
            .set_target(
                ResponderScope::Group,
                "codex",
                "grp_eng",
                "antigravity",
                "gemini-2.5-pro",
                ResponderPolicy::RequireApproval,
                Some(5),
                2500,
            )
            .unwrap();
        let eff_group = engine.resolve(Some("codex"), Some("conv_2"), None, Some("grp_eng"));
        assert_eq!(eff_group.matched_scope, ResponderScope::Group);
        assert_eq!(eff_group.harness, "antigravity");

        // Add Conversation override -> beats Contact, Group, and Global.
        engine
            .set_target(
                ResponderScope::Conversation,
                "codex",
                "conv_1",
                "gemini",
                "gemini-2.5-pro",
                ResponderPolicy::AutoReply,
                Some(3),
                3000,
            )
            .unwrap();
        let eff_conv = engine.resolve(
            Some("codex"),
            Some("conv_1"),
            Some("user_a"),
            Some("grp_eng"),
        );
        assert_eq!(eff_conv.matched_scope, ResponderScope::Conversation);
        assert_eq!(eff_conv.harness, "gemini");
        assert_eq!(eff_conv.model, "gemini-2.5-pro");
        assert_eq!(eff_conv.policy, ResponderPolicy::AutoReply);
        assert_eq!(eff_conv.max_auto_turns_per_min, 3);

        // Clearing Conversation override falls back to Contact.
        assert!(
            engine
                .clear_target(ResponderScope::Conversation, "codex", "conv_1")
                .unwrap()
        );
        let eff_after_clear = engine.resolve(Some("codex"), Some("conv_1"), Some("user_a"), None);
        assert_eq!(eff_after_clear.matched_scope, ResponderScope::Contact);
        assert_eq!(eff_after_clear.policy, ResponderPolicy::ManualOnly);
    }

    #[test]
    fn anti_loop_circuit_breaker_enforces_sliding_window_and_self_echo() {
        let mut engine = ResponderEngine::new();
        engine.record_inbound_fingerprint("codex", "sess_1", "codex-peer", "Question?", 10_000);

        for turn in 1..=3 {
            let count = engine
                .check_and_record_auto_reply(
                    "codex",
                    "sess_1",
                    "gemini",
                    "gemini",
                    "gemini-2.5-pro",
                    &format!("Reply #{turn}"),
                    3,
                    10_000 + i64::from(turn) * 100,
                )
                .unwrap();
            assert_eq!(count, turn);
        }

        // 4th turn inside the same 60s window trips the circuit breaker.
        let err = engine
            .check_and_record_auto_reply(
                "codex",
                "sess_1",
                "gemini",
                "gemini",
                "gemini-2.5-pro",
                "Reply #4",
                3,
                11_000,
            )
            .unwrap_err();
        assert_eq!(err.code(), "circuit_broken");

        // After 60 seconds elapse, window slides open again.
        let count_after_window = engine
            .check_and_record_auto_reply(
                "codex",
                "sess_1",
                "gemini",
                "gemini",
                "gemini-2.5-pro",
                "Fresh reply after window",
                3,
                72_000,
            )
            .unwrap();
        assert_eq!(count_after_window, 1);

        // Self-echo by body hash is rejected immediately.
        engine.record_inbound_fingerprint(
            "codex",
            "sess_1",
            "bridge-relay",
            "Fresh reply after window",
            72_500,
        );
        let echo_err = engine
            .check_and_record_auto_reply(
                "codex",
                "sess_1",
                "gemini",
                "gemini",
                "gemini-2.5-pro",
                "Another reply",
                3,
                73_000,
            )
            .unwrap_err();
        assert_eq!(echo_err.code(), "circuit_broken");

        // Self-echo by sender identity is rejected immediately.
        engine.record_inbound_fingerprint(
            "codex",
            "sess_2",
            "gemini/gemini-2.5-pro",
            "Self authored message",
            80_000,
        );
        let sender_echo_err = engine
            .check_and_record_auto_reply(
                "codex",
                "sess_2",
                "gemini",
                "gemini",
                "gemini-2.5-pro",
                "Responding to self",
                6,
                80_500,
            )
            .unwrap_err();
        assert_eq!(sender_echo_err.code(), "circuit_broken");
    }

    #[test]
    fn actor_matching_and_takeover_identity() {
        assert!(ResponderEngine::actor_matches_harness("gemini", "gemini"));
        assert!(ResponderEngine::actor_matches_harness(
            "gemini/gemini-2.5-pro",
            "gemini"
        ));
        assert!(ResponderEngine::actor_matches_harness(
            "claude-code:main",
            "claude-code"
        ));
        assert!(!ResponderEngine::actor_matches_harness(
            "claude-code",
            "gemini"
        ));
        assert!(!ResponderEngine::actor_matches_harness("gemini", ""));

        assert_eq!(
            ResponderEngine::takeover_identity("gemini", "gemini-2.5-pro", "gemini"),
            "gemini/gemini-2.5-pro"
        );
        assert_eq!(
            ResponderEngine::takeover_identity("gemini", "", "gemini"),
            "gemini"
        );
        assert_eq!(
            ResponderEngine::takeover_identity("", "", "custom-bot"),
            "custom-bot"
        );
    }

    #[test]
    fn evaluate_inbound_enforces_cascading_policies_and_anti_loop_breakers() {
        let mut engine = ResponderEngine::new();
        engine
            .set_global(
                "claude-code",
                "claude-sonnet-4-6",
                ResponderPolicy::RequireApproval,
                Some(3),
                1_000,
            )
            .unwrap();
        engine
            .set_target(
                ResponderScope::Contact,
                "loopback",
                "vip_manual",
                "claude-code",
                "claude-sonnet-4-6",
                ResponderPolicy::ManualOnly,
                Some(3),
                1_100,
            )
            .unwrap();
        engine
            .set_target(
                ResponderScope::Conversation,
                "loopback",
                "conv_auto",
                "gemini",
                "gemini-2.5-pro",
                ResponderPolicy::AutoReply,
                Some(2),
                1_200,
            )
            .unwrap();

        // 1. ManualOnly: zero automated AI takeover.
        let manual = engine.evaluate_inbound(
            "loopback",
            "conv_vip",
            "m1",
            "vip_manual",
            "Hello manual",
            &[],
            2_000,
        );
        assert!(!manual.should_auto_surface);
        assert_eq!(manual.effective_policy, ResponderPolicy::ManualOnly);
        assert_eq!(
            manual.event.as_ref().unwrap().kind,
            ResponderEventKind::ManualOnly
        );

        // 2. RequireApproval (Global): auto-surfaces + records RequireApprovalPending.
        let req = engine.evaluate_inbound(
            "loopback",
            "conv_unpinned",
            "m2",
            "alice",
            "Need help",
            &[],
            2_100,
        );
        assert!(req.should_auto_surface);
        assert!(!req.circuit_breaker_tripped);
        assert_eq!(req.effective_policy, ResponderPolicy::RequireApproval);
        assert_eq!(
            req.takeover_identity.as_deref(),
            Some("claude-code/claude-sonnet-4-6")
        );
        assert_eq!(
            req.event.as_ref().unwrap().kind,
            ResponderEventKind::RequireApprovalPending
        );

        // 3. AutoReply: allows normal inbound, trips on self-echo sender.
        let ok_auto = engine.evaluate_inbound(
            "loopback",
            "conv_auto",
            "m3",
            "user_bob",
            "Ping",
            &[],
            3_000,
        );
        assert!(ok_auto.should_auto_surface);
        assert!(!ok_auto.circuit_breaker_tripped);
        assert_eq!(ok_auto.effective_policy, ResponderPolicy::AutoReply);

        let echo_sender = engine.evaluate_inbound(
            "loopback",
            "conv_auto",
            "m4",
            "gemini/gemini-2.5-pro",
            "Self message",
            &[],
            3_100,
        );
        assert!(echo_sender.circuit_breaker_tripped);
        assert_eq!(
            echo_sender.effective_policy,
            ResponderPolicy::RequireApproval
        );
        assert_eq!(
            echo_sender.event.as_ref().unwrap().kind,
            ResponderEventKind::CircuitBreakerTripped
        );
        assert_eq!(
            echo_sender.event.as_ref().unwrap().reason.as_deref(),
            Some("self_echo_sender")
        );
        assert_eq!(
            engine
                .active_circuit_breakers(Some("loopback"), Some("conv_auto"), 3_200)
                .len(),
            1
        );

        // 4. AI-to-AI hop counter trips deterministically at DEFAULT_MAX_AI_TO_AI_HOPS.
        engine
            .set_target(
                ResponderScope::Conversation,
                "loopback",
                "conv_pingpong",
                "gemini",
                "gemini-2.5-pro",
                ResponderPolicy::AutoReply,
                Some(10),
                4_000,
            )
            .unwrap();
        let known_ai = vec!["codex".to_string()];
        for hop in 1..DEFAULT_MAX_AI_TO_AI_HOPS {
            let dec = engine.evaluate_inbound(
                "loopback",
                "conv_pingpong",
                &format!("hop_{hop}"),
                "codex",
                &format!("AI peer turn {hop}"),
                &known_ai,
                5_000 + i64::from(hop) * 100,
            );
            assert!(
                !dec.circuit_breaker_tripped,
                "hop {hop} should not trip yet"
            );
        }
        let tripped = engine.evaluate_inbound(
            "loopback",
            "conv_pingpong",
            "hop_limit",
            "codex",
            "AI peer ping-pong overflow",
            &known_ai,
            5_900,
        );
        assert!(tripped.circuit_breaker_tripped);
        assert_eq!(tripped.effective_policy, ResponderPolicy::RequireApproval);
        assert_eq!(
            tripped.event.as_ref().unwrap().reason.as_deref(),
            Some("ai_hop_limit_exceeded")
        );
    }
}
