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

async fn call<W>(
    writer: &mut W,
    lines: &mut tokio::io::Lines<BufReader<ChildStdout>>,
    id: u64,
    name: &str,
    arguments: Value,
) -> Value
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
    if let Some(text) = response["result"]["content"][0]["text"].as_str() {
        if let Ok(value) = serde_json::from_str::<Value>(text) {
            return value;
        }
        return json!({ "text": text });
    }
    response["result"].clone()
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
        Arc::new(FakeDesktopUi {
            observation: observation.clone(),
        }) as Arc<dyn DesktopUi>,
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
        std::process::id() as u32,
        "the MCP client must be a distinct process from the daemon"
    );

    let status = call(
        &mut client_writer,
        &mut responses,
        1,
        "desktop_status",
        json!({ "connector": "wechat" }),
    )
    .await;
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

    let read = call(
        &mut client_writer,
        &mut responses,
        2,
        "read_desktop_conversation",
        json!({ "connector": "wechat", "target_id": target }),
    )
    .await;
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

    let send = call(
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
