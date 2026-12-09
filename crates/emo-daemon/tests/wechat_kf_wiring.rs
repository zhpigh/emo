//! The WeChat Customer Service wiring in the daemon.
//!
//! The official contract is split in two halves: the callback arrives on the
//! private Unix ingress and the messages are then pulled from the official
//! API. The two halves must agree on the per-person mapping, otherwise a
//! message that emo received could not be answered.
//!
//! These tests prove that the daemon wires them together: the callback
//! adapter resolves the same runtime the channel factory installed into, and
//! a person learned through the callback half is the same person the channel
//! half will send to.
//!
//! No network request is made and no real credential is used.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use emo_channel_wechat_kf::transport::{SendResult, SyncedMessage, SyncedPage, TransportError};
use emo_channel_wechat_kf::{WeChatKfConfig, WeChatKfRuntime, WeChatKfTransport};
use emo_core::SendApprovalChannel;
use emo_webhook::WebhookRegistry;
use zeroize::Zeroizing;

/// The raw platform identifier of the one customer who writes.
const EXTERNAL_USERID: &str = "wmDaemonPathCanary";

/// The synthetic official configuration.
fn test_config() -> WeChatKfConfig {
    WeChatKfConfig::new(
        "ww-synthetic-corp",
        "synthetic-secret",
        "syntheticCallbackToken",
        "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8",
        "wkSYNTHETIC",
    )
}

/// A transport that serves one customer message and records the sends.
struct FixtureTransport {
    pages: Mutex<Vec<SyncedPage>>,
    sends: Mutex<Vec<(String, String)>>,
}

impl FixtureTransport {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            pages: Mutex::new(Vec::new()),
            sends: Mutex::new(Vec::new()),
        })
    }
}

#[async_trait]
impl WeChatKfTransport for FixtureTransport {
    async fn access_token(&self) -> Result<Zeroizing<String>, TransportError> {
        Ok(Zeroizing::new("synthetic-access-token".into()))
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
        open_kfid: &str,
        external_userid: &str,
        msgid: &str,
        _text: &str,
    ) -> Result<SendResult, TransportError> {
        self.sends
            .lock()
            .unwrap()
            .push((open_kfid.to_owned(), external_userid.to_owned()));
        Ok(SendResult {
            msgid: msgid.to_owned(),
        })
    }
}

/// The official contract is split in two halves, so the callback half and the
/// channel half must share **one** per-person state.
///
/// The `identity.rs` unit tests exercise `PersonRegistry` directly. They
/// cannot show that the daemon path shares one object between the two
/// halves: they would pass even if the daemon built two separate registries,
/// and then a person learned through the callback could not be addressed by
/// the channel half at all.
///
/// This test drives the daemon's own wiring: one runtime handle, the callback
/// adapter resolving it, and the channel factory installing into it. The
/// person the callback half learns is then resolved by the channel half, and
/// the channel half sends to the very same platform identifier.
#[tokio::test]
async fn the_callback_half_and_the_channel_half_share_one_per_person_state() {
    let transport = FixtureTransport::new();
    transport.pages.lock().unwrap().push(SyncedPage {
        messages: vec![SyncedMessage {
            msgid: "daemon-path-msg".into(),
            open_kfid: "wkSYNTHETIC".into(),
            external_userid: EXTERNAL_USERID.into(),
            send_time: emo_core::now_unix_ms() / 1_000,
            origin: 3,
            servicer_userid: None,
            msgtype: "text".into(),
            text: Some("hello from the customer".into()),
        }],
        next_cursor: None,
        has_more: false,
    });

    // The daemon's shape: one runtime handle, created before the ingress is
    // configured, with the channel factory installing the parts into it.
    let runtime = WeChatKfRuntime::empty("kf-main");
    let parts = WeChatKfRuntime::build_parts(test_config(), transport.clone(), "kf-main")
        .expect("the parts");
    runtime.install(parts.clone());

    // The callback half resolves the very same parts through the handle.
    let adapter =
        emo_channel_wechat_kf::WeChatKfWebhookAdapter::with_runtime_handle(runtime.clone());
    let resolved = adapter.parts().expect("the callback resolves the parts");
    assert_eq!(resolved.connection_id, "kf-main");

    // The channel half is built from the same parts.
    let channel = WeChatKfRuntime::channel(&parts).expect("the channel half");

    // The callback half learns the person: it pulls and turns the official
    // entry into an event carrying the opaque per-person ref.
    let events = adapter
        .pull_for_test("wkSYNTHETIC", "synthetic-callback-token", "kf-main")
        .await
        .expect("the callback half pulls");
    assert_eq!(events.len(), 1);
    let person_ref = events[0]
        .envelope
        .sender_ref
        .clone()
        .expect("the event carries a sender ref");
    assert!(person_ref.starts_with("opaque_"));
    assert!(!person_ref.contains(EXTERNAL_USERID));

    // NEGATIVE CONTROL, on this same code: a channel half built with its
    // **own** state must not resolve the person the callback half learned.
    // If it did, the assertion below would not prove that the two halves
    // share one state — it would prove only that the ref is derivable.
    let separate_state =
        emo_channel_wechat_kf::state::KfState::new(b"synthetic-secret".to_vec(), "kf-main");
    let separate_channel = emo_channel_wechat_kf::channel::WeChatKfChannel::with_shared(
        parts.config.clone(),
        parts.transport.clone(),
        separate_state,
    )
    .expect("a channel half with its own state");
    assert!(
        separate_channel
            .state()
            .resolve_person(&person_ref)
            .is_none(),
        "a channel half with its own state must not resolve the person the \
         callback half learned"
    );

    // The channel half resolves that very ref — which it could only do if the
    // two halves share one state object. The channel's own state accessor is
    // the daemon path: the channel factory installed it into the same handle
    // the callback adapter resolves.
    let resolved_person = channel
        .state()
        .resolve_person(&person_ref)
        .expect("the channel half resolves the person the callback learned");
    assert_eq!(resolved_person.1, EXTERNAL_USERID);

    // And the channel half sends to that person, reaching the platform with
    // the same raw identifier the callback half learned. The send goes
    // through the owner-approval flow, exactly as it does in production.
    let body = emo_core::SecretBytes::from_text("hello back");
    let preview = channel
        .prepare_send(&person_ref, &body)
        .await
        .expect("the owner can approve a reply");
    channel
        .send_text_confirmed(
            &person_ref,
            &body,
            &preview.approval_id,
            preview.confirmation_code.as_str(),
        )
        .await
        .expect("the reply is delivered");
    let sends = transport.sends.lock().unwrap().clone();
    assert_eq!(sends.len(), 1);
    assert_eq!(sends[0].1, EXTERNAL_USERID);
}

#[test]
fn the_daemon_registers_the_callback_adapter_against_the_shared_runtime() {
    // A registry with a WeChat Customer Service connection, exactly as the
    // daemon's environment would describe it.
    let mut profile = emo_webhook::ConnectionProfile::new(
        "kf-main",
        "wechat-kf",
        "enterprise",
        "customer_service",
    );
    profile.enabled = true;
    profile.ingress.configured = true;
    profile.capabilities.verified = true;
    profile.capabilities.challenge = true;
    profile.capabilities.inbound_event = true;
    profile.signing_secret_env = Some("EMO_WECHAT_KF_CALLBACK_TOKEN".into());
    profile.platform_identity = Some("ww-synthetic-corp".into());
    let mut registry = WebhookRegistry::from_profiles(vec![profile]).expect("a valid profile");

    // The daemon creates the runtime handle before it configures the private
    // ingress, so the callback adapter can already be registered.
    let runtime = WeChatKfRuntime::empty("kf-main");
    let adapter: Arc<dyn emo_webhook::WebhookAdapter> =
        emo_channel_wechat_kf::WeChatKfWebhookAdapter::with_runtime_handle(runtime.clone());
    registry
        .register_adapter("kf-main", adapter)
        .expect("the adapter registers for a known connection");

    // Before the channel factory installs the connection's parts, the callback
    // is unavailable rather than acknowledged. The runtime is empty now.
    assert!(runtime.parts().is_none());
}

#[test]
fn the_channel_factory_installs_the_parts_the_callback_adapter_resolves() {
    let runtime = WeChatKfRuntime::empty("kf-main");
    assert!(runtime.parts().is_none());

    // The factory installs the configuration; the callback adapter resolves
    // the very same parts through the handle.
    let parts = WeChatKfRuntime::build_parts(
        test_config(),
        Arc::new(
            emo_channel_wechat_kf::transport::HttpTransport::new(&test_config())
                .expect("a transport"),
        ),
        "kf-main",
    )
    .expect("the parts");
    runtime.install(parts);

    let resolved = runtime.parts().expect("the installed parts");
    let adapter =
        emo_channel_wechat_kf::WeChatKfWebhookAdapter::with_runtime_handle(runtime.clone());
    assert!(adapter.parts().is_some());
    assert_eq!(resolved.connection_id, "kf-main");
}
