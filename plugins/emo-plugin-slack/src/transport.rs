use std::time::Duration;

use serde_json::Value;

use crate::config::SlackConfig;
use crate::gateway::{http_error, safe_api_code};

pub const MAX_TEXT_BYTES: usize = 40_000;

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

/// Only explicit IDs are accepted; names, URLs, and arbitrary handles are rejected.
pub fn parse_destination(value: &str) -> Result<Destination, String> {
    let (kind, id) = value
        .split_once(':')
        .ok_or_else(|| "Slack destination must be channel:<id> or dm:<id>".to_owned())?;
    if !matches!(kind, "channel" | "dm")
        || id.len() < 2
        || id.len() > 128
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
        || (kind == "dm" && !id.starts_with('D'))
    {
        return Err("Slack destination must be channel:<id> or dm:<app_dm_id>".to_owned());
    }
    Ok(match kind {
        "channel" => Destination::Channel(id.to_owned()),
        _ => Destination::Dm(id.to_owned()),
    })
}

pub fn valid_ts(value: &str) -> bool {
    let Some((secs, micros)) = value.split_once('.') else {
        return false;
    };
    !secs.is_empty()
        && secs.len() <= 16
        && secs.bytes().all(|b| b.is_ascii_digit())
        && !micros.is_empty()
        && micros.len() <= 9
        && micros.bytes().all(|b| b.is_ascii_digit())
}

#[derive(Clone)]
pub struct HttpTransport {
    config: SlackConfig,
    client: reqwest::Client,
}

impl HttpTransport {
    pub fn new(config: SlackConfig) -> Result<Self, String> {
        config.validate()?;
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(20))
            .user_agent(concat!("emo-plugin-slack/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(http_error)?;
        Ok(Self { config, client })
    }

    pub async fn send_text(
        &self,
        destination: Destination,
        text: &str,
        thread_ts: Option<&str>,
    ) -> Result<String, String> {
        if text.is_empty() {
            return Err("Slack text is empty".to_owned());
        }
        if text.len() > MAX_TEXT_BYTES {
            return Err("Slack text exceeds the 40000-byte adapter limit".to_owned());
        }
        if thread_ts.is_some_and(|ts| !valid_ts(ts)) {
            return Err("Slack thread timestamp is invalid".to_owned());
        }

        let url = format!("{}/chat.postMessage", self.config.api_base());
        let mut attempts = 0;
        loop {
            let mut payload = serde_json::json!({
                "channel": destination.as_slack_id(),
                "text": text,
            });
            if let Some(ts) = thread_ts {
                payload["thread_ts"] = serde_json::json!(ts);
            }

            let response = self
                .client
                .post(&url)
                .bearer_auth(self.config.bot_token())
                .json(&payload)
                .send()
                .await
                .map_err(|error| format!("Slack chat.postMessage failed: {}", http_error(error)))?;

            if response.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
                let retry_after = response
                    .headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|value| value.to_str().ok())
                    .and_then(|value| value.parse::<u64>().ok())
                    .unwrap_or(1)
                    .min(30);
                if attempts >= 1 {
                    return Err("Slack chat.postMessage rate limit persisted".to_owned());
                }
                tokio::time::sleep(Duration::from_secs(retry_after)).await;
                attempts += 1;
                continue;
            }
            if !response.status().is_success() {
                return Err(format!(
                    "Slack chat.postMessage returned HTTP status {}",
                    response.status().as_u16()
                ));
            }
            let body: Value = response
                .json()
                .await
                .map_err(|error| format!("Slack response was invalid: {}", http_error(error)))?;
            if body.get("ok").and_then(Value::as_bool) != Some(true) {
                let code = safe_api_code(body.get("error").and_then(Value::as_str));
                return Err(format!("Slack chat.postMessage failed ({code})"));
            }
            let ts = body
                .get("ts")
                .and_then(Value::as_str)
                .filter(|ts| valid_ts(ts))
                .ok_or_else(|| "Slack chat.postMessage omitted valid ts".to_owned())?;
            return Ok(ts.to_owned());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_destinations_fail_closed() {
        assert_eq!(
            parse_destination("channel:C12345").unwrap(),
            Destination::Channel("C12345".into())
        );
        assert_eq!(
            parse_destination("dm:D12345").unwrap(),
            Destination::Dm("D12345".into())
        );
        assert!(parse_destination("dm:C12345").is_err());
        assert!(parse_destination("#general").is_err());
        assert!(parse_destination("channel:C123/evil").is_err());
    }

    #[test]
    fn validates_slack_timestamps() {
        assert!(valid_ts("1700000000.123456"));
        assert!(!valid_ts("1700000000"));
        assert!(!valid_ts("bad.ts"));
    }
}
