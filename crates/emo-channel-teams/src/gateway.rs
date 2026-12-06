use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use emo_core::{EmoError, EmoResult, InboundMessage};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use tokio::net::TcpStream;
use tokio::sync::{Notify, mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep_until, timeout};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async_with_config};

use crate::auth::{AccessToken, EntraTokenClient, HTTP_TIMEOUT, bounded_response};
use crate::channel::parse_activity;
use crate::config::TeamsConfig;
use crate::endpoint::SignalREndpoint;
use crate::protocol::{
    ActivityFrame, HubFrame, MAX_SIGNALR_FRAME_BYTES, RECORD_SEPARATOR, encode_client_result,
    encode_ping, handshake, parse_frames,
};

pub(crate) const EVENT_QUEUE_CAPACITY: usize = 32;
const OPEN_TIMEOUT: Duration = Duration::from_secs(85);
const READY_TIMEOUT: Duration = Duration::from_secs(30);
const WRITE_TIMEOUT: Duration = Duration::from_secs(2);
const PING_INTERVAL: Duration = Duration::from_secs(15);
const SERVER_TIMEOUT: Duration = Duration::from_secs(30);
const DRAIN_IDLE_TIME: Duration = Duration::from_secs(5);
const MAX_BACKOFF: Duration = Duration::from_secs(15);

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectError {
    Unauthorized,
    Forbidden,
    RateLimited(Option<Duration>),
    Protocol,
    Transport,
}

impl ConnectError {
    pub(crate) fn check_response(
        response: &reqwest::Response,
        invalid_client_is_fatal: bool,
    ) -> Result<(), Self> {
        match response.status().as_u16() {
            200..=299 => Ok(()),
            400 if invalid_client_is_fatal => Err(Self::Unauthorized),
            401 => Err(Self::Unauthorized),
            403 => Err(Self::Forbidden),
            429 => Err(Self::RateLimited(retry_after(response.headers()))),
            _ => Err(Self::Transport),
        }
    }

    fn is_fatal(self) -> bool {
        matches!(self, Self::Unauthorized | Self::Forbidden)
    }
}

impl std::fmt::Display for ConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Unauthorized => "Teams rejected the bot credentials",
            Self::Forbidden => "Teams denied the operation (403)",
            Self::RateLimited(_) => "Teams rate limited the request (429)",
            Self::Protocol => "Teams returned an invalid or unsupported response",
            Self::Transport => "Teams connection or request failed",
        })
    }
}

impl From<ConnectError> for EmoError {
    fn from(value: ConnectError) -> Self {
        Self::Channel(value.to_string())
    }
}

fn retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    headers
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .parse::<u64>()
        .ok()
        .map(|seconds| Duration::from_secs(seconds.clamp(1, 86_400)))
}

#[async_trait]
pub trait TeamsSocketSession: Send {
    async fn next_activity(&mut self) -> EmoResult<Option<ActivityFrame>>;
    async fn acknowledge(&mut self, activity: &ActivityFrame, status: u16) -> EmoResult<()>;
    fn refresh(&self) -> Option<(Instant, String)> {
        None
    }
    fn terminal_close(&self) -> bool {
        false
    }
    async fn close(&mut self) {}
}

#[async_trait]
pub trait TeamsConnector: Send + Sync {
    /// Returns only after the authenticated SocketReady signal.
    async fn connect(
        &self,
        replaces: Option<&str>,
    ) -> Result<Box<dyn TeamsSocketSession>, ConnectError>;
}

pub(crate) struct AcsConnector {
    config: TeamsConfig,
    tokens: Arc<EntraTokenClient>,
    client: reqwest::Client,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AcsResponse {
    url: String,
    access_token: String,
    expires_in: u64,
    protocol_version: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SignalRResponse {
    connection_token: String,
    negotiate_version: u64,
    available_transports: Vec<SignalRTransport>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SignalRTransport {
    transport: String,
    transfer_formats: Vec<String>,
}

impl AcsConnector {
    pub(crate) fn new(
        config: TeamsConfig,
        tokens: Arc<EntraTokenClient>,
        client: reqwest::Client,
    ) -> Self {
        Self {
            config,
            tokens,
            client,
        }
    }

    async fn open(&self, replaces: Option<&str>) -> Result<AcsSession, ConnectError> {
        let token = self.tokens.acquire().await?;
        let mut request = self
            .client
            .post(
                self.config
                    .connect_endpoint()
                    .map_err(|_| ConnectError::Protocol)?,
            )
            .bearer_auth(token.expose())
            .header(reqwest::header::CONTENT_LENGTH, "0");
        if let Some(id) = replaces {
            request = request.header("x-ms-socket-replaces-connection-id", id);
        }
        let response = request.send().await.map_err(|_| ConnectError::Transport)?;
        let negotiated_at = Instant::now();
        ConnectError::check_response(&response, false)?;
        let AcsResponse {
            url,
            access_token,
            expires_in,
            protocol_version,
        } = serde_json::from_slice(&bounded_response(response).await?)
            .map_err(|_| ConnectError::Protocol)?;
        let access_token = AccessToken::new(access_token).ok_or(ConnectError::Protocol)?;
        if protocol_version != 1 || !(10..=86_400).contains(&expires_in) {
            return Err(ConnectError::Protocol);
        }
        let endpoint = SignalREndpoint::parse(&url).map_err(|_| ConnectError::Protocol)?;
        let mut negotiate_url = endpoint.url().clone();
        negotiate_url.set_path("/client/negotiate");
        negotiate_url
            .query_pairs_mut()
            .append_pair("negotiateVersion", "1");
        let response = self
            .client
            .post(negotiate_url)
            .bearer_auth(access_token.expose())
            .header(reqwest::header::CONTENT_LENGTH, "0")
            .send()
            .await
            .map_err(|_| ConnectError::Transport)?;
        // A failed one-socket token is retried with a fresh ACS negotiation, not
        // interpreted as an owner credential failure.
        if !response.status().is_success() {
            return Err(ConnectError::Transport);
        }
        let hub: SignalRResponse = serde_json::from_slice(&bounded_response(response).await?)
            .map_err(|_| ConnectError::Protocol)?;
        if hub.negotiate_version != 1
            || !valid_connection_id(&hub.connection_token)
            || !hub.available_transports.iter().any(|t| {
                t.transport == "WebSockets" && t.transfer_formats.iter().any(|f| f == "Text")
            })
        {
            return Err(ConnectError::Protocol);
        }
        let mut url = endpoint.url().clone();
        url.set_scheme("wss").map_err(|_| ConnectError::Protocol)?;
        url.query_pairs_mut()
            .append_pair("id", &hub.connection_token);
        let mut request = url
            .as_str()
            .into_client_request()
            .map_err(|_| ConnectError::Protocol)?;
        let mut authorization = format!("Bearer {}", access_token.expose())
            .parse::<reqwest::header::HeaderValue>()
            .map_err(|_| ConnectError::Protocol)?;
        authorization.set_sensitive(true);
        request
            .headers_mut()
            .insert(reqwest::header::AUTHORIZATION, authorization);
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_SIGNALR_FRAME_BYTES))
            .max_frame_size(Some(MAX_SIGNALR_FRAME_BYTES));
        let (socket, _) = timeout(
            HTTP_TIMEOUT,
            connect_async_with_config(request, Some(config), false),
        )
        .await
        .map_err(|_| ConnectError::Transport)?
        .map_err(|_| ConnectError::Transport)?;
        let mut session = AcsSession {
            socket,
            buffer: String::new(),
            pending: VecDeque::new(),
            last_read: Instant::now(),
            next_ping: Instant::now() + PING_INTERVAL,
            bot_key: self.config.client_id().to_owned(),
            connection_id: String::new(),
            refresh_at: negotiated_at + Duration::from_secs(expires_in - 60.min(expires_in / 2)),
            terminal_close: false,
        };
        timeout(HTTP_TIMEOUT, session.handshake())
            .await
            .map_err(|_| ConnectError::Transport)??;
        timeout(READY_TIMEOUT, session.wait_ready())
            .await
            .map_err(|_| ConnectError::Transport)??;
        Ok(session)
    }
}

#[async_trait]
impl TeamsConnector for AcsConnector {
    async fn connect(
        &self,
        replaces: Option<&str>,
    ) -> Result<Box<dyn TeamsSocketSession>, ConnectError> {
        Ok(Box::new(self.open(replaces).await?))
    }
}

fn valid_connection_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 512
        && id.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'=' | b'+' | b'/')
        })
}

fn ready_id<'a>(frame: &'a serde_json::Value, bot_key: &str) -> Option<&'a str> {
    if frame.get("protocolVersion")?.as_u64()? != 1
        || !frame.get("botKey")?.as_str()?.eq_ignore_ascii_case(bot_key)
    {
        return None;
    }
    frame
        .get("connectionId")?
        .as_str()
        .filter(|id| valid_connection_id(id))
}

struct AcsSession {
    socket: Socket,
    buffer: String,
    pending: VecDeque<HubFrame>,
    last_read: Instant,
    next_ping: Instant,
    bot_key: String,
    connection_id: String,
    refresh_at: Instant,
    terminal_close: bool,
}

impl AcsSession {
    async fn handshake(&mut self) -> Result<(), ConnectError> {
        self.write(Message::Text(handshake().into()))
            .await
            .map_err(|_| ConnectError::Transport)?;
        loop {
            let message = self
                .socket
                .next()
                .await
                .ok_or(ConnectError::Transport)?
                .map_err(|_| ConnectError::Transport)?;
            match message {
                Message::Text(text) => {
                    if self.buffer.len() + text.len() > MAX_SIGNALR_FRAME_BYTES {
                        return Err(ConnectError::Protocol);
                    }
                    self.buffer.push_str(&text);
                    if let Some(index) = self.buffer.find(RECORD_SEPARATOR) {
                        let reply: serde_json::Value = serde_json::from_str(&self.buffer[..index])
                            .map_err(|_| ConnectError::Protocol)?;
                        if !reply.as_object().is_some_and(serde_json::Map::is_empty) {
                            return Err(ConnectError::Protocol);
                        }
                        self.buffer.drain(..=index);
                        self.pending.extend(
                            parse_frames(&mut self.buffer, "")
                                .map_err(|_| ConnectError::Protocol)?,
                        );
                        self.last_read = Instant::now();
                        return Ok(());
                    }
                }
                Message::Close(_) => return Err(ConnectError::Transport),
                _ => {}
            }
        }
    }

    async fn wait_ready(&mut self) -> Result<(), ConnectError> {
        loop {
            match self
                .read_frame()
                .await
                .map_err(|_| ConnectError::Transport)?
            {
                HubFrame::Invocation {
                    target, arguments, ..
                } if target == "SocketReady" => {
                    self.connection_id = arguments
                        .first()
                        .and_then(|frame| ready_id(frame, &self.bot_key))
                        .ok_or(ConnectError::Protocol)?
                        .to_owned();
                    return Ok(());
                }
                HubFrame::Close => return Err(ConnectError::Transport),
                _ => {}
            }
        }
    }

    async fn write(&mut self, message: Message) -> EmoResult<()> {
        timeout(WRITE_TIMEOUT, self.socket.send(message))
            .await
            .map_err(|_| EmoError::from(ConnectError::Transport))?
            .map_err(|_| ConnectError::Transport.into())
    }

    async fn read_frame(&mut self) -> EmoResult<HubFrame> {
        loop {
            if let Some(frame) = self.pending.pop_front() {
                return Ok(frame);
            }
            let message = tokio::select! {
                biased;
                _ = sleep_until(self.last_read + SERVER_TIMEOUT) => return Err(ConnectError::Transport.into()),
                _ = sleep_until(self.next_ping) => {
                    self.write(Message::Text(encode_ping().into())).await?;
                    self.next_ping = Instant::now() + PING_INTERVAL;
                    continue;
                }
                item = self.socket.next() => item.ok_or(ConnectError::Transport)?.map_err(|_| ConnectError::Transport)?,
            };
            match message {
                Message::Text(text) => {
                    self.last_read = Instant::now();
                    self.pending.extend(parse_frames(&mut self.buffer, &text)?);
                }
                Message::Close(_) => return Ok(HubFrame::Close),
                _ => {} // Tungstenite queues WebSocket pongs automatically.
            }
        }
    }
}

#[async_trait]
impl TeamsSocketSession for AcsSession {
    async fn next_activity(&mut self) -> EmoResult<Option<ActivityFrame>> {
        loop {
            match self.read_frame().await? {
                HubFrame::Invocation {
                    invocation_id,
                    target,
                    arguments,
                } if target == "Activity" => {
                    let activity = arguments.into_iter().next().ok_or(ConnectError::Protocol)?;
                    let frame = ActivityFrame::new(activity, invocation_id);
                    frame.validate(&self.bot_key)?;
                    return Ok(Some(frame));
                }
                HubFrame::Invocation {
                    target, arguments, ..
                } if target == "SocketClosing" => {
                    self.terminal_close = arguments.first().is_some_and(terminal_notice);
                    return Ok(None);
                }
                HubFrame::Close => return Ok(None),
                _ => {}
            }
        }
    }

    async fn acknowledge(&mut self, activity: &ActivityFrame, status: u16) -> EmoResult<()> {
        let id = activity.invocation_id().ok_or(ConnectError::Protocol)?;
        let text = encode_client_result(id, activity.reply_frame(status, None)?)?;
        self.write(Message::Text(text.into())).await
    }

    fn refresh(&self) -> Option<(Instant, String)> {
        Some((self.refresh_at, self.connection_id.clone()))
    }
    fn terminal_close(&self) -> bool {
        self.terminal_close
    }
    async fn close(&mut self) {
        let _ = timeout(WRITE_TIMEOUT, self.socket.close(None)).await;
    }
}

fn terminal_notice(notice: &serde_json::Value) -> bool {
    if notice.get("reconnect").and_then(serde_json::Value::as_bool) == Some(false) {
        return true;
    }
    match notice.get("code").and_then(serde_json::Value::as_str) {
        Some("SocketModeDisabled") => true,
        Some("TokenReused" | "NoIdentity" | "Replaced") => false,
        _ => false,
    }
}

async fn deliver(
    session: &mut dyn TeamsSocketSession,
    activity: ActivityFrame,
    sender: &mpsc::Sender<InboundMessage>,
) -> EmoResult<()> {
    let status = if activity.is_invoke() {
        501 // The text-only connector does not handle interactive actions.
    } else if activity.has_text_message() {
        if parse_activity(&activity).is_some_and(|message| sender.try_send(message).is_ok()) {
            200
        } else {
            500 // Invalid references and backpressure are not delivery success.
        }
    } else {
        200 // Deliberately ignored unsupported activity; no side effects.
    };
    session.acknowledge(&activity, status).await
}

async fn wait_for_stop(stop: &mut watch::Receiver<bool>) {
    loop {
        let stopped = { *stop.borrow() };
        if stopped || stop.changed().await.is_err() {
            return;
        }
    }
}

struct RetiredDrain {
    task: Option<JoinHandle<()>>,
}

impl Drop for RetiredDrain {
    fn drop(&mut self) {
        if let Some(task) = self.task.as_mut() {
            task.abort();
        }
    }
}

fn spawn_retired_drain(
    socket: Box<dyn TeamsSocketSession>,
    sender: mpsc::Sender<InboundMessage>,
    stop: watch::Receiver<bool>,
) -> (RetiredDrain, Arc<Notify>) {
    let done = Arc::new(Notify::new());
    let finished = done.clone();
    let task = tokio::spawn(async move {
        drain_retired(socket, sender, stop, Instant::now() + DRAIN_IDLE_TIME).await;
        finished.notify_one();
    });
    (RetiredDrain { task: Some(task) }, done)
}

async fn drain_retired(
    mut socket: Box<dyn TeamsSocketSession>,
    sender: mpsc::Sender<InboundMessage>,
    mut stop: watch::Receiver<bool>,
    mut idle_deadline: Instant,
) {
    loop {
        let activity = tokio::select! {
            biased;
            _ = wait_for_stop(&mut stop) => {
                socket.close().await;
                return;
            }
            activity = socket.next_activity() => {
                let Some(activity) = activity.ok().flatten() else {
                    socket.close().await;
                    return;
                };
                idle_deadline = Instant::now() + DRAIN_IDLE_TIME;
                activity
            }
            _ = sleep_until(idle_deadline) => {
                socket.close().await;
                return;
            }
        };
        tokio::select! {
            biased;
            _ = wait_for_stop(&mut stop) => {
                socket.close().await;
                return;
            }
            result = deliver(&mut *socket, activity, &sender) => {
                if result.is_err() {
                    socket.close().await;
                    return;
                }
            }
        }
    }
}

pub(crate) async fn run_gateway(
    connector: Arc<dyn TeamsConnector>,
    sender: mpsc::Sender<InboundMessage>,
    connected: Arc<AtomicBool>,
    mut stop: watch::Receiver<bool>,
) {
    let mut backoff = Duration::from_secs(1);
    let mut current: Option<Box<dyn TeamsSocketSession>> = None;
    let mut retired: Option<RetiredDrain> = None;
    let mut retired_done: Option<Arc<Notify>> = None;
    let mut retry_at = Instant::now();
    loop {
        let refresh = current.as_ref().and_then(|socket| socket.refresh());
        let replaces = refresh.as_ref().map(|(_, id)| id.as_str());
        let open_at = if retired.is_some() {
            None // Do not start a third socket during the bounded drain.
        } else if current.is_some() {
            refresh.as_ref().map(|(when, _)| retry_at.max(*when))
        } else {
            Some(retry_at)
        };
        let reopen = async {
            sleep_until(open_at.expect("enabled only when opening is planned")).await;
            timeout(OPEN_TIMEOUT, connector.connect(replaces))
                .await
                .unwrap_or(Err(ConnectError::Transport))
        };
        tokio::pin!(reopen);
        let retired_wait = {
            let done = retired_done.clone();
            async move {
                if let Some(done) = done {
                    done.notified().await;
                    true
                } else {
                    std::future::pending::<bool>().await
                }
            }
        };
        tokio::pin!(retired_wait);
        loop {
            tokio::select! {
                biased;
                _ = wait_for_stop(&mut stop) => {
                    connected.store(false, Ordering::SeqCst);
                    if let Some(mut drain) = retired.take()
                        && let Some(task) = drain.task.as_mut()
                        && timeout(Duration::from_secs(2), &mut *task).await.is_err()
                    {
                        task.abort();
                    }
                    if let Some(mut socket) = current { socket.close().await; }
                    return;
                }
                result = &mut reopen, if open_at.is_some() => {
                    match result {
                        Ok(socket) => {
                            if let Some(old) = current.replace(socket) {
                                let (drain, done) =
                                    spawn_retired_drain(old, sender.clone(), stop.clone());
                                retired = Some(drain);
                                retired_done = Some(done);
                            }
                            connected.store(true, Ordering::SeqCst);
                            backoff = Duration::from_secs(1);
                            retry_at = Instant::now();
                        }
                        Err(error) if error.is_fatal() => {
                            connected.store(false, Ordering::SeqCst);
                            drop(retired.take());
                            tracing::warn!(channel = "teams", %error, "Teams connection stopped; check registration and restart");
                            return;
                        }
                        Err(error) => {
                            retry_at = Instant::now() + retry_delay(error, backoff);
                            backoff = (backoff * 2).min(MAX_BACKOFF);
                        }
                    }
                    break;
                }
                _ = &mut retired_wait => {
                    retired = None;
                    retired_done = None;
                    break;
                }
                // AcsSession services its 15-second SignalR ping timer inside
                // next_activity(), so keep reading while refresh is pending.
                outcome = next(&mut current), if current.is_some() => {
                    let socket = current.as_mut().expect("enabled only with a current socket");
                    if let Ok(Some(activity)) = outcome
                        && deliver(&mut **socket, activity, &sender).await.is_ok()
                    {
                        continue;
                    }
                    connected.store(false, Ordering::SeqCst);
                    if socket.terminal_close() {
                        drop(retired.take());
                        return;
                    }
                    current = None;
                    retry_at = retry_at.max(Instant::now() + retry_delay(ConnectError::Transport, backoff));
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                    break;
                }
            }
        }
    }
}

async fn next(
    socket: &mut Option<Box<dyn TeamsSocketSession>>,
) -> EmoResult<Option<ActivityFrame>> {
    socket
        .as_mut()
        .expect("enabled only with a socket")
        .next_activity()
        .await
}

fn retry_delay(error: ConnectError, backoff: Duration) -> Duration {
    if let ConnectError::RateLimited(Some(delay)) = error {
        return delay;
    }
    backoff.mul_f64(rand::random_range(0.8..=1.2))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    struct VerifyingAck {
        receiver: mpsc::Receiver<InboundMessage>,
        expected: u16,
    }

    #[async_trait]
    impl TeamsSocketSession for VerifyingAck {
        async fn next_activity(&mut self) -> EmoResult<Option<ActivityFrame>> {
            std::future::pending().await
        }
        async fn acknowledge(&mut self, _: &ActivityFrame, status: u16) -> EmoResult<()> {
            assert_eq!(status, self.expected);
            let queued = self.receiver.try_recv().unwrap();
            if status == 200 {
                assert_eq!(queued.envelope.message_id, "message-id");
            }
            assert!(self.receiver.try_recv().is_err());
            Ok(())
        }
    }

    struct DrainSession {
        activity: Option<ActivityFrame>,
        close_after_activity: bool,
        acknowledged: Arc<AtomicUsize>,
        closed: Arc<AtomicBool>,
    }

    #[async_trait]
    impl TeamsSocketSession for DrainSession {
        async fn next_activity(&mut self) -> EmoResult<Option<ActivityFrame>> {
            match self.activity.take() {
                Some(activity) => Ok(Some(activity)),
                None if self.close_after_activity => Ok(None),
                None => std::future::pending().await,
            }
        }

        async fn acknowledge(&mut self, _: &ActivityFrame, _: u16) -> EmoResult<()> {
            self.acknowledged.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        async fn close(&mut self) {
            self.closed.store(true, Ordering::SeqCst);
        }
    }

    struct SlowRetiredSession {
        activities: VecDeque<ActivityFrame>,
        release_activities: Arc<Notify>,
        released: bool,
        ack_started: Arc<Notify>,
        release_ack: Arc<Notify>,
        acknowledged: Arc<AtomicUsize>,
        close_started: Arc<Notify>,
        release_close: Arc<Notify>,
        block_close: bool,
        dropped: Arc<AtomicBool>,
        drop_signal: Arc<Notify>,
    }

    impl Drop for SlowRetiredSession {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::SeqCst);
            self.drop_signal.notify_one();
        }
    }

    #[async_trait]
    impl TeamsSocketSession for SlowRetiredSession {
        async fn next_activity(&mut self) -> EmoResult<Option<ActivityFrame>> {
            if !self.released {
                self.release_activities.notified().await;
                self.released = true;
            }
            match self.activities.pop_front() {
                Some(activity) => Ok(Some(activity)),
                None => std::future::pending().await,
            }
        }

        async fn acknowledge(&mut self, _: &ActivityFrame, _: u16) -> EmoResult<()> {
            if self.acknowledged.fetch_add(1, Ordering::SeqCst) == 0 {
                self.ack_started.notify_one();
                self.release_ack.notified().await;
            }
            Ok(())
        }

        async fn close(&mut self) {
            if self.block_close {
                self.close_started.notify_one();
                self.release_close.notified().await;
            }
        }

        fn refresh(&self) -> Option<(Instant, String)> {
            Some((
                Instant::now() - Duration::from_secs(1),
                "retired-connection".into(),
            ))
        }
    }

    struct ActiveSession {
        activities: VecDeque<ActivityFrame>,
        release_activity: Arc<Notify>,
        released: bool,
        active_started: Arc<Notify>,
        started: bool,
        refresh_at: Instant,
        next_keepalive: Instant,
        keepalive_progress: Arc<AtomicUsize>,
        keepalive_sent: Arc<Notify>,
    }

    #[async_trait]
    impl TeamsSocketSession for ActiveSession {
        async fn next_activity(&mut self) -> EmoResult<Option<ActivityFrame>> {
            if !self.started {
                self.started = true;
                self.active_started.notify_one();
            }
            if !self.released {
                self.release_activity.notified().await;
                self.released = true;
            }
            loop {
                if let Some(activity) = self.activities.pop_front() {
                    return Ok(Some(activity));
                }
                tokio::select! {
                    _ = sleep_until(self.next_keepalive) => {
                        self.keepalive_progress.fetch_add(1, Ordering::SeqCst);
                        self.keepalive_sent.notify_one();
                        self.next_keepalive = Instant::now() + PING_INTERVAL;
                    }
                    _ = self.release_activity.notified() => {}
                }
            }
        }

        async fn acknowledge(&mut self, _: &ActivityFrame, _: u16) -> EmoResult<()> {
            Ok(())
        }

        fn refresh(&self) -> Option<(Instant, String)> {
            Some((self.refresh_at, "active-connection".into()))
        }
    }

    struct FairnessConnector {
        calls: AtomicUsize,
        release_activities: Arc<Notify>,
        release_active: Arc<Notify>,
        active_started: Arc<Notify>,
        keepalive_progress: Arc<AtomicUsize>,
        keepalive_sent: Arc<Notify>,
        ack_started: Arc<Notify>,
        release_ack: Arc<Notify>,
        acknowledged: Arc<AtomicUsize>,
        close_started: Arc<Notify>,
        release_close: Arc<Notify>,
        block_retired_close: bool,
        retired_dropped: Arc<AtomicBool>,
        retired_drop_signal: Arc<Notify>,
        third_connected: Arc<Notify>,
    }

    #[async_trait]
    impl TeamsConnector for FairnessConnector {
        async fn connect(
            &self,
            replaces: Option<&str>,
        ) -> Result<Box<dyn TeamsSocketSession>, ConnectError> {
            match self.calls.fetch_add(1, Ordering::SeqCst) {
                0 => {
                    assert!(replaces.is_none());
                    Ok(Box::new(SlowRetiredSession {
                        activities: VecDeque::from([
                            message_with_id("retired-1"),
                            message_with_id("retired-2"),
                        ]),
                        release_activities: self.release_activities.clone(),
                        released: false,
                        ack_started: self.ack_started.clone(),
                        release_ack: self.release_ack.clone(),
                        acknowledged: self.acknowledged.clone(),
                        close_started: self.close_started.clone(),
                        release_close: self.release_close.clone(),
                        block_close: self.block_retired_close,
                        dropped: self.retired_dropped.clone(),
                        drop_signal: self.retired_drop_signal.clone(),
                    }))
                }
                1 => {
                    assert_eq!(replaces, Some("retired-connection"));
                    Ok(Box::new(ActiveSession {
                        activities: VecDeque::from([message_with_id("active-1")]),
                        release_activity: self.release_active.clone(),
                        released: false,
                        active_started: self.active_started.clone(),
                        started: false,
                        refresh_at: Instant::now() + Duration::from_secs(60),
                        next_keepalive: Instant::now() + PING_INTERVAL,
                        keepalive_progress: self.keepalive_progress.clone(),
                        keepalive_sent: self.keepalive_sent.clone(),
                    }))
                }
                2 => {
                    assert_eq!(replaces, Some("active-connection"));
                    self.third_connected.notify_one();
                    Ok(Box::new(ActiveSession {
                        activities: VecDeque::new(),
                        release_activity: self.release_active.clone(),
                        released: false,
                        active_started: self.active_started.clone(),
                        started: false,
                        refresh_at: Instant::now() + Duration::from_secs(60),
                        next_keepalive: Instant::now() + PING_INTERVAL,
                        keepalive_progress: self.keepalive_progress.clone(),
                        keepalive_sent: self.keepalive_sent.clone(),
                    }))
                }
                _ => Err(ConnectError::Transport),
            }
        }
    }

    struct RefreshPendingConnector {
        calls: AtomicUsize,
        release_active: Arc<Notify>,
        active_started: Arc<Notify>,
        keepalive_progress: Arc<AtomicUsize>,
        keepalive_sent: Arc<Notify>,
    }

    #[async_trait]
    impl TeamsConnector for RefreshPendingConnector {
        async fn connect(
            &self,
            replaces: Option<&str>,
        ) -> Result<Box<dyn TeamsSocketSession>, ConnectError> {
            assert!(replaces.is_none());
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(ActiveSession {
                activities: VecDeque::from([message_with_id("active-1")]),
                release_activity: self.release_active.clone(),
                released: false,
                active_started: self.active_started.clone(),
                started: false,
                refresh_at: Instant::now() + Duration::from_secs(60),
                next_keepalive: Instant::now() + PING_INTERVAL,
                keepalive_progress: self.keepalive_progress.clone(),
                keepalive_sent: self.keepalive_sent.clone(),
            }))
        }
    }

    struct TerminalSession;

    #[async_trait]
    impl TeamsSocketSession for TerminalSession {
        async fn next_activity(&mut self) -> EmoResult<Option<ActivityFrame>> {
            Ok(None)
        }

        async fn acknowledge(&mut self, _: &ActivityFrame, _: u16) -> EmoResult<()> {
            Ok(())
        }

        fn terminal_close(&self) -> bool {
            true
        }
    }

    struct TerminalConnector(AtomicUsize);

    #[async_trait]
    impl TeamsConnector for TerminalConnector {
        async fn connect(
            &self,
            _: Option<&str>,
        ) -> Result<Box<dyn TeamsSocketSession>, ConnectError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(TerminalSession))
        }
    }

    fn message_with_id(id: &str) -> ActivityFrame {
        ActivityFrame::new(
            json!({"type":"activity","payload":{
                "type":"message", "from":{"id":"29:sender"}, "id":id, "text":"fixture",
                "serviceUrl":"https://smba.trafficmanager.net/amer/", "conversation":{"id":"19:test@thread.tacv2"}
            }}),
            None,
        )
    }

    fn message() -> ActivityFrame {
        message_with_id("message-id")
    }

    #[test]
    fn explicit_no_reconnect_is_terminal_even_for_replaced() {
        assert!(terminal_notice(
            &json!({"code":"Replaced","reconnect":false})
        ));
        assert!(terminal_notice(&json!({"code":"SocketModeDisabled"})));
        assert!(!terminal_notice(&json!({"code":"Replaced"})));
    }

    #[tokio::test]
    async fn retired_socket_drain_prioritizes_ready_activity_over_expired_idle_deadline() {
        let expired = Instant::now() - Duration::from_secs(1);
        let acknowledged = Arc::new(AtomicUsize::new(0));
        let closed = Arc::new(AtomicBool::new(false));
        let (sender, mut receiver) = mpsc::channel(1);
        let (_stop_tx, stop) = watch::channel(false);

        drain_retired(
            Box::new(DrainSession {
                activity: Some(message()),
                close_after_activity: true,
                acknowledged: acknowledged.clone(),
                closed: closed.clone(),
            }),
            sender,
            stop,
            expired,
        )
        .await;

        assert_eq!(acknowledged.load(Ordering::SeqCst), 1);
        assert_eq!(
            receiver.try_recv().unwrap().envelope.message_id,
            "message-id"
        );
        assert!(closed.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn retired_socket_drain_stops_after_idle_timeout() {
        let expired = Instant::now() - Duration::from_secs(1);
        let acknowledged = Arc::new(AtomicUsize::new(0));
        let closed = Arc::new(AtomicBool::new(false));
        let (sender, _receiver) = mpsc::channel(1);
        let (_stop_tx, stop) = watch::channel(false);

        drain_retired(
            Box::new(DrainSession {
                activity: None,
                close_after_activity: false,
                acknowledged: acknowledged.clone(),
                closed: closed.clone(),
            }),
            sender,
            stop,
            expired,
        )
        .await;

        assert_eq!(acknowledged.load(Ordering::SeqCst), 0);
        assert!(closed.load(Ordering::SeqCst));
    }

    #[tokio::test(start_paused = true)]
    async fn refresh_pending_active_session_keeps_reading_and_keepalive_progress() {
        let release_active = Arc::new(Notify::new());
        let active_started = Arc::new(Notify::new());
        let keepalive_progress = Arc::new(AtomicUsize::new(0));
        let keepalive_sent = Arc::new(Notify::new());
        let connector = Arc::new(RefreshPendingConnector {
            calls: AtomicUsize::new(0),
            release_active: release_active.clone(),
            active_started: active_started.clone(),
            keepalive_progress: keepalive_progress.clone(),
            keepalive_sent: keepalive_sent.clone(),
        });
        let (sender, mut receiver) = mpsc::channel(2);
        let connected = Arc::new(AtomicBool::new(false));
        let (stop_tx, stop) = watch::channel(false);
        let gateway = tokio::spawn(run_gateway(
            connector.clone(),
            sender,
            connected.clone(),
            stop,
        ));

        timeout(Duration::from_secs(1), active_started.notified())
            .await
            .expect("refresh-pending active socket was not polled");
        release_active.notify_one();
        let active = timeout(Duration::from_secs(1), receiver.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(active.envelope.message_id, "active-1");
        assert_eq!(connector.calls.load(Ordering::SeqCst), 1);

        tokio::time::advance(PING_INTERVAL).await;
        timeout(Duration::from_secs(1), keepalive_sent.notified())
            .await
            .expect("active keepalive stalled while refresh was pending");
        assert!(keepalive_progress.load(Ordering::SeqCst) >= 1);
        assert_eq!(connector.calls.load(Ordering::SeqCst), 1);

        stop_tx.send_replace(true);
        timeout(Duration::from_secs(2), gateway)
            .await
            .unwrap()
            .unwrap();
        assert!(!connected.load(Ordering::SeqCst));
    }

    #[tokio::test(start_paused = true)]
    async fn retired_ack_does_not_block_active_reads_and_retired_work_still_drains() {
        let release_activities = Arc::new(Notify::new());
        let release_active = Arc::new(Notify::new());
        let active_started = Arc::new(Notify::new());
        let keepalive_progress = Arc::new(AtomicUsize::new(0));
        let keepalive_sent = Arc::new(Notify::new());
        let ack_started = Arc::new(Notify::new());
        let release_ack = Arc::new(Notify::new());
        let acknowledged = Arc::new(AtomicUsize::new(0));
        let close_started = Arc::new(Notify::new());
        let release_close = Arc::new(Notify::new());
        let retired_dropped = Arc::new(AtomicBool::new(false));
        let retired_drop_signal = Arc::new(Notify::new());
        let third_connected = Arc::new(Notify::new());
        let connector = Arc::new(FairnessConnector {
            calls: AtomicUsize::new(0),
            release_activities: release_activities.clone(),
            release_active: release_active.clone(),
            active_started: active_started.clone(),
            keepalive_progress: keepalive_progress.clone(),
            keepalive_sent: keepalive_sent.clone(),
            ack_started: ack_started.clone(),
            release_ack: release_ack.clone(),
            acknowledged: acknowledged.clone(),
            close_started: close_started.clone(),
            release_close: release_close.clone(),
            block_retired_close: false,
            retired_dropped: retired_dropped.clone(),
            retired_drop_signal: retired_drop_signal.clone(),
            third_connected: third_connected.clone(),
        });
        let (sender, mut receiver) = mpsc::channel(8);
        let connected = Arc::new(AtomicBool::new(false));
        let (stop_tx, stop) = watch::channel(false);
        let gateway = tokio::spawn(run_gateway(connector, sender, connected.clone(), stop));

        timeout(Duration::from_secs(1), active_started.notified())
            .await
            .expect("replacement active socket was not polled");
        release_activities.notify_one();
        timeout(Duration::from_secs(1), ack_started.notified())
            .await
            .expect("retired activity did not reach its blocked ACK");
        release_active.notify_one();

        let retired_one = timeout(Duration::from_secs(1), receiver.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(retired_one.envelope.message_id, "retired-1");
        let active = timeout(Duration::from_secs(1), receiver.recv())
            .await
            .expect("active read blocked by retired ACK")
            .unwrap();
        assert_eq!(active.envelope.message_id, "active-1");
        assert_eq!(acknowledged.load(Ordering::SeqCst), 1);

        tokio::time::advance(PING_INTERVAL).await;
        timeout(Duration::from_secs(1), keepalive_sent.notified())
            .await
            .expect("active keepalive blocked by retired ACK");
        assert!(keepalive_progress.load(Ordering::SeqCst) >= 1);
        assert_eq!(acknowledged.load(Ordering::SeqCst), 1);

        release_ack.notify_one();
        let retired_two = timeout(Duration::from_secs(1), receiver.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(retired_two.envelope.message_id, "retired-2");
        assert_eq!(acknowledged.load(Ordering::SeqCst), 2);

        stop_tx.send_replace(true);
        timeout(Duration::from_secs(2), gateway)
            .await
            .unwrap()
            .unwrap();
        assert!(!connected.load(Ordering::SeqCst));
    }

    #[tokio::test(start_paused = true)]
    async fn retired_ack_blocks_third_socket_until_drain_completes() {
        let release_activities = Arc::new(Notify::new());
        let release_active = Arc::new(Notify::new());
        let active_started = Arc::new(Notify::new());
        let keepalive_progress = Arc::new(AtomicUsize::new(0));
        let keepalive_sent = Arc::new(Notify::new());
        let ack_started = Arc::new(Notify::new());
        let release_ack = Arc::new(Notify::new());
        let acknowledged = Arc::new(AtomicUsize::new(0));
        let close_started = Arc::new(Notify::new());
        let release_close = Arc::new(Notify::new());
        let retired_dropped = Arc::new(AtomicBool::new(false));
        let retired_drop_signal = Arc::new(Notify::new());
        let third_connected = Arc::new(Notify::new());
        let connector = Arc::new(FairnessConnector {
            calls: AtomicUsize::new(0),
            release_activities: release_activities.clone(),
            release_active: release_active.clone(),
            active_started: active_started.clone(),
            keepalive_progress: keepalive_progress.clone(),
            keepalive_sent: keepalive_sent.clone(),
            ack_started: ack_started.clone(),
            release_ack: release_ack.clone(),
            acknowledged: acknowledged.clone(),
            close_started: close_started.clone(),
            release_close: release_close.clone(),
            block_retired_close: false,
            retired_dropped: retired_dropped.clone(),
            retired_drop_signal: retired_drop_signal.clone(),
            third_connected: third_connected.clone(),
        });
        let (sender, mut receiver) = mpsc::channel(8);
        let connected = Arc::new(AtomicBool::new(false));
        let (stop_tx, stop) = watch::channel(false);
        let gateway = tokio::spawn(run_gateway(
            connector.clone(),
            sender,
            connected.clone(),
            stop,
        ));

        timeout(Duration::from_secs(1), active_started.notified())
            .await
            .expect("replacement active socket was not polled");
        release_activities.notify_one();
        timeout(Duration::from_secs(1), ack_started.notified())
            .await
            .expect("retired activity did not reach its blocked ACK");
        let retired_one = timeout(Duration::from_secs(1), receiver.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(retired_one.envelope.message_id, "retired-1");

        // The active refresh deadline passes while the retired ACK is blocked.
        // The one-retired-drain gate must still prevent a third socket.
        tokio::time::advance(Duration::from_secs(61)).await;
        assert!(
            timeout(Duration::from_millis(1), third_connected.notified())
                .await
                .is_err(),
            "third socket opened while the retired drain was blocked"
        );
        assert_eq!(connector.calls.load(Ordering::SeqCst), 2);
        assert!(!retired_dropped.load(Ordering::SeqCst));

        release_ack.notify_one();
        let retired_two = timeout(Duration::from_secs(1), receiver.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(retired_two.envelope.message_id, "retired-2");
        assert_eq!(acknowledged.load(Ordering::SeqCst), 2);

        // Once the retired drain reaches its inactivity deadline, replacement
        // becomes eligible again and the expired active refresh opens normally.
        tokio::time::advance(DRAIN_IDLE_TIME + Duration::from_secs(1)).await;
        timeout(Duration::from_secs(1), third_connected.notified())
            .await
            .expect("replacement did not resume after the retired drain completed");
        assert_eq!(connector.calls.load(Ordering::SeqCst), 3);
        assert!(retired_dropped.load(Ordering::SeqCst));

        stop_tx.send_replace(true);
        tokio::time::advance(Duration::from_secs(3)).await;
        timeout(Duration::from_secs(1), gateway)
            .await
            .unwrap()
            .unwrap();
        assert!(!connected.load(Ordering::SeqCst));
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_aborts_blocked_retired_drain_within_grace() {
        let release_activities = Arc::new(Notify::new());
        let release_active = Arc::new(Notify::new());
        let active_started = Arc::new(Notify::new());
        let keepalive_progress = Arc::new(AtomicUsize::new(0));
        let keepalive_sent = Arc::new(Notify::new());
        let ack_started = Arc::new(Notify::new());
        let release_ack = Arc::new(Notify::new());
        let acknowledged = Arc::new(AtomicUsize::new(0));
        let close_started = Arc::new(Notify::new());
        let release_close = Arc::new(Notify::new());
        let retired_dropped = Arc::new(AtomicBool::new(false));
        let retired_drop_signal = Arc::new(Notify::new());
        let third_connected = Arc::new(Notify::new());
        let connector = Arc::new(FairnessConnector {
            calls: AtomicUsize::new(0),
            release_activities: release_activities.clone(),
            release_active: release_active.clone(),
            active_started: active_started.clone(),
            keepalive_progress: keepalive_progress.clone(),
            keepalive_sent: keepalive_sent.clone(),
            ack_started: ack_started.clone(),
            release_ack: release_ack.clone(),
            acknowledged: acknowledged.clone(),
            close_started: close_started.clone(),
            release_close: release_close.clone(),
            block_retired_close: true,
            retired_dropped: retired_dropped.clone(),
            retired_drop_signal: retired_drop_signal.clone(),
            third_connected: third_connected.clone(),
        });
        let (sender, _receiver) = mpsc::channel(8);
        let connected = Arc::new(AtomicBool::new(false));
        let (stop_tx, stop) = watch::channel(false);
        let gateway = tokio::spawn(run_gateway(
            connector.clone(),
            sender,
            connected.clone(),
            stop,
        ));

        timeout(Duration::from_secs(1), active_started.notified())
            .await
            .expect("replacement active socket was not polled");
        assert!(connected.load(Ordering::SeqCst));
        release_activities.notify_one();
        timeout(Duration::from_secs(1), ack_started.notified())
            .await
            .expect("retired activity did not reach its blocked ACK");

        let stop_at = Instant::now();
        stop_tx.send_replace(true);
        timeout(Duration::from_secs(1), close_started.notified())
            .await
            .expect("retired drain did not enter its blocked close");
        assert!(!gateway.is_finished());
        assert!(!retired_dropped.load(Ordering::SeqCst));

        // The blocked drain survives the first second of the shutdown grace.
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(!gateway.is_finished());
        assert!(!retired_dropped.load(Ordering::SeqCst));

        // Advancing past the two-second grace aborts and drops the blocked
        // retired session, while the gateway itself still terminates cleanly.
        tokio::time::advance(Duration::from_secs(2)).await;
        timeout(Duration::from_secs(1), gateway)
            .await
            .expect("gateway did not terminate after the shutdown grace")
            .unwrap();
        assert!(Instant::now() - stop_at <= Duration::from_secs(3));
        timeout(Duration::from_secs(1), retired_drop_signal.notified())
            .await
            .expect("aborted retired drain was not dropped");
        assert!(retired_dropped.load(Ordering::SeqCst));
        assert!(!connected.load(Ordering::SeqCst));
        assert_eq!(connector.calls.load(Ordering::SeqCst), 2);
        assert_eq!(acknowledged.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn terminal_close_stops_without_reconnect() {
        let connector = Arc::new(TerminalConnector(AtomicUsize::new(0)));
        let (sender, _receiver) = mpsc::channel(1);
        let connected = Arc::new(AtomicBool::new(false));
        let (_stop_tx, stop) = watch::channel(false);

        timeout(
            Duration::from_secs(1),
            run_gateway(connector.clone(), sender, connected.clone(), stop),
        )
        .await
        .unwrap();

        assert_eq!(connector.0.load(Ordering::SeqCst), 1);
        assert!(!connected.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn delivery_result_follows_queue_acceptance_and_full_queue_is_not_success() {
        for expected in [200, 500] {
            let (sender, receiver) = mpsc::channel(1);
            if expected == 500 {
                sender
                    .try_send(parse_activity(&message()).unwrap())
                    .unwrap();
            }
            deliver(&mut VerifyingAck { receiver, expected }, message(), &sender)
                .await
                .unwrap();
        }
    }

    #[test]
    fn ready_validates_bot_protocol_and_connection_id() {
        let frame = json!({"protocolVersion":1,"botKey":"AbC","connectionId":"xyz-12"});
        assert_eq!(ready_id(&frame, "abc"), Some("xyz-12"));
        assert_eq!(ready_id(&frame, "other"), None);
        assert_eq!(
            ready_id(
                &json!({"protocolVersion":2,"botKey":"abc","connectionId":"xyz"}),
                "abc"
            ),
            None
        );
    }

    #[test]
    fn retry_after_and_fatal_statuses_are_structured() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert("retry-after", "42".parse().unwrap());
        let delay = retry_after(&headers);
        assert_eq!(
            retry_delay(ConnectError::RateLimited(delay), Duration::from_secs(1)),
            Duration::from_secs(42)
        );
        headers.insert("retry-after", "soon".parse().unwrap());
        assert_eq!(retry_after(&headers), None);
        assert!(ConnectError::Unauthorized.is_fatal());
        assert!(ConnectError::Forbidden.is_fatal());
        assert!(!ConnectError::Transport.is_fatal());
    }
}
