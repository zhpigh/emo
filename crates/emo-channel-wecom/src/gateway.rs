use std::fmt;
use std::future::pending;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use emo_core::{EmoError, EmoResult};
use futures_util::{FutureExt, SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::{Instant, sleep_until, timeout};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async_with_config};
use url::Url;

use crate::config::WecomConfig;

const MAX_GATEWAY_FRAME_BYTES: usize = 2 * 1024 * 1024;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(20);
pub(crate) const COMMAND_TIMEOUT: Duration = Duration::from_secs(20);
pub const DEFAULT_PING_INTERVAL: Duration = Duration::from_secs(30);
pub const EVENT_QUEUE_CAPACITY: usize = 1_024;
pub const COMMAND_QUEUE_CAPACITY: usize = 64;

type GatewaySocket = WebSocketStream<MaybeTlsStream<TcpStream>>;

static REQUEST_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Correlation identifier for one request. It contains no credentials or
/// message content and is safe to log if that ever becomes necessary.
pub(crate) fn next_request_id(prefix: &str) -> String {
    let counter = REQUEST_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("emo-{}-{prefix}-{counter}", std::process::id())
}

/// One command sent over the shared long-connection socket. The response is
/// matched by `headers.req_id`; bodies and responses are never logged.
pub struct GatewayCommand {
    pub cmd: String,
    pub req_id: String,
    pub body: Value,
    pub response: oneshot::Sender<EmoResult<()>>,
}

/// An inbound callback. The body is untrusted platform data and must not be
/// logged; [`fmt::Debug`] deliberately redacts it.
#[derive(Clone)]
pub struct GatewayEvent {
    pub req_id: String,
    pub cmd: String,
    pub body: Value,
}

impl fmt::Debug for GatewayEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GatewayEvent")
            .field("req_id", &self.req_id)
            .field("cmd", &self.cmd)
            .field("body", &"<redacted>")
            .finish()
    }
}

#[derive(Clone)]
pub enum WecomStreamEvent {
    Callback(GatewayEvent),
    Reconnect,
    Fatal(String),
}

impl fmt::Debug for WecomStreamEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Callback(event) => f.debug_tuple("Callback").field(event).finish(),
            Self::Reconnect => f.write_str("Reconnect"),
            Self::Fatal(reason) => f.debug_tuple("Fatal").field(reason).finish(),
        }
    }
}

#[async_trait]
pub trait WecomGatewaySession: Send {
    async fn next(&mut self) -> EmoResult<WecomStreamEvent>;
}

#[async_trait]
pub trait WecomGatewayConnector: Send + Sync {
    async fn connect(
        &self,
        commands: Arc<tokio::sync::Mutex<mpsc::Receiver<GatewayCommand>>>,
    ) -> EmoResult<Box<dyn WecomGatewaySession>>;
}

pub struct WssGatewayConnector {
    config: WecomConfig,
}

impl WssGatewayConnector {
    pub fn new(config: WecomConfig) -> EmoResult<Self> {
        config.validate()?;
        Ok(Self { config })
    }
}

#[async_trait]
impl WecomGatewayConnector for WssGatewayConnector {
    async fn connect(
        &self,
        commands: Arc<tokio::sync::Mutex<mpsc::Receiver<GatewayCommand>>>,
    ) -> EmoResult<Box<dyn WecomGatewaySession>> {
        connect_session(
            self.config.ws_url(),
            self.config.bot_id(),
            self.config.bot_secret().as_str(),
            DEFAULT_PING_INTERVAL,
            commands,
        )
        .await
    }
}

/// Open the outbound WebSocket, subscribe, and return a session that owns the
/// socket. Shared by the production connector and the loopback tests.
pub(crate) async fn connect_session(
    url: &str,
    bot_id: &str,
    secret: &str,
    ping_interval: Duration,
    commands: Arc<tokio::sync::Mutex<mpsc::Receiver<GatewayCommand>>>,
) -> EmoResult<Box<dyn WecomGatewaySession>> {
    let url =
        Url::parse(url).map_err(|_| EmoError::Channel("WeCom gateway URL is invalid".into()))?;
    if !matches!(url.scheme(), "wss" | "ws")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(EmoError::Channel(
            "WeCom gateway URL must be an absolute WebSocket URL".into(),
        ));
    }
    // Test-only loopback `ws:` URLs are injected directly by tests, never by
    // WecomConfig. The subscribe body carrying the bot secret is built only
    // after this endpoint check; production config restricts WSS to the
    // official host before a connector is constructed.
    let websocket_config = WebSocketConfig::default()
        .max_message_size(Some(MAX_GATEWAY_FRAME_BYTES))
        .max_frame_size(Some(MAX_GATEWAY_FRAME_BYTES));
    let (mut socket, _) = connect_async_with_config(url.as_str(), Some(websocket_config), false)
        .await
        .map_err(|_| EmoError::Channel("WeCom gateway connection failed".into()))?;

    let req_id = next_request_id("subscribe");
    let subscribe = json!({
        "cmd": "aibot_subscribe",
        "headers": { "req_id": &req_id },
        "body": { "bot_id": bot_id, "secret": secret },
    });
    send_json(&mut socket, &subscribe, "subscribe").await?;

    timeout(HANDSHAKE_TIMEOUT, await_subscribe(&mut socket, &req_id))
        .await
        .map_err(|_| EmoError::Channel("WeCom gateway subscribe timed out".into()))??;

    Ok(Box::new(WssGatewaySession {
        socket,
        commands,
        ping_interval,
        next_ping: Instant::now() + ping_interval,
        pending_ping: None,
        ping_deadline: None,
        pending_command: None,
    }))
}

async fn await_subscribe(socket: &mut GatewaySocket, expected: &str) -> EmoResult<()> {
    loop {
        match read_frame(socket).await? {
            DecodedFrame::Response { req_id, errcode } => {
                if req_id != expected {
                    continue;
                }
                if errcode == 0 {
                    return Ok(());
                }
                return Err(EmoError::Channel(format!(
                    "WeCom subscribe failed with error code {errcode}"
                )));
            }
            DecodedFrame::Callback { .. } => {
                return Err(EmoError::Channel(
                    "WeCom gateway sent a callback before subscribe completed".into(),
                ));
            }
            DecodedFrame::Ignore => {}
        }
    }
}

struct PendingCommand {
    cmd: String,
    req_id: String,
    response: oneshot::Sender<EmoResult<()>>,
    deadline: Instant,
}

struct WssGatewaySession {
    socket: GatewaySocket,
    commands: Arc<tokio::sync::Mutex<mpsc::Receiver<GatewayCommand>>>,
    ping_interval: Duration,
    next_ping: Instant,
    pending_ping: Option<String>,
    ping_deadline: Option<Instant>,
    pending_command: Option<PendingCommand>,
}

impl WssGatewaySession {
    async fn send_ping(&mut self) -> EmoResult<()> {
        let req_id = next_request_id("ping");
        send_json(
            &mut self.socket,
            &json!({ "cmd": "ping", "headers": { "req_id": &req_id } }),
            "ping",
        )
        .await?;
        let deadline = Instant::now() + self.ping_interval;
        self.pending_ping = Some(req_id);
        self.next_ping = deadline;
        self.ping_deadline = Some(deadline);
        Ok(())
    }
}

#[async_trait]
impl WecomGatewaySession for WssGatewaySession {
    async fn next(&mut self) -> EmoResult<WecomStreamEvent> {
        loop {
            let command_future = {
                let commands = Arc::clone(&self.commands);
                let waiting = self.pending_command.is_some();
                async move {
                    if waiting {
                        pending::<Option<GatewayCommand>>().await
                    } else {
                        commands.lock().await.recv().await
                    }
                }
            };
            let ping_deadline = self.ping_deadline;
            let command_deadline = self
                .pending_command
                .as_ref()
                .map(|pending| pending.deadline);
            let next_ping = self.next_ping;
            // One deadline branch handles the pending heartbeat. The next-ping
            // branch below schedules it and never duplicates the timeout path.
            let ping_timeout_active = self.pending_ping.is_some();

            tokio::select! {
                _ = sleep_until(next_ping) => {
                    if ping_timeout_active {
                        // The previous heartbeat was never acknowledged.
                        return Ok(WecomStreamEvent::Reconnect);
                    }
                    self.send_ping().await?;
                }
                _ = async move {
                    if ping_timeout_active {
                        if let Some(deadline) = ping_deadline {
                            sleep_until(deadline).await;
                        } else {
                            pending::<()>().await;
                        }
                    } else {
                        pending::<()>().await;
                    }
                } => {
                    return Ok(WecomStreamEvent::Reconnect);
                }
                _ = async move {
                    match command_deadline {
                        Some(deadline) => sleep_until(deadline).await,
                        None => pending::<()>().await,
                    }
                } => {
                    if let Some(pending) = self.pending_command.take() {
                        let _ = pending.response.send(Err(EmoError::Channel(
                            "WeCom gateway response timed out".into(),
                        )));
                    }
                }
                command = command_future => {
                    let Some(command) = command else {
                        return Err(EmoError::Channel(
                            "WeCom gateway command channel closed".into(),
                        ));
                    };
                    let frame = json!({
                        "cmd": &command.cmd,
                        "headers": { "req_id": &command.req_id },
                        "body": &command.body,
                    });
                    match send_json(&mut self.socket, &frame, &command.cmd).await {
                        Ok(()) => {
                            self.pending_command = Some(PendingCommand {
                                cmd: command.cmd,
                                req_id: command.req_id,
                                response: command.response,
                                deadline: Instant::now() + COMMAND_TIMEOUT,
                            });
                        }
                        Err(error) => {
                            let _ = command.response.send(Err(error));
                        }
                    }
                }
                frame = self.socket.next() => {
                    match frame {
                        None => return Ok(WecomStreamEvent::Reconnect),
                        Some(Err(_)) => return Ok(WecomStreamEvent::Reconnect),
                        Some(Ok(Message::Text(text))) => {
                            match decode_frame(&text)? {
                                DecodedFrame::Response { req_id, errcode } => {
                                    let matched = self
                                        .pending_command
                                        .as_ref()
                                        .is_some_and(|pending| pending.req_id == req_id);
                                    if matched {
                                        let Some(pending) = self.pending_command.take() else {
                                            continue;
                                        };
                                        let result = if errcode == 0 {
                                            Ok(())
                                        } else {
                                            Err(command_error(&pending.cmd, errcode))
                                        };
                                        let _ = pending.response.send(result);
                                        continue;
                                    }
                                    if self.pending_ping.as_deref() == Some(req_id.as_str()) {
                                        self.pending_ping = None;
                                        self.ping_deadline = None;
                                        if errcode != 0 {
                                            return Ok(WecomStreamEvent::Reconnect);
                                        }
                                        continue;
                                    }
                                    // An unmatched response can happen after a
                                    // reconnect. Keep the socket alive instead
                                    // of turning stale traffic into a fatal
                                    // session error.
                                    tracing::warn!(
                                        req_id_prefix = %log_prefix(&req_id),
                                        "WeCom gateway response has no matching request"
                                    );
                                }
                                DecodedFrame::Callback { req_id, cmd, body } => {
                                    if cmd == "aibot_event_callback"
                                        && is_disconnect_event(&body)
                                    {
                                        return Ok(WecomStreamEvent::Reconnect);
                                    }
                                    return Ok(WecomStreamEvent::Callback(GatewayEvent {
                                        req_id,
                                        cmd,
                                        body,
                                    }));
                                }
                                DecodedFrame::Ignore => {}
                            }
                        }
                        Some(Ok(Message::Ping(payload))) => {
                            self.socket
                                .send(Message::Pong(payload))
                                .await
                                .map_err(|_| {
                                    EmoError::Channel("WeCom gateway pong failed".into())
                                })?;
                        }
                        Some(Ok(Message::Close(_))) => {
                            return Ok(WecomStreamEvent::Reconnect);
                        }
                        Some(Ok(_)) => {}
                    }
                }
            }
        }
    }
}

pub(crate) fn command_error(cmd: &str, errcode: i64) -> EmoError {
    EmoError::Channel(format!("WeCom {cmd} failed with error code {errcode}"))
}

/// Log-safe prefix of a server-supplied identifier.
///
/// The value is untrusted, so it may contain any UTF-8. Byte slicing can land
/// inside a multi-byte character and panic, which would kill the gateway task
/// and leave the channel reporting a stale connected state. Truncate on a
/// character boundary and drop anything that is not printable ASCII, so the
/// result is always safe to index and to log.
pub(crate) fn log_prefix(value: &str) -> String {
    let mut out = String::with_capacity(8);
    for ch in value.chars() {
        if out.len() >= 8 {
            break;
        }
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            out.push(ch);
        } else {
            out.push('.');
        }
    }
    out
}

fn is_disconnect_event(body: &Value) -> bool {
    body.pointer("/event/eventtype")
        .and_then(Value::as_str)
        .or_else(|| body.get("eventtype").and_then(Value::as_str))
        == Some("disconnected_event")
}

async fn send_json(socket: &mut GatewaySocket, payload: &Value, label: &str) -> EmoResult<()> {
    let text = serde_json::to_string(payload)
        .map_err(|_| EmoError::Channel("could not encode WeCom gateway frame".into()))?;
    socket
        .send(Message::Text(text.into()))
        .await
        .map_err(|_| EmoError::Channel(format!("WeCom {label} send failed")))
}

async fn read_frame(socket: &mut GatewaySocket) -> EmoResult<DecodedFrame> {
    loop {
        let frame = socket
            .next()
            .await
            .ok_or_else(|| EmoError::Channel("WeCom gateway closed during handshake".into()))?
            .map_err(|_| EmoError::Channel("WeCom gateway frame failed".into()))?;
        match frame {
            Message::Text(text) => return decode_frame(&text),
            Message::Ping(payload) => {
                socket
                    .send(Message::Pong(payload))
                    .await
                    .map_err(|_| EmoError::Channel("WeCom gateway pong failed".into()))?;
            }
            Message::Close(_) => {
                return Err(EmoError::Channel(
                    "WeCom gateway closed during handshake".into(),
                ));
            }
            _ => {}
        }
    }
}

#[derive(Debug)]
pub(crate) enum DecodedFrame {
    Response {
        req_id: String,
        errcode: i64,
    },
    Callback {
        req_id: String,
        cmd: String,
        body: Value,
    },
    Ignore,
}

pub(crate) fn decode_frame(text: &str) -> EmoResult<DecodedFrame> {
    let payload: Value = serde_json::from_str(text)
        .map_err(|_| EmoError::Channel("WeCom gateway frame is malformed".into()))?;
    let req_id = payload
        .pointer("/headers/req_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    // Command responses (including ones that echo a `cmd`) must be classified
    // before callbacks: they ack pending commands and must never be delivered
    // as inbound events.
    if let Some(errcode) = payload.get("errcode") {
        let errcode = errcode
            .as_i64()
            .ok_or_else(|| EmoError::Channel("WeCom gateway response is malformed".into()))?;
        return Ok(DecodedFrame::Response { req_id, errcode });
    }
    if let Some(cmd) = payload.get("cmd").and_then(Value::as_str) {
        if cmd.is_empty() || cmd == "ping" || cmd == "pong" {
            return Ok(DecodedFrame::Ignore);
        }
        return Ok(DecodedFrame::Callback {
            req_id,
            cmd: cmd.to_owned(),
            body: payload.get("body").cloned().unwrap_or(Value::Null),
        });
    }
    Ok(DecodedFrame::Ignore)
}

/// Run one reconnecting gateway task. A successful subscribe resets the retry
/// budget; fatal events stop the task. Queued commands wait for the next
/// connection and time out in the transport if it never arrives.
///
/// Every iteration is panic-safe: a panic in frame handling or in a connector
/// is caught, the connected state is cleared, and the task reconnects. A
/// crashed gateway must never leave the channel reporting `connected = true`.
pub async fn run_gateway(
    connector: Arc<dyn WecomGatewayConnector>,
    sender: mpsc::Sender<GatewayEvent>,
    connected: Arc<AtomicBool>,
    commands: Arc<tokio::sync::Mutex<mpsc::Receiver<GatewayCommand>>>,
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
            result = panic_safe_connect(&connector, &commands) => result,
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
                        event = panic_safe_next(&mut session) => event,
                    };
                    match event {
                        Ok(WecomStreamEvent::Callback(event)) => {
                            // Bounded queue with explicit backpressure: wait for
                            // room instead of acking and silently dropping an
                            // event. Shutdown still interrupts the wait.
                            if sender.send(event).await.is_err() {
                                tracing::warn!("WeCom event consumer is gone; stopping gateway");
                                connected.store(false, Ordering::SeqCst);
                                return;
                            }
                        }
                        Ok(WecomStreamEvent::Reconnect) => break,
                        Ok(WecomStreamEvent::Fatal(reason)) => {
                            tracing::error!(reason = %reason, "WeCom gateway stopped");
                            connected.store(false, Ordering::SeqCst);
                            return;
                        }
                        Err(error) => {
                            tracing::warn!(error = %error, "WeCom gateway session failed");
                            break;
                        }
                    }
                }
                // A session has ended (malformed frame, disconnect event, or
                // panic). Do not report it connected while the next connection
                // is still opening or waiting for its subscribe acknowledgement.
                connected.store(false, Ordering::SeqCst);
            }
            Err(error) => {
                tracing::warn!(error = %error, "WeCom gateway connection failed");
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

/// Open a connection without letting a panic in the connector escape.
async fn panic_safe_connect(
    connector: &Arc<dyn WecomGatewayConnector>,
    commands: &Arc<tokio::sync::Mutex<mpsc::Receiver<GatewayCommand>>>,
) -> EmoResult<Box<dyn WecomGatewaySession>> {
    let result = std::panic::AssertUnwindSafe(connector.connect(Arc::clone(commands)))
        .catch_unwind()
        .await;
    match result {
        Ok(Ok(session)) => Ok(session),
        Ok(Err(error)) => Err(error),
        Err(_) => Err(EmoError::Channel("WeCom gateway connector panicked".into())),
    }
}

/// Read the next session event without letting a panic in frame handling
/// escape. A panic is treated as a session failure so the caller reconnects.
async fn panic_safe_next(
    session: &mut Box<dyn WecomGatewaySession>,
) -> EmoResult<WecomStreamEvent> {
    let result = std::panic::AssertUnwindSafe(session.next())
        .catch_unwind()
        .await;
    match result {
        Ok(event) => event,
        Err(_) => Err(EmoError::Channel("WeCom gateway session panicked".into())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_responses_callbacks_and_ignored_frames() {
        let response =
            decode_frame(r#"{"headers":{"req_id":"r1"},"errcode":0,"errmsg":"ok"}"#).unwrap();
        match response {
            DecodedFrame::Response { req_id, errcode } => {
                assert_eq!(req_id, "r1");
                assert_eq!(errcode, 0);
            }
            other => panic!("expected response, got {other:?}"),
        }

        // A command response that echoes `cmd` must still be a response, not
        // an inbound callback.
        let cmd_response = decode_frame(
            r#"{"cmd":"aibot_send_msg","headers":{"req_id":"r2"},"errcode":0,"errmsg":"ok"}"#,
        )
        .unwrap();
        match cmd_response {
            DecodedFrame::Response { req_id, errcode } => {
                assert_eq!(req_id, "r2");
                assert_eq!(errcode, 0);
            }
            other => panic!("expected command response, got {other:?}"),
        }

        let failed_response = decode_frame(
            r#"{"cmd":"aibot_respond_msg","headers":{"req_id":"r3"},"errcode":40058,"errmsg":"internal detail"}"#,
        )
        .unwrap();
        match failed_response {
            DecodedFrame::Response { req_id, errcode } => {
                assert_eq!(req_id, "r3");
                assert_eq!(errcode, 40058);
            }
            other => panic!("expected failed command response, got {other:?}"),
        }

        let callback = decode_frame(
            r#"{"cmd":"aibot_msg_callback","headers":{"req_id":"cb"},"body":{"msgid":"m","text":{"content":"secret"}}}"#,
        )
        .unwrap();
        match callback {
            DecodedFrame::Callback { req_id, cmd, body } => {
                assert_eq!(req_id, "cb");
                assert_eq!(cmd, "aibot_msg_callback");
                assert_eq!(body["msgid"], "m");
            }
            other => panic!("expected genuine callback, got {other:?}"),
        }

        assert!(matches!(
            decode_frame(r#"{"cmd":"ping","headers":{"req_id":"p"}}"#).unwrap(),
            DecodedFrame::Ignore
        ));
        assert!(matches!(
            decode_frame(r#"{"unexpected":true}"#).unwrap(),
            DecodedFrame::Ignore
        ));
        assert!(decode_frame("not json").is_err());
        assert!(decode_frame(r#"{"headers":{},"errcode":"bad"}"#).is_err());
    }

    #[test]
    fn identifies_disconnect_events_without_logging_the_body() {
        assert!(is_disconnect_event(
            &json!({ "event": { "eventtype": "disconnected_event" } })
        ));
        assert!(is_disconnect_event(
            &json!({ "eventtype": "disconnected_event" })
        ));
        assert!(!is_disconnect_event(
            &json!({ "event": { "eventtype": "enter_chat" } })
        ));

        let event = GatewayEvent {
            req_id: "r".into(),
            cmd: "aibot_msg_callback".into(),
            body: json!({ "text": { "content": "must-not-appear" } }),
        };
        assert!(!format!("{event:?}").contains("must-not-appear"));
    }

    #[test]
    fn request_ids_are_unique_and_content_free() {
        let first = next_request_id("ping");
        let second = next_request_id("ping");
        assert_ne!(first, second);
        assert!(first.starts_with("emo-"));
        assert!(!first.contains("secret"));
    }
}
