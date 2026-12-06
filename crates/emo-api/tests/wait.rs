use std::sync::Arc;
use std::time::Duration;

use emo_api::{Application, Operation, ReadRequest};
use emo_core::{EmoError, PROTOCOL_VERSION};
use emo_daemon::{
    Command, DaemonHandle, EmoPaths, IpcClient, Request, Response, ResponseBody, ServerConfig,
    start,
};
use emo_testkit::{FakeChannel, FakeInjector};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

type Fixture = (
    tempfile::TempDir,
    EmoPaths,
    Arc<FakeChannel>,
    FakeInjector,
    DaemonHandle,
);

async fn fixture() -> Fixture {
    let temp = tempfile::tempdir().unwrap();
    let paths = EmoPaths::from_home(temp.path().join("emo-home"));
    let (channel, injector) = FakeChannel::new();
    let channel = Arc::new(channel);
    let handle = start(
        paths.clone(),
        ServerConfig::default(),
        vec![channel.clone()],
    )
    .await
    .unwrap();
    (temp, paths, channel, injector, handle)
}

fn app(paths: &EmoPaths) -> Application {
    Application::with_client(IpcClient::new(paths), Operation::MessagesWait)
}

async fn waiter_count(paths: &EmoPaths) -> usize {
    let response = IpcClient::new(paths)
        .request(Command::Status)
        .await
        .unwrap();
    let ResponseBody::Status { waiters, .. } = response else {
        panic!("expected status response");
    };
    waiters
}

async fn wait_for_waiters(paths: &EmoPaths, expected: usize) {
    for _ in 0..500 {
        if waiter_count(paths).await == expected {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("waiter count never reached {expected}");
}

async fn wait_for_message(paths: &EmoPaths, message_id: &str) {
    for _ in 0..1_000 {
        let mut after = None;
        loop {
            let page = app(paths)
                .read(&ReadRequest {
                    after: after.clone(),
                    limit: Some(100),
                    ..ReadRequest::default()
                })
                .await
                .unwrap();
            let messages = &page.messages;
            if messages.is_empty() {
                break;
            }
            if messages
                .iter()
                .any(|message| message.envelope.message_id == message_id)
            {
                return;
            }
            let last = messages.last().unwrap().envelope.message_id.clone();
            if after.as_ref() == Some(&last) {
                break;
            }
            after = Some(last);
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("message {message_id} was not accepted");
}

#[tokio::test]
async fn wait_returns_an_immediate_match_without_polling() {
    let (_temp, paths, _channel, injector, handle) = fixture().await;
    injector
        .inject_text("conv", "msg-1", "matched body")
        .unwrap();

    let outcome = app(&paths)
        .wait(
            &ReadRequest {
                conversation_id: Some("conv".into()),
                ..ReadRequest::default()
            },
            Duration::from_secs(2),
        )
        .await
        .unwrap();

    assert!(!outcome.timed_out);
    assert_eq!(outcome.messages.len(), 1);
    assert_eq!(outcome.messages[0].envelope.message_id, "msg-1");
    assert_eq!(outcome.messages[0].text.as_deref(), Some("matched body"));
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn wait_deadline_is_a_successful_timeout_result() {
    let (_temp, paths, _channel, _injector, handle) = fixture().await;

    let outcome = app(&paths)
        .wait(
            &ReadRequest {
                conversation_id: Some("missing".into()),
                ..ReadRequest::default()
            },
            Duration::from_millis(150),
        )
        .await
        .unwrap();

    assert!(outcome.timed_out);
    assert!(outcome.messages.is_empty());
    assert_eq!(waiter_count(&paths).await, 0);
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn wait_honors_conversation_and_cursor_filters() {
    let (_temp, paths, _channel, injector, handle) = fixture().await;
    injector
        .inject_text("other", "msg-other", "wrong conversation")
        .unwrap();
    injector.inject_text("target", "msg-1", "first").unwrap();

    let filtered = app(&paths)
        .wait(
            &ReadRequest {
                conversation_id: Some("missing".into()),
                ..ReadRequest::default()
            },
            Duration::from_millis(150),
        )
        .await
        .unwrap();
    assert!(filtered.timed_out);
    assert!(filtered.messages.is_empty());

    let after_first = app(&paths)
        .wait(
            &ReadRequest {
                conversation_id: Some("target".into()),
                after: Some("msg-1".into()),
                ..ReadRequest::default()
            },
            Duration::from_millis(150),
        )
        .await
        .unwrap();
    assert!(after_first.timed_out);
    assert!(after_first.messages.is_empty());

    injector.inject_text("target", "msg-2", "second").unwrap();
    let next = app(&paths)
        .wait(
            &ReadRequest {
                conversation_id: Some("target".into()),
                after: Some("msg-1".into()),
                ..ReadRequest::default()
            },
            Duration::from_secs(2),
        )
        .await
        .unwrap();
    assert!(!next.timed_out);
    assert_eq!(next.messages.len(), 1);
    assert_eq!(next.messages[0].envelope.message_id, "msg-2");
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn wait_wakes_when_a_message_arrives() {
    let (_temp, paths, _channel, injector, handle) = fixture().await;
    let waiting_paths = paths.clone();
    let waiting = tokio::spawn(async move {
        app(&waiting_paths)
            .wait(
                &ReadRequest {
                    conversation_id: Some("conv".into()),
                    ..ReadRequest::default()
                },
                Duration::from_secs(5),
            )
            .await
    });
    wait_for_waiters(&paths, 1).await;
    injector
        .inject_text("conv", "msg-wake", "wake body")
        .unwrap();

    let outcome = tokio::time::timeout(Duration::from_secs(2), waiting)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(!outcome.timed_out);
    assert_eq!(outcome.messages[0].envelope.message_id, "msg-wake");
    assert_eq!(waiter_count(&paths).await, 0);
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn wait_can_be_cancelled_from_a_separate_client() {
    let (_temp, paths, _channel, _injector, handle) = fixture().await;
    let waiting_paths = paths.clone();
    let waiting = tokio::spawn(async move {
        app(&waiting_paths)
            .wait_with_id(
                "cancel-this-wait",
                &ReadRequest::default(),
                Duration::from_secs(10),
            )
            .await
    });
    wait_for_waiters(&paths, 1).await;

    let control = app(&paths);
    assert!(control.cancel("cancel-this-wait").await.unwrap());
    let result = tokio::time::timeout(Duration::from_secs(2), waiting)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(result, Err(EmoError::Cancelled)));
    wait_for_waiters(&paths, 0).await;
    assert!(!control.cancel("cancel-this-wait").await.unwrap());
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn cancellation_and_completion_have_one_terminal_result() {
    let (_temp, paths, _channel, injector, handle) = fixture().await;
    for round in 0..32 {
        let wait_id = format!("terminal-race-{round}");
        let conversation = format!("race-conv-{round}");
        let request = ReadRequest {
            conversation_id: Some(conversation.clone()),
            ..ReadRequest::default()
        };
        let waiting_paths = paths.clone();
        let racing_id = wait_id.clone();
        let waiting = tokio::spawn(async move {
            app(&waiting_paths)
                .wait_with_id(&racing_id, &request, Duration::from_secs(10))
                .await
        });
        wait_for_waiters(&paths, 1).await;
        let control = app(&paths);
        let cancel_id = wait_id.clone();
        let cancellation = tokio::spawn(async move { control.cancel(&cancel_id).await });
        injector
            .inject_text(&conversation, &format!("race-{round}"), "synthetic")
            .unwrap();
        let cancelled = cancellation.await.unwrap().unwrap();
        let result = tokio::time::timeout(Duration::from_secs(2), waiting)
            .await
            .unwrap()
            .unwrap();
        match (cancelled, result) {
            (true, Err(EmoError::Cancelled)) => {}
            (false, Ok(outcome)) => {
                assert!(!outcome.timed_out);
                assert_eq!(outcome.messages.len(), 1);
                assert_eq!(
                    outcome.messages[0].envelope.message_id,
                    format!("race-{round}")
                );
            }
            (cancelled, result) => {
                panic!("inconsistent terminal decision: cancelled={cancelled}, result={result:?}")
            }
        }
        wait_for_waiters(&paths, 0).await;
    }
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn client_disconnect_removes_the_waiter() {
    let (_temp, paths, _channel, _injector, handle) = fixture().await;
    let waiting_paths = paths.clone();
    let waiting = tokio::spawn(async move {
        app(&waiting_paths)
            .wait_with_id(
                "dropped-client",
                &ReadRequest::default(),
                Duration::from_secs(10),
            )
            .await
    });
    wait_for_waiters(&paths, 1).await;

    waiting.abort();
    let _ = waiting.await;
    wait_for_waiters(&paths, 0).await;
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn daemon_shutdown_and_restart_leave_no_waiters() {
    let (_temp, paths, channel, _injector, handle) = fixture().await;
    let waiting_paths = paths.clone();
    let waiting = tokio::spawn(async move {
        app(&waiting_paths)
            .wait_with_id(
                "restart-wait",
                &ReadRequest::default(),
                Duration::from_secs(10),
            )
            .await
    });
    wait_for_waiters(&paths, 1).await;

    handle.shutdown().await.unwrap();
    let result = tokio::time::timeout(Duration::from_secs(2), waiting)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(result, Err(EmoError::DaemonStopping)));

    let restarted = start(
        paths.clone(),
        ServerConfig::default(),
        vec![channel.clone()],
    )
    .await
    .unwrap();
    assert_eq!(waiter_count(&paths).await, 0);
    assert!(!app(&paths).cancel("restart-wait").await.unwrap());
    restarted.shutdown().await.unwrap();
}

#[tokio::test]
async fn reused_wait_id_ignores_stale_registration_state() {
    let (_temp, paths, _channel, _injector, handle) = fixture().await;
    let stale_paths = paths.clone();
    let stale = tokio::spawn(async move {
        app(&stale_paths)
            .wait_with_id(
                "reused-id",
                &ReadRequest::default(),
                Duration::from_millis(50),
            )
            .await
    });
    let stale_result = stale.await.unwrap().unwrap();
    assert!(stale_result.timed_out);

    let waiting_paths = paths.clone();
    let current = tokio::spawn(async move {
        app(&waiting_paths)
            .wait_with_id(
                "reused-id",
                &ReadRequest::default(),
                Duration::from_secs(10),
            )
            .await
    });
    wait_for_waiters(&paths, 1).await;
    assert!(!app(&paths).cancel("already-cancelled-id").await.unwrap());
    assert_eq!(waiter_count(&paths).await, 1);
    assert!(app(&paths).cancel("reused-id").await.unwrap());
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(2), current)
            .await
            .unwrap()
            .unwrap(),
        Err(EmoError::Cancelled)
    ));
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn waiters_are_bounded() {
    let (_temp, paths, _channel, _injector, handle) = fixture().await;
    let mut tasks = Vec::new();
    for index in 0..emo_daemon::ipc::MAX_WAITERS {
        let task_paths = paths.clone();
        tasks.push(tokio::spawn(async move {
            app(&task_paths)
                .wait_with_id(
                    format!("bounded-{index}"),
                    &ReadRequest::default(),
                    Duration::from_secs(30),
                )
                .await
        }));
    }
    wait_for_waiters(&paths, emo_daemon::ipc::MAX_WAITERS).await;

    let extra = app(&paths)
        .wait_with_id(
            "bounded-over-limit",
            &ReadRequest::default(),
            Duration::from_secs(1),
        )
        .await;
    assert!(matches!(extra, Err(EmoError::WaiterLimit)));

    handle.shutdown().await.unwrap();
    for task in tasks {
        let _ = task.await;
    }
}

#[tokio::test]
async fn subscribe_is_bounded_and_reports_an_overflow_cursor() {
    let (_temp, paths, _channel, injector, handle) = fixture().await;
    injector.inject_text("conv", "seed", "seed").unwrap();
    wait_for_message(&paths, "seed").await;

    let token = tokio::fs::read_to_string(paths.token()).await.unwrap();
    let stream = UnixStream::connect(paths.socket()).await.unwrap();
    let (reader, mut writer) = stream.into_split();
    let mut lines = BufReader::new(reader).lines();
    let request = Request {
        protocol: PROTOCOL_VERSION,
        token: zeroize::Zeroizing::new(token.trim().to_owned()),
        id: 1,
        command: Command::Subscribe {
            conversation_id: None,
            after: Some("seed".into()),
        },
    };
    let mut bytes = serde_json::to_vec(&request).unwrap();
    bytes.push(b'\n');
    writer.write_all(&bytes).await.unwrap();
    writer.flush().await.unwrap();

    let ack: Response = serde_json::from_str(
        &tokio::time::timeout(Duration::from_secs(2), lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert!(matches!(ack.body, ResponseBody::Subscribed));

    // The cursor is honored: only messages after `seed` are delivered.
    injector
        .inject_text("conv", "cursor-check", "cursor")
        .unwrap();
    let first_event: Response = serde_json::from_str(
        &tokio::time::timeout(Duration::from_secs(2), lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    let ResponseBody::Event { message } = first_event.body else {
        panic!("expected an event, got {first_event:?}");
    };
    assert_eq!(message.envelope.message_id, "cursor-check");
    let mut last_delivered = message.envelope.message_id.clone();

    // Flood an unread client until the bounded queue overflows. The overflow
    // notification is out of band, so it arrives even though event delivery is
    // backed up.
    for index in 0..1024 {
        injector
            .inject_text("conv", &format!("flood-{index}"), "x")
            .unwrap();
    }
    // Wait until the final injected message reaches the ring. This ensures
    // every earlier flood message has been processed before resubscribing.
    wait_for_message(&paths, "flood-1023").await;
    let overflow = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let line = lines.next_line().await.unwrap().unwrap();
            let response: Response = serde_json::from_str(&line).unwrap();
            match response.body {
                ResponseBody::Event { message } => {
                    last_delivered = message.envelope.message_id.clone();
                }
                ResponseBody::SubscriptionOverflow { cursor } => break cursor,
                other => panic!("unexpected subscription response: {other:?}"),
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(overflow.as_deref(), Some(last_delivered.as_str()));

    // The old subscriber is gone. A message published before the replacement
    // registration is not replayed, even though its cursor is supplied.
    injector.inject_text("conv", "overflow-gap", "gap").unwrap();
    // The injector only enqueues. Seeing the next FIFO item in the ring proves
    // that publication of the gap item finished before the new subscription.
    injector
        .inject_text("barrier", "gap-published", "marker")
        .unwrap();
    wait_for_message(&paths, "gap-published").await;
    let replacement = Request {
        protocol: PROTOCOL_VERSION,
        token: zeroize::Zeroizing::new(token.trim().to_owned()),
        id: 2,
        command: Command::Subscribe {
            conversation_id: Some("conv".into()),
            after: overflow,
        },
    };
    let mut bytes = serde_json::to_vec(&replacement).unwrap();
    bytes.push(b'\n');
    writer.write_all(&bytes).await.unwrap();
    writer.flush().await.unwrap();
    let replacement_ack: Response = serde_json::from_str(
        &tokio::time::timeout(Duration::from_secs(2), lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert!(matches!(replacement_ack.body, ResponseBody::Subscribed));

    injector
        .inject_text("conv", "after-resubscribe", "after")
        .unwrap();
    let next_event: Response = serde_json::from_str(
        &tokio::time::timeout(Duration::from_secs(2), lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    let ResponseBody::Event { message } = next_event.body else {
        panic!("expected an event, got {next_event:?}");
    };
    assert_eq!(message.envelope.message_id, "after-resubscribe");
    drop(writer);
    handle.shutdown().await.unwrap();
}
