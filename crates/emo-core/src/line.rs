//! Canonical LINE push-target validation.
//!
//! The daemon must reject an invalid destination before charge or adapter
//! dispatch, but it does not link the LINE adapter crate. These rules live in
//! `emo-core` so the daemon and the adapter share one definition.

use crate::{EmoError, EmoResult};

/// LINE caps a user, group, or room id at 129 bytes including its prefix byte.
const MAX_TARGET_BYTES: usize = 129;

/// Parse an emo destination into the raw LINE API target.
///
/// Accepted forms are `user:U...`, `group:C...`, and `room:R...`. Bare ids and
/// mismatched kind prefixes are rejected so allowlists remain unambiguous.
pub fn parse_target(conversation_id: &str) -> EmoResult<String> {
    let (kind, raw) = conversation_id.split_once(':').ok_or_else(|| {
        EmoError::InvalidInput("LINE target must use user:/group:/room: prefix".into())
    })?;
    let prefix = match kind {
        "user" => b'U',
        "group" => b'C',
        "room" => b'R',
        _ => {
            return Err(EmoError::InvalidInput(
                "LINE target must use user:/group:/room: prefix".into(),
            ));
        }
    };
    if !raw.starts_with(char::from(prefix)) || !valid_raw_target(raw) {
        return Err(EmoError::InvalidInput(
            "LINE target must contain a valid user, group, or room id".into(),
        ));
    }
    Ok(raw.to_owned())
}

/// Return whether `target` is a raw LINE id with a `U`, `C`, or `R` prefix.
pub fn valid_raw_target(target: &str) -> bool {
    let Some((&prefix, id)) = target.as_bytes().split_first() else {
        return false;
    };
    if !matches!(prefix, b'U' | b'C' | b'R') {
        return false;
    }
    target.len() <= MAX_TARGET_BYTES
        && !id.is_empty()
        && id
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(*byte, b'_' | b'-'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_kind_prefixed_ids() {
        assert_eq!(parse_target("user:U123").unwrap(), "U123");
        assert_eq!(parse_target("group:C123").unwrap(), "C123");
        assert_eq!(parse_target("room:R123").unwrap(), "R123");
        assert_eq!(parse_target("user:UU123").unwrap(), "UU123");
    }

    #[test]
    fn rejects_bare_mismatched_and_oversized_targets() {
        for target in [
            "U123",
            "user:C123",
            "group:U123",
            "room:C123",
            "user:",
            "user:U",
            "user:U 123",
            "user:U123:extra",
            "chat:U123",
        ] {
            assert!(parse_target(target).is_err(), "accepted {target}");
        }
        assert!(!valid_raw_target("X123"));
        assert!(!valid_raw_target(&format!(
            "U{}",
            "a".repeat(MAX_TARGET_BYTES)
        )));
        assert!(valid_raw_target(&format!(
            "U{}",
            "a".repeat(MAX_TARGET_BYTES - 1)
        )));
    }
}
