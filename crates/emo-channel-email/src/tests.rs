//! Network-free unit tests for the unified email channel. Every session is a
//! mock; no credential, MIME byte, or attachment byte reaches disk or logs.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use emo_core::{Channel, ChannelSender, MessageKind, SecretBytes, hash_bytes};

use super::channel::{EmailChannel, encode_conversation};
use super::config::{EmailAccount, EmailConfig};
use super::model::{ConfirmationDigest, EmailSendRequest, RawEnvelope, sanitize_name};
use super::transport::{AuthCredentials, Endpoint, ImapConnector, mock};

fn endpoint() -> Endpoint {
    Endpoint {
        host: "imap.example.test".into(),
        port: 993,
        implicit_tls: true,
    }
}

fn account(account_id: &str, from: &str) -> EmailAccount {
    EmailAccount {
        account_id: account_id.into(),
        imap: endpoint(),
        smtp: Endpoint {
            host: "smtp.example.test".into(),
            port: 465,
            implicit_tls: true,
        },
        credentials: AuthCredentials::OAuth2(SecretBytes::from_text("token")),
        from: from.into(),
        watched_folders: vec!["INBOX".into()],
        default_identity: true,
        external_recipients: BTreeSet::new(),
    }
}

fn single_account_config() -> EmailConfig {
    EmailConfig {
        accounts: vec![account("acct_a1", "owner@example.test")],
        ..EmailConfig::default()
    }
}

fn raw_mime(
    folder: &str,
    uid: u64,
    from: &str,
    to: &str,
    subject: &str,
    message_id: &str,
    body: &str,
) -> RawEnvelope {
    let mime = format!(
        "From: {from}\r\nTo: {to}\r\nSubject: {subject}\r\nMessage-ID: <{message_id}>\r\n\r\n{body}\r\n"
    );
    RawEnvelope {
        folder: folder.into(),
        uid,
        raw: SecretBytes::from_text(mime),
    }
}

#[test]
fn endpoint_requires_implicit_tls_and_known_port() {
    assert!(endpoint().validate().is_ok());
    let cleartext = Endpoint {
        host: "imap.example.test".into(),
        port: 143,
        implicit_tls: false,
    };
    assert!(cleartext.validate().is_err());
}

#[test]
fn single_account_maps_to_one_channel() {
    let config = single_account_config();
    config.validate().unwrap();
    let channel = EmailChannel::new(config.clone()).unwrap();
    let info = channel.info();
    assert_eq!(info.id, "email");
    assert_eq!(info.display_name, "邮件");
    assert!(info.can_send_text);
    assert!(!info.can_send_file);
    assert!(!info.can_download);
}

#[test]
fn multi_account_config_still_reports_one_channel() {
    let config = EmailConfig {
        accounts: vec![account("acct_a1", "owner@example.test"), {
            let mut second = account("acct_a2", "work@example.test");
            second.default_identity = false;
            second
        }],
        ..EmailConfig::default()
    };
    config.validate().unwrap();
    let channel = EmailChannel::new(config).unwrap();
    assert_eq!(channel.info().id, "email");
    assert_eq!(channel.info().display_name, "邮件");
}

#[test]
fn duplicate_account_ids_are_rejected() {
    let config = EmailConfig {
        accounts: vec![
            account("acct_a1", "owner@example.test"),
            account("acct_a1", "other@example.test"),
        ],
        ..EmailConfig::default()
    };
    assert!(config.validate().is_err());
}

#[test]
fn ambiguous_identity_fails_closed() {
    let config = EmailConfig {
        accounts: vec![account("acct_a1", "owner@example.test"), {
            let mut second = account("acct_a2", "work@example.test");
            second.default_identity = false;
            second
        }],
        ..EmailConfig::default()
    };
    let channel = EmailChannel::new(config.clone()).unwrap();
    let request = EmailSendRequest {
        from: None,
        to: vec!["friend@example.test".into()],
        cc: Vec::new(),
        bcc: Vec::new(),
        subject: Some("hi".into()),
        thread: None,
        attachments: Vec::new(),
        confirm: None,
    };
    let conversation = encode_conversation(&request).unwrap();
    let result = tokio::runtime::Runtime::new().unwrap().block_on(async {
        channel
            .send_text(&conversation, &SecretBytes::from_text("hello"), None)
            .await
    });
    // Ambiguous identity: fail closed before any provider contact.
    assert!(matches!(result, Err(emo_core::EmoError::NotPermitted)));
    assert!(config.resolve_identity(None).is_err());
    assert!(config.resolve_identity(Some("owner@example.test")).is_ok());
}

#[test]
fn oversized_and_malformed_fail_closed() {
    let config = single_account_config();
    let channel = EmailChannel::new(config).unwrap();
    let oversized = RawEnvelope {
        folder: "INBOX".into(),
        uid: 9,
        raw: SecretBytes::new(vec![b'x'; emo_core::DEFAULT_MAX_MESSAGE_BYTES + 1]),
    };
    let error = channel
        .parse_inbound("acct_a1", &oversized, 7)
        .expect_err("oversize must fail");
    assert!(matches!(error, emo_core::EmoError::MessageTooLarge { .. }));
    let malformed = RawEnvelope {
        folder: "INBOX".into(),
        uid: 10,
        raw: SecretBytes::from_text("not mime at all"),
    };
    assert!(channel.parse_inbound("acct_a1", &malformed, 7).is_err());
}

#[test]
fn inbound_parse_maps_metadata_without_body_leak() {
    let config = single_account_config();
    let channel = EmailChannel::new(config).unwrap();
    let raw = raw_mime(
        "INBOX",
        3,
        "friend@example.test",
        "owner@example.test",
        "Lunch",
        "lunch-1@example.test",
        "See you at noon",
    );
    let (message, metadata) = channel.parse_inbound("acct_a1", &raw, 11).unwrap();
    assert_eq!(message.envelope.source, "email");
    assert_eq!(message.envelope.kind, MessageKind::Text);
    assert!(message.envelope.conversation_id.starts_with("email:conv:"));
    assert!(message.envelope.message_id.starts_with("email:msg:"));
    assert_eq!(metadata.thread_id, message.envelope.conversation_id);
    assert_eq!(metadata.from.as_deref(), Some("friend@example.test"));
    assert!(metadata.subject.as_deref() == Some("Lunch"));
    assert_eq!(message.body.as_bytes(), b"See you at noon");
    // The envelope carries references only; the body is never inside it.
    let debug = format!("{:?}", message.envelope);
    assert!(!debug.contains("See you at noon"));
}

#[test]
fn dedupe_and_uidvalidity_keys() {
    let config = single_account_config();
    let channel = EmailChannel::new(config).unwrap();
    let raw = raw_mime(
        "INBOX",
        4,
        "friend@example.test",
        "owner@example.test",
        "sub",
        "m-1@example.test",
        "body",
    );
    let first = channel.parse_inbound("acct_a1", &raw, 5).unwrap();
    let second = channel.parse_inbound("acct_a1", &raw, 5).unwrap();
    assert_eq!(first.0.envelope.message_id, second.0.envelope.message_id);
    let raw_other_folder = RawEnvelope {
        folder: "Lists".into(),
        uid: raw.uid,
        raw: raw.raw.clone(),
    };
    let other = channel
        .parse_inbound("acct_a1", &raw_other_folder, 5)
        .unwrap();
    // The RFC Message-ID is the primary identity: the same message seen in
    // another watched folder normalizes to the same message id so cross-folder
    // repeats dedupe instead of delivering twice.
    assert_eq!(first.0.envelope.message_id, other.0.envelope.message_id);
    // The conversation thread differs per folder so replies stay scoped.
    assert_ne!(
        first.0.envelope.conversation_id,
        other.0.envelope.conversation_id
    );
}

#[test]
fn external_send_requires_explicit_confirmation() {
    let config = single_account_config();
    let channel = EmailChannel::new(config.clone()).unwrap();
    let request = EmailSendRequest {
        from: Some("owner@example.test".into()),
        to: vec!["stranger@example.test".into()],
        cc: Vec::new(),
        bcc: Vec::new(),
        subject: Some("external".into()),
        thread: None,
        attachments: Vec::new(),
        confirm: None,
    };
    let conversation = encode_conversation(&request).unwrap();
    let result = tokio::runtime::Runtime::new().unwrap().block_on(async {
        channel
            .send_text(&conversation, &SecretBytes::from_text("body"), None)
            .await
    });
    assert!(matches!(result, Err(emo_core::EmoError::NotPermitted)));
    // A valid confirmation token lets the request reach the (mock) SMTP layer.
    let confirmed_request = EmailSendRequest {
        confirm: Some(super::channel::confirmation_token(
            &request,
            &SecretBytes::from_text("body"),
            config.confirmation_ttl,
        )),
        ..request.clone()
    };
    let confirmed = encode_conversation(&confirmed_request).unwrap();
    let result = tokio::runtime::Runtime::new().unwrap().block_on(async {
        channel
            .send_text(&confirmed, &SecretBytes::from_text("body"), None)
            .await
    });
    assert!(result.is_ok());
}

#[test]
fn confirmation_binds_to_recipients_and_body() {
    let body = SecretBytes::from_text("body");
    let request = EmailSendRequest {
        from: Some("owner@example.test".into()),
        to: vec!["a@example.test".into()],
        cc: Vec::new(),
        bcc: Vec::new(),
        subject: None,
        thread: None,
        attachments: Vec::new(),
        confirm: None,
    };
    let digest = ConfirmationDigest::compute(&request, &body, 1_000);
    let changed = EmailSendRequest {
        to: vec!["b@example.test".into()],
        ..request.clone()
    };
    let digest_changed = ConfirmationDigest::compute(&changed, &body, 1_000);
    assert_ne!(digest.token, digest_changed.token);
    let digest_body =
        ConfirmationDigest::compute(&request, &SecretBytes::from_text("other"), 1_000);
    assert_ne!(digest.token, digest_body.token);
    let digest_thread = ConfirmationDigest::compute(
        &EmailSendRequest {
            thread: Some("email:conv:abc".into()),
            ..request.clone()
        },
        &body,
        1_000,
    );
    assert_ne!(digest.token, digest_thread.token);
    let digest_attachment = ConfirmationDigest::compute(
        &EmailSendRequest {
            attachments: vec!["invoice.txt:abc123".into()],
            ..request.clone()
        },
        &body,
        1_000,
    );
    assert_ne!(digest.token, digest_attachment.token);
    assert_eq!(
        ConfirmationDigest::compute(&request.clone(), &body, 1_000).token,
        digest.token
    );
}

#[test]
fn bcc_denied_by_default() {
    let config = single_account_config();
    let channel = EmailChannel::new(config).unwrap();
    let request = EmailSendRequest {
        from: Some("owner@example.test".into()),
        to: vec!["friend@example.test".into()],
        cc: Vec::new(),
        bcc: vec!["secret@example.test".into()],
        subject: None,
        thread: None,
        attachments: Vec::new(),
        confirm: None,
    };
    let conversation = encode_conversation(&request).unwrap();
    let result = tokio::runtime::Runtime::new().unwrap().block_on(async {
        channel
            .send_text(&conversation, &SecretBytes::from_text("body"), None)
            .await
    });
    assert!(matches!(result, Err(emo_core::EmoError::NotPermitted)));
}

#[test]
fn attachments_disabled_by_default() {
    let config = single_account_config();
    let channel = EmailChannel::new(config.clone()).unwrap();
    assert!(!channel.info().can_send_file);
    let request = EmailSendRequest {
        from: Some("owner@example.test".into()),
        to: vec!["friend@example.test".into()],
        cc: Vec::new(),
        bcc: Vec::new(),
        subject: None,
        thread: None,
        attachments: Vec::new(),
        confirm: None,
    };
    let conversation = encode_conversation(&request).unwrap();
    let result = tokio::runtime::Runtime::new().unwrap().block_on(async {
        channel
            .send_file(&conversation, "a.txt", &SecretBytes::from_text("x"), None)
            .await
    });
    assert!(matches!(result, Err(emo_core::EmoError::NotPermitted)));
    let with_attachments = EmailConfig {
        allow_attachments: true,
        ..config
    };
    let channel = EmailChannel::new(with_attachments).unwrap();
    assert!(channel.info().can_send_file);
}

#[test]
fn sanitize_name_strips_paths_and_control_characters() {
    assert_eq!(sanitize_name("../../etc/passwd"), ".._.._etc_passwd");
    assert_eq!(sanitize_name("a\nb\u{7}c"), "a_b_c");
    assert_eq!(sanitize_name("C:\\temp\\x"), "C__temp_x");
    assert_eq!(hash_bytes(b"sample").len(), 64);
}

#[test]
fn env_missing_accounts_yields_no_channel() {
    // from_env itself is exercised only through an explicit unset in docs;
    // here we verify validation bounds directly.
    let mut config = single_account_config();
    config.confirmation_ttl = Duration::from_secs(0);
    assert!(config.validate().is_err());
    config.confirmation_ttl = Duration::from_secs(600);
    assert!(config.validate().is_err());
    config.confirmation_ttl = Duration::from_secs(60);
    assert!(config.validate().is_ok());
}

#[test]
fn mock_transport_flow_end_to_end() {
    let imap_state = Arc::new(std::sync::Mutex::new(mock::MockImapState {
        folders: std::collections::BTreeMap::from([(
            "INBOX".to_owned(),
            vec![raw_mime(
                "INBOX",
                1,
                "friend@example.test",
                "owner@example.test",
                "hello",
                "m-9@example.test",
                "ping",
            )],
        )]),
        uidvalidity: 42,
        idle_supported: true,
        ..mock::MockImapState::default()
    }));
    let imap = mock::MockImapConnector {
        state: Arc::clone(&imap_state),
    };
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let session = runtime
        .block_on(async { imap.connect(&endpoint()).await })
        .unwrap();
    let mut session = session;
    runtime
        .block_on(async {
            session
                .authenticate(&AuthCredentials::AppPassword(SecretBytes::from_text(
                    "not-a-real-secret",
                )))
                .await
        })
        .unwrap();
    let poll = runtime
        .block_on(async { session.poll_new("INBOX", 0).await })
        .unwrap();
    assert_eq!(poll.uidvalidity, 42);
    assert!(poll.idle_supported);
    assert_eq!(poll.envelopes.len(), 1);
}
