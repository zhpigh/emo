use std::fmt;
use std::time::Duration;

use serde_json::Value;
use url::Url;
use zeroize::Zeroizing;

pub const ENV_APP_TOKEN: &str = "EMO_SLACK_APP_TOKEN";
pub const ENV_BOT_TOKEN: &str = "EMO_SLACK_BOT_TOKEN";
pub const ENV_MAX_RECONNECT_ATTEMPTS: &str = "EMO_SLACK_MAX_RECONNECT_ATTEMPTS";
pub const OFFICIAL_API_BASE: &str = "https://slack.com/api";
pub const DEFAULT_MAX_RECONNECT_ATTEMPTS: u32 = 10;
pub const DEFAULT_INITIAL_BACKOFF_MS: u64 = 1_000;
pub const DEFAULT_MAX_BACKOFF_MS: u64 = 60_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReconnectBudgetConfig {
    pub max_attempts: u32,
    pub initial_backoff: Duration,
    pub max_backoff: Duration,
}

impl Default for ReconnectBudgetConfig {
    fn default() -> Self {
        Self {
            max_attempts: DEFAULT_MAX_RECONNECT_ATTEMPTS,
            initial_backoff: Duration::from_millis(DEFAULT_INITIAL_BACKOFF_MS),
            max_backoff: Duration::from_millis(DEFAULT_MAX_BACKOFF_MS),
        }
    }
}

/// Credentials remain zeroized in memory and redacted in debug output.
#[derive(Clone)]
pub struct SlackConfig {
    app_token: Zeroizing<String>,
    bot_token: Zeroizing<String>,
    api_base: String,
    loopback_mode: bool,
    reconnect: ReconnectBudgetConfig,
}

impl SlackConfig {
    pub fn new(app_token: impl Into<String>, bot_token: impl Into<String>) -> Self {
        Self {
            app_token: Zeroizing::new(app_token.into()),
            bot_token: Zeroizing::new(bot_token.into()),
            api_base: OFFICIAL_API_BASE.to_owned(),
            loopback_mode: false,
            reconnect: ReconnectBudgetConfig::default(),
        }
    }

    pub fn from_env_and_connect_config(connect_config: &Value) -> Result<Self, String> {
        let app_token = read_required_env(ENV_APP_TOKEN)?;
        let bot_token = read_required_env(ENV_BOT_TOKEN)?;
        let mut cfg = Self::new(app_token, bot_token);

        if let Ok(raw) = std::env::var(ENV_MAX_RECONNECT_ATTEMPTS)
            && !raw.trim().is_empty()
        {
            let parsed = raw
                .trim()
                .parse::<u32>()
                .map_err(|_| format!("{ENV_MAX_RECONNECT_ATTEMPTS} must be a positive integer"))?;
            if parsed == 0 {
                return Err(format!("{ENV_MAX_RECONNECT_ATTEMPTS} must be >= 1"));
            }
            cfg.reconnect.max_attempts = parsed;
        }

        if let Some(obj) = connect_config.as_object() {
            if let Some(base) = obj.get("api_base").and_then(Value::as_str) {
                let is_loopback = validate_api_base(base)?;
                cfg.api_base = base.trim_end_matches('/').to_owned();
                cfg.loopback_mode = is_loopback;
            }
            if let Some(max_attempts) = obj.get("max_reconnect_attempts").and_then(Value::as_u64) {
                let bounded = u32::try_from(max_attempts)
                    .ok()
                    .filter(|n| *n >= 1)
                    .ok_or_else(|| "max_reconnect_attempts must be >= 1".to_owned())?;
                cfg.reconnect.max_attempts = bounded;
            }
            if let Some(backoff_ms) = obj.get("initial_backoff_ms").and_then(Value::as_u64) {
                cfg.reconnect.initial_backoff = Duration::from_millis(backoff_ms.max(1));
            }
            if let Some(max_backoff_ms) = obj.get("max_backoff_ms").and_then(Value::as_u64) {
                cfg.reconnect.max_backoff = Duration::from_millis(max_backoff_ms.max(1));
            }
        }

        cfg.validate()?;
        Ok(cfg)
    }

    pub fn app_token(&self) -> &str {
        &self.app_token
    }

    pub fn bot_token(&self) -> &str {
        &self.bot_token
    }

    pub fn api_base(&self) -> &str {
        &self.api_base
    }

    pub fn loopback_mode(&self) -> bool {
        self.loopback_mode
    }

    pub fn reconnect(&self) -> ReconnectBudgetConfig {
        self.reconnect
    }

    pub fn validate(&self) -> Result<(), String> {
        validate_token(self.app_token(), ENV_APP_TOKEN, "xapp-")?;
        validate_token(self.bot_token(), ENV_BOT_TOKEN, "xoxb-")?;
        if self.reconnect.max_attempts == 0 {
            return Err("Slack max_reconnect_attempts must be >= 1".to_owned());
        }
        Ok(())
    }
}

impl fmt::Debug for SlackConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SlackConfig")
            .field("app_token", &"<redacted>")
            .field("bot_token", &"<redacted>")
            .field("api_base", &self.api_base)
            .field("loopback_mode", &self.loopback_mode)
            .field("reconnect", &self.reconnect)
            .finish()
    }
}

fn read_required_env(name: &str) -> Result<String, String> {
    match std::env::var(name) {
        Ok(val) if !val.is_empty() => Ok(val),
        Ok(_) | Err(std::env::VarError::NotPresent) => {
            Err(format!("missing required environment variable {name}"))
        }
        Err(std::env::VarError::NotUnicode(_)) => Err(format!("{name} must contain valid Unicode")),
    }
}

fn validate_token(token: &str, name: &str, prefix: &str) -> Result<(), String> {
    if token.len() < 8 || token.len() > 4096 || !token.starts_with(prefix) {
        return Err(format!(
            "{name} must be an official Slack token with the expected {prefix} prefix"
        ));
    }
    if !token
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~'))
    {
        return Err(format!("{name} contains invalid Slack token characters"));
    }
    Ok(())
}

/// Returns `Ok(true)` if loopback test override, `Ok(false)` if official base.
pub fn validate_api_base(raw: &str) -> Result<bool, String> {
    if raw == OFFICIAL_API_BASE {
        return Ok(false);
    }
    let parsed = Url::parse(raw).map_err(|_| "invalid Slack api_base URL".to_owned())?;
    let host_ok = matches!(parsed.host_str(), Some("127.0.0.1" | "[::1]" | "::1"));
    if parsed.scheme() != "http"
        || !host_ok
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err("custom Slack api_base is restricted to http://127.0.0.1 loopback".to_owned());
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_tokens_and_redacts_debug() {
        let cfg = SlackConfig::new("xapp-1-secret-canary", "xoxb-1-bot-canary");
        cfg.validate().unwrap();
        let rendered = format!("{cfg:?}");
        assert!(rendered.contains("<redacted>"));
        assert!(!rendered.contains("secret-canary"));
        assert!(!rendered.contains("bot-canary"));

        assert!(
            SlackConfig::new("bad-app", "xoxb-123456")
                .validate()
                .is_err()
        );
        assert!(
            SlackConfig::new("xapp-123456", "xapp-123456")
                .validate()
                .is_err()
        );
        assert!(
            SlackConfig::new("xapp-123456", "xoxb-123\n456")
                .validate()
                .is_err()
        );
    }

    #[test]
    fn rejects_non_official_external_api_base() {
        assert!(!validate_api_base(OFFICIAL_API_BASE).unwrap());
        assert!(validate_api_base("http://127.0.0.1:9999/api").unwrap());
        assert!(validate_api_base("https://evil.example/api").is_err());
    }
}
