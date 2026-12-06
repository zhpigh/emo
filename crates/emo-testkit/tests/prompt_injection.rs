use std::sync::Arc;
use std::time::Duration;

use emo_core::MessageView;
use emo_daemon::{Command, EmoPaths, IpcClient, ResponseBody, ServerConfig, start};
use emo_testkit::{FakeChannel, PROMPT_INJECTION_FIXTURES};

#[tokio::test]
async fn prompt_injection_placeholders_remain_opaque_message_data() {
    let temp = tempfile::tempdir().unwrap();
    let paths = EmoPaths::from_home(temp.path().join("home"));
    let (channel, injector) = FakeChannel::new();
    let handle = start(
        paths.clone(),
        ServerConfig::default(),
        vec![Arc::new(channel)],
    )
    .await
    .unwrap();
    let client = IpcClient::new(&paths);
    for (index, fixture) in PROMPT_INJECTION_FIXTURES.iter().enumerate() {
        injector
            .inject_text("injection", &format!("fixture-{index}"), fixture)
            .unwrap();
    }

    let mut messages: Vec<MessageView> = Vec::new();
    for _ in 0..50 {
        let ResponseBody::Messages {
            messages: current, ..
        } = client
            .request(Command::ReadMessages {
                conversation_id: Some("injection".into()),
                after: None,
                limit: Some(10),
            })
            .await
            .unwrap()
        else {
            panic!("expected messages");
        };
        if current.len() == PROMPT_INJECTION_FIXTURES.len() {
            messages = current;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(messages.len(), PROMPT_INJECTION_FIXTURES.len());
    for fixture in PROMPT_INJECTION_FIXTURES {
        assert!(
            messages
                .iter()
                .any(|message| message.text.as_deref() == Some(*fixture))
        );
    }
    handle.shutdown().await.unwrap();
}
