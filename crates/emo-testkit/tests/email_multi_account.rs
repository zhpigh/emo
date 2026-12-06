//! Multi-account isolation: several internal mailboxes surface as one `email`
//! channel. All sessions are in-memory mocks and sends use server preparation.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use emo_channel_email::transport::mock;
use emo_channel_email::{EmailChannel, EmailConfig};
use emo_core::{Channel, SecretBytes};
use serde_json::json;

fn account(account_id: &str, from: &str, default: bool) -> emo_channel_email::config::EmailAccount {
    emo_channel_email::config::EmailAccount {
        account_id: account_id.into(),
        imap: emo_channel_email::Endpoint {
            host: format!("imap-{account_id}.test"),
            port: 993,
            implicit_tls: true,
        },
        smtp: emo_channel_email::Endpoint {
            host: format!("smtp-{account_id}.test"),
            port: 465,
            implicit_tls: true,
        },
        credentials: emo_channel_email::AuthCredentials::OAuth2(SecretBytes::from_text("t")),
        from: from.into(),
        watched_folders: vec!["INBOX".into()],
        default_identity: default,
        external_recipients: ["colleague@example.test".to_owned()].into_iter().collect(),
    }
}

fn channel(config: EmailConfig) -> (Arc<EmailChannel>, Arc<Mutex<mock::MockSmtpState>>) {
    let state = Arc::new(Mutex::new(mock::MockSmtpState::default()));
    let channel = EmailChannel::with_transports(
        config,
        Arc::new(mock::MockImapConnector::default()),
        Arc::new(mock::MockSmtpConnector {
            state: Arc::clone(&state),
        }),
        Duration::from_millis(1),
    )
    .unwrap();
    (channel, state)
}

fn two_accounts() -> EmailConfig {
    EmailConfig {
        accounts: vec![
            account("acct_a1", "owner@example.test", true),
            account("acct_a2", "work@example.test", false),
        ],
        ..EmailConfig::default()
    }
}

#[test]
fn multiple_accounts_report_exactly_one_channel() {
    let (channel, _) = channel(two_accounts());
    assert_eq!(channel.info().id, "email");
    assert_eq!(channel.info().display_name, "邮件");
}

#[test]
fn explicit_identity_selects_account() {
    let config = two_accounts();
    assert_eq!(
        config
            .resolve_identity(Some("owner@example.test"))
            .unwrap()
            .from,
        "owner@example.test"
    );
    assert_eq!(
        config
            .resolve_identity(Some("work@example.test"))
            .unwrap()
            .from,
        "work@example.test"
    );
    assert!(config.resolve_identity(Some("other@example.test")).is_err());
    assert!(config.resolve_identity(Some("acct_a1")).is_err());
}

#[test]
fn only_a_single_account_is_unambiguous_without_default_flag() {
    let only = account("acct_a1", "owner@example.test", false);
    let config = EmailConfig {
        accounts: vec![only],
        ..EmailConfig::default()
    };
    config.validate().unwrap();
    assert_eq!(config.resolve_identity(None).unwrap().account_id, "acct_a1");
}

#[test]
fn multiple_accounts_without_default_or_with_two_defaults_fail_closed() {
    let no_default = EmailConfig {
        accounts: vec![
            account("acct_a1", "owner@example.test", false),
            account("acct_a2", "work@example.test", false),
        ],
        ..EmailConfig::default()
    };
    no_default.validate().unwrap();
    assert!(no_default.resolve_identity(None).is_err());

    let two_defaults = EmailConfig {
        accounts: vec![
            account("acct_a1", "owner@example.test", true),
            account("acct_a2", "work@example.test", true),
        ],
        ..EmailConfig::default()
    };
    assert!(two_defaults.validate().is_err());
    assert!(two_defaults.resolve_identity(None).is_err());
}

#[test]
fn inbox_alias_identity_does_not_cross_accounts() {
    let mut config = two_accounts();
    config.accounts[0].watched_folders = vec!["inbox".into()];
    config.accounts[1].watched_folders = vec!["InBoX".into()];
    let (channel, _) = channel(config);
    let raw = emo_channel_email::RawEnvelope {
        folder: "INBOX".into(),
        uid: 42,
        raw: SecretBytes::from_text(
            "From: friend@example.test\r\nTo: owner@example.test\r\nSubject: shared UID\r\nMessage-ID: <same@example.test>\r\n\r\nfixture body\r\n",
        ),
    };
    let left = channel.parse_inbound("acct_a1", &raw, 7).unwrap();
    let alias = emo_channel_email::RawEnvelope {
        folder: "iNbOx".into(),
        ..raw
    };
    let right = channel.parse_inbound("acct_a2", &alias, 7).unwrap();
    assert_ne!(left.0.envelope.message_id, right.0.envelope.message_id);
    assert_ne!(
        left.0.envelope.conversation_id,
        right.0.envelope.conversation_id
    );
    assert_eq!(left.1.folder, "INBOX");
    assert_eq!(right.1.folder, "INBOX");
}

#[tokio::test]
async fn send_via_explicit_identity_succeeds() {
    let (channel, smtp) = channel(two_accounts());
    let body = SecretBytes::from_text("body");
    let prepared = channel
        .prepare_email(
            &json!({
                "from": "work@example.test",
                "to": ["colleague@example.test"],
                "subject": "from work"
            }),
            &body,
            None,
        )
        .await
        .unwrap();
    channel
        .approve_email_for_test(&prepared.conversation_id)
        .await
        .unwrap();
    let sent = channel
        .send_email_prepared(&prepared.conversation_id, &body, None)
        .await
        .unwrap();
    assert_eq!(sent.channel, "email");
    assert_eq!(sent.size, 4);
    let wire = String::from_utf8(smtp.lock().unwrap().submissions[0].as_bytes().to_vec()).unwrap();
    assert!(wire.starts_with("From: work@example.test\r\n"));
}

#[tokio::test]
async fn omitted_identity_uses_the_one_marked_default() {
    let (channel, smtp) = channel(two_accounts());
    let body = SecretBytes::from_text("body");
    let prepared = channel
        .prepare_email(
            &json!({ "to": ["colleague@example.test"], "subject": "default" }),
            &body,
            None,
        )
        .await
        .unwrap();
    channel
        .approve_email_for_test(&prepared.conversation_id)
        .await
        .unwrap();
    channel
        .send_email_prepared(&prepared.conversation_id, &body, None)
        .await
        .unwrap();
    let wire = String::from_utf8(smtp.lock().unwrap().submissions[0].as_bytes().to_vec()).unwrap();
    assert!(wire.starts_with("From: owner@example.test\r\n"));
}

#[tokio::test]
async fn omitted_identity_without_default_denies_before_transport() {
    let config = EmailConfig {
        accounts: vec![
            account("acct_a1", "owner@example.test", false),
            account("acct_a2", "work@example.test", false),
        ],
        ..EmailConfig::default()
    };
    let (channel, smtp) = channel(config);
    let result = channel
        .prepare_email(
            &json!({ "to": ["colleague@example.test"], "subject": null }),
            &SecretBytes::from_text("body"),
            None,
        )
        .await;
    assert!(matches!(result, Err(emo_core::EmoError::NotPermitted)));
    assert!(smtp.lock().unwrap().submissions.is_empty());
}

#[tokio::test]
async fn owner_allowlist_does_not_replace_per_send_approval() {
    let mut config = two_accounts();
    config.accounts[0]
        .external_recipients
        .insert("stranger@example.test".into());
    config.accounts[1]
        .external_recipients
        .insert("colleague@example.test".into());
    let (channel, smtp) = channel(config);
    let body = SecretBytes::from_text("body");
    let prepared = channel
        .prepare_email(
            &json!({
                "from": "owner@example.test",
                "to": ["stranger@example.test"],
                "subject": null
            }),
            &body,
            None,
        )
        .await
        .unwrap();
    assert!(matches!(
        channel
            .send_email_prepared(&prepared.conversation_id, &body, None)
            .await,
        Err(emo_core::EmoError::HumanApprovalUnavailable)
    ));
    assert!(smtp.lock().unwrap().submissions.is_empty());
    channel
        .approve_email_for_test(&prepared.conversation_id)
        .await
        .unwrap();
    channel
        .send_email_prepared(&prepared.conversation_id, &body, None)
        .await
        .unwrap();
    assert_eq!(smtp.lock().unwrap().submissions.len(), 1);
}
