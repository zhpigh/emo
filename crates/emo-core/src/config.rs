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
pub const WHATSAPP_GRAPH_ENDPOINT: OfficialEndpoint = OfficialEndpoint {
    default: "https://graph.facebook.com",
    scheme: "https",
    hosts: &["graph.facebook.com"],
    path: "/",
};

/// WhatsApp Cloud API graph versions use the canonical `v{major}.{minor}` form.
/// The host remains pinned separately; accepting a version never permits an
/// arbitrary endpoint override.
pub fn valid_whatsapp_graph_version(value: &str) -> bool {
    let Some(rest) = value.strip_prefix('v') else {
        return false;
    };
    let Some((major, minor)) = rest.split_once('.') else {
        return false;
    };
    if major.is_empty() || minor.is_empty() {
        return false;
    }
    let (Ok(major), Ok(minor)) = (major.parse::<u16>(), minor.parse::<u16>()) else {
        return false;
    };
    major > 0 && value == format!("v{major}.{minor}")
}

/// Phone-number and WhatsApp Business Account ids are opaque decimal metadata.
/// They are not credentials, but bounding them prevents malformed request paths.
pub fn valid_whatsapp_account_id(value: &str) -> bool {
    !value.is_empty() && value.len() <= 64 && value.bytes().all(|byte| byte.is_ascii_digit())
}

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
    fn whatsapp_endpoint_and_metadata_validation_fail_closed() {
        assert!(WHATSAPP_GRAPH_ENDPOINT.accepts(WHATSAPP_GRAPH_ENDPOINT.default));
        assert!(WHATSAPP_GRAPH_ENDPOINT.accepts("https://graph.facebook.com:443/"));
        for value in [
            "https://example.test",
            "https://graph.facebook.com.example.test",
            "https://graph.facebook.com/v27.0",
            "https://graph.facebook.com?access_token=placeholder",
            "http://graph.facebook.com",
        ] {
            assert!(!WHATSAPP_GRAPH_ENDPOINT.accepts(value), "{value:?}");
        }
        for value in ["v27.0", "v1.0", "v123.45"] {
            assert!(valid_whatsapp_graph_version(value), "{value:?}");
        }
        for value in ["27.0", "v0.0", "v01.0", "v27", "v27.0.1", "latest"] {
            assert!(!valid_whatsapp_graph_version(value), "{value:?}");
        }
        for value in ["1", "106540352242922", &"9".repeat(64)] {
            assert!(valid_whatsapp_account_id(value), "{value:?}");
        }
        for value in ["", "+123", "12 3", &"9".repeat(65)] {
            assert!(!valid_whatsapp_account_id(value), "{value:?}");
        }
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
