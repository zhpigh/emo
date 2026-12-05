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
