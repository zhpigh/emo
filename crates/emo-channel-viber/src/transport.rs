use std::time::Duration;

use async_trait::async_trait;
use emo_core::EmoError;
use futures_util::StreamExt;
use serde_json::{Value, json};

use crate::config::{API_BASE, ViberConfig};

pub const MAX_RESPONSE_BYTES: usize = 256 * 1024;
pub const MAX_REQUEST_BYTES: usize = 30_000;
pub const MAX_TEXT_CHARS: usize = 7_000;
const REQUEST_TIMEOUT_SECONDS: u64 = 20;

/// Only status codes and categories are retained. Viber response messages and
/// transport errors can contain untrusted server text, so they are discarded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransportError {
    Http { status: u16 },
    Api { code: i64 },
    RequestTooLarge { max_bytes: usize },
    Malformed,
    Network,
}

impl std::fmt::Display for TransportError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Http { status } => write!(formatter, "Viber HTTP status {status}"),
            Self::Api { code } => write!(formatter, "Viber API error code {code}"),
            Self::RequestTooLarge { max_bytes } => {
                write!(
                    formatter,
                    "Viber request exceeds {max_bytes} bytes; shorten the text"
                )
            }
            Self::Malformed => formatter.write_str("invalid Viber API response"),
            Self::Network => formatter.write_str("Viber transport error (details redacted)"),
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
pub trait ViberTransport: Send + Sync {
    /// Readiness only; this does not register a webhook or start receive.
    async fn account_info(&self) -> Result<(), TransportError>;

    async fn send_text(
        &self,
        receiver: &str,
        sender_name: &str,
        text: &str,
    ) -> Result<String, TransportError>;
}

pub(crate) struct HttpTransport {
    client: reqwest::Client,
    config: ViberConfig,
    api_base: String,
}

impl HttpTransport {
    /// Building the client is local-only. Readiness starts in `connect`, after
    /// the daemon has acquired its exclusive per-home lock.
    pub fn new(config: ViberConfig) -> Result<Self, EmoError> {
        Self::with_base_url(config, API_BASE)
    }

    fn with_base_url(config: ViberConfig, api_base: &str) -> Result<Self, EmoError> {
        config.validate()?;
        let base = reqwest::Url::parse(api_base)
            .ok()
            .filter(|url| {
                matches!(url.scheme(), "https" | "http")
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.query().is_none()
                    && url.fragment().is_none()
                    && url.path().ends_with("/pa")
            })
            .ok_or_else(|| EmoError::Channel("invalid Viber API base".into()))?;
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(REQUEST_TIMEOUT_SECONDS))
            .connect_timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("emo-viber/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|_| EmoError::Channel("cannot initialize Viber HTTP client".into()))?;
        Ok(Self {
            client,
            config,
            api_base: base.to_string(),
        })
    }

    async fn request(&self, method: &str, body: Value) -> Result<Value, TransportError> {
        let endpoint = format!("{}/{method}", self.api_base.trim_end_matches('/'));
        let token = reqwest::header::HeaderValue::from_str(self.config.token())
            .map_err(|_| TransportError::Malformed)?;
        let response = self
            .client
            .post(endpoint)
            .header("X-Viber-Auth-Token", token)
            .header("Content-Type", "application/json")
            .json(&body)
            .send()
            .await
            .map_err(|_| TransportError::Network)?;
        let status = response.status().as_u16();
        let mut bytes = Vec::new();
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|_| TransportError::Network)?;
            if bytes.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
                return Err(TransportError::Malformed);
            }
            bytes.extend_from_slice(&chunk);
        }
        parse_api_response(status, &bytes)
    }
}

#[async_trait]
impl ViberTransport for HttpTransport {
    async fn account_info(&self) -> Result<(), TransportError> {
        let response = self.request("get_account_info", json!({})).await?;
        response
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| {
                !id.is_empty() && id.len() <= 256 && id.bytes().all(|b| b.is_ascii_graphic())
            })
            .ok_or(TransportError::Malformed)?;
        Ok(())
    }

    async fn send_text(
        &self,
        receiver: &str,
        sender_name: &str,
        text: &str,
    ) -> Result<String, TransportError> {
        crate::config::validate_receiver(receiver).map_err(|_| TransportError::Malformed)?;
        crate::config::validate_sender_name(sender_name).map_err(|_| TransportError::Malformed)?;
        if text.is_empty() || text.chars().count() > MAX_TEXT_CHARS {
            return Err(TransportError::Malformed);
        }
        let body = send_text_body(receiver, sender_name, text);
        let encoded = serde_json::to_vec(&body).map_err(|_| TransportError::Malformed)?;
        if encoded.len() > MAX_REQUEST_BYTES {
            return Err(TransportError::RequestTooLarge {
                max_bytes: MAX_REQUEST_BYTES,
            });
        }
        let response = self.request("send_message", body).await?;
        response
            .get("message_token")
            .and_then(Value::as_i64)
            .filter(|token| *token > 0)
            .map(|token| token.to_string())
            .ok_or(TransportError::Malformed)
    }
}

pub fn send_text_body(receiver: &str, sender_name: &str, text: &str) -> Value {
    json!({
        "receiver": receiver,
        "sender": { "name": sender_name },
        "type": "text",
        "text": text,
    })
}

pub fn parse_api_response(status: u16, body: &[u8]) -> Result<Value, TransportError> {
    if body.len() > MAX_RESPONSE_BYTES {
        return Err(TransportError::Malformed);
    }
    let value: Value = serde_json::from_slice(body).map_err(|_| match status {
        200..=299 => TransportError::Malformed,
        _ => TransportError::Http { status },
    })?;
    let code = value.get("status").and_then(Value::as_i64);
    match code {
        Some(0) => {
            if (200..300).contains(&status) {
                Ok(value)
            } else {
                Err(TransportError::Http { status })
            }
        }
        Some(code) => Err(TransportError::Api { code }),
        _ if (200..300).contains(&status) => Err(TransportError::Malformed),
        _ => Err(TransportError::Http { status }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::parse_user_target;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    fn config() -> ViberConfig {
        ViberConfig::new("test-secret-token", "emo", vec!["receiver123=".into()])
    }

    async fn read_mock_request(socket: &mut TcpStream) -> (String, String, Vec<u8>) {
        let mut request = Vec::new();
        let mut chunk = [0_u8; 4096];
        let header_end = loop {
            let count = socket.read(&mut chunk).await.unwrap();
            assert_ne!(count, 0);
            request.extend_from_slice(&chunk[..count]);
            if let Some(index) = request.windows(4).position(|bytes| bytes == b"\r\n\r\n") {
                break index + 4;
            }
        };
        let headers = String::from_utf8(request[..header_end].to_vec()).unwrap();
        let content_length = headers
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().unwrap())
            })
            .unwrap_or(0);
        while request.len() < header_end + content_length {
            let count = socket.read(&mut chunk).await.unwrap();
            assert_ne!(count, 0);
            request.extend_from_slice(&chunk[..count]);
        }
        let request_line = headers.lines().next().unwrap().to_owned();
        let body = request[header_end..header_end + content_length].to_vec();
        (request_line, headers.to_ascii_lowercase(), body)
    }

    // Keep the mock independent from request assertions and return its address.
    async fn mock(
        response: Vec<u8>,
    ) -> (String, tokio::task::JoinHandle<(String, String, Vec<u8>)>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let request = read_mock_request(&mut socket).await;
            let response_headers = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                response.len()
            );
            socket.write_all(response_headers.as_bytes()).await.unwrap();
            socket.write_all(&response).await.unwrap();
            request
        });
        (address, server)
    }

    async fn no_request_mock() -> (
        String,
        tokio::sync::oneshot::Receiver<()>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let (request_tx, request_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let _ = read_mock_request(&mut socket).await;
            let response = br#"{"status":0,"message_token":42}"#;
            let headers = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                response.len()
            );
            socket.write_all(headers.as_bytes()).await.unwrap();
            socket.write_all(response).await.unwrap();
            let _ = request_tx.send(());
        });
        (format!("http://{address}/pa"), request_rx, server)
    }

    #[tokio::test]
    async fn official_requests_use_fixed_methods_auth_header_and_json() {
        let (address, server) = mock(
            br#"{"status":0,"status_message":"ok","id":"account123","message_token":42}"#.to_vec(),
        )
        .await;
        let transport =
            HttpTransport::with_base_url(config(), &format!("http://{address}/pa")).unwrap();
        transport.account_info().await.unwrap();
        let (line, _, body) = server.await.unwrap();
        assert_eq!(line, "POST /pa/get_account_info HTTP/1.1");
        assert_eq!(serde_json::from_slice::<Value>(&body).unwrap(), json!({}));

        let (address, server) =
            mock(br#"{"status":0,"status_message":"ok","message_token":42}"#.to_vec()).await;
        let transport =
            HttpTransport::with_base_url(config(), &format!("http://{address}/pa")).unwrap();
        assert_eq!(
            transport
                .send_text("receiver123=", "emo", "hello")
                .await
                .unwrap(),
            "42"
        );
        let (line, headers, body) = server.await.unwrap();
        assert_eq!(line, "POST /pa/send_message HTTP/1.1");
        assert!(headers.contains("x-viber-auth-token: test-secret-token"));
        assert!(headers.contains("content-type: application/json"));
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap(),
            send_text_body("receiver123=", "emo", "hello")
        );
    }

    #[tokio::test]
    async fn oversized_response_and_redirect_are_rejected() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let (finish_tx, finish_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let _ = read_mock_request(&mut socket).await;
            let advertised_length = MAX_RESPONSE_BYTES + 1024;
            let headers = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {advertised_length}\r\nConnection: close\r\n\r\n"
            );
            socket.write_all(headers.as_bytes()).await.unwrap();
            socket
                .write_all(&vec![b' '; MAX_RESPONSE_BYTES + 1])
                .await
                .unwrap();
            let _ = finish_rx.await;
        });
        let transport =
            HttpTransport::with_base_url(config(), &format!("http://{address}/pa")).unwrap();
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(1), transport.account_info())
                .await
                .unwrap(),
            Err(TransportError::Malformed)
        );
        finish_tx.send(()).unwrap();
        server.await.unwrap();

        let redirect_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let redirect_address = redirect_listener.local_addr().unwrap();
        let (redirect_tx, redirect_rx) = tokio::sync::oneshot::channel();
        let redirect_server = tokio::spawn(async move {
            let (mut socket, _) = redirect_listener.accept().await.unwrap();
            let _ = read_mock_request(&mut socket).await;
            let response = br#"{"status":0,"id":"account123"}"#;
            let headers = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                response.len()
            );
            socket.write_all(headers.as_bytes()).await.unwrap();
            socket.write_all(response).await.unwrap();
            let _ = redirect_tx.send(());
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let _ = read_mock_request(&mut socket).await;
            let response = format!(
                "HTTP/1.1 302 Found\r\nLocation: http://{redirect_address}/pa/send_message\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        });
        let transport =
            HttpTransport::with_base_url(config(), &format!("http://{}/pa", address)).unwrap();
        assert_eq!(
            transport.account_info().await,
            Err(TransportError::Http { status: 302 })
        );
        server.await.unwrap();
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(100), redirect_rx)
                .await
                .is_err(),
            "redirect target must not receive a request"
        );
        redirect_server.abort();
    }

    #[test]
    fn parser_requires_success_status_and_discards_server_text() {
        assert_eq!(
            parse_api_response(
                200,
                br#"{"status":5,"status_message":"receiverNotSubscribed secret-token"}"#
            )
            .unwrap_err(),
            TransportError::Api { code: 5 }
        );
        assert_eq!(
            parse_api_response(503, b"secret-token").unwrap_err(),
            TransportError::Http { status: 503 }
        );
        assert_eq!(
            parse_api_response(503, br#"{"status":0}"#).unwrap_err(),
            TransportError::Http { status: 503 }
        );
        assert_eq!(
            parse_api_response(503, b"{}").unwrap_err(),
            TransportError::Http { status: 503 }
        );
        assert_eq!(
            parse_api_response(200, br#"{"status":0}"#).unwrap(),
            json!({"status": 0})
        );
        assert_eq!(
            parse_api_response(200, br#"{"status":true,"status_message":"secret"}"#).unwrap_err(),
            TransportError::Malformed
        );
        assert!(
            !TransportError::Api { code: 5 }
                .to_string()
                .contains("secret")
        );
    }

    #[tokio::test]
    async fn invalid_sender_name_is_rejected_before_network() {
        let (api_base, request_rx, server) = no_request_mock().await;
        let transport = HttpTransport::with_base_url(config(), &api_base).unwrap();
        let oversized = "x".repeat(29);
        for sender_name in ["", " ", "bad\nname", oversized.as_str()] {
            assert_eq!(
                transport
                    .send_text("receiver123=", sender_name, "hello")
                    .await,
                Err(TransportError::Malformed)
            );
        }
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(100), request_rx)
                .await
                .is_err(),
            "invalid sender must not reach the mock server"
        );
        server.abort();
    }

    #[tokio::test]
    async fn oversized_request_is_rejected_before_network() {
        let (api_base, request_rx, server) = no_request_mock().await;
        let transport = HttpTransport::with_base_url(config(), &api_base).unwrap();
        let text = "\0".repeat(MAX_TEXT_CHARS);
        assert!(
            serde_json::to_vec(&send_text_body("receiver123=", "emo", &text))
                .unwrap()
                .len()
                > MAX_REQUEST_BYTES
        );
        assert_eq!(
            transport.send_text("receiver123=", "emo", &text).await,
            Err(TransportError::RequestTooLarge {
                max_bytes: MAX_REQUEST_BYTES
            })
        );
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(100), request_rx)
                .await
                .is_err(),
            "oversized request must not reach the mock server"
        );
        server.abort();
    }

    #[test]
    fn request_shape_and_text_bounds_are_safe() {
        let body = send_text_body("abc=", "emo", "hello");
        assert_eq!(body["sender"]["name"], "emo");
        assert_eq!(body["type"], "text");
        assert_eq!(parse_user_target("user:abc=").unwrap(), "abc=");
        assert_eq!("界".repeat(MAX_TEXT_CHARS).chars().count(), MAX_TEXT_CHARS);
    }
}
