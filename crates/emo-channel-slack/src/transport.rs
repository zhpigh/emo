use std::time::Duration;

use async_trait::async_trait;
use emo_core::{EmoError, EmoResult};
use serde_json::Value;

use crate::config::SlackConfig;
use crate::gateway::http_error;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Destination {
    Channel(String),
    Dm(String),
}

impl Destination {
    pub fn as_slack_id(&self) -> &str {
        match self {
            Self::Channel(id) | Self::Dm(id) => id,
        }
    }
}

/// Only explicit IDs are accepted; names, URLs and arbitrary handles are not.
pub fn parse_destination(value: &str) -> EmoResult<Destination> {
    let (kind, id) = value.split_once(':').ok_or_else(|| {
        EmoError::InvalidInput("Slack destination must be channel:<id> or dm:<id>".into())
    })?;
    if !matches!(kind, "channel" | "dm")
        || id.len() < 2
        || id.len() > 128
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
        || (kind == "dm" && !id.starts_with('D'))
    {
        return Err(EmoError::InvalidInput(
            "Slack destination must be channel:<id> or dm:<app_dm_id>".into(),
        ));
    }
    Ok(match kind {
        "channel" => Destination::Channel(id.to_owned()),
        _ => Destination::Dm(id.to_owned()),
    })
}

#[async_trait]
pub trait SlackTransport: Send + Sync {
    /// Returns Slack's `ts` only after the Web API confirms success.
    async fn send_text(
        &self,
        destination: Destination,
        text: &str,
        thread_ts: Option<&str>,
    ) -> EmoResult<String>;
}

pub struct HttpTransport {
    config: SlackConfig,
    client: reqwest::Client,
}

impl HttpTransport {
    pub fn new(config: SlackConfig) -> EmoResult<Self> {
        config.validate()?;
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .user_agent("emo-slack/0.1")
            .build()
            .map_err(|error| EmoError::Channel(http_error(error)))?;
        Ok(Self { config, client })
    }
}

#[async_trait]
impl SlackTransport for HttpTransport {
    async fn send_text(
        &self,
        destination: Destination,
        text: &str,
        thread_ts: Option<&str>,
    ) -> EmoResult<String> {
        if text.is_empty() {
            return Err(EmoError::InvalidInput("Slack text is empty".into()));
        }
        if text.len() > 40_000 {
            return Err(EmoError::InvalidInput(
                "Slack text exceeds the 40000-byte adapter limit".into(),
            ));
        }
        if thread_ts.is_some_and(|ts| !valid_ts(ts)) {
            return Err(EmoError::InvalidInput(
                "Slack thread timestamp is invalid".into(),
            ));
        }
        let mut attempts = 0;
        loop {
            let request = self
                .client
                .post("https://slack.com/api/chat.postMessage")
                .bearer_auth(self.config.bot_token())
                .timeout(Duration::from_secs(20))
                .json(&serde_json::json!({
                    "channel": destination.as_slack_id(),
                    "text": text,
                    "thread_ts": thread_ts,
                }));
            let response = request.send().await.map_err(|error| {
                EmoError::Channel(format!(
                    "Slack chat.postMessage failed: {}",
                    http_error(error)
                ))
            })?;
            if response.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
                let retry_after = response
                    .headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|value| value.to_str().ok())
                    .and_then(|value| value.parse::<u64>().ok())
                    .unwrap_or(1)
                    .min(30);
                if attempts >= 1 {
                    return Err(EmoError::Channel(
                        "Slack chat.postMessage rate limit persisted".into(),
                    ));
                }
                tokio::time::sleep(Duration::from_secs(retry_after)).await;
                attempts += 1;
                continue;
            }
            if !response.status().is_success() {
                return Err(EmoError::Channel(
                    "Slack chat.postMessage returned an HTTP error".into(),
                ));
            }
            let body: Value = response.json().await.map_err(|error| {
                EmoError::Channel(format!("Slack response was invalid: {}", http_error(error)))
            })?;
            if body.get("ok").and_then(Value::as_bool) != Some(true) {
                let code = match body.get("error").and_then(Value::as_str) {
                    Some(code)
                        if code.len() <= 64
                            && code.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') =>
                    {
                        code
                    }
                    _ => "unknown_error",
                };
                if code == "ratelimited" && attempts < 1 {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    attempts += 1;
                    continue;
                }
                return Err(EmoError::Channel(format!(
                    "Slack chat.postMessage failed ({code})"
                )));
            }
            let ts = body
                .get("ts")
                .and_then(Value::as_str)
                .filter(|ts| valid_ts(ts))
                .ok_or_else(|| {
                    EmoError::Channel("Slack chat.postMessage omitted a valid ts".into())
                })?;
            return Ok(ts.to_owned());
        }
    }
}

fn valid_ts(ts: &str) -> bool {
    !ts.is_empty()
        && ts.len() <= 32
        && ts.bytes().all(|byte| byte.is_ascii_digit() || byte == b'.')
        && ts.bytes().any(|byte| byte.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn destinations_are_explicit_and_typed() {
        assert_eq!(
            parse_destination("channel:C123").unwrap(),
            Destination::Channel("C123".into())
        );
        assert_eq!(
            parse_destination("dm:D123").unwrap(),
            Destination::Dm("D123".into())
        );
        for bad in [
            "C123",
            "#general",
            "channel:",
            "user:U123",
            "dm:U123",
            "dm:https://evil",
            "channel:C 1",
        ] {
            assert!(parse_destination(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn timestamps_and_debug_are_safe() {
        assert!(valid_ts("1710000000.123456"));
        assert!(!valid_ts(""));
        assert!(!valid_ts("1710000000\n"));
        assert!(!valid_ts("1e9"));
    }
}
