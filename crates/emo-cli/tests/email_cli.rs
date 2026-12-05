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

fn email_send(home: &std::path::Path, request: &str) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_emo"));
    command
        .arg("--home")
        .arg(home)
        .args([
            "send",
            "--channel",
            "email",
            "--to",
            "email:prepare",
            "--email-json",
            request,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

async fn send_body_without_argv(mut child: tokio::process::Child) -> std::process::Output {
    let mut input = child.stdin.take().unwrap();
    input.write_all(BODY).await.unwrap();
    // Keep stdin open so the CLI remains alive after receiving the body.
    let pid = child.id().unwrap().to_string();
    let ps = Command::new("ps")
        .args(["-ww", "-p", &pid, "-o", "args="])
        .output()
        .await
        .unwrap();
    assert!(ps.status.success());
    let argv = String::from_utf8(ps.stdout).unwrap();
    assert!(
        argv.contains("--email-json"),
        "OS did not expose the expected CLI argv: {argv:?}"
    );
    assert!(!argv.contains(std::str::from_utf8(BODY).unwrap()));
    assert!(!argv.contains("--text"));
    drop(input);
    child.wait_with_output().await.unwrap()
}

#[tokio::test]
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
    let daemon = start(
        paths.clone(),
        ServerConfig {
            policy: Policy {
                allowed_conversations: vec!["cli-conversation".into()],
                ..Policy::default()
            },
            ..ServerConfig::default()
        },
        vec![channel as Arc<dyn Channel>],
    )
    .await
    .unwrap();
    let request =
        r#"{"from":"owner@example.test","to":["friend@example.test"],"subject":"CLI subject"}"#;

    let legacy = email_send(&paths.root, request)
        .arg("--text")
        .arg("synthetic-legacy-argument")
        .output()
        .await
        .unwrap();
    assert!(!legacy.status.success());
    assert!(String::from_utf8_lossy(&legacy.stderr).contains("email does not accept --text"));
    assert!(!String::from_utf8_lossy(&legacy.stderr).contains("synthetic-legacy-argument"));
    let prepared_output =
        send_body_without_argv(email_send(&paths.root, request).spawn().unwrap()).await;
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
    assert!(
        next.contains(
            "Text-only delivery is limited by the owner's configured recipient allowlist"
        )
    );
    assert!(
        next.contains("Attachment delivery first requires `emo email approve --draft <handle>`")
    );

    let delivery_request = serde_json::json!({ "draft": draft }).to_string();
    let sent_output =
        send_body_without_argv(email_send(&paths.root, &delivery_request).spawn().unwrap()).await;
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
