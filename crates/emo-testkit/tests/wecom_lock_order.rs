use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use emo_channel_wecom::{
    DEFAULT_WS_URL, GatewayCommand, WecomChannel, WecomConfig, WecomGatewayConnector,
    WecomGatewaySession, WecomStreamEvent, WecomTransport,
};
use emo_core::{EmoResult, SecretBytes};
use emo_daemon::{EmoPaths, ServerConfig, start};
use tokio::sync::mpsc;

struct NoopTransport;

#[async_trait]
impl WecomTransport for NoopTransport {
    async fn send_text(
        &self,
        _target: emo_channel_wecom::SendTarget,
        _text: &str,
    ) -> EmoResult<String> {
        unreachable!("the lock-order test does not send")
    }

    async fn send_file(
        &self,
        _target: emo_channel_wecom::SendTarget,
        _file_name: &str,
        _bytes: &SecretBytes,
    ) -> EmoResult<String> {
        unreachable!("the lock-order test does not send")
    }

    async fn download_file(&self, _file_key: &str) -> EmoResult<Vec<u8>> {
        unreachable!("the lock-order test does not download")
    }
}

struct ConnectedSession;

#[async_trait]
impl WecomGatewaySession for ConnectedSession {
    async fn next(&mut self) -> EmoResult<WecomStreamEvent> {
        std::future::pending().await
    }
}

struct CountingConnector {
    connects: AtomicUsize,
}

#[async_trait]
impl WecomGatewayConnector for CountingConnector {
    async fn connect(
        &self,
        _commands: Arc<tokio::sync::Mutex<mpsc::Receiver<GatewayCommand>>>,
    ) -> EmoResult<Box<dyn WecomGatewaySession>> {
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

fn channel(connector: &Arc<CountingConnector>) -> Arc<WecomChannel> {
    WecomChannel::with_connector(
        WecomConfig::new("bot_test", "secret-value", DEFAULT_WS_URL),
        Arc::new(NoopTransport),
        Arc::clone(connector) as Arc<dyn WecomGatewayConnector>,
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
    panic!("the lock owner never opened the WeCom gateway");
}

#[tokio::test]
async fn wecom_gateway_opens_only_after_the_exclusive_daemon_lock() {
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
        "a daemon that lost the lock must not open the WeCom gateway"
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
