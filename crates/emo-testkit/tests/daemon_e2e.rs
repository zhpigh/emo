use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use emo_core::{
    AttachmentRef, Channel, ChannelInfo, ChannelSender, EmoError, EmoResult, EventSource,
    InboundMessage, Policy, RateBudget, SecretBytes, SentRef,
};
use emo_daemon::{Command, EmoPaths, IpcClient, ResponseBody, ServerConfig, start};
use emo_testkit::{FakeChannel, FakeDesktopChannel};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

struct MetadataChannel {
    inner: FakeChannel,
    metadata_available: Arc<AtomicBool>,
}

#[async_trait]
impl EventSource for MetadataChannel {
    fn id(&self) -> &str {
        self.inner.id()
    }

    async fn next_event(&self) -> Option<InboundMessage> {
        self.inner.next_event().await
    }

    async fn shutdown(&self) {
        self.inner.shutdown().await;
    }
}

#[async_trait]
impl ChannelSender for MetadataChannel {
    async fn send_text(
        &self,
        conversation_id: &str,
        text: &SecretBytes,
        reply_to: Option<&str>,
    ) -> EmoResult<SentRef> {
        self.inner.send_text(conversation_id, text, reply_to).await
    }

    async fn send_file(
        &self,
        conversation_id: &str,
        file_name: &str,
        bytes: &SecretBytes,
        reply_to: Option<&str>,
    ) -> EmoResult<SentRef> {
        self.inner
            .send_file(conversation_id, file_name, bytes, reply_to)
            .await
    }

    async fn download_file(
        &self,
        attachment: &AttachmentRef,
        destination: &std::path::Path,
    ) -> EmoResult<u64> {
        self.inner.download_file(attachment, destination).await
    }
}

#[async_trait]
impl Channel for MetadataChannel {
    fn info(&self) -> ChannelInfo {
        self.inner.info()
    }

    fn email_metadata(&self, _message_id: &str) -> Option<Value> {
        self.metadata_available.load(Ordering::SeqCst).then(|| {
            json!({
                "account_id": "acct",
                "folder": "INBOX",
                "uidvalidity": 1,
                "uid": 7,
                "rfc_message_id": "<fixture@example.test>",
                "thread_id": "email:conv:fixture",
                "subject": "fixture",
                "has_attachments": false
            })
        })
    }

    async fn connect(&self) -> EmoResult<()> {
        self.inner.connect().await
    }
}

fn paths(root: &std::path::Path) -> EmoPaths {
    EmoPaths::from_home(root.join("user").join(".local/share/emo"))
}

#[tokio::test]
async fn fake_channel_round_trip_and_restart() {
    let temp = tempfile::tempdir().unwrap();
    let paths = paths(temp.path());
    let (channel, injector) = FakeChannel::new();
    let channel = Arc::new(channel);
    let handle = start(
        paths.clone(),
        ServerConfig {
            policy: Policy {
                allow_send: true,
                ..Policy::default()
            },
            ..ServerConfig::default()
        },
        vec![channel.clone()],
    )
    .await
    .unwrap();
    let client = IpcClient::new(&paths);
    let ResponseBody::Channels { channels } = client.request(Command::ListChannels).await.unwrap()
    else {
        panic!("expected channels");
    };
    assert_eq!(channels.len(), 1);
    assert_eq!(channels[0].id, "fake");

    injector
        .inject_text("conv-1", "msg-in-1", "round trip body")
        .unwrap();
    let mut received = Vec::new();
    for _ in 0..50 {
        let ResponseBody::Messages { messages, .. } = client
            .request(Command::ReadMessages {
                conversation_id: Some("conv-1".into()),
                after: None,
                limit: Some(10),
            })
            .await
            .unwrap()
        else {
            panic!("expected messages");
        };
        if !messages.is_empty() {
            received = messages;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(received.len(), 1);
    assert_eq!(received[0].text.as_deref(), Some("round trip body"));
    assert_eq!(received[0].envelope.message_id, "msg-in-1");

    let ResponseBody::Sent { sent } = client
        .request(Command::SendMessage {
            channel: "fake".into(),
            conversation_id: "conv-1".into(),
            body_base64: String::from("b3V0Ym91bmQgYm9keQ==").into(),
            file_name: None,
            reply_to: None,
            email: None,

            desktop_target_label: None,
        })
        .await
        .unwrap()
    else {
        panic!("expected sent");
    };
    assert_eq!(sent.conversation_id, "conv-1");
    let outbound = channel.outbound();
    assert_eq!(outbound.len(), 1);
    assert_eq!(outbound[0].kind, "text");
    assert_eq!(outbound[0].body_size, "outbound body".len());

    let ResponseBody::Status { task_facts, .. } = client.request(Command::Status).await.unwrap()
    else {
        panic!("expected status");
    };
    assert_eq!(task_facts, 2);

    let old_token = std::fs::read_to_string(&handle.token_path).unwrap();
    handle.shutdown().await.unwrap();

    let (channel2, _injector2) = FakeChannel::new();
    let handle2 = start(
        paths.clone(),
        ServerConfig::default(),
        vec![Arc::new(channel2)],
    )
    .await
    .unwrap();
    assert_ne!(
        old_token,
        std::fs::read_to_string(&handle2.token_path).unwrap()
    );
    let client2 = IpcClient::new(&paths);
    let ResponseBody::Messages { messages, .. } = client2
        .request(Command::ReadMessages {
            conversation_id: None,
            after: None,
            limit: Some(10),
        })
        .await
        .unwrap()
    else {
        panic!("expected messages");
    };
    assert!(messages.is_empty(), "restart must clear the memory ring");
    let ResponseBody::Status { task_facts, .. } = client2.request(Command::Status).await.unwrap()
    else {
        panic!("expected status");
    };
    assert_eq!(task_facts, 2, "task facts survive restart");
    handle2.shutdown().await.unwrap();
}

#[tokio::test]
async fn daemon_size_errors_keep_structured_limit_details() {
    let temp = tempfile::tempdir().unwrap();
    let paths = paths(temp.path());
    let (channel, _injector) = FakeChannel::new();
    let channel = Arc::new(channel);
    let handle = start(
        paths.clone(),
        ServerConfig {
            // The owner enabled sending for this fixture; the assertion
            // exercises the structured size limit, not the kill switch.
            policy: Policy {
                allow_send: true,
                ..Policy::default()
            },
            ..ServerConfig::default()
        },
        vec![channel.clone()],
    )
    .await
    .unwrap();
    let size = emo_core::DEFAULT_MAX_MESSAGE_BYTES + 1;
    let error = IpcClient::new(&paths)
        .request(Command::SendMessage {
            channel: "fake".into(),
            conversation_id: "conv-size".into(),
            body_base64: zeroize::Zeroizing::new(BASE64.encode(vec![b'x'; size])),
            file_name: None,
            reply_to: None,
            email: None,

            desktop_target_label: None,
        })
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        EmoError::MessageTooLarge {
            size: actual,
            limit
        } if actual == size && limit == emo_core::DEFAULT_MAX_MESSAGE_BYTES
    ));
    assert!(channel.outbound().is_empty());
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn unsupported_file_send_does_not_consume_the_shared_budget() {
    let temp = tempfile::tempdir().unwrap();
    let paths = paths(temp.path());
    let (channel, _injector) = FakeChannel::new();
    let channel = Arc::new(channel);
    let handle = start(
        paths.clone(),
        ServerConfig {
            policy: Policy {
                // The owner enabled sending for this fixture; the assertions
                // exercise the budget and size rules, not the kill switch.
                allow_send: true,
                rate: RateBudget {
                    per_minute: 1,
                    per_hour: 1,
                },
                ..Policy::default()
            },
            ..ServerConfig::default()
        },
        vec![channel.clone(), Arc::new(FakeDesktopChannel::new())],
    )
    .await
    .unwrap();
    let client = IpcClient::new(&paths);
    let unsupported = client
        .request(Command::SendMessage {
            channel: "wechat".into(),
            conversation_id: "synthetic-desktop-target".into(),
            body_base64: zeroize::Zeroizing::new(BASE64.encode(b"synthetic-file")),
            file_name: Some("synthetic.txt".into()),
            reply_to: None,
            email: None,

            desktop_target_label: None,
        })
        .await;
    // The legacy desktop fixture has no file-send capability and is rejected
    // before the budget is charged.
    assert!(matches!(unsupported, Err(EmoError::ChannelUnavailable)));

    assert!(
        client
            .request(Command::SendMessage {
                channel: "fake".into(),
                conversation_id: "conv-budget".into(),
                body_base64: zeroize::Zeroizing::new(BASE64.encode(b"budget-check")),
                file_name: None,
                reply_to: None,
                email: None,

                desktop_target_label: None,
            })
            .await
            .is_ok()
    );
    assert!(matches!(
        client
            .request(Command::SendMessage {
                channel: "fake".into(),
                conversation_id: "conv-budget".into(),
                body_base64: zeroize::Zeroizing::new(BASE64.encode(b"over-budget")),
                file_name: None,
                reply_to: None,
                email: None,

                desktop_target_label: None,
            })
            .await,
        Err(EmoError::BudgetExceeded { .. })
    ));
    assert_eq!(channel.outbound().len(), 1);
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn channel_connect_waits_for_the_exclusive_daemon_lock() {
    let temp = tempfile::tempdir().unwrap();
    let paths = paths(temp.path());

    let (first, _first_injector) = FakeChannel::new();
    let first = Arc::new(first);
    let handle = start(paths.clone(), ServerConfig::default(), vec![first.clone()])
        .await
        .unwrap();
    assert_eq!(first.connect_count(), 1, "the lock owner connects");

    let (second, _second_injector) = FakeChannel::new();
    let second = Arc::new(second);
    let error = match start(paths.clone(), ServerConfig::default(), vec![second.clone()]).await {
        Ok(_) => panic!("a second daemon must not acquire the same home"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("already running"));
    assert_eq!(
        second.connect_count(),
        0,
        "a daemon that lost the lock must not open a channel connection"
    );

    handle.shutdown().await.unwrap();

    let (third, _third_injector) = FakeChannel::new();
    let third = Arc::new(third);
    let handle = start(paths.clone(), ServerConfig::default(), vec![third.clone()])
        .await
        .unwrap();
    assert_eq!(third.connect_count(), 1, "a fresh lock owner connects once");
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn rejects_a_wrong_capability() {
    let temp = tempfile::tempdir().unwrap();
    let paths = paths(temp.path());
    let (channel, _injector) = FakeChannel::new();
    let handle = start(
        paths.clone(),
        ServerConfig::default(),
        vec![Arc::new(channel)],
    )
    .await
    .unwrap();
    let wrong_token = temp.path().join("wrong-token");
    std::fs::write(&wrong_token, "not-the-capability").unwrap();
    let wrong = IpcClient::from_paths(paths.socket(), wrong_token);
    assert!(matches!(
        wrong.request(Command::Ping).await,
        Err(emo_core::EmoError::Unauthorized)
    ));
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn subscription_routes_only_the_requested_conversation() {
    let temp = tempfile::tempdir().unwrap();
    let paths = paths(temp.path());
    let (channel, injector) = FakeChannel::new();
    let handle = start(
        paths.clone(),
        ServerConfig::default(),
        vec![Arc::new(channel)],
    )
    .await
    .unwrap();
    let token = std::fs::read_to_string(paths.token()).unwrap();
    let stream = UnixStream::connect(paths.socket()).await.unwrap();
    let (reader, mut writer) = stream.into_split();
    let request = json!({
        "protocol": 1,
        "token": token,
        "id": 77,
        "command": "subscribe",
        "conversation_id": "wanted"
    });
    let mut encoded = serde_json::to_vec(&request).unwrap();
    encoded.push(b'\n');
    writer.write_all(&encoded).await.unwrap();
    writer.flush().await.unwrap();
    let mut lines = BufReader::new(reader).lines();
    let subscribed: Value =
        serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(subscribed["kind"], "subscribed");

    injector
        .inject_text("other", "msg-other", "not routed")
        .unwrap();
    injector
        .inject_text("wanted", "msg-wanted", "routed")
        .unwrap();
    let event: Value = serde_json::from_str(
        &tokio::time::timeout(Duration::from_secs(2), lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(event["id"], 77);
    assert_eq!(event["kind"], "event");
    assert_eq!(event["message"]["envelope"]["conversation_id"], "wanted");
    assert_eq!(event["message"]["text"], "routed");
    drop(lines);
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn subscription_and_ring_share_metadata_only_email_snapshot() {
    let temp = tempfile::tempdir().unwrap();
    let paths = paths(temp.path());
    let (inner, injector) = FakeChannel::new();
    let metadata_available = Arc::new(AtomicBool::new(true));
    let channel = Arc::new(MetadataChannel {
        inner,
        metadata_available: Arc::clone(&metadata_available),
    });
    let handle = start(paths.clone(), ServerConfig::default(), vec![channel])
        .await
        .unwrap();
    let token = std::fs::read_to_string(paths.token()).unwrap();
    let stream = UnixStream::connect(paths.socket()).await.unwrap();
    let (reader, mut writer) = stream.into_split();
    let request = json!({
        "protocol": 1,
        "token": token,
        "id": 78,
        "command": "subscribe",
        "conversation_id": "wanted"
    });
    let mut encoded = serde_json::to_vec(&request).unwrap();
    encoded.push(b'\n');
    writer.write_all(&encoded).await.unwrap();
    writer.flush().await.unwrap();
    let mut lines = BufReader::new(reader).lines();
    let subscribed: Value =
        serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(subscribed["kind"], "subscribed");

    injector
        .inject_text("wanted", "msg-metadata", "routed body")
        .unwrap();
    let event: Value = serde_json::from_str(
        &tokio::time::timeout(Duration::from_secs(2), lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    let metadata = event["message"]["email"].clone();
    assert_eq!(metadata["account_id"], "acct");
    assert_eq!(metadata["subject"], "fixture");
    assert_eq!(event["message"]["text"], "routed body");
    let metadata_text = metadata.to_string();
    for forbidden in ["routed body", "snippet", "mime", "attachment_bytes"] {
        assert!(
            !metadata_text.contains(forbidden),
            "metadata leaked {forbidden}"
        );
    }
    drop(lines);

    // Once the live channel cache would evict this metadata, the ring must
    // still return the acceptance-time snapshot attached to the message.
    metadata_available.store(false, Ordering::SeqCst);
    let client = IpcClient::new(&paths);
    let ResponseBody::Messages { messages, .. } = client
        .request(Command::ReadMessages {
            conversation_id: Some("wanted".into()),
            after: None,
            limit: Some(10),
        })
        .await
        .unwrap()
    else {
        panic!("expected messages");
    };
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].email, Some(metadata));
    handle.shutdown().await.unwrap();
}

#[test]
fn secret_bytes_have_no_visible_body() {
    let secret = SecretBytes::from_text("do-not-print");
    assert!(!format!("{secret:?}").contains("do-not-print"));
}

/// A child that is between `fork` and `exec` holds a duplicate of every
/// descriptor its parent had open, including the daemon home lock's open file
/// description. The helper below keeps such a child parked in that window
/// until the caller releases it.
///
/// `Command::spawn` only returns once the child has exec'd, and the child
/// parks before `exec`. The child is therefore spawned on its own thread and
/// announces itself with a handshake byte written from `pre_exec`, which runs
/// after `fork` and before `exec`. Seeing that byte proves the child holds
/// the inherited duplicate right now. The caller must release the child
/// before waiting for the spawn thread, otherwise the spawn thread stays
/// blocked in `spawn` for as long as the child is parked.
#[cfg(unix)]
struct ForkWindowChild {
    spawner: std::thread::JoinHandle<std::process::Child>,
    release: std::os::unix::net::UnixStream,
}

#[cfg(unix)]
impl ForkWindowChild {
    fn spawn() -> Self {
        use std::io::{Read, Write};
        use std::os::unix::process::CommandExt;

        let (mut ready_reader, ready_writer) = std::os::unix::net::UnixStream::pair().unwrap();
        let (release_reader, release_writer) = std::os::unix::net::UnixStream::pair().unwrap();
        let spawner = std::thread::spawn(move || {
            let mut ready_writer = ready_writer;
            let mut release_reader = release_reader;
            let mut command = std::process::Command::new("/bin/sh");
            command.arg("-c").arg("exit 0");
            // SAFETY: the closure runs in the forked child before `exec`. It
            // only writes one byte to a socket and blocks reading from
            // another socket, so it neither allocates nor touches the daemon
            // state.
            unsafe {
                command.pre_exec(move || {
                    let _ = ready_writer.write_all(&[1_u8]);
                    let mut byte = [0_u8; 1];
                    let _ = release_reader.read(&mut byte);
                    Ok(())
                });
            }
            command.spawn().expect("the forked child must start")
        });

        // The handshake proves the child reached `pre_exec`, so it holds the
        // inherited descriptors right now. The spawn thread is left running:
        // it cannot return until the child execs.
        let mut ready = [0_u8; 1];
        ready_reader
            .read_exact(&mut ready)
            .expect("the child must announce the fork window");
        Self {
            spawner,
            release: release_writer,
        }
    }

    fn finish(self) {
        use std::io::Write;
        let mut release = self.release;
        let _ = release.write_all(&[1_u8]);
        let mut child = self.spawner.join().expect("the spawner thread must finish");
        let _ = child.wait();
    }
}

/// The home must be released deterministically, so a second daemon for the
/// same home can start immediately after the first one stopped. This is the
/// assertion the exact-head gate failed on: the second `start` was refused
/// with "emo-daemon is already running for this home" because the lock
/// descriptor's open file description was still held by a duplicate
/// inherited by a child that was between `fork` and `exec`.
#[cfg(unix)]
#[tokio::test]
async fn the_home_is_free_immediately_after_shutdown_while_a_child_holds_a_duplicate() {
    let temp = tempfile::tempdir().unwrap();
    let paths = paths(temp.path());

    let handle = start(paths.clone(), ServerConfig::default(), Vec::new())
        .await
        .unwrap();

    // The child parks between `fork` and `exec`, holding a duplicate of the
    // lock's open file description for the whole test.
    let child = ForkWindowChild::spawn();

    handle.shutdown().await.unwrap();

    // The replacement must acquire the home immediately, with no waiting and
    // no retry.
    let replacement = start(paths.clone(), ServerConfig::default(), Vec::new())
        .await
        .expect("the home must be free immediately after shutdown");
    replacement.shutdown().await.unwrap();

    child.finish();
}

/// Repeated start/stop cycles on one home must never leave the home locked.
#[tokio::test]
async fn repeated_start_stop_cycles_on_one_home_never_leave_it_locked() {
    let temp = tempfile::tempdir().unwrap();
    let paths = paths(temp.path());
    for cycle in 0..3 {
        let handle = start(paths.clone(), ServerConfig::default(), Vec::new())
            .await
            .unwrap_or_else(|error| panic!("cycle {cycle} must acquire the home: {error}"));
        handle.shutdown().await.unwrap();
        let replacement = start(paths.clone(), ServerConfig::default(), Vec::new())
            .await
            .unwrap_or_else(|error| {
                panic!("cycle {cycle} must reacquire the home after shutdown: {error}")
            });
        replacement.shutdown().await.unwrap();
    }
}
