use std::fmt;

use emo_core::{EmoError, EmoResult};
use zeroize::Zeroizing;

pub const ENV_APP_TOKEN: &str = "EMO_SLACK_APP_TOKEN";
pub const ENV_BOT_TOKEN: &str = "EMO_SLACK_BOT_TOKEN";

/// Credentials remain zeroized in memory and redacted in debug output.
#[derive(Clone)]
pub struct SlackConfig {
    app_token: Zeroizing<String>,
    bot_token: Zeroizing<String>,
}

impl SlackConfig {
    pub fn new(app_token: impl Into<String>, bot_token: impl Into<String>) -> Self {
        Self {
            app_token: Zeroizing::new(app_token.into()),
            bot_token: Zeroizing::new(bot_token.into()),
        }
    }

    pub fn app_token(&self) -> &str {
        &self.app_token
    }

    pub fn bot_token(&self) -> &str {
        &self.bot_token
    }

    pub fn validate(&self) -> EmoResult<()> {
        validate_token(self.app_token(), ENV_APP_TOKEN, "xapp-")?;
        validate_token(self.bot_token(), ENV_BOT_TOKEN, "xoxb-")?;
        Ok(())
    }
}

impl fmt::Debug for SlackConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SlackConfig")
            .field("app_token", &"<redacted>")
            .field("bot_token", &"<redacted>")
            .finish()
    }
}

fn validate_token(token: &str, name: &str, prefix: &str) -> EmoResult<()> {
    if token.is_empty() {
        return Err(EmoError::Channel(format!("{name} must not be empty")));
    }
    if token.len() < 8 || token.len() > 4096 || !token.starts_with(prefix) {
        return Err(EmoError::Channel(format!(
            "{name} must be an official Slack token with the expected {prefix} prefix"
        )));
    }
    if token.chars().any(char::is_whitespace) || token.chars().any(char::is_control) {
        return Err(EmoError::Channel(format!(
            "{name} must not contain whitespace or control characters"
        )));
    }
    Ok(())
}

fn from_values(app: Option<String>, bot: Option<String>) -> EmoResult<Option<SlackConfig>> {
    match (app, bot) {
        (None, None) => Ok(None),
        (Some(app), Some(bot)) => {
            let config = SlackConfig::new(app, bot);
            config.validate()?;
            Ok(Some(config))
        }
        _ => Err(EmoError::Channel(
            "Slack requires both EMO_SLACK_APP_TOKEN and EMO_SLACK_BOT_TOKEN, or neither".into(),
        )),
    }
}

/// Read environment only. This function never performs network I/O.
pub fn from_env() -> EmoResult<Option<SlackConfig>> {
    from_values(read_token(ENV_APP_TOKEN)?, read_token(ENV_BOT_TOKEN)?)
}

fn read_token(name: &str) -> EmoResult<Option<String>> {
    match std::env::var(name) {
        Ok(value) => Ok(Some(value)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => Err(EmoError::Channel(format!(
            "{name} must contain valid Unicode"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configuration_is_optional_but_not_partial() {
        assert!(from_values(None, None).unwrap().is_none());
        assert!(from_values(Some("xapp-test".into()), None).is_err());
        assert!(from_values(None, Some("xoxb-test".into())).is_err());
        assert!(from_values(Some("xapp-test".into()), Some("xoxb-test".into())).is_ok());
    }

    #[test]
    fn configuration_rejects_malformed_tokens_and_redacts_debug() {
        assert!(
            SlackConfig::new("not-an-app", "xoxb-test")
                .validate()
                .is_err()
        );
        assert!(
            SlackConfig::new("xapp-test", "xapp-test")
                .validate()
                .is_err()
        );
        let config = SlackConfig::new("xapp-test-secret", "xoxb-test-secret");
        let debug = format!("{config:?}");
        assert!(debug.contains("redacted"));
        assert!(!debug.contains("test-secret"));
        assert!(!config.app_token().is_empty());
    }
}
