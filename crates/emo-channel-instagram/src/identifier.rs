//! The identifier grammar shared by configuration and inbound normalization.
//!
//! Meta does not publish a character set for IGSID or IGID values, so emo does
//! not claim one. It uses a conservative internal allowlist instead: ASCII
//! letters, digits, `_`, `-` and `.`, bounded in length.
//!
//! The inbound webhook path and the configured allowlist must accept exactly
//! the same identifiers. An identifier that arrives inbound but cannot be
//! configured - or the other way round - would make a conversation
//! unreachable, so both sides call [`is_valid_identifier`] and nothing else.
//!
//! The allowlist is also a path-safety boundary: a Page id is interpolated
//! into a Graph API URL path, so a value that would normalize away as a path
//! segment is rejected even though it uses allowed characters.

/// The maximum length in bytes of an Instagram identifier.
pub const MAX_IDENTIFIER_BYTES: usize = 128;

/// Whether `value` is a valid Instagram identifier.
///
/// The grammar is intentionally conservative and internal to emo: Meta
/// documents the roles of `sender.id`, `recipient.id` and `entry[].id`, but
/// publishes no character set for them.
///
/// `max_bytes` bounds the identifier length. The exact values `.` and `..`
/// are rejected because they are the only allowed-character values that would
/// change the meaning of a URL path segment.
pub fn is_valid_identifier(value: &str, max_bytes: usize) -> bool {
    if value.is_empty() || value.len() > max_bytes {
        return false;
    }
    if value == "." || value == ".." {
        return false;
    }
    value
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
}

/// The reason an identifier was rejected, for a diagnostic message.
///
/// The reason never contains the identifier value itself.
pub fn identifier_error(label: &str) -> String {
    format!(
        "{label} must be a bounded opaque identifier using ASCII letters, digits, '_', '-' or '.'"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_internal_grammar_accepts_common_shapes_and_rejects_path_aliases() {
        assert!(is_valid_identifier(
            "17841400000000001",
            MAX_IDENTIFIER_BYTES
        ));
        assert!(is_valid_identifier("igsid-abc_1", MAX_IDENTIFIER_BYTES));
        assert!(is_valid_identifier("igsid.with.dots", MAX_IDENTIFIER_BYTES));
        assert!(!is_valid_identifier("", MAX_IDENTIFIER_BYTES));
        assert!(!is_valid_identifier(".", MAX_IDENTIFIER_BYTES));
        assert!(!is_valid_identifier("..", MAX_IDENTIFIER_BYTES));
        assert!(!is_valid_identifier("igsid/../other", MAX_IDENTIFIER_BYTES));
        assert!(!is_valid_identifier(
            "igsid with space",
            MAX_IDENTIFIER_BYTES
        ));
        assert!(!is_valid_identifier("igsid\u{0}", MAX_IDENTIFIER_BYTES));
        assert!(!is_valid_identifier(
            &"a".repeat(MAX_IDENTIFIER_BYTES + 1),
            MAX_IDENTIFIER_BYTES
        ));
    }
}
