//! Shared, side-effect-free configuration parsing and endpoint policy helpers.

/// Parse the boolean spellings accepted by connector configuration.
///
/// No whitespace is trimmed: values are matched exactly so diagnostics and
/// connectors cannot silently disagree about malformed environment values.
pub fn parse_config_bool(value: &str) -> Option<bool> {
    if value == "1" || value.eq_ignore_ascii_case("true") {
        Some(true)
    } else if value == "0" || value.eq_ignore_ascii_case("false") {
        Some(false)
    } else {
        None
    }
}

pub const WECHAT_POLL_MIN_MS: u64 = 250;
pub const WECHAT_POLL_MAX_MS: u64 = 60_000;

/// Normalize the WeChat desktop polling interval to the connector's bounds.
pub fn normalize_wechat_poll_ms(millis: u64) -> u64 {
    millis.clamp(WECHAT_POLL_MIN_MS, WECHAT_POLL_MAX_MS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boolean_matrix_is_shared_by_connectors_and_doctor() {
        for (value, expected) in [
            ("1", Some(true)),
            ("true", Some(true)),
            ("TRUE", Some(true)),
            ("True", Some(true)),
            ("0", Some(false)),
            ("false", Some(false)),
            ("FALSE", Some(false)),
            ("False", Some(false)),
            ("", None),
            ("yes", None),
            (" true", None),
        ] {
            assert_eq!(parse_config_bool(value), expected, "{value:?}");
        }
    }

    #[test]
    fn wechat_poll_normalization_matches_documented_bounds() {
        for (value, expected) in [
            (0, WECHAT_POLL_MIN_MS),
            (100, WECHAT_POLL_MIN_MS),
            (249, WECHAT_POLL_MIN_MS),
            (250, 250),
            (60_000, WECHAT_POLL_MAX_MS),
            (60_001, WECHAT_POLL_MAX_MS),
            (u64::MAX, WECHAT_POLL_MAX_MS),
        ] {
            assert_eq!(normalize_wechat_poll_ms(value), expected);
        }
    }
}
