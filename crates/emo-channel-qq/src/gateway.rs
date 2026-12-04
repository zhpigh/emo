use std::future::pending;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use emo_core::{EmoError, EmoResult};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, sleep_until, timeout};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async_with_config};
use url::Url;

use crate::config::QqConfig;
use crate::token::{TokenClient, error_code, redacted_http_error};

const MAX_GATEWAY_FRAME_BYTES: usize = 2 * 1024 * 1024;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(20);
const MIN_HEARTBEAT_MS: u64 = 5_000;
const MAX_HEARTBEAT_MS: u64 = 120_000;

type GatewaySocket = WebSocketStream<MaybeTlsStream<TcpStream>>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResumeState {
    pub session_id: String,
    pub seq: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct GatewayEvent {
    pub event_type: String,
    pub data: Value,
}

#[derive(Debug)]
pub enum QqStreamEvent {
    Dispatch { event_type: String, data: Value },
    Reconnect { resume: bool },
    Fatal(String),
}

#[async_trait]
pub trait QqGatewaySession: Send {
    fn session_id(&self) -> &str;
    fn last_seq(&self) -> Option<i64>;
    async fn next(&mut self) -> EmoResult<QqStreamEvent>;
}

#[async_trait]
pub trait QqGatewayConnector: Send + Sync {
    async fn connect(&self, resume: Option<&ResumeState>) -> EmoResult<Box<dyn QqGatewaySession>>;
}

pub struct HttpGatewayConnector {
    config: QqConfig,
    http: reqwest::Client,
    token: TokenClient,
}

impl HttpGatewayConnector {
    pub fn new(config: QqConfig) -> EmoResult<Self> {
        config.validate()?;
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .user_agent(concat!("emo-qq/", env!("CARGO_PKG_VERSION")))
            // Never forward the app token to an arbitrary redirect target.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| EmoError::Channel("could not build QQ gateway client".into()))?;
        let token = TokenClient::new(config.clone())?;
        Ok(Self {
            config,
            http,
            token,
        })
    }

    async fn gateway_url(&self, token: &str) -> EmoResult<Url> {
        let discovery = Url::parse(&format!("{}/gateway", self.config.api_base()))
            .map_err(|_| EmoError::InvalidInput("QQ API base is not a URL".into()))?;
        let response = self
            .http
            .get(discovery)
            .header(reqwest::header::AUTHORIZATION, format!("QQBot {token}"))
            .send()
            .await
            .map_err(redacted_http_error)?;
        let status = response.status();
        if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            return Err(EmoError::Channel(
                "QQ gateway discovery is rate limited (HTTP 429)".into(),
            ));
        }
        if !status.is_success() {
            return Err(EmoError::Channel(format!(
                "QQ gateway discovery returned HTTP status {}",
                status.as_u16()
            )));
        }
        let value: Value = response
            .json()
            .await
            .map_err(|_| EmoError::Channel("QQ gateway discovery was malformed".into()))?;
        if let Some(code) = error_code(&value) {
            return Err(EmoError::Channel(format!(
                "QQ gateway discovery returned error code {code}"
            )));
        }
        let url = value
            .get("url")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| EmoError::Channel("QQ gateway discovery omitted its URL".into()))?;
        let url =
            Url::parse(url).map_err(|_| EmoError::Channel("QQ gateway URL is invalid".into()))?;
        if url.scheme() != "wss"
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err(EmoError::Channel(
                "QQ gateway URL must be an absolute WSS URL".into(),
            ));
        }
        Ok(url)
    }
}

#[async_trait]
impl QqGatewayConnector for HttpGatewayConnector {
    async fn connect(&self, resume: Option<&ResumeState>) -> EmoResult<Box<dyn QqGatewaySession>> {
        let token = self.token.access_token().await?;
        let gateway_url = self.gateway_url(token.as_str()).await?;
        let websocket_config = WebSocketConfig::default()
            .max_message_size(Some(MAX_GATEWAY_FRAME_BYTES))
            .max_frame_size(Some(MAX_GATEWAY_FRAME_BYTES));
        let (mut socket, _) =
            connect_async_with_config(gateway_url.as_str(), Some(websocket_config), false)
                .await
                .map_err(|error| {
                    EmoError::Channel(format!("QQ gateway connection failed: {error}"))
                })?;

        let interval_ms = timeout(HANDSHAKE_TIMEOUT, wait_for_hello(&mut socket))
            .await
            .map_err(|_| EmoError::Channel("QQ gateway HELLO timed out".into()))??;
        let heartbeat =
            Duration::from_millis(interval_ms.clamp(MIN_HEARTBEAT_MS, MAX_HEARTBEAT_MS));

        // The protocol only resumes when a session id and a sequence are both
        // available. Otherwise start a fresh IDENTIFY session.
        let resuming = resume.filter(|state| state.seq.is_some());
        if let Some(state) = resuming {
            send_resume(&mut socket, token.as_str(), state).await?;
        } else {
            send_identify(&mut socket, token.as_str(), self.config.intents()).await?;
        }

        let (event_type, data, seq) = timeout(HANDSHAKE_TIMEOUT, wait_for_ready(&mut socket))
            .await
            .map_err(|_| EmoError::Channel("QQ gateway ready timed out".into()))??;

        let session_id = match (resuming, event_type.as_str()) {
            (Some(state), "RESUMED") => state.session_id.clone(),
            (None, "READY") => data
                .get("session_id")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| EmoError::Channel("QQ gateway READY omitted its session id".into()))?
                .to_owned(),
            (_, other) => {
                return Err(EmoError::Channel(format!(
                    "QQ gateway sent an unexpected {other} during handshake"
                )));
            }
        };
        let last_seq = seq.or_else(|| resuming.and_then(|state| state.seq));

        Ok(Box::new(HttpGatewaySession {
            socket,
            session_id,
            last_seq,
            heartbeat,
            next_heartbeat: Instant::now() + heartbeat,
            ack_deadline: None,
            awaiting_ack: false,
        }))
    }
}

async fn send_identify(socket: &mut GatewaySocket, token: &str, intents: u64) -> EmoResult<()> {
    send_json(
        socket,
        &json!({
            "op": 2,
            "d": {
                "token": format!("QQBot {token}"),
                "intents": intents,
                "shard": [0, 1],
                "properties": {},
            }
        }),
    )
    .await
}

async fn send_resume(
    socket: &mut GatewaySocket,
    token: &str,
    state: &ResumeState,
) -> EmoResult<()> {
    send_json(
        socket,
        &json!({
            "op": 6,
            "d": {
                "token": format!("QQBot {token}"),
                "session_id": state.session_id,
                "seq": state.seq,
            }
        }),
    )
    .await
}

async fn send_json(socket: &mut GatewaySocket, payload: &Value) -> EmoResult<()> {
    let text = serde_json::to_string(payload)
        .map_err(|_| EmoError::Channel("could not encode QQ gateway frame".into()))?;
    socket
        .send(Message::Text(text.into()))
        .await
        .map_err(|error| EmoError::Channel(format!("QQ gateway send failed: {error}")))
}

async fn read_frame(socket: &mut GatewaySocket) -> EmoResult<DecodedFrame> {
    loop {
        let frame = socket
            .next()
            .await
            .ok_or_else(|| EmoError::Channel("QQ gateway closed without a frame".into()))?
            .map_err(|error| EmoError::Channel(format!("QQ gateway frame failed: {error}")))?;
        match frame {
            Message::Text(text) => return decode_frame(&text),
            Message::Ping(payload) => {
                socket
                    .send(Message::Pong(payload))
                    .await
                    .map_err(|error| EmoError::Channel(format!("QQ pong failed: {error}")))?;
            }
            Message::Close(frame) => {
                let code = frame.map_or(0, |frame| u16::from(frame.code));
                return Err(EmoError::Channel(format!(
                    "QQ gateway closed during handshake with code {code}"
                )));
            }
            _ => {}
        }
    }
}

async fn wait_for_hello(socket: &mut GatewaySocket) -> EmoResult<u64> {
    loop {
        match read_frame(socket).await? {
            DecodedFrame::Hello { interval_ms } => return Ok(interval_ms),
            DecodedFrame::Ignore => {}
            _ => {
                return Err(EmoError::Channel(
                    "QQ gateway expected HELLO before any other frame".into(),
                ));
            }
        }
    }
}

async fn wait_for_ready(socket: &mut GatewaySocket) -> EmoResult<(String, Value, Option<i64>)> {
    loop {
        match read_frame(socket).await? {
            DecodedFrame::Dispatch {
                event_type,
                data,
                seq,
            } if event_type == "READY" || event_type == "RESUMED" => {
                return Ok((event_type, data, seq));
            }
            DecodedFrame::Dispatch { .. } => {
                return Err(EmoError::Channel(
                    "QQ gateway sent a dispatch before READY".into(),
                ));
            }
            DecodedFrame::Heartbeat => {
                send_json(socket, &json!({ "op": 1, "d": null })).await?;
            }
            DecodedFrame::HeartbeatAck | DecodedFrame::Hello { .. } | DecodedFrame::Ignore => {}
            DecodedFrame::Reconnect { .. } | DecodedFrame::InvalidSession => {
                return Err(EmoError::Channel(
                    "QQ gateway requested a reconnect during handshake".into(),
                ));
            }
        }
    }
}

struct HttpGatewaySession {
    socket: GatewaySocket,
    session_id: String,
    last_seq: Option<i64>,
    heartbeat: Duration,
    next_heartbeat: Instant,
    ack_deadline: Option<Instant>,
    awaiting_ack: bool,
}

impl HttpGatewaySession {
    async fn send_heartbeat(&mut self) -> EmoResult<()> {
        send_json(&mut self.socket, &json!({ "op": 1, "d": self.last_seq })).await
    }
}

enum Wake {
    Heartbeat,
    AckTimeout,
    Frame(Option<Result<Message, tokio_tungstenite::tungstenite::Error>>),
}

#[async_trait]
impl QqGatewaySession for HttpGatewaySession {
    fn session_id(&self) -> &str {
        &self.session_id
    }

    fn last_seq(&self) -> Option<i64> {
        self.last_seq
    }

    async fn next(&mut self) -> EmoResult<QqStreamEvent> {
        loop {
            let wake = {
                let socket = &mut self.socket;
                let next_heartbeat = self.next_heartbeat;
                let ack_deadline = self.ack_deadline;
                tokio::select! {
                    _ = sleep_until(next_heartbeat) => Wake::Heartbeat,
                    _ = async move {
                        match ack_deadline {
                            Some(deadline) => sleep_until(deadline).await,
                            None => pending::<()>().await,
                        }
                    } => Wake::AckTimeout,
                    frame = socket.next() => Wake::Frame(frame),
                }
            };

            match wake {
                Wake::Heartbeat => {
                    if self.awaiting_ack {
                        return Ok(QqStreamEvent::Reconnect { resume: true });
                    }
                    self.send_heartbeat().await?;
                    let now = Instant::now();
                    self.awaiting_ack = true;
                    self.next_heartbeat = now + self.heartbeat;
                    self.ack_deadline = Some(now + self.heartbeat);
                }
                Wake::AckTimeout => {
                    if self.awaiting_ack {
                        return Ok(QqStreamEvent::Reconnect { resume: true });
                    }
                    self.ack_deadline = None;
                }
                Wake::Frame(None) => {
                    return Err(EmoError::Channel(
                        "QQ gateway closed without a frame".into(),
                    ));
                }
                Wake::Frame(Some(Err(error))) => {
                    return Err(EmoError::Channel(format!(
                        "QQ gateway frame failed: {error}"
                    )));
                }
                Wake::Frame(Some(Ok(frame))) => match frame {
                    Message::Text(text) => match decode_frame(&text)? {
                        DecodedFrame::Dispatch {
                            event_type,
                            data,
                            seq,
                        } => {
                            if let Some(seq) = seq {
                                self.last_seq = Some(seq);
                            }
                            if event_type == "READY" || event_type == "RESUMED" {
                                continue;
                            }
                            return Ok(QqStreamEvent::Dispatch { event_type, data });
                        }
                        DecodedFrame::Heartbeat => {
                            self.send_heartbeat().await?;
                            let now = Instant::now();
                            self.awaiting_ack = true;
                            self.next_heartbeat = now + self.heartbeat;
                            self.ack_deadline = Some(now + self.heartbeat);
                        }
                        DecodedFrame::HeartbeatAck => {
                            self.awaiting_ack = false;
                            self.ack_deadline = None;
                            self.next_heartbeat = Instant::now() + self.heartbeat;
                        }
                        DecodedFrame::Hello { interval_ms } => {
                            self.heartbeat = Duration::from_millis(
                                interval_ms.clamp(MIN_HEARTBEAT_MS, MAX_HEARTBEAT_MS),
                            );
                            self.next_heartbeat = Instant::now() + self.heartbeat;
                        }
                        DecodedFrame::Reconnect { resume } => {
                            return Ok(QqStreamEvent::Reconnect { resume });
                        }
                        DecodedFrame::InvalidSession => {
                            return Ok(QqStreamEvent::Reconnect { resume: false });
                        }
                        DecodedFrame::Ignore => {}
                    },
                    Message::Ping(payload) => {
                        self.socket
                            .send(Message::Pong(payload))
                            .await
                            .map_err(|error| {
                                EmoError::Channel(format!("QQ pong failed: {error}"))
                            })?;
                    }
                    Message::Close(frame) => {
                        let code = frame.map_or(0, |frame| u16::from(frame.code));
                        return Ok(close_event(code));
                    }
                    Message::Pong(_) | Message::Binary(_) | Message::Frame(_) => {}
                },
            }
        }
    }
}

#[derive(Debug)]
pub(crate) enum DecodedFrame {
    Dispatch {
        event_type: String,
        data: Value,
        seq: Option<i64>,
    },
    Hello {
        interval_ms: u64,
    },
    Heartbeat,
    HeartbeatAck,
    Reconnect {
        resume: bool,
    },
    InvalidSession,
    Ignore,
}

pub(crate) fn decode_frame(text: &str) -> EmoResult<DecodedFrame> {
    let payload: Value = serde_json::from_str(text)
        .map_err(|_| EmoError::Channel("QQ gateway frame is malformed".into()))?;
    let op = payload
        .get("op")
        .and_then(Value::as_u64)
        .ok_or_else(|| EmoError::Channel("QQ gateway frame omitted its opcode".into()))?;
    match op {
        0 => {
            let event_type = payload.get("t").and_then(Value::as_str).unwrap_or_default();
            if event_type.is_empty() {
                return Ok(DecodedFrame::Ignore);
            }
            Ok(DecodedFrame::Dispatch {
                event_type: event_type.to_owned(),
                data: payload.get("d").cloned().unwrap_or(Value::Null),
                seq: payload.get("s").and_then(Value::as_i64),
            })
        }
        1 => Ok(DecodedFrame::Heartbeat),
        7 => Ok(DecodedFrame::Reconnect { resume: true }),
        9 => Ok(DecodedFrame::InvalidSession),
        10 => {
            let interval_ms = payload
                .pointer("/d/heartbeat_interval")
                .and_then(Value::as_u64)
                .ok_or_else(|| {
                    EmoError::Channel("QQ gateway HELLO omitted its heartbeat interval".into())
                })?;
            Ok(DecodedFrame::Hello { interval_ms })
        }
        11 => Ok(DecodedFrame::HeartbeatAck),
        _ => Ok(DecodedFrame::Ignore),
    }
}

fn close_event(code: u16) -> QqStreamEvent {
    match code {
        4001 | 4002 | 4004 | 4010..=4015 | 4914 | 4915 => {
            QqStreamEvent::Fatal(format!("QQ gateway closed with code {code}"))
        }
        4006 | 4007 | 4900..=4913 => QqStreamEvent::Reconnect { resume: false },
        _ => QqStreamEvent::Reconnect { resume: true },
    }
}

/// Run one reconnecting gateway task. A successful READY/RESUMED resets the
/// retry budget; transcripts are discarded on reconnect failures that require
/// a fresh IDENTIFY. Fatal close codes stop the task instead of looping.
pub async fn run_gateway(
    connector: Arc<dyn QqGatewayConnector>,
    sender: mpsc::Sender<GatewayEvent>,
    connected: Arc<AtomicBool>,
    mut stop: watch::Receiver<bool>,
    initial_backoff: Duration,
) {
    let mut failures = 0_u32;
    let mut resume: Option<ResumeState> = None;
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
            result = connector.connect(resume.as_ref()) => result,
        };
        match connection {
            Ok(mut session) => {
                connected.store(true, Ordering::SeqCst);
                failures = 0;
                let session_id = session.session_id().to_owned();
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
                        Ok(QqStreamEvent::Dispatch { event_type, data }) => {
                            resume = Some(ResumeState {
                                session_id: session_id.clone(),
                                seq: session.last_seq(),
                            });
                            if sender.try_send(GatewayEvent { event_type, data }).is_err() {
                                tracing::warn!("QQ event queue is full; dropped event");
                            }
                        }
                        Ok(QqStreamEvent::Reconnect { resume: keep }) => {
                            if keep {
                                if let Some(state) = resume.as_mut() {
                                    state.seq = session.last_seq();
                                }
                            } else {
                                resume = None;
                            }
                            break;
                        }
                        Ok(QqStreamEvent::Fatal(reason)) => {
                            tracing::error!(reason = %reason, "QQ gateway stopped");
                            connected.store(false, Ordering::SeqCst);
                            return;
                        }
                        Err(error) => {
                            tracing::warn!(error = %error, "QQ gateway session failed");
                            break;
                        }
                    }
                }
            }
            Err(error) => {
                tracing::warn!(error = %error, "QQ gateway connection failed");
                // A failed resume may be caused by an expired session or a
                // sequence gap. Start the next attempt with a fresh IDENTIFY.
                if resume.take().is_some() {
                    failures = 0;
                }
            }
        }
        connected.store(false, Ordering::SeqCst);
        let delay = if failures == 0 {
            initial_backoff
        } else {
            Duration::from_secs(1 << failures.min(5)).min(Duration::from_secs(30))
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
    fn decodes_gateway_frames_without_logging_payloads() {
        let hello = decode_frame(r#"{"op":10,"d":{"heartbeat_interval":45000}}"#).unwrap();
        assert!(matches!(
            hello,
            DecodedFrame::Hello {
                interval_ms: 45_000
            }
        ));

        let dispatch = decode_frame(
            r#"{"op":0,"s":42,"t":"C2C_MESSAGE_CREATE","d":{"id":"m","content":"secret"}}"#,
        )
        .unwrap();
        match dispatch {
            DecodedFrame::Dispatch {
                event_type,
                data,
                seq,
            } => {
                assert_eq!(event_type, "C2C_MESSAGE_CREATE");
                assert_eq!(seq, Some(42));
                assert_eq!(data["id"], "m");
            }
            other => panic!("expected dispatch, got {other:?}"),
        }

        assert!(matches!(
            decode_frame(r#"{"op":7}"#).unwrap(),
            DecodedFrame::Reconnect { resume: true }
        ));
        assert!(matches!(
            decode_frame(r#"{"op":9}"#).unwrap(),
            DecodedFrame::InvalidSession
        ));
        assert!(matches!(
            decode_frame(r#"{"op":11}"#).unwrap(),
            DecodedFrame::HeartbeatAck
        ));
        assert!(matches!(
            decode_frame(r#"{"op":99}"#).unwrap(),
            DecodedFrame::Ignore
        ));
        assert!(decode_frame("not json").is_err());
    }

    #[test]
    fn close_codes_choose_resume_or_terminal() {
        assert!(matches!(
            close_event(4009),
            QqStreamEvent::Reconnect { resume: true }
        ));
        assert!(matches!(
            close_event(4007),
            QqStreamEvent::Reconnect { resume: false }
        ));
        assert!(matches!(close_event(4004), QqStreamEvent::Fatal(_)));
        assert!(matches!(close_event(4915), QqStreamEvent::Fatal(_)));
    }

    #[test]
    fn heartbeat_intervals_are_bounded() {
        assert_eq!(1_000_u64.clamp(MIN_HEARTBEAT_MS, MAX_HEARTBEAT_MS), 5_000);
        assert_eq!(
            1_000_000_u64.clamp(MIN_HEARTBEAT_MS, MAX_HEARTBEAT_MS),
            120_000
        );
    }
}
