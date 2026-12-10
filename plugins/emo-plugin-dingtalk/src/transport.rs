use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Mutex;
use zeroize::Zeroizing;

use crate::config::DingTalkConfig;

pub const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
const OAUTH_TOKEN_PATH: &str = "/v1.0/oauth2/accessToken";
const OTO_SEND_PATH: &str = "/v1.0/robot/oToMessages/batchSend";
const GROUP_SEND_PATH: &str = "/v1.0/robot/groupMessages/send";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Destination {
    User(String),
    Group(String),
}

/// DingTalk uses different Robot OpenAPI endpoints for 1:1 vs group messages.
/// Require an explicit `user:` or `group:` prefix so a raw id is never routed
/// to the wrong API.
pub fn parse_destination(conversation_id: &str) -> Result<Destination, RestError> {
    let (kind, id) = conversation_id.split_once(':').ok_or_else(|| {
        RestError::InvalidInput(
            "dingtalk conversation_id must start with `user:` or `group:`".into(),
        )
    })?;
    if id.is_empty() || id.contains(':') || id.len() > 512 {
        return Err(RestError::InvalidInput(
            "dingtalk conversation_id has an invalid destination".into(),
        ));
    }
    match kind {
        "user" => Ok(Destination::User(id.to_string())),
        "group" => Ok(Destination::Group(id.to_string())),
        _ => Err(RestError::InvalidInput(
            "dingtalk conversation_id must start with `user:` or `group:`".into(),
        )),
    }
}

#[derive(Debug, thiserror::Error)]
pub enum RestError {
    #[error("dingtalk network error")]
    Network,
    #[error("dingtalk HTTP status {0}")]
    Http(u16),
    #[error("dingtalk API error: {0}")]
    Api(String),
    #[error("dingtalk response was malformed")]
    Malformed,
    #[error("dingtalk response exceeded size limit")]
    ResponseTooLarge,
    #[error("dingtalk invalid input: {0}")]
    InvalidInput(String),
}

#[derive(Debug, Deserialize)]
struct TokenResponse {
    #[serde(rename = "accessToken")]
    access_token: String,
    #[serde(rename = "expireIn", default = "default_expire")]
    expire_in: u64,
}

fn default_expire() -> u64 {
    7_200
}

struct CachedToken {
    token: Zeroizing<String>,
    expires_at: u64,
}

pub struct DingTalkRestClient {
    config: DingTalkConfig,
    http: reqwest::Client,
    token: Mutex<Option<CachedToken>>,
}

impl DingTalkRestClient {
    pub fn new(config: DingTalkConfig) -> Result<Self, RestError> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .connect_timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .no_proxy()
            .user_agent(concat!("emo-plugin-dingtalk/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|_| RestError::Network)?;
        Ok(Self {
            config,
            http,
            token: Mutex::new(None),
        })
    }

    pub async fn clear_secrets(&self) {
        *self.token.lock().await = None;
    }

    async fn access_token(&self) -> Result<Zeroizing<String>, RestError> {
        let mut guard = self.token.lock().await;
        let now = unix_seconds();
        if let Some(cached) = guard.as_ref()
            && cached.expires_at > now + 60
        {
            return Ok(cached.token.clone());
        }

        let response = self
            .http
            .post(format!("{}{OAUTH_TOKEN_PATH}", self.config.api_base_str()))
            .json(&json!({
                "appKey": self.config.client_id,
                "appSecret": self.config.client_secret.as_str(),
            }))
            .send()
            .await
            .map_err(|_| RestError::Network)?;
        let status = response.status();
        let bytes = read_limited(response).await?;
        if !status.is_success() {
            return Err(RestError::Http(status.as_u16()));
        }
        let body: TokenResponse =
            serde_json::from_slice(&bytes).map_err(|_| RestError::Malformed)?;
        if body.access_token.is_empty() {
            return Err(RestError::Malformed);
        }
        let expires_at = now + body.expire_in.max(120);
        let z = Zeroizing::new(body.access_token);
        *guard = Some(CachedToken {
            token: z.clone(),
            expires_at,
        });
        Ok(z)
    }

    pub async fn send_text(
        &self,
        conversation_id: &str,
        text: &str,
    ) -> Result<(String, i64), RestError> {
        let destination = parse_destination(conversation_id)?;
        let token = self.access_token().await?;
        let msg_param =
            serde_json::to_string(&json!({ "content": text })).map_err(|_| RestError::Malformed)?;

        let (path, payload) = match destination {
            Destination::User(user_id) => (
                OTO_SEND_PATH,
                json!({
                    "robotCode": self.config.robot_code,
                    "userIds": [user_id],
                    "msgKey": "sampleText",
                    "msgParam": msg_param,
                }),
            ),
            Destination::Group(open_conversation_id) => (
                GROUP_SEND_PATH,
                json!({
                    "robotCode": self.config.robot_code,
                    "openConversationId": open_conversation_id,
                    "msgKey": "sampleText",
                    "msgParam": msg_param,
                }),
            ),
        };

        let response = self
            .http
            .post(format!("{}{path}", self.config.api_base_str()))
            .header("x-acs-dingtalk-access-token", token.as_str())
            .json(&payload)
            .send()
            .await
            .map_err(|_| RestError::Network)?;
        let status = response.status();
        let bytes = read_limited(response).await?;
        if !status.is_success() {
            if let Ok(val) = serde_json::from_slice::<Value>(&bytes)
                && let Some(code) = val.get("code").and_then(Value::as_str)
            {
                return Err(RestError::Api(code.to_string()));
            }
            return Err(RestError::Http(status.as_u16()));
        }
        let body: Value = serde_json::from_slice(&bytes).map_err(|_| RestError::Malformed)?;
        if let Some(code) = body
            .get("code")
            .and_then(Value::as_str)
            .filter(|c| !c.is_empty() && *c != "0")
        {
            return Err(RestError::Api(code.to_string()));
        }

        let ts = now_unix_ms();
        let message_id = body
            .get("processQueryKey")
            .or_else(|| body.get("taskId"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("dingtalk-sent-{ts}"));
        Ok((message_id, ts))
    }
}

pub async fn read_limited(response: reqwest::Response) -> Result<Zeroizing<Vec<u8>>, RestError> {
    let mut stream = response.bytes_stream();
    let mut bytes = Zeroizing::new(Vec::new());
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| RestError::Network)?;
        if bytes.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
            return Err(RestError::ResponseTooLarge);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

pub fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn destination_parser_requires_explicit_prefix() {
        assert_eq!(
            parse_destination("user:staff_1").unwrap(),
            Destination::User("staff_1".into())
        );
        assert_eq!(
            parse_destination("group:cid_abc").unwrap(),
            Destination::Group("cid_abc".into())
        );
        assert!(parse_destination("staff_1").is_err());
        assert!(parse_destination("user:").is_err());
        assert!(parse_destination("other:abc").is_err());
        assert!(parse_destination("user:a:b").is_err());
    }
}
