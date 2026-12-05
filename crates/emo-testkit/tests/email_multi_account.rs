//! Multi-account isolation: several internal mailboxes still surface as one
//! `email` channel, and replies resolve to the configured identity or fail
//! closed. All sessions are in-memory mocks.

use std::collections::BTreeSet;
use std::time::Duration;

use emo_channel_email::{EmailChannel, EmailConfig, confirmation_token, encode_conversation};
use emo_core::{Channel, ChannelSender, SecretBytes};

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
        external_recipients: BTreeSet::new(),
    }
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
    let channel = EmailChannel::new(two_accounts()).unwrap();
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
    // An unknown identity is a permission failure, not a guess.
    assert!(config.resolve_identity(Some("other@example.test")).is_err());
}

#[tokio::test]
async fn send_via_explicit_identity_succeeds() {
    let channel = EmailChannel::new(two_accounts()).unwrap();
    let request = emo_channel_email::EmailSendRequest {
        from: Some("work@example.test".into()),
        to: vec!["colleague@example.test".into()],
        cc: Vec::new(),
        bcc: Vec::new(),
        subject: Some("from work".into()),
        thread: None,
        attachments: Vec::new(),
        confirm: None,
    };
    let confirmed = emo_channel_email::EmailSendRequest {
        confirm: Some(confirmation_token(
            &request,
            &SecretBytes::from_text("body"),
            EmailConfig::default().confirmation_ttl,
        )),
        ..request
    };
    let conversation = encode_conversation(&confirmed).unwrap();
    let sent = channel
        .send_text(&conversation, &SecretBytes::from_text("body"), None)
        .await
        .unwrap();
    assert_eq!(sent.channel, "email");
    assert_eq!(sent.size, 4);
}

#[tokio::test]
async fn omitted_identity_with_multiple_accounts_denies() {
    let channel = EmailChannel::new(two_accounts()).unwrap();
    let request = emo_channel_email::EmailSendRequest {
        from: None,
        to: vec!["colleague@example.test".into()],
        cc: Vec::new(),
        bcc: Vec::new(),
        subject: None,
        thread: None,
        attachments: Vec::new(),
        confirm: None,
    };
    let conversation = encode_conversation(&request).unwrap();
    let result = channel
        .send_text(&conversation, &SecretBytes::from_text("body"), None)
        .await;
    assert!(matches!(result, Err(emo_core::EmoError::NotPermitted)));
}

#[test]
fn external_recipient_allowlist_still_requires_confirmation() {
    // Even allowlisted external recipients require the explicit confirmation
    // digest; the allowlist never silently widens the send surface.
    let mut config = two_accounts();
    config.accounts[0]
        .external_recipients
        .insert("stranger@example.test".into());
    let channel = EmailChannel::new(config.clone()).unwrap();
    let request = emo_channel_email::EmailSendRequest {
        from: Some("owner@example.test".into()),
        to: vec!["stranger@example.test".into()],
        cc: Vec::new(),
        bcc: Vec::new(),
        subject: None,
        thread: None,
        attachments: Vec::new(),
        confirm: None,
    };
    let conversation = encode_conversation(&request).unwrap();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let result = runtime.block_on(async {
        channel
            .send_text(&conversation, &SecretBytes::from_text("body"), None)
            .await
    });
    assert!(matches!(result, Err(emo_core::EmoError::NotPermitted)));
    let _ = Duration::from_millis(1);
}
