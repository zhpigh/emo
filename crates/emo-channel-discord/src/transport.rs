use std::time::Duration;

use async_trait::async_trait;
use emo_core::{EmoError, EmoResult};
use reqwest::{Client, StatusCode};
use serde_json::{Value, json};

use crate::config::{DISCORD_API_BASE, DiscordConfig};

pub const MAX_DISCORD_MESSAGE_CHARS: usize = 2_000;

/// Validate a Discord snowflake as a canonical ASCII decimal identifier.
pub fn parse_snowflake(value: &str, label: &str) -> EmoResult<String> {
    if value.is_empty()
        || value.len() > 20
        || !value.bytes().all(|byte| byte.is_ascii_digit())
        || (value.len() > 1 && value.starts_with('0'))
        || value.parse::<u64>().map_or(true, |id| id == 0)
    {
        return Err(EmoError::InvalidInput(format!(
            "Discord {label} must be a positive decimal snowflake in the u64 range"
        )));
    }
    Ok(value.to_owned())
}

/// Both guild text channels and DM channels are addressed by channel snowflake
/// in Discord REST. Keep the explicit `channel:` prefix to avoid confusing a
/// channel with a user or guild id.
pub fn parse_destination(conversation_id: &str) -> EmoResult<String> {
    let id = conversation_id.strip_prefix("channel:").ok_or_else(|| {
        EmoError::InvalidInput("Discord conversation id must start with channel:".into())
    })?;
    parse_snowflake(id, "conversation id")
}

#[async_trait]
pub trait DiscordTransport: Send + Sync {
    async fn send_text(
        &self,
        channel_id: &str,
        text: &str,
        reply_to: Option<&str>,
    ) -> EmoResult<String>;
}

pub struct HttpTransport {
    config: DiscordConfig,
    http: Client,
}

impl HttpTransport {
    pub fn new(config: DiscordConfig) -> EmoResult<Self> {
        let http = Client::builder()
            .timeout(Duration::from_secs(20))
            .user_agent(concat!("emo-discord/", env!("CARGO_PKG_VERSION")))
            // Never forward the bot token to an arbitrary redirect target.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| EmoError::Channel("could not build Discord REST client".into()))?;
        Ok(Self { config, http })
    }
}

fn message_body(channel_id: &str, text: &str, reply_to: Option<&str>) -> Value {
    let mut body = json!({"content": text, "allowed_mentions": {"parse": []}});
    if let Some(message_id) = reply_to {
        body["message_reference"] = json!({
            "message_id": message_id,
            "channel_id": channel_id,
            "fail_if_not_exists": false,
            "type": 0
        });
    }
    body
}

fn rest_error(status: StatusCode, value: Option<&Value>) -> EmoError {
    if status == StatusCode::TOO_MANY_REQUESTS {
        return EmoError::Channel("Discord REST API is rate limited (HTTP 429)".into());
    }
    if status == StatusCode::FORBIDDEN {
        return EmoError::Channel(
            "Discord REST API denied permission (HTTP 403); check bot roles and channel permissions"
                .into(),
        );
    }
    if status == StatusCode::NOT_FOUND {
        return EmoError::Channel(
            "Discord REST API could not find the channel or message (HTTP 404)".into(),
        );
    }
    if status == StatusCode::UNAUTHORIZED {
        return EmoError::Channel("Discord REST API rejected the bot token (HTTP 401)".into());
    }
    // Never surface Discord's `message`, which can echo arbitrary content or
    // URLs. Numeric error codes are safe operational metadata.
    if let Some(code) = value
        .and_then(|value| value.get("code"))
        .and_then(Value::as_i64)
    {
        return EmoError::Channel(format!(
            "Discord REST API returned HTTP status {} with error code {code}",
            status.as_u16()
        ));
    }
    EmoError::Channel(format!(
        "Discord REST API returned HTTP status {}",
        status.as_u16()
    ))
}

#[async_trait]
impl DiscordTransport for HttpTransport {
    async fn send_text(
        &self,
        channel_id: &str,
        text: &str,
        reply_to: Option<&str>,
    ) -> EmoResult<String> {
        let url = format!("{DISCORD_API_BASE}/channels/{channel_id}/messages");
        let response = self
            .http
            .post(url)
            .header(
                reqwest::header::AUTHORIZATION,
                format!("Bot {}", self.config.token()),
            )
            .json(&message_body(channel_id, text, reply_to))
            .send()
            .await
            .map_err(|_| EmoError::Channel("Discord REST request failed".into()))?;
        let status = response.status();
        let value: Option<Value> = response.json().await.ok();
        if !status.is_success() {
            return Err(rest_error(status, value.as_ref()));
        }
        let message_id = value
            .as_ref()
            .and_then(|value| value.get("id"))
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                EmoError::Channel("Discord send response omitted its message id".into())
            })?;
        parse_snowflake(message_id, "sent message id")?;
        Ok(message_id.to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn destinations_are_channel_scoped_snowflakes() {
        assert_eq!(
            parse_destination("channel:123456789012345678").unwrap(),
            "123456789012345678"
        );
        for invalid in [
            "123456789012345678",
            "channel:",
            "channel:user:123",
            "channel:abc",
            "channel:01",
            "channel:１２３",
            "channel:0",
            "channel:18446744073709551616",
            "channel:123456789012345678901",
        ] {
            assert!(parse_destination(invalid).is_err(), "accepted {invalid}");
        }
    }

    #[test]
    fn snowflake_u64_boundaries_are_enforced() {
        assert_eq!(
            parse_snowflake("18446744073709551615", "message id").unwrap(),
            "18446744073709551615"
        );
        for invalid in ["0", "18446744073709551616", "999999999999999999999"] {
            assert!(parse_snowflake(invalid, "message id").is_err());
        }
    }

    #[test]
    fn reply_reference_is_bound_to_the_destination_and_mentions_are_disabled() {
        let body = message_body("123", "hello", Some("456"));
        assert_eq!(body["content"], "hello");
        assert_eq!(body["allowed_mentions"]["parse"], json!([]));
        assert_eq!(body["message_reference"]["channel_id"], "123");
        assert_eq!(body["message_reference"]["message_id"], "456");
        assert!(
            message_body("123", "hello", None)
                .get("message_reference")
                .is_none()
        );
    }

    #[test]
    fn rest_errors_do_not_echo_server_details() {
        let value = json!({"code": 50013, "message": "secret https://private.example/token"});
        let error = rest_error(StatusCode::FORBIDDEN, Some(&value)).to_string();
        assert!(error.contains("permission"));
        assert!(!error.contains("secret"));
        assert!(!error.contains("https://"));
        let generic = rest_error(StatusCode::BAD_REQUEST, Some(&value)).to_string();
        assert!(generic.contains("50013"));
        assert!(!generic.contains("secret"));
        assert!(
            rest_error(StatusCode::TOO_MANY_REQUESTS, None)
                .to_string()
                .contains("429")
        );
    }
}
