use std::fmt;

use serde_json::Value;
use url::Url;
use zeroize::Zeroizing;

use crate::reconnect::{
    DEFAULT_MAX_RECONNECT_ATTEMPTS, DEFAULT_RECONNECT_BASE_MS, DEFAULT_RECONNECT_MAX_MS,
    ReconnectPolicy,
};

pub const PLUGIN_ID: &str = "feishu";
pub const CHANNEL_ID: &str = "feishu";
pub const DISPLAY_NAME: &str = "飞书";

pub const ENV_MODE: &str = "EMO_FEISHU_MODE";
pub const ENV_USER_ACCESS_TOKEN: &str = "EMO_FEISHU_USER_ACCESS_TOKEN";
pub const ENV_APP_ID: &str = "EMO_FEISHU_APP_ID";
pub const ENV_APP_SECRET: &str = "EMO_FEISHU_APP_SECRET";
pub const ENV_DOMAIN: &str = "EMO_FEISHU_DOMAIN";
pub const ENV_BOT_OPEN_ID: &str = "EMO_FEISHU_BOT_OPEN_ID";
pub const ENV_MAX_RECONNECT_ATTEMPTS: &str = "EMO_FEISHU_MAX_RECONNECT_ATTEMPTS";
pub const ENV_RECONNECT_BASE_MS: &str = "EMO_FEISHU_RECONNECT_BASE_MS";
pub const ENV_RECONNECT_MAX_MS: &str = "EMO_FEISHU_RECONNECT_MAX_MS";

pub const DEFAULT_DOMAIN: &str = "https://open.feishu.cn";
pub const MAX_CREDENTIAL_BYTES: usize = 4_096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeishuMode {
    Auto,
    LocalCli,
    Desktop,
    OauthApi,
}

impl FeishuMode {
    pub fn parse(raw: &str) -> Result<Self, ConfigError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "auto" => Ok(Self::Auto),
            "local_cli" | "lark_cli" | "cli" => Ok(Self::LocalCli),
            "desktop" | "local_desktop" => Ok(Self::Desktop),
            "oauth_api" | "oauth" | "api" | "native" => Ok(Self::OauthApi),
            other => Err(ConfigError::Invalid(format!(
                "invalid Feishu mode `{other}` (expected auto, local_cli, desktop, or oauth_api)"
            ))),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("feishu configuration error: {0}")]
    Invalid(String),
}

#[derive(Clone)]
pub struct FeishuConfig {
    pub mode: FeishuMode,
    pub app_id: String,
    pub app_secret: Zeroizing<String>,
    pub user_access_token: Option<Zeroizing<String>>,
    pub domain: Url,
    pub bot_open_id: Option<String>,
    pub reconnect: ReconnectPolicy,
}

impl fmt::Debug for FeishuConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FeishuConfig")
            .field("mode", &self.mode)
            .field("app_id_len", &self.app_id.len())
            .field("app_secret", &"<redacted>")
            .field(
                "user_access_token",
                &self.user_access_token.as_ref().map(|_| "<redacted>"),
            )
            .field("domain_host", &self.domain.host_str())
            .field("has_bot_open_id", &self.bot_open_id.is_some())
            .field("reconnect", &self.reconnect)
            .finish()
    }
}

impl FeishuConfig {
    pub fn from_env_and_json(config_json: &Value) -> Result<Self, ConfigError> {
        let mode_raw = read_opt_str(config_json, "mode", &[ENV_MODE]).unwrap_or_default();
        let mode = FeishuMode::parse(&mode_raw)?;

        let app_id = read_opt_str(config_json, "app_id", &[ENV_APP_ID]).unwrap_or_default();
        let app_secret =
            read_opt_str(config_json, "app_secret", &[ENV_APP_SECRET]).unwrap_or_default();
        let user_access_token =
            read_opt_str(config_json, "user_access_token", &[ENV_USER_ACCESS_TOKEN])
                .map(Zeroizing::new);

        if user_access_token.is_none() && (app_id.is_empty() || app_secret.is_empty()) {
            return Err(ConfigError::Invalid(format!(
                "missing {ENV_USER_ACCESS_TOKEN} or {ENV_APP_ID}/{ENV_APP_SECRET}"
            )));
        }
        if app_id.len() > MAX_CREDENTIAL_BYTES {
            return Err(ConfigError::Invalid("invalid app_id".into()));
        }
        if app_secret.len() > MAX_CREDENTIAL_BYTES {
            return Err(ConfigError::Invalid("invalid app_secret".into()));
        }
        if let Some(ref uat) = user_access_token
            && (uat.is_empty() || uat.len() > MAX_CREDENTIAL_BYTES)
        {
            return Err(ConfigError::Invalid("invalid user_access_token".into()));
        }

        let domain_raw = read_opt_str(config_json, "domain", &[ENV_DOMAIN])
            .unwrap_or_else(|| DEFAULT_DOMAIN.to_string());
        let domain = validate_domain_url(&domain_raw)?;

        let bot_open_id = read_opt_str(config_json, "bot_open_id", &[ENV_BOT_OPEN_ID]);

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
            app_id,
            app_secret: Zeroizing::new(app_secret),
            user_access_token,
            domain,
            bot_open_id,
            reconnect,
        })
    }

    pub fn has_app_credentials(&self) -> bool {
        !self.app_id.is_empty() && !self.app_secret.is_empty()
    }

    pub fn is_loopback_domain(&self) -> bool {
        self.domain.host_str().is_some_and(is_loopback_host)
    }

    pub fn domain_str(&self) -> String {
        self.domain.as_str().trim_end_matches('/').to_string()
    }
}

pub fn is_loopback_host(host: &str) -> bool {
    matches!(host, "127.0.0.1" | "localhost" | "[::1]" | "::1")
}

pub fn validate_domain_url(raw: &str) -> Result<Url, ConfigError> {
    let url =
        Url::parse(raw.trim()).map_err(|_| ConfigError::Invalid("invalid Feishu domain".into()))?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err(ConfigError::Invalid(
            "Feishu domain must not embed credentials".into(),
        ));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(ConfigError::Invalid(
            "Feishu domain must not include query or fragment".into(),
        ));
    }
    let host = url
        .host_str()
        .ok_or_else(|| ConfigError::Invalid("Feishu domain must include a host".into()))?;
    match url.scheme() {
        "https" => Ok(url),
        "http" if is_loopback_host(host) => Ok(url),
        _ => Err(ConfigError::Invalid(
            "Feishu domain must use https:// (http:// is allowed only for loopback)".into(),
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
    fn validates_domain_and_redacts_secret_in_debug() {
        assert!(validate_domain_url("https://open.feishu.cn").is_ok());
        assert!(validate_domain_url("https://open.larksuite.com").is_ok());
        assert!(validate_domain_url("http://127.0.0.1:8080").is_ok());
        assert!(validate_domain_url("http://open.feishu.cn").is_err());

        let cfg = FeishuConfig::from_env_and_json(&json!({
            "app_id": "cli_test",
            "app_secret": "FEISHU_SECRET_ABC",
            "domain": "http://127.0.0.1:9000"
        }))
        .unwrap();
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains("FEISHU_SECRET_ABC"));
        assert!(dbg.contains("<redacted>"));
    }
}
