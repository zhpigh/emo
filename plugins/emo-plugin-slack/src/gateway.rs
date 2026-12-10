use std::fmt;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async_with_config};
use url::Url;

use crate::config::{ReconnectBudgetConfig, SlackConfig};

pub const MAX_WS_FRAME_BYTES: usize = 2 * 1024 * 1024;
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
pub const HELLO_TIMEOUT: Duration = Duration::from_secs(10);
pub const ACK_TIMEOUT: Duration = Duration::from_secs(5);

type SlackSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// Untrusted Slack Socket Mode frame; Debug never exposes payload text.
#[derive(Clone)]
pub struct SlackFrame(pub Value);

impl fmt::Debug for SlackFrame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SlackFrame(<redacted>)")
    }
}

#[derive(Debug)]
pub enum SessionEvent {
    Hello,
    Frame(SlackFrame),
    Disconnected,
}

pub fn http_error(err: reqwest::Error) -> String {
    if err.is_timeout() {
        "HTTP request timed out".to_owned()
    } else if err.is_connect() {
        "HTTP connection failed".to_owned()
    } else if err.is_decode() {
        "HTTP response decode failed".to_owned()
    } else {
        "HTTP transport error (details redacted)".to_owned()
    }
}

pub fn safe_api_code(code: Option<&str>) -> &str {
    match code {
        Some(code)
            if !code.is_empty()
                && code.len() <= 64
                && code
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_') =>
        {
            code
        }
        _ => "unknown_error",
    }
}

pub fn validate_socket_url(value: &str, loopback_mode: bool) -> Result<(), String> {
    let url = Url::parse(value).map_err(|_| "Slack Socket Mode URL is invalid".to_owned())?;
    if !url.username().is_empty() || url.password().is_some() || url.fragment().is_some() {
        return Err("Slack Socket Mode URL contains disallowed components".to_owned());
    }
    if loopback_mode {
        let host_ok = matches!(url.host_str(), Some("127.0.0.1" | "[::1]" | "::1"));
        if url.scheme() == "ws" && host_ok {
            return Ok(());
        }
        return Err("loopback Slack Socket Mode requires ws://127.0.0.1".to_owned());
    }
    if url.scheme() != "wss" || url.host_str() != Some("wss.slack.com") || url.path() != "/ws" {
        return Err("Slack Socket Mode returned a non-official AppsNet URL".to_owned());
    }
    Ok(())
}

fn valid_envelope_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 256
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
}

#[derive(Clone)]
pub struct AppsNetConnector {
    config: SlackConfig,
    client: reqwest::Client,
}

impl AppsNetConnector {
    pub fn new(config: SlackConfig) -> Result<Self, String> {
        config.validate()?;
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .timeout(CONNECT_TIMEOUT)
            .user_agent(concat!("emo-plugin-slack/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(http_error)?;
        Ok(Self { config, client })
    }

    pub async fn open_url(&self) -> Result<String, String> {
        let url = format!("{}/apps.connections.open", self.config.api_base());
        let response = self
            .client
            .post(&url)
            .bearer_auth(self.config.app_token())
            .send()
            .await
            .map_err(http_error)?;
        if response.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
            return Err("Slack Socket Mode open was rate limited".to_owned());
        }
        if !response.status().is_success() {
            return Err(format!(
                "Slack Socket Mode open returned HTTP status {}",
                response.status().as_u16()
            ));
        }
        let body: Value = response.json().await.map_err(http_error)?;
        if body.get("ok").and_then(Value::as_bool) != Some(true) {
            let code = safe_api_code(body.get("error").and_then(Value::as_str));
            return Err(format!("Slack Socket Mode open failed ({code})"));
        }
        let ws_url = body
            .get("url")
            .and_then(Value::as_str)
            .ok_or_else(|| "Slack Socket Mode open omitted url".to_owned())?;
        validate_socket_url(ws_url, self.config.loopback_mode())?;
        Ok(ws_url.to_owned())
    }

    pub async fn connect(&self) -> Result<AppsNetSession, String> {
        let ws_url = self.open_url().await?;
        let ws_config = WebSocketConfig::default()
            .max_message_size(Some(MAX_WS_FRAME_BYTES))
            .max_frame_size(Some(MAX_WS_FRAME_BYTES));
        let (socket, _) = timeout(
            CONNECT_TIMEOUT,
            connect_async_with_config(&ws_url, Some(ws_config), false),
        )
        .await
        .map_err(|_| "Slack Socket Mode connection timed out".to_owned())?
        .map_err(|_| "Slack Socket Mode connection failed".to_owned())?;
        Ok(AppsNetSession { socket })
    }
}

pub struct AppsNetSession {
    socket: SlackSocket,
}

impl AppsNetSession {
    pub async fn next(&mut self) -> Result<SessionEvent, String> {
        loop {
            let frame = self
                .socket
                .next()
                .await
                .ok_or_else(|| "Slack socket closed".to_owned())?
                .map_err(|_| "Slack socket read failed".to_owned())?;
            match frame {
                Message::Text(text) => {
                    if text.len() > MAX_WS_FRAME_BYTES {
                        return Err("Slack frame exceeds size limit".to_owned());
                    }
                    let value: Value = serde_json::from_str(&text)
                        .map_err(|_| "Slack frame is not valid JSON".to_owned())?;
                    let Some(kind) = value.get("type").and_then(Value::as_str) else {
                        return Err("Slack frame omitted type".to_owned());
                    };
                    return Ok(match kind {
                        "hello" => SessionEvent::Hello,
                        "disconnect" => SessionEvent::Disconnected,
                        "events_api" | "interactive" | "slash_commands" => {
                            SessionEvent::Frame(SlackFrame(value))
                        }
                        _ => return Err("Slack frame type is unsupported".to_owned()),
                    });
                }
                Message::Ping(payload) => {
                    self.socket
                        .send(Message::Pong(payload))
                        .await
                        .map_err(|_| "Slack socket pong failed".to_owned())?;
                }
                Message::Close(_) => return Ok(SessionEvent::Disconnected),
                _ => {}
            }
        }
    }

    pub async fn acknowledge(&mut self, envelope_id: &str) -> Result<(), String> {
        if !valid_envelope_id(envelope_id) {
            return Err("Slack envelope id is invalid".to_owned());
        }
        let ack = serde_json::json!({ "envelope_id": envelope_id }).to_string();
        timeout(ACK_TIMEOUT, self.socket.send(Message::Text(ack.into())))
            .await
            .map_err(|_| "Slack envelope acknowledgement timed out".to_owned())?
            .map_err(|_| "Slack envelope acknowledgement failed".to_owned())
    }

    pub async fn close(&mut self) {
        let _ = timeout(Duration::from_millis(300), self.socket.close(None)).await;
    }
}

/// Bounded reconnect budget with exponential backoff.
#[derive(Debug, Clone)]
pub struct ReconnectBudget {
    config: ReconnectBudgetConfig,
    consecutive_failures: u32,
}

impl ReconnectBudget {
    pub fn new(config: ReconnectBudgetConfig) -> Self {
        Self {
            config,
            consecutive_failures: 0,
        }
    }

    pub fn record_success(&mut self) {
        self.consecutive_failures = 0;
    }

    pub fn record_failure(&mut self) -> Option<Duration> {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        if self.consecutive_failures >= self.config.max_attempts {
            return None;
        }
        let exp = 1u32
            .checked_shl(self.consecutive_failures.saturating_sub(1).min(16))
            .unwrap_or(u32::MAX);
        Some(
            self.config
                .initial_backoff
                .saturating_mul(exp)
                .min(self.config.max_backoff),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_non_official_urls_and_sanitizes_codes() {
        assert!(validate_socket_url("wss://wss.slack.com/ws?ticket=abc", false).is_ok());
        assert!(validate_socket_url("wss://evil.example/ws", false).is_err());
        assert!(validate_socket_url("ws://127.0.0.1:9999/ws", false).is_err());
        assert!(validate_socket_url("ws://127.0.0.1:9999/ws", true).is_ok());
        assert!(validate_socket_url("ws://evil.example/ws", true).is_err());
        assert_eq!(safe_api_code(Some("invalid_auth")), "invalid_auth");
        assert_eq!(safe_api_code(Some("secret body\n")), "unknown_error");
    }

    #[test]
    fn reconnect_budget_stops_at_limit() {
        let mut budget = ReconnectBudget::new(ReconnectBudgetConfig {
            max_attempts: 3,
            initial_backoff: Duration::from_millis(10),
            max_backoff: Duration::from_millis(50),
        });
        assert_eq!(budget.record_failure(), Some(Duration::from_millis(10)));
        assert_eq!(budget.record_failure(), Some(Duration::from_millis(20)));
        assert_eq!(budget.record_failure(), None);
        budget.record_success();
        assert_eq!(budget.record_failure(), Some(Duration::from_millis(10)));
    }
}
