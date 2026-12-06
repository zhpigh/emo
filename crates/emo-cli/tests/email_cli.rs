//! The CLI carries email requests through daemon preparation and delivery,
//! passing the message body through stdin rather than process arguments.

use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::AsyncWriteExt;

use emo_channel_email::config::EmailAccount;
use emo_channel_email::transport::{Endpoint, mock};
use emo_channel_email::{AuthCredentials, EmailChannel, EmailConfig};
use emo_core::{Channel, Policy, SecretBytes};
use emo_daemon::{EmoPaths, ServerConfig, start};
use serde_json::Value;
use tokio::process::Command;

fn config() -> EmailConfig {
    EmailConfig {
        accounts: vec![EmailAccount {
            account_id: "acct_cli".into(),
            imap: Endpoint {
                host: "imap.test".into(),
                port: 993,
                implicit_tls: true,
            },
            smtp: Endpoint {
                host: "smtp.test".into(),
                port: 465,
                implicit_tls: true,
            },
            credentials: AuthCredentials::OAuth2(SecretBytes::from_text("token")),
            from: "owner@example.test".into(),
            watched_folders: vec!["INBOX".into()],
            default_identity: false,
            external_recipients: ["friend@example.test".to_owned()].into_iter().collect(),
        }],
        ..EmailConfig::default()
    }
}

const BODY: &[u8] = b"cli-email-stdin-canary-29be54";

fn email_send(home: &std::path::Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_emo"));
    command
        .arg("--home")
        .arg(home)
        .args(["send", "--channel", "email"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

async fn send_input_without_sensitive_argv(
    mut child: tokio::process::Child,
    header: &str,
) -> std::process::Output {
    let mut input = child.stdin.take().unwrap();
    input.write_all(header.as_bytes()).await.unwrap();
    input.write_all(b"\n").await.unwrap();
    input.write_all(BODY).await.unwrap();
    // Inspect the live process while stdin is still open, so secrets cannot be
    // hidden by the process exiting before argv is observed.
    let pid = child.id().unwrap().to_string();
    let ps = Command::new("ps")
        .args(["-ww", "-p", &pid, "-o", "args="])
        .output()
        .await
        .unwrap();
    assert!(ps.status.success());
    let argv = String::from_utf8(ps.stdout).unwrap();
    for sensitive in [
        "friend@example.test",
        "CLI subject",
        std::str::from_utf8(BODY).unwrap(),
        "fixture.bin",
        "secret-token-canary",
        "approved.bin",
        "attachment-secret-canary",
    ] {
        assert!(
            !argv.contains(sensitive),
            "sensitive argv {sensitive:?}: {argv:?}"
        );
    }
    assert!(!argv.contains("--email-json"));
    assert!(!argv.contains("--text"));
    drop(input);
    child.wait_with_output().await.unwrap()
}

#[test]
fn approval_path_cannot_consume_pty_or_string_input() {
    let source = include_str!("../src/main.rs");
    let start = source
        .find("async fn approve_email_draft")
        .expect("approval function is present");
    let body = source[start..]
        .split_once("\nconst MAX_EMAIL_HEADER_BYTES")
        .expect("approval function precedes the bounded stdin input type")
        .0;
    let bounded_reader = source
        .split_once("fn read_single_bounded_stdin_line")
        .expect("approval handles can use bounded stdin")
        .1
        .split_once("\nasync fn approve_email_draft")
        .expect("bounded stdin reader precedes approval")
        .0;
    for forbidden in [
        "stdin",
        "is_terminal",
        "read_line",
        "read_to_string",
        "\"APPROVE\"",
    ] {
        assert!(
            !body.contains(forbidden),
            "approval function must not contain the forgeable input surface {forbidden}"
        );
    }
    assert!(
        !bounded_reader.contains("is_terminal"),
        "bounded approval-handle input must not use terminal state as provenance"
    );
    assert!(
        source.contains("email approve requires --draft -"),
        "approval handles must be accepted only through bounded stdin"
    );
    assert!(
        !source.contains("Zeroizing::new(draft)"),
        "approval must not accept a draft handle from argv"
    );
}

#[tokio::test]
async fn approval_rejects_draft_handle_in_argv() {
    let output = Command::new(env!("CARGO_BIN_EXE_emo"))
        .args([
            "email",
            "approve",
            "--draft",
            "email:draft:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        ])
        .output()
        .await
        .unwrap();
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("email approve requires --draft -"),
        "argv draft handles must be rejected before daemon access"
    );
    assert!(output.stdout.is_empty());
}

#[tokio::test]
#[cfg(unix)]
async fn cli_prepares_then_delivers_namespaced_email_request() {
    let temp = tempfile::tempdir().unwrap();
    let paths = EmoPaths::from_home(temp.path().join("emo"));
    let smtp = Arc::new(Mutex::new(mock::MockSmtpState::default()));
    let channel = EmailChannel::with_transports(
        config(),
        Arc::new(mock::MockImapConnector::default()),
        Arc::new(mock::MockSmtpConnector {
            state: Arc::clone(&smtp),
        }),
        Duration::from_millis(1),
    )
    .unwrap();
    let daemon_channel = Arc::clone(&channel) as Arc<dyn Channel>;
    let daemon = start(
        paths.clone(),
        ServerConfig {
            policy: Policy {
                // The owner enabled sending for this fixture; the assertions
                // exercise the email preparation and approval flow, not the
                // global kill switch.
                allow_send: true,
                allowed_conversations: vec!["cli-conversation".into()],
                ..Policy::default()
            },
            ..ServerConfig::default()
        },
        vec![daemon_channel],
    )
    .await
    .unwrap();
    let request =
        r#"{"from":"owner@example.test","to":["friend@example.test"],"subject":"CLI subject"}"#;

    let legacy = email_send(&paths.root)
        .arg("--text")
        .arg("synthetic-legacy-argument")
        .output()
        .await
        .unwrap();
    assert!(!legacy.status.success());
    assert!(String::from_utf8_lossy(&legacy.stderr).contains("email does not accept --text"));
    assert!(!String::from_utf8_lossy(&legacy.stderr).contains("synthetic-legacy-argument"));
    let prepared_output =
        send_input_without_sensitive_argv(email_send(&paths.root).spawn().unwrap(), request).await;
    assert!(
        prepared_output.status.success(),
        "{}",
        String::from_utf8_lossy(&prepared_output.stderr)
    );
    assert_eq!(smtp.lock().unwrap().submissions.len(), 0);
    let prepared: Value = serde_json::from_slice(&prepared_output.stdout).unwrap();
    let draft = prepared["prepared"]["conversation_id"].as_str().unwrap();
    assert!(draft.starts_with("email:draft:"));
    assert!(prepared["prepared"].get("confirm").is_none());
    let next = prepared["next"].as_str().unwrap();
    assert!(next.contains("Every external email send requires explicit per-send owner approval"));
    assert!(next.contains("human_approval_unavailable"));

    let mut approval = Command::new(env!("CARGO_BIN_EXE_emo"))
        .arg("--home")
        .arg(&paths.root)
        .args(["email", "approve", "--draft", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut approval_input = approval.stdin.take().unwrap();
    approval_input
        .write_all(format!("{draft}\n").as_bytes())
        .await
        .unwrap();
    drop(approval_input);
    let approval = approval.wait_with_output().await.unwrap();
    assert!(!approval.status.success());
    assert!(
        String::from_utf8_lossy(&approval.stderr).contains("human approval unavailable"),
        "stdin review must still fail closed without an owner-provenance broker"
    );
    assert_eq!(smtp.lock().unwrap().submissions.len(), 0);

    let delivery_request = serde_json::json!({ "draft": draft }).to_string();
    let unapproved = send_input_without_sensitive_argv(
        email_send(&paths.root).spawn().unwrap(),
        &delivery_request,
    )
    .await;
    assert!(!unapproved.status.success());
    assert!(String::from_utf8_lossy(&unapproved.stderr).contains("human_approval_unavailable"));
    assert_eq!(smtp.lock().unwrap().submissions.len(), 0);

    channel.approve_email_for_test(draft).await.unwrap();
    let sent_output = send_input_without_sensitive_argv(
        email_send(&paths.root).spawn().unwrap(),
        &delivery_request,
    )
    .await;
    assert!(
        sent_output.status.success(),
        "{}",
        String::from_utf8_lossy(&sent_output.stderr)
    );
    let sent: Value = serde_json::from_slice(&sent_output.stdout).unwrap();
    assert_eq!(sent["conversation_id"], draft);
    assert_eq!(smtp.lock().unwrap().submissions.len(), 1);
    let wire = String::from_utf8(smtp.lock().unwrap().submissions[0].as_bytes().to_vec()).unwrap();
    assert!(wire.starts_with("From: owner@example.test\r\n"));
    assert!(wire.contains("To: friend@example.test\r\n"));
    assert!(wire.contains("Subject: CLI subject\r\n"));

    daemon.shutdown().await.unwrap();
}
