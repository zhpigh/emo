//! UIDVALIDITY, IDLE fallback, and reconnect behavior through in-memory IMAP
//! sessions. No test opens a socket.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use emo_channel_email::config::{EmailAccount, EmailConfig};
use emo_channel_email::transport::{
    AuthCredentials, Endpoint, ImapConnector, ImapSession, PollResult, mock,
};
use emo_core::{Channel, EmoResult, EventSource, SecretBytes};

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
            default_identity: false,
            external_recipients: BTreeSet::new(),
        }],
        poll_interval: Duration::from_millis(250),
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

struct TransitionState {
    mail: Mutex<mock::MockImapState>,
    since_uid: Mutex<Vec<u64>>,
    mutated: Mutex<bool>,
}

struct TransitionSession {
    state: Arc<TransitionState>,
}

struct TransitionConnector {
    state: Arc<TransitionState>,
}

#[async_trait]
impl ImapSession for TransitionSession {
    async fn authenticate(&mut self, _credentials: &AuthCredentials) -> EmoResult<()> {
        Ok(())
    }

    async fn select(&mut self, folder: &str) -> EmoResult<Option<u64>> {
        let mail = self.state.mail.lock().unwrap();
        if !mail.folders.contains_key(folder) {
            return Ok(None);
        }
        Ok(Some(mail.uidvalidity))
    }

    async fn poll_new(&mut self, folder: &str, since_uid: u64) -> EmoResult<PollResult> {
        self.state.since_uid.lock().unwrap().push(since_uid);
        let mail = self.state.mail.lock().unwrap();
        let envelopes: Vec<_> = mail
            .folders
            .get(folder)
            .map(|messages| {
                messages
                    .iter()
                    .filter(|message| message.uid > since_uid)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        let search_cursor = envelopes
            .iter()
            .map(|envelope| envelope.uid)
            .max()
            .unwrap_or(since_uid);
        Ok(PollResult {
            uidvalidity: mail.uidvalidity,
            envelopes,
            failed_uids: Vec::new(),
            search_cursor,
            backlog_remaining: false,
            idle_supported: mail.idle_supported,
        })
    }

    async fn fetch_peek(
        &mut self,
        folder: &str,
        uid: u64,
    ) -> EmoResult<emo_channel_email::RawEnvelope> {
        self.state
            .mail
            .lock()
            .unwrap()
            .folders
            .get(folder)
            .and_then(|messages| messages.iter().find(|message| message.uid == uid))
            .cloned()
            .ok_or(emo_core::EmoError::NotFound)
    }

    async fn idle(&mut self, _folder: &str, _timeout: Duration) -> EmoResult<bool> {
        {
            let mut mutated = self.state.mutated.lock().unwrap();
            if !*mutated {
                *mutated = true;
                let mut mail = self.state.mail.lock().unwrap();
                mail.uidvalidity = 44;
                mail.folders.insert("INBOX".into(), vec![raw(1), raw(2)]);
            }
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
        Ok(true)
    }

    async fn logout(&mut self) -> EmoResult<()> {
        Ok(())
    }
}

#[async_trait]
impl ImapConnector for TransitionConnector {
    async fn connect(&self, _endpoint: &Endpoint) -> EmoResult<Box<dyn ImapSession>> {
        Ok(Box::new(TransitionSession {
            state: Arc::clone(&self.state),
        }))
    }
}

#[tokio::test]
async fn uidvalidity_change_polls_from_zero_before_using_old_state() {
    let state = Arc::new(TransitionState {
        mail: Mutex::new(mock::MockImapState {
            folders: BTreeMap::from([("INBOX".into(), vec![raw(1)])]),
            uidvalidity: 43,
            idle_supported: true,
            ..mock::MockImapState::default()
        }),
        since_uid: Mutex::new(Vec::new()),
        mutated: Mutex::new(false),
    });
    let channel = emo_channel_email::EmailChannel::with_transports(
        config(),
        Arc::new(TransitionConnector {
            state: Arc::clone(&state),
        }),
        Arc::new(mock::MockSmtpConnector::default()),
        Duration::from_millis(1),
    )
    .unwrap();
    channel.connect().await.unwrap();

    tokio::time::timeout(Duration::from_secs(2), async {
        while state.since_uid.lock().unwrap().len() < 2 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("poller did not observe UIDVALIDITY transition");
    {
        let calls = state.since_uid.lock().unwrap();
        assert_eq!(calls[0], 0, "initial baseline starts at zero");
        assert_eq!(
            calls[1], 0,
            "new UIDVALIDITY must reset before old UID state can be reused"
        );
    }
    channel.shutdown().await;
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
