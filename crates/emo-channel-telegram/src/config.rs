use std::fmt;

use emo_core::EmoError;
use zeroize::Zeroizing;

pub const ENV_BOT_TOKEN: &str = "EMO_TELEGRAM_BOT_TOKEN";
pub const API_BASE: &str = "https://api.telegram.org";

/// Telegram Bot credentials. Construction and validation never perform I/O.
#[derive(Clone)]
pub struct TelegramConfig {
    token: Zeroizing<String>,
}

impl TelegramConfig {
    pub fn new(token: impl Into<String>) -> Self {
        Self {
            token: Zeroizing::new(token.into()),
        }
    }

    pub fn from_env() -> Result<Option<Self>, EmoError> {
        match std::env::var(ENV_BOT_TOKEN) {
            Ok(token) => {
                let config = Self::new(token);
                config.validate()?;
                Ok(Some(config))
            }
            Err(std::env::VarError::NotPresent) => Ok(None),
            Err(std::env::VarError::NotUnicode(_)) => Err(EmoError::Channel(format!(
                "cannot read {ENV_BOT_TOKEN}: value is not Unicode"
            ))),
        }
    }

    pub fn validate(&self) -> Result<(), EmoError> {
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
            return Err(EmoError::InvalidInput(
                "Telegram bot token must have the BotFather numeric-id:secret form".into(),
            ));
        }
        Ok(())
    }

    pub fn token(&self) -> &str {
        &self.token
    }
}

impl fmt::Debug for TelegramConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TelegramConfig")
            .field("token", &"<redacted>")
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_only_locally_and_redacts_debug() {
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
}
