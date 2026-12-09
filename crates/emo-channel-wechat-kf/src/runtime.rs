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
    let token = transport.access_token().await?;
    let page = transport
        .sync_msg(token.as_str(), cursor, callback_token, open_kfid)
        .await?;
    if let Some(next) = page.next_cursor.as_deref() {
        state.set_cursor(open_kfid, next);
    }
    let mut events = Vec::new();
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
