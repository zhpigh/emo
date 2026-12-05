use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use emo_channel_discord::{
    DiscordChannel, DiscordConfig, DiscordGatewayConnector, DiscordGatewaySession,
    DiscordStreamEvent, DiscordTransport, GatewayConnectError, ResumeState,
};
use emo_core::EmoResult;
use emo_daemon::{EmoPaths, ServerConfig, start};

struct NoopTransport;

#[async_trait]
impl DiscordTransport for NoopTransport {
    async fn send_text(
        &self,
        _channel_id: &str,
        _text: &str,
        _reply_to: Option<&str>,
    ) -> EmoResult<String> {
        unreachable!("the lock-order test does not send")
    }
}

struct ConnectedSession;

#[async_trait]
impl DiscordGatewaySession for ConnectedSession {
    fn session_id(&self) -> &str {
        "lock-order-session"
    }

    fn last_seq(&self) -> Option<i64> {
        None
    }

    async fn next(&mut self) -> EmoResult<DiscordStreamEvent> {
        std::future::pending().await
    }
}

struct CountingConnector {
    connects: AtomicUsize,
}

#[async_trait]
impl DiscordGatewayConnector for CountingConnector {
    async fn connect(
        &self,
        _resume: Option<&ResumeState>,
    ) -> Result<Box<dyn DiscordGatewaySession>, GatewayConnectError> {
        self.connects.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(ConnectedSession))
    }
}

impl CountingConnector {
    fn new() -> Self {
        Self {
            connects: AtomicUsize::new(0),
        }
    }

    fn count(&self) -> usize {
        self.connects.load(Ordering::SeqCst)
    }
}

fn channel(connector: &Arc<CountingConnector>) -> Arc<DiscordChannel> {
    DiscordChannel::with_connector(
        DiscordConfig::new("synthetic-discord-token-1234567890", true).unwrap(),
        Arc::new(NoopTransport),
        Arc::clone(connector) as Arc<dyn DiscordGatewayConnector>,
    )
    .unwrap()
}

async fn wait_for_connect(connector: &CountingConnector) {
    for _ in 0..100 {
        if connector.count() > 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the lock owner never opened the Discord gateway");
}

#[tokio::test]
async fn discord_gateway_opens_only_after_the_exclusive_daemon_lock() {
    let temp = tempfile::tempdir().unwrap();
    let paths = EmoPaths::from_home(temp.path().join("user").join(".local/share/emo"));

    let first_connector = Arc::new(CountingConnector::new());
    let first = channel(&first_connector);
    let handle = start(paths.clone(), ServerConfig::default(), vec![first])
        .await
        .unwrap();
    wait_for_connect(&first_connector).await;
    assert_eq!(first_connector.count(), 1, "the lock owner connects once");

    let second_connector = Arc::new(CountingConnector::new());
    let second = channel(&second_connector);
    let error = match start(paths.clone(), ServerConfig::default(), vec![second]).await {
        Ok(_) => panic!("a second daemon must not acquire the same home"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("already running"));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        second_connector.count(),
        0,
        "a daemon that lost the lock must not open the Discord gateway"
    );

    handle.shutdown().await.unwrap();

    let third_connector = Arc::new(CountingConnector::new());
    let third = channel(&third_connector);
    let handle = start(paths, ServerConfig::default(), vec![third])
        .await
        .unwrap();
    wait_for_connect(&third_connector).await;
    assert_eq!(
        third_connector.count(),
        1,
        "a fresh lock owner connects once"
    );
    handle.shutdown().await.unwrap();
}
