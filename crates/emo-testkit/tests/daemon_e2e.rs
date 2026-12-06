use std::sync::Arc;
use std::time::Duration;

use emo_core::SecretBytes;
use emo_daemon::{Command, EmoPaths, IpcClient, ResponseBody, ServerConfig, start};
use emo_testkit::FakeChannel;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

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
        ServerConfig::default(),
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
        let ResponseBody::Messages { messages } = client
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
            body_base64: "b3V0Ym91bmQgYm9keQ==".into(),
            file_name: None,
            reply_to: None,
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
    let ResponseBody::Messages { messages } = client2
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
