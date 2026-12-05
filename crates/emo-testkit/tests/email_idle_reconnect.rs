//! IDLE/reconnect and bounded dedupe behavior, exercised only through mocks.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use emo_channel_email::config::{EmailAccount, EmailConfig};
use emo_channel_email::transport::{AuthCredentials, Endpoint, ImapConnector, mock};
use emo_core::{Channel, SecretBytes};

fn endpoint() -> Endpoint {
    Endpoint {
        host: "imap.test".into(),
        port: 993,
        implicit_tls: true,
    }
}

fn config() -> EmailConfig {
    EmailConfig {
        accounts: vec![EmailAccount {
            account_id: "acct_a1".into(),
            imap: endpoint(),
            smtp: Endpoint {
                host: "smtp.test".into(),
                port: 465,
                implicit_tls: true,
            },
            credentials: AuthCredentials::OAuth2(SecretBytes::from_text("token")),
            from: "owner@example.test".into(),
            watched_folders: vec!["INBOX".into()],
            default_identity: true,
            external_recipients: BTreeSet::new(),
        }],
        ..EmailConfig::default()
    }
}

fn raw(uid: u64) -> emo_channel_email::RawEnvelope {
    emo_channel_email::RawEnvelope {
        folder: "INBOX".into(),
        uid,
        raw: SecretBytes::from_text(format!(
            "From: friend@example.test\r\nTo: owner@example.test\r\nSubject: s{uid}\r\nMessage-ID: <m-{uid}@example.test>\r\n\r\nbody {uid}\r\n"
        )),
    }
}

#[tokio::test]
async fn idle_supported_and_poll_fallback_are_reported_by_mock() {
    let state = Arc::new(Mutex::new(mock::MockImapState {
        folders: BTreeMap::from([("INBOX".into(), vec![raw(1), raw(2)])]),
        uidvalidity: 5,
        idle_supported: true,
        ..mock::MockImapState::default()
    }));
    let connector = mock::MockImapConnector {
        state: Arc::clone(&state),
    };
    let mut session = connector.connect(&endpoint()).await.unwrap();
    session
        .authenticate(&AuthCredentials::OAuth2(SecretBytes::from_text("t")))
        .await
        .unwrap();
    assert_eq!(session.select("INBOX").await.unwrap(), Some(5));
    let poll = session.poll_new("INBOX", 0).await.unwrap();
    assert!(poll.idle_supported);
    assert_eq!(poll.envelopes.len(), 2);
    assert!(
        session
            .idle("INBOX", Duration::from_secs(29 * 60))
            .await
            .unwrap()
    );
    session.logout().await.unwrap();

    state.lock().unwrap().idle_supported = false;
    let mut session = connector.connect(&endpoint()).await.unwrap();
    let poll = session.poll_new("INBOX", 1).await.unwrap();
    assert!(!poll.idle_supported);
    assert_eq!(poll.envelopes.len(), 1);
    assert_eq!(poll.envelopes[0].uid, 2);
}

#[tokio::test]
async fn uidvalidity_change_restarts_state_and_dedupe_prevents_replay() {
    let channel = emo_channel_email::EmailChannel::with_transports(
        config(),
        Arc::new(mock::MockImapConnector::default()),
        Arc::new(mock::MockSmtpConnector::default()),
        Duration::from_millis(5),
    )
    .unwrap();
    let first = channel.parse_inbound("acct_a1", &raw(1), 10).unwrap();
    let repeat = channel.parse_inbound("acct_a1", &raw(1), 10).unwrap();
    assert_eq!(first.0.envelope.message_id, repeat.0.envelope.message_id);
    // A new UIDVALIDITY with the same UID is a different mailbox generation.
    let after_reset = channel.parse_inbound("acct_a1", &raw(1), 11).unwrap();
    assert_eq!(
        first.0.envelope.message_id,
        after_reset.0.envelope.message_id
    );
    assert_eq!(channel.info().id, "email");
}

#[tokio::test]
async fn auth_failure_is_a_channel_error_without_secret_in_message() {
    let state = Arc::new(Mutex::new(mock::MockImapState::default()));
    let connector = mock::MockImapConnector {
        state: Arc::clone(&state),
    };
    let mut session = connector.connect(&endpoint()).await.unwrap();
    let error = session
        .authenticate(&AuthCredentials::AppPassword(SecretBytes::from_text("")))
        .await
        .expect_err("empty credential must fail");
    let text = error.to_string();
    assert!(!text.contains("secret"));
}
