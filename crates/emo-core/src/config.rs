//! Shared, side-effect-free configuration parsing and endpoint policy helpers.

use std::collections::BTreeSet;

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

/// Public Teams ACS geographies supported by the Socket Mode protocol.
pub const TEAMS_REGIONS: &[&str] = &["amer", "emea", "apac"];

pub fn is_entra_guid(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
}

pub fn is_teams_tenant(value: &str) -> bool {
    is_entra_guid(value) || value.eq_ignore_ascii_case("botframework.com")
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
pub const WHATSAPP_GRAPH_ENDPOINT: OfficialEndpoint = OfficialEndpoint {
    default: "https://graph.facebook.com",
    scheme: "https",
    hosts: &["graph.facebook.com"],
    path: "/",
};
/// The official WeChat Customer Service API host.
///
/// The host is not overridable. The official contract is the Tencent
/// `qyapi.weixin.qq.com` API, and an operator-selected host would let the
/// CorpSecret be sent to a host the platform does not own.
pub const WECHAT_KF_ENDPOINT: OfficialEndpoint = OfficialEndpoint {
    default: "https://qyapi.weixin.qq.com",
    scheme: "https",
    hosts: &["qyapi.weixin.qq.com"],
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

pub const WHATSAPP_MAX_ALLOWED_RECIPIENTS: usize = 128;
pub const WHATSAPP_MAX_ALLOWED_RECIPIENTS_BYTES: usize = 8_192;

/// Canonical WhatsApp send target. Keeping this validator in `emo-core` makes
/// the adapter, onboarding doctor, and client guards agree on exact semantics.
pub fn valid_whatsapp_destination(value: &str) -> bool {
    let Some(digits) = value.strip_prefix("phone:") else {
        return false;
    };
    (8..=15).contains(&digits.len()) && digits.bytes().all(|byte| byte.is_ascii_digit())
}

/// Validate an already-split recipient allowlist without normalizing or
/// trimming entries. Empty lists, duplicates, wildcards, and malformed targets
/// fail closed.
pub fn valid_whatsapp_recipient_list(recipients: &[String]) -> bool {
    if !(1..=WHATSAPP_MAX_ALLOWED_RECIPIENTS).contains(&recipients.len()) {
        return false;
    }
    let encoded_len =
        recipients.iter().map(String::len).sum::<usize>() + recipients.len().saturating_sub(1);
    if encoded_len > WHATSAPP_MAX_ALLOWED_RECIPIENTS_BYTES {
        return false;
    }
    let mut seen = BTreeSet::new();
    recipients
        .iter()
        .all(|recipient| valid_whatsapp_destination(recipient) && seen.insert(recipient.as_str()))
}

/// Parse the comma-separated environment representation. Entries are not
/// trimmed: whitespace is invalid rather than silently changing a phone target.
pub fn parse_whatsapp_allowed_recipients(value: &str) -> Option<Vec<String>> {
    if value.len() > WHATSAPP_MAX_ALLOWED_RECIPIENTS_BYTES {
        return None;
    }
    let recipients = value.split(',').map(str::to_owned).collect::<Vec<_>>();
    valid_whatsapp_recipient_list(&recipients).then_some(recipients)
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
        for value in [
            "phone:8613812345678",
            "phone:12345678",
            "phone:999999999999999",
        ] {
            assert!(valid_whatsapp_destination(value), "{value:?}");
        }
        for value in [
            "8613812345678",
            "phone:+8613812345678",
            "phone:1234567",
            "phone:1234567890123456",
            "phone:8613 81234567",
            "phone:*",
            " phone:8613812345678",
        ] {
            assert!(!valid_whatsapp_destination(value), "{value:?}");
        }
    }

    #[test]
    fn whatsapp_recipient_allowlist_is_bounded_exact_and_non_empty() {
        assert_eq!(
            parse_whatsapp_allowed_recipients("phone:8613812345678,phone:123456789012345").unwrap(),
            ["phone:8613812345678", "phone:123456789012345"]
        );
        for value in [
            "",
            "8613812345678",
            "phone:+8613812345678",
            "phone:1234567",
            "phone:12345678,",
            "phone:12345678, phone:87654321",
            "phone:12345678,phone:12345678",
            "phone:12345678,*",
        ] {
            assert!(
                parse_whatsapp_allowed_recipients(value).is_none(),
                "{value:?}"
            );
        }
        let too_many = (0..=WHATSAPP_MAX_ALLOWED_RECIPIENTS)
            .map(|index| format!("phone:{:08}", 10_000_000 + index))
            .collect::<Vec<_>>()
            .join(",");
        assert!(parse_whatsapp_allowed_recipients(&too_many).is_none());
        assert!(
            parse_whatsapp_allowed_recipients(
                &"x".repeat(WHATSAPP_MAX_ALLOWED_RECIPIENTS_BYTES + 1)
            )
            .is_none()
        );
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
