//! Shared, side-effect-free configuration parsing and endpoint policy helpers.

/// Parse the boolean spellings accepted by connector configuration.
///
/// No whitespace is trimmed: values are matched exactly so diagnostics and
/// connectors cannot silently disagree about malformed environment values.
pub fn parse_config_bool(value: &str) -> Option<bool> {
    match value {
        "1" | "true" | "TRUE" => Some(true),
        "0" | "false" | "FALSE" => Some(false),
        _ => None,
    }
}

const WECHAT_POLL_MIN_MS: u64 = 250;
const WECHAT_POLL_MAX_MS: u64 = 60_000;

/// Parse and clamp the WeChat desktop polling interval to the supported bounds.
pub fn parse_wechat_poll_ms(value: &str) -> Option<u64> {
    value
        .parse::<u64>()
        .ok()
        .map(|millis| millis.clamp(WECHAT_POLL_MIN_MS, WECHAT_POLL_MAX_MS))
}

/// Validate the literal-only supported-version prefix shared by the WeChat
/// desktop connector and every surface that diagnoses it.
///
/// Surrounding whitespace is ignored; embedded whitespace, control
/// characters, and glob/pattern metacharacters are rejected. The rule lives
/// here so the daemon and the doctor cannot disagree about which values start
/// the daemon.
pub fn valid_supported_version_prefix(prefix: &str) -> bool {
    let normalized = prefix.trim();
    !normalized.is_empty()
        && normalized
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_' | b'+'))
}

/// Shared allowlist for credential-bearing endpoint settings. The environment
/// variable is the operator's explicit selection of an official endpoint, not
/// an opt-in to arbitrary hosts.
#[derive(Debug, Clone, Copy)]
pub struct OfficialEndpoint {
    pub default: &'static str,
    pub scheme: &'static str,
    pub hosts: &'static [&'static str],
    pub path: &'static str,
}

impl OfficialEndpoint {
    pub fn accepts(&self, value: &str) -> bool {
        let value = value.trim_end_matches('/');
        let Some((scheme, rest)) = value.split_once("://") else {
            return false;
        };
        let (authority, path) = rest.split_once('/').map_or((rest, "/"), |(authority, _)| {
            (authority, &rest[authority.len()..])
        });
        let host = authority.strip_suffix(":443").unwrap_or(authority);
        scheme.eq_ignore_ascii_case(self.scheme)
            && self
                .hosts
                .iter()
                .any(|allowed| host.eq_ignore_ascii_case(allowed))
            && path == self.path
    }

    /// Default only when unset; malformed overrides must not silently fall back.
    /// Never include an endpoint value in errors.
    pub fn from_env(&self, name: &str) -> crate::EmoResult<String> {
        match std::env::var(name) {
            Ok(value) if self.accepts(&value) => Ok(value),
            Err(std::env::VarError::NotPresent) => Ok(self.default.to_owned()),
            _ => Err(crate::EmoError::InvalidInput(format!(
                "{name} must select an official endpoint"
            ))),
        }
    }
}

pub const FEISHU_ENDPOINT: OfficialEndpoint = OfficialEndpoint {
    default: "https://open.feishu.cn",
    scheme: "https",
    hosts: &["open.feishu.cn", "open.larksuite.com"],
    path: "/",
};
pub const DINGTALK_ENDPOINT: OfficialEndpoint = OfficialEndpoint {
    default: "https://api.dingtalk.com",
    scheme: "https",
    hosts: &["api.dingtalk.com"],
    path: "/",
};
pub const QQ_API_ENDPOINT: OfficialEndpoint = OfficialEndpoint {
    default: "https://api.sgroup.qq.com",
    scheme: "https",
    hosts: &["api.sgroup.qq.com"],
    path: "/",
};
pub const QQ_TOKEN_ENDPOINT: OfficialEndpoint = OfficialEndpoint {
    default: "https://bots.qq.com/app/getAppAccessToken",
    scheme: "https",
    hosts: &["bots.qq.com"],
    path: "/app/getAppAccessToken",
};
pub const WECOM_ENDPOINT: OfficialEndpoint = OfficialEndpoint {
    default: "wss://openws.work.weixin.qq.com",
    scheme: "wss",
    hosts: &["openws.work.weixin.qq.com"],
    path: "/",
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credential_endpoint_policy_accepts_only_exact_official_authorities_and_paths() {
        assert!(FEISHU_ENDPOINT.accepts("https://open.larksuite.com:443/"));
        assert!(FEISHU_ENDPOINT.accepts("HTTPS://OPEN.FEISHU.CN"));
        assert!(QQ_TOKEN_ENDPOINT.accepts(QQ_TOKEN_ENDPOINT.default));
        for value in [
            "https://example.test",
            "https://open.feishu.cn.example.test",
            "https://example.test@open.feishu.cn",
            "https://open.feishu.cn:8443",
            "https://open.feishu.cn/other",
            "https://open.feishu.cn?key=placeholder",
            "https://open.feishu.cn#fragment",
            "https:///open.feishu.cn",
            "http://open.feishu.cn",
        ] {
            assert!(!FEISHU_ENDPOINT.accepts(value), "{value:?}");
        }
        assert!(!QQ_TOKEN_ENDPOINT.accepts("https://bots.qq.com/wrong"));
    }

    #[test]
    fn boolean_matrix_is_shared_by_connectors_and_doctor() {
        for (value, expected) in [
            ("1", Some(true)),
            ("true", Some(true)),
            ("TRUE", Some(true)),
            ("True", None),
            ("0", Some(false)),
            ("false", Some(false)),
            ("FALSE", Some(false)),
            ("False", None),
            ("", None),
            ("yes", None),
            (" true", None),
        ] {
            assert_eq!(parse_config_bool(value), expected, "{value:?}");
        }
    }

    #[test]
    fn supported_version_prefix_accepts_only_literal_values() {
        for value in [
            "4.2.1",
            "4.2",
            "4",
            "4.2.1-beta",
            "4.2.1_beta",
            "4.2.1+build",
            "  4.2.1  ",
            // Surrounding whitespace is trimmed, including a trailing newline.
            "4.2\n",
        ] {
            assert!(valid_supported_version_prefix(value), "{value:?}");
        }
        for value in [
            "",
            "   ",
            "*",
            "4.*",
            "*4.2",
            "4.?",
            "4.[2]",
            "4.2|3",
            "4.2 beta",
            "4.2\0beta",
            "4.2/1",
            "4.2,1",
            "4.2;1",
            "版本",
        ] {
            assert!(!valid_supported_version_prefix(value), "{value:?}");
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
            assert_eq!(parse_wechat_poll_ms(&value.to_string()), Some(expected));
        }
    }
}
