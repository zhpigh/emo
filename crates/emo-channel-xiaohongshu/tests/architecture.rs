//! Static invariants for the Xiaohongshu challenge-only adapter.
//!
//! These checks fail the build if the slice grows beyond the officially
//! documented GET challenge or relaxes a privacy boundary.

#[test]
fn adapter_implements_only_the_official_get_challenge() {
    let lib = include_str!("../src/lib.rs");
    let challenge = include_str!("../src/challenge.rs");

    assert!(lib.contains("vec![WebhookCapability::Challenge]"));
    assert!(!lib.contains("WebhookCapability::InboundEvent"));
    assert!(!lib.contains("WebhookCapability::SendInSession"));
    assert!(!lib.contains("WebhookCapability::AttachmentReceive"));
    assert!(!lib.contains("WebhookCapability::AttachmentSend"));
    assert!(!lib.contains("WebhookCapability::Recall"));
    assert!(!lib.contains("WebhookCapability::LeadNotification"));

    // A non-GET request is rejected before any body handling or ACK.
    assert!(lib.contains("if request.method != \"GET\""));
    assert!(lib.contains("WebhookReject::BadPayload"));

    // The official formula: sort, concatenate without a separator, SHA-1.
    assert!(challenge.contains("values.sort_unstable()"));
    assert!(challenge.contains("hasher.update(value.as_bytes())"));
    assert!(!challenge.contains("let mut signed = String::new()"));
    assert!(challenge.contains("ct_eq(&self.signature)"));
    assert!(challenge.contains("AckResponse::text(200, self.echostr.clone())"));
}

#[test]
fn adapter_has_no_outbound_client_public_listener_or_message_storage() {
    let lib = include_str!("../src/lib.rs");
    let challenge = include_str!("../src/challenge.rs");
    let manifest = include_str!("../Cargo.toml");
    // Only the runtime dependency section matters; `tokio` is a dev-dependency
    // used by the Unix-socket integration test.
    let runtime_dependencies = manifest
        .split("[dev-dependencies]")
        .next()
        .unwrap_or_default();

    for source in [lib, challenge] {
        for forbidden in [
            "TcpListener",
            "TcpStream",
            "reqwest",
            "std::fs",
            "std::process",
            "Command::new",
            "pub body:",
            "pub text:",
            "pub content:",
            "pub payload:",
            "pub ciphertext:",
            "println!",
            "eprintln!",
            "log::",
            "tracing::",
        ] {
            assert!(
                !source.contains(forbidden),
                "forbidden Xiaohongshu surface: {forbidden}"
            );
        }
    }

    // The adapter depends on the shared foundation, not on a network client.
    assert!(!runtime_dependencies.contains("reqwest"));
    assert!(!runtime_dependencies.contains("tokio"));
    assert!(manifest.contains("emo-webhook"));
    assert!(manifest.contains("sha1"));
}

#[test]
fn credentials_stay_environment_only_and_never_reach_diagnostics() {
    let lib = include_str!("../src/lib.rs");
    let subsystem = include_str!("../../../docs/subsystems/emo-channel-xiaohongshu.md");
    let channels = include_str!("../../../docs/channels/xiaohongshu.md");
    let normalized = subsystem.split_whitespace().collect::<Vec<_>>().join(" ");

    assert!(lib.contains("pub const TOKEN_ENV: &str = \"XIAOHONGSHU_WEBHOOK_TOKEN\""));
    assert!(lib.contains("std::env::var(env_name)"));
    assert!(lib.contains("Zeroizing::new(token)"));
    assert!(!lib.contains("println!"));

    assert!(subsystem.contains("signing_secret_env"));
    assert!(subsystem.contains("EMO_WEBHOOK_GATEWAY_TOKEN"));
    assert!(subsystem.contains("not documented platform limits"));
    assert!(normalized.contains("does not invent a five-minute expiry check"));
    assert!(channels.contains("不猜测“五分钟过期”等未文档化条件"));
}
