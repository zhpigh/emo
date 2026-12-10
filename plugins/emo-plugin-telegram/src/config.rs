use std::fmt;
use std::time::Duration;

use serde_json::Value;
use url::Url;
use zeroize::Zeroizing;

pub const ENV_BOT_TOKEN: &str = "EMO_TELEGRAM_BOT_TOKEN";
pub const ENV_MAX_RECONNECT_ATTEMPTS: &str = "EMO_TELEGRAM_MAX_RECONNECT_ATTEMPTS";
pub const OFFICIAL_API_BASE: &str = "https://api.telegram.org";
pub const DEFAULT_MAX_RECONNECT_ATTEMPTS: u32 = 10;
pub const DEFAULT_INITIAL_BACKOFF_MS: u64 = 1_000;
pub const DEFAULT_MAX_BACKOFF_MS: u64 = 30_000;
pub const DEFAULT_LONG_POLL_SECONDS: u32 = 30;

/// Telegram Bot credentials. Construction and validation never perform I/O.
#[derive(Clone)]
pub struct TelegramConfig {
    token: Zeroizing<String>,
    api_base: String,
    long_poll_seconds: u32,
    reconnect: ReconnectBudgetConfig,
}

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

impl TelegramConfig {
    pub fn new(token: impl Into<String>) -> Self {
        Self {
            token: Zeroizing::new(token.into()),
            api_base: OFFICIAL_API_BASE.to_owned(),
            long_poll_seconds: DEFAULT_LONG_POLL_SECONDS,
            reconnect: ReconnectBudgetConfig::default(),
        }
    }

    pub fn from_env_and_connect_config(connect_config: &Value) -> Result<Self, String> {
        let token = std::env::var(ENV_BOT_TOKEN).map_err(|err| match err {
            std::env::VarError::NotPresent => {
                format!("missing required environment variable {ENV_BOT_TOKEN}")
            }
            std::env::VarError::NotUnicode(_) => {
                format!("cannot read {ENV_BOT_TOKEN}: value is not Unicode")
            }
        })?;
        let mut cfg = Self::new(token);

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
                validate_loopback_api_base(base)?;
                cfg.api_base = base.trim_end_matches('/').to_owned();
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
            if let Some(poll_secs) = obj.get("long_poll_seconds").and_then(Value::as_u64) {
                cfg.long_poll_seconds = u32::try_from(poll_secs).unwrap_or(1).min(60);
            }
        }

        cfg.validate()?;
        Ok(cfg)
    }

    pub fn with_loopback_base(mut self, base: &str) -> Result<Self, String> {
        validate_loopback_api_base(base)?;
        self.api_base = base.trim_end_matches('/').to_owned();
        Ok(self)
    }

    pub fn with_reconnect_budget(mut self, budget: ReconnectBudgetConfig) -> Self {
        self.reconnect = budget;
        self
    }

    pub fn with_long_poll_seconds(mut self, secs: u32) -> Self {
        self.long_poll_seconds = secs.min(60);
        self
    }

    pub fn validate(&self) -> Result<(), String> {
        let token = self.token.as_str();
        let (id, secret) = token.split_once(':').unwrap_or(("", ""));
        if id.is_empty()
            || secret.is_empty()
            || token.len() > 256
            || !id.bytes().all(|byte| byte.is_ascii_digit())
            || !secret
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        {
            return Err(
                "Telegram bot token must have the BotFather numeric-id:secret form".to_owned(),
            );
        }
        if self.reconnect.max_attempts == 0 {
            return Err("Telegram max_reconnect_attempts must be >= 1".to_owned());
        }
        Ok(())
    }

    pub fn token(&self) -> &str {
        &self.token
    }

    pub fn api_base(&self) -> &str {
        &self.api_base
    }

    pub fn long_poll_seconds(&self) -> u32 {
        self.long_poll_seconds
    }

    pub fn reconnect(&self) -> ReconnectBudgetConfig {
        self.reconnect
    }
}

impl fmt::Debug for TelegramConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TelegramConfig")
            .field("token", &"<redacted>")
            .field("api_base", &self.api_base)
            .field("long_poll_seconds", &self.long_poll_seconds)
            .field("reconnect", &self.reconnect)
            .finish()
    }
}

/// Only the official Bot API host is used in production. Explicit overrides
/// are strictly limited to loopback addresses for local mock-server tests.
pub fn validate_loopback_api_base(raw: &str) -> Result<(), String> {
    if raw == OFFICIAL_API_BASE {
        return Ok(());
    }
    let parsed = Url::parse(raw).map_err(|_| "invalid Telegram api_base URL".to_owned())?;
    let host_ok = matches!(parsed.host_str(), Some("127.0.0.1" | "[::1]" | "::1"));
    if parsed.scheme() != "http"
        || !host_ok
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err(
            "custom Telegram api_base is restricted to http://127.0.0.1 loopback".to_owned(),
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_token_and_redacts_debug() {
        let config = TelegramConfig::new("123456:secret-value_ABC");
        config.validate().unwrap();
        let rendered = format!("{config:?}");
        assert!(rendered.contains("<redacted>"));
        assert!(!rendered.contains("secret-value"));
        for invalid in [
            "",
            "secret",
            ":secret",
            "123:",
            "bot:secret",
            "1:bad/value",
            "1:bad:secret",
        ] {
            assert!(TelegramConfig::new(invalid).validate().is_err());
        }
    }

    #[test]
    fn rejects_non_loopback_custom_api_base() {
        assert!(validate_loopback_api_base("https://api.telegram.org").is_ok());
        assert!(validate_loopback_api_base("http://127.0.0.1:18080").is_ok());
        assert!(validate_loopback_api_base("https://evil.example").is_err());
        assert!(validate_loopback_api_base("http://0.0.0.0:8080").is_err());
    }
}
