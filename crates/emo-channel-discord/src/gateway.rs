use std::future::pending;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use emo_core::{EmoError, EmoResult};
use futures_util::{FutureExt, SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, sleep_until, timeout};
use tokio_tungstenite::MaybeTlsStream;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::connect_async_with_config;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use url::Url;

use crate::config::{DISCORD_GATEWAY_URL, DiscordConfig};

const MAX_GATEWAY_FRAME_BYTES: usize = 2 * 1024 * 1024;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(20);
const MIN_HEARTBEAT_MS: u64 = 1_000;
const MAX_HEARTBEAT_MS: u64 = 120_000;
pub const EVENT_QUEUE_CAPACITY: usize = 1_024;

type GatewaySocket = WebSocketStream<MaybeTlsStream<TcpStream>>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResumeState {
    pub session_id: String,
    pub seq: Option<i64>,
    pub resume_gateway_url: Option<String>,
}

/// Connection failures are recoverable unless Discord explicitly rejects the
/// session. Losing a resume state on a DNS/TCP/TLS timeout drops events.
#[derive(Debug)]
pub enum GatewayConnectError {
    Recoverable(EmoError),
    SessionRejected(EmoError),
    Fatal(EmoError),
}

impl From<EmoError> for GatewayConnectError {
    fn from(error: EmoError) -> Self {
        Self::Recoverable(error)
    }
}

/// Payload is deliberately redacted in `Debug`: it can contain message text.
#[derive(Clone)]
pub struct GatewayEvent {
    pub event_type: String,
    pub data: Value,
}

impl std::fmt::Debug for GatewayEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GatewayEvent")
            .field("event_type", &self.event_type)
            .field("data", &"<redacted>")
            .finish()
    }
}

#[derive(Debug)]
pub enum DiscordStreamEvent {
    Dispatch(GatewayEvent),
    Reconnect { resume: bool },
    Fatal(String),
}

#[async_trait]
pub trait DiscordGatewaySession: Send {
    fn session_id(&self) -> &str;
    fn last_seq(&self) -> Option<i64>;
    fn resume_gateway_url(&self) -> Option<&str> {
        None
    }
    async fn next(&mut self) -> EmoResult<DiscordStreamEvent>;
}

#[async_trait]
pub trait DiscordGatewayConnector: Send + Sync {
    async fn connect(
        &self,
        resume: Option<&ResumeState>,
    ) -> Result<Box<dyn DiscordGatewaySession>, GatewayConnectError>;
}

pub struct HttpGatewayConnector {
    config: DiscordConfig,
}

impl HttpGatewayConnector {
    pub fn new(config: DiscordConfig) -> Self {
        Self { config }
    }
}

#[async_trait]
impl DiscordGatewayConnector for HttpGatewayConnector {
    async fn connect(
        &self,
        resume: Option<&ResumeState>,
    ) -> Result<Box<dyn DiscordGatewaySession>, GatewayConnectError> {
        let url = match Url::parse(DISCORD_GATEWAY_URL) {
            Ok(url) => url,
            Err(_) => {
                return Err(GatewayConnectError::Recoverable(EmoError::Channel(
                    "Discord gateway URL is invalid".into(),
                )));
            }
        };
        connect_session_at(
            &url,
            self.config.token(),
            self.config.intents(),
            resume,
            false,
            HANDSHAKE_TIMEOUT,
        )
        .await
    }
}

/// Open a Discord gateway and complete IDENTIFY or RESUME. The production
/// connector uses only Discord's official endpoint. Tests may inject a local
/// `ws://` URL directly through this test seam; config never accepts endpoints.
#[doc(hidden)]
pub async fn connect_session(
    gateway_url: &str,
    token: &str,
    intents: u64,
    resume: Option<&ResumeState>,
) -> EmoResult<Box<dyn DiscordGatewaySession>> {
    connect_session_with_timeout(gateway_url, token, intents, resume, HANDSHAKE_TIMEOUT).await
}

#[doc(hidden)]
pub async fn connect_session_with_timeout(
    gateway_url: &str,
    token: &str,
    intents: u64,
    resume: Option<&ResumeState>,
    handshake_timeout: Duration,
) -> EmoResult<Box<dyn DiscordGatewaySession>> {
    connect_session_typed(gateway_url, token, intents, resume, handshake_timeout)
        .await
        .map_err(|error| match error {
            GatewayConnectError::Recoverable(error)
            | GatewayConnectError::SessionRejected(error)
            | GatewayConnectError::Fatal(error) => error,
        })
}

#[doc(hidden)]
pub async fn connect_session_typed(
    gateway_url: &str,
    token: &str,
    intents: u64,
    resume: Option<&ResumeState>,
    handshake_timeout: Duration,
) -> Result<Box<dyn DiscordGatewaySession>, GatewayConnectError> {
    let url = parse_gateway_url(gateway_url, true).map_err(GatewayConnectError::Recoverable)?;
    connect_session_at(&url, token, intents, resume, true, handshake_timeout).await
}

async fn connect_session_at(
    url: &Url,
    token: &str,
    intents: u64,
    resume: Option<&ResumeState>,
    test_endpoint: bool,
    handshake_timeout: Duration,
) -> Result<Box<dyn DiscordGatewaySession>, GatewayConnectError> {
    let url = if resuming_target(resume).is_some() {
        match resume.and_then(|state| state.resume_gateway_url.as_deref()) {
            Some(target) => parse_gateway_url(target, test_endpoint)
                .map_err(GatewayConnectError::Recoverable)?,
            None => url.clone(),
        }
    } else {
        url.clone()
    };
    timeout(
        handshake_timeout,
        establish_session(url, token, intents, resume, test_endpoint),
    )
    .await
    .map_err(|_| {
        GatewayConnectError::Recoverable(EmoError::Channel(
            "Discord gateway connection or handshake timed out".into(),
        ))
    })?
    .map(|session| session as Box<dyn DiscordGatewaySession>)
}

fn resuming_target(resume: Option<&ResumeState>) -> Option<&ResumeState> {
    resume.filter(|state| !state.session_id.is_empty())
}

fn parse_gateway_url(value: &str, test_endpoint: bool) -> EmoResult<Url> {
    let url = Url::parse(value)
        .map_err(|_| EmoError::Channel("Discord gateway URL is invalid".into()))?;
    let allowed = if test_endpoint {
        (url.scheme() == "ws"
            && matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]")))
            || (url.scheme() == "wss"
                && (url.host_str() == Some("gateway.discord.gg")
                    || url.host_str().is_some_and(|host| {
                        host.starts_with("gateway-") && host.ends_with(".discord.gg")
                    })))
    } else {
        url.scheme() == "wss"
            && (url.host_str() == Some("gateway.discord.gg")
                || url.host_str().is_some_and(|host| {
                    host.starts_with("gateway-") && host.ends_with(".discord.gg")
                }))
    };
    if !allowed
        || !url.username().is_empty()
        || url.password().is_some()
        || !matches!(url.path(), "" | "/")
        || url.fragment().is_some()
        || url
            .query_pairs()
            .any(|(key, _)| !matches!(key.as_ref(), "v" | "encoding" | "compress"))
    {
        return Err(EmoError::Channel(
            "Discord gateway URL is not an allowed endpoint".into(),
        ));
    }
    Ok(url)
}

async fn establish_session(
    mut url: Url,
    token: &str,
    intents: u64,
    resume: Option<&ResumeState>,
    test_endpoint: bool,
) -> Result<Box<HttpGatewaySession>, GatewayConnectError> {
    let resuming = resuming_target(resume);
    let websocket_config = WebSocketConfig::default()
        .max_message_size(Some(MAX_GATEWAY_FRAME_BYTES))
        .max_frame_size(Some(MAX_GATEWAY_FRAME_BYTES));
    let (mut socket, _) = connect_async_with_config(url.as_str(), Some(websocket_config), false)
        .await
        .map_err(|_| {
            GatewayConnectError::Recoverable(EmoError::Channel(
                "Discord gateway connection failed".into(),
            ))
        })?;
    let heartbeat_ms = wait_for_hello(&mut socket).await?;
    let heartbeat = Duration::from_millis(heartbeat_ms.clamp(MIN_HEARTBEAT_MS, MAX_HEARTBEAT_MS));
    if let Some(state) = resuming {
        send_json(
            &mut socket,
            &json!({"op": 6, "d": {"token": token, "session_id": state.session_id, "seq": state.seq}}),
        )
        .await
        .map_err(GatewayConnectError::Recoverable)?;
    } else {
        send_json(
            &mut socket,
            &json!({
                "op": 2,
                "d": {
                    "token": token,
                    "intents": intents,
                    "shard": [0, 1],
                    "properties": {"os": std::env::consts::OS, "browser": "emo", "device": "emo"},
                    "large_threshold": 50,
                    "compress": false
                }
            }),
        )
        .await
        .map_err(GatewayConnectError::Recoverable)?;
    }

    let (event_type, data, seq, resume_gateway_url) = wait_for_ready(&mut socket, resuming).await?;
    let session_id = match (resuming, event_type.as_str()) {
        (Some(state), "RESUMED") => state.session_id.to_owned(),
        (None, "READY") => data
            .get("session_id")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                GatewayConnectError::Recoverable(EmoError::Channel(
                    "Discord READY omitted its session id".into(),
                ))
            })?
            .to_owned(),
        _ => {
            return Err(GatewayConnectError::SessionRejected(EmoError::Channel(
                "Discord gateway rejected IDENTIFY or RESUME".into(),
            )));
        }
    };
    if resuming.is_none() {
        url = parse_gateway_url(&resume_gateway_url, test_endpoint)
            .map_err(GatewayConnectError::Recoverable)?;
    }
    // Keep the endpoint and negotiated query options, overriding server values
    // with the versions this adapter actually understands.
    {
        let mut pairs = url.query_pairs_mut();
        pairs
            .clear()
            .append_pair("v", "10")
            .append_pair("encoding", "json");
    }
    let seq = if resuming.is_some() {
        resume.and_then(|state| state.seq).or(seq)
    } else {
        seq
    };
    Ok(Box::new(HttpGatewaySession {
        socket,
        session_id,
        last_seq: seq,
        resume_gateway_url: url.to_string(),
        heartbeat,
        next_heartbeat: Instant::now() + heartbeat,
        ack_deadline: None,
        awaiting_ack: false,
    }))
}

async fn send_json(socket: &mut GatewaySocket, payload: &Value) -> EmoResult<()> {
    let text = serde_json::to_string(payload)
        .map_err(|_| EmoError::Channel("could not encode Discord gateway frame".into()))?;
    socket
        .send(Message::Text(text.into()))
        .await
        .map_err(|_| EmoError::Channel("Discord gateway send failed".into()))
}

async fn read_frame(socket: &mut GatewaySocket) -> EmoResult<DecodedFrame> {
    loop {
        let frame = socket
            .next()
            .await
            .ok_or_else(|| EmoError::Channel("Discord gateway closed without a frame".into()))?
            .map_err(|_| EmoError::Channel("Discord gateway frame failed".into()))?;
        match frame {
            Message::Text(text) => return decode_frame(&text),
            Message::Ping(payload) => {
                socket
                    .send(Message::Pong(payload))
                    .await
                    .map_err(|_| EmoError::Channel("Discord pong failed".into()))?;
            }
            Message::Close(frame) => {
                return Ok(DecodedFrame::Closed(
                    frame.map_or(0, |frame| u16::from(frame.code)),
                ));
            }
            _ => {}
        }
    }
}

async fn wait_for_hello(socket: &mut GatewaySocket) -> Result<u64, GatewayConnectError> {
    loop {
        match read_frame(socket)
            .await
            .map_err(GatewayConnectError::Recoverable)?
        {
            DecodedFrame::Hello { interval_ms } => return Ok(interval_ms),
            DecodedFrame::Ignore => {}
            DecodedFrame::Closed(code) => return Err(handshake_close_error(code)),
            _ => {
                return Err(GatewayConnectError::Recoverable(EmoError::Channel(
                    "Discord gateway expected HELLO before any other frame".into(),
                )));
            }
        }
    }
}

async fn wait_for_ready(
    socket: &mut GatewaySocket,
    resuming: Option<&ResumeState>,
) -> Result<(String, Value, Option<i64>, String), GatewayConnectError> {
    loop {
        match read_frame(socket)
            .await
            .map_err(GatewayConnectError::Recoverable)?
        {
            DecodedFrame::Dispatch {
                event_type,
                data,
                seq,
            } if event_type == "READY" || event_type == "RESUMED" => {
                let resume_gateway_url = if resuming.is_some() {
                    String::new()
                } else {
                    data.get("resume_gateway_url")
                        .and_then(Value::as_str)
                        .filter(|value| !value.is_empty())
                        .ok_or_else(|| {
                            GatewayConnectError::Recoverable(EmoError::Channel(
                                "Discord READY omitted its resume gateway URL".into(),
                            ))
                        })?
                        .to_owned()
                };
                return Ok((event_type, data, seq, resume_gateway_url));
            }
            DecodedFrame::Dispatch { .. } => {
                return Err(GatewayConnectError::Recoverable(EmoError::Channel(
                    "Discord gateway sent a dispatch before READY".into(),
                )));
            }
            DecodedFrame::Heartbeat => {
                send_json(socket, &json!({"op": 1, "d": null}))
                    .await
                    .map_err(GatewayConnectError::Recoverable)?;
            }
            DecodedFrame::HeartbeatAck | DecodedFrame::Hello { .. } | DecodedFrame::Ignore => {}
            DecodedFrame::InvalidSession { resumable: true } | DecodedFrame::Reconnect { .. } => {
                return Err(GatewayConnectError::Recoverable(EmoError::Channel(
                    "Discord gateway handshake was interrupted; resume state retained".into(),
                )));
            }
            DecodedFrame::InvalidSession { resumable: false } => {
                return Err(GatewayConnectError::SessionRejected(EmoError::Channel(
                    "Discord gateway rejected the session during handshake".into(),
                )));
            }
            DecodedFrame::Closed(code) => return Err(handshake_close_error(code)),
        }
    }
}

struct HttpGatewaySession {
    socket: GatewaySocket,
    session_id: String,
    last_seq: Option<i64>,
    resume_gateway_url: String,
    heartbeat: Duration,
    next_heartbeat: Instant,
    ack_deadline: Option<Instant>,
    awaiting_ack: bool,
}

enum Wake {
    Heartbeat,
    AckTimeout,
    Frame(Option<Result<Message, tokio_tungstenite::tungstenite::Error>>),
}

#[async_trait]
impl DiscordGatewaySession for HttpGatewaySession {
    fn session_id(&self) -> &str {
        &self.session_id
    }

    fn last_seq(&self) -> Option<i64> {
        self.last_seq
    }

    fn resume_gateway_url(&self) -> Option<&str> {
        Some(&self.resume_gateway_url)
    }

    async fn next(&mut self) -> EmoResult<DiscordStreamEvent> {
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
                        return Ok(DiscordStreamEvent::Reconnect { resume: true });
                    }
                    self.send_heartbeat().await?;
                    let now = Instant::now();
                    self.awaiting_ack = true;
                    self.next_heartbeat = now + self.heartbeat;
                    self.ack_deadline = Some(now + self.heartbeat);
                }
                Wake::AckTimeout => {
                    if self.awaiting_ack {
                        return Ok(DiscordStreamEvent::Reconnect { resume: true });
                    }
                    self.ack_deadline = None;
                }
                Wake::Frame(None) => {
                    return Err(EmoError::Channel("Discord gateway closed".into()));
                }
                Wake::Frame(Some(Err(_))) => {
                    return Err(EmoError::Channel("Discord gateway frame failed".into()));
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
                            return Ok(DiscordStreamEvent::Dispatch(GatewayEvent {
                                event_type,
                                data,
                            }));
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
                            return Ok(DiscordStreamEvent::Reconnect { resume });
                        }
                        DecodedFrame::InvalidSession { resumable } => {
                            return Ok(DiscordStreamEvent::Reconnect { resume: resumable });
                        }
                        DecodedFrame::Closed(_) => {}
                        DecodedFrame::Ignore => {}
                    },
                    Message::Ping(payload) => {
                        self.socket
                            .send(Message::Pong(payload))
                            .await
                            .map_err(|_| EmoError::Channel("Discord pong failed".into()))?;
                    }
                    Message::Close(frame) => {
                        return Ok(close_event(frame.map_or(0, |frame| u16::from(frame.code))));
                    }
                    Message::Pong(_) | Message::Binary(_) | Message::Frame(_) => {}
                },
            }
        }
    }
}

impl HttpGatewaySession {
    async fn send_heartbeat(&mut self) -> EmoResult<()> {
        send_json(&mut self.socket, &json!({"op": 1, "d": self.last_seq})).await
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
    InvalidSession {
        resumable: bool,
    },
    Closed(u16),
    Ignore,
}

pub(crate) fn decode_frame(text: &str) -> EmoResult<DecodedFrame> {
    let payload: Value = serde_json::from_str(text)
        .map_err(|_| EmoError::Channel("Discord frame is malformed".into()))?;
    let op = payload
        .get("op")
        .and_then(Value::as_u64)
        .ok_or_else(|| EmoError::Channel("Discord frame omitted its opcode".into()))?;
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
        9 => Ok(DecodedFrame::InvalidSession {
            resumable: payload.get("d").and_then(Value::as_bool).unwrap_or(false),
        }),
        10 => {
            let interval_ms = payload
                .pointer("/d/heartbeat_interval")
                .and_then(Value::as_u64)
                .ok_or_else(|| {
                    EmoError::Channel("Discord HELLO omitted its heartbeat interval".into())
                })?;
            Ok(DecodedFrame::Hello { interval_ms })
        }
        11 => Ok(DecodedFrame::HeartbeatAck),
        _ => Ok(DecodedFrame::Ignore),
    }
}

fn requires_new_session(code: u16) -> bool {
    matches!(code, 4006 | 4007 | 4009)
}

fn requires_fatal_handshake(code: u16) -> bool {
    matches!(code, 4004 | 4010..=4014)
}

fn handshake_close_error(code: u16) -> GatewayConnectError {
    let error = EmoError::Channel(format!("Discord gateway closed with code {code}"));
    if requires_fatal_handshake(code) {
        GatewayConnectError::Fatal(error)
    } else if requires_new_session(code) {
        GatewayConnectError::SessionRejected(error)
    } else {
        GatewayConnectError::Recoverable(error)
    }
}

fn close_event(code: u16) -> DiscordStreamEvent {
    match code {
        code if requires_fatal_handshake(code) => DiscordStreamEvent::Fatal(format!(
            "Discord gateway rejected authentication, sharding, version, or intents with code {code}"
        )),
        code if requires_new_session(code) => DiscordStreamEvent::Reconnect { resume: false },
        _ => DiscordStreamEvent::Reconnect { resume: true },
    }
}

/// Reconnect with bounded exponential backoff. A dispatch sequence is committed
/// only after queue delivery; a full bounded queue forces a resumable reconnect
/// so Discord replays the undelivered event. Transport failures retain resume
/// state; only explicit new-session-required responses clear it.
pub async fn run_gateway(
    connector: Arc<dyn DiscordGatewayConnector>,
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
                if changed.is_ok() && *stop.borrow() { break; }
                continue;
            }
            result = panic_safe_connect(&connector, resume.as_ref()) => result,
        };
        match connection {
            Ok(mut session) => {
                connected.store(true, Ordering::SeqCst);
                failures = 0;
                let session_id = session.session_id().to_owned();
                let resume_gateway_url = session.resume_gateway_url().map(str::to_owned);
                resume = Some(ResumeState {
                    session_id: session_id.clone(),
                    seq: session.last_seq(),
                    resume_gateway_url: resume_gateway_url.clone(),
                });
                loop {
                    let event = tokio::select! {
                        changed = stop.changed() => {
                            if changed.is_ok() && *stop.borrow() {
                                connected.store(false, Ordering::SeqCst);
                                return;
                            }
                            continue;
                        }
                        event = panic_safe_next(&mut session) => event,
                    };
                    match event {
                        Ok(DiscordStreamEvent::Dispatch(event)) => {
                            if sender.try_send(event).is_ok() {
                                resume = Some(ResumeState {
                                    session_id: session_id.clone(),
                                    seq: session.last_seq(),
                                    resume_gateway_url: resume_gateway_url.clone(),
                                });
                            } else {
                                tracing::warn!(
                                    "Discord event queue is full; reconnecting to replay missed events"
                                );
                                break;
                            }
                        }
                        Ok(DiscordStreamEvent::Reconnect { resume: keep }) => {
                            if keep {
                                resume = Some(ResumeState {
                                    session_id: session_id.clone(),
                                    seq: session.last_seq(),
                                    resume_gateway_url: resume_gateway_url.clone(),
                                });
                            } else {
                                resume = None;
                            }
                            break;
                        }
                        Ok(DiscordStreamEvent::Fatal(reason)) => {
                            tracing::error!(reason = %reason, "Discord gateway stopped");
                            connected.store(false, Ordering::SeqCst);
                            return;
                        }
                        Err(error) => {
                            tracing::warn!(error = %error, "Discord gateway session failed");
                            resume = Some(ResumeState {
                                session_id: session_id.clone(),
                                seq: session.last_seq(),
                                resume_gateway_url: resume_gateway_url.clone(),
                            });
                            break;
                        }
                    }
                }
            }
            Err(GatewayConnectError::Recoverable(error)) => {
                tracing::warn!(error = %error, "Discord gateway connection failed; will retry with retained resume state");
            }
            Err(GatewayConnectError::Fatal(error)) => {
                tracing::error!(error = %error, "Discord gateway connection failed fatally");
                break;
            }
            Err(GatewayConnectError::SessionRejected(error)) => {
                tracing::warn!(error = %error, "Discord gateway session was rejected; starting a new session");
                resume = None;
                failures = 0;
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
            },
            _ = tokio::time::sleep(delay) => {},
        };
    }
    connected.store(false, Ordering::SeqCst);
}

async fn panic_safe_connect(
    connector: &Arc<dyn DiscordGatewayConnector>,
    resume: Option<&ResumeState>,
) -> Result<Box<dyn DiscordGatewaySession>, GatewayConnectError> {
    match std::panic::AssertUnwindSafe(connector.connect(resume))
        .catch_unwind()
        .await
    {
        Ok(Ok(session)) => Ok(session),
        Ok(Err(error)) => Err(error),
        Err(_) => Err(GatewayConnectError::Recoverable(EmoError::Channel(
            "Discord gateway connector panicked".into(),
        ))),
    }
}

async fn panic_safe_next(
    session: &mut Box<dyn DiscordGatewaySession>,
) -> EmoResult<DiscordStreamEvent> {
    match std::panic::AssertUnwindSafe(session.next())
        .catch_unwind()
        .await
    {
        Ok(event) => event,
        Err(_) => Err(EmoError::Channel("Discord gateway session panicked".into())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_discord_frames_and_redacts_debug() {
        assert!(matches!(
            decode_frame(r#"{"op":10,"d":{"heartbeat_interval":41250}}"#).unwrap(),
            DecodedFrame::Hello {
                interval_ms: 41_250
            }
        ));
        match decode_frame(r#"{"op":0,"s":42,"t":"MESSAGE_CREATE","d":{"content":"secret"}}"#)
            .unwrap()
        {
            DecodedFrame::Dispatch {
                event_type,
                seq,
                data,
            } => {
                assert_eq!(event_type, "MESSAGE_CREATE");
                assert_eq!(seq, Some(42));
                assert_eq!(data["content"], "secret");
            }
            other => panic!("unexpected frame: {other:?}"),
        }
        assert!(matches!(
            decode_frame(r#"{"op":9,"d":true}"#).unwrap(),
            DecodedFrame::InvalidSession { resumable: true }
        ));
        assert!(matches!(
            decode_frame(r#"{"op":11}"#).unwrap(),
            DecodedFrame::HeartbeatAck
        ));
        let event = GatewayEvent {
            event_type: "MESSAGE_CREATE".into(),
            data: json!({"content": "must-not-appear"}),
        };
        assert!(!format!("{event:?}").contains("must-not-appear"));
    }

    #[test]
    fn production_gateway_urls_are_limited_to_official_discord_hosts() {
        for allowed in [
            "wss://gateway.discord.gg",
            "wss://gateway-us-east1-b.discord.gg/?v=10&encoding=json",
        ] {
            assert!(parse_gateway_url(allowed, false).is_ok());
        }
        for rejected in [
            "ws://gateway.discord.gg",
            "wss://example.invalid",
            "wss://gateway.discord.gg.example.invalid",
            "wss://user:secret@gateway.discord.gg",
            "wss://gateway.discord.gg/custom",
            "wss://gateway.discord.gg/#fragment",
            "wss://gateway.discord.gg/?token=secret",
        ] {
            assert!(
                parse_gateway_url(rejected, false).is_err(),
                "accepted {rejected}"
            );
        }
    }

    #[test]
    fn close_codes_choose_resume_or_terminal() {
        assert!(matches!(
            close_event(4009),
            DiscordStreamEvent::Reconnect { resume: false }
        ));
        assert!(matches!(
            close_event(4000),
            DiscordStreamEvent::Reconnect { resume: true }
        ));
        assert!(matches!(close_event(4004), DiscordStreamEvent::Fatal(_)));
        assert!(matches!(close_event(4014), DiscordStreamEvent::Fatal(_)));
    }

    #[test]
    fn handshake_close_codes_distinguish_retry_rejection_and_fatal() {
        for code in [4006, 4007, 4009] {
            assert!(matches!(
                handshake_close_error(code),
                GatewayConnectError::SessionRejected(_)
            ));
        }
        for code in [4000, 4001, 4008, 4015] {
            assert!(matches!(
                handshake_close_error(code),
                GatewayConnectError::Recoverable(_)
            ));
        }
        for code in [4004, 4010, 4014] {
            assert!(matches!(
                handshake_close_error(code),
                GatewayConnectError::Fatal(_)
            ));
        }
    }
}
