use std::fmt;

use emo_core::{EmoError, EmoResult};
use zeroize::Zeroizing;

pub const DISCORD_GATEWAY_URL: &str = "wss://gateway.discord.gg";
pub const DISCORD_API_BASE: &str = "https://discord.com/api/v10";

/// Gateway intents: GUILDS, DIRECT_MESSAGES, GUILD_MESSAGES, and optionally
/// the privileged MESSAGE_CONTENT intent.
pub const BASE_INTENTS: u64 = (1 << 0) | (1 << 12) | (1 << 9);
pub const MESSAGE_CONTENT_INTENT: u64 = 1 << 15;

#[derive(Clone)]
pub struct DiscordConfig {
    token: Zeroizing<String>,
    message_content: bool,
}

impl DiscordConfig {
    pub fn new(token: impl Into<String>, message_content: bool) -> EmoResult<Self> {
        let token = Zeroizing::new(token.into());
        if token.trim().is_empty()
            || token.len() < 20
            || token.chars().any(char::is_control)
            || token.chars().any(char::is_whitespace)
        {
            return Err(EmoError::InvalidInput(
                "Discord bot token is empty, too short, or contains whitespace".into(),
            ));
        }
        Ok(Self {
            token,
            message_content,
        })
    }

    /// Read configuration only; never contacts Discord. An absent token
    /// disables the channel. Invalid values fail closed.
    pub fn from_env() -> EmoResult<Option<Self>> {
        let token = match std::env::var("EMO_DISCORD_BOT_TOKEN") {
            Ok(token) => token,
            Err(std::env::VarError::NotPresent) => return Ok(None),
            Err(_error) => {
                return Err(EmoError::InvalidInput(
                    "EMO_DISCORD_BOT_TOKEN is not valid Unicode".into(),
                ));
            }
        };
        let message_content = match std::env::var("EMO_DISCORD_MESSAGE_CONTENT") {
            Ok(value) => match value.as_str() {
                "1" | "true" | "TRUE" => true,
                "0" | "false" | "FALSE" => false,
                _ => {
                    return Err(EmoError::InvalidInput(
                        "EMO_DISCORD_MESSAGE_CONTENT must be 0/1/true/false".into(),
                    ));
                }
            },
            Err(std::env::VarError::NotPresent) => true,
            Err(_) => {
                return Err(EmoError::InvalidInput(
                    "EMO_DISCORD_MESSAGE_CONTENT is not valid Unicode".into(),
                ));
            }
        };
        Ok(Some(Self::new(token, message_content)?))
    }

    pub fn token(&self) -> &str {
        self.token.as_str()
    }

    pub fn intents(&self) -> u64 {
        BASE_INTENTS
            | if self.message_content {
                MESSAGE_CONTENT_INTENT
            } else {
                0
            }
    }

    pub fn message_content(&self) -> bool {
        self.message_content
    }
}

impl fmt::Debug for DiscordConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DiscordConfig")
            .field("token", &"<redacted>")
            .field("message_content", &self.message_content)
            .field("intents", &self.intents())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_is_redacted_and_intents_are_explicit() {
        let config = DiscordConfig::new("synthetic-discord-token-1234567890", true).unwrap();
        assert_eq!(config.token(), "synthetic-discord-token-1234567890");
        assert_eq!(config.intents(), BASE_INTENTS | MESSAGE_CONTENT_INTENT);
        assert!(!format!("{config:?}").contains("synthetic-discord-token"));
        let without = DiscordConfig::new("synthetic-discord-token-1234567890", false).unwrap();
        assert_eq!(without.intents(), BASE_INTENTS);
    }

    #[test]
    fn malformed_tokens_fail_without_echoing_them() {
        for token in ["tiny", "token with spaces", "token\nwith-control"] {
            let error = DiscordConfig::new(token, true).unwrap_err().to_string();
            assert!(!error.contains(token));
        }
    }
}
