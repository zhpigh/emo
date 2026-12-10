use std::collections::{BTreeMap, HashMap, VecDeque};

use emo_proto::{
    DEFAULT_MAX_AUTO_TURNS_PER_MIN, EffectiveResponder, MAX_AUTO_TURNS_PER_MIN, ResponderPolicy,
    ResponderRule, ResponderScope,
};

use crate::CoreError;
use crate::security::{canonical_target, sha256_hex};

/// Sliding window for the anti-AI-loop auto-reply circuit breaker (60 seconds).
pub const AUTO_REPLY_WINDOW_MS: i64 = 60_000;

#[derive(Debug, Clone)]
struct InboundFingerprint {
    sender_hash: String,
    body_sha256: String,
    timestamp_ms: i64,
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
        self.rules.insert((scope, channel, target_id), rule.clone());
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

    /// Anti-AI-loop circuit breaker:
    /// 1. Rejects self-echo loops (when the latest inbound message on `(channel, conversation_id)`
    ///    was authored by this same responder or echoes a message auto-sent within the 60s window).
    /// 2. Enforces the sliding 60-second `max_auto_turns_per_min` turn cap per `(channel, conversation_id)`.
    ///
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

        // Prune expired hashes first.
        let recent_hashes = self.recent_auto_hashes.entry(key.clone()).or_default();
        while recent_hashes.front().is_some_and(|(ts, _)| *ts <= cutoff) {
            recent_hashes.pop_front();
        }

        // Check self-echo loop against latest inbound fingerprint.
        if let Some(last) = self.last_inbound.get(&key)
            && last.timestamp_ms > cutoff
        {
            if sender_matches_self(&last.sender_hash, actor_id, harness, model) {
                return Err(CoreError::CircuitBroken(format!(
                    "auto-reply self-echo loop detected for {channel}/{conversation_id}: inbound sender matches responder `{actor_id}`"
                )));
            }
            if recent_hashes
                .iter()
                .any(|(_, hash)| hash == &last.body_sha256)
            {
                return Err(CoreError::CircuitBroken(format!(
                    "auto-reply self-echo loop detected for {channel}/{conversation_id}: inbound message echoes recent auto-reply"
                )));
            }
        }

        // Check sliding 60-second turn rate cap.
        let turns = self.auto_reply_turns.entry(key).or_default();
        while turns.front().is_some_and(|&ts| ts <= cutoff) {
            turns.pop_front();
        }
        if turns.len() as u32 >= max_auto_turns_per_min {
            return Err(CoreError::CircuitBroken(format!(
                "auto-reply circuit breaker tripped for {channel}/{conversation_id}: reached max_auto_turns_per_min={max_auto_turns_per_min}"
            )));
        }

        turns.push_back(now_ms);
        recent_hashes.push_back((now_ms, sha256_hex(text.as_bytes())));
        Ok(turns.len() as u32)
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
}
