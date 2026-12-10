use std::fmt;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use serde_json::{Value, json};
use zeroize::{Zeroize, Zeroizing};

use emo_core::config::{
    WHATSAPP_GRAPH_ENDPOINT, valid_whatsapp_account_id, valid_whatsapp_graph_version,
};

pub const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
pub const MAX_TEXT_BYTES: usize = 16 * 1024;
pub const MAX_TEXT_CHARS: usize = 4_096;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_RETRY_AFTER: Duration = Duration::from_secs(1);
const MAX_BUC_HEADER_BYTES: usize = 16 * 1024;

/// Sanitized errors never contain response bodies, request URLs, destinations,
/// access tokens, or provider error messages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransportError {
    RateLimited { retry_after: Duration },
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

impl std::fmt::Display for TransportError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RateLimited { retry_after } => {
                write!(
                    formatter,
                    "WhatsApp rate limited; retry after {retry_after:?}"
                )
            }
            Self::ResponseTooLarge => formatter.write_str(
                "WhatsApp response exceeds the 1 MiB safety limit; send was not confirmed",
            ),
            Self::Permission => formatter.write_str("WhatsApp permission denied"),
            Self::Http { status } => {
                write!(
                    formatter,
                    "WhatsApp Cloud API returned HTTP status {status}"
                )
            }
            Self::Api { code } => {
                write!(formatter, "WhatsApp Cloud API error code {code}")
            }
            Self::RecipientMismatch => formatter.write_str(
                "WhatsApp recipient metadata did not match the requested recipient; send was not confirmed",
            ),
            Self::NotAccepted => {
                formatter.write_str("WhatsApp send was not accepted (details redacted)")
            }
            Self::Unconfirmed => formatter.write_str(
                "WhatsApp acceptance unconfirmed; send outcome is unknown and will not be automatically retried (details redacted)",
            ),
            Self::Malformed => formatter.write_str("invalid WhatsApp Cloud API response"),
            Self::Network => formatter
                .write_str("WhatsApp transport error; send was not confirmed (details redacted)"),
        }
    }
}

impl std::error::Error for TransportError {}

impl From<TransportError> for emo_core::EmoError {
    fn from(error: TransportError) -> Self {
        match error {
            TransportError::Network
            | TransportError::ResponseTooLarge
            | TransportError::Unconfirmed => Self::DeliveryOutcomeUnknown,
            error => Self::Channel(error.to_string()),
        }
    }
}

/// JSON value storage whose strings are overwritten before deallocation.
/// Serialized request bytes are separately held by a zeroizing `Bytes` owner;
/// debug output never includes contents.
pub(crate) struct ZeroizingJson(Value);

impl std::ops::Deref for ZeroizingJson {
    type Target = Value;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::fmt::Debug for ZeroizingJson {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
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

#[async_trait]
pub trait WhatsAppTransport: Send + Sync {
    async fn send_text(
        &self,
        phone_number_id: &str,
        graph_version: &str,
        to: &str,
        text: &str,
    ) -> Result<String, TransportError>;
}

pub struct HttpTransport {
    client: reqwest::Client,
    access_token: Zeroizing<String>,
    api_base: String,
}

impl HttpTransport {
    /// Production construction is pinned to Meta's official Graph API host.
    pub fn new(access_token: Zeroizing<String>) -> emo_core::EmoResult<Self> {
        Ok(Self {
            client: build_client()?,
            access_token,
            api_base: WHATSAPP_GRAPH_ENDPOINT.default.to_owned(),
        })
    }

    /// Test-only loopback seam. It is not compiled into the production crate and
    /// cannot be selected through environment configuration.
    #[cfg(test)]
    fn new_for_test(base_url: &str, access_token: Zeroizing<String>) -> Self {
        let url = reqwest::Url::parse(base_url).expect("loopback URL");
        assert_eq!(url.scheme(), "http");
        assert_eq!(url.host_str(), Some("127.0.0.1"));
        Self {
            client: build_client().expect("test HTTP client"),
            access_token,
            api_base: base_url.trim_end_matches('/').to_owned(),
        }
    }

    async fn response_json(
        &self,
        request: reqwest::RequestBuilder,
    ) -> Result<ZeroizingJson, TransportError> {
        let response = request
            .bearer_auth(self.access_token.as_str())
            .send()
            .await
            .map_err(|_| TransportError::Network)?;
        let status = response.status().as_u16();
        let retry_after = retry_after_from_headers(response.headers());
        let bytes = read_limited(response)
            .await
            .map_err(|error| classify_response_read_error(status, retry_after, error))?;
        parse_json_response(status, retry_after, &bytes)
    }
}

fn build_client() -> emo_core::EmoResult<reqwest::Client> {
    harden_client(reqwest::Client::builder())
        .build()
        .map_err(|_| emo_core::EmoError::Channel("cannot initialize WhatsApp HTTP client".into()))
}

fn harden_client(builder: reqwest::ClientBuilder) -> reqwest::ClientBuilder {
    builder
        // Never let ambient proxy configuration reroute bearer-token or
        // message-bearing requests, including loopback test traffic.
        .no_proxy()
        .retry(reqwest::retry::never())
        .timeout(REQUEST_TIMEOUT)
        .connect_timeout(CONNECT_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(concat!("emo-whatsapp/", env!("CARGO_PKG_VERSION")))
}

#[async_trait]
impl WhatsAppTransport for HttpTransport {
    async fn send_text(
        &self,
        phone_number_id: &str,
        graph_version: &str,
        to: &str,
        text: &str,
    ) -> Result<String, TransportError> {
        if !valid_whatsapp_account_id(phone_number_id)
            || !valid_whatsapp_graph_version(graph_version)
            || !valid_recipient(to)
            || text.is_empty()
            || text.len() > MAX_TEXT_BYTES
            || text.chars().count() > MAX_TEXT_CHARS
        {
            return Err(TransportError::Malformed);
        }
        let url = format!(
            "{}/{graph_version}/{phone_number_id}/messages",
            self.api_base
        );
        let body = ZeroizingJson(json!({
            "messaging_product": "whatsapp",
            "recipient_type": "individual",
            "to": to,
            "type": "text",
            "text": {
                "body": text,
                "preview_url": false
            }
        }));
        let (request_body, request_body_len) = zeroizing_json_body(&body)?;
        drop(body);
        let response = self
            .response_json(
                self.client
                    .post(url)
                    .header(reqwest::header::CONTENT_TYPE, "application/json")
                    .header(reqwest::header::CONTENT_LENGTH, request_body_len)
                    .body(request_body),
            )
            .await?;
        parse_send_response(&response, to).map_err(classify_success_response_error)
    }
}

fn classify_success_response_error(error: TransportError) -> TransportError {
    match error {
        // The POST reached Meta and returned 2xx, but the response could not
        // prove acceptance. Meta may already have accepted the message.
        TransportError::Malformed | TransportError::RecipientMismatch => {
            TransportError::Unconfirmed
        }
        error => error,
    }
}

fn zeroizing_json_body(value: &Value) -> Result<(reqwest::Body, usize), TransportError> {
    let serialized =
        Zeroizing::new(serde_json::to_vec(value).map_err(|_| TransportError::Malformed)?);
    let length = serialized.len();
    // Bytes retains this owner until the HTTP body is dropped; the owner's
    // Zeroizing destructor overwrites the serialized message bytes then.
    let body = reqwest::Body::from(Bytes::from_owner(serialized));
    Ok((body, length))
}

fn valid_recipient(value: &str) -> bool {
    (8..=15).contains(&value.len()) && value.bytes().all(|byte| byte.is_ascii_digit())
}

pub(crate) async fn read_limited(
    response: reqwest::Response,
) -> Result<Zeroizing<Vec<u8>>, TransportError> {
    use futures_util::StreamExt;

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

fn classify_response_read_error(
    status: u16,
    retry_after: Option<Duration>,
    error: TransportError,
) -> TransportError {
    // Response headers are already authoritative when the bounded body read
    // fails. In particular, never mask an official rate-limit or permission
    // response with a generic body/network error.
    if status == 429 {
        return TransportError::RateLimited {
            retry_after: retry_after.unwrap_or(DEFAULT_RETRY_AFTER),
        };
    }
    if status == 401 || status == 403 {
        return TransportError::Permission;
    }
    if (200..300).contains(&status) {
        return match error {
            TransportError::ResponseTooLarge => TransportError::ResponseTooLarge,
            // Meta may already have accepted the send even though its success
            // body could not be read. Keep that outcome ambiguous and no-retry.
            _ => TransportError::Unconfirmed,
        };
    }
    TransportError::Http { status }
}

pub(crate) fn parse_json_response(
    status: u16,
    retry_after: Option<Duration>,
    body: &[u8],
) -> Result<ZeroizingJson, TransportError> {
    if body.len() > MAX_RESPONSE_BYTES {
        return Err(TransportError::ResponseTooLarge);
    }
    let value = match serde_json::from_slice::<Value>(body) {
        Ok(value) => ZeroizingJson(value),
        Err(_) => {
            return Err(if status == 429 {
                TransportError::RateLimited {
                    retry_after: retry_after.unwrap_or(DEFAULT_RETRY_AFTER),
                }
            } else if status == 401 || status == 403 {
                TransportError::Permission
            } else if (200..300).contains(&status) {
                // A successful POST may already have been accepted even when
                // the body is empty or not valid JSON.
                TransportError::Unconfirmed
            } else {
                TransportError::Http { status }
            });
        }
    };
    if status == 429 {
        return Err(TransportError::RateLimited {
            retry_after: retry_after.unwrap_or(DEFAULT_RETRY_AFTER),
        });
    }
    if !(200..300).contains(&status) {
        if let Some(code) = value.pointer("/error/code").and_then(Value::as_u64) {
            if is_rate_limit_code(code) {
                return Err(TransportError::RateLimited {
                    retry_after: retry_after.unwrap_or(DEFAULT_RETRY_AFTER),
                });
            }
            if status == 401 || status == 403 {
                return Err(TransportError::Permission);
            }
            return Err(TransportError::Api { code });
        }
        if status == 401 || status == 403 {
            return Err(TransportError::Permission);
        }
        return Err(TransportError::Http { status });
    }
    Ok(value)
}

fn is_rate_limit_code(code: u64) -> bool {
    code == 80008
}

fn parse_send_response(value: &Value, expected_recipient: &str) -> Result<String, TransportError> {
    if value.get("message_status").is_some()
        || value.get("messaging_product").and_then(Value::as_str) != Some("whatsapp")
    {
        return Err(TransportError::Malformed);
    }
    if let Some(contacts) = value.get("contacts") {
        let contacts = contacts.as_array().ok_or(TransportError::Malformed)?;
        if contacts.len() != 1 {
            return Err(TransportError::Malformed);
        }
        let contact = contacts[0].as_object().ok_or(TransportError::Malformed)?;
        for field in ["input", "wa_id"] {
            if let Some(recipient) = contact.get(field)
                && recipient.as_str() != Some(expected_recipient)
            {
                return Err(TransportError::RecipientMismatch);
            }
        }
    }
    let messages = value
        .get("messages")
        .and_then(Value::as_array)
        .ok_or(TransportError::Malformed)?;
    if messages.len() != 1 {
        return Err(TransportError::Malformed);
    }
    let message = messages[0].as_object().ok_or(TransportError::Malformed)?;
    let message_id = message
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| valid_message_id(id))
        .ok_or(TransportError::Malformed)?;
    // Meta's ordinary send response supplies messages[].id without requiring
    // message_status. When that optional field is present, only accepted may
    // grant success; every other value fails closed without a SentRef.
    match message.get("message_status") {
        None => {}
        Some(Value::String(status)) if status == "accepted" => {}
        Some(Value::String(status)) if status == "failed" => {
            return Err(TransportError::NotAccepted);
        }
        Some(_) => return Err(TransportError::Unconfirmed),
    }
    Ok(message_id.to_owned())
}

fn retry_after_from_headers(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    if let Some(seconds) = headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
    {
        return Some(Duration::from_secs(seconds));
    }
    let raw = headers.get("x-business-use-case-usage")?;
    if raw.as_bytes().len() > MAX_BUC_HEADER_BYTES {
        return None;
    }
    let raw = Zeroizing::new(raw.to_str().ok()?.to_owned());
    let usage: Value = serde_json::from_str(raw.as_str()).ok()?;
    let usage = ZeroizingJson(usage);
    usage
        .as_object()?
        .values()
        .filter_map(Value::as_array)
        .flatten()
        .filter_map(|item| item.get("estimated_time_to_regain_access"))
        .filter_map(Value::as_u64)
        .map(|minutes| Duration::from_secs(minutes.saturating_mul(60)))
        .min_by_key(|duration| duration.as_secs())
}

fn valid_message_id(value: &str) -> bool {
    let Some(id) = value.strip_prefix("wamid.") else {
        return false;
    };
    !id.is_empty()
        && value.len() <= 256
        && id.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.' | b'=' | b'+' | b'/')
        })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;
    use tokio::task::JoinHandle;

    use super::*;
    use crate::config::DEFAULT_GRAPH_VERSION;

    #[derive(Debug)]
    struct CapturedRequest {
        request_line: String,
        headers: BTreeMap<String, String>,
        body: Vec<u8>,
    }

    async fn mock_server(
        status: &'static str,
        response_body: &'static str,
    ) -> (String, JoinHandle<CapturedRequest>) {
        mock_server_with_content_length(status, response_body, response_body.len(), None).await
    }

    async fn mock_server_with_truncated_body(
        status: &'static str,
        response_body: &'static str,
        retry_after: Option<&'static str>,
    ) -> (String, JoinHandle<CapturedRequest>) {
        mock_server_with_content_length(status, response_body, response_body.len() + 1, retry_after)
            .await
    }

    async fn mock_server_with_content_length(
        status: &'static str,
        response_body: &'static str,
        response_content_length: usize,
        retry_after: Option<&'static str>,
    ) -> (String, JoinHandle<CapturedRequest>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(stream);
            let mut request_line = String::new();
            reader.read_line(&mut request_line).await.unwrap();
            let mut headers = BTreeMap::new();
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).await.unwrap();
                if line == "\r\n" {
                    break;
                }
                let (name, value) = line.split_once(':').unwrap();
                headers.insert(name.to_ascii_lowercase(), value.trim().to_owned());
            }
            let content_length = headers
                .get("content-length")
                .and_then(|value| value.parse::<usize>().ok())
                .unwrap();
            let mut body = vec![0; content_length];
            reader.read_exact(&mut body).await.unwrap();
            let retry_after = retry_after
                .map(|value| format!("Retry-After: {value}\r\n"))
                .unwrap_or_default();
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n{retry_after}Content-Length: {response_content_length}\r\nConnection: close\r\n\r\n{response_body}",
            );
            reader
                .get_mut()
                .write_all(response.as_bytes())
                .await
                .unwrap();
            CapturedRequest {
                request_line,
                headers,
                body,
            }
        });
        (format!("http://{address}"), task)
    }

    #[tokio::test]
    async fn sends_the_documented_text_request_to_a_loopback_mock() {
        let (base_url, server) = mock_server(
            "200 OK",
            include_str!("../tests/fixtures/send_text_success.json"),
        )
        .await;
        let transport = HttpTransport::new_for_test(
            &base_url,
            Zeroizing::new("synthetic-token-canary".to_owned()),
        );
        let message_id = transport
            .send_text(
                "106540352242922",
                DEFAULT_GRAPH_VERSION,
                "8613812345678",
                "synthetic fixture body",
            )
            .await
            .unwrap();
        assert_eq!(message_id, "wamid.SYNTHETIC_MESSAGE_ID");

        let captured = server.await.unwrap();
        assert_eq!(
            captured.request_line,
            "POST /v27.0/106540352242922/messages HTTP/1.1\r\n"
        );
        assert_eq!(
            captured.headers.get("authorization").map(String::as_str),
            Some("Bearer synthetic-token-canary")
        );
        assert_eq!(
            captured.headers.get("content-type").map(String::as_str),
            Some("application/json")
        );
        let request: Value = serde_json::from_slice(&captured.body).unwrap();
        assert_eq!(request["messaging_product"], "whatsapp");
        assert_eq!(request["recipient_type"], "individual");
        assert_eq!(request["to"], "8613812345678");
        assert_eq!(request["type"], "text");
        assert_eq!(request["text"]["body"], "synthetic fixture body");
        assert_eq!(request["text"]["preview_url"].as_bool(), Some(false));
    }

    #[tokio::test]
    async fn provider_error_bodies_never_appear_in_diagnostics() {
        let (base_url, server) = mock_server(
            "401 Unauthorized",
            r#"{"error":{"message":"private-response-canary"}}"#,
        )
        .await;
        let transport = HttpTransport::new_for_test(
            &base_url,
            Zeroizing::new("synthetic-token-canary".to_owned()),
        );
        let error = transport
            .send_text(
                "106540352242922",
                DEFAULT_GRAPH_VERSION,
                "8613812345678",
                "synthetic fixture body",
            )
            .await
            .unwrap_err();
        assert_eq!(error, TransportError::Permission);
        assert!(!error.to_string().contains("private-response-canary"));
        assert!(!format!("{error:?}").contains("synthetic-token-canary"));
        let _ = server.await.unwrap();
    }

    #[tokio::test]
    async fn truncated_response_bodies_preserve_known_http_status_without_leaking() {
        for (status, response_body, retry_after, expected) in [
            (
                "429 Too Many Requests",
                r#"{"error":{"message":"private-response-canary"}}"#,
                Some("7"),
                TransportError::RateLimited {
                    retry_after: Duration::from_secs(7),
                },
            ),
            (
                "401 Unauthorized",
                r#"{"error":{"message":"private-response-canary"}}"#,
                None,
                TransportError::Permission,
            ),
            (
                "403 Forbidden",
                r#"{"error":{"message":"private-response-canary"}}"#,
                None,
                TransportError::Permission,
            ),
            (
                "400 Bad Request",
                r#"{"error":{"message":"private-response-canary"}}"#,
                None,
                TransportError::Http { status: 400 },
            ),
            (
                "500 Internal Server Error",
                r#"{"error":{"message":"private-response-canary"}}"#,
                None,
                TransportError::Http { status: 500 },
            ),
            (
                "200 OK",
                include_str!("../tests/fixtures/send_text_success.json"),
                None,
                TransportError::Unconfirmed,
            ),
        ] {
            let (base_url, server) =
                mock_server_with_truncated_body(status, response_body, retry_after).await;
            let transport = HttpTransport::new_for_test(
                &base_url,
                Zeroizing::new("synthetic-token-canary".to_owned()),
            );
            let error = transport
                .send_text(
                    "106540352242922",
                    DEFAULT_GRAPH_VERSION,
                    "8613812345678",
                    "synthetic fixture body",
                )
                .await
                .unwrap_err();
            assert_eq!(error, expected, "{status}");
            for diagnostic in [error.to_string(), format!("{error:?}")] {
                assert!(!diagnostic.contains("private-response-canary"));
                assert!(!diagnostic.contains("synthetic-token-canary"));
                assert!(!diagnostic.contains("SYNTHETIC_MESSAGE_ID"));
            }
            if status == "200 OK" {
                let diagnostic = error.to_string();
                assert!(diagnostic.contains("acceptance unconfirmed"));
                assert!(diagnostic.contains("will not be automatically retried"));
                assert!(!diagnostic.contains("not accepted"));
            }
            let _ = server.await.unwrap();
        }
    }

    #[test]
    fn response_read_error_classification_preserves_known_http_status() {
        for read_error in [TransportError::Network, TransportError::ResponseTooLarge] {
            assert_eq!(
                classify_response_read_error(429, Some(Duration::from_secs(7)), read_error.clone(),),
                TransportError::RateLimited {
                    retry_after: Duration::from_secs(7),
                }
            );
            assert_eq!(
                classify_response_read_error(401, None, read_error.clone()),
                TransportError::Permission
            );
            assert_eq!(
                classify_response_read_error(403, None, read_error.clone()),
                TransportError::Permission
            );
            assert_eq!(
                classify_response_read_error(400, None, read_error.clone()),
                TransportError::Http { status: 400 }
            );
            assert_eq!(
                classify_response_read_error(200, None, read_error.clone()),
                if read_error == TransportError::ResponseTooLarge {
                    TransportError::ResponseTooLarge
                } else {
                    TransportError::Unconfirmed
                }
            );
        }
    }

    #[tokio::test]
    async fn non_429_graph_rate_limit_is_classified_without_provider_details() {
        let (base_url, server) = mock_server(
            "400 Bad Request",
            r#"{"error":{"code":80008,"message":"private-response-canary"}}"#,
        )
        .await;
        let transport = HttpTransport::new_for_test(
            &base_url,
            Zeroizing::new("synthetic-token-canary".to_owned()),
        );
        let error = transport
            .send_text(
                "106540352242922",
                DEFAULT_GRAPH_VERSION,
                "8613812345678",
                "synthetic fixture body",
            )
            .await
            .unwrap_err();
        assert_eq!(
            error,
            TransportError::RateLimited {
                retry_after: DEFAULT_RETRY_AFTER
            }
        );
        assert!(!error.to_string().contains("private-response-canary"));
        assert!(!format!("{error:?}").contains("synthetic-token-canary"));
        let _ = server.await.unwrap();
    }

    #[test]
    fn graph_api_errors_expose_only_safe_numeric_codes() {
        for (body, expected) in [
            (
                br#"{"error":{"code":100,"message":"private-response-canary"}}"#.as_slice(),
                TransportError::Api { code: 100 },
            ),
            (
                br#"{"error":{"code":"80008","message":"private-response-canary"}}"#.as_slice(),
                TransportError::Http { status: 400 },
            ),
        ] {
            let error = parse_json_response(400, None, body).unwrap_err();
            assert_eq!(error, expected);
            assert!(!error.to_string().contains("private-response-canary"));
            assert!(!format!("{error:?}").contains("private-response-canary"));
        }
        assert_eq!(
            parse_json_response(429, None, b"not-json").unwrap_err(),
            TransportError::RateLimited {
                retry_after: DEFAULT_RETRY_AFTER
            }
        );
        assert_eq!(
            parse_json_response(
                401,
                None,
                br#"{"error":{"code":190,"message":"private-response-canary"}}"#,
            )
            .unwrap_err(),
            TransportError::Permission
        );
    }

    #[test]
    fn official_response_accepts_absent_or_explicit_accepted_status() {
        let official = json!({
            "messaging_product": "whatsapp",
            "contacts": [{"input": "8613812345678", "wa_id": "8613812345678"}],
            "messages": [{"id": "wamid.SYNTHETIC_MESSAGE_ID"}]
        });
        assert_eq!(
            parse_send_response(&official, "8613812345678").unwrap(),
            "wamid.SYNTHETIC_MESSAGE_ID"
        );

        let mut accepted = official.clone();
        accepted["messages"][0]["message_status"] = json!("accepted");
        assert_eq!(
            parse_send_response(&accepted, "8613812345678").unwrap(),
            "wamid.SYNTHETIC_MESSAGE_ID"
        );

        let mut without_contacts = official;
        without_contacts.as_object_mut().unwrap().remove("contacts");
        assert_eq!(
            parse_send_response(&without_contacts, "8613812345678").unwrap(),
            "wamid.SYNTHETIC_MESSAGE_ID"
        );
    }

    #[test]
    fn non_accepted_and_unknown_statuses_never_produce_a_sent_reference() {
        let response = json!({
            "messaging_product": "whatsapp",
            "contacts": [{"input": "8613812345678", "wa_id": "8613812345678"}],
            "messages": [{"id": "wamid.SYNTHETIC_MESSAGE_ID"}]
        });
        for (status, expected) in [
            ("failed", TransportError::NotAccepted),
            ("held_for_quality_assessment", TransportError::Unconfirmed),
            ("paused", TransportError::Unconfirmed),
            ("unknown", TransportError::Unconfirmed),
            ("delivered", TransportError::Unconfirmed),
            ("sent", TransportError::Unconfirmed),
            ("Accepted", TransportError::Unconfirmed),
        ] {
            let mut value = response.clone();
            value["messages"][0]["message_status"] = json!(status);
            assert_eq!(
                parse_send_response(&value, "8613812345678"),
                Err(expected),
                "{status}"
            );
        }
        for invalid_status in [Value::Null, json!(1), json!(true), json!({})] {
            let mut value = response.clone();
            value["messages"][0]["message_status"] = invalid_status;
            assert_eq!(
                parse_send_response(&value, "8613812345678"),
                Err(TransportError::Unconfirmed)
            );
        }
    }

    #[test]
    fn response_contradictions_and_ambiguous_shapes_fail_closed() {
        let response = json!({
            "messaging_product": "whatsapp",
            "contacts": [{"input": "8613812345678", "wa_id": "8613812345678"}],
            "messages": [{"id": "wamid.SYNTHETIC_MESSAGE_ID"}]
        });
        for status in [json!("accepted"), json!("failed"), Value::Null, json!(1)] {
            let mut contradictory_status = response.clone();
            contradictory_status["message_status"] = status;
            assert_eq!(
                parse_send_response(&contradictory_status, "8613812345678"),
                Err(TransportError::Malformed)
            );
        }
        let mut top_level_accepted = response.clone();
        top_level_accepted["message_status"] = json!("accepted");
        top_level_accepted["messages"][0]["message_status"] = json!("accepted");
        assert_eq!(
            parse_send_response(&top_level_accepted, "8613812345678"),
            Err(TransportError::Malformed)
        );

        for field in ["input", "wa_id"] {
            for recipient in [json!("8613812345679"), json!("+8613812345678"), Value::Null] {
                let mut value = response.clone();
                value["contacts"][0][field] = recipient;
                assert_eq!(
                    parse_send_response(&value, "8613812345678"),
                    Err(TransportError::RecipientMismatch),
                    "{field}"
                );
            }
        }
        for messages in [json!([]), json!([{"id": "wamid.X"}, {"id": "wamid.Y"}])] {
            let mut value = response.clone();
            value["messages"] = messages;
            assert_eq!(
                parse_send_response(&value, "8613812345678"),
                Err(TransportError::Malformed)
            );
        }
        for message in [
            Value::Null,
            json!([]),
            json!({}),
            json!({"id": Value::Null}),
            json!({"id": 1}),
            json!({"id": "not-a-wamid"}),
            json!({"id": "wamid."}),
            json!({"id": "wamid.bad id"}),
        ] {
            let mut value = response.clone();
            value["messages"] = json!([message]);
            assert_eq!(
                parse_send_response(&value, "8613812345678"),
                Err(TransportError::Malformed)
            );
        }
        for messaging_product in [Value::Null, json!("other"), json!(1)] {
            let mut value = response.clone();
            value["messaging_product"] = messaging_product;
            assert_eq!(
                parse_send_response(&value, "8613812345678"),
                Err(TransportError::Malformed)
            );
        }
        assert_eq!(
            parse_send_response(&response, "8613812345679"),
            Err(TransportError::RecipientMismatch)
        );
    }

    #[test]
    fn ambiguous_transport_errors_preserve_unknown_delivery_outcome() {
        for error in [
            TransportError::Network,
            TransportError::ResponseTooLarge,
            TransportError::Unconfirmed,
        ] {
            assert!(matches!(
                emo_core::EmoError::from(error),
                emo_core::EmoError::DeliveryOutcomeUnknown
            ));
        }
        assert!(matches!(
            emo_core::EmoError::from(TransportError::NotAccepted),
            emo_core::EmoError::Channel(_)
        ));
    }

    #[test]
    fn unconfirmed_diagnostics_are_truthful_redacted_and_never_promise_retry() {
        let error = TransportError::Unconfirmed;
        let diagnostic = error.to_string();
        assert!(diagnostic.contains("acceptance unconfirmed"));
        assert!(diagnostic.contains("will not be automatically retried"));
        assert!(!diagnostic.contains("not accepted"));
        assert!(!diagnostic.contains("8613812345678"));
        assert!(!diagnostic.contains("SYNTHETIC_MESSAGE_ID"));
        assert!(!diagnostic.contains("synthetic-token-canary"));
        assert_eq!(
            TransportError::NotAccepted.to_string(),
            "WhatsApp send was not accepted (details redacted)"
        );
    }

    #[test]
    fn environment_proxy_variables_cannot_reroute_official_or_loopback_traffic() {
        const CHILD_FLAG: &str = "EMO_WHATSAPP_PROXY_REGRESSION_CHILD";
        if std::env::var_os(CHILD_FLAG).is_some() {
            return;
        }
        // Environment is process-global. Run the actual requests in an isolated
        // child so parallel tests cannot race proxy mutations.
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "transport::tests::environment_proxy_variables_cannot_reroute_official_or_loopback_traffic_child",
                "--nocapture",
            ])
            .env(CHILD_FLAG, "1")
            .env("HTTP_PROXY", "http://127.0.0.1:9")
            .env("HTTPS_PROXY", "http://127.0.0.1:9")
            .env("ALL_PROXY", "http://127.0.0.1:9")
            .env("http_proxy", "http://127.0.0.1:9")
            .env("https_proxy", "http://127.0.0.1:9")
            .env("all_proxy", "http://127.0.0.1:9")
            .env("NO_PROXY", "")
            .env("no_proxy", "")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "proxy regression child failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[tokio::test]
    async fn environment_proxy_variables_cannot_reroute_official_or_loopback_traffic_child() {
        if std::env::var_os("EMO_WHATSAPP_PROXY_REGRESSION_CHILD").is_none() {
            return;
        }
        let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_url = format!("http://{}", proxy.local_addr().unwrap());
        for name in [
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
            "http_proxy",
            "https_proxy",
            "all_proxy",
        ] {
            // Child-only mutation; the parent test never changes its environment.
            unsafe { std::env::set_var(name, &proxy_url) };
        }
        for name in ["NO_PROXY", "no_proxy"] {
            unsafe { std::env::set_var(name, "") };
        }

        let direct = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let direct_address = direct.local_addr().unwrap();
        let direct_accept = tokio::spawn(async move {
            let (stream, _) = direct.accept().await.unwrap();
            drop(stream);
        });
        let proxy_accept = tokio::spawn(async move { proxy.accept().await });
        let client = harden_client(
            reqwest::Client::builder()
                .resolve("graph.facebook.com", direct_address)
                // Exercise no_proxy's matcher-clearing behavior even when this
                // reqwest feature set lacks automatic system-proxy discovery.
                .proxy(reqwest::Proxy::all(&proxy_url).unwrap())
                .danger_accept_invalid_certs(true),
        )
        .build()
        .unwrap();
        // The direct loopback listener accepts and closes before TLS, so this
        // never contacts Meta and needs no certificate or live credentials.
        assert!(
            client
                .get("https://graph.facebook.com/v27.0/106540352242922/messages")
                .send()
                .await
                .is_err()
        );
        assert!(
            tokio::time::timeout(Duration::from_secs(5), direct_accept)
                .await
                .is_ok(),
            "official-origin request reached the ambient proxy"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(100), proxy_accept)
                .await
                .is_err(),
            "official-origin request reached the ambient proxy"
        );

        let (base_url, server) = mock_server(
            "200 OK",
            include_str!("../tests/fixtures/send_text_success.json"),
        )
        .await;
        let transport = HttpTransport::new_for_test(
            &base_url,
            Zeroizing::new("synthetic-token-canary".to_owned()),
        );
        assert_eq!(
            transport
                .send_text(
                    "106540352242922",
                    DEFAULT_GRAPH_VERSION,
                    "8613812345678",
                    "synthetic fixture body",
                )
                .await
                .unwrap(),
            "wamid.SYNTHETIC_MESSAGE_ID"
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn unknown_network_outcome_is_not_automatically_retried() {
        let listener = std::sync::Arc::new(TcpListener::bind("127.0.0.1:0").await.unwrap());
        let address = listener.local_addr().unwrap();
        let server_listener = listener.clone();
        let server = tokio::spawn(async move {
            let (mut stream, _) = server_listener.accept().await.unwrap();
            let mut request = [0; 1024];
            // Close without a response: the provider outcome is unknown. The
            // read amount is intentionally irrelevant to the regression.
            let _ = stream.read(&mut request).await;
        });
        let transport = HttpTransport::new_for_test(
            &format!("http://{address}"),
            Zeroizing::new("synthetic-token-canary".to_owned()),
        );
        assert_eq!(
            transport
                .send_text(
                    "106540352242922",
                    DEFAULT_GRAPH_VERSION,
                    "8613812345678",
                    "synthetic fixture body",
                )
                .await,
            Err(TransportError::Network)
        );
        server.await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(100), listener.accept())
                .await
                .is_err(),
            "an unknown send outcome was automatically retried"
        );
    }

    #[test]
    fn buc_retry_header_is_bounded_and_uses_minimum_regain_time() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            "x-business-use-case-usage",
            r#"{"999999999":[{"type":"whatsapp_business_account","estimated_time_to_regain_access":7}],"111111111":[{"type":"whatsapp_business_account","estimated_time_to_regain_access":3}]}"#
                .parse()
                .unwrap(),
        );
        assert_eq!(
            retry_after_from_headers(&headers),
            Some(Duration::from_secs(3 * 60))
        );

        headers.insert(reqwest::header::RETRY_AFTER, "11".parse().unwrap());
        assert_eq!(
            retry_after_from_headers(&headers),
            Some(Duration::from_secs(11))
        );

        let mut oversized = reqwest::header::HeaderMap::new();
        oversized.insert(
            "x-business-use-case-usage",
            "x".repeat(MAX_BUC_HEADER_BYTES + 1).parse().unwrap(),
        );
        assert_eq!(retry_after_from_headers(&oversized), None);
    }

    #[tokio::test]
    async fn successful_malformed_or_mismatched_responses_are_unknown() {
        for response_body in [
            "",
            "not-json",
            r#"{"messaging_product":"whatsapp","messages":[]}"#,
            r#"{"messaging_product":"whatsapp","contacts":[{"input":"8613812345679"}],"messages":[{"id":"wamid.SYNTHETIC_MESSAGE_ID"}]}"#,
        ] {
            let (base_url, server) = mock_server("200 OK", response_body).await;
            let transport = HttpTransport::new_for_test(
                &base_url,
                Zeroizing::new("synthetic-token-canary".to_owned()),
            );
            assert_eq!(
                transport
                    .send_text(
                        "106540352242922",
                        DEFAULT_GRAPH_VERSION,
                        "8613812345678",
                        "synthetic fixture body",
                    )
                    .await,
                Err(TransportError::Unconfirmed)
            );
            server.await.unwrap();
        }
    }

    #[test]
    fn fixtures_and_malformed_responses_fail_closed() {
        let response = parse_json_response(
            200,
            None,
            include_str!("../tests/fixtures/send_text_success.json").as_bytes(),
        )
        .unwrap();
        assert_eq!(
            parse_send_response(&response, "8613812345678").unwrap(),
            "wamid.SYNTHETIC_MESSAGE_ID"
        );
        assert!(!format!("{response:?}").contains("SYNTHETIC_MESSAGE_ID"));

        for body in [
            br#"{"messaging_product":"whatsapp","messages":[]}"#.as_slice(),
            br#"{"messaging_product":"other","messages":[{"id":"wamid.X"}]}"#.as_slice(),
            br#"{"messaging_product":"whatsapp","messages":[{"id":"not-a-wamid"}]}"#.as_slice(),
            br#"{"messaging_product":"whatsapp","message_status":"accepted","messages":[{"id":"wamid.X","message_status":"held_for_quality_assessment"}]}"#.as_slice(),
            br#"{"messaging_product":"whatsapp","message_status":"accepted","messages":[{"id":"wamid.X"}]}"#.as_slice(),
        ] {
            let response = parse_json_response(200, None, body).unwrap();
            assert!(parse_send_response(&response, "8613812345678").is_err());
        }
        assert_eq!(
            parse_json_response(200, None, &vec![b'x'; MAX_RESPONSE_BYTES + 1]).unwrap_err(),
            TransportError::ResponseTooLarge
        );
    }
}
