#[test]
fn bilibili_slice_has_no_transport_dependencies_or_live_channel_registration() {
    let manifest = include_str!("../Cargo.toml");
    let dependencies = manifest.split_once("[dependencies]").unwrap().1.trim();
    assert!(dependencies.is_empty());

    let source = include_str!("../src/lib.rs");
    for forbidden in [
        "std::net",
        "reqwest",
        "tokio",
        "unsafe",
        "emo_core",
        "TcpListener",
        "ChannelSender",
        "EventSource",
    ] {
        assert!(!source.contains(forbidden), "found {forbidden}");
    }

    let daemon = concat!(
        include_str!("../../emo-daemon/src/main.rs"),
        include_str!("../../emo-daemon/src/server.rs")
    );
    assert!(!daemon.contains("emo_channel_bilibili"));
    assert!(!daemon.contains("\"bilibili\""));

    let onboarding = include_str!("../../emo-onboarding/src/lib.rs");
    assert!(!onboarding.contains("emo-channel-bilibili"));
    assert!(!onboarding.contains("\"bilibili\""));
}

#[test]
fn bilibili_capabilities_are_false_and_have_no_inbound_path() {
    let capabilities = emo_channel_bilibili::BilibiliCapabilities::current();
    assert!(!capabilities.receive);
    assert!(!capabilities.send_text);
    assert!(!capabilities.send_file);
    assert!(!capabilities.download);
    assert_eq!(
        capabilities.inbound_path,
        emo_channel_bilibili::InboundPath::None
    );
}

#[test]
fn bilibili_source_preserves_distinct_official_surface_identifiers() {
    let source = include_str!("../src/lib.rs");
    for identifier in [
        "SHOP_BA_CHAT",
        "ShopBaChatSend",
        "ShopBaChatSendMsgReceive",
        "SEND_MSG",
        "OPEN_LIVEROOM_DM",
        "MainPlatformOpenLiveroomDmReceive",
        "RestrictedDanmakuSend",
        "MainPlatformNonMessageWebhook",
        "SeparateLivePlatformWssReceive",
    ] {
        assert!(source.contains(identifier), "missing {identifier}");
    }
    assert!(!source.contains("NoOfficialMessagingApi"));
}
