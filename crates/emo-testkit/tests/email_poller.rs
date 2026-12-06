//! Poller fairness, bounded concurrency, prompt shutdown, and reconnect tests.
//! Every IMAP/SMTP implementation below is an in-memory test double.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use emo_channel_email::config::{EmailAccount, EmailConfig};
use emo_channel_email::transport::{
    AuthCredentials, Endpoint, ImapConnector, ImapSession, PollResult, mock,
};
use emo_core::{Channel, EmoError, EmoResult, EventSource, SecretBytes};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    SlowIdle,
    FastPoll,
}

struct Tracker {
    active: AtomicUsize,
    max_active: AtomicUsize,
}

impl Tracker {
    fn new() -> Self {
        Self {
            active: AtomicUsize::new(0),
            max_active: AtomicUsize::new(0),
        }
    }

    fn entered(&self) {
        let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_active.fetch_max(active, Ordering::SeqCst);
    }

    fn left(&self) {
        self.active.fetch_sub(1, Ordering::SeqCst);
    }
}

struct ControlledSession {
    mode: Mode,
    mail: Arc<Mutex<mock::MockImapState>>,
    tracker: Arc<Tracker>,
    slow_idle: Arc<tokio::sync::Notify>,
}

impl Drop for ControlledSession {
    fn drop(&mut self) {
        self.tracker.left();
    }
}

#[async_trait]
impl ImapSession for ControlledSession {
    async fn authenticate(&mut self, _credentials: &AuthCredentials) -> EmoResult<()> {
        Ok(())
    }

    async fn select(&mut self, folder: &str) -> EmoResult<Option<u64>> {
        let mail = self.mail.lock().unwrap();
        if !mail.folders.contains_key(folder) {
            return Ok(None);
        }
        Ok(Some(mail.uidvalidity))
    }

    async fn poll_new(&mut self, folder: &str, since_uid: u64) -> EmoResult<PollResult> {
        let mail = self.mail.lock().unwrap();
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
            idle_supported: self.mode == Mode::SlowIdle,
        })
    }

    async fn fetch_peek(
        &mut self,
        folder: &str,
        uid: u64,
    ) -> EmoResult<emo_channel_email::RawEnvelope> {
        self.mail
            .lock()
            .unwrap()
            .folders
            .get(folder)
            .and_then(|messages| messages.iter().find(|message| message.uid == uid))
            .cloned()
            .ok_or(EmoError::NotFound)
    }

    async fn idle(&mut self, _folder: &str, _timeout: Duration) -> EmoResult<bool> {
        if self.mode == Mode::SlowIdle {
            self.slow_idle.notify_one();
            std::future::pending::<()>().await;
        }
        Ok(false)
    }

    async fn logout(&mut self) -> EmoResult<()> {
        Ok(())
    }
}

struct ControlledConnector {
    fallback: Mode,
    fast_mail: Arc<Mutex<mock::MockImapState>>,
    tracker: Arc<Tracker>,
    slow_idle: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl ImapConnector for ControlledConnector {
    async fn connect(&self, endpoint: &Endpoint) -> EmoResult<Box<dyn ImapSession>> {
        self.tracker.entered();
        let slow = endpoint.host.starts_with("slow");
        let mode = if slow { Mode::SlowIdle } else { self.fallback };
        let mail = if slow {
            Arc::new(Mutex::new(mock::MockImapState {
                folders: std::collections::BTreeMap::from([("INBOX".into(), Vec::new())]),
                uidvalidity: 1,
                ..mock::MockImapState::default()
            }))
        } else {
            Arc::clone(&self.fast_mail)
        };
        Ok(Box::new(ControlledSession {
            mode,
            mail,
            tracker: Arc::clone(&self.tracker),
            slow_idle: Arc::clone(&self.slow_idle),
        }))
    }
}

fn account(account_id: &str, default: bool) -> EmailAccount {
    EmailAccount {
        account_id: account_id.into(),
        imap: Endpoint {
            host: format!("slow-{account_id}.test"),
            port: 993,
            implicit_tls: true,
        },
        smtp: Endpoint {
            host: format!("smtp-{account_id}.test"),
            port: 465,
            implicit_tls: true,
        },
        credentials: AuthCredentials::OAuth2(SecretBytes::from_text("token")),
        from: format!("{account_id}@example.test"),
        watched_folders: vec!["INBOX".into()],
        default_identity: default,
        external_recipients: BTreeSet::new(),
    }
}

fn fast_mail() -> Arc<Mutex<mock::MockImapState>> {
    Arc::new(Mutex::new(mock::MockImapState {
        folders: std::collections::BTreeMap::from([(
            "INBOX".into(),
            vec![emo_channel_email::RawEnvelope {
                folder: "INBOX".into(),
                uid: 1,
                raw: SecretBytes::from_text(
                    "From: friend@example.test\r\nTo: fast@example.test\r\nSubject: fast\r\nMessage-ID: <fast-1@example.test>\r\n\r\nfast body\r\n",
                ),
            }],
        )]),
        uidvalidity: 1,
        idle_supported: false,
        ..mock::MockImapState::default()
    }))
}

#[tokio::test]
async fn deterministic_fetch_failure_is_quarantined_and_later_uids_continue() {
    let raw = |uid: u64| emo_channel_email::RawEnvelope {
        folder: "INBOX".into(),
        uid,
        raw: SecretBytes::from_text(format!(
            "From: friend@example.test\r\nTo: work@example.test\r\nSubject: s{uid}\r\nMessage-ID: <m-{uid}@example.test>\r\n\r\nbody {uid}\r\n"
        )),
    };
    let state = Arc::new(Mutex::new(mock::MockImapState {
        folders: std::collections::BTreeMap::from([("INBOX".into(), vec![raw(1), raw(2), raw(3)])]),
        uidvalidity: 9,
        fetch_failures: BTreeSet::from([2]),
        ..mock::MockImapState::default()
    }));
    let channel = emo_channel_email::EmailChannel::with_transports(
        EmailConfig {
            accounts: vec![account("work", true)],
            poll_interval: Duration::from_millis(250),
            ..EmailConfig::default()
        },
        Arc::new(mock::MockImapConnector {
            state: Arc::clone(&state),
        }),
        Arc::new(mock::MockSmtpConnector::default()),
        Duration::from_millis(1),
    )
    .unwrap();
    channel.connect().await.unwrap();

    let first = tokio::time::timeout(Duration::from_secs(2), channel.next_event())
        .await
        .unwrap()
        .unwrap();
    let third = tokio::time::timeout(Duration::from_secs(2), channel.next_event())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first.body.as_bytes(), b"body 1");
    assert_eq!(third.body.as_bytes(), b"body 3");
    assert!(channel.info().degraded);

    // Let several poll cycles run. The poisoned UID must not be fetched again.
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(state.lock().unwrap().fetch_failure_calls, 1);
    assert!(
        tokio::time::timeout(Duration::from_millis(100), channel.next_event())
            .await
            .is_err()
    );

    state
        .lock()
        .unwrap()
        .folders
        .get_mut("INBOX")
        .unwrap()
        .push(raw(4));
    let fourth = tokio::time::timeout(Duration::from_secs(2), channel.next_event())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(fourth.body.as_bytes(), b"body 4");
    assert_eq!(state.lock().unwrap().fetch_failure_calls, 1);
    channel.shutdown().await;
}

fn controlled_channel(
    config: EmailConfig,
    fallback: Mode,
) -> (
    Arc<emo_channel_email::EmailChannel>,
    Arc<Tracker>,
    Arc<tokio::sync::Notify>,
) {
    let tracker = Arc::new(Tracker::new());
    let slow_idle = Arc::new(tokio::sync::Notify::new());
    let channel = emo_channel_email::EmailChannel::with_transports(
        config,
        Arc::new(ControlledConnector {
            fallback,
            fast_mail: fast_mail(),
            tracker: Arc::clone(&tracker),
            slow_idle: Arc::clone(&slow_idle),
        }),
        Arc::new(mock::MockSmtpConnector::default()),
        Duration::from_millis(1),
    )
    .unwrap();
    (channel, tracker, slow_idle)
}

struct InboxAliasState {
    polls: AtomicUsize,
    folders: Mutex<Vec<String>>,
}

struct InboxAliasSession {
    state: Arc<InboxAliasState>,
}

struct InboxAliasConnector {
    state: Arc<InboxAliasState>,
}

#[async_trait]
impl ImapSession for InboxAliasSession {
    async fn authenticate(&mut self, _credentials: &AuthCredentials) -> EmoResult<()> {
        Ok(())
    }

    async fn select(&mut self, folder: &str) -> EmoResult<Option<u64>> {
        self.state.folders.lock().unwrap().push(folder.to_owned());
        Ok(Some(7))
    }

    async fn poll_new(&mut self, folder: &str, since_uid: u64) -> EmoResult<PollResult> {
        self.state.folders.lock().unwrap().push(folder.to_owned());
        let poll = self.state.polls.fetch_add(1, Ordering::SeqCst);
        let folder = if poll.is_multiple_of(2) {
            "INBOX"
        } else {
            "iNbOx"
        };
        Ok(PollResult {
            uidvalidity: 7,
            envelopes: vec![emo_channel_email::RawEnvelope {
                folder: folder.into(),
                uid: 42,
                raw: SecretBytes::from_text(
                    "From: friend@example.test\r\nTo: owner@example.test\r\nSubject: alias\r\nMessage-ID: <alias@example.test>\r\n\r\nfixture body\r\n",
                ),
            }],
            failed_uids: Vec::new(),
            // Always replay the same copy so only the delivery-dedupe key can
            // suppress it; cursor state alone must not hide a broken key.
            search_cursor: since_uid.max(42),
            backlog_remaining: false,
            idle_supported: false,
        })
    }

    async fn fetch_peek(
        &mut self,
        _folder: &str,
        _uid: u64,
    ) -> EmoResult<emo_channel_email::RawEnvelope> {
        Err(EmoError::NotFound)
    }

    async fn idle(&mut self, _folder: &str, _timeout: Duration) -> EmoResult<bool> {
        Ok(false)
    }

    async fn logout(&mut self) -> EmoResult<()> {
        Ok(())
    }
}

#[async_trait]
impl ImapConnector for InboxAliasConnector {
    async fn connect(&self, _endpoint: &Endpoint) -> EmoResult<Box<dyn ImapSession>> {
        Ok(Box::new(InboxAliasSession {
            state: Arc::clone(&self.state),
        }))
    }
}

#[tokio::test]
async fn inbox_alias_polling_uses_one_canonical_state_and_delivery_identity() {
    let state = Arc::new(InboxAliasState {
        polls: AtomicUsize::new(0),
        folders: Mutex::new(Vec::new()),
    });
    let mut watched = account("alias", true);
    watched.imap.host = "alias-imap.test".into();
    watched.watched_folders = vec!["iNbOx".into()];
    let channel = emo_channel_email::EmailChannel::with_transports(
        EmailConfig {
            accounts: vec![watched],
            poll_interval: Duration::from_millis(250),
            ..EmailConfig::default()
        },
        Arc::new(InboxAliasConnector {
            state: Arc::clone(&state),
        }),
        Arc::new(mock::MockSmtpConnector::default()),
        Duration::from_millis(1),
    )
    .unwrap();
    channel.connect().await.unwrap();

    let first = tokio::time::timeout(Duration::from_secs(2), channel.next_event())
        .await
        .expect("first poll must deliver the INBOX copy")
        .expect("first inbound event");
    assert!(first.envelope.message_id.starts_with("email:msg:"));
    assert!(state.polls.load(Ordering::SeqCst) >= 1);
    assert_eq!(
        tokio::time::timeout(Duration::from_millis(700), channel.next_event())
            .await
            .ok(),
        None
    );
    assert!(state.polls.load(Ordering::SeqCst) >= 2);
    assert!(
        state
            .folders
            .lock()
            .unwrap()
            .iter()
            .all(|folder| folder == "INBOX")
    );
    channel.shutdown().await;
}

#[tokio::test]
async fn one_slow_idle_does_not_block_another_account_and_shutdown_is_prompt() {
    let mut slow = account("slow", true);
    slow.imap.host = "slow-imap.test".into();
    let mut fast = account("fast", false);
    fast.imap.host = "fast-imap.test".into();
    let config = EmailConfig {
        accounts: vec![slow, fast],
        ..EmailConfig::default()
    };
    let (channel, _, slow_idle) = controlled_channel(config, Mode::FastPoll);
    channel.connect().await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), slow_idle.notified())
        .await
        .expect("slow account never entered IDLE");

    let message = tokio::time::timeout(Duration::from_secs(2), channel.next_event())
        .await
        .expect("slow IDLE blocked the other account")
        .expect("fast account ended");
    assert_eq!(message.envelope.source, "email");
    assert_eq!(message.body.as_bytes(), b"fast body");

    let started = Instant::now();
    tokio::time::timeout(Duration::from_secs(3), channel.shutdown())
        .await
        .expect("shutdown waited for a stalled IDLE session");
    assert!(started.elapsed() < Duration::from_secs(3));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_connect_starts_one_poller_and_shutdown_joins_it() {
    let config = EmailConfig {
        accounts: vec![account("acct", true)],
        ..EmailConfig::default()
    };
    let (channel, tracker, _) = controlled_channel(config, Mode::SlowIdle);
    let barrier = Arc::new(tokio::sync::Barrier::new(32));
    let mut connects = Vec::new();
    for _ in 0..32 {
        let channel = Arc::clone(&channel);
        let barrier = Arc::clone(&barrier);
        connects.push(tokio::spawn(async move {
            barrier.wait().await;
            channel.connect().await.unwrap();
        }));
    }
    for connect in connects {
        connect.await.unwrap();
    }
    tokio::time::timeout(Duration::from_secs(2), async {
        while tracker.active.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("poller did not start");
    assert_eq!(
        tracker.active.load(Ordering::SeqCst),
        1,
        "concurrent connect must not start duplicate folder workers"
    );

    tokio::time::timeout(Duration::from_secs(3), channel.shutdown())
        .await
        .expect("shutdown did not join the sole poller");
    assert_eq!(
        tracker.active.load(Ordering::SeqCst),
        0,
        "shutdown left an untracked worker alive"
    );
}

#[tokio::test]
async fn folder_workers_are_bounded_across_accounts() {
    let accounts = (0..6)
        .map(|index| account(&format!("acct_{index}"), index == 0))
        .collect();
    let config = EmailConfig {
        accounts,
        ..EmailConfig::default()
    };
    let (channel, tracker, _) = controlled_channel(config, Mode::SlowIdle);
    channel.connect().await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while tracker.active.load(Ordering::SeqCst) < 4 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("four folder workers did not start");
    assert!(tracker.max_active.load(Ordering::SeqCst) <= 4);
    tokio::time::timeout(Duration::from_secs(3), channel.shutdown())
        .await
        .expect("bounded workers prevented prompt shutdown");
}

struct FailFirstConnector {
    attempts: AtomicUsize,
    mail: Arc<Mutex<mock::MockImapState>>,
}

#[async_trait]
impl ImapConnector for FailFirstConnector {
    async fn connect(&self, _endpoint: &Endpoint) -> EmoResult<Box<dyn ImapSession>> {
        if self.attempts.fetch_add(1, Ordering::SeqCst) == 0 {
            return Err(EmoError::Channel("injected connect failure".into()));
        }
        Ok(Box::new(mock::MockImapSession::new(Arc::clone(&self.mail))))
    }
}

struct IntervalConnector {
    attempts: Arc<Mutex<Vec<Instant>>>,
    mail: Arc<Mutex<mock::MockImapState>>,
}

#[async_trait]
impl ImapConnector for IntervalConnector {
    async fn connect(&self, _endpoint: &Endpoint) -> EmoResult<Box<dyn ImapSession>> {
        self.attempts.lock().unwrap().push(Instant::now());
        Ok(Box::new(mock::MockImapSession::new(Arc::clone(&self.mail))))
    }
}

#[tokio::test]
async fn poller_uses_configured_success_interval() {
    let attempts = Arc::new(Mutex::new(Vec::new()));
    let connector = IntervalConnector {
        attempts: Arc::clone(&attempts),
        mail: Arc::new(Mutex::new(mock::MockImapState {
            folders: std::collections::BTreeMap::from([("INBOX".into(), Vec::new())]),
            uidvalidity: 1,
            idle_supported: false,
            ..mock::MockImapState::default()
        })),
    };
    let channel = emo_channel_email::EmailChannel::with_transports(
        EmailConfig {
            accounts: vec![account("interval", false)],
            poll_interval: Duration::from_millis(250),
            ..EmailConfig::default()
        },
        Arc::new(connector),
        Arc::new(mock::MockSmtpConnector::default()),
        Duration::from_millis(1),
    )
    .unwrap();
    channel.connect().await.unwrap();
    tokio::time::timeout(Duration::from_secs(4), async {
        while attempts.lock().unwrap().len() < 3 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("poller did not perform three polls");
    let elapsed = {
        let attempts = attempts.lock().unwrap();
        attempts[2].duration_since(attempts[0])
    };
    assert!(
        elapsed >= Duration::from_millis(500),
        "successful polls must wait for EMO_EMAIL_POLL_MS rather than the retry backoff"
    );
    channel.shutdown().await;
}

#[tokio::test]
async fn poller_reconnects_after_transport_failure() {
    let connector = FailFirstConnector {
        attempts: AtomicUsize::new(0),
        mail: fast_mail(),
    };
    let attempts = Arc::new(AtomicUsize::new(0));
    // Keep a second handle to the same counter through a tiny connector wrapper.
    struct SharedFailFirst {
        inner: FailFirstConnector,
        attempts: Arc<AtomicUsize>,
    }
    #[async_trait]
    impl ImapConnector for SharedFailFirst {
        async fn connect(&self, endpoint: &Endpoint) -> EmoResult<Box<dyn ImapSession>> {
            self.attempts.fetch_add(1, Ordering::SeqCst);
            self.inner.connect(endpoint).await
        }
    }
    let shared = SharedFailFirst {
        inner: connector,
        attempts: Arc::clone(&attempts),
    };
    let channel = emo_channel_email::EmailChannel::with_transports(
        EmailConfig {
            accounts: vec![account("reconnect", false)],
            ..EmailConfig::default()
        },
        Arc::new(shared),
        Arc::new(mock::MockSmtpConnector::default()),
        Duration::from_millis(1),
    )
    .unwrap();
    channel.connect().await.unwrap();
    let message = tokio::time::timeout(Duration::from_secs(2), channel.next_event())
        .await
        .expect("poller did not reconnect after failure")
        .expect("channel ended");
    assert_eq!(message.body.as_bytes(), b"fast body");
    assert!(attempts.load(Ordering::SeqCst) >= 2);
    channel.shutdown().await;
}

type PollTrace = Arc<Mutex<Vec<Vec<u64>>>>;

struct PagedSession {
    mail: Arc<Mutex<mock::MockImapState>>,
    trace: PollTrace,
    session: usize,
}

#[async_trait]
impl ImapSession for PagedSession {
    async fn authenticate(&mut self, _credentials: &AuthCredentials) -> EmoResult<()> {
        Ok(())
    }

    async fn select(&mut self, folder: &str) -> EmoResult<Option<u64>> {
        let mail = self.mail.lock().unwrap();
        if !mail.folders.contains_key(folder) {
            return Ok(None);
        }
        Ok(Some(mail.uidvalidity))
    }

    async fn poll_new(&mut self, folder: &str, since_uid: u64) -> EmoResult<PollResult> {
        self.trace.lock().unwrap()[self.session].push(since_uid);
        let mail = self.mail.lock().unwrap();
        let messages = &mail.folders[folder];
        let upper = messages.last().map_or(since_uid, |message| message.uid);
        let search_cursor = (since_uid + 256).min(upper).max(since_uid);
        let envelopes = messages
            .iter()
            .filter(|message| message.uid > since_uid && message.uid <= search_cursor)
            .cloned()
            .collect();
        let backlog_remaining = search_cursor < upper;
        Ok(PollResult {
            uidvalidity: mail.uidvalidity,
            envelopes,
            failed_uids: Vec::new(),
            search_cursor,
            backlog_remaining,
            idle_supported: true,
        })
    }

    async fn fetch_peek(
        &mut self,
        folder: &str,
        uid: u64,
    ) -> EmoResult<emo_channel_email::RawEnvelope> {
        self.mail
            .lock()
            .unwrap()
            .folders
            .get(folder)
            .and_then(|messages| messages.iter().find(|message| message.uid == uid))
            .cloned()
            .ok_or(EmoError::NotFound)
    }

    async fn idle(&mut self, _folder: &str, _timeout: Duration) -> EmoResult<bool> {
        Ok(false)
    }

    async fn logout(&mut self) -> EmoResult<()> {
        Ok(())
    }
}

struct PagedConnector {
    mail: Arc<Mutex<mock::MockImapState>>,
    trace: PollTrace,
}

#[async_trait]
impl ImapConnector for PagedConnector {
    async fn connect(&self, _endpoint: &Endpoint) -> EmoResult<Box<dyn ImapSession>> {
        let mut trace = self.trace.lock().unwrap();
        let session = trace.len();
        trace.push(Vec::new());
        Ok(Box::new(PagedSession {
            mail: Arc::clone(&self.mail),
            trace: self.trace.clone(),
            session,
        }))
    }
}

fn paged_channel(
    uids: impl Iterator<Item = u64>,
    interval: Duration,
) -> (Arc<emo_channel_email::EmailChannel>, PollTrace) {
    let messages = uids.map(|uid| emo_channel_email::RawEnvelope {
        folder: "INBOX".into(),
        uid,
        raw: SecretBytes::from_text(format!(
            "From: sender@example.test\r\nTo: owner@example.test\r\nSubject: fixture\r\nMessage-ID: <uid-{uid}@example.test>\r\n\r\nbody-{uid}\r\n"
        )),
    }).collect();
    let mail = Arc::new(Mutex::new(mock::MockImapState {
        folders: std::collections::BTreeMap::from([("INBOX".into(), messages)]),
        uidvalidity: 42,
        idle_supported: true,
        ..mock::MockImapState::default()
    }));
    let trace = PollTrace::default();
    let channel = emo_channel_email::EmailChannel::with_transports(
        EmailConfig {
            accounts: vec![account("paged", true)],
            poll_interval: interval,
            ..EmailConfig::default()
        },
        Arc::new(PagedConnector {
            mail,
            trace: trace.clone(),
        }),
        Arc::new(mock::MockSmtpConnector::default()),
        Duration::from_millis(1),
    )
    .unwrap();
    (channel, trace)
}

#[tokio::test]
async fn more_than_256_new_uids_drain_without_waiting_for_the_next_poll_interval() {
    let (channel, trace) = paged_channel(1..=300, Duration::from_secs(30));
    channel.connect().await.unwrap();

    let mut seen = BTreeSet::new();
    tokio::time::timeout(Duration::from_secs(2), async {
        while seen.len() < 300 {
            let message = channel.next_event().await.expect("channel ended");
            let uid = message
                .body
                .as_bytes()
                .strip_prefix(b"body-")
                .and_then(|bytes| std::str::from_utf8(bytes).ok())
                .and_then(|value| value.trim().parse::<u64>().ok())
                .expect("fixture body uid");
            assert!(seen.insert(uid), "duplicate UID {uid}");
        }
    })
    .await
    .expect("bounded pagination stalled before draining all new UIDs");
    assert_eq!(*trace.lock().unwrap(), [vec![0, 256]]);
    channel.shutdown().await;
}

#[tokio::test]
async fn sparse_windows_yield_at_the_cycle_cap_and_resume_without_rescanning() {
    let (channel, trace) = paged_channel(std::iter::once(4_097), Duration::from_millis(250));
    channel.connect().await.unwrap();
    let message = tokio::time::timeout(Duration::from_secs(2), channel.next_event())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(message.body.as_bytes(), b"body-4097");
    assert_eq!(
        *trace.lock().unwrap(),
        [(0..4_096).step_by(256).collect::<Vec<_>>(), vec![4_096]]
    );
    channel.shutdown().await;
}

struct ResumeAfterFailureSession {
    mail: Arc<Mutex<mock::MockImapState>>,
    trace: PollTrace,
    session: usize,
}

#[async_trait]
impl ImapSession for ResumeAfterFailureSession {
    async fn authenticate(&mut self, _credentials: &AuthCredentials) -> EmoResult<()> {
        Ok(())
    }

    async fn select(&mut self, folder: &str) -> EmoResult<Option<u64>> {
        Ok(self
            .mail
            .lock()
            .unwrap()
            .folders
            .contains_key(folder)
            .then_some(42))
    }

    async fn poll_new(&mut self, folder: &str, since_uid: u64) -> EmoResult<PollResult> {
        self.trace.lock().unwrap()[self.session].push(since_uid);
        if self.session == 0 && since_uid == 42 {
            return Err(EmoError::Channel("injected UID 43 poll failure".into()));
        }
        let mail = self.mail.lock().unwrap();
        let envelope = mail
            .folders
            .get(folder)
            .and_then(|messages| {
                messages
                    .iter()
                    .find(|message| message.uid > since_uid)
                    .cloned()
            })
            .expect("scripted poll must have a new UID");
        Ok(PollResult {
            uidvalidity: 42,
            envelopes: vec![envelope.clone()],
            failed_uids: Vec::new(),
            search_cursor: envelope.uid,
            backlog_remaining: self.session == 0,
            idle_supported: false,
        })
    }

    async fn fetch_peek(
        &mut self,
        folder: &str,
        uid: u64,
    ) -> EmoResult<emo_channel_email::RawEnvelope> {
        self.mail
            .lock()
            .unwrap()
            .folders
            .get(folder)
            .and_then(|messages| messages.iter().find(|message| message.uid == uid))
            .cloned()
            .ok_or(EmoError::NotFound)
    }

    async fn idle(&mut self, _folder: &str, _timeout: Duration) -> EmoResult<bool> {
        Ok(false)
    }

    async fn logout(&mut self) -> EmoResult<()> {
        Ok(())
    }
}

struct ResumeAfterFailureConnector {
    mail: Arc<Mutex<mock::MockImapState>>,
    trace: PollTrace,
}

#[async_trait]
impl ImapConnector for ResumeAfterFailureConnector {
    async fn connect(&self, _endpoint: &Endpoint) -> EmoResult<Box<dyn ImapSession>> {
        let mut trace = self.trace.lock().unwrap();
        let session = trace.len();
        trace.push(Vec::new());
        Ok(Box::new(ResumeAfterFailureSession {
            mail: Arc::clone(&self.mail),
            trace: self.trace.clone(),
            session,
        }))
    }
}

#[tokio::test]
async fn transient_poll_failure_preserves_cursor_and_does_not_replay_delivered_mail() {
    let messages = [42, 43]
        .map(|uid| emo_channel_email::RawEnvelope {
            folder: "INBOX".into(),
            uid,
            raw: SecretBytes::from_text(format!(
                "From: sender@example.test\r\nTo: owner@example.test\r\nSubject: fixture\r\nMessage-ID: <uid-{uid}@example.test>\r\n\r\nbody-{uid}\r\n"
            )),
        })
        .into_iter()
        .collect();
    let trace = PollTrace::default();
    let channel = emo_channel_email::EmailChannel::with_transports(
        EmailConfig {
            accounts: vec![account("resume", true)],
            poll_interval: Duration::from_millis(250),
            ..EmailConfig::default()
        },
        Arc::new(ResumeAfterFailureConnector {
            mail: Arc::new(Mutex::new(mock::MockImapState {
                folders: std::collections::BTreeMap::from([("INBOX".into(), messages)]),
                uidvalidity: 42,
                idle_supported: false,
                ..mock::MockImapState::default()
            })),
            trace: trace.clone(),
        }),
        Arc::new(mock::MockSmtpConnector::default()),
        Duration::from_millis(1),
    )
    .unwrap();
    channel.connect().await.unwrap();
    let first = tokio::time::timeout(Duration::from_secs(2), channel.next_event())
        .await
        .expect("UID 42 was not delivered before the injected failure")
        .unwrap();
    assert_eq!(first.body.as_bytes(), b"body-42");
    let second = tokio::time::timeout(Duration::from_secs(2), channel.next_event())
        .await
        .expect("poller did not resume after the transient failure")
        .unwrap();
    assert_eq!(second.body.as_bytes(), b"body-43");
    assert_eq!(*trace.lock().unwrap(), [vec![0, 42], vec![42]]);
    channel.shutdown().await;
}

struct SustainedFailureSession {
    fail: Arc<std::sync::atomic::AtomicBool>,
}

#[async_trait]
impl ImapSession for SustainedFailureSession {
    async fn authenticate(&mut self, _credentials: &AuthCredentials) -> EmoResult<()> {
        Ok(())
    }

    async fn select(&mut self, _folder: &str) -> EmoResult<Option<u64>> {
        Ok(Some(1))
    }

    async fn poll_new(&mut self, _folder: &str, since_uid: u64) -> EmoResult<PollResult> {
        if self.fail.load(Ordering::SeqCst) {
            return Err(EmoError::Channel("injected sustained poll failure".into()));
        }
        Ok(PollResult {
            uidvalidity: 1,
            envelopes: Vec::new(),
            failed_uids: Vec::new(),
            search_cursor: since_uid,
            backlog_remaining: false,
            idle_supported: false,
        })
    }

    async fn fetch_peek(
        &mut self,
        _folder: &str,
        _uid: u64,
    ) -> EmoResult<emo_channel_email::RawEnvelope> {
        Err(EmoError::NotFound)
    }

    async fn idle(&mut self, _folder: &str, _timeout: Duration) -> EmoResult<bool> {
        Ok(false)
    }

    async fn logout(&mut self) -> EmoResult<()> {
        Ok(())
    }
}

struct SustainedFailureConnector {
    fail: Arc<std::sync::atomic::AtomicBool>,
}

#[async_trait]
impl ImapConnector for SustainedFailureConnector {
    async fn connect(&self, _endpoint: &Endpoint) -> EmoResult<Box<dyn ImapSession>> {
        Ok(Box::new(SustainedFailureSession {
            fail: Arc::clone(&self.fail),
        }))
    }
}

#[tokio::test]
async fn connected_status_degrades_after_sustained_poll_failures() {
    let fail = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let channel = emo_channel_email::EmailChannel::with_transports(
        EmailConfig {
            accounts: vec![account("health", true)],
            poll_interval: Duration::from_millis(250),
            ..EmailConfig::default()
        },
        Arc::new(SustainedFailureConnector {
            fail: Arc::clone(&fail),
        }),
        Arc::new(mock::MockSmtpConnector::default()),
        Duration::from_millis(1),
    )
    .unwrap();
    channel.connect().await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while !channel.info().connected {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("a complete successful poll must mark the channel connected");
    fail.store(true, Ordering::SeqCst);
    tokio::time::timeout(Duration::from_secs(2), async {
        while channel.info().connected {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("three sustained poll failures must degrade connected status");
    channel.shutdown().await;
}
