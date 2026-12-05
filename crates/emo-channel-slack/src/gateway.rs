use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use emo_core::{EmoError, EmoResult};
use futures_util::{SinkExt, StreamExt};
use reqwest::Url;
use serde_json::Value;
use tokio::net::TcpStream;
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, timeout};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async_with_config};

use crate::config::SlackConfig;

pub const EVENT_QUEUE_CAPACITY: usize = 1_024;
const MAX_FRAME_BYTES: usize = 2 * 1024 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const HELLO_TIMEOUT: Duration = Duration::from_secs(20);
const ACK_TIMEOUT: Duration = Duration::from_secs(5);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(60);

type SlackSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// An untrusted Slack frame. Debug output never includes its payload.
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

#[async_trait]
pub trait SlackSocketSession: Send {
    async fn next(&mut self) -> EmoResult<SessionEvent>;
    async fn acknowledge(&mut self, envelope_id: &str) -> EmoResult<()>;
    async fn close(&mut self) {}
}

/// The app-token Web API call is injectable so reconnect and ack tests are
/// deterministic and never touch Slack.
#[async_trait]
pub trait SlackConnector: Send + Sync {
    async fn open_url(&self) -> EmoResult<String>;
    async fn connect(&self) -> EmoResult<Box<dyn SlackSocketSession>> {
        let url = self.open_url().await?;
        connect_socket(&url).await
    }
}

pub struct AppsNetConnector {
    config: SlackConfig,
    client: reqwest::Client,
}

impl AppsNetConnector {
    pub fn new(config: SlackConfig) -> EmoResult<Self> {
        config.validate()?;
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .user_agent("emo-slack/0.1")
            .build()
            .map_err(|error| EmoError::Channel(http_error(error)))?;
        Ok(Self { config, client })
    }
}

#[async_trait]
impl SlackConnector for AppsNetConnector {
    async fn open_url(&self) -> EmoResult<String> {
        let response = self
            .client
            .post("https://slack.com/api/apps.connections.open")
            .bearer_auth(self.config.app_token())
            .timeout(CONNECT_TIMEOUT)
            .send()
            .await
            .map_err(|error| EmoError::Channel(http_error(error)))?;
        if response.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
            return Err(EmoError::Channel(
                "Slack Socket Mode open was rate limited".into(),
            ));
        }
        if !response.status().is_success() {
            return Err(EmoError::Channel(
                "Slack Socket Mode open returned an HTTP error".into(),
            ));
        }
        let body: Value = response
            .json()
            .await
            .map_err(|error| EmoError::Channel(http_error(error)))?;
        if body.get("ok").and_then(Value::as_bool) != Some(true) {
            let code = safe_api_code(body.get("error").and_then(Value::as_str));
            return Err(EmoError::Channel(format!(
                "Slack Socket Mode open failed ({code})"
            )));
        }
        let url = body
            .get("url")
            .and_then(Value::as_str)
            .ok_or_else(|| EmoError::Channel("Slack Socket Mode open omitted url".into()))?;
        validate_appsnet_url(url)?;
        Ok(url.to_owned())
    }
}

fn safe_api_code(code: Option<&str>) -> &str {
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

fn validate_appsnet_url(value: &str) -> EmoResult<()> {
    let url = Url::parse(value)
        .map_err(|_| EmoError::Channel("Slack Socket Mode URL is invalid".into()))?;
    if url.scheme() != "wss"
        || url.host_str() != Some("wss.slack.com")
        || url.path() != "/ws"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err(EmoError::Channel(
            "Slack Socket Mode returned a non-official AppsNet URL".into(),
        ));
    }
    Ok(())
}

async fn connect_socket(url: &str) -> EmoResult<Box<dyn SlackSocketSession>> {
    // Only the connector's validated official URL reaches this production path.
    // Tests inject a loopback connector and bypass this private function.
    let config = WebSocketConfig::default()
        .max_message_size(Some(MAX_FRAME_BYTES))
        .max_frame_size(Some(MAX_FRAME_BYTES));
    let (socket, _) = timeout(
        CONNECT_TIMEOUT,
        connect_async_with_config(url, Some(config), false),
    )
    .await
    .map_err(|_| EmoError::Channel("Slack Socket Mode connection timed out".into()))?
    .map_err(|_| EmoError::Channel("Slack Socket Mode connection failed".into()))?;
    Ok(Box::new(AppsNetSession { socket }))
}

struct AppsNetSession {
    socket: SlackSocket,
}

#[async_trait]
impl SlackSocketSession for AppsNetSession {
    async fn next(&mut self) -> EmoResult<SessionEvent> {
        let frame = self
            .socket
            .next()
            .await
            .ok_or_else(|| EmoError::Channel("Slack socket closed".into()))?
            .map_err(|_| EmoError::Channel("Slack socket read failed".into()))?;
        match frame {
            Message::Text(text) => {
                if text.len() > MAX_FRAME_BYTES {
                    return Err(EmoError::Channel("Slack frame exceeds size limit".into()));
                }
                let value: Value = serde_json::from_str(&text)
                    .map_err(|_| EmoError::Channel("Slack frame is not valid JSON".into()))?;
                let Some(kind) = value.get("type").and_then(Value::as_str) else {
                    return Err(EmoError::Channel("Slack frame omitted type".into()));
                };
                Ok(match kind {
                    "hello" => SessionEvent::Hello,
                    "disconnect" => SessionEvent::Disconnected,
                    "events_api" | "interactive" | "slash_commands" => {
                        SessionEvent::Frame(SlackFrame(value))
                    }
                    _ => return Err(EmoError::Channel("Slack frame type is unsupported".into())),
                })
            }
            Message::Ping(payload) => {
                self.socket
                    .send(Message::Pong(payload))
                    .await
                    .map_err(|_| EmoError::Channel("Slack socket pong failed".into()))?;
                self.next_boxed().await
            }
            Message::Close(_) => Ok(SessionEvent::Disconnected),
            _ => self.next_boxed().await,
        }
    }

    async fn acknowledge(&mut self, envelope_id: &str) -> EmoResult<()> {
        if !valid_identifier(envelope_id) {
            return Err(EmoError::Channel("Slack envelope id is invalid".into()));
        }
        let ack = serde_json::json!({ "envelope_id": envelope_id }).to_string();
        self.socket
            .send(Message::Text(ack.into()))
            .await
            .map_err(|_| EmoError::Channel("Slack envelope acknowledgement failed".into()))
    }

    async fn close(&mut self) {
        let _ = self.socket.close(None).await;
    }
}

// Avoid unbounded async recursion on ping/binary-only sockets.
trait NextBoxed {
    fn next_boxed(&mut self) -> futures_util::future::BoxFuture<'_, EmoResult<SessionEvent>>;
}

impl NextBoxed for AppsNetSession {
    fn next_boxed(&mut self) -> futures_util::future::BoxFuture<'_, EmoResult<SessionEvent>> {
        Box::pin(async { SlackSocketSession::next(self).await })
    }
}

pub(crate) fn valid_identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 256
        && value.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_' || byte == b'.'
        })
}

/// Own the reconnect loop. Bodies are queued in memory only; acknowledgements
/// happen after bounded queue insertion and are never persisted. If the queue is
/// full, the frame remains unacknowledged and the session is closed so Slack can
/// redeliver it on a later connection.
pub async fn run_gateway(
    connector: Arc<dyn SlackConnector>,
    sender: mpsc::Sender<SlackFrame>,
    connected: Arc<AtomicBool>,
    mut stop: watch::Receiver<bool>,
    initial_backoff: Duration,
) {
    let mut backoff = initial_backoff.max(Duration::from_millis(10));
    loop {
        if *stop.borrow() {
            break;
        }
        let mut session = match timeout(CONNECT_TIMEOUT, connector.connect()).await {
            Ok(Ok(session)) => session,
            Ok(Err(_)) | Err(_) => {
                if wait_for_retry(&mut stop, backoff).await {
                    break;
                }
                backoff = (backoff * 2).min(MAX_BACKOFF);
                continue;
            }
        };
        let mut helloing = true;
        loop {
            let next = tokio::select! {
                biased;
                changed = stop.changed() => {
                    if changed.is_ok() && *stop.borrow() {
                        connected.store(false, Ordering::SeqCst);
                        close_session(&mut *session).await;
                        return;
                    }
                    break;
                }
                next = timeout(if helloing { HELLO_TIMEOUT } else { Duration::from_secs(60 * 60 * 24) }, session.next()) => {
                    match next {
                        Ok(Ok(event)) => event,
                        _ => break,
                    }
                }
            };
            match next {
                SessionEvent::Hello => {
                    helloing = false;
                    connected.store(true, Ordering::SeqCst);
                }
                SessionEvent::Frame(frame) => {
                    if !helloing
                        && let Some(envelope_id) =
                            frame.0.get("envelope_id").and_then(Value::as_str)
                    {
                        let envelope_id = envelope_id.to_owned();
                        if sender.try_send(frame).is_err() {
                            // Do not acknowledge an event that was not handed
                            // off. Closing the session lets Slack redeliver it.
                            break;
                        }
                        match acknowledge_with_stop(&mut *session, &envelope_id, &mut stop).await {
                            AckOutcome::Acknowledged => {
                                // A successful event exchange is evidence that
                                // the connection is healthy enough to reset
                                // exponential backoff. Hello alone is not.
                                backoff = initial_backoff.max(Duration::from_millis(10));
                            }
                            AckOutcome::Failed => break,
                            AckOutcome::Stopped => {
                                connected.store(false, Ordering::SeqCst);
                                close_session(&mut *session).await;
                                return;
                            }
                        }
                    }
                }
                SessionEvent::Disconnected => break,
            }
        }
        connected.store(false, Ordering::SeqCst);
        close_session(&mut *session).await;
        if wait_for_retry(&mut stop, backoff).await {
            break;
        }
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
    connected.store(false, Ordering::SeqCst);
}

enum AckOutcome {
    Acknowledged,
    Failed,
    Stopped,
}

async fn acknowledge_with_stop(
    session: &mut dyn SlackSocketSession,
    envelope_id: &str,
    stop: &mut watch::Receiver<bool>,
) -> AckOutcome {
    let ack = timeout(ACK_TIMEOUT, session.acknowledge(envelope_id));
    tokio::select! {
        biased;
        changed = stop.changed() => {
            if changed.is_ok() && *stop.borrow() {
                AckOutcome::Stopped
            } else {
                AckOutcome::Failed
            }
        }
        result = ack => match result {
            Ok(Ok(())) => AckOutcome::Acknowledged,
            Ok(Err(_)) | Err(_) => AckOutcome::Failed,
        },
    }
}

async fn close_session(session: &mut dyn SlackSocketSession) {
    let _ = timeout(CLOSE_TIMEOUT, session.close()).await;
}

async fn wait_for_retry(stop: &mut watch::Receiver<bool>, delay: Duration) -> bool {
    let deadline = Instant::now() + delay;
    loop {
        if *stop.borrow() {
            return true;
        }
        if tokio::time::timeout_at(deadline, stop.changed())
            .await
            .is_ok()
            && *stop.borrow()
        {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
    }
}

pub(crate) fn http_error(error: reqwest::Error) -> String {
    error.without_url().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use tokio::sync::mpsc;

    struct ScriptedSession {
        events: tokio::sync::Mutex<Vec<SessionEvent>>,
        acks: Arc<Mutex<Vec<String>>>,
    }

    #[async_trait]
    impl SlackSocketSession for ScriptedSession {
        async fn next(&mut self) -> EmoResult<SessionEvent> {
            let mut events = self.events.lock().await;
            if events.is_empty() {
                std::future::pending().await
            } else {
                Ok(events.remove(0))
            }
        }
        async fn acknowledge(&mut self, envelope_id: &str) -> EmoResult<()> {
            self.acks.lock().unwrap().push(envelope_id.to_owned());
            Ok(())
        }
    }

    struct MockConnector {
        sessions: tokio::sync::Mutex<Vec<Box<dyn SlackSocketSession>>>,
        opens: Arc<Mutex<usize>>,
        opened_at: Arc<Mutex<Vec<Instant>>>,
    }

    #[async_trait]
    impl SlackConnector for MockConnector {
        async fn open_url(&self) -> EmoResult<String> {
            panic!("mock connects directly")
        }
        async fn connect(&self) -> EmoResult<Box<dyn SlackSocketSession>> {
            *self.opens.lock().unwrap() += 1;
            self.opened_at.lock().unwrap().push(Instant::now());
            Ok(self.sessions.lock().await.remove(0))
        }
    }

    struct ReplaySession {
        greeted: bool,
        released: bool,
        release: Arc<tokio::sync::Notify>,
        acks: Arc<Mutex<Vec<String>>>,
    }

    #[async_trait]
    impl SlackSocketSession for ReplaySession {
        async fn next(&mut self) -> EmoResult<SessionEvent> {
            if !self.greeted {
                self.greeted = true;
                Ok(SessionEvent::Hello)
            } else if !self.released {
                self.release.notified().await;
                self.released = true;
                Ok(SessionEvent::Frame(frame("e2", "body")))
            } else {
                std::future::pending().await
            }
        }

        async fn acknowledge(&mut self, envelope_id: &str) -> EmoResult<()> {
            self.acks.lock().unwrap().push(envelope_id.to_owned());
            Ok(())
        }
    }

    struct HangingAckSession {
        greeted: bool,
        ack_started: Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl SlackSocketSession for HangingAckSession {
        async fn next(&mut self) -> EmoResult<SessionEvent> {
            if !self.greeted {
                self.greeted = true;
                Ok(SessionEvent::Hello)
            } else {
                Ok(SessionEvent::Frame(frame("e3", "body")))
            }
        }

        async fn acknowledge(&mut self, _envelope_id: &str) -> EmoResult<()> {
            self.ack_started.notify_one();
            std::future::pending().await
        }
    }

    fn frame(envelope_id: &str, text: &str) -> SlackFrame {
        SlackFrame(serde_json::json!({
            "type": "events_api",
            "envelope_id": envelope_id,
            "payload": { "event": { "text": text } }
        }))
    }

    #[tokio::test]
    async fn hello_ack_queue_and_reconnect() {
        let first = ScriptedSession {
            events: tokio::sync::Mutex::new(vec![
                SessionEvent::Hello,
                SessionEvent::Frame(frame("e1", "secret-body")),
                SessionEvent::Disconnected,
            ]),
            acks: Arc::new(Mutex::new(Vec::new())),
        };
        let acks = Arc::clone(&first.acks);
        let second = ScriptedSession {
            events: tokio::sync::Mutex::new(vec![SessionEvent::Hello]),
            acks: Arc::new(Mutex::new(Vec::new())),
        };
        let connector = Arc::new(MockConnector {
            sessions: tokio::sync::Mutex::new(vec![Box::new(first), Box::new(second)]),
            opens: Arc::new(Mutex::new(0)),
            opened_at: Arc::new(Mutex::new(Vec::new())),
        });
        let opens = Arc::clone(&connector.opens);
        let (sender, mut receiver) = mpsc::channel(2);
        let connected = Arc::new(AtomicBool::new(false));
        let (_stop, stop) = watch::channel(false);
        let task = tokio::spawn(run_gateway(
            connector,
            sender,
            Arc::clone(&connected),
            stop,
            Duration::from_millis(10),
        ));
        let received = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(received.0["envelope_id"], "e1");
        assert_eq!(&*acks.lock().unwrap(), &["e1".to_owned()]);
        tokio::time::timeout(Duration::from_secs(2), async {
            while !connected.load(Ordering::SeqCst) || *opens.lock().unwrap() < 2 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("gateway should reconnect after disconnect");
        task.abort();
    }

    #[tokio::test]
    async fn queue_overflow_is_not_acked_and_redelivers_after_capacity_frees() {
        let first = ScriptedSession {
            events: tokio::sync::Mutex::new(vec![
                SessionEvent::Hello,
                SessionEvent::Frame(frame("e2", "body")),
            ]),
            acks: Arc::new(Mutex::new(Vec::new())),
        };
        let first_acks = Arc::clone(&first.acks);
        let release = Arc::new(tokio::sync::Notify::new());
        let replay_acks = Arc::new(Mutex::new(Vec::new()));
        let replay = ReplaySession {
            greeted: false,
            released: false,
            release: Arc::clone(&release),
            acks: Arc::clone(&replay_acks),
        };
        let connector = Arc::new(MockConnector {
            sessions: tokio::sync::Mutex::new(vec![Box::new(first), Box::new(replay)]),
            opens: Arc::new(Mutex::new(0)),
            opened_at: Arc::new(Mutex::new(Vec::new())),
        });
        let opens = Arc::clone(&connector.opens);
        let (sender, mut receiver) = mpsc::channel(1);
        assert!(sender.try_send(frame("existing", "existing")).is_ok());
        let connected = Arc::new(AtomicBool::new(false));
        let (stop_tx, stop) = watch::channel(false);
        let task = tokio::spawn(run_gateway(
            connector,
            sender,
            Arc::clone(&connected),
            stop,
            Duration::from_millis(10),
        ));

        tokio::time::timeout(Duration::from_secs(2), async {
            while *opens.lock().unwrap() < 2 || !connected.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("gateway should reconnect after queue overflow");
        assert!(first_acks.lock().unwrap().is_empty());

        let existing = receiver.recv().await.unwrap();
        assert_eq!(existing.0["envelope_id"], "existing");
        release.notify_one();
        let redelivered = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(redelivered.0["envelope_id"], "e2");
        tokio::time::timeout(Duration::from_secs(2), async {
            while replay_acks.lock().unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(&*replay_acks.lock().unwrap(), &["e2".to_owned()]);

        stop_tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn immediate_hello_disconnect_uses_exponential_backoff() {
        let sessions = (0..6)
            .map(|_| ScriptedSession {
                events: tokio::sync::Mutex::new(vec![
                    SessionEvent::Hello,
                    SessionEvent::Disconnected,
                ]),
                acks: Arc::new(Mutex::new(Vec::new())),
            })
            .map(|session| Box::new(session) as Box<dyn SlackSocketSession>)
            .collect();
        let connector = Arc::new(MockConnector {
            sessions: tokio::sync::Mutex::new(sessions),
            opens: Arc::new(Mutex::new(0)),
            opened_at: Arc::new(Mutex::new(Vec::new())),
        });
        let opens = Arc::clone(&connector.opens);
        let opened_at = Arc::clone(&connector.opened_at);
        let initial_backoff = Duration::from_millis(20);
        let connected = Arc::new(AtomicBool::new(false));
        let (stop_tx, stop) = watch::channel(false);
        let task = tokio::spawn(run_gateway(
            connector,
            mpsc::channel(1).0,
            Arc::clone(&connected),
            stop,
            initial_backoff,
        ));

        tokio::time::timeout(Duration::from_secs(2), async {
            while *opens.lock().unwrap() < 4 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("gateway should keep reconnecting");
        let gaps = {
            let opened_at = opened_at.lock().unwrap();
            (1..4)
                .map(|index| opened_at[index] - opened_at[index - 1])
                .collect::<Vec<_>>()
        };
        for (index, gap) in gaps.into_iter().enumerate() {
            assert!(
                gap >= initial_backoff * (1 << index),
                "reconnect gap {} was only {gap:?}",
                index + 1
            );
        }
        stop_tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn hanging_ack_times_out_and_reconnects() {
        let ack_started = Arc::new(tokio::sync::Notify::new());
        let hanging = HangingAckSession {
            greeted: false,
            ack_started: Arc::clone(&ack_started),
        };
        let idle = ScriptedSession {
            events: tokio::sync::Mutex::new(Vec::new()),
            acks: Arc::new(Mutex::new(Vec::new())),
        };
        let connector = Arc::new(MockConnector {
            sessions: tokio::sync::Mutex::new(vec![Box::new(hanging), Box::new(idle)]),
            opens: Arc::new(Mutex::new(0)),
            opened_at: Arc::new(Mutex::new(Vec::new())),
        });
        let opens = Arc::clone(&connector.opens);
        let connected = Arc::new(AtomicBool::new(false));
        let (stop_tx, stop) = watch::channel(false);
        let (sender, _receiver) = mpsc::channel(1);
        let task = tokio::spawn(run_gateway(
            connector,
            sender,
            Arc::clone(&connected),
            stop,
            Duration::from_millis(10),
        ));

        tokio::time::timeout(Duration::from_secs(2), ack_started.notified())
            .await
            .expect("gateway should start the acknowledgement");
        tokio::time::timeout(ACK_TIMEOUT + Duration::from_secs(2), async {
            while *opens.lock().unwrap() < 2 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("ack timeout should trigger reconnect");
        assert!(!connected.load(Ordering::SeqCst));
        stop_tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn stop_interrupts_a_hanging_ack() {
        let ack_started = Arc::new(tokio::sync::Notify::new());
        let hanging = HangingAckSession {
            greeted: false,
            ack_started: Arc::clone(&ack_started),
        };
        let connector = Arc::new(MockConnector {
            sessions: tokio::sync::Mutex::new(vec![Box::new(hanging)]),
            opens: Arc::new(Mutex::new(0)),
            opened_at: Arc::new(Mutex::new(Vec::new())),
        });
        let connected = Arc::new(AtomicBool::new(false));
        let (stop_tx, stop) = watch::channel(false);
        let (sender, _receiver) = mpsc::channel(1);
        let task = tokio::spawn(run_gateway(
            connector,
            sender,
            Arc::clone(&connected),
            stop,
            Duration::from_millis(10),
        ));

        tokio::time::timeout(Duration::from_secs(2), ack_started.notified())
            .await
            .expect("gateway should start the acknowledgement");
        stop_tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_millis(500), task)
            .await
            .expect("stop must not wait for the ack timeout")
            .unwrap();
        assert!(!connected.load(Ordering::SeqCst));
    }

    #[test]
    fn rejects_non_official_urls_and_sanitizes_codes() {
        assert!(validate_appsnet_url("wss://wss.slack.com/ws?x=1").is_ok());
        assert!(validate_appsnet_url("wss://evil.example/ws").is_err());
        assert!(validate_appsnet_url("https://wss.slack.com/ws").is_err());
        assert_eq!(safe_api_code(Some("invalid_auth")), "invalid_auth");
        assert_eq!(safe_api_code(Some("secret body\n")), "unknown_error");
    }
}
