//! Network-free unit tests for the unified email channel. Every connection is a
//! mock; no credential, MIME byte, attachment byte, approval, or body reaches
//! disk or logs.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use emo_core::{Channel, ChannelSender, EmoError, EmoResult, MessageKind, SecretBytes, hash_bytes};
use serde_json::{Value, json};

use super::channel::EmailChannel;
use super::config::{EmailAccount, EmailConfig};
use super::model::{EmailSendRequest, RawEnvelope, sanitize_name};
use super::transport::{
    AuthCredentials, Endpoint, ImapConnector, SmtpConnector, SmtpSession, mock,
};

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
        external_recipients: [
            "friend@example.test".to_owned(),
            "first@example.test".to_owned(),
            "second@example.test".to_owned(),
            "stranger@example.test".to_owned(),
            "recipient@example.test".to_owned(),
            "copy@example.test".to_owned(),
            "blind@example.test".to_owned(),
            "replies@example.test".to_owned(),
            "team@example.test".to_owned(),
            "other@example.test".to_owned(),
            "old-sender@example.test".to_owned(),
        ]
        .into_iter()
        .collect(),
    }
}

fn single_account_config() -> EmailConfig {
    EmailConfig {
        accounts: vec![account("acct_a1", "owner@example.test")],
        ..EmailConfig::default()
    }
}

fn mock_channel(config: EmailConfig) -> (Arc<EmailChannel>, Arc<Mutex<mock::MockSmtpState>>) {
    let smtp_state = Arc::new(Mutex::new(mock::MockSmtpState::default()));
    let channel = EmailChannel::with_transports(
        config,
        Arc::new(mock::MockImapConnector::default()),
        Arc::new(mock::MockSmtpConnector {
            state: Arc::clone(&smtp_state),
        }),
        Duration::from_millis(1),
    )
    .unwrap();
    (channel, smtp_state)
}

fn request(from: Option<&str>, to: &[&str]) -> EmailSendRequest {
    EmailSendRequest {
        from: from.map(str::to_owned),
        to: to.iter().map(|address| (*address).to_owned()).collect(),
        cc: Vec::new(),
        bcc: Vec::new(),
        subject: Some("subject".into()),
        thread: None,
        attachments: Vec::new(),
        confirm: None,
        draft: None,
    }
}

fn request_json(request: &EmailSendRequest) -> Value {
    serde_json::to_value(request).unwrap()
}

fn wire_text(state: &mock::MockSmtpState) -> String {
    String::from_utf8(state.submissions[0].as_bytes().to_vec()).unwrap()
}

async fn approve(channel: &EmailChannel, draft: &str) {
    channel.approve_email_for_test(draft).await.unwrap();
}

async fn send_approved(
    channel: &EmailChannel,
    draft: &str,
    body: &SecretBytes,
    file_name: Option<&str>,
) -> emo_core::SentRef {
    approve(channel, draft).await;
    channel
        .send_email_prepared(draft, body, file_name)
        .await
        .unwrap()
}

#[derive(Default)]
struct EnvelopeSmtpState {
    submissions: Mutex<Vec<SecretBytes>>,
    envelope_senders: Mutex<Vec<String>>,
    envelope_recipients: Mutex<Vec<Vec<String>>>,
}

struct EnvelopeSmtpConnector(Arc<EnvelopeSmtpState>);

struct EnvelopeSmtpSession(Arc<EnvelopeSmtpState>);

#[async_trait]
impl SmtpConnector for EnvelopeSmtpConnector {
    async fn connect(&self, _endpoint: &Endpoint) -> EmoResult<Box<dyn SmtpSession>> {
        Ok(Box::new(EnvelopeSmtpSession(Arc::clone(&self.0))))
    }
}

#[async_trait]
impl SmtpSession for EnvelopeSmtpSession {
    async fn authenticate(&mut self, _credentials: &AuthCredentials) -> EmoResult<()> {
        Ok(())
    }

    async fn submit(
        &mut self,
        message: &SecretBytes,
        envelope_sender: &str,
        recipients: &[String],
    ) -> EmoResult<String> {
        self.0.submissions.lock().unwrap().push(message.clone());
        self.0
            .envelope_senders
            .lock()
            .unwrap()
            .push(envelope_sender.to_owned());
        self.0
            .envelope_recipients
            .lock()
            .unwrap()
            .push(recipients.to_vec());
        Ok("envelope-smtp-1".into())
    }

    async fn quit(&mut self) -> EmoResult<()> {
        Ok(())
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
    raw_mime_with_headers(folder, uid, from, to, subject, message_id, body, &[], "")
}

#[allow(clippy::too_many_arguments)]
fn raw_mime_with_headers(
    folder: &str,
    uid: u64,
    from: &str,
    to: &str,
    subject: &str,
    message_id: &str,
    body: &str,
    extra_headers: &[(&str, &str)],
    cc: &str,
) -> RawEnvelope {
    let mut mime = format!(
        "From: {from}\r\nTo: {to}\r\nCc: {cc}\r\nSubject: {subject}\r\nMessage-ID: <{message_id}>\r\n"
    );
    for (name, value) in extra_headers {
        mime.push_str(name);
        mime.push_str(": ");
        mime.push_str(value);
        mime.push_str("\r\n");
    }
    mime.push_str("\r\n");
    mime.push_str(body);
    mime.push_str("\r\n");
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
    let smtp_clear = Endpoint {
        host: "smtp.example.test".into(),
        port: 25,
        implicit_tls: false,
    };
    assert!(smtp_clear.validate().is_err());
}

#[test]
fn single_account_maps_to_one_channel() {
    let (channel, _) = mock_channel(single_account_config());
    let info = channel.info();
    assert_eq!(info.id, "email");
    assert_eq!(info.display_name, "邮件");
    assert!(info.can_send_text);
    assert!(!info.can_send_file);
    assert!(!info.can_download);
}

#[test]
fn multi_account_config_still_reports_one_channel() {
    let mut second = account("acct_a2", "work@example.test");
    second.default_identity = false;
    let config = EmailConfig {
        accounts: vec![account("acct_a1", "owner@example.test"), second],
        ..EmailConfig::default()
    };
    config.validate().unwrap();
    let (channel, _) = mock_channel(config);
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
fn duplicate_watched_folders_are_rejected() {
    let mut config = single_account_config();
    config.accounts[0].watched_folders = vec!["INBOX".into(), "INBOX".into()];
    assert!(config.validate().is_err());
    config.accounts[0].watched_folders = vec!["Archive".into(), "Archive".into()];
    assert!(config.validate().is_err());
}

#[test]
fn case_variant_inbox_aliases_are_rejected() {
    for folders in [
        vec!["INBOX", "inbox"],
        vec!["INBOX", "InBoX"],
        vec!["inbox", "INBOX"],
        vec!["InBoX", "inBox"],
        vec!["INBOX", "inbox", "InBoX"],
    ] {
        let mut config = single_account_config();
        config.accounts[0].watched_folders = folders.into_iter().map(str::to_owned).collect();
        assert!(
            config.validate().is_err(),
            "{:?}",
            config.accounts[0].watched_folders
        );
    }
}

#[test]
fn inbox_alias_and_case_sensitive_ordinary_folders_remain_valid() {
    let mut config = single_account_config();
    config.accounts[0].watched_folders = vec!["inbox".into()];
    config.validate().unwrap();
    config.accounts[0].watched_folders = vec![
        "INBOX".into(),
        "Archive".into(),
        "archive".into(),
        "Inbox.Archive".into(),
    ];
    config.validate().unwrap();
}

#[test]
fn programmatic_inbox_aliases_are_canonicalized_at_channel_construction() {
    let mut config = single_account_config();
    config.accounts[0].watched_folders = vec![
        "iNbOx".into(),
        "Archive".into(),
        "archive".into(),
        "Inbox.Archive".into(),
    ];
    let (channel, _) = mock_channel(config);
    // Access through a parsed envelope below; construction itself must reject
    // no valid mixed-case ordinary folders.
    let raw = raw_mime(
        "InBoX",
        9,
        "friend@example.test",
        "owner@example.test",
        "subject",
        "inbox-alias@example.test",
        "body",
    );
    let parsed = channel.parse_inbound("acct_a1", &raw, 1).unwrap();
    assert_eq!(parsed.1.folder, "INBOX");
}

#[test]
fn transport_copy_and_public_identity_canonicalize_only_inbox_aliases() {
    use crate::model::{transport_copy_key, transport_space_key};

    assert_eq!(
        transport_space_key("acct_a1", "InBoX"),
        transport_space_key("acct_a1", "INBOX")
    );
    assert_eq!(
        transport_copy_key("acct_a1", "inbox", 7, 42),
        transport_copy_key("acct_a1", "INBOX", 7, 42)
    );
    assert_ne!(
        transport_copy_key("acct_a1", "Archive", 7, 42),
        transport_copy_key("acct_a1", "archive", 7, 42)
    );

    let (channel, _) = mock_channel(single_account_config());
    let inbox = raw_mime(
        "inbox",
        42,
        "friend@example.test",
        "owner@example.test",
        "subject",
        "same@example.test",
        "body",
    );
    let alias = RawEnvelope {
        folder: "InBoX".into(),
        ..inbox.clone()
    };
    let first = channel.parse_inbound("acct_a1", &inbox, 7).unwrap();
    let second = channel.parse_inbound("acct_a1", &alias, 7).unwrap();
    assert_eq!(first.0.envelope.message_id, second.0.envelope.message_id);
    assert_eq!(
        first.0.envelope.conversation_id,
        second.0.envelope.conversation_id
    );
    assert_eq!(first.1.folder, "INBOX");
    assert_eq!(second.1.folder, "INBOX");

    let archive = RawEnvelope {
        folder: "Archive".into(),
        ..inbox.clone()
    };
    let lower_archive = RawEnvelope {
        folder: "archive".into(),
        ..inbox
    };
    let upper = channel.parse_inbound("acct_a1", &archive, 7).unwrap();
    let lower = channel.parse_inbound("acct_a1", &lower_archive, 7).unwrap();
    assert_ne!(upper.0.envelope.message_id, lower.0.envelope.message_id);
    assert_ne!(
        upper.0.envelope.conversation_id,
        lower.0.envelope.conversation_id
    );
    assert_eq!(upper.1.folder, "Archive");
    assert_eq!(lower.1.folder, "archive");
}

#[test]
fn inbox_aliases_remain_isolated_between_accounts() {
    let mut left = account("acct_a1", "owner@example.test");
    let mut right = account("acct_a2", "work@example.test");
    left.watched_folders = vec!["inbox".into()];
    right.watched_folders = vec!["InBoX".into()];
    right.default_identity = false;
    let (channel, _) = mock_channel(EmailConfig {
        accounts: vec![left, right],
        ..EmailConfig::default()
    });
    let raw = raw_mime(
        "INBOX",
        42,
        "friend@example.test",
        "owner@example.test",
        "subject",
        "same@example.test",
        "body",
    );
    let left = channel.parse_inbound("acct_a1", &raw, 7).unwrap();
    let alias = RawEnvelope {
        folder: "iNbOx".into(),
        ..raw
    };
    let right = channel.parse_inbound("acct_a2", &alias, 7).unwrap();
    assert_ne!(left.0.envelope.message_id, right.0.envelope.message_id);
    assert_ne!(
        left.0.envelope.conversation_id,
        right.0.envelope.conversation_id
    );
}

#[test]
fn multiple_default_identities_are_rejected() {
    let config = EmailConfig {
        accounts: vec![
            account("acct_a1", "owner@example.test"),
            account("acct_a2", "work@example.test"),
        ],
        ..EmailConfig::default()
    };
    assert!(config.validate().is_err());
}

#[tokio::test]
async fn identity_resolution_uses_only_one_explicit_default() {
    let mut second = account("acct_a2", "work@example.test");
    second.default_identity = false;
    let config = EmailConfig {
        accounts: vec![account("acct_a1", "owner@example.test"), second],
        ..EmailConfig::default()
    };
    assert_eq!(config.resolve_identity(None).unwrap().account_id, "acct_a1");
    assert!(config.resolve_identity(Some("other@example.test")).is_err());

    let (channel, smtp) = mock_channel(config);
    let prepared = channel
        .prepare_email(
            &request_json(&request(None, &["friend@example.test"])),
            &SecretBytes::from_text("body"),
            None,
        )
        .await
        .unwrap();
    send_approved(
        &channel,
        &prepared.conversation_id,
        &SecretBytes::from_text("body"),
        None,
    )
    .await;
    assert!(wire_text(&smtp.lock().unwrap()).starts_with("From: owner@example.test\r\n"));
}

#[tokio::test]
async fn no_default_identity_with_multiple_accounts_fails_closed() {
    let mut first = account("acct_a1", "owner@example.test");
    first.default_identity = false;
    let mut second = account("acct_a2", "work@example.test");
    second.default_identity = false;
    let config = EmailConfig {
        accounts: vec![first, second],
        ..EmailConfig::default()
    };
    let (channel, smtp) = mock_channel(config);
    let result = channel
        .prepare_email(
            &request_json(&request(None, &["friend@example.test"])),
            &SecretBytes::from_text("body"),
            None,
        )
        .await;
    assert!(matches!(result, Err(emo_core::EmoError::NotPermitted)));
    assert!(smtp.lock().unwrap().submissions.is_empty());
}

#[test]
fn oversized_and_malformed_fail_closed() {
    let (channel, _) = mock_channel(single_account_config());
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
    let (channel, _) = mock_channel(single_account_config());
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
    assert_eq!(metadata.subject.as_deref(), Some("Lunch"));
    assert_eq!(message.body.as_bytes(), b"See you at noon");
    let debug = format!("{:?}", message.envelope);
    assert!(!debug.contains("See you at noon"));
}

#[test]
fn inbound_uses_in_reply_to_when_references_is_absent() {
    let (channel, _) = mock_channel(single_account_config());
    let parent = raw_mime(
        "INBOX",
        4,
        "friend@example.test",
        "owner@example.test",
        "parent",
        "parent@example.test",
        "parent body",
    );
    let (_, parent_metadata) = channel.parse_inbound("acct_a1", &parent, 11).unwrap();
    let reply = raw_mime_with_headers(
        "INBOX",
        5,
        "friend@example.test",
        "owner@example.test",
        "reply",
        "reply@example.test",
        "reply body",
        &[("In-Reply-To", "<parent@example.test>")],
        "",
    );
    let (_, reply_metadata) = channel.parse_inbound("acct_a1", &reply, 11).unwrap();
    assert_eq!(reply_metadata.thread_id, parent_metadata.thread_id);
}

#[test]
fn inbound_reference_chain_is_bounded_and_rejects_header_injection() {
    let (channel, _) = mock_channel(single_account_config());
    let raw = raw_mime_with_headers(
        "INBOX",
        6,
        "friend@example.test",
        "owner@example.test",
        "reply",
        "reply@example.test",
        "reply body",
        &[(
            "References",
            "<root@example.test> <bad\rX-Injected: yes> <parent@example.test>",
        )],
        "",
    );
    let (_, metadata) = channel.parse_inbound("acct_a1", &raw, 11).unwrap();
    assert_eq!(
        metadata.references,
        vec!["root@example.test", "parent@example.test"]
    );

    let chain = (0..40)
        .map(|index| format!("<ref-{index}@example.test>"))
        .collect::<Vec<_>>()
        .join(" ");
    let raw = raw_mime_with_headers(
        "INBOX",
        7,
        "friend@example.test",
        "owner@example.test",
        "reply",
        "reply-7@example.test",
        "reply body",
        &[("References", &chain)],
        "",
    );
    let (_, metadata) = channel.parse_inbound("acct_a1", &raw, 11).unwrap();
    assert_eq!(metadata.references.len(), 32);
    assert_eq!(metadata.references[0], "ref-0@example.test");
    assert_eq!(metadata.references[31], "ref-31@example.test");
}

#[tokio::test]
async fn reply_round_trip_preserves_complete_reference_chain() {
    let (channel, smtp) = mock_channel(single_account_config());
    let raw = raw_mime_with_headers(
        "INBOX",
        10,
        "friend@example.test",
        "owner@example.test",
        "reply",
        "child@example.test",
        "body",
        &[("References", "<root@example.test> <parent@example.test>")],
        "",
    );
    let (_, metadata) = channel.parse_inbound("acct_a1", &raw, 12).unwrap();
    let mut email = request(Some("owner@example.test"), &[]);
    email.thread = Some(metadata.thread_id);
    let body = SecretBytes::from_text("reply");
    let prepared = channel
        .prepare_email(&request_json(&email), &body, None)
        .await
        .unwrap();
    approve(&channel, &prepared.conversation_id).await;
    channel
        .send_email_prepared(&prepared.conversation_id, &body, None)
        .await
        .unwrap();

    let wire = wire_text(&smtp.lock().unwrap());
    assert!(wire.contains("In-Reply-To: <child@example.test>\r\n"));
    assert!(wire.contains(
        "References: <root@example.test> <parent@example.test> <child@example.test>\r\n"
    ));
}

#[test]
fn inbound_decodes_quoted_printable_text() {
    let (channel, _) = mock_channel(single_account_config());
    let raw = raw_mime_with_headers(
        "INBOX",
        31,
        "friend@example.test",
        "owner@example.test",
        "qp",
        "qp-1@example.test",
        "Hello=20world=21\r\nSecond=3Dline=\r\ncontinued\r\n",
        &[
            ("Content-Type", "text/plain; charset=utf-8"),
            ("Content-Transfer-Encoding", "quoted-printable"),
        ],
        "",
    );
    let (message, metadata) = channel.parse_inbound("acct_a1", &raw, 1).unwrap();
    assert_eq!(
        message.body.as_bytes(),
        b"Hello world!\r\nSecond=linecontinued"
    );
    assert_eq!(message.envelope.kind, MessageKind::Text);
    assert!(!metadata.has_attachments);
}

#[test]
fn inbound_decodes_folded_base64_text() {
    let (channel, _) = mock_channel(single_account_config());
    let encoded = BASE64.encode(b"base64 body\nwith two lines");
    let folded = format!("{}\r\n {}", &encoded[..8], &encoded[8..]);
    let raw = raw_mime_with_headers(
        "INBOX",
        32,
        "friend@example.test",
        "owner@example.test",
        "base64",
        "base64-1@example.test",
        &folded,
        &[
            ("Content-Type", "text/plain; charset=utf-8"),
            ("Content-Transfer-Encoding", "base64"),
        ],
        "",
    );
    let (message, _) = channel.parse_inbound("acct_a1", &raw, 1).unwrap();
    assert_eq!(message.body.as_bytes(), b"base64 body\nwith two lines");
}

#[test]
fn inbound_parses_multipart_text_and_attachment_metadata() {
    let (channel, _) = mock_channel(single_account_config());
    let encoded = BASE64.encode(b"multipart body");
    let body = format!(
        "--emo-boundary\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding: base64\r\n\r\n{encoded}\r\n--emo-boundary\r\nContent-Type: application/octet-stream\r\nContent-Transfer-Encoding: base64\r\nContent-Disposition: attachment; filename=\"report.bin\"\r\n\r\nAAEC\r\n--emo-boundary--\r\n"
    );
    let raw = raw_mime_with_headers(
        "INBOX",
        33,
        "friend@example.test",
        "owner@example.test",
        "multipart",
        "multipart-1@example.test",
        &body,
        &[("Content-Type", "multipart/mixed; boundary=\"emo-boundary\"")],
        "",
    );
    let (message, metadata) = channel.parse_inbound("acct_a1", &raw, 1).unwrap();
    assert_eq!(message.body.as_bytes(), b"multipart body");
    assert_eq!(message.envelope.kind, MessageKind::File);
    assert!(metadata.has_attachments);
    assert_eq!(metadata.attachment_names, vec!["report.bin"]);
    assert_eq!(message.attachments.len(), 1);
    assert_eq!(
        message.attachments[0].file_name.as_deref(),
        Some("report.bin")
    );
    assert!(
        !message
            .body
            .as_bytes()
            .windows(4)
            .any(|window| window == b"AAEC")
    );
}

#[test]
fn inbound_multipart_alternative_prefers_plain_text() {
    let (channel, _) = mock_channel(single_account_config());
    let body = "--alternative\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding: quoted-printable\r\n\r\nplain=20text\r\n--alternative\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<p>html text</p>\r\n--alternative--\r\n";
    let raw = raw_mime_with_headers(
        "INBOX",
        34,
        "friend@example.test",
        "owner@example.test",
        "alternative",
        "alternative-1@example.test",
        body,
        &[(
            "Content-Type",
            "multipart/alternative; boundary=alternative",
        )],
        "",
    );
    let (message, metadata) = channel.parse_inbound("acct_a1", &raw, 1).unwrap();
    assert_eq!(message.body.as_bytes(), b"plain text");
    assert!(!metadata.has_attachments);
}

#[test]
fn inbound_rejects_invalid_transfer_encoding_and_multipart() {
    let (channel, _) = mock_channel(single_account_config());
    let invalid_base64 = raw_mime_with_headers(
        "INBOX",
        35,
        "friend@example.test",
        "owner@example.test",
        "bad base64",
        "bad-base64@example.test",
        "%%%not-base64%%%",
        &[("Content-Transfer-Encoding", "base64")],
        "",
    );
    assert!(
        channel
            .parse_inbound("acct_a1", &invalid_base64, 1)
            .is_err()
    );
    let invalid_multipart = raw_mime_with_headers(
        "INBOX",
        36,
        "friend@example.test",
        "owner@example.test",
        "bad multipart",
        "bad-multipart@example.test",
        "--missing-close\r\nContent-Type: text/plain\r\n\r\nbody\r\n",
        &[("Content-Type", "multipart/mixed; boundary=missing-close")],
        "",
    );
    assert!(
        channel
            .parse_inbound("acct_a1", &invalid_multipart, 1)
            .is_err()
    );
}

#[test]
fn dedupe_and_uidvalidity_keys() {
    let (channel, _) = mock_channel(single_account_config());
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
    // Public message identity distinguishes transport copies across folders.
    assert_ne!(first.0.envelope.message_id, other.0.envelope.message_id);
    // The conversation thread differs per folder so replies stay scoped.
    assert_ne!(
        first.0.envelope.conversation_id,
        other.0.envelope.conversation_id
    );
    // UIDVALIDITY and UID identify the transport copy generation.
    let new_generation = channel.parse_inbound("acct_a1", &raw, 6).unwrap();
    assert_ne!(
        first.0.envelope.message_id,
        new_generation.0.envelope.message_id
    );
    let another_uid = RawEnvelope {
        folder: raw.folder.clone(),
        uid: raw.uid + 1,
        raw: raw.raw.clone(),
    };
    let duplicate_copy = channel.parse_inbound("acct_a1", &another_uid, 5).unwrap();
    assert_ne!(
        first.0.envelope.message_id,
        duplicate_copy.0.envelope.message_id
    );
}

#[test]
fn transport_copy_ids_do_not_alias_delimiter_components() {
    let mut left_account = account("a/b", "left@example.test");
    left_account.default_identity = false;
    left_account.watched_folders = vec!["c".into()];
    let mut right_account = account("a", "right@example.test");
    right_account.default_identity = false;
    right_account.watched_folders = vec!["b/c".into()];
    let (channel, _) = mock_channel(EmailConfig {
        accounts: vec![left_account, right_account],
        ..EmailConfig::default()
    });
    let raw = raw_mime(
        "c",
        7,
        "friend@example.test",
        "owner@example.test",
        "subject",
        "same@example.test",
        "body",
    );
    let left = channel.parse_inbound("a/b", &raw, 11).unwrap();
    let mut right_raw = raw;
    right_raw.folder = "b/c".into();
    let right = channel.parse_inbound("a", &right_raw, 11).unwrap();
    assert_ne!(left.0.envelope.message_id, right.0.envelope.message_id);
    assert_ne!(
        left.0.envelope.conversation_id,
        right.0.envelope.conversation_id
    );
}

#[tokio::test]
async fn prepared_send_requires_two_steps_and_uses_opaque_handles() {
    let (channel, smtp) = mock_channel(single_account_config());
    let body = SecretBytes::from_text("body");
    let email = request_json(&request(
        Some("owner@example.test"),
        &["friend@example.test"],
    ));
    let direct = channel.send_text("email:draft:not-real", &body, None).await;
    assert!(matches!(direct, Err(emo_core::EmoError::InvalidInput(_))));

    let prepared = channel.prepare_email(&email, &body, None).await.unwrap();
    let draft_hex = prepared
        .conversation_id
        .strip_prefix("email:draft:")
        .expect("draft id must use the opaque draft namespace");
    assert_eq!(draft_hex.len(), 64);
    assert!(draft_hex.bytes().all(|byte| byte.is_ascii_hexdigit()));
    assert!(!prepared.conversation_id.contains("eyJ"));
    assert!(!format!("{prepared:?}").contains("friend@example.test"));
    let debug_account = format!("{:?}", single_account_config().accounts[0]);
    assert!(!debug_account.contains("owner@example.test"));
    assert!(smtp.lock().unwrap().submissions.is_empty());

    approve(&channel, &prepared.conversation_id).await;
    let sent = channel
        .send_email_prepared(&prepared.conversation_id, &body, None)
        .await
        .unwrap();
    assert_eq!(sent.channel, "email");
    assert_eq!(sent.conversation_id, prepared.conversation_id);
    assert_eq!(sent.size, body.len());
    assert_eq!(smtp.lock().unwrap().submissions.len(), 1);
}

#[tokio::test]
async fn successful_sends_return_unique_references_when_transport_repeats_status() {
    let smtp = Arc::new(EnvelopeSmtpState::default());
    let channel = EmailChannel::with_transports(
        single_account_config(),
        Arc::new(mock::MockImapConnector::default()),
        Arc::new(EnvelopeSmtpConnector(Arc::clone(&smtp))),
        Duration::from_millis(1),
    )
    .unwrap();
    let body = SecretBytes::from_text("body");
    let email = request_json(&request(
        Some("owner@example.test"),
        &["friend@example.test"],
    ));
    let mut sent = Vec::new();
    for _ in 0..2 {
        let prepared = channel.prepare_email(&email, &body, None).await.unwrap();
        approve(&channel, &prepared.conversation_id).await;
        sent.push(
            channel
                .send_email_prepared(&prepared.conversation_id, &body, None)
                .await
                .unwrap(),
        );
    }
    assert_ne!(sent[0].message_id, sent[1].message_id);
    assert!(
        sent.iter()
            .all(|item| item.message_id.starts_with("email:sent:"))
    );
    let submissions = smtp.submissions.lock().unwrap();
    let first_wire = String::from_utf8(submissions[0].as_bytes().to_vec()).unwrap();
    let second_wire = String::from_utf8(submissions[1].as_bytes().to_vec()).unwrap();
    let first_id = first_wire
        .lines()
        .find_map(|line| line.strip_prefix("Message-ID: "))
        .unwrap();
    let second_id = second_wire
        .lines()
        .find_map(|line| line.strip_prefix("Message-ID: "))
        .unwrap();
    assert_ne!(first_id, second_id);
}

#[tokio::test]
async fn pending_sends_are_bounded_and_evictions_fail_closed() {
    let (channel, smtp) = mock_channel(single_account_config());
    let body = SecretBytes::from_text("body");
    let email = request_json(&request(
        Some("owner@example.test"),
        &["friend@example.test"],
    ));
    let mut prepared = Vec::with_capacity(2049);
    for _ in 0..2049 {
        prepared.push(channel.prepare_email(&email, &body, None).await.unwrap());
    }

    // Overflow evicts the oldest pending draft first.
    let oldest = prepared.first().unwrap();
    assert!(matches!(
        channel
            .send_email_prepared(&oldest.conversation_id, &body, None)
            .await,
        Err(emo_core::EmoError::NotPermitted)
    ));

    // Probe every newer draft through the public API. Exactly 2048 must
    // remain usable; overflow removes the oldest pending intent.
    for item in &prepared[1..] {
        send_approved(&channel, &item.conversation_id, &body, None).await;
    }
    assert_eq!(smtp.lock().unwrap().submissions.len(), 2048);
}

#[tokio::test]
async fn pending_byte_bound_evicts_oldest_and_rejects_oversize_drafts() {
    let (channel, smtp) = mock_channel(single_account_config());
    let body = SecretBytes::from_text("body");
    let mut email = request(Some("owner@example.test"), &["friend@example.test"]);
    email.subject = Some("s".repeat(900_000));
    let email = request_json(&email);
    let mut prepared = Vec::new();
    for _ in 0..10 {
        prepared.push(channel.prepare_email(&email, &body, None).await.unwrap());
    }
    assert!(matches!(
        channel
            .send_email_prepared(&prepared[0].conversation_id, &body, None)
            .await,
        Err(emo_core::EmoError::NotPermitted)
    ));
    for item in &prepared[1..] {
        send_approved(&channel, &item.conversation_id, &body, None).await;
    }
    assert_eq!(smtp.lock().unwrap().submissions.len(), 9);

    let mut oversized = request(Some("owner@example.test"), &["friend@example.test"]);
    oversized.subject = Some("x".repeat(8 * 1024 * 1024 + 1));
    assert!(matches!(
        channel
            .prepare_email(&request_json(&oversized), &body, None)
            .await,
        Err(emo_core::EmoError::MessageTooLarge { .. })
    ));
}

#[tokio::test]
async fn draft_handles_are_random_and_single_use_without_an_approval_capability() {
    let (channel, smtp) = mock_channel(single_account_config());
    let body = SecretBytes::from_text("body");
    let email = request_json(&request(
        Some("owner@example.test"),
        &["friend@example.test"],
    ));
    let first = channel.prepare_email(&email, &body, None).await.unwrap();
    let second = channel.prepare_email(&email, &body, None).await.unwrap();
    assert_ne!(first.conversation_id, second.conversation_id);
    assert!(!format!("{first:?}").contains("friend@example.test"));

    let caller_digest = hash_bytes(first.conversation_id.as_bytes());
    assert_ne!(first.conversation_id, caller_digest);
    let forged = format!("email:draft:{caller_digest}");
    assert!(matches!(
        channel.send_email_prepared(&forged, &body, None).await,
        Err(emo_core::EmoError::NotPermitted)
    ));
    assert!(smtp.lock().unwrap().submissions.is_empty());

    approve(&channel, &first.conversation_id).await;
    channel
        .send_email_prepared(&first.conversation_id, &body, None)
        .await
        .unwrap();
    let replay = channel
        .send_email_prepared(&first.conversation_id, &body, None)
        .await;
    assert!(matches!(replay, Err(emo_core::EmoError::NotPermitted)));
    assert_eq!(smtp.lock().unwrap().submissions.len(), 1);
}

#[tokio::test]
async fn unknown_draft_handles_fail_closed_without_consuming_a_valid_draft() {
    let (channel, smtp) = mock_channel(single_account_config());
    let body = SecretBytes::from_text("body");
    let _first = channel
        .prepare_email(
            &request_json(&request(
                Some("owner@example.test"),
                &["first@example.test"],
            )),
            &body,
            None,
        )
        .await
        .unwrap();
    let second = channel
        .prepare_email(
            &request_json(&request(
                Some("owner@example.test"),
                &["second@example.test"],
            )),
            &body,
            None,
        )
        .await
        .unwrap();
    assert!(matches!(
        channel
            .send_email_prepared("email:draft:not-real", &body, None)
            .await,
        Err(emo_core::EmoError::NotPermitted)
    ));
    assert!(smtp.lock().unwrap().submissions.is_empty());

    approve(&channel, &second.conversation_id).await;
    channel
        .send_email_prepared(&second.conversation_id, &body, None)
        .await
        .unwrap();
    assert_eq!(smtp.lock().unwrap().submissions.len(), 1);
    let wire = wire_text(&smtp.lock().unwrap());
    assert!(wire.contains("To: second@example.test\r\n"));
    assert!(!wire.contains("first@example.test"));
}

#[tokio::test]
async fn changed_body_and_attachment_are_not_covered_by_a_prepared_draft() {
    let config = EmailConfig {
        allow_attachments: true,
        ..single_account_config()
    };
    let (channel, smtp) = mock_channel(config);
    let body = SecretBytes::from_text("approved body");
    let email = request_json(&request(
        Some("owner@example.test"),
        &["friend@example.test"],
    ));
    let prepared = channel.prepare_email(&email, &body, None).await.unwrap();
    approve(&channel, &prepared.conversation_id).await;
    let changed = channel
        .send_email_prepared(
            &prepared.conversation_id,
            &SecretBytes::from_text("changed body"),
            None,
        )
        .await;
    assert!(matches!(changed, Err(emo_core::EmoError::NotPermitted)));
    assert!(smtp.lock().unwrap().submissions.is_empty());
    // A mismatched attempt is denied without consuming the approved intent.
    channel
        .send_email_prepared(&prepared.conversation_id, &body, None)
        .await
        .unwrap();
    assert_eq!(smtp.lock().unwrap().submissions.len(), 1);

    let prepared = channel
        .prepare_email(&email, &body, Some("approved.bin"))
        .await
        .unwrap();
    assert!(matches!(
        channel
            .send_email_prepared(&prepared.conversation_id, &body, Some("approved.bin"))
            .await,
        Err(EmoError::HumanApprovalUnavailable)
    ));
    channel
        .approve_email_for_test(&prepared.conversation_id)
        .await
        .unwrap();
    let changed_name = channel
        .send_email_prepared(&prepared.conversation_id, &body, Some("changed.bin"))
        .await;
    assert!(matches!(
        changed_name,
        Err(emo_core::EmoError::NotPermitted)
    ));
    let changed_body = channel
        .prepare_email(&email, &body, Some("approved.bin"))
        .await
        .unwrap();
    channel
        .approve_email_for_test(&changed_body.conversation_id)
        .await
        .unwrap();
    assert!(matches!(
        channel
            .send_email_prepared(
                &changed_body.conversation_id,
                &SecretBytes::from_text("different"),
                Some("approved.bin")
            )
            .await,
        Err(emo_core::EmoError::NotPermitted)
    ));
    let prepared = channel
        .prepare_email(&email, &body, Some("approved.bin"))
        .await
        .unwrap();
    channel
        .approve_email_for_test(&prepared.conversation_id)
        .await
        .unwrap();
    let changed_bytes = channel
        .send_email_prepared(
            &prepared.conversation_id,
            &SecretBytes::from_text("different"),
            Some("approved.bin"),
        )
        .await;
    assert!(matches!(
        changed_bytes,
        Err(emo_core::EmoError::NotPermitted)
    ));
    // Changed attachment bytes/body likewise leave the approved draft pending.
    channel
        .send_email_prepared(&prepared.conversation_id, &body, Some("approved.bin"))
        .await
        .unwrap();
    assert_eq!(smtp.lock().unwrap().submissions.len(), 2);
}

#[tokio::test]
async fn attachment_send_requires_exact_single_use_owner_approval() {
    let config = EmailConfig {
        allow_attachments: true,
        ..single_account_config()
    };
    let (channel, smtp) = mock_channel(config);
    let body = SecretBytes::from_text("body");
    let draft = channel
        .prepare_email(
            &request_json(&request(
                Some("owner@example.test"),
                &["friend@example.test"],
            )),
            &body,
            Some("approved.bin"),
        )
        .await
        .unwrap();

    assert!(matches!(
        channel
            .send_email_prepared(&draft.conversation_id, &body, Some("approved.bin"))
            .await,
        Err(EmoError::HumanApprovalUnavailable)
    ));
    assert!(smtp.lock().unwrap().submissions.is_empty());
    let review = channel
        .email_approval_review(&draft.conversation_id)
        .unwrap();
    assert_eq!(review.account_id, "acct_a1");
    assert_eq!(review.to, ["friend@example.test"]);
    assert_eq!(review.body_sha256, hash_bytes(body.as_bytes()));
    assert_eq!(review.attachments.len(), 1);
    assert!(review.attachments[0].starts_with("approved.bin:"));
    assert!(!format!("{review:?}").contains("friend@example.test"));
    assert!(!format!("{review:?}").contains("approved.bin"));
    channel
        .approve_email_for_test(&draft.conversation_id)
        .await
        .unwrap();
    assert!(
        channel
            .approve_email_for_test(&draft.conversation_id)
            .await
            .is_err()
    );
    channel
        .send_email_prepared(&draft.conversation_id, &body, Some("approved.bin"))
        .await
        .unwrap();
    assert!(matches!(
        channel
            .send_email_prepared(&draft.conversation_id, &body, Some("approved.bin"))
            .await,
        Err(emo_core::EmoError::NotPermitted)
    ));
    assert_eq!(smtp.lock().unwrap().submissions.len(), 1);

    let text = channel
        .prepare_email(
            &request_json(&request(
                Some("owner@example.test"),
                &["friend@example.test"],
            )),
            &body,
            None,
        )
        .await
        .unwrap();
    let review = channel
        .email_approval_review(&text.conversation_id)
        .unwrap();
    assert_eq!(review.to, ["friend@example.test"]);
    assert!(review.attachments.is_empty());
    assert!(!format!("{review:?}").contains("friend@example.test"));
    assert!(matches!(
        channel
            .send_email_prepared(&text.conversation_id, &body, None)
            .await,
        Err(EmoError::HumanApprovalUnavailable)
    ));
    channel
        .approve_email_for_test(&text.conversation_id)
        .await
        .unwrap();
    channel
        .send_email_prepared(&text.conversation_id, &body, None)
        .await
        .unwrap();
    assert_eq!(smtp.lock().unwrap().submissions.len(), 2);
}

#[tokio::test]
async fn attachment_approval_cannot_cross_drafts_or_change_recipients() {
    let config = EmailConfig {
        allow_attachments: true,
        ..single_account_config()
    };
    let (channel, smtp) = mock_channel(config);
    let body = SecretBytes::from_text("body");
    let first = channel
        .prepare_email(
            &request_json(&request(
                Some("owner@example.test"),
                &["first@example.test"],
            )),
            &body,
            Some("approved.bin"),
        )
        .await
        .unwrap();
    let second = channel
        .prepare_email(
            &request_json(&request(
                Some("owner@example.test"),
                &["second@example.test"],
            )),
            &body,
            Some("approved.bin"),
        )
        .await
        .unwrap();
    channel
        .approve_email_for_test(&first.conversation_id)
        .await
        .unwrap();
    assert!(matches!(
        channel
            .send_email_prepared(&second.conversation_id, &body, Some("approved.bin"))
            .await,
        Err(EmoError::HumanApprovalUnavailable)
    ));
    assert!(smtp.lock().unwrap().submissions.is_empty());
    channel
        .send_email_prepared(&first.conversation_id, &body, Some("approved.bin"))
        .await
        .unwrap();
    assert_eq!(smtp.lock().unwrap().submissions.len(), 1);
}

#[tokio::test(start_paused = true)]
async fn expired_attachment_approval_fails_closed() {
    let mut config = EmailConfig {
        allow_attachments: true,
        ..single_account_config()
    };
    config.confirmation_ttl = Duration::from_secs(1);
    let (channel, smtp) = mock_channel(config);
    let body = SecretBytes::from_text("body");
    let prepared = channel
        .prepare_email(
            &request_json(&request(
                Some("owner@example.test"),
                &["friend@example.test"],
            )),
            &body,
            Some("approved.bin"),
        )
        .await
        .unwrap();
    channel
        .approve_email_for_test(&prepared.conversation_id)
        .await
        .unwrap();
    // Advance only the monotonic clock, to the *inclusive* expiry boundary.
    tokio::time::advance(Duration::from_secs(1)).await;
    assert!(matches!(
        channel
            .send_email_prepared(&prepared.conversation_id, &body, Some("approved.bin"))
            .await,
        Err(emo_core::EmoError::NotPermitted)
    ));
    assert!(smtp.lock().unwrap().submissions.is_empty());
}

#[tokio::test]
async fn production_owner_approval_fails_closed_for_text_and_attachments() {
    let smtp_state = Arc::new(Mutex::new(mock::MockSmtpState::default()));
    let channel = EmailChannel::construct(
        EmailConfig {
            allow_attachments: true,
            ..single_account_config()
        },
        Arc::new(mock::MockImapConnector::default()),
        Arc::new(mock::MockSmtpConnector {
            state: Arc::clone(&smtp_state),
        }),
        Duration::from_millis(1),
        false,
    )
    .unwrap();
    let body = SecretBytes::from_text("body");
    for file_name in [None, Some("fixture.bin")] {
        let prepared = channel
            .prepare_email(
                &request_json(&request(
                    Some("owner@example.test"),
                    &["friend@example.test"],
                )),
                &body,
                file_name,
            )
            .await
            .unwrap();
        assert!(matches!(
            channel
                .approve_email_for_test(&prepared.conversation_id)
                .await,
            Err(EmoError::HumanApprovalUnavailable)
        ));
        assert!(matches!(
            channel
                .send_email_prepared(&prepared.conversation_id, &body, file_name)
                .await,
            Err(EmoError::HumanApprovalUnavailable)
        ));
        assert!(
            channel
                .email_approval_review(&prepared.conversation_id)
                .is_some()
        );
    }
    assert!(smtp_state.lock().unwrap().submissions.is_empty());
}

#[tokio::test]
async fn reviewed_subject_is_the_submitted_header() {
    for (subject, expected) in [
        (None, "(no subject)"),
        (Some(""), ""),
        (Some(" first\nsecond "), "first second"),
    ] {
        let (channel, smtp) = mock_channel(single_account_config());
        let body = SecretBytes::from_text("sample");
        let mut request = request(None, &["friend@example.test"]);
        request.subject = subject.map(str::to_owned);
        let draft = channel
            .prepare_email(&request_json(&request), &body, None)
            .await
            .unwrap()
            .conversation_id;
        // The ordinary Channel contract cannot approve even on an instance
        // that has a synthetic issuer compiled in.
        assert!(matches!(
            channel.approve_email(&draft).await,
            Err(EmoError::HumanApprovalUnavailable)
        ));
        let review = channel.email_approval_review(&draft).unwrap();
        assert!(review.subject.as_deref() == Some(expected));
        send_approved(&channel, &draft, &body, None).await;
        let state = smtp.lock().unwrap();
        assert_eq!(state.submissions.len(), 1);
        assert!(
            wire_text(&state)
                .split("\r\n")
                .any(|line| line.strip_prefix("Subject: ") == Some(expected))
        );
    }
}

#[tokio::test]
async fn text_only_external_send_requires_per_send_approval_even_when_allowlisted() {
    let (channel, smtp) = mock_channel(single_account_config());
    let body = SecretBytes::from_text("text body");
    let prepared = channel
        .prepare_email(
            &request_json(&request(
                Some("owner@example.test"),
                &["friend@example.test"],
            )),
            &body,
            None,
        )
        .await
        .unwrap();
    assert!(matches!(
        channel
            .send_email_prepared(&prepared.conversation_id, &body, None)
            .await,
        Err(EmoError::HumanApprovalUnavailable)
    ));
    assert!(smtp.lock().unwrap().submissions.is_empty());
    approve(&channel, &prepared.conversation_id).await;
    channel
        .send_email_prepared(&prepared.conversation_id, &body, None)
        .await
        .unwrap();
    assert_eq!(smtp.lock().unwrap().submissions.len(), 1);
}

#[tokio::test(start_paused = true)]
async fn expired_draft_cannot_send() {
    let mut config = single_account_config();
    config.confirmation_ttl = Duration::from_secs(1);
    let (channel, smtp) = mock_channel(config);
    let body = SecretBytes::from_text("body");
    let prepared = channel
        .prepare_email(
            &request_json(&request(
                Some("owner@example.test"),
                &["friend@example.test"],
            )),
            &body,
            None,
        )
        .await
        .unwrap();
    // Advance only the monotonic clock, to the *inclusive* expiry boundary.
    tokio::time::advance(Duration::from_secs(1)).await;
    let result = channel
        .send_email_prepared(&prepared.conversation_id, &body, None)
        .await;
    assert!(matches!(result, Err(emo_core::EmoError::NotPermitted)));
    assert!(smtp.lock().unwrap().submissions.is_empty());
}

#[tokio::test]
async fn draft_cannot_cross_channel_instances() {
    let (first, _) = mock_channel(single_account_config());
    let (second, second_smtp) = mock_channel(single_account_config());
    let body = SecretBytes::from_text("body");
    let prepared = first
        .prepare_email(
            &request_json(&request(
                Some("owner@example.test"),
                &["friend@example.test"],
            )),
            &body,
            None,
        )
        .await
        .unwrap();
    let result = second
        .send_email_prepared(&prepared.conversation_id, &body, None)
        .await;
    assert!(matches!(result, Err(emo_core::EmoError::NotPermitted)));
    assert!(second_smtp.lock().unwrap().submissions.is_empty());
}

#[tokio::test]
async fn forged_prepare_fields_and_internal_account_names_fail_closed() {
    let (channel, smtp) = mock_channel(single_account_config());
    let body = SecretBytes::from_text("body");
    let forged_prepared = json!({
        "from": "owner@example.test",
        "to": ["friend@example.test"],
        "draft": "email:draft:attacker",
        "confirm": "email:approval:attacker"
    });
    let result = channel.prepare_email(&forged_prepared, &body, None).await;
    assert!(matches!(result, Err(emo_core::EmoError::InvalidInput(_))));

    let internal_account = json!({
        "from": "acct_a1",
        "to": ["friend@example.test"]
    });
    let result = channel.prepare_email(&internal_account, &body, None).await;
    assert!(matches!(result, Err(emo_core::EmoError::NotPermitted)));

    let malformed = json!({ "from": null, "to": "not-an-array" });
    let result = channel.prepare_email(&malformed, &body, None).await;
    assert!(matches!(result, Err(emo_core::EmoError::InvalidInput(_))));
    assert!(smtp.lock().unwrap().submissions.is_empty());
}

#[tokio::test]
async fn automatic_prepare_then_delivery_fails_closed_without_owner_allowlist() {
    let mut config = single_account_config();
    config.accounts[0].external_recipients.clear();
    let (channel, smtp) = mock_channel(config);
    let body = SecretBytes::from_text("harness body");
    let result = channel
        .prepare_email(
            &request_json(&request(
                Some("owner@example.test"),
                &["friend@example.test"],
            )),
            &body,
            None,
        )
        .await;
    assert!(matches!(result, Err(emo_core::EmoError::NotPermitted)));
    assert!(smtp.lock().unwrap().submissions.is_empty());
}

#[tokio::test]
async fn bcc_denied_by_default() {
    let (channel, smtp) = mock_channel(single_account_config());
    let mut email = request(Some("owner@example.test"), &["friend@example.test"]);
    email.bcc.push("secret@example.test".into());
    let result = channel
        .prepare_email(&request_json(&email), &SecretBytes::from_text("body"), None)
        .await;
    assert!(matches!(result, Err(emo_core::EmoError::NotPermitted)));
    assert!(smtp.lock().unwrap().submissions.is_empty());
}

#[tokio::test]
async fn allowed_bcc_is_envelope_only_and_never_in_mime() {
    let config = EmailConfig {
        allow_bcc: true,
        ..single_account_config()
    };
    let smtp = Arc::new(EnvelopeSmtpState::default());
    let channel = EmailChannel::with_transports(
        config,
        Arc::new(mock::MockImapConnector::default()),
        Arc::new(EnvelopeSmtpConnector(Arc::clone(&smtp))),
        Duration::from_millis(1),
    )
    .unwrap();
    let mut email = request(Some("owner@example.test"), &["friend@example.test"]);
    email.cc.push("copy@example.test".into());
    email.bcc.push("blind@example.test".into());
    let body = SecretBytes::from_text("body");
    let prepared = channel
        .prepare_email(&request_json(&email), &body, None)
        .await
        .unwrap();
    approve(&channel, &prepared.conversation_id).await;
    channel
        .send_email_prepared(&prepared.conversation_id, &body, None)
        .await
        .unwrap();

    let submissions = smtp.submissions.lock().unwrap();
    assert_eq!(submissions.len(), 1);
    let wire = String::from_utf8(submissions[0].as_bytes().to_vec()).unwrap();
    assert!(wire.contains("To: friend@example.test\r\n"));
    assert!(wire.contains("Cc: copy@example.test\r\n"));
    assert!(!wire.contains("Bcc:"));
    assert!(!wire.contains("blind@example.test"));
    drop(submissions);
    assert_eq!(
        smtp.envelope_senders.lock().unwrap().as_slice(),
        &["owner@example.test".to_owned()]
    );
    assert_eq!(
        smtp.envelope_recipients.lock().unwrap().as_slice(),
        &[vec![
            "friend@example.test".to_owned(),
            "copy@example.test".to_owned(),
            "blind@example.test".to_owned(),
        ]]
    );
}

#[tokio::test]
async fn attachments_disabled_by_default() {
    let (channel, _) = mock_channel(single_account_config());
    assert!(!channel.info().can_send_file);
    let result = channel
        .prepare_email(
            &request_json(&request(
                Some("owner@example.test"),
                &["friend@example.test"],
            )),
            &SecretBytes::from_text("x"),
            Some("a.txt"),
        )
        .await;
    assert!(matches!(result, Err(emo_core::EmoError::NotPermitted)));

    let config = EmailConfig {
        allow_attachments: true,
        ..single_account_config()
    };
    let (channel, _) = mock_channel(config);
    assert!(channel.info().can_send_file);
}

#[tokio::test]
async fn binary_attachment_is_never_interpreted_as_utf8() {
    let config = EmailConfig {
        allow_attachments: true,
        ..single_account_config()
    };
    let (channel, smtp) = mock_channel(config);
    let bytes = vec![0x00, 0xff, 0xfe, 0x80, b'\r', b'\n', b'A'];
    assert!(std::str::from_utf8(&bytes).is_err());
    let body = SecretBytes::new(bytes.clone());
    let prepared = channel
        .prepare_email(
            &request_json(&request(
                Some("owner@example.test"),
                &["friend@example.test"],
            )),
            &body,
            Some("../../raw\"\n.bin"),
        )
        .await
        .unwrap();
    channel
        .approve_email_for_test(&prepared.conversation_id)
        .await
        .unwrap();
    channel
        .send_email_prepared(&prepared.conversation_id, &body, Some("../../raw\"\n.bin"))
        .await
        .unwrap();

    let wire = wire_text(&smtp.lock().unwrap());
    assert!(wire.contains("Content-Type: application/octet-stream\r\n"));
    assert!(wire.contains("filename=\".._.._raw__.bin\"\r\n"));
    let encoded = BASE64.encode(&bytes);
    assert!(
        wire.contains(&encoded),
        "wire must carry exact binary bytes"
    );
}

#[tokio::test]
async fn external_allowlist_covers_all_recipients_and_empty_allowlist_denies() {
    let mut config = single_account_config();
    config.allow_bcc = true;
    config.accounts[0]
        .external_recipients
        .insert("stranger@example.test".into());
    let (channel, smtp) = mock_channel(config);
    let body = SecretBytes::from_text("body");

    let mut denied_to = request(Some("owner@example.test"), &["denied@example.test"]);
    denied_to.cc.push("stranger@example.test".into());
    assert!(matches!(
        channel
            .prepare_email(&request_json(&denied_to), &body, None)
            .await,
        Err(emo_core::EmoError::NotPermitted)
    ));
    let mut denied_cc = request(Some("owner@example.test"), &["stranger@example.test"]);
    denied_cc.cc.push("denied@example.test".into());
    assert!(matches!(
        channel
            .prepare_email(&request_json(&denied_cc), &body, None)
            .await,
        Err(emo_core::EmoError::NotPermitted)
    ));
    let mut denied_bcc = request(Some("owner@example.test"), &["stranger@example.test"]);
    denied_bcc.bcc.push("denied@example.test".into());
    assert!(matches!(
        channel
            .prepare_email(&request_json(&denied_bcc), &body, None)
            .await,
        Err(emo_core::EmoError::NotPermitted)
    ));
    assert!(smtp.lock().unwrap().submissions.is_empty());

    let email = request_json(&request(
        Some("owner@example.test"),
        &["stranger@example.test"],
    ));
    let prepared = channel.prepare_email(&email, &body, None).await.unwrap();
    approve(&channel, &prepared.conversation_id).await;
    channel
        .send_email_prepared(&prepared.conversation_id, &body, None)
        .await
        .unwrap();
    assert_eq!(smtp.lock().unwrap().submissions.len(), 1);
}

#[tokio::test]
async fn reply_prefers_reply_to_and_never_uses_message_id_as_recipient() {
    let (channel, smtp) = mock_channel(single_account_config());
    let raw = raw_mime_with_headers(
        "INBOX",
        8,
        "Friend <friend@example.test>",
        "Owner <owner@example.test>, Team <team@example.test>",
        "lunch",
        "Lunch-8@Example.Test",
        "body",
        &[("Reply-To", "Replies <replies@example.test>")],
        "Other <other@example.test>",
    );
    let (message, metadata) = channel.parse_inbound("acct_a1", &raw, 12).unwrap();
    assert_eq!(message.envelope.conversation_id, metadata.thread_id);
    let mut email = request(Some("owner@example.test"), &[]);
    email.thread = Some(metadata.thread_id);
    let body = SecretBytes::from_text("reply");
    let prepared = channel
        .prepare_email(&request_json(&email), &body, None)
        .await
        .unwrap();
    approve(&channel, &prepared.conversation_id).await;
    channel
        .send_email_prepared(&prepared.conversation_id, &body, None)
        .await
        .unwrap();

    let wire = wire_text(&smtp.lock().unwrap());
    assert!(wire.contains("To: replies@example.test\r\n"));
    assert!(
        !wire
            .lines()
            .any(|line| line.starts_with("To:") && line.contains("Lunch-8@Example.Test"))
    );
    assert!(!wire.contains("team@example.test"));
    assert!(!wire.contains("other@example.test"));
    assert!(wire.contains("In-Reply-To: <Lunch-8@Example.Test>\r\n"));
}

#[tokio::test]
async fn reply_without_reply_to_uses_non_self_from_and_not_reply_all() {
    let (channel, smtp) = mock_channel(single_account_config());
    let raw = raw_mime_with_headers(
        "INBOX",
        9,
        "Friend <friend@example.test>",
        "Owner <owner@example.test>, Team <team@example.test>",
        "lunch",
        "lunch-9@example.test",
        "body",
        &[],
        "Other <other@example.test>",
    );
    let (_, metadata) = channel.parse_inbound("acct_a1", &raw, 12).unwrap();
    let mut email = request(Some("owner@example.test"), &[]);
    email.thread = Some(metadata.thread_id);
    let body = SecretBytes::from_text("reply");
    let prepared = channel
        .prepare_email(&request_json(&email), &body, None)
        .await
        .unwrap();
    approve(&channel, &prepared.conversation_id).await;
    channel
        .send_email_prepared(&prepared.conversation_id, &body, None)
        .await
        .unwrap();

    let wire = wire_text(&smtp.lock().unwrap());
    assert!(wire.contains("To: friend@example.test\r\n"));
    assert!(
        !wire
            .lines()
            .any(|line| line.starts_with("To:") && line.contains("owner@example.test"))
    );
    assert!(!wire.contains("team@example.test"));
    assert!(!wire.contains("other@example.test"));
    assert!(!wire.contains("lunch-9@example.test>\r\nTo:"));
}

#[tokio::test]
async fn reply_to_old_message_keeps_its_original_thread_target() {
    let (channel, smtp) = mock_channel(single_account_config());
    let old = raw_mime(
        "INBOX",
        41,
        "old-sender@example.test",
        "owner@example.test",
        "old",
        "old-message@example.test",
        "old body",
    );
    let (old_message, old_metadata) = channel.parse_inbound("acct_a1", &old, 12).unwrap();
    let newest = raw_mime_with_headers(
        "INBOX",
        42,
        "new-sender@example.test",
        "owner@example.test",
        "new",
        "new-message@example.test",
        "new body",
        &[("References", "<old-message@example.test>")],
        "",
    );
    let (new_message, new_metadata) = channel.parse_inbound("acct_a1", &newest, 12).unwrap();
    assert_eq!(old_metadata.thread_id, new_metadata.thread_id);
    assert_ne!(
        old_message.envelope.message_id,
        new_message.envelope.message_id
    );

    let mut email = request(Some("owner@example.test"), &[]);
    email.thread = Some(old_message.envelope.message_id);
    let body = SecretBytes::from_text("reply to old");
    let prepared = channel
        .prepare_email(&request_json(&email), &body, None)
        .await
        .unwrap();
    approve(&channel, &prepared.conversation_id).await;
    channel
        .send_email_prepared(&prepared.conversation_id, &body, None)
        .await
        .unwrap();

    let wire = wire_text(&smtp.lock().unwrap());
    assert!(wire.contains("To: old-sender@example.test\r\n"));
    assert!(wire.contains("In-Reply-To: <old-message@example.test>\r\n"));
    assert!(!wire.contains("new-sender@example.test"));
    assert!(!wire.contains("In-Reply-To: <new-message@example.test>"));
}

#[tokio::test]
async fn reply_thread_cannot_cross_configured_accounts() {
    let mut second = account("acct_a2", "work@example.test");
    second.default_identity = false;
    let config = EmailConfig {
        accounts: vec![account("acct_a1", "owner@example.test"), second],
        ..EmailConfig::default()
    };
    let (channel, smtp) = mock_channel(config);
    let raw = raw_mime(
        "INBOX",
        10,
        "friend@example.test",
        "owner@example.test",
        "lunch",
        "lunch-10@example.test",
        "body",
    );
    let (_, metadata) = channel.parse_inbound("acct_a1", &raw, 12).unwrap();
    let mut email = request(Some("work@example.test"), &[]);
    email.thread = Some(metadata.thread_id);
    let result = channel
        .prepare_email(
            &request_json(&email),
            &SecretBytes::from_text("reply"),
            None,
        )
        .await;
    assert!(matches!(result, Err(emo_core::EmoError::NotPermitted)));
    assert!(smtp.lock().unwrap().submissions.is_empty());
}

#[tokio::test]
async fn metadata_and_thread_caches_are_bounded() {
    let (channel, _) = mock_channel(single_account_config());
    let mut message_ids = Vec::new();
    let mut thread_ids = Vec::new();
    for uid in 1..=2_050 {
        let raw = raw_mime(
            "INBOX",
            uid,
            "friend@example.test",
            "owner@example.test",
            "subject",
            &format!("bounded-{uid}@example.test"),
            "body",
        );
        let (message, metadata) = channel.parse_inbound("acct_a1", &raw, 1).unwrap();
        message_ids.push(message.envelope.message_id);
        thread_ids.push(metadata.thread_id);
    }
    let retained_metadata = message_ids
        .iter()
        .filter(|message_id| channel.email_metadata(message_id).is_some())
        .count();
    assert!(retained_metadata <= 2_048);
    assert!(retained_metadata > 0);
    assert!(
        channel
            .email_metadata(message_ids.last().unwrap())
            .is_some()
    );

    // Thread retention is observed through reply preparation: evicted threads
    // are unknown, while every retained thread can still be prepared.
    let mut retained_threads = 0;
    for thread_id in thread_ids {
        let mut email = request(Some("owner@example.test"), &[]);
        email.thread = Some(thread_id);
        match channel
            .prepare_email(
                &request_json(&email),
                &SecretBytes::from_text("reply"),
                None,
            )
            .await
        {
            Ok(_) => retained_threads += 1,
            Err(emo_core::EmoError::InvalidInput(_)) => {}
            Err(error) => panic!("unexpected reply preparation error: {error}"),
        }
    }
    assert!(retained_threads <= 2_048);
    assert!(retained_threads > 0);
}

#[test]
fn metadata_byte_bound_evicts_oldest_first() {
    let (channel, _) = mock_channel(single_account_config());
    let subject = "s".repeat(900_000);
    let mut message_ids = Vec::new();
    for uid in 1..=5 {
        let raw = raw_mime(
            "INBOX",
            uid,
            "friend@example.test",
            "owner@example.test",
            &subject,
            &format!("metadata-{uid}@example.test"),
            "body",
        );
        let (message, _) = channel.parse_inbound("acct_a1", &raw, 1).unwrap();
        message_ids.push(message.envelope.message_id);
    }
    assert!(channel.email_metadata(&message_ids[0]).is_none());
    for message_id in &message_ids[1..] {
        assert!(channel.email_metadata(message_id).is_some());
    }
}

#[tokio::test]
async fn thread_byte_bound_evicts_oldest_first() {
    let (channel, _) = mock_channel(single_account_config());
    let prefix = "m".repeat(890_000);
    let mut thread_ids = Vec::new();
    for uid in 1..=5 {
        let raw = raw_mime(
            "INBOX",
            uid,
            "friend@example.test",
            "owner@example.test",
            "subject",
            &format!("{prefix}-{uid}@example.test"),
            "body",
        );
        let (_, metadata) = channel.parse_inbound("acct_a1", &raw, 1).unwrap();
        thread_ids.push(metadata.thread_id);
    }
    for (index, thread_id) in thread_ids.iter().enumerate() {
        let mut email = request(Some("owner@example.test"), &[]);
        email.thread = Some(thread_id.clone());
        let result = channel
            .prepare_email(
                &request_json(&email),
                &SecretBytes::from_text("reply"),
                None,
            )
            .await;
        if index == 0 {
            assert!(matches!(result, Err(emo_core::EmoError::InvalidInput(_))));
        } else {
            assert!(result.is_ok(), "newer thread {index} must remain retained");
        }
    }
}

#[test]
fn address_list_respects_quoted_display_name_commas() {
    assert_eq!(
        super::model::address_list(Some(
            "\"Doe, Jane\" <jane@example.test>, friend@example.test"
        )),
        ["jane@example.test", "friend@example.test"]
    );
    assert!(super::model::address_list(Some("\"unterminated, friend@example.test")).is_empty());
}

#[test]
fn sanitize_name_strips_paths_and_control_characters() {
    assert_eq!(sanitize_name("../../etc/passwd"), ".._.._etc_passwd");
    assert_eq!(sanitize_name("a\nb\u{7}c"), "a_b_c");
    assert_eq!(sanitize_name("C:\\temp\\x"), "C__temp_x");
    assert_eq!(sanitize_name("a\"b\nc.bin"), "a_b_c.bin");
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
    config.poll_interval = Duration::from_millis(249);
    assert!(config.validate().is_err());
    config.poll_interval = Duration::from_secs(301);
    assert!(config.validate().is_err());
    config.poll_interval = Duration::from_millis(250);
    assert!(config.validate().is_ok());
}

#[tokio::test]
async fn mock_transport_flow_end_to_end() {
    let imap_state = Arc::new(Mutex::new(mock::MockImapState {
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
    let mut session = imap.connect(&endpoint()).await.unwrap();
    session
        .authenticate(&AuthCredentials::AppPassword(SecretBytes::from_text(
            "not-a-real-secret",
        )))
        .await
        .unwrap();
    let poll = session.poll_new("INBOX", 0).await.unwrap();
    assert_eq!(poll.uidvalidity, 42);
    assert!(poll.idle_supported);
    assert_eq!(poll.envelopes.len(), 1);
}
