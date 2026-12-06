//! Readiness-only slice for the official Weibo Open Platform.
//!
//! This crate is deliberately not a `Channel` adapter. The legacy public DM
//! send endpoint is documented as stopped, and current official docs do not
//! establish a safe third-party DM receive contract. It performs no network I/O
//! and never reports messaging as available. See
//! `docs/subsystems/emo-channel-weibo.md` for the official evidence and blocker.

use std::fmt;

use emo_core::{EmoError, EmoResult};
use serde::Deserialize;
use zeroize::Zeroizing;

pub const ENV_APP_KEY: &str = "EMO_WEIBO_APP_KEY";
pub const ENV_APP_SECRET: &str = "EMO_WEIBO_APP_SECRET";
pub const ENV_ACCESS_TOKEN: &str = "EMO_WEIBO_ACCESS_TOKEN";
pub const ENV_ACCOUNT_UID: &str = "EMO_WEIBO_ACCOUNT_UID";

const MAX_CREDENTIAL_BYTES: usize = 4096;

/// Locally supplied app credentials and user OAuth authorization.
///
/// App identity/secret and account authorization are separate by design. This
/// type only validates local shape and never claims that the app, account,
/// scopes, service plan, or any API operation are authorized.
#[derive(Clone)]
pub struct WeiboConfig {
    app_key: String,
    app_secret: Zeroizing<String>,
    access_token: Zeroizing<String>,
    account_uid: String,
}

impl WeiboConfig {
    pub fn new(
        app_key: impl Into<String>,
        app_secret: impl Into<String>,
        access_token: impl Into<String>,
        account_uid: impl Into<String>,
    ) -> EmoResult<Self> {
        let config = Self {
            app_key: app_key.into(),
            app_secret: Zeroizing::new(app_secret.into()),
            access_token: Zeroizing::new(access_token.into()),
            account_uid: account_uid.into(),
        };
        config.validate()?;
        Ok(config)
    }

    /// Load the environment by variable name only. No network or filesystem I/O.
    pub fn from_env() -> EmoResult<Option<Self>> {
        let names = [
            ENV_APP_KEY,
            ENV_APP_SECRET,
            ENV_ACCESS_TOKEN,
            ENV_ACCOUNT_UID,
        ];
        let present = names.map(|name| std::env::var_os(name).is_some());
        if !present.into_iter().any(|is_present| is_present) {
            return Ok(None);
        }
        let read = |name: &'static str| -> EmoResult<String> {
            std::env::var(name).map_err(|_| {
                EmoError::InvalidInput(format!(
                    "{name} must be set when any Weibo configuration is supplied"
                ))
            })
        };
        Self::new(
            read(ENV_APP_KEY)?,
            read(ENV_APP_SECRET)?,
            read(ENV_ACCESS_TOKEN)?,
            read(ENV_ACCOUNT_UID)?,
        )
        .map(Some)
    }

    pub fn app_key(&self) -> &str {
        &self.app_key
    }

    pub fn account_uid(&self) -> &str {
        &self.account_uid
    }

    fn validate(&self) -> EmoResult<()> {
        validate_identifier(ENV_APP_KEY, &self.app_key)?;
        validate_secret(ENV_APP_SECRET, &self.app_secret)?;
        validate_secret(ENV_ACCESS_TOKEN, &self.access_token)?;
        validate_identifier(ENV_ACCOUNT_UID, &self.account_uid)?;
        Ok(())
    }

    /// Compare owner-verified token metadata to the configured app and account.
    /// This is a local consistency check, not an API authorization probe.
    pub fn matches_token_info(&self, info: &TokenInfo) -> bool {
        info.app_key == self.app_key && info.uid == self.account_uid
    }
}

impl fmt::Debug for WeiboConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("WeiboConfig")
            .field("app_key", &"<redacted>")
            .field("app_secret", &"<redacted>")
            .field("access_token", &"<redacted>")
            .field("account_uid", &"<redacted>")
            .finish()
    }
}

fn validate_identifier(name: &str, value: &str) -> EmoResult<()> {
    let valid = !value.is_empty()
        && value.len() <= MAX_CREDENTIAL_BYTES
        && value.bytes().all(|byte| byte.is_ascii_digit());
    if !valid {
        return Err(EmoError::InvalidInput(format!(
            "{name} has invalid local format"
        )));
    }
    Ok(())
}

fn validate_secret(name: &str, value: &str) -> EmoResult<()> {
    if value.is_empty()
        || value.len() > MAX_CREDENTIAL_BYTES
        || value
            .bytes()
            .any(|byte| byte.is_ascii_control() || byte.is_ascii_whitespace())
    {
        return Err(EmoError::InvalidInput(format!(
            "{name} has invalid local format"
        )));
    }
    Ok(())
}

/// Static capability state. Credentials never turn blocked operations on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WeiboReadiness {
    pub configuration_present: bool,
    pub app_account_binding_verified: bool,
    pub send_text: bool,
    pub receive: bool,
    pub attachments: bool,
    pub send_reason: ReadinessReason,
    pub receive_reason: ReadinessReason,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadinessReason {
    ConfigurationMissing,
    OfficialSendContractUnavailable,
    InboundPathNotOwnerApproved,
}

/// Report the only honest state supported by the verified official contracts.
pub fn readiness(config: Option<&WeiboConfig>) -> WeiboReadiness {
    WeiboReadiness {
        configuration_present: config.is_some(),
        app_account_binding_verified: false,
        send_text: false,
        receive: false,
        attachments: false,
        send_reason: if config.is_some() {
            ReadinessReason::OfficialSendContractUnavailable
        } else {
            ReadinessReason::ConfigurationMissing
        },
        receive_reason: ReadinessReason::InboundPathNotOwnerApproved,
    }
}

/// Parsed shape of the official `oauth2/get_token_info` response. This is a
/// fixture/parser contract only; the crate does not call that endpoint.
#[derive(Clone, PartialEq, Eq, Deserialize)]
pub struct TokenInfo {
    #[serde(deserialize_with = "deserialize_id")]
    pub uid: String,
    #[serde(rename = "appkey", deserialize_with = "deserialize_id")]
    pub app_key: String,
    pub scope: Option<String>,
    #[serde(deserialize_with = "deserialize_i64")]
    pub create_at: i64,
    #[serde(deserialize_with = "deserialize_i64")]
    pub expire_in: i64,
}

impl fmt::Debug for TokenInfo {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TokenInfo")
            .field("uid", &"<redacted>")
            .field("app_key", &"<redacted>")
            .field("scope", &"<redacted>")
            .field("create_at", &"<redacted>")
            .field("expire_in", &"<redacted>")
            .finish()
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum IdValue {
    String(String),
    Integer(u64),
}

fn deserialize_id<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(match IdValue::deserialize(deserializer)? {
        IdValue::String(value) => value,
        IdValue::Integer(value) => value.to_string(),
    })
}

#[derive(Deserialize)]
#[serde(untagged)]
enum IntegerValue {
    Signed(i64),
    String(String),
}

fn deserialize_i64<'de, D>(deserializer: D) -> Result<i64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    match IntegerValue::deserialize(deserializer)? {
        IntegerValue::Signed(value) => Ok(value),
        IntegerValue::String(value) => value.parse().map_err(serde::de::Error::custom),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN_INFO_FIXTURE: &str = include_str!("../tests/fixtures/token_info.json");

    #[test]
    fn parses_official_token_info_shape_and_checks_app_account_binding() {
        let info: TokenInfo = serde_json::from_str(TOKEN_INFO_FIXTURE).unwrap();
        assert_eq!(info.uid, "910011");
        assert_eq!(info.app_key, "420042");
        assert_eq!(info.scope, None);
        let config = WeiboConfig::new("420042", "secret-value", "oauth-token", "910011").unwrap();
        assert!(config.matches_token_info(&info));
        assert!(
            !WeiboConfig::new("420043", "secret-value", "oauth-token", "910011")
                .unwrap()
                .matches_token_info(&info)
        );
        assert!(
            !WeiboConfig::new("420042", "secret-value", "oauth-token", "910012")
                .unwrap()
                .matches_token_info(&info)
        );
    }

    #[test]
    fn parses_string_ids_and_signed_expiry_without_network_access() {
        let info: TokenInfo = serde_json::from_str(
            r#"{
                "uid": "910011",
                "appkey": "420042",
                "scope": "official-scope-marker",
                "create_at": "1700000000",
                "expire_in": "-1"
            }"#,
        )
        .unwrap();
        assert_eq!(info.uid, "910011");
        assert_eq!(info.app_key, "420042");
        assert_eq!(info.create_at, 1_700_000_000);
        assert_eq!(info.expire_in, -1);
    }

    #[test]
    fn rejects_malformed_fixture_shapes() {
        assert!(serde_json::from_str::<TokenInfo>(r#"{"uid": {},"appkey": 1}"#).is_err());
        assert!(
            serde_json::from_str::<TokenInfo>(
                r#"{"uid": 1,"appkey": 2,"scope": null,"create_at": 3,"expire_in": "later"}"#
            )
            .is_err()
        );
    }

    #[test]
    fn capabilities_remain_fail_closed_even_with_complete_local_configuration() {
        let config = WeiboConfig::new("420042", "secret", "token", "910011").unwrap();
        let ready = readiness(Some(&config));
        assert!(ready.configuration_present);
        assert!(!ready.app_account_binding_verified);
        assert!(!ready.send_text);
        assert!(!ready.receive);
        assert!(!ready.attachments);
        assert_eq!(
            ready.send_reason,
            ReadinessReason::OfficialSendContractUnavailable
        );
        assert_eq!(
            ready.receive_reason,
            ReadinessReason::InboundPathNotOwnerApproved
        );

        let missing = readiness(None);
        assert!(!missing.configuration_present);
        assert_eq!(missing.send_reason, ReadinessReason::ConfigurationMissing);
        assert_eq!(
            missing.receive_reason,
            ReadinessReason::InboundPathNotOwnerApproved
        );
    }

    #[test]
    fn diagnostics_redact_all_identifiers_and_credentials() {
        let config = WeiboConfig::new("420042", "secret-marker", "token-marker", "910011").unwrap();
        let info = TokenInfo {
            uid: "910011".into(),
            app_key: "420042".into(),
            scope: Some("official-scope-marker".into()),
            create_at: 1_700_000_000,
            expire_in: 3600,
        };
        let diagnostics = format!("{config:?} {info:?}");
        for marker in [
            "420042",
            "secret-marker",
            "token-marker",
            "910011",
            "official-scope-marker",
            "1700000000",
            "3600",
        ] {
            assert!(!diagnostics.contains(marker));
        }
        assert!(diagnostics.contains("<redacted>"));
    }

    #[test]
    fn local_validation_never_echoes_credential_values() {
        for result in [
            WeiboConfig::new("", "secret-marker", "token-marker", "910011"),
            WeiboConfig::new("420042", "secret marker", "token-marker", "910011"),
            WeiboConfig::new("420042", "secret-marker", "token-marker", "uid-marker"),
        ] {
            let error = result.unwrap_err().to_string();
            for marker in ["secret-marker", "token-marker", "uid-marker"] {
                assert!(!error.contains(marker));
            }
        }
    }
}
