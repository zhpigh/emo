#[test]
fn owner_approved_webhook_exception_keeps_direct_channels_outbound_only() {
    let instructions = include_str!("../../../AGENTS.md");
    let process_model = include_str!("../../../docs/adr/0001-process-model.md");
    let security = include_str!("../../../docs/security.md");

    for document in [instructions, process_model, security] {
        let normalized = document.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(normalized.contains("outbound"));
        assert!(normalized.contains("user-owned"));
        assert!(normalized.contains("Unix"));
        assert!(normalized.contains("public listener"));
        assert!(normalized.contains("cloud relay"));
    }
    assert!(instructions.contains("Direct channel traffic connects outbound only"));
    assert!(instructions.contains("never a TCP/public"));
    assert!(instructions.contains("Do not add public listening, a public relay, or a cloud relay"));
}

#[test]
fn webhook_transport_is_a_private_unix_socket_not_tcp() {
    let server = include_str!("../src/server.rs");
    let daemon = include_str!("../../emo-daemon/src/server.rs");
    let paths = include_str!("../../emo-daemon/src/paths.rs");
    let subsystem = include_str!("../../../docs/subsystems/emo-webhook.md");

    assert!(server.contains("tokio::net::{UnixListener, UnixStream}"));
    assert!(!server.contains("TcpListener"));
    assert!(daemon.contains("paths.webhook_socket()"));
    assert!(paths.contains("run_dir().join(\"webhook.sock\")"));
    assert!(subsystem.contains("run/webhook.sock"));
    assert!(subsystem.contains("no TCP host or port option"));
    assert!(!subsystem.contains("run/webhook-port"));
}

#[test]
fn domestic_readiness_is_internal_fail_closed_and_has_no_provider_transport() {
    let domestic = include_str!("../src/domestic.rs");
    let model = include_str!("../src/model.rs");
    let channels = include_str!("../../../docs/channels/README.md");
    let subsystem = include_str!("../../../docs/subsystems/emo-webhook.md");

    assert!(domestic.contains(
        "pub const DOMESTIC_PRODUCTION_INGRESS: ProductionIngress = ProductionIngress::Paused;"
    ));
    assert!(domestic.contains("pub fn inbound_available(&self) -> bool {\n        false\n    }"));
    assert!(domestic.contains("pub fn effective_capabilities(&self) -> Vec<WebhookCapability> {\n        Vec::new()\n    }"));
    for forbidden in [
        "TcpListener",
        "tokio::net",
        "reqwest",
        "std::fs",
        "pub body:",
        "pub text:",
        "pub content:",
        "pub payload:",
    ] {
        assert!(
            !domestic.contains(forbidden),
            "forbidden domestic surface: {forbidden}"
        );
    }
    assert!(model.contains("pub attachment_receive: bool"));
    assert!(model.contains("pub attachment_send: bool"));
    assert!(channels.contains("内部状态模型"));
    assert!(channels.contains("没有平台适配器"));
    assert!(subsystem.contains("DomesticChannelState"));
    assert!(subsystem.contains("production public ingress remains paused"));
}

#[test]
fn webhook_success_is_bound_to_daemon_acceptance() {
    let server = include_str!("../src/server.rs");
    let subsystem = include_str!("../../../docs/subsystems/emo-webhook.md");
    let normalized = subsystem.split_whitespace().collect::<Vec<_>>().join(" ");

    assert!(server.contains("EventAcceptance::Accepted"));
    assert!(server.contains("DedupReservation::Reserved(reservation)"));
    assert!(server.contains("EventAcceptanceHandle::new("));
    let queue = include_str!("../src/queue.rs");
    assert!(queue.contains("self.0.dedup.commit(self.0.token)"));
    assert!(queue.contains("self.0.dedup.rollback(self.0.token, outcome)"));
    assert!(normalized.contains("A 2xx event ACK is sent only after daemon validation"));
    assert!(normalized.contains("Dedup is committed only for that accepted result"));
}

/// Compile-time proof that the public webhook types keep the unwind
/// properties they had before the dedup clock became injectable.
///
/// A `dyn` trait object erases `UnwindSafe` and `RefUnwindSafe`, so adding an
/// `Arc<dyn DedupClock>` field to `BoundedDedup` silently dropped both auto
/// traits from it and from every public type that contains it. The bounds are
/// enforced by the compiler, so this test fails to build if a later refactor
/// drops them again; nothing here runs at runtime.
#[test]
fn public_webhook_types_stay_unwind_safe() {
    fn assert_unwind_safe<T: std::panic::UnwindSafe>() {}
    fn assert_ref_unwind_safe<T: std::panic::RefUnwindSafe>() {}

    assert_unwind_safe::<emo_webhook::BoundedDedup>();
    assert_ref_unwind_safe::<emo_webhook::BoundedDedup>();
    assert_unwind_safe::<std::sync::Arc<emo_webhook::BoundedDedup>>();
    assert_ref_unwind_safe::<std::sync::Arc<emo_webhook::BoundedDedup>>();
    assert_unwind_safe::<emo_webhook::queue::EventAcceptanceHandle>();
    assert_ref_unwind_safe::<emo_webhook::queue::EventAcceptanceHandle>();
    assert_unwind_safe::<emo_webhook::PendingWebhookEvent>();
    assert_ref_unwind_safe::<emo_webhook::PendingWebhookEvent>();
    assert_unwind_safe::<emo_webhook::WebhookServer>();
    assert_ref_unwind_safe::<emo_webhook::WebhookServer>();
}
