use std::sync::Arc;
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
    DiscordGatewayConnector, DiscordGatewaySession, DiscordStreamEvent, GatewayEvent, ResumeState,
    connect_session, run_gateway,
};
use crate::parse_message;

const TOKEN: &str = "synthetic-discord-token-1234567890";

async fn loopback_url() -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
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
                    "op": 0, "s": 7, "t": "READY", "d": {"session_id": "session-1"}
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
    (format!("ws://{address}"), task)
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
    };
    let session = connect_session(&format!("ws://{address}"), TOKEN, 37377, Some(&resume))
        .await
        .unwrap();
    assert_eq!(session.session_id(), "old-session");
    assert_eq!(session.last_seq(), Some(99));
    server.await.unwrap();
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
    panic_first: bool,
}

#[async_trait]
impl DiscordGatewayConnector for ScriptedConnector {
    async fn connect(
        &self,
        resume: Option<&ResumeState>,
    ) -> EmoResult<Box<dyn DiscordGatewaySession>> {
        let attempt = self.attempts.fetch_add(1, Ordering::SeqCst);
        if self.panic_first && attempt == 0 {
            panic!("intentional connector panic");
        }
        assert_eq!(attempt > 0, resume.is_some(), "recovery must RESUME");
        if let Some(state) = resume {
            assert_eq!(state.session_id, "session-1");
            assert_eq!(state.seq, Some(8));
        }
        let (sender, receiver) = mpsc::channel(4);
        if attempt == 0 {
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
    let (_events, connector) = recovery_events(true).await;
    tokio::time::timeout(Duration::from_secs(2), async {
        while connector.attempts.load(Ordering::SeqCst) < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn full_queue_forces_resume_instead_of_silent_loss() {
    let connector = Arc::new(ScriptedConnector {
        attempts: AtomicUsize::new(0),
        panic_first: false,
    });
    let (sender, _receiver) = mpsc::channel(1);
    sender
        .send(GatewayEvent {
            event_type: "FILL".into(),
            data: Value::Null,
        })
        .await
        .unwrap();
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
        while connector.attempts.load(Ordering::SeqCst) < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    task.abort();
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
                json!({"op": 0, "s": 5, "t": "READY", "d": {"session_id": "acked"}})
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
                json!({"op": 0, "t": "READY", "d": {"session_id": "no-ack"}})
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
