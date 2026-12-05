use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use zeroize::Zeroize;

use crate::auth::ServiceAccountTokens;

pub const API_BASE: &str = "https://chat.googleapis.com";
pub const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_TEXT_BYTES: usize = 32_000;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

/// Sanitized errors: never contain response content, request URLs, or tokens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransportError {
    RateLimited { retry_after: Duration },
    InvalidPageToken,
    ResponseTooLarge,
    Permission,
    NotFound,
    Http { status: u16 },
    Credentials,
    Signing,
    Clock,
    Malformed,
    Network,
}

impl std::fmt::Display for TransportError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RateLimited { retry_after } => write!(
                formatter,
                "Google Chat rate limited; retry after {retry_after:?}"
            ),
            Self::InvalidPageToken => {
                formatter.write_str("Google Chat page token expired or invalid; restarting polling")
            }
            Self::ResponseTooLarge => formatter
                .write_str("Google Chat response exceeds the 4 MiB safety limit; polling paused"),
            Self::Permission => formatter.write_str("Google Chat permission denied"),
            Self::NotFound => formatter.write_str("Google Chat resource not found"),
            Self::Http { status } => write!(formatter, "Google Chat HTTP status {status}"),
            Self::Credentials => formatter.write_str("Google Chat credentials are invalid"),
            Self::Signing => formatter.write_str("Google Chat authentication signing failed"),
            Self::Clock => {
                formatter.write_str("system clock is invalid for Google Chat authentication")
            }
            Self::Malformed => formatter.write_str("invalid Google Chat API response"),
            Self::Network => formatter.write_str("Google Chat transport error (details redacted)"),
        }
    }
}

impl std::error::Error for TransportError {}

/// JSON response storage whose strings are overwritten before deallocation.
pub(crate) struct ZeroizingJson(Value);

impl std::ops::Deref for ZeroizingJson {
    type Target = Value;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::fmt::Debug for ZeroizingJson {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ZeroizingJson")
            .finish_non_exhaustive()
    }
}

impl Drop for ZeroizingJson {
    fn drop(&mut self) {
        zeroize_json(&mut self.0);
    }
}

fn zeroize_json(value: &mut Value) {
    match value {
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
        Value::String(string) => string.zeroize(),
        Value::Array(values) => {
            for value in values {
                zeroize_json(value);
            }
        }
        Value::Object(values) => {
            for (mut key, mut value) in std::mem::take(values) {
                key.zeroize();
                zeroize_json(&mut value);
            }
        }
    }
}

impl From<TransportError> for emo_core::EmoError {
    fn from(error: TransportError) -> Self {
        Self::Channel(error.to_string())
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct ChatMessage {
    pub name: String,
    pub space: String,
    pub sender_id: String,
    pub sender_is_bot: bool,
    pub text: Option<String>,
    pub create_time: Option<String>,
    pub thread_name: Option<String>,
    pub mentions: Vec<String>,
}

#[derive(Clone, PartialEq, Eq)]
pub struct MessagePage {
    pub messages: Vec<ChatMessage>,
    pub next_page_token: Option<String>,
}

impl std::fmt::Debug for ChatMessage {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ChatMessage")
            .field("name", &self.name)
            .field("space", &self.space)
            .field("sender_is_bot", &self.sender_is_bot)
            .field("text_len", &self.text.as_ref().map(String::len))
            .finish_non_exhaustive()
    }
}

#[async_trait]
pub trait GoogleChatTransport: Send + Sync {
    async fn list_messages(
        &self,
        space: &str,
        after: &str,
        page_token: Option<&str>,
    ) -> Result<MessagePage, TransportError>;
    async fn create_message(
        &self,
        space: &str,
        text: &str,
        thread_name: Option<&str>,
    ) -> Result<String, TransportError>;
}

pub struct HttpTransport {
    client: reqwest::Client,
    tokens: std::sync::Arc<ServiceAccountTokens>,
}

impl HttpTransport {
    pub fn new(tokens: std::sync::Arc<ServiceAccountTokens>) -> Result<Self, emo_core::EmoError> {
        let client = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .connect_timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("emo-googlechat/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|_| {
                emo_core::EmoError::Channel("cannot initialize Google Chat HTTP client".into())
            })?;
        Ok(Self { client, tokens })
    }

    async fn response_json(
        &self,
        request: reqwest::RequestBuilder,
        token: &str,
    ) -> Result<ZeroizingJson, TransportError> {
        let response = request
            .bearer_auth(token)
            .send()
            .await
            .map_err(|_| TransportError::Network)?;
        let status = response.status().as_u16();
        let retry_after = response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<u64>().ok())
            .map(Duration::from_secs);
        let bytes = read_limited(response).await?;
        parse_json_response(status, retry_after, &bytes)
    }
}

fn message_list_request(
    client: &reqwest::Client,
    space: &str,
    after: &str,
    page_token: Option<&str>,
) -> Result<reqwest::RequestBuilder, TransportError> {
    let url = format!("{API_BASE}/v1/{space}/messages");
    let mut query = vec![
        ("pageSize", "100".to_owned()),
        ("orderBy", "ASC".to_owned()),
        ("filter", format!("createTime > \"{after}\"")),
    ];
    if let Some(page) = page_token {
        if page.is_empty() || page.len() > 4096 {
            return Err(TransportError::Malformed);
        }
        query.push(("pageToken", page.to_owned()));
    }
    Ok(client.get(url).query(&query))
}

#[async_trait]
impl GoogleChatTransport for HttpTransport {
    async fn list_messages(
        &self,
        space: &str,
        after: &str,
        page_token: Option<&str>,
    ) -> Result<MessagePage, TransportError> {
        let token = self.tokens.receive_token().await?;
        let request = message_list_request(&self.client, space, after, page_token)?;
        let value = self.response_json(request, token.as_str()).await?;
        parse_message_page(&value, space)
    }

    async fn create_message(
        &self,
        space: &str,
        text: &str,
        thread_name: Option<&str>,
    ) -> Result<String, TransportError> {
        if text.is_empty() || text.len() > MAX_TEXT_BYTES {
            return Err(TransportError::Malformed);
        }
        let token = self.tokens.send_token().await?;
        let mut body = json!({"text": text});
        if let Some(thread) = thread_name {
            body["thread"] = json!({"name": thread});
        }
        let url = format!("{API_BASE}/v1/{space}/messages");
        let mut request = self.client.post(url).json(&body);
        if thread_name.is_some() {
            request = request.query(&[("messageReplyOption", "REPLY_MESSAGE_OR_FAIL")]);
        }
        let response = self.response_json(request, token.as_str()).await?;
        response
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .ok_or(TransportError::Malformed)
    }
}

pub(crate) async fn read_limited(
    response: reqwest::Response,
) -> Result<zeroize::Zeroizing<Vec<u8>>, TransportError> {
    use futures_util::StreamExt;
    let mut stream = response.bytes_stream();
    let mut bytes = zeroize::Zeroizing::new(Vec::new());
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| TransportError::Network)?;
        if bytes.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
            return Err(TransportError::ResponseTooLarge);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

pub(crate) fn parse_json_response(
    status: u16,
    retry_after: Option<Duration>,
    body: &[u8],
) -> Result<ZeroizingJson, TransportError> {
    if body.len() > MAX_RESPONSE_BYTES {
        return Err(TransportError::ResponseTooLarge);
    }
    if status == 429 {
        return Err(TransportError::RateLimited {
            retry_after: retry_after.unwrap_or(Duration::from_secs(1)),
        });
    }
    if status == 400 && invalid_page_token_response(body) {
        return Err(TransportError::InvalidPageToken);
    }
    if status == 401 || status == 403 {
        return Err(TransportError::Permission);
    }
    if status == 404 {
        return Err(TransportError::NotFound);
    }
    if !(200..300).contains(&status) {
        return Err(TransportError::Http { status });
    }
    serde_json::from_slice(body)
        .map(ZeroizingJson)
        .map_err(|_| TransportError::Malformed)
}

fn invalid_page_token_response(body: &[u8]) -> bool {
    let Ok(value) = serde_json::from_slice::<Value>(body).map(ZeroizingJson) else {
        return false;
    };
    if value.pointer("/error/status").and_then(Value::as_str) != Some("INVALID_ARGUMENT") {
        return false;
    }
    value
        .pointer("/error/message")
        .and_then(Value::as_str)
        .is_some_and(|message| {
            let mut message = message.to_ascii_lowercase();
            let invalid = message.contains("page token")
                && (message.contains("invalid") || message.contains("expired"));
            message.zeroize();
            invalid
        })
}

fn parse_message_page(value: &Value, space: &str) -> Result<MessagePage, TransportError> {
    let object = value.as_object().ok_or(TransportError::Malformed)?;
    // Google can omit both fields for an empty result.
    let messages = match object.get("messages") {
        None => Vec::new(),
        Some(Value::Array(messages)) if messages.len() <= 100 => messages
            .iter()
            .map(|message| parse_message(message, space).ok_or(TransportError::Malformed))
            .collect::<Result<Vec<_>, _>>()?,
        Some(_) => return Err(TransportError::Malformed),
    };
    let next_page_token = match object.get("nextPageToken") {
        None => None,
        Some(Value::String(token)) if token.is_empty() => None,
        Some(Value::String(token)) if token.len() <= 4096 => Some(token.clone()),
        Some(_) => return Err(TransportError::Malformed),
    };
    Ok(MessagePage {
        messages,
        next_page_token,
    })
}

fn parse_message(value: &Value, expected_space: &str) -> Option<ChatMessage> {
    let name = bounded_resource(value.get("name")?.as_str()?)?;
    let space = bounded_resource(value.pointer("/space/name")?.as_str()?)?;
    if space != expected_space {
        return None;
    }
    let message_id = name.strip_prefix(&format!("{space}/messages/"))?;
    if !valid_resource_id(message_id) {
        return None;
    }
    let create_time = value.get("createTime")?.as_str()?;
    if create_time.len() > 35 || crate::time::parse_rfc3339_nanos(create_time).is_none() {
        return None;
    }
    let sender = value.get("sender")?;
    let sender_id = user_reference(sender.get("name")?.as_str()?)?;
    let sender_is_bot = sender.get("type").and_then(Value::as_str) != Some("HUMAN");
    let thread_name = match value.pointer("/thread/name").and_then(Value::as_str) {
        None => None,
        Some(thread) => {
            let thread_id = thread.strip_prefix(&format!("{space}/threads/"))?;
            if !valid_resource_id(thread_id) {
                return None;
            }
            Some(thread.to_owned())
        }
    };
    let text = value
        .get("text")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty() && value.len() <= MAX_TEXT_BYTES)
        .map(str::to_owned);
    let mentions = value
        .get("annotations")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|annotation| annotation.get("type").and_then(Value::as_str) == Some("USER_MENTION"))
        .filter_map(|annotation| {
            annotation
                .pointer("/userMention/user/name")
                .and_then(Value::as_str)
        })
        .filter_map(user_reference)
        .take(128)
        .collect();
    Some(ChatMessage {
        name,
        space,
        sender_id,
        sender_is_bot,
        text,
        create_time: Some(create_time.to_owned()),
        thread_name,
        mentions,
    })
}

fn valid_resource_id(id: &str) -> bool {
    !id.is_empty()
        && id != "."
        && id != ".."
        && id.len() <= 512
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
}

fn user_reference(value: &str) -> Option<String> {
    let id = value.strip_prefix("users/")?;
    (!id.is_empty()
        && id.len() <= 512
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')))
    .then(|| value.to_owned())
}

fn bounded_resource(value: &str) -> Option<String> {
    (!value.is_empty()
        && value.len() <= 1024
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'/' | b'.')))
    .then(|| value.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_request_uses_the_documented_ascending_order() {
        let client = reqwest::Client::new();
        let request =
            message_list_request(&client, "spaces/AAA", "2026-01-01T00:00:00Z", Some("next"))
                .unwrap()
                .build()
                .unwrap();
        let pairs: Vec<_> = request
            .url()
            .query_pairs()
            .map(|(key, value)| (key.into_owned(), value.into_owned()))
            .collect();
        assert!(pairs.contains(&("orderBy".into(), "ASC".into())));
        assert!(pairs.contains(&("pageSize".into(), "100".into())));
        assert!(pairs.contains(&(
            "filter".into(),
            "createTime > \"2026-01-01T00:00:00Z\"".into()
        )));
        assert!(pairs.contains(&("pageToken".into(), "next".into())));
    }

    #[test]
    fn invalid_page_tokens_are_classified_without_response_details() {
        let error = parse_json_response(
            400,
            None,
            br#"{"error":{"code":400,"status":"INVALID_ARGUMENT","message":"Invalid page token server-detail"}}"#,
        )
        .unwrap_err();
        assert_eq!(error, TransportError::InvalidPageToken);
        assert!(!error.to_string().contains("server-detail"));
        assert_eq!(
            parse_json_response(
                400,
                None,
                br#"{"error":{"code":400,"status":"INVALID_ARGUMENT","message":"Invalid filter"}}"#,
            )
            .unwrap_err(),
            TransportError::Http { status: 400 }
        );
    }

    #[test]
    fn oversized_responses_are_distinct_from_malformed_json() {
        let body = vec![b'x'; MAX_RESPONSE_BYTES + 1];
        assert_eq!(
            parse_json_response(200, None, &body).unwrap_err(),
            TransportError::ResponseTooLarge
        );
    }

    #[test]
    fn empty_pages_are_valid_but_malformed_page_tokens_are_not() {
        let page = parse_message_page(&json!({}), "spaces/AAA").unwrap();
        assert!(page.messages.is_empty());
        assert!(page.next_page_token.is_none());
        let page = parse_message_page(&json!({"nextPageToken": "next"}), "spaces/AAA").unwrap();
        assert_eq!(page.next_page_token.as_deref(), Some("next"));
        assert!(parse_message_page(&json!({"nextPageToken": 42}), "spaces/AAA").is_err());
    }

    #[test]
    fn responses_never_include_server_payloads_in_errors() {
        let error =
            parse_json_response(403, None, br#"{"error":{"message":"private body"}}"#).unwrap_err();
        assert_eq!(error, TransportError::Permission);
        assert!(!error.to_string().contains("private body"));
        assert_eq!(
            parse_json_response(429, Some(Duration::from_secs(4)), b"ignored").unwrap_err(),
            TransportError::RateLimited {
                retry_after: Duration::from_secs(4)
            }
        );
    }

    #[test]
    fn parses_only_bounded_message_references_and_redacts_debug_text() {
        let value = json!({
            "name": "spaces/AAA/messages/123",
            "space": {"name": "spaces/AAA"},
            "sender": {"name": "users/abc", "type": "HUMAN"},
            "text": "message body",
            "createTime": "2026-01-01T00:00:00Z",
            "thread": {"name": "spaces/AAA/threads/456"},
            "annotations": [{"type":"USER_MENTION", "userMention":{"user":{"name":"users/def"}}}]
        });
        let message = parse_message(&value, "spaces/AAA").unwrap();
        assert_eq!(message.name, "spaces/AAA/messages/123");
        assert_eq!(message.text.as_deref(), Some("message body"));
        assert_eq!(message.mentions, ["users/def"]);
        assert!(!format!("{message:?}").contains("message body"));
        assert!(parse_message(&value, "spaces/BBB").is_none());
    }

    #[test]
    fn malformed_messages_fail_the_page_instead_of_advancing_the_cursor() {
        assert!(
            parse_message_page(
                &json!({"messages": [{"name": "spaces/AAA/messages/m1"}]}),
                "spaces/AAA"
            )
            .is_err()
        );
        let mut message = json!({
            "name": "spaces/AAA/messages/m1",
            "space": {"name": "spaces/AAA"},
            "sender": {"name": "users/abc", "type": "HUMAN"},
            "text": "synthetic body",
            "createTime": "not-a-timestamp"
        });
        assert!(parse_message_page(&json!({"messages": [message.clone()]}), "spaces/AAA").is_err());
        message["createTime"] = json!("2026-01-01T00:00:00Z");
        message["thread"] = json!({"name": "spaces/BBB/threads/t1"});
        assert!(parse_message_page(&json!({"messages": [message]}), "spaces/AAA").is_err());
    }
}
