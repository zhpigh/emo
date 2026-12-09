use std::collections::HashSet;
use std::path::{Path, PathBuf};

fn repository_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("plugin host crate must be under crates/")
        .to_path_buf()
}

fn dependency_names(crate_name: &str, table: &str) -> HashSet<String> {
    let path = repository_root()
        .join("crates")
        .join(crate_name)
        .join("Cargo.toml");
    let source = std::fs::read_to_string(path).unwrap();
    let document = source.parse::<toml_edit::DocumentMut>().unwrap();
    document[table]
        .as_table()
        .expect("Cargo dependency table must exist")
        .iter()
        .map(|(name, _)| name.to_owned())
        .collect()
}

fn assert_no_channel_adapters(dependencies: &HashSet<String>) {
    let offenders: Vec<_> = dependencies
        .iter()
        .filter(|name| name.starts_with("emo-channel-"))
        .collect();
    assert!(
        offenders.is_empty(),
        "production host binaries must not statically link channel adapters: {offenders:?}"
    );
}

/// Host-native adapters the daemon may link.
///
/// ADR 0015 keeps email host-native, and the remaining base adapters keep
/// their host-native load path until runtime plugin wrappers exist. This is an
/// explicit allow-list: any other `emo-channel-*` dependency, in particular a
/// plugin-backed one, fails the architecture test.
const HOST_NATIVE_CHANNEL_CRATES: &[&str] = &[
    "emo-channel-dingtalk",
    "emo-channel-discord",
    "emo-channel-email",
    "emo-channel-googlechat",
    "emo-channel-line",
    "emo-channel-mastodon",
    "emo-channel-matrix",
    "emo-channel-messenger",
    "emo-channel-qq",
    "emo-channel-slack",
    "emo-channel-teams",
    "emo-channel-telegram",
    "emo-channel-viber",
    "emo-channel-wechat-ilink",
    "emo-channel-wechat-kf",
    "emo-channel-whatsapp",
    "emo-channel-x",
    // Webhook handshake registrar, not a `Channel`.
    "emo-channel-xiaohongshu",
];

/// Adapters whose only load path is an installed runtime plugin.
const PLUGIN_BACKED_CHANNEL_CRATES: &[&str] = &["emo-channel-feishu", "emo-channel-wecom"];

#[test]
fn daemon_links_only_whitelisted_host_native_channel_adapters() {
    let dependencies = dependency_names("emo-daemon", "dependencies");
    let linked: HashSet<String> = dependencies
        .iter()
        .filter(|name| name.starts_with("emo-channel-"))
        .cloned()
        .collect();
    let expected: HashSet<String> = HOST_NATIVE_CHANNEL_CRATES
        .iter()
        .map(|name| (*name).to_owned())
        .collect();
    assert_eq!(
        linked, expected,
        "emo-daemon may link only the whitelisted host-native channel adapters"
    );
}

#[test]
fn daemon_never_links_plugin_backed_channel_adapters() {
    let dependencies = dependency_names("emo-daemon", "dependencies");
    for plugin_backed in PLUGIN_BACKED_CHANNEL_CRATES {
        assert!(
            !dependencies.contains(*plugin_backed),
            "{plugin_backed} is plugin-backed and must not be statically linked by the daemon"
        );
    }
}

#[test]
fn cli_production_dependencies_do_not_link_channel_adapters() {
    assert_no_channel_adapters(&dependency_names("emo-cli", "dependencies"));
}

#[test]
fn core_does_not_statically_link_channels_or_plugin_implementations() {
    let dependencies = dependency_names("emo-core", "dependencies");
    let offenders: Vec<_> = dependencies
        .iter()
        .filter(|name| name.starts_with("emo-channel-") || name.starts_with("emo-plugin-"))
        .collect();
    assert!(
        offenders.is_empty(),
        "emo-core must remain a contract-only crate: {offenders:?}"
    );
}
