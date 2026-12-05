//! Email channel canary: a unique string traverses inbound parse, the daemon
//! ring, and an outbound send, and then must not be found anywhere on disk.

use std::io::Write;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use emo_channel_email::transport::{Endpoint, mock};
use emo_channel_email::{EmailChannel, EmailConfig, confirmation_token, encode_conversation};
use emo_core::{EmoResult, SecretBytes};
use emo_daemon::{Command, EmoPaths, IpcClient, ResponseBody, ServerConfig, start};
use serde_json::json;
use std::collections::BTreeSet;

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

struct CountingSmtp {
    state: Arc<Mutex<mock::MockSmtpState>>,
    submissions: AtomicUsize,
}

impl CountingSmtp {
    fn new(state: Arc<Mutex<mock::MockSmtpState>>) -> Self {
        Self {
            state,
            submissions: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl emo_channel_email::SmtpConnector for CountingSmtp {
    async fn connect(
        &self,
        _endpoint: &Endpoint,
    ) -> EmoResult<Box<dyn emo_channel_email::SmtpSession>> {
        self.submissions.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(mock::MockSmtpSession {
            state: Arc::clone(&self.state),
        }))
    }
}

#[tokio::test]
async fn email_canary_does_not_reach_disk_after_send_receive_and_restart() {
    let capture = LogCapture::default();
    let make_writer = capture.clone();
    let _ = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || make_writer.clone())
        .try_init();

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let paths = EmoPaths::from_home(root.join("user").join(".local/share/emo"));
    let canary = format!(
        "emo-email-canary-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );

    let imap_state = Arc::new(Mutex::new(mock::MockImapState {
        folders: std::collections::BTreeMap::from([(
            "INBOX".to_owned(),
            vec![emo_channel_email::RawEnvelope {
                folder: "INBOX".to_owned(),
                uid: 1,
                raw: SecretBytes::from_text(format!(
                    "From: friend@example.test\r\nTo: owner@example.test\r\nSubject: canary-subject\r\nMessage-ID: <canary-1@example.test>\r\n\r\n{canary}\r\n"
                )),
            }],
        )]),
        uidvalidity: 7,
        idle_supported: true,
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
            credentials: emo_channel_email::AuthCredentials::OAuth2(SecretBytes::from_text(
                "token",
            )),
            from: "owner@example.test".into(),
            watched_folders: vec!["INBOX".into()],
            default_identity: true,
            external_recipients: BTreeSet::new(),
        }],
        ..EmailConfig::default()
    };
    let smtp: Arc<dyn emo_channel_email::SmtpConnector> =
        Arc::new(CountingSmtp::new(Arc::clone(&smtp_state)));
    let channel = EmailChannel::with_transports(
        config.clone(),
        Arc::new(mock::MockImapConnector {
            state: Arc::clone(&imap_state),
        }),
        smtp,
        Duration::from_millis(10),
    )
    .unwrap();

    let handle = start(
        paths.clone(),
        ServerConfig::default(),
        vec![channel.clone() as Arc<dyn emo_core::Channel>],
    )
    .await
    .unwrap();
    let client = IpcClient::new(&paths);

    let mut read_body = String::new();
    for _ in 0..100 {
        let ResponseBody::Messages { messages } = client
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
        read_body, canary,
        "the canary must traverse the email channel"
    );

    // Outbound send with an explicit confirmation for the external recipient.
    let request = emo_channel_email::EmailSendRequest {
        from: Some("owner@example.test".into()),
        to: vec!["stranger@example.test".into()],
        cc: Vec::new(),
        bcc: Vec::new(),
        subject: Some("canary-subject".into()),
        thread: None,
        attachments: Vec::new(),
        confirm: None,
    };
    let outbound = format!("{canary}-outbound");
    let confirmed = emo_channel_email::EmailSendRequest {
        confirm: Some(confirmation_token(
            &request,
            &SecretBytes::from_text(outbound.clone()),
            config.confirmation_ttl,
        )),
        ..request
    };
    let conversation = encode_conversation(&confirmed).unwrap();
    let ResponseBody::Sent { .. } = client
        .request(Command::SendMessage {
            channel: "email".into(),
            conversation_id: conversation,
            body_base64: BASE64.encode(outbound.as_bytes()),
            file_name: None,
            reply_to: None,
            email: Some(json!({})),
        })
        .await
        .unwrap()
    else {
        panic!("expected sent");
    };
    assert_eq!(Arc::clone(&smtp_state).lock().unwrap().submissions.len(), 1);
    handle.shutdown().await.unwrap();

    // Restart with no configured accounts; runtime files must still contain
    // no canary text.
    let restarted = EmailChannel::new(EmailConfig::default()).unwrap();
    let handle = start(
        paths,
        ServerConfig::default(),
        vec![restarted as Arc<dyn emo_core::Channel>],
    )
    .await
    .unwrap();
    handle.shutdown().await.unwrap();

    std::fs::create_dir_all(root.join("logs")).unwrap();
    let log_path = root.join("logs/daemon.log");
    std::fs::write(&log_path, capture.0.lock().unwrap().as_slice()).unwrap();

    let mut scanned = 0;
    for entry in walkdir::WalkDir::new(root) {
        let entry = entry.unwrap();
        if !entry.file_type().is_file() {
            continue;
        }
        scanned += 1;
        let bytes = std::fs::read(entry.path()).unwrap();
        assert!(
            !bytes
                .windows(canary.len())
                .any(|window| window == canary.as_bytes()),
            "email canary content persisted in {}",
            entry.path().display()
        );
    }
    assert!(
        scanned >= 2,
        "scan must include the database and captured log"
    );
}
