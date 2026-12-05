use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use emo_channel_slack::gateway::SessionEvent;
use emo_channel_slack::{
    Destination, SlackChannel, SlackConfig, SlackConnector, SlackSocketSession, SlackTransport,
};
use emo_core::EmoResult;
use emo_daemon::{EmoPaths, ServerConfig, start};

struct NoopTransport;
#[async_trait]
impl SlackTransport for NoopTransport {
    async fn send_text(&self, _: Destination, _: &str, _: Option<&str>) -> EmoResult<String> {
        unreachable!("test does not send")
    }
}
struct Session {
    greeted: bool,
}
#[async_trait]
impl SlackSocketSession for Session {
    async fn next(&mut self) -> EmoResult<SessionEvent> {
        if self.greeted {
            std::future::pending().await
        } else {
            self.greeted = true;
            Ok(SessionEvent::Hello)
        }
    }
    async fn acknowledge(&mut self, _envelope_id: &str) -> EmoResult<()> {
        Ok(())
    }
}
struct CountingConnector(AtomicUsize);
#[async_trait]
impl SlackConnector for CountingConnector {
    async fn open_url(&self) -> EmoResult<String> {
        unreachable!("test overrides connect")
    }
    async fn connect(&self) -> EmoResult<Box<dyn SlackSocketSession>> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(Session { greeted: false }))
    }
}
fn channel(connector: &Arc<CountingConnector>) -> Arc<SlackChannel> {
    SlackChannel::with_transport_and_connector(
        SlackConfig::new("xapp-test", "xoxb-test"),
        Arc::new(NoopTransport),
        connector.clone(),
    )
    .unwrap()
}
async fn wait_for_connect(connector: &CountingConnector) {
    for _ in 0..100 {
        if connector.0.load(Ordering::SeqCst) > 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("lock owner never connected to Slack");
}

#[tokio::test]
async fn slack_connects_only_after_the_exclusive_daemon_lock() {
    let temp = tempfile::tempdir().unwrap();
    let paths = EmoPaths::from_home(temp.path().join("home"));
    let first_connector = Arc::new(CountingConnector(AtomicUsize::new(0)));
    let handle = start(
        paths.clone(),
        ServerConfig::default(),
        vec![channel(&first_connector)],
    )
    .await
    .unwrap();
    wait_for_connect(&first_connector).await;
    assert_eq!(first_connector.0.load(Ordering::SeqCst), 1);
    let second_connector = Arc::new(CountingConnector(AtomicUsize::new(0)));
    let error = match start(
        paths.clone(),
        ServerConfig::default(),
        vec![channel(&second_connector)],
    )
    .await
    {
        Ok(_) => panic!("a second daemon must not acquire the same home"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("already running"));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(second_connector.0.load(Ordering::SeqCst), 0);
    handle.shutdown().await.unwrap();
    let third_connector = Arc::new(CountingConnector(AtomicUsize::new(0)));
    let handle = start(
        paths,
        ServerConfig::default(),
        vec![channel(&third_connector)],
    )
    .await
    .unwrap();
    wait_for_connect(&third_connector).await;
    handle.shutdown().await.unwrap();
}
