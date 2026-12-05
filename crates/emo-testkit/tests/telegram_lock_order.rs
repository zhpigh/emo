use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use emo_channel_telegram::{TelegramChannel, TelegramConfig, TelegramTransport, TransportError};
use emo_daemon::{EmoPaths, ServerConfig, start};
use serde_json::Value;

struct CountingTransport {
    polls: Arc<AtomicUsize>,
}

#[async_trait]
impl TelegramTransport for CountingTransport {
    async fn get_updates(
        &self,
        _offset: Option<i64>,
        _timeout_seconds: u32,
    ) -> Result<Vec<Value>, TransportError> {
        self.polls.fetch_add(1, Ordering::SeqCst);
        std::future::pending().await
    }

    async fn send_text(
        &self,
        _chat_id: i64,
        _text: &str,
        _reply_to: Option<i64>,
        _message_thread_id: Option<i64>,
    ) -> Result<String, TransportError> {
        unreachable!("the lock-order test does not send")
    }
}

fn channel(polls: &Arc<AtomicUsize>) -> Arc<TelegramChannel> {
    TelegramChannel::with_transport(
        TelegramConfig::new("123456:fixture-secret"),
        Arc::new(CountingTransport {
            polls: Arc::clone(polls),
        }),
    )
    .unwrap()
}

async fn wait_for_poll(polls: &Arc<AtomicUsize>) {
    for _ in 0..100 {
        if polls.load(Ordering::SeqCst) > 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the lock owner never polled Telegram");
}

#[tokio::test]
async fn telegram_polling_starts_only_after_the_exclusive_daemon_lock() {
    let temp = tempfile::tempdir().unwrap();
    let paths = EmoPaths::from_home(temp.path().join("user/.local/share/emo"));
    let first_polls = Arc::new(AtomicUsize::new(0));
    let handle = start(
        paths.clone(),
        ServerConfig::default(),
        vec![channel(&first_polls)],
    )
    .await
    .unwrap();
    wait_for_poll(&first_polls).await;
    assert_eq!(first_polls.load(Ordering::SeqCst), 1);

    let second_polls = Arc::new(AtomicUsize::new(0));
    let error = match start(
        paths.clone(),
        ServerConfig::default(),
        vec![channel(&second_polls)],
    )
    .await
    {
        Ok(_) => panic!("a second daemon must not acquire this home"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("already running"));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        second_polls.load(Ordering::SeqCst),
        0,
        "a daemon that lost the lock must never contact Telegram"
    );
    handle.shutdown().await.unwrap();

    let third_polls = Arc::new(AtomicUsize::new(0));
    let handle = start(paths, ServerConfig::default(), vec![channel(&third_polls)])
        .await
        .unwrap();
    wait_for_poll(&third_polls).await;
    assert_eq!(third_polls.load(Ordering::SeqCst), 1);
    handle.shutdown().await.unwrap();
}
