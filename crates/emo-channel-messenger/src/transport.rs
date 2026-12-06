use std::time::Duration;

use async_trait::async_trait;
use emo_core::{DEFAULT_MAX_MESSAGE_BYTES, EmoError};
use futures_util::StreamExt;
use reqwest::Url;
use serde_json::{Value, json};
use zeroize::{Zeroize, Zeroizing};

use crate::config::{API_BASE, MessengerConfig, validate_message_id, validate_numeric_id};

pub const MAX_RESPONSE_BYTES: usize = 64 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_RETRY_AFTER: Duration = Duration::from_secs(1);

/// Sanitized errors never contain response bodies, request URLs, credentials,
/// recipient identifiers, or underlying transport errors.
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
                    "Messenger rate limit; retry after {retry_after:?}"
                )
            }
            Self::Http { status } => write!(formatter, "Messenger HTTP status {status}"),
            Self::Api { code } => write!(formatter, "Messenger API error code {code}"),
            Self::Malformed => formatter.write_str("invalid Messenger API response"),
            Self::Network => formatter.write_str("Messenger transport error (details redacted)"),
        }
    }
}

impl std::error::Error for TransportError {}

impl From<TransportError> for EmoError {
    fn from(error: TransportError) -> Self {
        Self::Channel(error.to_string())
    }
}

/// Owned request bytes retained by reqwest; the backing buffer is overwritten
/// when the request body is released.
struct ZeroizingBytes(Zeroizing<Vec<u8>>);

impl AsRef<[u8]> for ZeroizingBytes {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

/// JSON storage whose strings and object keys are overwritten before drop.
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

#[async_trait]
pub trait MessengerTransport: Send + Sync {
    async fn send_text(
        &self,
        psid: &str,
        text: &str,
        reply_to: &str,
    ) -> Result<String, TransportError>;
}

pub struct HttpTransport {
    client: reqwest::Client,
    config: MessengerConfig,
    base_url: String,
}

impl HttpTransport {
    /// Building the client is local-only and performs no network I/O.
    pub fn new(config: MessengerConfig) -> Result<Self, EmoError> {
        Self::with_base_url(config, API_BASE)
    }

    fn with_base_url(config: MessengerConfig, base_url: &str) -> Result<Self, EmoError> {
        config.validate()?;
        let client = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .connect_timeout(CONNECT_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("emo-messenger/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|_| EmoError::Channel("cannot initialize Messenger HTTP client".into()))?;
        Ok(Self {
            client,
            config,
            base_url: base_url.to_owned(),
        })
    }

    /// Test-only loopback seam. Production has no endpoint override.
    #[cfg(test)]
    pub(crate) fn with_base_url_for_test(config: MessengerConfig, base_url: &str) -> Self {
        Self::with_base_url(config, base_url).expect("test HTTP client must initialize")
    }

    fn endpoint(&self) -> Result<Url, TransportError> {
        let mut url = Url::parse(&format!(
            "{}/{}/messages",
            self.base_url,
            self.config.page_id()
        ))
        .map_err(|_| TransportError::Network)?;
        url.query_pairs_mut()
            .append_pair("access_token", self.config.page_access_token());
        Ok(url)
    }

    async fn response_json(&self, body: Value) -> Result<ZeroizingJson, TransportError> {
        let body = ZeroizingJson(body);
        let bytes =
            Zeroizing::new(serde_json::to_vec(&*body).map_err(|_| TransportError::Malformed)?);
        let request =
            self.client
                .post(self.endpoint()?)
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(reqwest::Body::wrap_stream(futures_util::stream::once(
                    async move {
                        Ok::<_, std::io::Error>(bytes::Bytes::from_owner(ZeroizingBytes(bytes)))
                    },
                )))
                .send()
                .await
                .map_err(|_| TransportError::Network)?;
        let status = request.status().as_u16();
        let retry_after = retry_after_from_headers(request.headers());
        let bytes = read_limited(request).await?;
        parse_json_response(status, retry_after, &bytes)
    }
}

#[async_trait]
impl MessengerTransport for HttpTransport {
    async fn send_text(
        &self,
        psid: &str,
        text: &str,
        reply_to: &str,
    ) -> Result<String, TransportError> {
        validate_numeric_id(psid, "Messenger PSID").map_err(|_| TransportError::Malformed)?;
        validate_message_id(reply_to).map_err(|_| TransportError::Malformed)?;
        if text.is_empty() || text.len() > DEFAULT_MAX_MESSAGE_BYTES {
            return Err(TransportError::Malformed);
        }
        let body = send_text_body(psid, text, reply_to);
        let response = self.response_json(body).await?;
        parse_send_response(&response, psid)
    }
}

fn send_text_body(psid: &str, text: &str, reply_to: &str) -> Value {
    json!({
        "recipient": { "id": psid },
        "messaging_type": "RESPONSE",
        "notification_type": "REGULAR",
        "message": { "text": text },
        "reply_to": { "mid": reply_to }
    })
}

async fn read_limited(response: reqwest::Response) -> Result<Zeroizing<Vec<u8>>, TransportError> {
    let mut bytes = Zeroizing::new(Vec::new());
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| TransportError::Network)?;
        if bytes.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
            return Err(TransportError::Malformed);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn parse_json_response(
    status: u16,
    header_retry_after: Option<Duration>,
    body: &[u8],
) -> Result<ZeroizingJson, TransportError> {
    if body.len() > MAX_RESPONSE_BYTES {
        return Err(TransportError::Malformed);
    }
    let value = match serde_json::from_slice::<Value>(body) {
        Ok(value) => value,
        Err(_) => {
            return Err(if status == 429 {
                TransportError::RateLimited {
                    retry_after: header_retry_after.unwrap_or(DEFAULT_RETRY_AFTER),
                }
            } else if (200..300).contains(&status) {
                TransportError::Malformed
            } else {
                TransportError::Http { status }
            });
        }
    };
    let value = ZeroizingJson(value);
    if status == 429 {
        return Err(TransportError::RateLimited {
            retry_after: header_retry_after.unwrap_or(DEFAULT_RETRY_AFTER),
        });
    }
    if !(200..300).contains(&status) {
        if let Some(code) = value.pointer("/error/code").and_then(Value::as_i64) {
            if matches!(code, 613 | 80006) {
                return Err(TransportError::RateLimited {
                    retry_after: header_retry_after.unwrap_or(DEFAULT_RETRY_AFTER),
                });
            }
            return Err(TransportError::Api { code });
        }
        return Err(TransportError::Http { status });
    }
    Ok(value)
}

fn parse_send_response(
    value: &ZeroizingJson,
    expected_psid: &str,
) -> Result<String, TransportError> {
    let recipient = value
        .get("recipient_id")
        .and_then(Value::as_str)
        .ok_or(TransportError::Malformed)?;
    validate_numeric_id(recipient, "Messenger response recipient")
        .map_err(|_| TransportError::Malformed)?;
    if recipient != expected_psid {
        return Err(TransportError::Malformed);
    }
    let message_id = value
        .get("message_id")
        .and_then(Value::as_str)
        .ok_or(TransportError::Malformed)?;
    validate_message_id(message_id).map_err(|_| TransportError::Malformed)?;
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
    let raw = headers
        .get("x-business-use-case-usage")
        .and_then(|value| value.to_str().ok())?;
    let usage: Value = serde_json::from_str(raw).ok()?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ENV_PAGE_ACCESS_TOKEN;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn config() -> MessengerConfig {
        MessengerConfig::new("fixture-page-token", "123456789", "111222333", true).unwrap()
    }

    #[test]
    fn request_shape_and_response_validation_are_strict() {
        let body = send_text_body("111222333", "fixture text", "mid.123_abc");
        assert_eq!(body["recipient"]["id"], "111222333");
        assert_eq!(body["messaging_type"], "RESPONSE");
        assert_eq!(body["notification_type"], "REGULAR");
        assert_eq!(body["message"]["text"], "fixture text");
        assert_eq!(body["reply_to"]["mid"], "mid.123_abc");

        let success = ZeroizingJson(
            serde_json::from_str(include_str!("../tests/fixtures/send_text_success.json")).unwrap(),
        );
        assert_eq!(
            parse_send_response(&success, "111222333").unwrap(),
            "mid.fixture-success"
        );
        assert_eq!(
            parse_send_response(&success, "999"),
            Err(TransportError::Malformed)
        );
    }

    #[test]
    fn api_errors_are_sanitized_and_rate_limits_are_classified() {
        let error = parse_json_response(
            400,
            None,
            include_bytes!("../tests/fixtures/send_text_error.json"),
        )
        .unwrap_err();
        assert_eq!(error, TransportError::Api { code: 100 });
        assert!(!error.to_string().contains(ENV_PAGE_ACCESS_TOKEN));
        assert!(!error.to_string().contains("fixture-page-token"));
        assert!(!error.to_string().contains("fixture secret body"));

        let rate_limit = parse_json_response(
            400,
            None,
            include_bytes!("../tests/fixtures/send_text_rate_limit.json"),
        )
        .unwrap_err();
        assert_eq!(
            rate_limit,
            TransportError::RateLimited {
                retry_after: DEFAULT_RETRY_AFTER
            }
        );
        assert!(!rate_limit.to_string().contains("fixture secret body"));
    }

    #[test]
    fn buc_header_retry_uses_minutes_without_exposing_identifiers() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            "x-business-use-case-usage",
            r#"{"999999999":[{"type":"messenger","estimated_time_to_regain_access":7}]}"#
                .parse()
                .unwrap(),
        );
        assert_eq!(
            retry_after_from_headers(&headers),
            Some(Duration::from_secs(7 * 60))
        );
    }

    async fn mock_server(
        response_status: &'static str,
        response_body: String,
    ) -> (String, tokio::task::JoinHandle<String>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut buffer = [0_u8; 4096];
            let header_end = loop {
                let count = socket.read(&mut buffer).await.unwrap();
                assert_ne!(count, 0);
                request.extend_from_slice(&buffer[..count]);
                if let Some(index) = request.windows(4).position(|window| window == b"\r\n\r\n") {
                    break index + 4;
                }
            };
            let headers = String::from_utf8_lossy(&request[..header_end]);
            let content_length = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap())
                })
                .unwrap_or(0);
            while request.len() < header_end + content_length {
                let count = socket.read(&mut buffer).await.unwrap();
                assert_ne!(count, 0);
                request.extend_from_slice(&buffer[..count]);
            }
            let response = format!(
                "HTTP/1.1 {response_status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response_body}",
                response_body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
            String::from_utf8(request).unwrap()
        });
        (format!("http://{address}/v27.0"), server)
    }

    #[tokio::test]
    async fn loopback_mock_server_receives_official_request_shape() {
        let (base, server) = mock_server(
            "200 OK",
            include_str!("../tests/fixtures/send_text_success.json").into(),
        )
        .await;
        let transport = HttpTransport::with_base_url_for_test(config(), &base);
        let message_id = transport
            .send_text("111222333", "fixture text", "mid.123_abc")
            .await
            .unwrap();
        assert_eq!(message_id, "mid.fixture-success");
        let request = server.await.unwrap();
        assert!(
            request.starts_with("POST /v27.0/123456789/messages?access_token=fixture-page-token ")
        );
        assert!(
            request
                .to_ascii_lowercase()
                .contains("content-type: application/json")
        );
        let body = request.split_once("\r\n\r\n").unwrap().1;
        let body: Value = serde_json::from_str(body).unwrap();
        assert_eq!(body["recipient"]["id"], "111222333");
        assert_eq!(body["messaging_type"], "RESPONSE");
        assert_eq!(body["notification_type"], "REGULAR");
        assert_eq!(body["message"]["text"], "fixture text");
        assert_eq!(body["reply_to"]["mid"], "mid.123_abc");
    }

    #[tokio::test]
    async fn mismatched_recipient_and_malformed_response_fail_closed() {
        for fixture in [
            include_str!("../tests/fixtures/send_text_mismatched_recipient.json"),
            include_str!("../tests/fixtures/send_text_missing_message_id.json"),
        ] {
            let (base, server) = mock_server("200 OK", fixture.into()).await;
            let transport = HttpTransport::with_base_url_for_test(config(), &base);
            assert_eq!(
                transport
                    .send_text("111222333", "fixture text", "mid.123_abc")
                    .await,
                Err(TransportError::Malformed)
            );
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn oversized_response_is_rejected() {
        let (base, server) = mock_server("200 OK", "x".repeat(MAX_RESPONSE_BYTES + 1)).await;
        let transport = HttpTransport::with_base_url_for_test(config(), &base);
        assert_eq!(
            transport
                .send_text("111222333", "fixture text", "mid.123_abc")
                .await,
            Err(TransportError::Malformed)
        );
        server.await.unwrap();
    }
}
