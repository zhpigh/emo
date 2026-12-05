//! The CLI must carry email requests through the daemon's prepare/review/send
//! boundary instead of dropping them before SendMessage.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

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
            external_recipients: BTreeSet::new(),
        }],
        ..EmailConfig::default()
    }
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

    let prepared_output = Command::new(env!("CARGO_BIN_EXE_emo"))
        .arg("--home")
        .arg(temp.path().join("emo"))
        .args([
            "send",
            "--channel",
            "email",
            "--to",
            "email:prepare",
            "--text",
            "CLI body",
            "--email-json",
            request,
        ])
        .output()
        .await
        .unwrap();
    assert!(
        prepared_output.status.success(),
        "{}",
        String::from_utf8_lossy(&prepared_output.stderr)
    );
    assert_eq!(smtp.lock().unwrap().submissions.len(), 0);
    let prepared: Value = serde_json::from_slice(&prepared_output.stdout).unwrap();
    let draft = prepared["prepared"]["conversation_id"].as_str().unwrap();
    let confirmation = prepared["prepared"]["confirmation"].as_str().unwrap();
    assert!(draft.starts_with("email:draft:"));
    assert!(confirmation.starts_with("email:approval:"));

    let delivery_request = serde_json::json!({
        "draft": draft,
        "confirm": confirmation
    })
    .to_string();
    let sent_output = Command::new(env!("CARGO_BIN_EXE_emo"))
        .arg("--home")
        .arg(temp.path().join("emo"))
        .args([
            "send",
            "--channel",
            "email",
            "--to",
            "email:prepare",
            "--text",
            "CLI body",
            "--email-json",
            &delivery_request,
        ])
        .output()
        .await
        .unwrap();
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
