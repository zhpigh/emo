use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use emo_core::{EmoError, EmoResult};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::accept_async;
use tokio_tungstenite::tungstenite::Message;

use crate::config::DiscordConfig;
use crate::gateway::{
    DiscordGatewayConnector, DiscordGatewaySession, DiscordStreamEvent, GatewayConnectError,
    GatewayEvent, ResumeState, connect_session, connect_session_typed,
    connect_session_with_timeout, run_gateway,
};
use crate::parse_message;

const TOKEN: &str = "synthetic-discord-token-1234567890";

async fn loopback_url() -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let url = format!("ws://{address}");
    let task_url = url.clone();
    let task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket = accept_async(stream).await.unwrap();
        socket
            .send(Message::Text(
                json!({"op": 10, "d": {"heartbeat_interval": 60000}})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
        let identify = socket.next().await.unwrap().unwrap();
        let Message::Text(identify) = identify else {
            panic!("expected IDENTIFY");
        };
        let identify: Value = serde_json::from_str(&identify).unwrap();
        assert_eq!(identify["op"], 2);
        assert_eq!(identify["d"]["token"], TOKEN);
        assert_eq!(identify["d"]["shard"], json!([0, 1]));
        assert_eq!(identify["d"]["intents"], 37377);
        socket
            .send(Message::Text(
                json!({
                    "op": 0, "s": 7, "t": "READY", "d": {
                        "session_id": "session-1", "resume_gateway_url": task_url
                    }
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
        socket
            .send(Message::Text(
                json!({
                    "op": 0, "s": 8, "t": "MESSAGE_CREATE",
                    "d": {"id": "123", "channel_id": "456", "author": {"id": "789"}, "content": "loopback"}
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
        // Keep the socket open briefly so the client can observe that no
        // second dispatch was fabricated.
        tokio::time::sleep(Duration::from_millis(300)).await;
    });
    (url, task)
}

#[tokio::test]
async fn identify_and_sequence_tracking_over_loopback() {
    let (url, server) = loopback_url().await;
    let mut session = connect_session(&url, TOKEN, 37377, None).await.unwrap();
    assert_eq!(session.session_id(), "session-1");
    match session.next().await.unwrap() {
        DiscordStreamEvent::Dispatch(event) => {
            assert_eq!(event.event_type, "MESSAGE_CREATE");
            assert_eq!(event.data["content"], "loopback");
        }
        other => panic!("unexpected event: {other:?}"),
    }
    assert_eq!(session.last_seq(), Some(8));
    // With no further dispatch, the session must remain pending.
    tokio::time::timeout(Duration::from_millis(100), session.next())
        .await
        .unwrap_err();
    server.await.unwrap();
}

#[tokio::test]
async fn resume_sends_opcode_six_and_accepts_resumed() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket = accept_async(stream).await.unwrap();
        socket
            .send(Message::Text(
                json!({"op": 10, "d": {"heartbeat_interval": 1000}})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
        let frame = socket.next().await.unwrap().unwrap();
        let frame: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
        assert_eq!(frame["op"], 6);
        assert_eq!(frame["d"]["session_id"], "old-session");
        assert_eq!(frame["d"]["seq"], 99);
        assert_eq!(frame["d"]["token"], TOKEN);
        socket
            .send(Message::Text(
                json!({"op": 0, "t": "RESUMED", "d": {}}).to_string().into(),
            ))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
    });
    let resume = ResumeState {
        session_id: "old-session".into(),
        seq: Some(99),
        resume_gateway_url: None,
    };
    let session = connect_session(&format!("ws://{address}"), TOKEN, 37377, Some(&resume))
        .await
        .unwrap();
    assert_eq!(session.session_id(), "old-session");
    assert_eq!(session.last_seq(), Some(99));
    server.await.unwrap();
}

#[tokio::test]
async fn ready_resume_url_is_used_for_resume_with_negotiated_query() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let resume_url = format!("ws://{}?v=9&encoding=json", listener.local_addr().unwrap());
    let first_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let initial_url = format!("ws://{}", first_listener.local_addr().unwrap());
    let target = resume_url.clone();
    let first = tokio::spawn(async move {
        let (stream, _) = first_listener.accept().await.unwrap();
        let mut socket = accept_async(stream).await.unwrap();
        socket
            .send(Message::Text(
                json!({"op": 10, "d": {"heartbeat_interval": 60000}})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
        let _identify = socket.next().await.unwrap().unwrap();
        socket
            .send(Message::Text(
                json!({"op": 0, "s": 7, "t": "READY", "d": {
                    "session_id": "resume-url-session", "resume_gateway_url": target
                }})
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
    });
    let second = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket = accept_async(stream).await.unwrap();
        socket
            .send(Message::Text(
                json!({"op": 10, "d": {"heartbeat_interval": 60000}})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
        let frame = socket.next().await.unwrap().unwrap();
        let frame: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
        assert_eq!(frame["op"], 6);
        assert_eq!(frame["d"]["session_id"], "resume-url-session");
        assert_eq!(frame["d"]["seq"], 7);
        socket
            .send(Message::Text(
                json!({"op": 0, "t": "RESUMED", "d": {}}).to_string().into(),
            ))
            .await
            .unwrap();
    });
    let session = connect_session(&initial_url, TOKEN, 37377, None)
        .await
        .unwrap();
    let saved = session.resume_gateway_url().unwrap();
    let parsed = url::Url::parse(saved).unwrap();
    let mut query = parsed.query_pairs();
    assert_eq!(query.next(), Some(("v".into(), "10".into())));
    assert_eq!(query.next(), Some(("encoding".into(), "json".into())));
    let resume = ResumeState {
        session_id: session.session_id().into(),
        seq: session.last_seq(),
        resume_gateway_url: Some(saved.into()),
    };
    let _resumed = tokio::time::timeout(
        Duration::from_secs(2),
        connect_session(&initial_url, TOKEN, 37377, Some(&resume)),
    )
    .await
    .expect("RESUME must use the saved endpoint, not the initial URL")
    .unwrap();
    first.await.unwrap();
    second.await.unwrap();
}

#[tokio::test]
async fn resumable_invalid_session_during_handshake_retains_resume_state() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket = accept_async(stream).await.unwrap();
        socket
            .send(Message::Text(
                json!({"op": 10, "d": {"heartbeat_interval": 60000}})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
        let frame = socket.next().await.unwrap().unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(frame.to_text().unwrap()).unwrap()["op"],
            6
        );
        socket
            .send(Message::Text(
                json!({"op": 9, "d": true}).to_string().into(),
            ))
            .await
            .unwrap();
    });
    let resume = ResumeState {
        session_id: "old-session".into(),
        seq: Some(99),
        resume_gateway_url: None,
    };
    let result = connect_session_typed(
        &format!("ws://{address}"),
        TOKEN,
        37377,
        Some(&resume),
        Duration::from_secs(1),
    )
    .await;
    assert!(matches!(result, Err(GatewayConnectError::Recoverable(_))));
    server.await.unwrap();
}

#[tokio::test]
async fn handshake_deadline_covers_a_socket_that_never_sends_hello() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (_stream, _) = listener.accept().await.unwrap();
        tokio::time::sleep(Duration::from_secs(5)).await;
    });
    let started = tokio::time::Instant::now();
    let result = connect_session_with_timeout(
        &format!("ws://{address}"),
        TOKEN,
        37377,
        None,
        Duration::from_millis(50),
    )
    .await;
    assert!(result.is_err());
    assert!(started.elapsed() < Duration::from_secs(1));
    server.abort();
}

struct ScriptedSession {
    id: &'static str,
    seq: Option<i64>,
    events: mpsc::Receiver<DiscordStreamEvent>,
}

#[async_trait]
impl DiscordGatewaySession for ScriptedSession {
    fn session_id(&self) -> &str {
        self.id
    }
    fn last_seq(&self) -> Option<i64> {
        self.seq
    }
    async fn next(&mut self) -> EmoResult<DiscordStreamEvent> {
        self.events
            .recv()
            .await
            .ok_or_else(|| EmoError::Channel("script exhausted".into()))
    }
}

struct ScriptedConnector {
    attempts: AtomicUsize,
    established: AtomicUsize,
    panic_first: bool,
}

#[async_trait]
impl DiscordGatewayConnector for ScriptedConnector {
    async fn connect(
        &self,
        resume: Option<&ResumeState>,
    ) -> Result<Box<dyn DiscordGatewaySession>, GatewayConnectError> {
        let attempt = self.attempts.fetch_add(1, Ordering::SeqCst);
        if self.panic_first && attempt == 0 {
            panic!("intentional connector panic");
        }
        let established = self.established.fetch_add(1, Ordering::SeqCst);
        assert_eq!(
            established > 0,
            resume.is_some(),
            "recovery must RESUME after an established session"
        );
        if let Some(state) = resume {
            assert_eq!(state.session_id, "session-1");
            assert_eq!(state.seq, Some(8));
        }
        let (sender, receiver) = mpsc::channel(4);
        if (self.panic_first && attempt == 1) || (!self.panic_first && attempt == 0) {
            sender
                .send(DiscordStreamEvent::Dispatch(GatewayEvent {
                    event_type: "MESSAGE_CREATE".into(),
                    data: json!({"id": "123"}),
                }))
                .await
                .unwrap();
        }
        sender
            .send(DiscordStreamEvent::Reconnect { resume: true })
            .await
            .unwrap();
        Ok(Box::new(ScriptedSession {
            id: "session-1",
            seq: Some(8),
            events: receiver,
        }))
    }
}

async fn recovery_events(
    panic_first: bool,
) -> (mpsc::Receiver<GatewayEvent>, Arc<ScriptedConnector>) {
    let connector = Arc::new(ScriptedConnector {
        attempts: AtomicUsize::new(0),
        established: AtomicUsize::new(0),
        panic_first,
    });
    let (sender, receiver) = mpsc::channel(4);
    let connected = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (_, stop) = watch::channel(false);
    let task_connector = Arc::clone(&connector) as Arc<dyn DiscordGatewayConnector>;
    tokio::spawn(async move {
        run_gateway(
            task_connector,
            sender,
            connected,
            stop,
            Duration::from_millis(1),
        )
        .await;
    });
    (receiver, connector)
}

#[tokio::test]
async fn reconnect_resumes_latest_session_and_sequence() {
    let (mut events, connector) = recovery_events(false).await;
    let event = tokio::time::timeout(Duration::from_secs(2), events.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(event.event_type, "MESSAGE_CREATE");
    tokio::time::timeout(Duration::from_secs(2), async {
        while connector.attempts.load(Ordering::SeqCst) < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn connector_panic_reconnects_instead_of_killing_gateway() {
    let (mut events, connector) = recovery_events(true).await;
    let event = tokio::time::timeout(Duration::from_secs(2), events.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(event.event_type, "MESSAGE_CREATE");
    assert!(connector.established.load(Ordering::SeqCst) >= 1);
}

struct SequenceSession {
    seq: Option<i64>,
    events: mpsc::Receiver<(Option<i64>, DiscordStreamEvent)>,
}

#[async_trait]
impl DiscordGatewaySession for SequenceSession {
    fn session_id(&self) -> &str {
        "queue-session"
    }
    fn last_seq(&self) -> Option<i64> {
        self.seq
    }
    async fn next(&mut self) -> EmoResult<DiscordStreamEvent> {
        let (seq, event) = self
            .events
            .recv()
            .await
            .ok_or_else(|| EmoError::Channel("sequence exhausted".into()))?;
        self.seq = seq;
        Ok(event)
    }
}

struct QueueConnector {
    resumes: Mutex<Vec<Option<ResumeState>>>,
}

#[async_trait]
impl DiscordGatewayConnector for QueueConnector {
    async fn connect(
        &self,
        resume: Option<&ResumeState>,
    ) -> Result<Box<dyn DiscordGatewaySession>, GatewayConnectError> {
        self.resumes.lock().unwrap().push(resume.cloned());
        let (sender, receiver) = mpsc::channel(4);
        if resume.is_none() {
            for (seq, event_type) in [(4, "FIRST"), (5, "UNDELIVERED")] {
                sender
                    .send((
                        Some(seq),
                        DiscordStreamEvent::Dispatch(GatewayEvent {
                            event_type: event_type.into(),
                            data: Value::Null,
                        }),
                    ))
                    .await
                    .unwrap();
            }
        } else {
            sender
                .send((None, DiscordStreamEvent::Reconnect { resume: true }))
                .await
                .unwrap();
        }
        Ok(Box::new(SequenceSession {
            seq: None,
            events: receiver,
        }))
    }
}

#[tokio::test]
async fn full_queue_forces_resume_at_last_successfully_enqueued_sequence() {
    let connector = Arc::new(QueueConnector {
        resumes: Mutex::new(Vec::new()),
    });
    let (sender, mut receiver) = mpsc::channel(3);
    for _ in 0..2 {
        sender
            .send(GatewayEvent {
                event_type: "FILL".into(),
                data: Value::Null,
            })
            .await
            .unwrap();
    }
    let connected = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (_, stop) = watch::channel(false);
    let task_connector = Arc::clone(&connector) as Arc<dyn DiscordGatewayConnector>;
    let task = tokio::spawn(async move {
        run_gateway(
            task_connector,
            sender,
            connected,
            stop,
            Duration::from_millis(1),
        )
        .await;
    });
    tokio::time::timeout(Duration::from_secs(2), async {
        while {
            let resumes = connector.resumes.lock().unwrap();
            resumes.len() < 2
        } {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let (first, second) = {
        let resumes = connector.resumes.lock().unwrap();
        assert!(resumes[0].is_none());
        let second = resumes[1].as_ref().unwrap().clone();
        (resumes[0].clone(), second)
    };
    assert!(first.is_none());
    assert_eq!(second.session_id, "queue-session");
    assert_eq!(second.seq, Some(4), "must replay the undelivered seq 5");
    for expected in ["FILL", "FILL", "FIRST"] {
        assert_eq!(receiver.recv().await.unwrap().event_type, expected);
    }
    task.abort();
}

struct FailureConnector {
    rejected: bool,
    resumes: Mutex<Vec<Option<ResumeState>>>,
}

#[async_trait]
impl DiscordGatewayConnector for FailureConnector {
    async fn connect(
        &self,
        resume: Option<&ResumeState>,
    ) -> Result<Box<dyn DiscordGatewaySession>, GatewayConnectError> {
        let attempt = self.resumes.lock().unwrap().len();
        self.resumes.lock().unwrap().push(resume.cloned());
        if attempt == 1 {
            let error = EmoError::Channel("synthetic connection failure".into());
            return Err(if self.rejected {
                GatewayConnectError::SessionRejected(error)
            } else {
                GatewayConnectError::Recoverable(error)
            });
        }
        let (sender, receiver) = mpsc::channel(2);
        sender
            .send(DiscordStreamEvent::Dispatch(GatewayEvent {
                event_type: "AFTER_RECOVERY".into(),
                data: Value::Null,
            }))
            .await
            .unwrap();
        if attempt == 0 {
            sender
                .send(DiscordStreamEvent::Reconnect { resume: true })
                .await
                .unwrap();
        }
        Ok(Box::new(ScriptedSession {
            id: "session-1",
            seq: Some(8),
            events: receiver,
        }))
    }
}

async fn assert_failure_recovery_policy(rejected: bool) {
    let connector = Arc::new(FailureConnector {
        rejected,
        resumes: Mutex::new(Vec::new()),
    });
    let (sender, mut events) = mpsc::channel(4);
    let connected = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (stop_tx, stop) = watch::channel(false);
    let task_connector = Arc::clone(&connector) as Arc<dyn DiscordGatewayConnector>;
    let task = tokio::spawn(async move {
        run_gateway(
            task_connector,
            sender,
            connected,
            stop,
            Duration::from_millis(1),
        )
        .await;
    });
    for _ in 0..2 {
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), events.recv())
                .await
                .unwrap()
                .unwrap()
                .event_type,
            "AFTER_RECOVERY"
        );
    }
    let resumes = connector.resumes.lock().unwrap();
    assert!(resumes.len() >= 3);
    assert_eq!(resumes[1].as_ref().unwrap().seq, Some(8));
    if rejected {
        assert!(
            resumes[2].is_none(),
            "explicit rejection must start a new session"
        );
    } else {
        let resumed = resumes[2].as_ref().unwrap();
        assert_eq!(resumed.session_id, "session-1");
        assert_eq!(resumed.seq, Some(8), "transient failure must RESUME");
    }
    drop(resumes);
    stop_tx.send(true).unwrap();
    task.abort();
}

#[tokio::test]
async fn transient_connection_failure_retains_session_and_sequence_for_resume() {
    assert_failure_recovery_policy(false).await;
}

#[tokio::test]
async fn explicit_session_rejection_clears_resume_state() {
    assert_failure_recovery_policy(true).await;
}

#[tokio::test]
async fn recorded_fixtures_normalize_without_leaking_plaintext_in_debug() {
    let guild: Value =
        serde_json::from_str(include_str!("../tests/fixtures/message_create.json")).unwrap();
    let message = parse_message(guild["t"].as_str().unwrap(), &guild["d"]).unwrap();
    assert!(message.envelope.conversation_id.starts_with("channel:"));
    assert_eq!(
        message.envelope.reply_to.as_deref(),
        Some("523456789012345678")
    );
    assert!(!format!("{message:?}").contains("fixture body"));
    let dm: Value =
        serde_json::from_str(include_str!("../tests/fixtures/message_create_dm.json")).unwrap();
    assert!(parse_message(dm["t"].as_str().unwrap(), &dm["d"]).is_some());
    assert!(DiscordConfig::new(TOKEN, true).is_ok());
}

#[tokio::test]
async fn heartbeat_ack_keeps_session_alive_and_tracks_later_sequence() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket = accept_async(stream).await.unwrap();
        socket
            .send(Message::Text(
                json!({"op": 10, "d": {"heartbeat_interval": 1000}})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
        let _identify = socket.next().await.unwrap().unwrap();
        socket
            .send(Message::Text(
                json!({"op": 0, "s": 5, "t": "READY", "d": {
                    "session_id": "acked",
                    "resume_gateway_url": "wss://gateway.discord.gg"
                }})
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
        let heartbeat = socket.next().await.unwrap().unwrap();
        assert_eq!(
            heartbeat,
            Message::Text(json!({"op": 1, "d": 5}).to_string().into())
        );
        socket
            .send(Message::Text(json!({"op": 11}).to_string().into()))
            .await
            .unwrap();
        // If the ACK is ignored, the client will reconnect instead of reading
        // this dispatch, so the timeout below catches that regression.
        socket
            .send(Message::Text(
                json!({"op": 0, "s": 6, "t": "MESSAGE_CREATE", "d": {"id": "123"}})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
    });
    let mut session = connect_session(&format!("ws://{address}"), TOKEN, 37377, None)
        .await
        .unwrap();
    let event = tokio::time::timeout(Duration::from_secs(3), session.next())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(event, DiscordStreamEvent::Dispatch(_)));
    assert_eq!(session.last_seq(), Some(6));
    server.await.unwrap();
}

#[tokio::test]
async fn heartbeat_missing_ack_reconnects_resumably() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket = accept_async(stream).await.unwrap();
        socket
            .send(Message::Text(
                json!({"op": 10, "d": {"heartbeat_interval": 1000}})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
        let _identify = socket.next().await.unwrap().unwrap();
        socket
            .send(Message::Text(
                json!({"op": 0, "t": "READY", "d": {
                    "session_id": "no-ack",
                    "resume_gateway_url": "wss://gateway.discord.gg"
                }})
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
        let heartbeat = socket.next().await.unwrap().unwrap();
        assert_eq!(
            heartbeat,
            Message::Text(json!({"op": 1, "d": null}).to_string().into())
        );
        // Intentionally never ACK.
        tokio::time::sleep(Duration::from_millis(2200)).await;
    });
    let mut session = connect_session(&format!("ws://{address}"), TOKEN, 37377, None)
        .await
        .unwrap();
    let event = tokio::time::timeout(Duration::from_secs(3), session.next())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        event,
        DiscordStreamEvent::Reconnect { resume: true }
    ));
    server.await.unwrap();
}
