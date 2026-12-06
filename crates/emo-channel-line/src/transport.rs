use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use zeroize::Zeroize;

use emo_core::SecretBytes;

pub const API_BASE: &str = "https://api.line.me";
pub const PUSH_PATH: &str = "/v2/bot/message/push";
pub const REPLY_PATH: &str = "/v2/bot/message/reply";
pub const MAX_TEXT_UTF16_UNITS: usize = 5_000;
pub const MAX_RESPONSE_BYTES: usize = 64 * 1024;
pub const HTTP_REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_TARGET_BYTES: usize = 129;
const MAX_REPLY_TOKEN_BYTES: usize = 4_096;

/// Content-free transport failures. Response bodies, URLs, targets, tokens and
/// message text never appear in these errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransportError {
    InvalidTarget,
    InvalidReplyToken,
    InvalidText,
    Credentials,
    RateLimited { retry_after: Duration },
    Permission,
    InvalidRequest,
    Http { status: u16 },
    Malformed,
    ResponseTooLarge,
    Network,
    OutcomeUnknown,
}

impl std::fmt::Display for TransportError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidTarget => formatter.write_str("invalid LINE push target"),
            Self::InvalidReplyToken => formatter.write_str("invalid LINE reply token"),
            Self::InvalidText => formatter.write_str("invalid LINE text message"),
            Self::Credentials => formatter.write_str("LINE channel access token is invalid"),
            Self::RateLimited { retry_after } => {
                write!(formatter, "LINE rate limited; retry after {retry_after:?}")
            }
            Self::Permission => formatter.write_str("LINE permission denied"),
            Self::InvalidRequest => formatter.write_str("LINE rejected the request"),
            Self::Http { status } => write!(formatter, "LINE HTTP status {status}"),
            Self::Malformed => formatter.write_str("invalid LINE API response"),
            Self::ResponseTooLarge => {
                formatter.write_str("LINE response exceeds the 64 KiB safety limit")
            }
            Self::Network => formatter.write_str("LINE transport error (details redacted)"),
            Self::OutcomeUnknown => formatter.write_str(
                "LINE delivery outcome is unknown; do not retry or reapprove automatically",
            ),
        }
    }
}

impl std::error::Error for TransportError {}

impl From<TransportError> for emo_core::EmoError {
    fn from(error: TransportError) -> Self {
        match error {
            TransportError::OutcomeUnknown => Self::DeliveryOutcomeUnknown,
            error => Self::Channel(error.to_string()),
        }
    }
}

fn harden_client(builder: reqwest::ClientBuilder) -> reqwest::ClientBuilder {
    // Bearer credentials and message bodies must never be rerouted by ambient
    // proxy configuration, including for hermetic loopback transports.
    builder.no_proxy()
}

/// A push request. `to` is the raw LINE `userId`, `groupId`, or `roomId`.
pub struct PushRequest {
    pub to: String,
    pub text: SecretBytes,
}

/// A reply request. Reply tokens are short-lived and single-use; this low-level
/// client does not infer or manufacture them.
pub struct ReplyRequest {
    pub reply_token: String,
    pub text: SecretBytes,
}

#[async_trait]
pub trait LineTransport: Send + Sync {
    async fn push(
        &self,
        access_token: &SecretBytes,
        request: PushRequest,
    ) -> Result<String, TransportError>;

    async fn reply(
        &self,
        access_token: &SecretBytes,
        request: ReplyRequest,
    ) -> Result<String, TransportError>;
}

pub struct HttpTransport {
    client: reqwest::Client,
    base_url: String,
}

impl HttpTransport {
    /// Construct the client pinned to the official LINE API host.
    ///
    /// This performs no network I/O and exposes no endpoint override. The daemon
    /// uses only push; reply remains unavailable without a verified token source.
    pub fn official() -> Result<Self, TransportError> {
        Self::with_base_url(API_BASE)
    }

    /// Construct a client for a hermetic loopback mock server.
    ///
    /// This is compiled only for the LINE crate's own tests or dependents that
    /// explicitly enable `test-transport`; production has no endpoint override.
    #[cfg(any(test, feature = "test-transport"))]
    pub fn for_test(base_url: &str) -> Result<Self, TransportError> {
        Self::with_base_url(base_url)
    }

    fn with_base_url(base_url: &str) -> Result<Self, TransportError> {
        Self::with_timeouts(base_url, HTTP_REQUEST_TIMEOUT, CONNECT_TIMEOUT)
    }

    fn with_timeouts(
        base_url: &str,
        request_timeout: Duration,
        connect_timeout: Duration,
    ) -> Result<Self, TransportError> {
        let client = harden_client(reqwest::Client::builder())
            .timeout(request_timeout)
            .connect_timeout(connect_timeout)
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("emo-line/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|_| TransportError::Network)?;
        Ok(Self {
            client,
            base_url: base_url.to_owned(),
        })
    }

    async fn execute(
        &self,
        path: &str,
        access_token: &SecretBytes,
        body: Value,
    ) -> Result<String, TransportError> {
        let token = std::str::from_utf8(access_token.as_bytes())
            .map_err(|_| TransportError::Credentials)?;
        if token.is_empty()
            || token.len() > MAX_REPLY_TOKEN_BYTES
            || !token.bytes().all(|byte| (0x21..=0x7e).contains(&byte))
        {
            return Err(TransportError::Credentials);
        }
        let mut body = ZeroizingJson(body);
        let serialized = zeroize::Zeroizing::new(
            serde_json::to_string(&body.0).map_err(|_| TransportError::InvalidText)?,
        );
        body.zeroize();
        let response = self
            .client
            .post(format!("{}{path}", self.base_url))
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(reqwest::header::ACCEPT, "application/json")
            .bearer_auth(token)
            .body(serialized.as_bytes().to_vec())
            .send()
            .await
            .map_err(|error| {
                if error.is_connect() {
                    TransportError::Network
                } else {
                    TransportError::OutcomeUnknown
                }
            })?;
        let status = response.status().as_u16();
        if status == 429 {
            let retry_after = response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.parse::<u64>().ok())
                .filter(|seconds| *seconds <= 3_600)
                .map(Duration::from_secs)
                .unwrap_or(Duration::from_secs(1));
            return Err(TransportError::RateLimited { retry_after });
        }
        if status == 401 {
            return Err(TransportError::Credentials);
        }
        if status == 403 {
            return Err(TransportError::Permission);
        }
        if status == 400 || status == 413 {
            return Err(TransportError::InvalidRequest);
        }
        if status == 404 {
            return Err(TransportError::Http { status });
        }
        if status != 200 {
            // Once the server has answered, a non-contract status cannot prove
            // that the push was not accepted. In particular, gateway and
            // backend 5xx responses may be returned after downstream success.
            // Fail closed as an unknown outcome instead of inviting a resend.
            return Err(TransportError::OutcomeUnknown);
        }
        let bytes = read_limited(response).await.map_err(|error| match error {
            TransportError::ResponseTooLarge => TransportError::OutcomeUnknown,
            error => error,
        })?;
        parse_sent_message(&bytes).map_err(|error| match error {
            TransportError::Malformed | TransportError::ResponseTooLarge => {
                TransportError::OutcomeUnknown
            }
            error => error,
        })
    }
}

#[async_trait]
impl LineTransport for HttpTransport {
    async fn push(
        &self,
        access_token: &SecretBytes,
        request: PushRequest,
    ) -> Result<String, TransportError> {
        if !valid_raw_target(&request.to) {
            return Err(TransportError::InvalidTarget);
        }
        let text = validate_text(&request.text)?;
        let body = json!({
            "to": request.to,
            "messages": [{ "type": "text", "text": text }]
        });
        self.execute(PUSH_PATH, access_token, body).await
    }

    async fn reply(
        &self,
        access_token: &SecretBytes,
        request: ReplyRequest,
    ) -> Result<String, TransportError> {
        if !valid_reply_token(&request.reply_token) {
            return Err(TransportError::InvalidReplyToken);
        }
        let text = validate_text(&request.text)?;
        let body = json!({
            "replyToken": request.reply_token,
            "messages": [{ "type": "text", "text": text }]
        });
        self.execute(REPLY_PATH, access_token, body).await
    }
}

pub(crate) fn valid_raw_target(target: &str) -> bool {
    let Some((&prefix, id)) = target.as_bytes().split_first() else {
        return false;
    };
    if !matches!(prefix, b'U' | b'C' | b'R') {
        return false;
    }
    target.len() <= MAX_TARGET_BYTES
        && !id.is_empty()
        && id
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(*byte, b'_' | b'-'))
}

fn valid_reply_token(token: &str) -> bool {
    !token.is_empty()
        && token.len() <= MAX_REPLY_TOKEN_BYTES
        && token.bytes().all(|byte| (0x21..=0x7e).contains(&byte))
}

pub(crate) fn validate_text(text: &SecretBytes) -> Result<&str, TransportError> {
    let text = std::str::from_utf8(text.as_bytes()).map_err(|_| TransportError::InvalidText)?;
    if text.is_empty() || text.encode_utf16().count() > MAX_TEXT_UTF16_UNITS {
        return Err(TransportError::InvalidText);
    }
    Ok(text)
}

async fn read_limited(
    response: reqwest::Response,
) -> Result<zeroize::Zeroizing<Vec<u8>>, TransportError> {
    use futures_util::StreamExt;
    let mut stream = response.bytes_stream();
    let mut bytes = zeroize::Zeroizing::new(Vec::new());
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| TransportError::OutcomeUnknown)?;
        if bytes.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
            return Err(TransportError::ResponseTooLarge);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn parse_sent_message(body: &[u8]) -> Result<String, TransportError> {
    if body.len() > MAX_RESPONSE_BYTES {
        return Err(TransportError::ResponseTooLarge);
    }
    let value: Value = serde_json::from_slice(body).map_err(|_| TransportError::Malformed)?;
    let mut value = ZeroizingJson(value);
    let messages = value
        .get_mut("sentMessages")
        .and_then(Value::as_array_mut)
        .filter(|messages| (1..=5).contains(&messages.len()))
        .ok_or(TransportError::Malformed)?;
    let id = match messages[0].get("id") {
        Some(Value::String(id))
            if !id.is_empty()
                && id.len() <= 20
                && id.bytes().all(|byte| byte.is_ascii_digit())
                && id.bytes().any(|byte| byte != b'0') =>
        {
            id.clone()
        }
        Some(Value::Number(number)) => number
            .as_u64()
            .filter(|id| *id > 0)
            .map(|id| id.to_string())
            .ok_or(TransportError::Malformed)?,
        _ => return Err(TransportError::Malformed),
    };
    Ok(id)
}

struct ZeroizingJson(Value);

impl ZeroizingJson {
    fn zeroize(&mut self) {
        zeroize_json(&mut self.0);
    }
}

impl std::ops::Deref for ZeroizingJson {
    type Target = Value;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for ZeroizingJson {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl Drop for ZeroizingJson {
    fn drop(&mut self) {
        self.zeroize();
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

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::io;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    use super::*;

    #[derive(Debug)]
    struct CapturedRequest {
        start_line: String,
        headers: BTreeMap<String, String>,
        body: String,
    }

    async fn serve_once(
        status: &str,
        response_body: String,
    ) -> (String, tokio::task::JoinHandle<CapturedRequest>) {
        let response = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response_body}",
            response_body.len()
        );
        serve_raw_once(response).await
    }

    async fn serve_raw_once(
        response: String,
    ) -> (String, tokio::task::JoinHandle<CapturedRequest>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let request = read_request(&mut stream).await.unwrap();
            stream.write_all(response.as_bytes()).await.unwrap();
            stream.shutdown().await.unwrap();
            request
        });
        (format!("http://{address}"), task)
    }

    async fn serve_delayed_once(
        delay: Duration,
    ) -> (String, tokio::task::JoinHandle<CapturedRequest>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let request = read_request(&mut stream).await.unwrap();
            tokio::time::sleep(delay).await;
            let response_body = r#"{"sentMessages":[{"id":42}]}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response_body}",
                response_body.len()
            );
            let _ = stream.write_all(response.as_bytes()).await;
            let _ = stream.shutdown().await;
            request
        });
        (format!("http://{address}"), task)
    }

    async fn read_request(stream: &mut TcpStream) -> io::Result<CapturedRequest> {
        let mut bytes = Vec::new();
        let mut chunk = [0_u8; 1_024];
        let header_end = loop {
            let count = stream.read(&mut chunk).await?;
            if count == 0 {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "headers"));
            }
            bytes.extend_from_slice(&chunk[..count]);
            if let Some(position) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
                break position + 4;
            }
            if bytes.len() > 16 * 1024 {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "headers"));
            }
        };
        let header_text = std::str::from_utf8(&bytes[..header_end]).unwrap();
        let mut lines = header_text.split("\r\n");
        let start_line = lines.next().unwrap().to_owned();
        let mut headers = BTreeMap::new();
        for line in lines.filter(|line| !line.is_empty()) {
            let (name, value) = line.split_once(':').unwrap();
            headers.insert(name.to_ascii_lowercase(), value.trim().to_owned());
        }
        let content_length = headers
            .get("content-length")
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or_default();
        while bytes.len() < header_end + content_length {
            let count = stream.read(&mut chunk).await?;
            if count == 0 {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "body"));
            }
            bytes.extend_from_slice(&chunk[..count]);
        }
        let body =
            String::from_utf8(bytes[header_end..header_end + content_length].to_vec()).unwrap();
        Ok(CapturedRequest {
            start_line,
            headers,
            body,
        })
    }

    fn token() -> SecretBytes {
        SecretBytes::from_text("synthetic-token")
    }

    #[tokio::test]
    async fn environment_proxy_variables_cannot_reroute_official_or_loopback_traffic() {
        const CHILD_FLAG: &str = "EMO_LINE_PROXY_REGRESSION_CHILD";
        const PROXY_URL_ENV: &str = "EMO_LINE_PROXY_REGRESSION_URL";
        if std::env::var_os(CHILD_FLAG).is_some() {
            return;
        }
        // Environment is process-global. Run the actual requests in an isolated
        // child so parallel tests cannot race proxy configuration.
        let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_url = format!("http://{}", proxy.local_addr().unwrap());
        let proxy_accept = tokio::spawn(async move { proxy.accept().await });
        let output = tokio::task::spawn_blocking(move || {
            std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "transport::tests::environment_proxy_variables_cannot_reroute_official_or_loopback_traffic_child",
                    "--nocapture",
                ])
                .env(CHILD_FLAG, "1")
                .env(PROXY_URL_ENV, &proxy_url)
                .env("HTTP_PROXY", &proxy_url)
                .env("HTTPS_PROXY", &proxy_url)
                .env("ALL_PROXY", &proxy_url)
                .env("http_proxy", &proxy_url)
                .env("https_proxy", &proxy_url)
                .env("all_proxy", &proxy_url)
                .env("NO_PROXY", "")
                .env("no_proxy", "")
                .output()
                .unwrap()
        })
        .await
        .unwrap();
        assert!(
            output.status.success(),
            "proxy regression child failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(100), proxy_accept)
                .await
                .is_err(),
            "official-origin request reached the ambient proxy"
        );
    }

    #[tokio::test]
    async fn environment_proxy_variables_cannot_reroute_official_or_loopback_traffic_child() {
        const CHILD_FLAG: &str = "EMO_LINE_PROXY_REGRESSION_CHILD";
        const PROXY_URL_ENV: &str = "EMO_LINE_PROXY_REGRESSION_URL";
        if std::env::var_os(CHILD_FLAG).is_none() {
            return;
        }
        let proxy_url = std::env::var(PROXY_URL_ENV).unwrap();
        let direct = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let direct_address = direct.local_addr().unwrap();
        let direct_accept = tokio::spawn(async move {
            let (stream, _) = direct.accept().await.unwrap();
            drop(stream);
        });
        // Inject a matcher before hardening so this exercises no_proxy's
        // clearing behavior even without automatic system-proxy discovery.
        let client = harden_client(
            reqwest::Client::builder()
                .resolve("api.line.me", direct_address)
                .proxy(reqwest::Proxy::all(proxy_url.as_str()).unwrap())
                .danger_accept_invalid_certs(true)
                .timeout(Duration::from_secs(2)),
        )
        .build()
        .unwrap();
        // The direct listener accepts and closes before TLS, so this never
        // contacts LINE and needs no certificate or live credentials.
        assert!(
            client
                .post(format!("{API_BASE}{PUSH_PATH}"))
                .send()
                .await
                .is_err()
        );
        assert!(
            matches!(
                tokio::time::timeout(Duration::from_secs(5), direct_accept).await,
                Ok(Ok(_))
            ),
            "official-origin request did not reach the direct resolver"
        );

        let (base_url, server) =
            serve_once("200 OK", r#"{"sentMessages":[{"id":42}]}"#.into()).await;
        let transport = HttpTransport::with_base_url(&base_url).unwrap();
        assert_eq!(
            transport
                .push(
                    &token(),
                    PushRequest {
                        to: "U123".into(),
                        text: SecretBytes::from_text("fixture-proxy-canary"),
                    },
                )
                .await
                .unwrap(),
            "42"
        );
        let request = server.await.unwrap();
        assert_eq!(request.start_line, "POST /v2/bot/message/push HTTP/1.1");
        assert!(request.body.contains("fixture-proxy-canary"));
    }

    #[tokio::test]
    async fn push_uses_official_path_headers_and_json() {
        let (base, server) = serve_once(
            "200 OK",
            r#"{"sentMessages":[{"id":42,"quoteToken":"ignored"}]}"#.into(),
        )
        .await;
        let transport = HttpTransport::with_base_url(&base).unwrap();
        let id = transport
            .push(
                &token(),
                PushRequest {
                    to: "U123".into(),
                    text: SecretBytes::from_text("fixture-canary"),
                },
            )
            .await
            .unwrap();
        assert_eq!(id, "42");
        let request = server.await.unwrap();
        assert_eq!(request.start_line, "POST /v2/bot/message/push HTTP/1.1");
        assert_eq!(request.headers["authorization"], "Bearer synthetic-token");
        assert_eq!(request.headers["content-type"], "application/json");
        let body: Value = serde_json::from_str(&request.body).unwrap();
        assert_eq!(body["to"], "U123");
        assert_eq!(body["messages"][0]["type"], "text");
        assert_eq!(body["messages"][0]["text"], "fixture-canary");
    }

    #[tokio::test]
    async fn reply_uses_the_official_reply_shape() {
        let (base, server) = serve_once("200 OK", r#"{"sentMessages":[{"id":"43"}]}"#.into()).await;
        let transport = HttpTransport::with_base_url(&base).unwrap();
        let id = transport
            .reply(
                &token(),
                ReplyRequest {
                    reply_token: "synthetic-reply-token".into(),
                    text: SecretBytes::from_text("reply-canary"),
                },
            )
            .await
            .unwrap();
        assert_eq!(id, "43");
        let request = server.await.unwrap();
        assert_eq!(request.start_line, "POST /v2/bot/message/reply HTTP/1.1");
        let body: Value = serde_json::from_str(&request.body).unwrap();
        assert_eq!(body["replyToken"], "synthetic-reply-token");
        assert_eq!(body["messages"][0]["text"], "reply-canary");
    }

    #[tokio::test]
    async fn http_errors_and_response_bodies_are_redacted() {
        for (status, expected) in [
            ("400 Bad Request", TransportError::InvalidRequest),
            ("401 Unauthorized", TransportError::Credentials),
            ("403 Forbidden", TransportError::Permission),
            ("404 Not Found", TransportError::Http { status: 404 }),
            ("413 Payload Too Large", TransportError::InvalidRequest),
            (
                "429 Too Many Requests",
                TransportError::RateLimited {
                    retry_after: Duration::from_secs(1),
                },
            ),
        ] {
            let (base, server) = serve_once(status, "response-canary".into()).await;
            let transport = HttpTransport::with_base_url(&base).unwrap();
            let error = transport
                .push(
                    &token(),
                    PushRequest {
                        to: "U123".into(),
                        text: SecretBytes::from_text("request-canary"),
                    },
                )
                .await
                .unwrap_err();
            assert_eq!(error, expected);
            assert!(!error.to_string().contains("canary"));
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn ambiguous_http_statuses_have_unknown_outcome() {
        for status in [
            "201 Created",
            "202 Accepted",
            "302 Found",
            "408 Request Timeout",
            "409 Conflict",
            "425 Too Early",
            "500 Internal Server Error",
            "502 Bad Gateway",
            "503 Service Unavailable",
            "504 Gateway Timeout",
        ] {
            let (base, server) = serve_once(status, "response-canary".into()).await;
            let transport = HttpTransport::with_base_url(&base).unwrap();
            let error = transport
                .push(
                    &token(),
                    PushRequest {
                        to: "U123".into(),
                        text: SecretBytes::from_text("request-canary"),
                    },
                )
                .await
                .unwrap_err();
            assert_eq!(error, TransportError::OutcomeUnknown, "status {status}");
            assert!(!error.to_string().contains("canary"));
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn unproven_success_responses_have_unknown_outcome() {
        for response_body in [
            "x".repeat(MAX_RESPONSE_BYTES + 1),
            r#"{"sentMessages":[]}"#.into(),
        ] {
            let (base, server) = serve_once("200 OK", response_body).await;
            let transport = HttpTransport::with_base_url(&base).unwrap();
            let error = transport
                .push(
                    &token(),
                    PushRequest {
                        to: "U123".into(),
                        text: SecretBytes::from_text("fixture"),
                    },
                )
                .await
                .unwrap_err();
            assert_eq!(error, TransportError::OutcomeUnknown);
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn delayed_success_response_has_unknown_outcome_after_one_post() {
        let (base, server) = serve_delayed_once(Duration::from_millis(300)).await;
        let transport =
            HttpTransport::with_timeouts(&base, Duration::from_millis(100), Duration::from_secs(1))
                .unwrap();
        let error = transport
            .push(
                &token(),
                PushRequest {
                    to: "U123".into(),
                    text: SecretBytes::from_text("fixture"),
                },
            )
            .await
            .unwrap_err();
        assert_eq!(error, TransportError::OutcomeUnknown);
        let request = server.await.unwrap();
        assert_eq!(request.start_line, "POST /v2/bot/message/push HTTP/1.1");
    }

    #[tokio::test]
    async fn truncated_success_response_has_unknown_outcome_after_one_post() {
        let (base, server) = serve_raw_once(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 100\r\nConnection: close\r\n\r\n{\"sentMessages\":"
                .into(),
        )
        .await;
        let transport = HttpTransport::with_base_url(&base).unwrap();
        let error = transport
            .push(
                &token(),
                PushRequest {
                    to: "U123".into(),
                    text: SecretBytes::from_text("fixture"),
                },
            )
            .await
            .unwrap_err();
        assert_eq!(error, TransportError::OutcomeUnknown);
        let request = server.await.unwrap();
        assert_eq!(request.start_line, "POST /v2/bot/message/push HTTP/1.1");
    }

    #[tokio::test]
    async fn connection_failure_remains_a_pre_submission_network_error() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let transport = HttpTransport::with_timeouts(
            &format!("http://{address}"),
            Duration::from_secs(1),
            Duration::from_secs(1),
        )
        .unwrap();
        let error = transport
            .push(
                &token(),
                PushRequest {
                    to: "U123".into(),
                    text: SecretBytes::from_text("fixture"),
                },
            )
            .await
            .unwrap_err();
        assert_eq!(error, TransportError::Network);
    }

    #[test]
    fn unknown_outcome_converts_to_the_typed_core_error() {
        let error: emo_core::EmoError = TransportError::OutcomeUnknown.into();
        assert!(matches!(error, emo_core::EmoError::DeliveryOutcomeUnknown));
    }

    #[test]
    fn targets_reply_tokens_and_text_are_bounded() {
        assert!(valid_raw_target("U123"));
        assert!(valid_raw_target("C123"));
        assert!(valid_raw_target("R123"));
        for target in ["", "U", "X123", "U123:extra", "U 123"] {
            assert!(!valid_raw_target(target));
        }
        assert!(valid_reply_token("abc-123_ABC"));
        assert!(!valid_reply_token(""));
        assert!(!valid_reply_token("token with spaces"));
        assert_eq!(
            validate_text(&SecretBytes::from_text("x".repeat(5_000)))
                .unwrap()
                .len(),
            5_000
        );
        assert!(validate_text(&SecretBytes::from_text("x".repeat(5_001))).is_err());
        assert!(
            validate_text(&SecretBytes::from_text("😀".repeat(2_500)))
                .unwrap()
                .encode_utf16()
                .count()
                == 5_000
        );
        assert!(validate_text(&SecretBytes::from_text("😀".repeat(2_501))).is_err());
        assert!(validate_text(&SecretBytes::new(vec![0xff])).is_err());
    }

    #[test]
    fn sent_message_references_accept_official_strings_and_numbers() {
        assert_eq!(
            parse_sent_message(br#"{"sentMessages":[{"id":"42"}]}"#).unwrap(),
            "42"
        );
        assert_eq!(
            parse_sent_message(br#"{"sentMessages":[{"id":42}]}"#).unwrap(),
            "42"
        );
        for body in [
            br#"{"sentMessages":[{"id":""}]}"#.as_slice(),
            br#"{"sentMessages":[{"id":"0"}]}"#.as_slice(),
            br#"{"sentMessages":[{"id":"000"}]}"#.as_slice(),
            br#"{"sentMessages":[{"id":"not-a-reference"}]}"#.as_slice(),
            br#"{"sentMessages":[{"id":0}]}"#.as_slice(),
            br#"{"sentMessages":[{"id":-1}]}"#.as_slice(),
        ] {
            assert_eq!(
                parse_sent_message(body),
                Err(TransportError::Malformed),
                "accepted {}",
                String::from_utf8_lossy(body)
            );
        }
    }
}
