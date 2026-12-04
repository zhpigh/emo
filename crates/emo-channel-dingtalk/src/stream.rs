use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use emo_core::{EmoError, EmoResult};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async_with_config};
use url::Url;

use crate::config::DingTalkConfig;

const CALLBACK_TOPIC: &str = "/v1.0/im/bot/messages/get";
const REGISTRATION_PATH: &str = "/v1.0/gateway/connections/open";
const MAX_STREAM_MESSAGE_BYTES: usize = 2 * 1024 * 1024;

#[derive(Debug, Deserialize)]
struct RegistrationResponse {
    endpoint: String,
    ticket: String,
}

#[derive(Debug, Clone)]
pub struct CallbackEvent {
    /// Stream frame id used only for acknowledgements.
    pub stream_message_id: String,
    pub data: Value,
}

#[derive(Debug)]
pub enum StreamEvent {
    Callback(CallbackEvent),
    Disconnected,
}

#[async_trait]
pub trait DingTalkStreamSession: Send {
    async fn next(&mut self) -> EmoResult<StreamEvent>;
}

#[async_trait]
pub trait DingTalkStreamConnector: Send + Sync {
    async fn connect(&self) -> EmoResult<Box<dyn DingTalkStreamSession>>;
}

pub struct HttpStreamConnector {
    config: DingTalkConfig,
    http: reqwest::Client,
}

impl HttpStreamConnector {
    pub fn new(config: DingTalkConfig) -> Result<Self, EmoError> {
        config.validate()?;
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .user_agent(concat!("emo-dingtalk/", env!("CARGO_PKG_VERSION")))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| EmoError::Channel("could not build DingTalk stream client".into()))?;
        Ok(Self { config, http })
    }
}

/// reqwest's Display appends the request URL, which includes the configured API
/// base and its path. Strip the URL so DNS, TLS, and timeout failures cannot
/// expose it in logs or IPC errors.
fn registration_error(error: reqwest::Error) -> EmoError {
    EmoError::Channel(format!(
        "DingTalk stream registration failed: {}",
        error.without_url()
    ))
}

#[async_trait]
impl DingTalkStreamConnector for HttpStreamConnector {
    async fn connect(&self) -> EmoResult<Box<dyn DingTalkStreamSession>> {
        let response = self
            .http
            .post(format!("{}{REGISTRATION_PATH}", self.config.api_base()))
            .json(&json!({
                "clientId": self.config.client_id(),
                "clientSecret": self.config.client_secret().as_str(),
                "subscriptions": [
                    { "type": "CALLBACK", "topic": CALLBACK_TOPIC }
                ],
                "ua": concat!("emo-dingtalk/", env!("CARGO_PKG_VERSION")),
            }))
            .send()
            .await
            .map_err(registration_error)?;
        if !response.status().is_success() {
            return Err(EmoError::Channel(format!(
                "DingTalk stream registration returned status {}",
                response.status()
            )));
        }
        let registration: RegistrationResponse = response
            .json()
            .await
            .map_err(|_| EmoError::Channel("DingTalk stream registration was malformed".into()))?;
        let mut endpoint = Url::parse(&registration.endpoint)
            .map_err(|_| EmoError::Channel("DingTalk stream endpoint is invalid".into()))?;
        if endpoint.scheme() != "wss"
            || endpoint.host_str().is_none()
            || !endpoint.username().is_empty()
            || endpoint.password().is_some()
        {
            return Err(EmoError::Channel(
                "DingTalk stream endpoint must be an absolute WSS URL".into(),
            ));
        }
        if registration.ticket.is_empty() {
            return Err(EmoError::Channel(
                "DingTalk stream registration omitted its ticket".into(),
            ));
        }
        endpoint
            .query_pairs_mut()
            .append_pair("ticket", &registration.ticket);
        let websocket_config = WebSocketConfig::default()
            .max_message_size(Some(MAX_STREAM_MESSAGE_BYTES))
            .max_frame_size(Some(MAX_STREAM_MESSAGE_BYTES));
        let (socket, _) =
            connect_async_with_config(endpoint.as_str(), Some(websocket_config), false)
                .await
                .map_err(|error| {
                    EmoError::Channel(format!("DingTalk stream connection failed: {error}"))
                })?;
        Ok(Box::new(HttpStreamSession { socket }))
    }
}

struct HttpStreamSession {
    socket: WebSocketStream<MaybeTlsStream<TcpStream>>,
}

#[async_trait]
impl DingTalkStreamSession for HttpStreamSession {
    async fn next(&mut self) -> EmoResult<StreamEvent> {
        loop {
            let frame = self
                .socket
                .next()
                .await
                .ok_or_else(|| EmoError::Channel("DingTalk stream closed without a frame".into()))?
                .map_err(|error| {
                    EmoError::Channel(format!("DingTalk stream frame failed: {error}"))
                })?;
            match frame {
                Message::Text(text) => {
                    let event = decode_stream_frame(&text)?;
                    match event {
                        DecodedFrame::Callback(callback) => {
                            self.ack(&callback.stream_message_id, json!({ "response": null }))
                                .await?;
                            return Ok(StreamEvent::Callback(callback));
                        }
                        DecodedFrame::Disconnect { message_id } => {
                            self.ack(&message_id, json!({ "response": null })).await?;
                            return Ok(StreamEvent::Disconnected);
                        }
                        DecodedFrame::System { message_id } => {
                            self.ack(&message_id, json!({ "response": null })).await?;
                        }
                    }
                }
                Message::Ping(payload) => {
                    self.socket
                        .send(Message::Pong(payload))
                        .await
                        .map_err(|error| {
                            EmoError::Channel(format!("DingTalk pong failed: {error}"))
                        })?;
                }
                Message::Close(_) => return Ok(StreamEvent::Disconnected),
                Message::Pong(_) | Message::Frame(_) => {}
                _ => {}
            }
        }
    }
}

impl HttpStreamSession {
    async fn ack(&mut self, message_id: &str, data: Value) -> EmoResult<()> {
        let ack = ack_frame(message_id, data)?;
        self.socket
            .send(Message::Text(ack.into()))
            .await
            .map_err(|error| EmoError::Channel(format!("DingTalk acknowledgement failed: {error}")))
    }
}

pub(crate) fn ack_frame(message_id: &str, data: Value) -> EmoResult<String> {
    let ack = json!({
        "code": 200,
        "data": serde_json::to_string(&data)
            .map_err(|_| EmoError::Channel("could not encode DingTalk acknowledgement".into()))?,
        "headers": {
            "messageId": message_id,
            "contentType": "application/json"
        },
        "message": "OK"
    });
    serde_json::to_string(&ack)
        .map_err(|_| EmoError::Channel("could not encode DingTalk acknowledgement".into()))
}

#[derive(Debug)]
pub(crate) enum DecodedFrame {
    Callback(CallbackEvent),
    Disconnect { message_id: String },
    System { message_id: String },
}

#[derive(Debug, Deserialize)]
struct InboundFrame {
    #[serde(default)]
    data: String,
    #[serde(default)]
    headers: FrameHeaders,
    #[serde(rename = "type")]
    kind: String,
}

#[derive(Debug, Default, Deserialize)]
struct FrameHeaders {
    #[serde(default)]
    topic: String,
    #[serde(default, rename = "messageId")]
    message_id: String,
}

pub(crate) fn decode_stream_frame(text: &str) -> EmoResult<DecodedFrame> {
    let frame: InboundFrame = serde_json::from_str(text)
        .map_err(|_| EmoError::Channel("DingTalk stream frame is malformed".into()))?;
    match frame.kind.as_str() {
        "CALLBACK" | "EVENT" => {
            if frame.headers.topic != CALLBACK_TOPIC {
                return Err(EmoError::Channel(
                    "DingTalk stream callback topic is unsupported".into(),
                ));
            }
            if frame.headers.message_id.is_empty() {
                return Err(EmoError::Channel(
                    "DingTalk stream callback omitted its frame message id".into(),
                ));
            }
            let data: Value = serde_json::from_str(&frame.data)
                .map_err(|_| EmoError::Channel("DingTalk callback data is malformed".into()))?;
            Ok(DecodedFrame::Callback(CallbackEvent {
                stream_message_id: frame.headers.message_id,
                data,
            }))
        }
        "SYSTEM" => {
            if frame.headers.topic == "disconnect" {
                Ok(DecodedFrame::Disconnect {
                    message_id: frame.headers.message_id,
                })
            } else {
                Ok(DecodedFrame::System {
                    message_id: frame.headers.message_id,
                })
            }
        }
        _ => Err(EmoError::Channel(
            "DingTalk stream frame type is unsupported".into(),
        )),
    }
}

/// Run one reconnecting stream task. Tickets are single-use, so every
/// disconnect performs a fresh registration before opening a new socket.
pub async fn run_stream(
    connector: Arc<dyn DingTalkStreamConnector>,
    sender: mpsc::Sender<CallbackEvent>,
    connected: Arc<AtomicBool>,
    mut stop: watch::Receiver<bool>,
    initial_backoff: Duration,
) {
    let mut failures = 0_u32;
    loop {
        if *stop.borrow() {
            break;
        }
        let connection = tokio::select! {
            changed = stop.changed() => {
                if changed.is_ok() && *stop.borrow() {
                    break;
                }
                continue;
            }
            result = connector.connect() => result,
        };
        match connection {
            Ok(mut session) => {
                connected.store(true, Ordering::SeqCst);
                failures = 0;
                loop {
                    let event = tokio::select! {
                        changed = stop.changed() => {
                            if changed.is_ok() && *stop.borrow() {
                                connected.store(false, Ordering::SeqCst);
                                return;
                            }
                            continue;
                        }
                        event = session.next() => event,
                    };
                    match event {
                        Ok(StreamEvent::Callback(callback)) => {
                            if sender.try_send(callback).is_err() {
                                tracing::warn!(
                                    "DingTalk callback queue is full; dropped event after ack"
                                );
                            }
                        }
                        Ok(StreamEvent::Disconnected) => break,
                        Err(error) => {
                            tracing::warn!(error = %error, "DingTalk stream session failed");
                            break;
                        }
                    }
                }
            }
            Err(error) => {
                tracing::warn!(error = %error, "DingTalk stream connection failed");
            }
        }
        connected.store(false, Ordering::SeqCst);
        let delay = Duration::from_secs(1 << failures.min(5)).min(Duration::from_secs(30));
        let delay = if failures == 0 {
            initial_backoff
        } else {
            delay
        };
        failures = failures.saturating_add(1);
        tokio::select! {
            changed = stop.changed() => {
                if changed.is_ok() && *stop.borrow() {
                    break;
                }
            }
            _ = tokio::time::sleep(delay) => {}
        }
    }
    connected.store(false, Ordering::SeqCst);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registration_errors_do_not_expose_the_configured_api_base() {
        let url = Url::parse(
            "https://api.dingtalk.com/SECRET_BEARING_PATH/v1.0/gateway/connections/open",
        )
        .unwrap();
        let error = reqwest::Client::new()
            .post(url.clone())
            .header("x-test", "\n")
            .build()
            .unwrap_err()
            .with_url(url);
        assert!(error.to_string().contains("SECRET_BEARING_PATH"));

        let message = registration_error(error).to_string();
        assert!(!message.contains("SECRET_BEARING_PATH"));
        assert!(!message.contains("api.dingtalk.com"));
    }
}
