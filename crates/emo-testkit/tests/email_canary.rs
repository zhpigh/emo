//! Privacy canary for the prepared email IPC flow. Sensitive mail data is
//! allowed in process memory and the mock wire, but never in SQLite, runtime
//! files, or logs, including after a daemon restart.

use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use emo_channel_email::transport::{Endpoint, mock};
use emo_channel_email::{AuthCredentials, EmailChannel, EmailConfig, RawEnvelope};
use emo_core::SecretBytes;
use emo_daemon::{Command, EmoPaths, IpcClient, ResponseBody, ServerConfig, start};
use serde_json::json;

#[derive(Clone, Default)]
struct LogCapture(Arc<Mutex<Vec<u8>>>);

impl Write for LogCapture {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn channel(
    config: EmailConfig,
    imap_state: Arc<Mutex<mock::MockImapState>>,
    smtp_state: Arc<Mutex<mock::MockSmtpState>>,
) -> Arc<EmailChannel> {
    let smtp: Arc<dyn emo_channel_email::SmtpConnector> = Arc::new(mock::MockSmtpConnector {
        state: Arc::clone(&smtp_state),
    });
    EmailChannel::with_transports(
        config,
        Arc::new(mock::MockImapConnector { state: imap_state }),
        smtp,
        Duration::from_millis(10),
    )
    .unwrap()
}

fn assert_absent(bytes: &[u8], canaries: &[String], location: &str) {
    for (index, canary) in canaries.iter().enumerate() {
        assert!(
            !bytes
                .windows(canary.len())
                .any(|window| window == canary.as_bytes()),
            "email privacy canary {index} persisted in {location}"
        );
    }
}

fn scan_tree(root: &std::path::Path, canaries: &[String]) -> usize {
    let mut scanned = 0;
    for entry in walkdir::WalkDir::new(root) {
        let entry = entry.unwrap();
        if !entry.file_type().is_file() {
            continue;
        }
        scanned += 1;
        let bytes = std::fs::read(entry.path()).unwrap();
        assert_absent(&bytes, canaries, &entry.path().display().to_string());
    }
    scanned
}

#[tokio::test]
async fn email_canary_does_not_reach_disk_after_prepare_send_and_restart() {
    let capture = LogCapture::default();
    let make_writer = capture.clone();
    let _ = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || make_writer.clone())
        .try_init();

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let paths = EmoPaths::from_home(root.join("user").join(".local/share/emo"));
    let nonce = format!(
        "{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let inbound_body = format!("emo-email-inbound-body-{nonce}");
    let inbound_subject = format!("emo-email-inbound-subject-{nonce}");
    let recipient = format!("emo-email-recipient-{nonce}@example.test");
    let subject = format!("emo-email-outbound-subject-{nonce}");
    let file_name = format!("emo-email-attachment-{nonce}.bin");
    let outbound_body = format!("emo-email-outbound-body-{nonce}");

    let imap_state = Arc::new(Mutex::new(mock::MockImapState {
        folders: std::collections::BTreeMap::from([(
            "INBOX".to_owned(),
            vec![RawEnvelope {
                folder: "INBOX".to_owned(),
                uid: 1,
                raw: SecretBytes::from_text(format!(
                    "From: friend@example.test\r\nTo: owner@example.test\r\nSubject: {inbound_subject}\r\nMessage-ID: <canary-1@example.test>\r\n\r\n{inbound_body}\r\n"
                )),
            }],
        )]),
        uidvalidity: 7,
        idle_supported: false,
        ..mock::MockImapState::default()
    }));
    let smtp_state = Arc::new(Mutex::new(mock::MockSmtpState::default()));

    let config = EmailConfig {
        accounts: vec![emo_channel_email::config::EmailAccount {
            account_id: "acct_test".into(),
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
            default_identity: true,
            external_recipients: [recipient.clone()].into_iter().collect(),
        }],
        allow_attachments: true,
        ..EmailConfig::default()
    };
    let email_channel = channel(config, Arc::clone(&imap_state), Arc::clone(&smtp_state));
    let handle = start(
        paths.clone(),
        ServerConfig {
            // The owner enabled sending for this fixture; the assertions
            // exercise the email preparation and canary behavior, not the
            // global kill switch.
            policy: emo_core::Policy {
                allow_send: true,
                ..emo_core::Policy::default()
            },
            ..ServerConfig::default()
        },
        vec![email_channel.clone() as Arc<dyn emo_core::Channel>],
    )
    .await
    .unwrap();
    let client = IpcClient::new(&paths);

    let mut read_body = String::new();
    for _ in 0..100 {
        let ResponseBody::Messages { messages, .. } = client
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
        if let Some(text) = messages.first().and_then(|message| message.text.as_deref()) {
            read_body = text.to_owned();
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        read_body, inbound_body,
        "canary must traverse inbound email"
    );

    let ResponseBody::EmailPrepared { prepared } = client
        .request(Command::PrepareEmail {
            email: json!({
                "from": "owner@example.test",
                "to": [recipient],
                "subject": subject,
                "attachments": []
            }),
            body_base64: BASE64.encode(outbound_body.as_bytes()).into(),
            file_name: Some(file_name.clone()),
        })
        .await
        .unwrap()
    else {
        panic!("expected email preparation");
    };
    assert!(prepared.conversation_id.starts_with("email:draft:"));
    assert!(!prepared.conversation_id.contains("eyJ"));
    let ResponseBody::EmailReview { review } = client
        .request(Command::ReviewEmail {
            draft: prepared.conversation_id.clone(),
        })
        .await
        .unwrap()
    else {
        panic!("expected metadata-only email review");
    };
    assert!(review.attachments.len() == 1);
    assert!(matches!(
        client
            .request(Command::ApproveEmail {
                draft: prepared.conversation_id.clone(),
            })
            .await,
        Err(emo_core::EmoError::HumanApprovalUnavailable)
    ));
    email_channel
        .approve_email_for_test(&prepared.conversation_id)
        .await
        .unwrap();

    let ResponseBody::Sent { sent } = client
        .request(Command::SendMessage {
            channel: "email".into(),
            conversation_id: prepared.conversation_id.clone(),
            body_base64: BASE64.encode(outbound_body.as_bytes()).into(),
            file_name: Some(file_name.clone()),
            reply_to: None,
            email: Some(json!({
                "draft": prepared.conversation_id
            })),

            desktop_target_label: None,
        })
        .await
        .unwrap()
    else {
        panic!("expected sent");
    };
    assert_eq!(sent.conversation_id, prepared.conversation_id);
    assert_eq!(smtp_state.lock().unwrap().submissions.len(), 1);

    let wire = String::from_utf8(
        smtp_state.lock().unwrap().submissions[0]
            .as_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(wire.contains(&recipient));
    assert!(wire.contains(&subject));
    assert!(wire.contains(&file_name));
    assert!(wire.contains(&BASE64.encode(outbound_body.as_bytes())));

    // Replay through IPC is denied after the single successful delivery.
    assert!(
        client
            .request(Command::SendMessage {
                channel: "email".into(),
                conversation_id: prepared.conversation_id.clone(),
                body_base64: BASE64.encode(outbound_body.as_bytes()).into(),
                file_name: Some(file_name.clone()),
                reply_to: None,
                email: Some(json!({
                    "draft": prepared.conversation_id
                })),

                desktop_target_label: None,
            })
            .await
            .is_err()
    );
    assert_eq!(smtp_state.lock().unwrap().submissions.len(), 1);

    let canaries = vec![
        inbound_body,
        inbound_subject,
        recipient,
        subject,
        file_name,
        outbound_body,
    ];

    // Scan while the daemon is live so SQLite, lock, socket, and capability
    // token paths are all represented. Socket contents are not regular files.
    assert!(
        paths.token().is_file(),
        "runtime token must exist during scan"
    );
    assert!(scan_tree(root, &canaries) >= 2);
    assert_absent(&capture.0.lock().unwrap(), &canaries, "captured logs");
    handle.shutdown().await.unwrap();

    // Restart with empty in-memory transports. No production constructor is
    // used, so even an accidental connection attempt cannot reach the network.
    let restarted = channel(
        EmailConfig::default(),
        Arc::new(Mutex::new(mock::MockImapState::default())),
        Arc::new(Mutex::new(mock::MockSmtpState::default())),
    );
    let handle = start(
        paths,
        ServerConfig {
            // The owner enabled sending for this fixture; the assertions
            // exercise the email preparation and canary behavior, not the
            // global kill switch.
            policy: emo_core::Policy {
                allow_send: true,
                ..emo_core::Policy::default()
            },
            ..ServerConfig::default()
        },
        vec![restarted as Arc<dyn emo_core::Channel>],
    )
    .await
    .unwrap();
    assert!(scan_tree(root, &canaries) >= 2);
    handle.shutdown().await.unwrap();

    std::fs::create_dir_all(root.join("logs")).unwrap();
    let log_path = root.join("logs/daemon.log");
    std::fs::write(&log_path, capture.0.lock().unwrap().as_slice()).unwrap();
    assert!(
        scan_tree(root, &canaries) >= 3,
        "scan includes captured log"
    );
}
