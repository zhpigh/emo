use std::fmt;
use std::time::Duration;

use bytes::Bytes;
use futures_util::StreamExt;
use serde_json::{Value, json};
use zeroize::{Zeroize, Zeroizing};

use crate::config::{
    RetryBudgetConfig, WhatsAppConfig, valid_graph_version, valid_phone_digits,
    valid_phone_number_id,
};

pub const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
pub const MAX_TEXT_BYTES: usize = 16 * 1024;
pub const MAX_TEXT_CHARS: usize = 4_096;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_RETRY_AFTER: Duration = Duration::from_secs(1);
const MAX_BUC_HEADER_BYTES: usize = 16 * 1024;

/// Sanitized errors never contain response bodies, URLs, phone numbers,
/// access tokens, or provider error messages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransportError {
    RateLimited { retry_after: Duration },
    ServiceUnavailable,
    ResponseTooLarge,
    Permission,
    Http { status: u16 },
    Api { code: u64 },
    RecipientMismatch,
    NotAccepted,
    Unconfirmed,
    Malformed,
    Network,
}

impl TransportError {
    /// Only explicit pre-acceptance rate-limit or 503 responses are safe to retry.
    /// Unknown send outcomes (`Network`, `Unconfirmed`, `ResponseTooLarge`) MUST
    /// never be retried automatically.
    pub fn is_safe_to_retry(&self) -> bool {
        matches!(self, Self::RateLimited { .. } | Self::ServiceUnavailable)
    }
}

impl fmt::Display for TransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RateLimited { retry_after } => {
                write!(f, "WhatsApp rate limited; retry after {retry_after:?}")
            }
            Self::ServiceUnavailable => {
                f.write_str("WhatsApp Cloud API temporarily unavailable (HTTP 503)")
            }
            Self::ResponseTooLarge => f.write_str(
                "WhatsApp response exceeds the 1 MiB safety limit; send was not confirmed",
            ),
            Self::Permission => f.write_str("WhatsApp permission denied"),
            Self::Http { status } => {
                write!(f, "WhatsApp Cloud API returned HTTP status {status}")
            }
            Self::Api { code } => write!(f, "WhatsApp Cloud API error code {code}"),
            Self::RecipientMismatch => f.write_str(
                "WhatsApp recipient metadata did not match requested recipient; send was not confirmed",
            ),
            Self::NotAccepted => f.write_str("WhatsApp send was not accepted (details redacted)"),
            Self::Unconfirmed => f.write_str(
                "WhatsApp acceptance unconfirmed; send outcome is unknown and will not be retried",
            ),
            Self::Malformed => f.write_str("invalid WhatsApp Cloud API response"),
            Self::Network => f.write_str(
                "WhatsApp transport error; send outcome is unknown and will not be retried",
            ),
        }
    }
}

impl std::error::Error for TransportError {}

pub struct ZeroizingJson(Value);

impl std::ops::Deref for ZeroizingJson {
    type Target = Value;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl fmt::Debug for ZeroizingJson {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ZeroizingJson").finish_non_exhaustive()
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
        Value::String(s) => s.zeroize(),
        Value::Array(items) => {
            for item in items {
                zeroize_json(item);
            }
        }
        Value::Object(map) => {
            for (mut k, mut v) in std::mem::take(map) {
                k.zeroize();
                zeroize_json(&mut v);
            }
        }
    }
}

#[derive(Clone)]
pub struct HttpTransport {
    client: reqwest::Client,
    config: WhatsAppConfig,
}

impl HttpTransport {
    pub fn new(config: WhatsAppConfig) -> Result<Self, String> {
        config.validate()?;
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(REQUEST_TIMEOUT)
            .connect_timeout(CONNECT_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("emo-plugin-whatsapp/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|_| "cannot initialize WhatsApp HTTP client".to_owned())?;
        Ok(Self { client, config })
    }

    pub async fn send_text_with_retry(
        &self,
        to_digits: &str,
        text: &str,
        reply_to: Option<&str>,
    ) -> Result<String, TransportError> {
        let budget: RetryBudgetConfig = self.config.retry_budget();
        let mut attempts: u32 = 0;

        loop {
            attempts = attempts.saturating_add(1);
            match self.send_text_once(to_digits, text, reply_to).await {
                Ok(wamid) => return Ok(wamid),
                Err(err) => {
                    if !err.is_safe_to_retry() || attempts >= budget.max_attempts {
                        return Err(err);
                    }
                    let exp = 1u32
                        .checked_shl(attempts.saturating_sub(1).min(16))
                        .unwrap_or(u32::MAX);
                    let default_delay = budget
                        .initial_backoff
                        .saturating_mul(exp)
                        .min(budget.max_backoff);
                    let delay = match &err {
                        TransportError::RateLimited { retry_after } => {
                            (*retry_after).min(budget.max_backoff)
                        }
                        _ => default_delay,
                    };
                    tokio::time::sleep(delay).await;
                }
            }
        }
    }

    async fn send_text_once(
        &self,
        to_digits: &str,
        text: &str,
        reply_to: Option<&str>,
    ) -> Result<String, TransportError> {
        let phone_number_id = self.config.phone_number_id();
        let graph_version = self.config.graph_version();
        if !valid_phone_number_id(phone_number_id)
            || !valid_graph_version(graph_version)
            || !valid_phone_digits(to_digits)
            || text.is_empty()
            || text.len() > MAX_TEXT_BYTES
            || text.chars().count() > MAX_TEXT_CHARS
        {
            return Err(TransportError::Malformed);
        }

        let mut payload = json!({
            "messaging_product": "whatsapp",
            "recipient_type": "individual",
            "to": to_digits,
            "type": "text",
            "text": {
                "body": text,
                "preview_url": false
            }
        });
        if let Some(msg_id) = reply_to {
            if !valid_wamid(msg_id) {
                return Err(TransportError::Malformed);
            }
            payload["context"] = json!({ "message_id": msg_id });
        }

        let body_owner = ZeroizingJson(payload);
        let serialized = Zeroizing::new(
            serde_json::to_vec(&*body_owner).map_err(|_| TransportError::Malformed)?,
        );
        let len = serialized.len();
        drop(body_owner);
        let body = reqwest::Body::from(Bytes::from_owner(serialized));

        let url = format!(
            "{}/{graph_version}/{phone_number_id}/messages",
            self.config.api_base()
        );
        let response = self
            .client
            .post(url)
            .bearer_auth(self.config.access_token())
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(reqwest::header::CONTENT_LENGTH, len)
            .body(body)
            .send()
            .await
            .map_err(|_| TransportError::Network)?;

        let status = response.status().as_u16();
        let retry_after = retry_after_from_headers(response.headers());
        let bytes = read_limited(response).await.map_err(|err| {
            if status == 429 {
                TransportError::RateLimited {
                    retry_after: retry_after.unwrap_or(DEFAULT_RETRY_AFTER),
                }
            } else if status == 503 {
                TransportError::ServiceUnavailable
            } else if status == 401 || status == 403 {
                TransportError::Permission
            } else {
                err
            }
        })?;
        let parsed = parse_json_response(status, retry_after, &bytes)?;
        parse_send_response(&parsed, to_digits).map_err(|err| match err {
            TransportError::Malformed | TransportError::RecipientMismatch => {
                TransportError::Unconfirmed
            }
            other => other,
        })
    }
}

pub fn valid_wamid(value: &str) -> bool {
    value.starts_with("wamid.")
        && value.len() <= 256
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'=' | b'+'))
}

async fn read_limited(response: reqwest::Response) -> Result<Zeroizing<Vec<u8>>, TransportError> {
    let mut stream = response.bytes_stream();
    let mut bytes = Zeroizing::new(Vec::new());
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| TransportError::Network)?;
        if bytes.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
            return Err(TransportError::ResponseTooLarge);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

pub fn retry_after_from_headers(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    if let Some(secs) = headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
    {
        return Some(Duration::from_secs(secs.clamp(1, 300)));
    }
    let buc = headers
        .get("x-business-use-case-usage")
        .and_then(|v| v.to_str().ok())
        .filter(|v| v.len() <= MAX_BUC_HEADER_BYTES)?;
    let parsed: Value = serde_json::from_str(buc).ok()?;
    let obj = parsed.as_object()?;
    let min_minutes = obj
        .values()
        .filter_map(Value::as_array)
        .flatten()
        .filter_map(|item| {
            item.get("estimated_time_to_regain_access")
                .and_then(Value::as_u64)
        })
        .filter(|m| *m > 0)
        .min()?;
    Some(Duration::from_secs(
        min_minutes.saturating_mul(60).min(3600),
    ))
}

pub fn parse_json_response(
    status: u16,
    retry_after: Option<Duration>,
    body: &[u8],
) -> Result<ZeroizingJson, TransportError> {
    if body.len() > MAX_RESPONSE_BYTES {
        return Err(TransportError::ResponseTooLarge);
    }
    if status == 429 {
        return Err(TransportError::RateLimited {
            retry_after: retry_after.unwrap_or(DEFAULT_RETRY_AFTER),
        });
    }
    if status == 503 {
        return Err(TransportError::ServiceUnavailable);
    }
    if status == 401 || status == 403 {
        return Err(TransportError::Permission);
    }
    let value: Value = serde_json::from_slice(body).map_err(|_| {
        if (200..300).contains(&status) {
            TransportError::Unconfirmed
        } else {
            TransportError::Http { status }
        }
    })?;
    let wrapped = ZeroizingJson(value);
    if !(200..300).contains(&status) {
        if let Some(code) = wrapped.pointer("/error/code").and_then(Value::as_u64) {
            return Err(TransportError::Api { code });
        }
        return Err(TransportError::Http { status });
    }
    Ok(wrapped)
}

pub fn parse_send_response(
    response: &ZeroizingJson,
    expected_to: &str,
) -> Result<String, TransportError> {
    if response.get("messaging_product").and_then(Value::as_str) != Some("whatsapp") {
        return Err(TransportError::Malformed);
    }
    if let Some(contacts) = response.get("contacts").and_then(Value::as_array) {
        for contact in contacts {
            if let Some(input) = contact.get("input").and_then(Value::as_str)
                && input != expected_to
            {
                return Err(TransportError::RecipientMismatch);
            }
        }
    }
    let messages = response
        .get("messages")
        .and_then(Value::as_array)
        .filter(|arr| !arr.is_empty())
        .ok_or(TransportError::Malformed)?;
    let first = &messages[0];
    if let Some(status) = first.get("message_status").and_then(Value::as_str)
        && status != "accepted"
    {
        return Err(TransportError::NotAccepted);
    }
    let id = first
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| valid_wamid(id))
        .ok_or(TransportError::Malformed)?;
    Ok(id.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_success_and_rejects_mismatched_or_oversized() {
        let ok = parse_json_response(
            200,
            None,
            br#"{"messaging_product":"whatsapp","contacts":[{"input":"8613812345678","wa_id":"8613812345678"}],"messages":[{"id":"wamid.SYNTHETIC_123","message_status":"accepted"}]}"#,
        )
        .unwrap();
        assert_eq!(
            parse_send_response(&ok, "8613812345678").unwrap(),
            "wamid.SYNTHETIC_123"
        );
        assert!(!format!("{ok:?}").contains("SYNTHETIC_123"));
        assert!(!format!("{ok:?}").contains("8613812345678"));

        let mismatch = parse_json_response(
            200,
            None,
            br#"{"messaging_product":"whatsapp","contacts":[{"input":"8613812345679"}],"messages":[{"id":"wamid.X"}]}"#,
        )
        .unwrap();
        assert_eq!(
            parse_send_response(&mismatch, "8613812345678").unwrap_err(),
            TransportError::RecipientMismatch
        );

        let held = parse_json_response(
            200,
            None,
            br#"{"messaging_product":"whatsapp","messages":[{"id":"wamid.X","message_status":"held_for_quality_assessment"}]}"#,
        )
        .unwrap();
        assert_eq!(
            parse_send_response(&held, "8613812345678").unwrap_err(),
            TransportError::NotAccepted
        );
    }

    #[test]
    fn never_marks_unknown_send_outcomes_retryable() {
        assert!(
            TransportError::RateLimited {
                retry_after: Duration::from_secs(1)
            }
            .is_safe_to_retry()
        );
        assert!(TransportError::ServiceUnavailable.is_safe_to_retry());
        assert!(!TransportError::Network.is_safe_to_retry());
        assert!(!TransportError::Unconfirmed.is_safe_to_retry());
        assert!(!TransportError::ResponseTooLarge.is_safe_to_retry());
    }
}
