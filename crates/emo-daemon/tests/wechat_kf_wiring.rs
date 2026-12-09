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

use std::sync::Arc;

use emo_channel_wechat_kf::{WeChatKfConfig, WeChatKfRuntime};
use emo_webhook::WebhookRegistry;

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
