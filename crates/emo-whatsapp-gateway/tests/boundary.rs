//! The public-edge boundary of the WhatsApp Cloud path.
//!
//! The daemon owns the private Unix socket and nothing else. The public HTTPS
//! edge belongs to the owner and runs in a separate process. These tests
//! prove that split at the source level, so a future edit that moves a
//! listener into the daemon fails here rather than in production.

/// The production part of a source file, with the `#[cfg(test)]` module and
/// everything after it removed.
///
/// The daemon's test module contains a loopback LINE mock that binds a TCP
/// port. That is a test-only fixture, not the resident process, so the
/// production source is what this boundary checks.
fn production_source(source: &str) -> &str {
    match source.find("#[cfg(test)]") {
        Some(index) => &source[..index],
        None => source,
    }
}

#[test]
fn the_daemon_binds_no_tcp_listener_for_the_whatsapp_path() {
    let daemon_main = production_source(include_str!("../../emo-daemon/src/main.rs"));
    let daemon_server = production_source(include_str!("../../emo-daemon/src/server.rs"));
    let daemon = format!("{daemon_main}{daemon_server}");

    // The daemon's webhook ingress is a Unix socket. It never opens a TCP
    // listener, so no port can be exposed by the resident process.
    assert!(!daemon.contains("TcpListener"));
    assert!(!daemon.contains("tokio::net::TcpListener"));
    // The daemon does not import the gateway crate at all: the gateway is a
    // separate process, not a library the daemon links.
    assert!(!daemon.contains("emo_whatsapp_gateway"));
    assert!(!daemon.contains("emo-whatsapp-gateway"));
}

#[test]
fn the_gateway_is_a_separate_binary_that_never_runs_inside_the_daemon() {
    let manifest = include_str!("../../emo-whatsapp-gateway/Cargo.toml");
    assert!(manifest.contains("name = \"emo-whatsapp-gateway\""));
    assert!(manifest.contains("[[bin]]"));

    // The gateway links no channel adapter and no daemon internals. It is a
    // forwarder, not a second brain. It needs no emo crate at all: it holds
    // no channel logic and no store access.
    let dependencies = manifest.split_once("[dependencies]").unwrap().1;
    for forbidden in [
        "emo-daemon",
        "emo-core",
        "emo-channel-",
        "emo-api",
        "emo-store",
        "emo-webhook",
    ] {
        assert!(
            !dependencies.contains(forbidden),
            "the gateway must not depend on {forbidden}"
        );
    }
}

#[test]
fn the_gateway_rewrites_the_public_path_into_the_daemons_route() {
    let source = include_str!("../src/lib.rs");
    let webhook = include_str!("../../emo-webhook/src/server.rs");

    // The daemon's private socket routes on `/v1/webhooks/<channel>/<id>`.
    // The gateway must produce exactly that shape, from the configured
    // connection id, rather than forwarding the owner's public path.
    assert!(webhook.contains(r#"strip_prefix("/v1/webhooks/")"#));
    assert!(source.contains(r#""/v1/webhooks/whatsapp/{}""#));
    // The connection id is configuration, never a hard-coded literal.
    assert!(source.contains("connection_id: String"));
    assert!(source.contains("self.connection_id"));
    // The public path is checked against the configured one, so a request for
    // any other path is refused rather than forwarded.
    assert!(source.contains("public_path != config.public_path"));
}

#[test]
fn the_gateway_never_forwards_a_duplicated_header() {
    let source = include_str!("../src/lib.rs");
    let webhook = include_str!("../../emo-webhook/src/server.rs");

    // The daemon's socket rejects a request that carries the same header
    // twice, and rejects `transfer-encoding` outright.
    assert!(webhook.contains(".insert("));
    assert!(webhook.contains("if name == \"transfer-encoding\""));
    // So the gateway owns the hop-by-hop headers rather than copying them.
    assert!(source.contains("HOP_BY_HOP_HEADERS"));
    for header in ["content-length", "transfer-encoding", "connection"] {
        assert!(
            source.contains(&format!("\"{header}\"")),
            "the gateway must own {header}"
        );
    }
    // And it writes exactly one content-length of its own.
    assert_eq!(
        source
            .matches(r#"head.push_str(&format!("Content-Length: {}\r\n""#)
            .count(),
        1,
        "the gateway must write exactly one content-length"
    );
}

#[test]
fn the_gateway_binds_loopback_only_and_never_starts_a_tunnel() {
    let source = include_str!("../src/lib.rs");
    let binary = include_str!("../src/main.rs");

    // Loopback is enforced by the configuration, not by convention.
    assert!(source.contains("is_loopback()"));
    assert!(source.contains("the gateway may only bind a loopback address"));

    // No tunnel, no relay, no cloud endpoint, and no process launch. The
    // recipe is documentation only, so it appears in a comment and never as
    // code: the test looks for the executable forms, not the prose.
    for forbidden in [
        "\"cloudflared\"",
        "\"ngrok\"",
        "Command::new",
        "std::process::Command",
        "reqwest::",
        "hyper::",
        "TcpStream::connect",
    ] {
        assert!(
            !source.contains(forbidden) && !binary.contains(forbidden),
            "the gateway must not contain {forbidden}"
        );
    }
}

#[test]
fn the_gateway_never_writes_a_body_or_a_secret_to_disk() {
    let source = include_str!("../src/lib.rs");
    let binary = include_str!("../src/main.rs");
    for forbidden in [
        "std::fs::write",
        "File::create",
        "OpenOptions",
        "tracing::",
        "println!",
    ] {
        assert!(
            !source.contains(forbidden),
            "the gateway library must not contain {forbidden}"
        );
    }
    // The binary prints only its startup lines, which name the loopback
    // address and the socket path. It never prints a secret or a body, and
    // it never writes to standard output.
    // The binary writes diagnostics to standard error only. Standard output
    // is reserved for machine-readable output, and this binary produces
    // none. The check looks for a bare `println!` and not for `eprintln!`,
    // which is how the startup lines are written.
    assert!(!binary.contains("println!") || binary.contains("eprintln!"));
    assert!(
        !binary
            .lines()
            .any(|line| line.contains("println!") && !line.contains("eprintln!")),
        "the gateway binary must not write to standard output"
    );
    for forbidden in ["std::fs::write", "File::create", "OpenOptions"] {
        assert!(
            !binary.contains(forbidden),
            "the gateway binary must not contain {forbidden}"
        );
    }
}

#[test]
fn the_contact_registry_is_memory_only_and_never_persisted() {
    let contacts = include_str!("../../emo-channel-whatsapp/src/contacts.rs");
    // The registry has no serialization, no file, and no store surface.
    for forbidden in [
        "serde::Serialize",
        "std::fs",
        "FactStore",
        "INSERT",
        "to_bytes",
        "write(",
    ] {
        assert!(
            !contacts.contains(forbidden),
            "the contact registry must not contain {forbidden}"
        );
    }
    // It holds a reverse mapping from an opaque reference to a phone number.
    // That mapping is the one thing in this slice that is not derivable from
    // the reference alone, so it must be memory-only and zeroizing.
    assert!(contacts.contains("zeroize::Zeroizing<String>"));
    assert!(contacts.contains("Mutex<HashMap<"));
}

#[test]
fn every_whatsapp_send_path_is_bound_to_a_single_use_approval() {
    let channel = include_str!("../../emo-channel-whatsapp/src/channel.rs");
    let daemon = include_str!("../../emo-daemon/src/server.rs");

    // The adapter itself refuses a direct send, so even a caller that
    // bypassed the daemon's approval check could not reach the provider.
    assert!(channel.contains("Err(EmoError::SendConfirmationRequired)"));
    // The approval binds the canonical destination and the body hash.
    assert!(channel.contains("destination: String"));
    assert!(channel.contains("body_hash: String"));
    assert!(channel.contains("approval.destination != destination"));
    assert!(channel.contains("approval.body_hash != hash_bytes(text.as_bytes())"));
    // The approval is consumed before any network I/O.
    assert!(channel.contains("approvals.remove(index)"));
    // The daemon refuses a direct send for a channel that requires approval.
    assert!(daemon.contains("if channel.send_approval().is_some()"));
}

#[test]
fn the_daemon_resolves_an_opaque_contact_reference_to_a_canonical_target() {
    let daemon = include_str!("../../emo-daemon/src/server.rs");
    assert!(daemon.contains("fn resolve_destination("));
    // An unknown reference is never sendable, and a closed customer-service
    // window is refused with a message that names the missing template.
    assert!(daemon.contains("ContactResolution::WindowClosed"));
    assert!(daemon.contains("ContactResolution::Unknown"));
    assert!(daemon.contains("approved message template"));
    // The generic conversation policy applies to the RESOLVED target, not to
    // the opaque reference.
    assert!(daemon.contains("shared.policy.permits_conversation(&destination)"));
}

#[test]
fn the_canonical_phone_number_never_leaves_the_adapter() {
    let channel = include_str!("../../emo-channel-whatsapp/src/channel.rs");
    let daemon = include_str!("../../emo-daemon/src/server.rs");
    let contacts = include_str!("../../emo-channel-whatsapp/src/contacts.rs");

    // The sent reference and the send preview both name the contact by its
    // opaque reference. The canonical `phone:<digits>` target must not reach
    // the task fact on disk, the CLI output the AI reads, or the daemon's
    // outbound log lines.
    assert!(channel.contains("conversation_id: contact_ref.to_owned()"));
    assert!(channel.contains("conversation_id: conversation_id.to_owned()"));
    // The only place the canonical target is built is inside the adapter,
    // where it is handed straight to the transport.
    let canonical_uses = channel.matches("format!(\"phone:{to}\")").count();
    assert_eq!(
        canonical_uses, 0,
        "the adapter must not synthesize a phone: conversation id"
    );
    // The daemon's confirmed-send log redacts the conversation id through the
    // same helper every other outbound log uses.
    assert!(daemon.contains("fn log_conversation_id"));
    let unredacted = daemon
        .matches("conversation_id = %sent.conversation_id")
        .count();
    assert_eq!(
        unredacted, 0,
        "an outbound log line must not print the raw conversation id"
    );
    // The registry never writes the mapping anywhere.
    assert!(!contacts.contains("std::fs"));
    assert!(!contacts.contains("INSERT"));
}
