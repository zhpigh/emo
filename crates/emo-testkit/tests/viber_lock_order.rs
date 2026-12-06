use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use emo_channel_viber::{TransportError, ViberChannel, ViberConfig, ViberTransport};
use emo_core::Channel;
use emo_daemon::{EmoPaths, ServerConfig, start};

struct CountingTransport {
    readiness_calls: Arc<AtomicUsize>,
}

#[async_trait]
impl ViberTransport for CountingTransport {
    async fn account_info(&self) -> Result<(), TransportError> {
        self.readiness_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn send_text(
        &self,
        _receiver: &str,
        _sender_name: &str,
        _text: &str,
    ) -> Result<String, TransportError> {
        unreachable!("the lock-order test does not send")
    }
}

fn channel(readiness_calls: &Arc<AtomicUsize>) -> Arc<ViberChannel> {
    ViberChannel::with_transport(
        ViberConfig::new("fixture-secret", "emo", vec!["viber-user-123=".to_owned()]),
        Arc::new(CountingTransport {
            readiness_calls: Arc::clone(readiness_calls),
        }),
    )
    .unwrap()
}

#[tokio::test]
async fn viber_readiness_starts_only_after_the_exclusive_daemon_lock() {
    let temp = tempfile::tempdir().unwrap();
    let paths = EmoPaths::from_home(temp.path().join("user/.local/share/emo"));
    let first_calls = Arc::new(AtomicUsize::new(0));
    let first = channel(&first_calls);
    let handle = start(paths.clone(), ServerConfig::default(), vec![first.clone()])
        .await
        .unwrap();
    assert_eq!(first_calls.load(Ordering::SeqCst), 1);
    assert!(first.info().connected);

    let second_calls = Arc::new(AtomicUsize::new(0));
    let error = match start(
        paths.clone(),
        ServerConfig::default(),
        vec![channel(&second_calls)],
    )
    .await
    {
        Ok(_) => panic!("a second daemon must not acquire this home"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("already running"));
    assert_eq!(
        second_calls.load(Ordering::SeqCst),
        0,
        "a daemon that lost the lock must never contact Viber"
    );
    handle.shutdown().await.unwrap();
    assert!(!first.info().connected);

    let third_calls = Arc::new(AtomicUsize::new(0));
    let third = channel(&third_calls);
    let handle = start(paths, ServerConfig::default(), vec![third.clone()])
        .await
        .unwrap();
    assert_eq!(third_calls.load(Ordering::SeqCst), 1);
    assert!(third.info().connected);
    handle.shutdown().await.unwrap();
}
