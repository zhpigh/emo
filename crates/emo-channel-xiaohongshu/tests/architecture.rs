//! Static invariants for the Xiaohongshu challenge adapter and its separate,
//! memory-only customer-service contracts.
//!
//! These checks fail the build if the registered adapter grows beyond the
//! documented GET challenge or if the contracts relax a privacy boundary.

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

#[test]
fn customer_service_contracts_are_memory_only_and_not_platform_transport() {
    let contract = include_str!("../src/customer_service.rs");
    let lib = include_str!("../src/lib.rs");
    let manifest = include_str!("../Cargo.toml");
    let runtime_dependencies = manifest
        .split("[dev-dependencies]")
        .next()
        .unwrap_or_default();

    // Production registration remains challenge-only even though a separate
    // crate-local module contains a documented send-plan contract.
    assert!(lib.contains("vec![WebhookCapability::Challenge]"));
    assert!(!lib.contains("customer_service::"));

    // Callback parsing is expressly out of scope until the owner authorizes a
    // separately specified implementation.
    assert!(!contract.contains("parse_documented_plaintext"));
    assert!(!contract.contains("InboundMessage"));
    assert!(!contract.contains("Envelope"));
    assert!(!contract.contains("emo_webhook::opaque_ref"));
    assert!(!contract.contains("deny_unknown_fields"));

    // Approval is exact-bound and consumed before a plan can be constructed.
    assert!(contract.contains("pub struct ReplyAuthorization"));
    assert!(contract.contains("content_sha256: Zeroizing<[u8; 32]>"));
    assert!(contract.contains("app_id: Zeroizing<String>"));
    assert!(contract.contains("connection_id: Zeroizing<String>"));
    assert!(contract.contains("recipient_openid: Zeroizing<String>"));
    assert!(contract.contains("operation: &'static str"));
    assert!(contract.contains("approval: Option<ReplyApproval>"));
    assert!(contract.contains(".take()"));
    assert!(contract.contains("authorization: &mut ReplyAuthorization"));
    assert!(contract.contains("Sha256::digest(text.as_bytes())"));
    assert!(contract.contains(".ct_eq("));
    assert!(contract.contains("approval.operation != TEXT_REPLY_OPERATION"));
    assert!(contract.contains("fn authorization_rejects_changed_content()"));
    assert!(contract.contains("fn authorization_rejects_changed_recipient()"));
    assert!(contract.contains("fn authorization_rejects_changed_app()"));
    assert!(contract.contains("fn authorization_rejects_changed_connection()"));
    assert!(contract.contains("fn authorization_is_single_use_and_rejects_replay()"));
    assert!(contract.contains("app_id != approval.app_id.as_str()"));
    assert!(contract.contains("connection_id != approval.connection_id.as_str()"));
    assert!(contract.contains("openid != approval.recipient_openid.as_str()"));
    assert!(contract.contains("(0..REPLY_WINDOW_SECS).contains(&elapsed)"));
    assert!(contract.contains("explicitly_approved: bool"));
    assert!(contract.contains("SecretBytes::new(encoded)"));
    assert!(contract.contains("text.len() > emo_core::DEFAULT_MAX_MESSAGE_BYTES"));

    for forbidden in [
        "TcpListener",
        "TcpStream",
        "reqwest",
        "std::fs",
        "std::process",
        "Command::new",
        "std::env::var",
        "println!",
        "eprintln!",
        "log::",
        "tracing::",
    ] {
        assert!(
            !contract.contains(forbidden),
            "forbidden contract surface: {forbidden}"
        );
    }
    assert!(!runtime_dependencies.contains("reqwest"));
    assert!(!runtime_dependencies.contains("tokio"));
    assert!(!contract.contains("pub body: String"));
    assert!(!contract.contains("pub text: String"));
    assert!(!contract.contains("pub content: String"));
    assert!(!contract.contains("access_token:"));
}
