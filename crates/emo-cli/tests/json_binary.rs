use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use emo_core::Policy;
use emo_core::hash_bytes;
use emo_daemon::{EmoPaths, ServerConfig, start};
use emo_testkit::FakeChannel;
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

async fn cli(home: &std::path::Path, args: &[&str], stdin: Option<&[u8]>) -> std::process::Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_emo"));
    command
        .arg("--home")
        .arg(home)
        .args(args)
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().unwrap();
    if let Some(text) = stdin {
        child.stdin.take().unwrap().write_all(text).await.unwrap();
    }
    child.wait_with_output().await.unwrap()
}

fn json_stdout(output: &std::process::Output) -> Value {
    assert!(
        output.status.success(),
        "CLI failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stderr.is_empty(),
        "JSON mode wrote to stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

async fn wait_for_message(paths: &EmoPaths, message_id: &str) {
    let client = emo_daemon::IpcClient::new(paths);
    for _ in 0..250 {
        let response = client
            .request(emo_daemon::Command::ReadMessages {
                conversation_id: None,
                after: None,
                limit: Some(100),
            })
            .await
            .unwrap();
        if let emo_daemon::ResponseBody::Messages { messages, .. } = response
            && messages
                .iter()
                .any(|message| message.envelope.message_id == message_id)
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("message {message_id} was not accepted");
}

async fn wait_for_waiters(
    home: &std::path::Path,
    expected: usize,
    mut waiting: Option<&mut tokio::process::Child>,
) {
    let paths = EmoPaths::from_home(home.to_path_buf());
    let client = emo_daemon::IpcClient::new(&paths);
    let mut observed = None;
    for _ in 0..250 {
        if let Some(child) = waiting.as_deref_mut()
            && child.try_wait().unwrap().is_some()
        {
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            child
                .stdout
                .as_mut()
                .unwrap()
                .read_to_end(&mut stdout)
                .await
                .unwrap();
            child
                .stderr
                .as_mut()
                .unwrap()
                .read_to_end(&mut stderr)
                .await
                .unwrap();
            panic!(
                "waiting CLI exited early: stdout={} stderr={}",
                String::from_utf8_lossy(&stdout),
                String::from_utf8_lossy(&stderr)
            );
        }
        let response = client.request(emo_daemon::Command::Status).await.unwrap();
        let emo_daemon::ResponseBody::Status { waiters, .. } = response else {
            panic!("expected status");
        };
        observed = Some(waiters);
        if waiters == expected {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("waiter count never reached {expected}; last observed {observed:?}");
}

#[tokio::test]
async fn portable_children_ignore_a_conflicting_ambient_daemon_home() {
    let temp = tempfile::tempdir().unwrap();
    let mut homes = Vec::new();
    let mut channels = Vec::new();
    let mut handles = Vec::new();
    let mut injectors = Vec::new();
    for id in ["configured", "ambient"] {
        let home = temp.path().join(id);
        let paths = EmoPaths::from_home(home.clone());
        let (fake, injector) = FakeChannel::new();
        let channel = Arc::new(fake);
        let handle = start(
            paths.clone(),
            ServerConfig {
                policy: Policy {
                    allow_send: true,
                    ..Default::default()
                },
                ..Default::default()
            },
            vec![channel.clone()],
        )
        .await
        .unwrap();
        injector.inject_text("conv", id, "synthetic").unwrap();
        wait_for_message(&paths, id).await;
        homes.push(home);
        channels.push(channel);
        handles.push(handle);
        injectors.push(injector);
    }
    let manifest: Value = serde_json::from_str(emo_cli::setup::ACCESS_MANIFEST).unwrap();
    for id in ["recv", "send"] {
        let recipe = manifest["commands"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["id"] == id)
            .unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_emo"));
        command.env_clear().env("EMO_HOME", &homes[1]);
        for arg in recipe["argv"].as_array().unwrap().iter().skip(1) {
            // Fixture-only substitution of the network adapter, never a real account.
            command.arg(match arg.as_str().unwrap() {
                "<absolute path to the daemon home>" => homes[0].as_os_str(),
                "<feishu|dingtalk|qq|wecom>" => "fake".as_ref(),
                "<conversation-id>" | "<destination>" => "conv".as_ref(),
                token => token.as_ref(),
            });
        }
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().unwrap();
        if id == "send" {
            child
                .stdin
                .take()
                .unwrap()
                .write_all(b"synthetic")
                .await
                .unwrap();
        }
        let output = child.wait_with_output().await.unwrap();
        assert!(output.status.success());
        if id == "recv" {
            let reply: Value = serde_json::from_slice(&output.stdout).unwrap();
            let refs = reply["data"]["envelopes"].as_array().unwrap();
            assert_eq!(refs.len(), 1);
            assert_eq!(refs[0]["message_id"], "configured");
            assert!(!String::from_utf8_lossy(&output.stdout).contains("synthetic"));
        }
    }
    assert_eq!(channels[0].outbound().len(), 1);
    assert!(channels[1].outbound().is_empty());
    for handle in handles {
        handle.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn json_envelopes_and_human_output_stay_on_separate_streams() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("emo-home");
    let paths = EmoPaths::from_home(home.clone());
    let (channel, injector) = FakeChannel::new();
    let channel = Arc::new(channel);
    let handle = start(
        paths.clone(),
        ServerConfig {
            // The owner enabled sending for this fixture; the assertions
            // exercise the CLI output contract, not the global kill switch.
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
    let body = "stdin body never enters argv";

    let status = json_stdout(&cli(&home, &["--json", "status"], None).await);
    assert_eq!(status["ok"], true);
    assert_eq!(status["meta"]["protocol"], 1);
    assert_eq!(status["meta"]["operation"], "daemon_status");
    assert_eq!(status["data"]["kind"], "status");
    assert_eq!(status["data"]["waiters"], 0);

    let channels = json_stdout(&cli(&home, &["--json", "channels"], None).await);
    assert_eq!(channels["meta"]["operation"], "channels_list");
    assert_eq!(channels["data"]["channels"][0]["id"], "fake");

    let sent = json_stdout(
        &cli(
            &home,
            &[
                "--json",
                "send",
                "--channel",
                "fake",
                "--to",
                "conv-cli",
                "--text-stdin",
            ],
            Some(body.as_bytes()),
        )
        .await,
    );
    assert_eq!(sent["meta"]["operation"], "messages_send");
    assert_eq!(sent["data"]["kind"], "sent");
    assert!(!sent.to_string().contains(body));
    let outbound = channel.outbound();
    assert_eq!(outbound.len(), 1);
    assert_eq!(outbound[0].body_hash, hash_bytes(body.as_bytes()));
    assert_eq!(outbound[0].body_size, body.len());

    injector
        .inject_text("conv-cli", "msg-cli", "readable body")
        .unwrap();
    wait_for_message(&paths, "msg-cli").await;
    let human = cli(&home, &["recv", "--conversation", "conv-cli"], None).await;
    assert!(human.status.success());
    assert!(String::from_utf8_lossy(&human.stdout).contains("readable body"));
    assert!(human.stderr.is_empty());

    let read = json_stdout(
        &cli(
            &home,
            &["--json", "recv", "--conversation", "conv-cli"],
            None,
        )
        .await,
    );
    assert_eq!(read["meta"]["operation"], "messages_read");
    assert_eq!(read["data"]["messages"][0]["text"], "readable body");

    let body_canary = "ids-only-body-canary-81c4";
    injector
        .inject_text("conv-cli", "msg-ids-only", body_canary)
        .unwrap();
    wait_for_message(&paths, "msg-ids-only").await;
    for extra_args in [vec![], vec!["--wait", "--timeout", "1"]] {
        let mut args = vec!["--json", "recv", "--conversation", "conv-cli", "--ids-only"];
        args.extend(extra_args);
        let references = json_stdout(&cli(&home, &args, None).await);
        let serialized = references.to_string();
        assert!(!serialized.contains(body_canary));
        assert!(references["data"].get("messages").is_none());
        assert!(references["data"]["envelopes"].is_array());
        assert!(
            references["data"]["envelopes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|envelope| envelope["message_id"] == "msg-ids-only")
        );
    }

    let timed_out = json_stdout(
        &cli(
            &home,
            &[
                "--json",
                "recv",
                "--conversation",
                "missing",
                "--wait",
                "--timeout",
                "1",
            ],
            None,
        )
        .await,
    );
    assert_eq!(timed_out["meta"]["operation"], "messages_wait");
    assert_eq!(timed_out["data"]["kind"], "wait");
    assert_eq!(timed_out["data"]["timed_out"], true);

    handle.shutdown().await.unwrap();
}

/// A message the channel accepted is success even when the daemon cannot
/// record its task fact. The CLI must exit 0 and still report the sent
/// reference so an agent does not retry a delivered message.
#[tokio::test]
async fn sent_but_recording_failed_still_exits_zero_and_reports_sent() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("emo-home");
    let paths = EmoPaths::from_home(home.clone());
    let (channel, _injector) = FakeChannel::new();
    let handle = start(
        paths.clone(),
        ServerConfig {
            policy: Policy {
                allow_send: true,
                ..Policy::default()
            },
            ..ServerConfig::default()
        },
        vec![Arc::new(channel)],
    )
    .await
    .unwrap();

    // Make the post-send task-fact insert fail, exactly as a full store would.
    let trigger = rusqlite::Connection::open(paths.database()).unwrap();
    trigger
        .execute_batch(
            "CREATE TRIGGER fail_outbound_sent
             BEFORE INSERT ON task_facts
             WHEN NEW.direction = 'outbound' AND NEW.status = 'sent'
             BEGIN
                 SELECT RAISE(ABORT, 'fixture fact-store failure');
             END;",
        )
        .unwrap();
    drop(trigger);

    let body = "recording-failed-body-canary-31a0";
    let output = cli(
        &home,
        &[
            "--json",
            "send",
            "--channel",
            "fake",
            "--to",
            "conv-recording",
            "--text-stdin",
        ],
        Some(body.as_bytes()),
    )
    .await;
    assert!(
        output.status.success(),
        "a delivered message must not exit non-zero: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let sent: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(sent["ok"], true);
    assert_eq!(sent["data"]["kind"], "sent");
    assert_eq!(sent["data"]["sent"]["channel"], "fake");
    assert!(sent["data"]["sent"]["message_id"].is_string());
    assert!(!sent.to_string().contains(body));

    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn json_errors_go_to_stderr_with_a_stable_code() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("emo-home");
    let (channel, _injector) = FakeChannel::new();
    let handle = start(
        EmoPaths::from_home(home.clone()),
        ServerConfig {
            // The owner enabled sending for this fixture; the assertions
            // exercise the CLI output contract, not the global kill switch.
            policy: Policy {
                allow_send: true,
                ..Policy::default()
            },
            ..ServerConfig::default()
        },
        vec![Arc::new(channel)],
    )
    .await
    .unwrap();

    let output = cli(
        &home,
        &["--json", "send", "--channel", "fake", "--to", "conv-cli"],
        None,
    )
    .await;
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    let error: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(error["ok"], false);
    assert_eq!(error["error"]["code"], "invalid_input");
    assert_eq!(error["meta"]["operation"], "messages_send");

    let parse_error = cli(&home, &["--json", "status", "--definitely-invalid"], None).await;
    assert_eq!(parse_error.status.code(), Some(2));
    assert!(parse_error.stdout.is_empty());
    let parse_error: Value = serde_json::from_slice(&parse_error.stderr).unwrap();
    assert_eq!(parse_error["ok"], false);
    assert_eq!(parse_error["error"]["code"], "invalid_input");
    assert_eq!(parse_error["meta"]["operation"], "unknown");

    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn invalid_text_stdin_is_rejected_before_daemon_startup() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("emo-home");
    for stdin in [b"".as_slice(), b"\xffinvalid-utf8".as_slice()] {
        let output = cli(
            &home,
            &[
                "--json",
                "send",
                "--channel",
                "fake",
                "--to",
                "conv-cli",
                "--text-stdin",
            ],
            Some(stdin),
        )
        .await;
        assert_eq!(output.status.code(), Some(2));
        assert!(output.stdout.is_empty());
        let error: Value = serde_json::from_slice(&output.stderr).unwrap();
        assert_eq!(error["error"]["code"], "invalid_input");
        assert_eq!(error["error"]["retryable"], false);
        assert!(
            !home.exists(),
            "validation must happen before daemon startup"
        );
    }
}

#[tokio::test]
async fn text_stdin_is_bounded_before_it_reaches_the_daemon() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("emo-home");
    let (channel, _injector) = FakeChannel::new();
    let channel = Arc::new(channel);
    let handle = start(
        EmoPaths::from_home(home.clone()),
        ServerConfig {
            // The owner enabled sending for this fixture; the assertions
            // exercise the CLI output contract, not the global kill switch.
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
    let body = "x".repeat(emo_core::DEFAULT_MAX_MESSAGE_BYTES + 1);

    let output = cli(
        &home,
        &[
            "--json",
            "send",
            "--channel",
            "fake",
            "--to",
            "conv-cli",
            "--text-stdin",
        ],
        Some(body.as_bytes()),
    )
    .await;

    assert_eq!(output.status.code(), Some(7));
    assert!(output.stdout.is_empty());
    let error: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(error["error"]["code"], "message_too_large");
    assert!(channel.outbound().is_empty());
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn cli_wait_can_be_cancelled_by_another_cli_call() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("emo-home");
    let (channel, _injector) = FakeChannel::new();
    let handle = start(
        EmoPaths::from_home(home.clone()),
        ServerConfig {
            // The owner enabled sending for this fixture; the assertions
            // exercise the CLI output contract, not the global kill switch.
            policy: Policy {
                allow_send: true,
                ..Policy::default()
            },
            ..ServerConfig::default()
        },
        vec![Arc::new(channel)],
    )
    .await
    .unwrap();

    let waiting = {
        let mut command = Command::new(env!("CARGO_BIN_EXE_emo"));
        command
            .arg("--home")
            .arg(&home)
            .args([
                "--json",
                "recv",
                "--conversation",
                "never",
                "--wait",
                "--timeout",
                "30",
                "--wait-id",
                "cli-cancel-wait",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command.spawn().unwrap()
    };
    let mut waiting = waiting;
    wait_for_waiters(&home, 1, Some(&mut waiting)).await;

    let cancelled = json_stdout(
        &cli(
            &home,
            &["--json", "cancel-wait", "--wait-id", "cli-cancel-wait"],
            None,
        )
        .await,
    );
    assert_eq!(cancelled["meta"]["operation"], "messages_cancel");
    assert_eq!(cancelled["data"]["kind"], "wait_cancelled");
    assert_eq!(cancelled["data"]["cancelled"], true);

    let failed = waiting.wait_with_output().await.unwrap();
    assert_eq!(failed.status.code(), Some(6));
    assert!(failed.stdout.is_empty());
    let error: Value = serde_json::from_slice(&failed.stderr).unwrap();
    assert_eq!(error["error"]["code"], "cancelled");
    wait_for_waiters(&home, 0, None).await;

    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn cli_artifacts_never_contain_a_message_body() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("emo-home");
    let (channel, injector) = FakeChannel::new();
    let handle = start(
        EmoPaths::from_home(home.clone()),
        ServerConfig {
            // The owner enabled sending for this fixture; the assertions
            // exercise the CLI output contract, not the global kill switch.
            policy: Policy {
                allow_send: true,
                ..Policy::default()
            },
            ..ServerConfig::default()
        },
        vec![Arc::new(channel)],
    )
    .await
    .unwrap();
    let body = "artifact-canary-body-6f3d";
    injector
        .inject_text("conv-canary", "msg-canary", body)
        .unwrap();
    let _ = cli(&home, &["recv", "--conversation", "conv-canary"], None).await;
    handle.shutdown().await.unwrap();

    for entry in walkdir::WalkDir::new(&home) {
        let entry = entry.unwrap();
        if !entry.file_type().is_file() {
            continue;
        }
        let bytes = std::fs::read(entry.path()).unwrap();
        assert!(
            !bytes
                .windows(body.len())
                .any(|window| window == body.as_bytes()),
            "body persisted in {}",
            entry.path().display()
        );
    }
}
