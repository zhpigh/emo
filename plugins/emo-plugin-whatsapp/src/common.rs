use std::collections::{HashSet, VecDeque};
use std::time::{SystemTime, UNIX_EPOCH};

use emo_proto::PluginActionSpec;
use serde_json::json;

pub const PLUGIN_ID: &str = "whatsapp";
pub const CHANNEL_ID: &str = "whatsapp";
pub const DISPLAY_NAME: &str = "WhatsApp";
pub const MAX_DEDUP_ENTRIES: usize = 2048;

pub fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Canonical capability list declared in `plugin.json` and `PluginToHost::Hello`.
pub fn plugin_capabilities() -> Vec<String> {
    vec![
        "receive_text".to_owned(),
        "send_text".to_owned(),
        "auth_qr".to_owned(),
        "list_conversations".to_owned(),
        "list_contacts".to_owned(),
        "fetch_messages".to_owned(),
    ]
}

/// WhatsApp-specific extension actions advertised via `PluginToHost::Hello`.
pub fn whatsapp_action_specs() -> Vec<PluginActionSpec> {
    vec![
        PluginActionSpec {
            name: "chat.mark_read".to_owned(),
            description: "Mark a WhatsApp conversation as read in the active session".to_owned(),
            input_schema: json!({
                "type": "object",
                "required": ["conversation_id"],
                "properties": {
                    "conversation_id": {
                        "type": "string",
                        "description": "Target WhatsApp conversation ID or display title"
                    }
                }
            }),
            requires_approval: false,
        },
        PluginActionSpec {
            name: "message.react".to_owned(),
            description: "React with an emoji to a specific WhatsApp message".to_owned(),
            input_schema: json!({
                "type": "object",
                "required": ["conversation_id", "message_id", "emoji"],
                "properties": {
                    "conversation_id": {
                        "type": "string",
                        "description": "Target WhatsApp conversation ID or display title"
                    },
                    "message_id": {
                        "type": "string",
                        "description": "Target message ID to react to"
                    },
                    "emoji": {
                        "type": "string",
                        "description": "Emoji reaction character(s), e.g. 👍"
                    }
                }
            }),
            requires_approval: true,
        },
        PluginActionSpec {
            name: "status.list".to_owned(),
            description: "List recent WhatsApp Status updates strictly in memory".to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 100,
                        "description": "Maximum number of status updates to return"
                    }
                }
            }),
            requires_approval: false,
        },
    ]
}

/// Normalizes a chat/contact title for fail-closed target verification:
/// strips Unicode bidi/zero-width marks, collapses whitespace, and lowercases.
pub fn normalize_title(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|&c| {
            !matches!(
                c,
                '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{FEFF}'
            )
        })
        .collect();
    cleaned
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// Fail-closed target verification guard: ensures the active open chat header title
/// matches the expected recipient before any message text is typed or submitted.
pub fn verify_target_title(expected_title: &str, actual_header_title: &str) -> Result<(), String> {
    let expected = normalize_title(expected_title);
    let actual = normalize_title(actual_header_title);
    if expected.is_empty() {
        return Err("fail-closed: expected target title is empty".into());
    }
    if actual.is_empty() {
        return Err("fail-closed: active open chat header title is empty".into());
    }
    if actual != expected {
        return Err(
            "fail-closed: open chat header title does not match requested target; aborted without sending"
                .into(),
        );
    }
    Ok(())
}

/// Parses a `conversation_id` into one or more targets:
/// - If `is_known_single` is true, returns `[raw]` verbatim (preserves group names containing commas).
/// - Otherwise, supports `multi:a,b` or comma/semicolon-separated recipient lists.
pub fn split_targets(raw: &str, is_known_single: bool) -> Result<Vec<String>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("conversation_id must not be empty".into());
    }
    if is_known_single {
        return Ok(vec![trimmed.to_owned()]);
    }
    let (explicit_multi, body) = if let Some(rest) = trimmed.strip_prefix("multi:") {
        (true, rest)
    } else {
        (false, trimmed)
    };
    if explicit_multi || body.contains(',') || body.contains(';') {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for part in body.split([',', ';']) {
            let item = part.trim();
            if !item.is_empty() && seen.insert(item.to_owned()) {
                out.push(item.to_owned());
            }
        }
        if out.is_empty() {
            return Err("no valid recipient targets in conversation_id".into());
        }
        return Ok(out);
    }
    Ok(vec![trimmed.to_owned()])
}

/// Validates an emoji reaction string (non-empty, bounded, no control chars).
pub fn validate_emoji(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("emoji must not be empty".into());
    }
    if trimmed.chars().count() > 16 || trimmed.len() > 64 {
        return Err("emoji exceeds maximum length".into());
    }
    if trimmed.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err("emoji contains invalid control characters".into());
    }
    Ok(trimmed.to_owned())
}

/// Bounded in-memory deduplication ring for real-time inbound events.
/// Never persisted to disk.
#[derive(Debug, Default)]
pub struct BoundedDedup {
    seen: HashSet<String>,
    order: VecDeque<String>,
}

impl BoundedDedup {
    pub fn insert(&mut self, key: String) -> bool {
        if self.seen.contains(&key) {
            return false;
        }
        if self.order.len() >= MAX_DEDUP_ENTRIES
            && let Some(oldest) = self.order.pop_front()
        {
            self.seen.remove(&oldest);
        }
        self.order.push_back(key.clone());
        self.seen.insert(key);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_verification_guard_fails_closed_on_mismatch() {
        assert!(verify_target_title("Alice", "Alice").is_ok());
        assert!(verify_target_title("Alice", "\u{200E}  alice  ").is_ok());
        assert!(verify_target_title("Engineering Team", "Engineering Team").is_ok());
        assert!(verify_target_title("Bob", "Mallory").is_err());
        assert!(verify_target_title("Bob", "").is_err());
        assert!(verify_target_title("", "Bob").is_err());
    }

    #[test]
    fn split_targets_handles_single_group_and_multi_recipients() {
        assert_eq!(
            split_targets("alice@c.us", false).unwrap(),
            vec!["alice@c.us"]
        );
        assert_eq!(split_targets("Team, Ops", true).unwrap(), vec!["Team, Ops"]);
        assert_eq!(
            split_targets("multi:alice@c.us, bob@c.us", false).unwrap(),
            vec!["alice@c.us", "bob@c.us"]
        );
        assert_eq!(
            split_targets("alice@c.us,bob@c.us;charlie@c.us", false).unwrap(),
            vec!["alice@c.us", "bob@c.us", "charlie@c.us"]
        );
        assert!(split_targets("   ", false).is_err());
    }

    #[test]
    fn dedup_evicts_oldest_entries_when_full() {
        let mut dedup = BoundedDedup::default();
        assert!(dedup.insert("m1".into()));
        assert!(!dedup.insert("m1".into()));
        for i in 0..MAX_DEDUP_ENTRIES {
            assert!(dedup.insert(format!("k{i}")));
        }
        // "m1" was evicted after MAX_DEDUP_ENTRIES additional insertions.
        assert!(dedup.insert("m1".into()));
    }
}
