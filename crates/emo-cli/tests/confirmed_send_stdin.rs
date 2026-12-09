//! The confirmed-send path must confirm the exact body that was prepared.
//!
//! The confirmed send reads the body from stdin exactly once and reuses it.
//! A second stdin read would see EOF and reject a valid confirmation, so the
//! regression test drives the real CLI binary with a body on stdin and proves
//! that the confirmation reaches the daemon with the same bytes the daemon
//! hashed into the approval.

use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use emo_core::{
    Channel, ChannelInfo, ChannelReadiness, ChannelSender, EmoError, EmoResult, Policy,
    SecretBytes, SendApprovalChannel, SendPreview, SentRef,
};
use emo_daemon::{EmoPaths, ServerConfig, start};
use serde_json::Value;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

/// The approved body. Its bytes are what the daemon hashes into the approval,
/// so the confirmation must carry exactly these bytes.
const BODY: &[u8] = "确认正文 canary-7f3a91".as_bytes();

/// A channel that requires an explicit human confirmation, like the official
/// iLink WeChat adapter. It never reaches the network and never leaves the
/// process.
struct FakeApprovalChannel {
    /// The body bytes each prepare and confirm saw, in order.
    seen_bodies: Mutex<Vec<Vec<u8>>>,
    prepares: AtomicUsize,
    confirms: AtomicUsize,
}

impl FakeApprovalChannel {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            seen_bodies: Mutex::new(Vec::new()),
            prepares: AtomicUsize::new(0),
            confirms: AtomicUsize::new(0),
        })
    }

    fn seen_bodies(&self) -> Vec<Vec<u8>> {
        self.seen_bodies.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl emo_core::EventSource for FakeApprovalChannel {
    fn id(&self) -> &str {
        "wechat"
    }

    async fn next_event(&self) -> Option<emo_core::InboundMessage> {
        None
    }
}

#[async_trait::async_trait]
impl ChannelSender for FakeApprovalChannel {
    async fn send_text(
        &self,
        _conversation_id: &str,
        _text: &SecretBytes,
        _reply_to: Option<&str>,
    ) -> EmoResult<SentRef> {
        // The channel refuses a direct send, exactly like the official iLink
        // adapter. The caller must prepare and then confirm.
        Err(EmoError::SendConfirmationRequired)
    }

    async fn send_file(
        &self,
        _conversation_id: &str,
        _file_name: &str,
        _bytes: &SecretBytes,
        _reply_to: Option<&str>,
    ) -> EmoResult<SentRef> {
        Err(EmoError::InvalidInput("files are unsupported".into()))
    }

    async fn download_file(
        &self,
        _attachment: &emo_core::AttachmentRef,
        _destination: &std::path::Path,
    ) -> EmoResult<u64> {
        Err(EmoError::InvalidInput("downloads are unsupported".into()))
    }
}

#[async_trait::async_trait]
impl Channel for FakeApprovalChannel {
    fn info(&self) -> ChannelInfo {
        ChannelInfo {
            id: "wechat".into(),
            display_name: "wechat".into(),
            connected: true,
            degraded: false,
            can_send_text: true,
            can_send_file: false,
            can_download: false,
            readiness: Some(ChannelReadiness::ImplementedButUnverified),
        }
    }

    fn send_approval(&self) -> Option<&dyn SendApprovalChannel> {
        Some(self)
    }
}

#[async_trait::async_trait]
impl SendApprovalChannel for FakeApprovalChannel {
    async fn prepare_send(
        &self,
        conversation_id: &str,
        text: &SecretBytes,
    ) -> EmoResult<SendPreview> {
        self.prepares.fetch_add(1, Ordering::SeqCst);
        self.seen_bodies
            .lock()
            .unwrap()
            .push(text.as_bytes().to_vec());
        Ok(SendPreview {
            channel: "wechat".into(),
            conversation_id: conversation_id.into(),
            target_display: conversation_id.into(),
            body_size: text.len(),
            body_hash: text.hash(),
            approval_id: "synthetic-approval".into(),
            confirmation_code: "synthetic-code".into(),
            expires_unix_ms: emo_core::now_unix_ms() + 120_000,
        })
    }

    async fn validate_send_confirmation(
        &self,
        conversation_id: &str,
        text: &SecretBytes,
        approval_id: &str,
        confirmation_code: &str,
    ) -> EmoResult<()> {
        if approval_id != "synthetic-approval" || confirmation_code != "synthetic-code" {
            return Err(EmoError::InvalidSendConfirmation);
        }
        if conversation_id != "synthetic-destination" {
            return Err(EmoError::InvalidSendConfirmation);
        }
        // The approval is bound to the exact body hash. A confirmation whose
        // body differs from the prepared body must be rejected.
        let prepared = self.seen_bodies().first().cloned().unwrap_or_default();
        if prepared != text.as_bytes() {
            return Err(EmoError::InvalidSendConfirmation);
        }
        Ok(())
    }

    async fn send_text_confirmed_with_admission<'a>(
        &self,
        _conversation_id: &str,
        text: &SecretBytes,
        _approval_id: &str,
        _confirmation_code: &str,
        admit: Box<dyn FnOnce() -> EmoResult<()> + Send + 'a>,
    ) -> EmoResult<SentRef> {
        self.confirms.fetch_add(1, Ordering::SeqCst);
        self.seen_bodies
            .lock()
            .unwrap()
            .push(text.as_bytes().to_vec());
        admit()?;
        Ok(SentRef {
            channel: "wechat".into(),
            conversation_id: "synthetic-destination".into(),
            message_id: "synthetic-message".into(),
            timestamp: emo_core::now_unix_ms(),
            size: text.len(),
        })
    }

    async fn send_text_confirmed(
        &self,
        conversation_id: &str,
        text: &SecretBytes,
        approval_id: &str,
        confirmation_code: &str,
    ) -> EmoResult<SentRef> {
        self.send_text_confirmed_with_admission(
            conversation_id,
            text,
            approval_id,
            confirmation_code,
            Box::new(|| Ok(())),
        )
        .await
    }
}

/// Run one CLI send with `body` on stdin and return its output.
async fn send_with_body_on_stdin(home: &std::path::Path, body: &[u8], extra: &[&str]) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_emo"))
        .arg("--home")
        .arg(home)
        .args([
            "send",
            "--channel",
            "wechat",
            "--to",
            "synthetic-destination",
        ])
        .args(extra)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    input.write_all(body).await.unwrap();
    // Close stdin so the CLI's reader reaches EOF.
    drop(input);
    child.wait_with_output().await.unwrap()
}

type Output = std::process::Output;

/// The regression: the confirm command documented for the official iLink
/// WeChat channel puts the body on stdin. It must confirm the same body the
/// daemon hashed into the approval, not fail on a second, empty stdin read.
#[tokio::test]
async fn confirmed_send_accepts_the_same_body_that_was_prepared() {
    let temp = tempfile::tempdir().unwrap();
    let paths = EmoPaths::from_home(temp.path().join("emo"));
    let channel = FakeApprovalChannel::new();
    let daemon_channel = Arc::clone(&channel) as Arc<dyn Channel>;
    let daemon = start(
        paths.clone(),
        ServerConfig {
            policy: Policy {
                allow_send: true,
                allowed_channels: vec!["wechat".into()],
                ..Policy::default()
            },
            ..ServerConfig::default()
        },
        vec![daemon_channel],
    )
    .await
    .unwrap();

    // The prepare leg: the body arrives on stdin.
    let prepared = send_with_body_on_stdin(&paths.root, BODY, &["--text-stdin"]).await;
    assert!(
        !prepared.status.success(),
        "a prepare must not be reported as a completed send"
    );
    let prepared_stdout = String::from_utf8_lossy(&prepared.stdout);
    let prepared_value: Value = serde_json::from_str(&prepared_stdout)
        .unwrap_or_else(|error| panic!("prepare output is not JSON: {error}: {prepared_stdout}"));
    assert_eq!(prepared_value["status"], "approval_pending");
    assert_eq!(prepared_value["sent"], false);
    let approval_id = prepared_value["preview"]["approval_id"]
        .as_str()
        .expect("prepare output carries an approval id")
        .to_owned();
    let confirmation_code = prepared_value["preview"]["confirmation_code"]
        .as_str()
        .expect("prepare output carries a confirmation code")
        .to_owned();

    // The confirm leg: the same body on stdin again, with the approval.
    let confirmed = send_with_body_on_stdin(
        &paths.root,
        BODY,
        &[
            "--text-stdin",
            "--approval-id",
            &approval_id,
            "--confirmation-code",
            &confirmation_code,
        ],
    )
    .await;
    let stderr = String::from_utf8_lossy(&confirmed.stderr);
    assert!(
        confirmed.status.success(),
        "the confirm leg must accept the prepared body: {stderr}"
    );
    let stdout = String::from_utf8_lossy(&confirmed.stdout);
    let value: Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|error| panic!("confirm output is not JSON: {error}: {stdout}"));
    assert_eq!(value["status"], "sent");
    assert_eq!(value["sent"]["channel"], "wechat");
    assert_eq!(value["sent"]["conversation_id"], "synthetic-destination");

    // The daemon saw the exact approved bytes on both legs, and the body
    // never became a second, divergent value.
    let seen = channel.seen_bodies();
    assert_eq!(seen.len(), 2, "expected one prepare and one confirm body");
    assert_eq!(seen[0], BODY, "prepare body must be the approved bytes");
    assert_eq!(seen[1], BODY, "confirm body must be the approved bytes");
    assert_eq!(channel.prepares.load(Ordering::SeqCst), 1);
    assert_eq!(channel.confirms.load(Ordering::SeqCst), 1);

    daemon.shutdown().await.unwrap();
}

/// A confirmed send is text-only. It must not inherit the general branch's
/// file semantics.
#[tokio::test]
async fn confirmed_send_rejects_a_file_body() {
    let temp = tempfile::tempdir().unwrap();
    let paths = EmoPaths::from_home(temp.path().join("emo"));
    let channel = FakeApprovalChannel::new();
    let daemon_channel = Arc::clone(&channel) as Arc<dyn Channel>;
    let daemon = start(
        paths.clone(),
        ServerConfig {
            policy: Policy {
                allow_send: true,
                allowed_channels: vec!["wechat".into()],
                ..Policy::default()
            },
            ..ServerConfig::default()
        },
        vec![daemon_channel],
    )
    .await
    .unwrap();

    let file = temp.path().join("body.txt");
    std::fs::write(&file, BODY).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_emo"))
        .arg("--home")
        .arg(&paths.root)
        .args([
            "send",
            "--channel",
            "wechat",
            "--to",
            "synthetic-destination",
            "--file",
        ])
        .arg(&file)
        .args([
            "--approval-id",
            "synthetic-approval",
            "--confirmation-code",
            "synthetic-code",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(
        stderr.contains("confirmed send requires a text body"),
        "{stderr}"
    );
    assert_eq!(channel.confirms.load(Ordering::SeqCst), 0);

    daemon.shutdown().await.unwrap();
}
