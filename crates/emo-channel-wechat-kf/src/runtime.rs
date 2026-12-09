//! The shared runtime of one WeChat Customer Service connection.
//!
//! The official contract is split in two halves: an encrypted event callback
//! arrives on emo's private Unix ingress, and the actual messages are then
//! pulled from the official API. The callback adapter and the channel adapter
//! are therefore two halves of one connection, and they must share:
//!
//! - the configuration, so both halves verify against the same official
//!   `Token` and `EncodingAESKey`;
//! - the transport, so both halves speak to the same official account and
//!   share the one cached access token; and
//! - the state, so the opaque per-person mapping and the pull cursor are the
//!   same objects whether a message arrives through the pull or a send is
//!   prepared later.
//!
//! Building the two halves separately would silently break the mapping: the
//! callback half would learn a customer's opaque ref while the channel half
//! would not know it, and every send would fail closed. This type makes the
//! sharing explicit and impossible to get wrong.
//!
//! The daemon registers the callback adapter before it builds the channel set,
//! because the private ingress belongs to the daemon's configuration. The
//! runtime handle bridges that ordering: the adapter holds the handle and
//! resolves the parts when a callback arrives, which is only possible after
//! the channel set has been built.

use std::sync::{Arc, Mutex};

use emo_core::EmoResult;

use crate::channel::WeChatKfChannel;
use crate::config::WeChatKfConfig;
use crate::state::KfState;
use crate::transport::{HttpTransport, TransportError, WeChatKfTransport};
use crate::webhook::{WeChatKfRuntimeParts, WeChatKfWebhookAdapter};

/// The connection id used when no webhook profile names one.
pub const DEFAULT_CONNECTION_ID: &str = "kf-main";

/// The shared runtime of one WeChat Customer Service connection.
///
/// The configuration, the transport, and the in-memory state are created once
/// and handed to both halves. The secrets live in the configuration, which is
/// reference-counted rather than cloned, so a secret is never duplicated.
pub struct WeChatKfRuntime {
    /// The webhook connection this runtime serves. The private ingress
    /// routes by it, and the opaque per-person refs are scoped by it.
    connection_id: String,
    parts: Mutex<Option<WeChatKfRuntimeParts>>,
}

impl WeChatKfRuntime {
    /// Build an empty runtime for one connection.
    ///
    /// The daemon creates it before it knows whether the channel is
    /// configured, and the channel factory fills it in.
    pub fn empty(connection_id: impl Into<String>) -> Arc<Self> {
        Arc::new(Self {
            connection_id: connection_id.into(),
            parts: Mutex::new(None),
        })
    }

    /// Build a runtime with the production transport and install its parts.
    /// No network I/O happens here.
    pub fn new(config: WeChatKfConfig, connection_id: &str) -> EmoResult<Arc<Self>> {
        let transport = Arc::new(HttpTransport::new(&config)?);
        Self::with_transport(config, transport, connection_id)
    }

    /// Build a runtime around an injected transport and install its parts.
    /// This is the test seam; it still performs no network I/O and needs no
    /// real credential.
    #[doc(hidden)]
    pub fn with_transport(
        config: WeChatKfConfig,
        transport: Arc<dyn WeChatKfTransport>,
        connection_id: &str,
    ) -> EmoResult<Arc<Self>> {
        let parts = Self::build_parts(config, transport, connection_id)?;
        let runtime = Self::empty(connection_id);
        runtime.install(parts);
        Ok(runtime)
    }

    /// Build the connection's parts from a configuration and a transport.
    ///
    /// The state is created here so the person registry is scoped by the
    /// connection the private ingress routes by.
    pub fn build_parts(
        config: WeChatKfConfig,
        transport: Arc<dyn WeChatKfTransport>,
        connection_id: &str,
    ) -> EmoResult<WeChatKfRuntimeParts> {
        config.validate()?;
        let state = KfState::new(
            crate::identity::registry_secret(config.callback_token().as_bytes()),
            connection_id,
        );
        Ok(WeChatKfRuntimeParts {
            connection_id: connection_id.to_owned(),
            config: Arc::new(config),
            transport,
            state,
        })
    }

    /// The webhook connection this runtime serves.
    pub fn connection_id(&self) -> &str {
        &self.connection_id
    }

    /// Install the connection's parts.
    ///
    /// The daemon calls this once, while it owns the exclusive home lock,
    /// before the private ingress accepts a request.
    pub fn install(&self, parts: WeChatKfRuntimeParts) {
        *self.parts.lock().unwrap() = Some(parts);
    }

    /// The installed parts, if the connection has been built.
    pub fn parts(&self) -> Option<WeChatKfRuntimeParts> {
        self.parts.lock().unwrap().clone()
    }

    /// The channel half. It shares the transport and the state with the
    /// callback adapter.
    pub fn channel(parts: &WeChatKfRuntimeParts) -> EmoResult<Arc<WeChatKfChannel>> {
        WeChatKfChannel::with_shared(
            parts.config.clone(),
            parts.transport.clone(),
            parts.state.clone(),
        )
    }

    /// The callback half. It shares the transport and the state with the
    /// channel.
    pub fn adapter(parts: &WeChatKfRuntimeParts) -> Arc<WeChatKfWebhookAdapter> {
        WeChatKfWebhookAdapter::with_parts(parts.clone())
    }
}

impl std::fmt::Debug for WeChatKfRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WeChatKfRuntime")
            .field("connection_id", &self.connection_id)
            .field("installed", &self.parts.lock().unwrap().is_some())
            .finish()
    }
}

/// The upper bound on the pages one pull consumes.
///
/// The official `sync_msg` response sets `has_more` when more messages are
/// waiting behind `next_cursor`. A single callback that only consumed one
/// page would leave the rest on the platform until the next callback, and
/// whether another callback arrives is not guaranteed — a gap in real-time
/// delivery, which is this channel's whole point. The pull therefore follows
/// `has_more` up to this bound.
///
/// The bound is finite on purpose: a hostile or malfunctioning platform must
/// not be able to hold the callback open forever.
pub const MAX_PULL_PAGES: usize = 10;

/// Perform one official pull and turn the customer messages into events.
///
/// This is the single implementation of the official pull. Both halves of the
/// connection call it, so the counting of human agents' sends and the
/// recording of the customer writes cannot drift apart.
///
/// The pull is incremental. The cursor of the account is remembered in memory,
/// so a repeated callback does not re-deliver old messages, and it advances to
/// the platform's `next_cursor` after a successful page.
///
/// A human agent's send (`origin = 5`) is counted against the official
/// allowance even though it is not forwarded as a message: the customer can
/// see it, so it consumes the same five-message budget.
pub(crate) async fn pull_once(
    transport: &Arc<dyn WeChatKfTransport>,
    state: &Arc<KfState>,
    open_kfid: &str,
    callback_token: &str,
    cursor: Option<&str>,
    connection_id: &str,
) -> Result<Vec<emo_webhook::WebhookEvent>, TransportError> {
    // One pull per customer-service account at a time.
    //
    // The official `sync_msg` endpoint is incremental and the cursor is the
    // only record of where the next pull continues from. Two concurrent
    // pulls of the same account would both read the same cursor and both
    // advance it, so the same batch could be consumed twice — and each
    // consumed message spends the official per-session allowance, so a
    // duplicate consumption spends the customer's allowance twice.
    //
    // The lock is **per `open_kfid`**, so different customer-service accounts
    // pull independently. A global lock would serialise every account's pull
    // against every other one, which is a performance regression.
    //
    // Deadlock: this is the only lock the function holds across an await, and
    // the state locks it takes (`people`, `cursors`, `pull_locks`) are
    // short-lived std mutexes that are always released before the next one is
    // taken. The daemon's other locks are not touched here. The lock order is
    // therefore always `pull lock -> state lock`, never the reverse, so no
    // cycle exists.
    let pull_lock = state.pull_lock(open_kfid);
    let _pull_guard = pull_lock.lock().await;

    let token = transport.access_token().await?;
    let mut events = Vec::new();
    let mut next_cursor = cursor.map(str::to_owned);
    for _ in 0..MAX_PULL_PAGES {
        let page = transport
            .sync_msg(
                token.as_str(),
                next_cursor.as_deref(),
                callback_token,
                open_kfid,
            )
            .await?;
        if let Some(next) = page.next_cursor.as_deref() {
            state.set_cursor(open_kfid, next);
        }
        for message in &page.messages {
            if message.is_from_human_agent()
                && let Some(person_ref) =
                    state.person_for_external(&message.open_kfid, &message.external_userid)
            {
                state.record_sent(&person_ref);
            }
            if let Some(event) = state.to_event(message, connection_id) {
                events.push(event);
            }
        }
        // The official `has_more` says another page is waiting behind
        // `next_cursor`. Without a cursor to continue from, the loop would
        // re-fetch the same page forever, so the pull stops there.
        if !page.has_more {
            break;
        }
        match page.next_cursor.clone() {
            Some(next) if !next.is_empty() => next_cursor = Some(next),
            _ => break,
        }
    }
    // People whose official window has closed are dropped, so the registry
    // really does forget them rather than only refusing to answer them.
    state.expire();
    Ok(events)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::{SendResult, SyncedMessage, SyncedPage, TransportError};
    use async_trait::async_trait;
    use zeroize::Zeroizing;

    /// A transport that serves one fixed page.
    struct FakeTransport {
        pages: std::sync::Mutex<Vec<SyncedPage>>,
    }

    /// A transport that **detects overlapping pulls**.
    ///
    /// It counts how many pulls are inside the transport at the same time
    /// and keeps the high-water mark. Two overlapping pulls of one account
    /// would read the *same* cursor, because neither has advanced it yet —
    /// that is exactly the duplicate consumption the pull lock prevents.
    struct OverlapDetectingTransport {
        /// The pulls currently inside the transport.
        in_flight: std::sync::atomic::AtomicUsize,
        /// The highest number of simultaneous pulls ever seen.
        peak: std::sync::atomic::AtomicUsize,
        /// How long one pull holds the transport.
        hold_ms: u64,
    }

    impl OverlapDetectingTransport {
        fn peak(&self) -> usize {
            self.peak.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl WeChatKfTransport for OverlapDetectingTransport {
        async fn access_token(&self) -> Result<Zeroizing<String>, TransportError> {
            Ok(Zeroizing::new("synthetic-token".into()))
        }

        async fn sync_msg(
            &self,
            _token: &str,
            _cursor: Option<&str>,
            _callback_token: &str,
            _open_kfid: &str,
        ) -> Result<SyncedPage, TransportError> {
            let now = self
                .in_flight
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                + 1;
            self.peak
                .fetch_max(now, std::sync::atomic::Ordering::SeqCst);
            // Hold the transport long enough that an overlapping pull would
            // land inside this window.
            tokio::time::sleep(std::time::Duration::from_millis(self.hold_ms)).await;
            self.in_flight
                .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            Ok(SyncedPage::default())
        }

        async fn send_msg(
            &self,
            _token: &str,
            _open_kfid: &str,
            _external_userid: &str,
            msgid: &str,
            _text: &str,
        ) -> Result<SendResult, TransportError> {
            Ok(SendResult {
                msgid: msgid.to_owned(),
            })
        }
    }

    /// The fixture transport, as the trait object the pull takes.
    fn shared_transport(pages: Vec<SyncedPage>) -> Arc<dyn crate::transport::WeChatKfTransport> {
        Arc::new(FakeTransport {
            pages: std::sync::Mutex::new(pages),
        })
    }

    #[async_trait]
    impl WeChatKfTransport for FakeTransport {
        async fn access_token(&self) -> Result<Zeroizing<String>, TransportError> {
            Ok(Zeroizing::new("synthetic-token".into()))
        }

        async fn sync_msg(
            &self,
            _token: &str,
            _cursor: Option<&str>,
            _callback_token: &str,
            _open_kfid: &str,
        ) -> Result<SyncedPage, TransportError> {
            let mut pages = self.pages.lock().unwrap();
            if pages.is_empty() {
                return Ok(SyncedPage::default());
            }
            Ok(pages.remove(0))
        }

        async fn send_msg(
            &self,
            _token: &str,
            _open_kfid: &str,
            _external_userid: &str,
            msgid: &str,
            _text: &str,
        ) -> Result<SendResult, TransportError> {
            Ok(SendResult {
                msgid: msgid.to_owned(),
            })
        }
    }

    fn test_config() -> WeChatKfConfig {
        WeChatKfConfig::new(
            "ww-synthetic-corp",
            "synthetic-secret",
            "syntheticToken",
            "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8",
            "wkSYNTHETIC",
        )
    }

    /// A pull must follow the official `has_more` marker.
    ///
    /// Otherwise a callback only ever delivers one page and the rest waits on
    /// the platform for a next callback that is not guaranteed to arrive —
    /// a gap in real-time delivery, which is this channel's whole point.
    #[tokio::test]
    async fn a_pull_follows_has_more_until_the_platform_has_no_more_pages() {
        let transport = shared_transport(vec![
            SyncedPage {
                messages: vec![SyncedMessage {
                    msgid: "msg-1".into(),
                    open_kfid: "wkSYNTHETIC".into(),
                    external_userid: "wm1".into(),
                    send_time: emo_core::now_unix_ms() / 1_000,
                    origin: 3,
                    servicer_userid: None,
                    msgtype: "text".into(),
                    text: Some("hello".into()),
                }],
                next_cursor: Some("cursor-1".into()),
                has_more: true,
            },
            SyncedPage {
                messages: vec![SyncedMessage {
                    msgid: "msg-2".into(),
                    open_kfid: "wkSYNTHETIC".into(),
                    external_userid: "wm2".into(),
                    send_time: emo_core::now_unix_ms() / 1_000,
                    origin: 3,
                    servicer_userid: None,
                    msgtype: "text".into(),
                    text: Some("hello".into()),
                }],
                next_cursor: Some("cursor-2".into()),
                has_more: true,
            },
            SyncedPage {
                messages: vec![SyncedMessage {
                    msgid: "msg-3".into(),
                    open_kfid: "wkSYNTHETIC".into(),
                    external_userid: "wm3".into(),
                    send_time: emo_core::now_unix_ms() / 1_000,
                    origin: 3,
                    servicer_userid: None,
                    msgtype: "text".into(),
                    text: Some("hello".into()),
                }],
                next_cursor: Some("cursor-3".into()),
                has_more: false,
            },
        ]);
        let state = KfState::new(b"synthetic-secret".to_vec(), "kf-main");
        let events = pull_once(
            &transport,
            &state,
            "wkSYNTHETIC",
            "synthetic-callback-token",
            None,
            "kf-main",
        )
        .await
        .expect("the pull must succeed");
        assert_eq!(events.len(), 3, "every page must be consumed");
        // The cursor advanced past the last page.
        assert_eq!(state.cursor("wkSYNTHETIC").as_deref(), Some("cursor-3"));
    }

    /// The page loop is bounded, so a platform that always claims more cannot
    /// hold the callback open forever.
    #[tokio::test]
    async fn the_page_loop_is_bounded() {
        let mut pages = Vec::new();
        for index in 0..MAX_PULL_PAGES + 5 {
            pages.push(SyncedPage {
                messages: vec![SyncedMessage {
                    msgid: format!("msg-{index}"),
                    open_kfid: "wkSYNTHETIC".into(),
                    external_userid: format!("wm{index}"),
                    send_time: emo_core::now_unix_ms() / 1_000,
                    origin: 3,
                    servicer_userid: None,
                    msgtype: "text".into(),
                    text: Some("hello".into()),
                }],
                next_cursor: Some(format!("cursor-{index}")),
                has_more: true,
            });
        }
        let transport = shared_transport(pages);
        let state = KfState::new(b"synthetic-secret".to_vec(), "kf-main");
        let events = pull_once(
            &transport,
            &state,
            "wkSYNTHETIC",
            "synthetic-callback-token",
            None,
            "kf-main",
        )
        .await
        .expect("the pull must succeed");
        assert_eq!(events.len(), MAX_PULL_PAGES);
    }

    /// A platform that claims more but offers no cursor must not loop.
    ///
    /// Without a cursor to continue from, following `has_more` would re-fetch
    /// the same page forever.
    #[tokio::test]
    async fn a_page_without_a_cursor_ends_the_pull() {
        let transport = shared_transport(vec![SyncedPage {
            messages: vec![SyncedMessage {
                msgid: "msg-1".into(),
                open_kfid: "wkSYNTHETIC".into(),
                external_userid: "wm1".into(),
                send_time: emo_core::now_unix_ms() / 1_000,
                origin: 3,
                servicer_userid: None,
                msgtype: "text".into(),
                text: Some("hello".into()),
            }],
            next_cursor: None,
            has_more: true,
        }]);
        let state = KfState::new(b"synthetic-secret".to_vec(), "kf-main");
        let events = pull_once(
            &transport,
            &state,
            "wkSYNTHETIC",
            "synthetic-callback-token",
            None,
            "kf-main",
        )
        .await
        .expect("the pull must succeed");
        assert_eq!(events.len(), 1);
    }

    /// Two pulls of the **same** account must not overlap.
    ///
    /// The official `sync_msg` endpoint is incremental and the cursor is the
    /// only record of where the next pull continues from. Two concurrent
    /// pulls would both read the same cursor and both advance it, so the same
    /// batch could be consumed twice — and each consumed message spends the
    /// official per-session allowance, so a duplicate consumption spends the
    /// customer's allowance twice.
    #[tokio::test]
    async fn two_pulls_of_the_same_account_are_serialised() {
        let detector = Arc::new(OverlapDetectingTransport {
            in_flight: std::sync::atomic::AtomicUsize::new(0),
            peak: std::sync::atomic::AtomicUsize::new(0),
            hold_ms: 40,
        });
        let transport: Arc<dyn crate::transport::WeChatKfTransport> = detector.clone();
        let state = KfState::new(b"synthetic-secret".to_vec(), "kf-main");

        // The two pulls run concurrently against one account.
        let first = pull_once(
            &transport,
            &state,
            "wkSYNTHETIC",
            "synthetic-callback-token",
            None,
            "kf-main",
        );
        let second = pull_once(
            &transport,
            &state,
            "wkSYNTHETIC",
            "synthetic-callback-token",
            None,
            "kf-main",
        );
        let (first, second) = tokio::join!(first, second);
        first.expect("the first pull must succeed");
        second.expect("the second pull must succeed");

        // Two *overlapping* pulls would both read the same cursor, because
        // neither had advanced it yet: the second would re-read the batch the
        // first one is still consuming, and each consumed message spends the
        // official per-session allowance, so the customer's allowance would
        // be spent twice.
        //
        // The lock serialises them, so the transport never sees two pulls of
        // one account at the same time.
        assert_eq!(
            detector.peak(),
            1,
            "the two pulls of one account overlapped inside the transport"
        );
    }

    /// Two pulls of **different** accounts must not block each other.
    ///
    /// The lock is per `open_kfid`, not global. A global lock would
    /// serialise every account's pull against every other one, which is a
    /// performance regression: a deployment with several customer-service
    /// accounts would pull them one after another.
    #[tokio::test]
    async fn pulls_of_different_accounts_do_not_share_a_lock() {
        let state = KfState::new(b"synthetic-secret".to_vec(), "kf-main");
        let first = state.pull_lock("wkFIRST");
        let second = state.pull_lock("wkSECOND");
        assert!(
            !Arc::ptr_eq(&first, &second),
            "different accounts must not share a pull lock"
        );
        // The same account always gets the same lock.
        let again = state.pull_lock("wkFIRST");
        assert!(Arc::ptr_eq(&first, &again));
    }

    /// The registry must really forget a person whose window has closed.
    ///
    /// `expire` had no production caller, so the mapping was only ever
    /// evicted by the 4096-person bound. The docs claimed the registry
    /// expires with the 48-hour window; nothing enforced it.
    #[tokio::test]
    async fn a_pull_forgets_the_people_whose_window_has_closed() {
        // A customer write from well beyond the 48-hour window. The message
        // is still delivered to the AI — it is only the *reply* the window
        // refuses — but the mapping must not be kept alive.
        let old =
            emo_core::now_unix_ms() / 1_000 - crate::identity::CUSTOMER_WINDOW_MS / 1_000 - 60;
        let transport = shared_transport(vec![SyncedPage {
            messages: vec![SyncedMessage {
                msgid: "msg-1".into(),
                open_kfid: "wkSYNTHETIC".into(),
                external_userid: "wm1".into(),
                send_time: old,
                origin: 3,
                servicer_userid: None,
                msgtype: "text".into(),
                text: Some("hello".into()),
            }],
            next_cursor: None,
            has_more: false,
        }]);
        let state = KfState::new(b"synthetic-secret".to_vec(), "kf-main");
        let events = pull_once(
            &transport,
            &state,
            "wkSYNTHETIC",
            "synthetic-callback-token",
            None,
            "kf-main",
        )
        .await
        .expect("the pull must succeed");
        // The message still reaches the AI.
        assert_eq!(events.len(), 1);
        // But the mapping is gone: the pull expired it.
        assert_eq!(state.tracked_people(), 0);
    }

    /// A person whose window is still open must survive a pull.
    ///
    /// The negative counterpart of the test above: `expire` must not drop a
    /// live mapping, or every real customer would be forgotten immediately.
    #[tokio::test]
    async fn a_pull_keeps_the_people_whose_window_is_still_open() {
        let transport = shared_transport(vec![SyncedPage {
            messages: vec![SyncedMessage {
                msgid: "msg-1".into(),
                open_kfid: "wkSYNTHETIC".into(),
                external_userid: "wm1".into(),
                send_time: emo_core::now_unix_ms() / 1_000,
                origin: 3,
                servicer_userid: None,
                msgtype: "text".into(),
                text: Some("hello".into()),
            }],
            next_cursor: None,
            has_more: false,
        }]);
        let state = KfState::new(b"synthetic-secret".to_vec(), "kf-main");
        pull_once(
            &transport,
            &state,
            "wkSYNTHETIC",
            "synthetic-callback-token",
            None,
            "kf-main",
        )
        .await
        .expect("the pull must succeed");
        assert_eq!(state.tracked_people(), 1);
    }

    #[test]
    fn an_empty_runtime_has_no_parts_until_it_is_installed() {
        let runtime = WeChatKfRuntime::empty("kf-main");
        assert!(runtime.parts().is_none());
    }

    #[test]
    fn the_channel_and_the_callback_share_one_transport_and_one_state() {
        let transport = Arc::new(FakeTransport {
            pages: std::sync::Mutex::new(Vec::new()),
        });
        let runtime = WeChatKfRuntime::with_transport(test_config(), transport, "kf-main").unwrap();
        let parts = runtime.parts().unwrap();
        let channel = WeChatKfRuntime::channel(&parts).unwrap();
        let adapter = WeChatKfRuntime::adapter(&parts);
        // The two halves are literally the same objects.
        assert!(Arc::ptr_eq(channel.transport(), &parts.transport));
        assert!(Arc::ptr_eq(channel.state(), &parts.state));
        // The adapter resolves the same parts through the runtime handle.
        assert!(adapter.parts().is_some());
    }

    #[test]
    fn the_person_registry_is_scoped_by_the_connection() {
        let first = WeChatKfRuntime::build_parts(
            test_config(),
            Arc::new(FakeTransport {
                pages: std::sync::Mutex::new(Vec::new()),
            }),
            "kf-first",
        )
        .unwrap();
        let second = WeChatKfRuntime::build_parts(
            test_config(),
            Arc::new(FakeTransport {
                pages: std::sync::Mutex::new(Vec::new()),
            }),
            "kf-second",
        )
        .unwrap();
        let message = crate::transport::SyncedMessage {
            msgid: "msg-1".into(),
            open_kfid: "wkSYNTHETIC".into(),
            external_userid: "wm1".into(),
            send_time: emo_core::now_unix_ms() / 1_000,
            origin: 3,
            servicer_userid: None,
            msgtype: "text".into(),
            text: Some("hello".into()),
        };
        let one = first.state.to_event(&message, "kf-first").unwrap();
        let other = second.state.to_event(&message, "kf-second").unwrap();
        assert_ne!(
            one.envelope.conversation_ref,
            other.envelope.conversation_ref
        );
    }
}
