use std::time::Duration;

use async_trait::async_trait;
use emo_core::EmoError;
use futures_util::StreamExt;
use serde_json::{Value, json};

use crate::config::{API_BASE, TelegramConfig};

pub const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
pub const LONG_POLL_SECONDS: u32 = 30;
pub const MAX_TEXT_CHARS: usize = 4_096;
const REQUEST_TIMEOUT_SECONDS: u64 = LONG_POLL_SECONDS as u64 + 15;

/// Errors deliberately carry no response body, URL, or underlying transport
/// error: Telegram puts the bot token in the URL path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransportError {
    RateLimited { retry_after: Duration },
    Http { status: u16 },
    Api { code: i64 },
    Malformed,
    Network,
}

impl std::fmt::Display for TransportError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RateLimited { retry_after } => {
                write!(
                    formatter,
                    "Telegram rate limit; retry after {retry_after:?}"
                )
            }
            Self::Http { status } => write!(formatter, "Telegram HTTP status {status}"),
            Self::Api { code } => write!(formatter, "Telegram API error code {code}"),
            Self::Malformed => formatter.write_str("invalid Telegram API response"),
            Self::Network => formatter.write_str("Telegram transport error (details redacted)"),
        }
    }
}

impl std::error::Error for TransportError {}

impl From<TransportError> for EmoError {
    fn from(error: TransportError) -> Self {
        Self::Channel(error.to_string())
    }
}

#[async_trait]
pub trait TelegramTransport: Send + Sync {
    async fn get_updates(
        &self,
        offset: Option<i64>,
        timeout_seconds: u32,
    ) -> Result<Vec<Value>, TransportError>;

    async fn send_text(
        &self,
        chat_id: i64,
        text: &str,
        reply_to: Option<i64>,
        message_thread_id: Option<i64>,
    ) -> Result<String, TransportError>;
}

fn send_text_body(
    chat_id: i64,
    text: &str,
    reply_to: Option<i64>,
    message_thread_id: Option<i64>,
) -> Value {
    let mut body = json!({
        "chat_id": chat_id,
        "text": text,
        "disable_web_page_preview": true
    });
    if let Some(message_id) = reply_to {
        body["reply_parameters"] = json!({"message_id": message_id});
    }
    if let Some(message_thread_id) = message_thread_id {
        body["message_thread_id"] = json!(message_thread_id);
    }
    body
}

pub struct HttpTransport {
    client: reqwest::Client,
    config: TelegramConfig,
}

impl HttpTransport {
    /// Building the client is local-only. Requests start from `get_updates`.
    pub fn new(config: TelegramConfig) -> Result<Self, EmoError> {
        config.validate()?;
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(REQUEST_TIMEOUT_SECONDS))
            .connect_timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("emo-telegram/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|_| EmoError::Channel("cannot initialize Telegram HTTP client".into()))?;
        Ok(Self { client, config })
    }

    fn endpoint(&self, method: &str) -> String {
        // The token is kept out of Display/Debug/errors. It is never logged.
        format!("{API_BASE}/bot{}/{method}", self.config.token())
    }

    async fn request(&self, method: &str, body: Value) -> Result<Value, TransportError> {
        let response = self
            .client
            .post(self.endpoint(method))
            .json(&body)
            .send()
            .await
            .map_err(|_| TransportError::Network)?;
        let status = response.status().as_u16();
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<u64>().ok())
            .and_then(|seconds| u32::try_from(seconds).ok())
            .map(|seconds| Duration::from_secs(seconds.into()));

        let mut bytes = Vec::new();
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|_| TransportError::Network)?;
            if bytes.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
                return Err(TransportError::Malformed);
            }
            bytes.extend_from_slice(&chunk);
        }
        parse_api_response(status, retry_after, &bytes)
    }
}

#[async_trait]
impl TelegramTransport for HttpTransport {
    async fn get_updates(
        &self,
        offset: Option<i64>,
        timeout_seconds: u32,
    ) -> Result<Vec<Value>, TransportError> {
        let mut body = json!({
            "timeout": timeout_seconds,
            "limit": 100,
            "allowed_updates": ["message"]
        });
        if let Some(offset) = offset {
            body["offset"] = json!(offset);
        }
        let response = self.request("getUpdates", body).await?;
        response
            .get("result")
            .and_then(Value::as_array)
            .cloned()
            .ok_or(TransportError::Malformed)
    }

    async fn send_text(
        &self,
        chat_id: i64,
        text: &str,
        reply_to: Option<i64>,
        message_thread_id: Option<i64>,
    ) -> Result<String, TransportError> {
        if text.is_empty() || text.chars().count() > MAX_TEXT_CHARS {
            return Err(TransportError::Api { code: 0 });
        }
        let body = send_text_body(chat_id, text, reply_to, message_thread_id);
        let response = self.request("sendMessage", body).await?;
        response
            .get("result")
            .and_then(|result| result.get("message_id"))
            .and_then(Value::as_i64)
            .map(|id| id.to_string())
            .ok_or(TransportError::Malformed)
    }
}

pub fn parse_api_response(
    status: u16,
    header_retry_after: Option<Duration>,
    body: &[u8],
) -> Result<Value, TransportError> {
    if body.len() > MAX_RESPONSE_BYTES {
        return Err(TransportError::Malformed);
    }
    let value: Value = serde_json::from_slice(body).map_err(|_| {
        if status == 429 {
            TransportError::RateLimited {
                retry_after: header_retry_after.unwrap_or(Duration::from_secs(1)),
            }
        } else {
            TransportError::Http { status }
        }
    })?;

    if status == 429 {
        let retry_after = value
            .pointer("/parameters/retry_after")
            .and_then(Value::as_u64)
            .and_then(|seconds| u32::try_from(seconds).ok())
            .map(|seconds| Duration::from_secs(seconds.into()))
            .or(header_retry_after)
            .unwrap_or(Duration::from_secs(1));
        return Err(TransportError::RateLimited { retry_after });
    }
    if value.get("ok").and_then(Value::as_bool) != Some(true) {
        if let Some(code) = value.get("error_code").and_then(Value::as_i64) {
            return Err(TransportError::Api { code });
        }
        return Err(TransportError::Http { status });
    }
    if !(200..300).contains(&status) {
        return Err(TransportError::Http { status });
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rate_limit_uses_telegram_retry_after_without_leaking_response() {
        let body = br#"{"ok":false,"error_code":429,"description":"retry after 7 secret-token","parameters":{"retry_after":7}}"#;
        let error = parse_api_response(429, Some(Duration::from_secs(2)), body).unwrap_err();
        assert_eq!(
            error,
            TransportError::RateLimited {
                retry_after: Duration::from_secs(7)
            }
        );
        assert!(!error.to_string().contains("secret-token"));
        assert!(!error.to_string().contains("https://"));

        let non_json =
            parse_api_response(429, Some(Duration::from_secs(3)), b"not json").unwrap_err();
        assert_eq!(
            non_json,
            TransportError::RateLimited {
                retry_after: Duration::from_secs(3)
            }
        );
    }

    #[test]
    fn http_and_api_errors_discard_server_text() {
        let body = br#"{"ok":false,"error_code":401,"description":"bot123:secret-token invalid"}"#;
        assert_eq!(
            parse_api_response(401, None, body).unwrap_err(),
            TransportError::Api { code: 401 }
        );
        assert_eq!(
            parse_api_response(503, None, b"upstream secret-token").unwrap_err(),
            TransportError::Http { status: 503 }
        );
    }

    #[test]
    fn send_message_body_preserves_forum_topic_and_reply() {
        let topic = send_text_body(-100123, "topic reply", Some(42), Some(17));
        assert_eq!(topic["chat_id"], json!(-100123));
        assert_eq!(topic["message_thread_id"], json!(17));
        assert_eq!(topic["reply_parameters"], json!({"message_id": 42}));

        let general = send_text_body(-100123, "general", None, None);
        assert!(general.get("message_thread_id").is_none());
        assert!(general.get("reply_parameters").is_none());
    }

    #[test]
    fn response_size_limit_is_enforced_before_parsing() {
        let oversized = vec![b' '; MAX_RESPONSE_BYTES + 1];
        assert_eq!(
            parse_api_response(200, None, &oversized).unwrap_err(),
            TransportError::Malformed
        );
        assert!(parse_api_response(200, None, br#"{"ok":true,"result":[]}"#).is_ok());
    }
}
