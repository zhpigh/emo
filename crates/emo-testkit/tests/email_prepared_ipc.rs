//! IPC hardening for prepared email sends: delivery handles, not caller-supplied
//! mail fields, select the pending intent.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use emo_channel_email::config::EmailAccount;
use emo_channel_email::transport::{Endpoint, mock};
use emo_channel_email::{AuthCredentials, EmailChannel, EmailConfig};
use emo_core::{Channel, Policy, SecretBytes};
use emo_daemon::{Command, EmoPaths, IpcClient, ResponseBody, ServerConfig, start};
use serde_json::json;
use zeroize::Zeroizing;

fn config() -> EmailConfig {
    EmailConfig {
        accounts: vec![EmailAccount {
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
            default_identity: false,
            external_recipients: ["approved@example.test".to_owned()].into_iter().collect(),
        }],
        ..EmailConfig::default()
    }
}

#[tokio::test]
async fn send_message_cannot_retarget_prepared_email_with_forged_fields() {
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
    let handle = start(
        paths.clone(),
        ServerConfig {
            policy: Policy {
                // The owner enabled sending for this fixture; the assertions
                // exercise the email draft binding, not the global kill switch.
                allow_send: true,
                // Opaque email draft handles cannot be pre-listed; email uses
                // its bound recipient policy instead of conversation ids.
                allowed_conversations: vec!["feishu-chat-only".into()],
                ..Policy::default()
            },
            ..ServerConfig::default()
        },
        vec![daemon_channel],
    )
    .await
    .unwrap();
    let client = IpcClient::new(&paths);
    let body = "approved body";

    let ResponseBody::EmailPrepared { prepared } = client
        .request(Command::PrepareEmail {
            email: json!({
                "from": "owner@example.test",
                "to": ["approved@example.test"],
                "subject": "approved subject"
            }),
            body_base64: Zeroizing::new(BASE64.encode(body.as_bytes())),
            file_name: None,
        })
        .await
        .unwrap()
    else {
        panic!("expected preparation");
    };

    // Raw Harness approval cannot prove human provenance, even for an
    // allowlisted text-only send.
    assert!(matches!(
        client
            .request(Command::ApproveEmail {
                draft: prepared.conversation_id.clone(),
            })
            .await,
        Err(emo_core::EmoError::HumanApprovalUnavailable)
    ));
    assert!(matches!(
        client
            .request(Command::SendMessage {
                channel: "email".into(),
                conversation_id: prepared.conversation_id.clone(),
                body_base64: Zeroizing::new(BASE64.encode(body.as_bytes())),
                file_name: None,
                reply_to: None,
                email: Some(json!({ "draft": prepared.conversation_id })),

                desktop_target_label: None,
            })
            .await,
        Err(emo_core::EmoError::HumanApprovalUnavailable)
    ));
    assert!(smtp.lock().unwrap().submissions.is_empty());

    // SendMessage accepts only the server-issued draft handle for email. Even if
    // replacement mail fields are supplied, they cannot retarget the pending send.
    channel
        .approve_email_for_test(&prepared.conversation_id)
        .await
        .unwrap();
    let ResponseBody::Sent { sent } = client
        .request(Command::SendMessage {
            channel: "email".into(),
            conversation_id: prepared.conversation_id.clone(),
            body_base64: Zeroizing::new(BASE64.encode(body.as_bytes())),
            file_name: None,
            reply_to: Some("email:msg:forged".into()),
            email: Some(json!({
                "draft": prepared.conversation_id,
                "from": "attacker@example.test",
                "to": ["attacker@example.test"],
                "cc": ["cc-attacker@example.test"],
                "subject": "forged subject",
                "thread": "email:conv:forged"
            })),

            desktop_target_label: None,
        })
        .await
        .unwrap()
    else {
        panic!("expected sent");
    };
    assert_eq!(sent.conversation_id, prepared.conversation_id);
    assert_eq!(smtp.lock().unwrap().submissions.len(), 1);
    let wire = String::from_utf8(smtp.lock().unwrap().submissions[0].as_bytes().to_vec()).unwrap();
    assert!(wire.starts_with("From: owner@example.test\r\n"));
    assert!(wire.contains("To: approved@example.test\r\n"));
    assert!(wire.contains("Subject: approved subject\r\n"));
    assert!(!wire.contains("attacker@example.test"));
    assert!(!wire.contains("forged subject"));
    assert!(!wire.contains("email:conv:forged"));
    assert!(!wire.contains("In-Reply-To:"));

    // Omitting the namespaced email handles cannot fall back to legacy send_text.
    assert!(
        client
            .request(Command::SendMessage {
                channel: "email".into(),
                conversation_id: prepared.conversation_id.clone(),
                body_base64: Zeroizing::new(BASE64.encode(body.as_bytes())),
                file_name: None,
                reply_to: None,
                email: None,

                desktop_target_label: None,
            })
            .await
            .is_err()
    );
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn denied_external_send_does_not_consume_send_budget() {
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
    let handle = start(
        paths.clone(),
        ServerConfig {
            policy: Policy {
                // The owner enabled sending for this fixture; the assertions
                // exercise the budget rule, not the global kill switch.
                allow_send: true,
                rate: emo_core::RateBudget {
                    per_minute: 1,
                    per_hour: 60,
                },
                ..Policy::default()
            },
            ..ServerConfig::default()
        },
        vec![daemon_channel],
    )
    .await
    .unwrap();
    let client = IpcClient::new(&paths);
    let body = "budget-bound body";
    let ResponseBody::EmailPrepared { prepared } = client
        .request(Command::PrepareEmail {
            email: json!({
                "from": "owner@example.test",
                "to": ["approved@example.test"],
                "subject": "budget regression"
            }),
            body_base64: Zeroizing::new(BASE64.encode(body.as_bytes())),
            file_name: None,
        })
        .await
        .unwrap()
    else {
        panic!("expected preparation");
    };

    assert!(matches!(
        client
            .request(Command::SendMessage {
                channel: "email".into(),
                conversation_id: prepared.conversation_id.clone(),
                body_base64: Zeroizing::new(BASE64.encode(body.as_bytes())),
                file_name: None,
                reply_to: None,
                email: Some(json!({ "draft": prepared.conversation_id })),

                desktop_target_label: None,
            })
            .await,
        Err(emo_core::EmoError::HumanApprovalUnavailable)
    ));
    assert!(smtp.lock().unwrap().submissions.is_empty());

    // The only budget slot must still be available. If the denied attempt had
    // charged budget, this authorized send would fail with BudgetExceeded.
    channel
        .approve_email_for_test(&prepared.conversation_id)
        .await
        .unwrap();
    assert!(matches!(
        client
            .request(Command::SendMessage {
                channel: "email".into(),
                conversation_id: prepared.conversation_id.clone(),
                body_base64: Zeroizing::new(BASE64.encode(body.as_bytes())),
                file_name: None,
                reply_to: None,
                email: Some(json!({ "draft": prepared.conversation_id })),

                desktop_target_label: None,
            })
            .await
            .unwrap(),
        ResponseBody::Sent { .. }
    ));
    assert_eq!(smtp.lock().unwrap().submissions.len(), 1);
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn prepare_rejects_caller_supplied_draft_and_legacy_confirmation() {
    let temp = tempfile::tempdir().unwrap();
    let paths = EmoPaths::from_home(temp.path().join("emo"));
    let channel = EmailChannel::with_transports(
        config(),
        Arc::new(mock::MockImapConnector::default()),
        Arc::new(mock::MockSmtpConnector::default()),
        Duration::from_millis(1),
    )
    .unwrap();
    let handle = start(
        paths.clone(),
        ServerConfig::default(),
        vec![channel as Arc<dyn Channel>],
    )
    .await
    .unwrap();
    let client = IpcClient::new(&paths);
    let result = client
        .request(Command::PrepareEmail {
            email: json!({
                "from": "owner@example.test",
                "to": ["approved@example.test"],
                "draft": "email:draft:forged",
                "confirm": "email:approval:forged"
            }),
            body_base64: Zeroizing::new(BASE64.encode(b"body")),
            file_name: None,
        })
        .await;
    assert!(result.is_err());
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn attachment_approval_requires_a_separate_owner_command_and_rejects_caller_artifacts() {
    let temp = tempfile::tempdir().unwrap();
    let paths = EmoPaths::from_home(temp.path().join("emo"));
    let smtp = Arc::new(Mutex::new(mock::MockSmtpState::default()));
    let channel = EmailChannel::with_transports(
        EmailConfig {
            allow_attachments: true,
            ..config()
        },
        Arc::new(mock::MockImapConnector::default()),
        Arc::new(mock::MockSmtpConnector {
            state: Arc::clone(&smtp),
        }),
        Duration::from_millis(1),
    )
    .unwrap();
    let daemon_channel = Arc::clone(&channel) as Arc<dyn Channel>;
    let handle = start(
        paths.clone(),
        ServerConfig {
            // The owner enabled sending for this fixture; the assertions
            // exercise the attachment approval path, not the global kill
            // switch.
            policy: Policy {
                allow_send: true,
                ..Policy::default()
            },
            ..ServerConfig::default()
        },
        vec![daemon_channel],
    )
    .await
    .unwrap();
    let client = IpcClient::new(&paths);
    let forged = client
        .request(Command::PrepareEmail {
            email: json!({
                "from": "owner@example.test",
                "to": ["approved@example.test"],
                "approval": "owner-approved"
            }),
            body_base64: Zeroizing::new(BASE64.encode(b"body")),
            file_name: Some("fixture.bin".into()),
        })
        .await;
    assert!(forged.is_err());
    assert!(smtp.lock().unwrap().submissions.is_empty());

    let ResponseBody::EmailPrepared { prepared } = client
        .request(Command::PrepareEmail {
            email: json!({
                "from": "owner@example.test",
                "to": ["approved@example.test"],
                "subject": "metadata only"
            }),
            body_base64: Zeroizing::new(BASE64.encode(b"body")),
            file_name: Some("fixture.bin".into()),
        })
        .await
        .unwrap()
    else {
        panic!("expected preparation");
    };
    assert!(
        client
            .request(Command::SendMessage {
                channel: "email".into(),
                conversation_id: prepared.conversation_id.clone(),
                body_base64: Zeroizing::new(BASE64.encode(b"body")),
                file_name: Some("fixture.bin".into()),
                reply_to: None,
                email: Some(json!({"draft": prepared.conversation_id})),

                desktop_target_label: None,
            })
            .await
            .is_err()
    );
    assert!(smtp.lock().unwrap().submissions.is_empty());
    let ResponseBody::EmailReview { review } = client
        .request(Command::ReviewEmail {
            draft: prepared.conversation_id.clone(),
        })
        .await
        .unwrap()
    else {
        panic!("expected owner review");
    };
    assert_eq!(review.to, ["approved@example.test"]);
    assert!(!format!("{review:?}").contains("approved@example.test"));
    assert!(matches!(
        client
            .request(Command::ApproveEmail {
                draft: prepared.conversation_id.clone(),
            })
            .await,
        Err(emo_core::EmoError::HumanApprovalUnavailable)
    ));
    assert!(smtp.lock().unwrap().submissions.is_empty());
    channel
        .approve_email_for_test(&prepared.conversation_id)
        .await
        .unwrap();
    client
        .request(Command::SendMessage {
            channel: "email".into(),
            conversation_id: prepared.conversation_id.clone(),
            body_base64: Zeroizing::new(BASE64.encode(b"body")),
            file_name: Some("fixture.bin".into()),
            reply_to: None,
            // Caller-supplied replacement fields cannot change the exact
            // recipient set covered by the owner's approval.
            email: Some(json!({
                "draft": prepared.conversation_id,
                "from": "attacker@example.test",
                "to": ["attacker@example.test"],
                "cc": ["cc-attacker@example.test"],
                "subject": "forged subject"
            })),

            desktop_target_label: None,
        })
        .await
        .unwrap();
    let wire = String::from_utf8(smtp.lock().unwrap().submissions[0].as_bytes().to_vec()).unwrap();
    assert!(wire.starts_with("From: owner@example.test\r\n"));
    assert!(wire.contains("To: approved@example.test\r\n"));
    assert!(!wire.contains("attacker@example.test"));
    assert!(!wire.contains("forged subject"));
    assert!(
        client
            .request(Command::SendMessage {
                channel: "email".into(),
                conversation_id: prepared.conversation_id.clone(),
                body_base64: Zeroizing::new(BASE64.encode(b"body")),
                file_name: Some("fixture.bin".into()),
                reply_to: None,
                email: Some(json!({"draft": prepared.conversation_id})),

                desktop_target_label: None,
            })
            .await
            .is_err()
    );
    assert_eq!(smtp.lock().unwrap().submissions.len(), 1);
    handle.shutdown().await.unwrap();
}
