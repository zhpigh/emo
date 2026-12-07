use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use emo_channel_wechat_desktop::{
    DesktopUi, UiObservation, VisibleConversation, VisibleTarget, WeChatDesktopChannel,
    config::WeChatDesktopConfig, readiness::ComposerStatus, target_id_for,
};
use emo_core::{DesktopConnectorState, DesktopFailure, DesktopReasonCode, Policy, SecretBytes};
use emo_daemon::{EmoPaths, ServerConfig, start};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;
use tokio::process::ChildStdout;

const IDENTITY: &str = "mcp-desktop-identity";
const BODY: &str = "mcp-desktop-body-that-must-not-persist";

struct FakeDesktopUi {
    observation: UiObservation,
}

#[async_trait::async_trait]
impl DesktopUi for FakeDesktopUi {
    fn observe(&self) -> UiObservation {
        self.observation.clone()
    }

    fn set_draft(&self, _target_id: &str, _body: &SecretBytes) -> Result<(), DesktopFailure> {
        Err(DesktopFailure::new(
            DesktopConnectorState::Error,
            DesktopReasonCode::SendControlUnavailable,
        ))
    }

    fn click_send(
        &self,
        _target_id: &str,
        _expected_draft: &SecretBytes,
    ) -> Result<(), DesktopFailure> {
        Err(DesktopFailure::new(
            DesktopConnectorState::Error,
            DesktopReasonCode::SendControlUnavailable,
        ))
    }

    fn clear_draft(&self, _target_id: &str) -> Result<(), DesktopFailure> {
        Err(DesktopFailure::new(
            DesktopConnectorState::Error,
            DesktopReasonCode::SendControlUnavailable,
        ))
    }
}

async fn legacy_ping(listener: &UnixListener) {
    let (stream, _) = listener.accept().await.unwrap();
    let mut peer = BufReader::new(stream).lines();
    let probe: Value = serde_json::from_str(&peer.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(probe["command"], "ping");
    let response = json!({
        "protocol": 1, "id": probe["id"], "kind": "pong", "version": env!("CARGO_PKG_VERSION"),
    });
    peer.get_mut()
        .write_all(format!("{response}\n").as_bytes())
        .await
        .unwrap();
    assert!(peer.next_line().await.unwrap().is_none());
}

#[tokio::test]
async fn mcp_startup_fallback_never_calls_operations_on_a_legacy_daemon() {
    let temp = tempfile::tempdir().unwrap();
    let paths = EmoPaths::from_home(temp.path().join("emo"));
    paths.prepare().unwrap();
    std::fs::write(paths.token(), "synthetic-token").unwrap();
    let listener = UnixListener::bind(paths.socket()).unwrap();
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_emo-mcp"))
        .env("EMO_HOME", &paths.root)
        .env("EMO_DAEMON_BIN", temp.path().join("absent-daemon"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut writer = child.stdin.take().unwrap();
    let mut responses = BufReader::new(child.stdout.take().unwrap()).lines();
    let peer = async {
        // First connection is the startup check; second is the fallback
        // client handling the first tool call. Neither transmits a tool op.
        legacy_ping(&listener).await;
        legacy_ping(&listener).await;
    };
    let ((is_error, result), ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(
            call(&mut writer, &mut responses, 1, "read_messages", json!({})),
            peer
        )
    })
    .await
    .unwrap();
    assert!(is_error);
    assert_eq!(result["error"]["code"], "daemon_incompatible");
    assert_eq!(result["error"]["retryable"], false);
    drop(writer);
    assert!(child.wait().await.unwrap().success());
}

async fn call<W>(
    writer: &mut W,
    lines: &mut tokio::io::Lines<BufReader<ChildStdout>>,
    id: u64,
    name: &str,
    arguments: Value,
) -> (bool, Value)
where
    W: AsyncWrite + Unpin,
{
    let request = json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": { "name": name, "arguments": arguments }
    });
    let mut bytes = serde_json::to_vec(&request).unwrap();
    bytes.push(b'\n');
    writer.write_all(&bytes).await.unwrap();
    writer.flush().await.unwrap();
    let line = tokio::time::timeout(Duration::from_secs(2), lines.next_line())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let response: Value = serde_json::from_str(&line).unwrap();
    if let Some(error) = response.get("error").filter(|error| !error.is_null()) {
        panic!("MCP tool call failed: {error}");
    }
    let result = &response["result"];
    let is_error = result["isError"]
        .as_bool()
        .expect("MCP tool result isError");
    let text = result["content"][0]["text"].as_str().unwrap();
    (is_error, serde_json::from_str(text).unwrap())
}

#[tokio::test]
async fn mcp_desktop_read_returns_opaque_ids_without_persisting_the_body() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let paths = EmoPaths::from_home(root.join("emo"));
    let label = "mcp-desktop-contact";
    let target = target_id_for(label, Some(IDENTITY));
    let observation = UiObservation {
        state: DesktopConnectorState::Ready,
        reason: DesktopReasonCode::None,
        app_version: Some("4.2.1".into()),
        locked: false,
        trusted: true,
        app_running: true,
        traversal: emo_channel_wechat_desktop::readiness::AxTraversalStatus::Complete,
        node_count: 3,
        visible_row_count: 1,
        composer_status: ComposerStatus::Empty,
        send_control_count: 1,
        conversations: vec![VisibleTarget {
            target_id: target.clone(),
            label: label.into(),
            identity: Some(IDENTITY.into()),
        }],
        active: Some(VisibleConversation {
            target_id: target.clone(),
            label: label.into(),
            identity: Some(IDENTITY.into()),
            messages: vec![SecretBytes::from_text(BODY)],
            draft: SecretBytes::from_text(""),
            send_control_available: true,
        }),
    };
    let config = WeChatDesktopConfig::new(
        "/Applications/WeChat.app",
        "4.2.",
        Vec::new(),
        Duration::from_millis(250),
    )
    .expect("test version prefix must be valid");
    let channel = WeChatDesktopChannel::with_ui(
        config,
        Arc::new(FakeDesktopUi { observation }) as Arc<dyn DesktopUi>,
    );
    let handle = start(
        paths.clone(),
        ServerConfig {
            policy: Policy {
                allow_send: true,
                ..Policy::default()
            },
            ..ServerConfig::default()
        },
        vec![channel],
    )
    .await
    .unwrap();

    // The daemon owns the fake AX UI and stays in this test process. The MCP
    // client is a separate OS process, so a daemon-side observer PID must
    // equal this process and must differ from the client's PID. A client-side
    // population of the field would fail both assertions.
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_emo-mcp"))
        .env("EMO_HOME", paths.root.as_path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("the emo-mcp binary must start");
    let client_pid = child.id().expect("the MCP client must have a process id");
    let mut client_writer = child.stdin.take().expect("the MCP client stdin");
    let client_stdout = child.stdout.take().expect("the MCP client stdout");
    let mut responses = BufReader::new(client_stdout).lines();
    assert_ne!(
        client_pid,
        std::process::id(),
        "the MCP client must be a distinct process from the daemon"
    );

    let (is_error, status) = call(
        &mut client_writer,
        &mut responses,
        1,
        "desktop_status",
        json!({ "connector": "wechat" }),
    )
    .await;
    assert!(!is_error);
    assert_eq!(status["status"]["connector"], "wechat");
    let diagnostics = &status["status"]["diagnostics"];
    let observed_pid = diagnostics["observer_process_id"]
        .as_u64()
        .expect("the MCP status must expose a daemon-process observer PID");
    assert_eq!(
        observed_pid,
        std::process::id() as u64,
        "the diagnostic must be produced by the daemon process"
    );
    assert_ne!(
        observed_pid, client_pid as u64,
        "the client PID must not be reported as the daemon observer"
    );
    assert_eq!(diagnostics["send_structure_ready"], json!(true));
    let rendered = status.to_string();
    for canary in [BODY, label, IDENTITY] {
        assert!(
            !rendered.contains(canary),
            "MCP desktop status diagnostics leaked UI content: {canary}"
        );
    }

    let (is_error, read) = call(
        &mut client_writer,
        &mut responses,
        2,
        "read_desktop_conversation",
        json!({ "connector": "wechat", "target_id": target }),
    )
    .await;
    assert!(!is_error);
    assert_eq!(read["error"], Value::Null);
    let conversation = read["conversation"].as_object().unwrap();
    assert_eq!(conversation["target_id"], target);
    let messages = conversation["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0]["envelope"]["conversation_id"], target);
    assert_ne!(messages[0]["envelope"]["message_id"], "visible-read");
    assert!(
        messages[0]["envelope"]["message_id"]
            .as_str()
            .unwrap()
            .starts_with("visible-")
    );
    assert_eq!(messages[0]["text"], BODY);

    let (is_error, send) = call(
        &mut client_writer,
        &mut responses,
        3,
        "send_message",
        json!({
            "channel": "wechat",
            "conversation_id": target,
            "text": BODY,
            "desktop_target_label": label
        }),
    )
    .await;
    assert!(is_error);
    assert_eq!(send["ok"], false);
    assert_eq!(send["error"]["code"], "desktop_error");
    assert!(
        send["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("SendTargetNotAllowed"),
        "unexpected send result: {send}"
    );

    drop(client_writer);
    let _ = child.kill().await;
    let _ = child.wait().await;
    handle.shutdown().await.unwrap();

    for entry in walkdir::WalkDir::new(root) {
        let entry = entry.unwrap();
        if !entry.file_type().is_file() {
            continue;
        }
        let bytes = std::fs::read(entry.path()).unwrap();
        for needle in [BODY, label] {
            assert!(
                !bytes
                    .windows(needle.len())
                    .any(|window| window == needle.as_bytes()),
                "UI content persisted in {}",
                entry.path().display()
            );
        }
    }
}

#[tokio::test]
async fn paused_desktop_list_and_read_are_mcp_tool_errors_with_redacted_reasons() {
    let temp = tempfile::tempdir().unwrap();
    let paths = EmoPaths::from_home(temp.path().join("emo"));
    let channel = WeChatDesktopChannel::with_ui(
        WeChatDesktopConfig::new(
            "/Applications/WeChat.app",
            "4.2.1",
            Vec::new(),
            Duration::from_millis(250),
        )
        .unwrap(),
        Arc::new(FakeDesktopUi {
            observation: UiObservation::blocked(
                DesktopConnectorState::Error,
                DesktopReasonCode::DesktopOperationsPaused,
            ),
        }),
    );
    let handle = start(paths.clone(), ServerConfig::default(), vec![channel])
        .await
        .unwrap();
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_emo-mcp"))
        .env("EMO_HOME", &paths.root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut writer = child.stdin.take().unwrap();
    let mut responses = BufReader::new(child.stdout.take().unwrap()).lines();
    for (id, name, arguments, field, empty) in [
        (
            1,
            "list_desktop_conversations",
            json!({}),
            "conversations",
            json!([]),
        ),
        (
            2,
            "read_desktop_conversation",
            json!({"target_id": "fixture-private-target"}),
            "conversation",
            Value::Null,
        ),
    ] {
        let (is_error, result) = call(&mut writer, &mut responses, id, name, arguments).await;
        assert!(is_error);
        assert_eq!(result[field], empty);
        assert_eq!(result["status"]["reason"], "desktop_operations_paused");
        assert_eq!(result["error"]["reason"], "desktop_operations_paused");
        assert!(!result.to_string().contains("fixture-private-target"));
    }
    drop(writer);
    assert!(child.wait().await.unwrap().success());
    handle.shutdown().await.unwrap();
}
