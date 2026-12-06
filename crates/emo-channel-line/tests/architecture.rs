#[test]
fn line_slice_has_no_public_ingress_or_receive_path() {
    let lib = include_str!("../src/lib.rs");
    let channel = include_str!("../src/channel.rs");
    let config = include_str!("../src/config.rs");
    let transport = include_str!("../src/transport.rs");
    let production_transport = transport.split("#[cfg(test)]").next().unwrap();
    let manifest = include_str!("../Cargo.toml");
    let runtime_dependencies = manifest
        .split("[dev-dependencies]")
        .next()
        .unwrap_or_default();

    for source in [lib, channel, config, production_transport] {
        for forbidden in [
            "TcpListener",
            "TcpStream",
            "std::fs",
            "std::process",
            "Command::new",
            "println!",
            "eprintln!",
            "tracing::",
        ] {
            assert!(
                !source.contains(forbidden),
                "forbidden LINE surface: {forbidden}"
            );
        }
    }
    assert!(!production_transport.contains("127.0.0.1"));
    assert!(!production_transport.contains("EMO_LINE_API_BASE"));
    assert!(channel.contains("async fn next_event(&self) -> Option<InboundMessage>"));
    assert!(channel.contains("// Fail closed: LINE has no approved inbound path"));
    assert!(channel.contains("reply_to.is_some()"));
    assert!(channel.contains("can_send_file: false"));
    assert!(channel.contains("can_download: false"));
    assert!(transport.contains("pub const PUSH_PATH: &str = \"/v2/bot/message/push\""));
    assert!(transport.contains("pub const REPLY_PATH: &str = \"/v2/bot/message/reply\""));
    assert!(transport.contains("redirect(reqwest::redirect::Policy::none())"));
    assert!(runtime_dependencies.contains("reqwest"));
    assert!(!runtime_dependencies.contains("tokio"));
}

#[test]
fn credentials_are_environment_references_and_docs_keep_inbound_blocked() {
    let config = include_str!("../src/config.rs");
    let subsystem = include_str!("../../../docs/subsystems/emo-channel-line.md");
    let normalized = subsystem.split_whitespace().collect::<Vec<_>>().join(" ");

    assert!(config.contains("EMO_LINE_CHANNEL_ACCESS_TOKEN"));
    assert!(config.contains("EMO_LINE_CHANNEL_SECRET"));
    assert!(config.contains("channel_secret: Option<SecretBytes>"));
    assert!(config.contains("SecretBytes"));
    assert!(config.contains("impl fmt::Debug for LineConfig"));
    assert!(normalized.contains("Full item completion remains blocked"));
    assert!(normalized.contains("public HTTPS webhook"));
    assert!(normalized.contains("owner-approved inbound path"));
    assert!(normalized.contains("EMO_ALLOWED_CONVERSATIONS"));
    assert!(normalized.contains("x-line-signature"));
    assert!(normalized.contains("5,000 UTF-16 code units"));
    assert!(normalized.contains("exact `line` channel grant and an exact destination grant"));
    assert!(normalized.contains("Push does not require the channel secret"));
}
