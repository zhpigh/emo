use std::fmt;

use serde_json::Value;
use url::Url;
use zeroize::Zeroizing;

use crate::reconnect::{
    DEFAULT_MAX_RECONNECT_ATTEMPTS, DEFAULT_RECONNECT_BASE_MS, DEFAULT_RECONNECT_MAX_MS,
    ReconnectPolicy,
};

pub const PLUGIN_ID: &str = "dingtalk";
pub const CHANNEL_ID: &str = "dingtalk";
pub const DISPLAY_NAME: &str = "钉钉";

pub const ENV_MODE: &str = "EMO_DINGTALK_MODE";
pub const ENV_USER_ACCESS_TOKEN: &str = "EMO_DINGTALK_USER_ACCESS_TOKEN";
pub const ENV_UNION_ID: &str = "EMO_DINGTALK_UNION_ID";
pub const ENV_CLIENT_ID: &str = "EMO_DINGTALK_CLIENT_ID";
pub const ENV_CLIENT_SECRET: &str = "EMO_DINGTALK_CLIENT_SECRET";
pub const ENV_ROBOT_CODE: &str = "EMO_DINGTALK_ROBOT_CODE";
pub const ENV_API_BASE: &str = "EMO_DINGTALK_API_BASE";
pub const ENV_MAX_RECONNECT_ATTEMPTS: &str = "EMO_DINGTALK_MAX_RECONNECT_ATTEMPTS";
pub const ENV_RECONNECT_BASE_MS: &str = "EMO_DINGTALK_RECONNECT_BASE_MS";
pub const ENV_RECONNECT_MAX_MS: &str = "EMO_DINGTALK_RECONNECT_MAX_MS";

pub const DEFAULT_API_BASE: &str = "https://api.dingtalk.com";
pub const MAX_CREDENTIAL_BYTES: usize = 4_096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DingTalkMode {
    Auto,
    Desktop,
    OauthApi,
}

impl DingTalkMode {
    pub fn parse(raw: &str) -> Result<Self, ConfigError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "auto" => Ok(Self::Auto),
            "desktop" | "local" | "local_desktop" => Ok(Self::Desktop),
            "oauth_api" | "oauth" | "stream" | "native" => Ok(Self::OauthApi),
            other => Err(ConfigError::Invalid(format!(
                "invalid DingTalk mode `{other}` (expected auto, desktop, or oauth_api)"
            ))),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("dingtalk configuration error: {0}")]
    Invalid(String),
}

#[derive(Clone)]
pub struct DingTalkConfig {
    pub mode: DingTalkMode,
    pub client_id: String,
    pub client_secret: Zeroizing<String>,
    pub user_access_token: Option<Zeroizing<String>>,
    pub union_id: Option<String>,
    pub robot_code: String,
    pub api_base: Url,
    pub reconnect: ReconnectPolicy,
}

impl fmt::Debug for DingTalkConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DingTalkConfig")
            .field("mode", &self.mode)
            .field("client_id_len", &self.client_id.len())
            .field("client_secret", &"<redacted>")
            .field(
                "user_access_token",
                &self.user_access_token.as_ref().map(|_| "<redacted>"),
            )
            .field("has_union_id", &self.union_id.is_some())
            .field("robot_code_len", &self.robot_code.len())
            .field("api_base_host", &self.api_base.host_str())
            .field("reconnect", &self.reconnect)
            .finish()
    }
}

impl DingTalkConfig {
    pub fn from_env_and_json(config_json: &Value) -> Result<Self, ConfigError> {
        let mode_raw = read_opt_str(config_json, "mode", &[ENV_MODE]).unwrap_or_default();
        let mode = DingTalkMode::parse(&mode_raw)?;

        let client_id =
            read_opt_str(config_json, "client_id", &[ENV_CLIENT_ID]).unwrap_or_default();
        let client_secret =
            read_opt_str(config_json, "client_secret", &[ENV_CLIENT_SECRET]).unwrap_or_default();
        let user_access_token =
            read_opt_str(config_json, "user_access_token", &[ENV_USER_ACCESS_TOKEN])
                .map(Zeroizing::new);
        let union_id = read_opt_str(config_json, "union_id", &[ENV_UNION_ID]);

        if user_access_token.is_none() && (client_id.is_empty() || client_secret.is_empty()) {
            return Err(ConfigError::Invalid(format!(
                "missing {ENV_USER_ACCESS_TOKEN} or {ENV_CLIENT_ID}/{ENV_CLIENT_SECRET}"
            )));
        }
        if client_id.len() > MAX_CREDENTIAL_BYTES {
            return Err(ConfigError::Invalid("invalid client_id".into()));
        }
        if client_secret.len() > MAX_CREDENTIAL_BYTES {
            return Err(ConfigError::Invalid("invalid client_secret".into()));
        }
        if let Some(ref uat) = user_access_token
            && (uat.is_empty() || uat.len() > MAX_CREDENTIAL_BYTES)
        {
            return Err(ConfigError::Invalid("invalid user_access_token".into()));
        }

        let robot_code = read_opt_str(config_json, "robot_code", &[ENV_ROBOT_CODE])
            .unwrap_or_else(|| client_id.clone());

        let api_base_raw = read_opt_str(config_json, "api_base", &[ENV_API_BASE])
            .unwrap_or_else(|| DEFAULT_API_BASE.to_string());
        let api_base = validate_api_base_url(&api_base_raw)?;

        let max_attempts = read_opt_u64(
            config_json,
            "max_reconnect_attempts",
            &[ENV_MAX_RECONNECT_ATTEMPTS],
        )
        .map(|v| u32::try_from(v).unwrap_or(u32::MAX))
        .unwrap_or(DEFAULT_MAX_RECONNECT_ATTEMPTS);
        let base_ms = read_opt_u64(config_json, "reconnect_base_ms", &[ENV_RECONNECT_BASE_MS])
            .unwrap_or(DEFAULT_RECONNECT_BASE_MS);
        let max_ms = read_opt_u64(config_json, "reconnect_max_ms", &[ENV_RECONNECT_MAX_MS])
            .unwrap_or(DEFAULT_RECONNECT_MAX_MS);
        let reconnect = ReconnectPolicy::validated(max_attempts, base_ms, max_ms);

        Ok(Self {
            mode,
            client_id,
            client_secret: Zeroizing::new(client_secret),
            user_access_token,
            union_id,
            robot_code,
            api_base,
            reconnect,
        })
    }

    pub fn has_stream_credentials(&self) -> bool {
        !self.client_id.is_empty() && !self.client_secret.is_empty()
    }

    pub fn is_loopback_api(&self) -> bool {
        self.api_base.host_str().is_some_and(is_loopback_host)
    }

    pub fn api_base_str(&self) -> String {
        self.api_base.as_str().trim_end_matches('/').to_string()
    }
}

pub fn is_loopback_host(host: &str) -> bool {
    matches!(host, "127.0.0.1" | "localhost" | "[::1]" | "::1")
}

pub fn validate_api_base_url(raw: &str) -> Result<Url, ConfigError> {
    let url = Url::parse(raw.trim())
        .map_err(|_| ConfigError::Invalid("invalid DingTalk API base".into()))?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err(ConfigError::Invalid(
            "DingTalk API base must not embed credentials".into(),
        ));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(ConfigError::Invalid(
            "DingTalk API base must not include query or fragment".into(),
        ));
    }
    let host = url
        .host_str()
        .ok_or_else(|| ConfigError::Invalid("DingTalk API base must include a host".into()))?;
    match url.scheme() {
        "https" => Ok(url),
        "http" if is_loopback_host(host) => Ok(url),
        _ => Err(ConfigError::Invalid(
            "DingTalk API base must use https:// (http:// is allowed only for loopback)".into(),
        )),
    }
}

fn read_opt_str(config_json: &Value, key: &str, env_keys: &[&str]) -> Option<String> {
    if let Some(val) = config_json
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(val.to_string());
    }
    for env_key in env_keys {
        if let Ok(val) = std::env::var(env_key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn read_opt_u64(config_json: &Value, key: &str, env_keys: &[&str]) -> Option<u64> {
    if let Some(val) = config_json.get(key).and_then(Value::as_u64) {
        return Some(val);
    }
    for env_key in env_keys {
        if let Ok(val) = std::env::var(env_key)
            && let Ok(parsed) = val.trim().parse::<u64>()
        {
            return Some(parsed);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn validates_api_base_and_redacts_secret_in_debug() {
        assert!(validate_api_base_url("https://api.dingtalk.com").is_ok());
        assert!(validate_api_base_url("http://127.0.0.1:8080").is_ok());
        assert!(validate_api_base_url("http://api.dingtalk.com").is_err());

        let cfg = DingTalkConfig::from_env_and_json(&json!({
            "client_id": "ding_id",
            "client_secret": "DING_SECRET_999",
            "api_base": "http://127.0.0.1:9001"
        }))
        .unwrap();
        assert_eq!(cfg.robot_code, "ding_id");
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains("DING_SECRET_999"));
        assert!(dbg.contains("<redacted>"));
    }
}
