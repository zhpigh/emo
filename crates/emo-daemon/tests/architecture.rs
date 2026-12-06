//! Static load-path contract for the daemon.
//!
//! ADR 0015 keeps email and the adapters without runtime plugin wrappers
//! host-native. The daemon may link exactly those adapter crates; the
//! plugin-backed adapters (Feishu and WeCom) must never be linked, because an
//! installed plugin is their only load path.

use std::collections::HashSet;
use std::path::PathBuf;

use emo_daemon::host_channels::HOST_NATIVE_ADAPTERS;

fn manifest_dependencies() -> HashSet<String> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
    let source = std::fs::read_to_string(path).unwrap();
    let document = source.parse::<toml_edit::DocumentMut>().unwrap();
    document["dependencies"]
        .as_table()
        .expect("dependency table must exist")
        .iter()
        .map(|(name, _)| name.to_owned())
        .collect()
}

fn channel_dependencies(dependencies: &HashSet<String>) -> HashSet<String> {
    dependencies
        .iter()
        .filter(|name| name.starts_with("emo-channel-"))
        .cloned()
        .collect()
}

#[test]
fn daemon_links_exactly_the_whitelisted_host_native_channels() {
    let dependencies = manifest_dependencies();
    let linked = channel_dependencies(&dependencies);

    let mut expected: HashSet<String> = HOST_NATIVE_ADAPTERS
        .iter()
        .map(|adapter| adapter.crate_name.to_owned())
        .collect();
    // Xiaohongshu is a Webhook handshake registrar, not a `Channel`, but it is
    // still an `emo-channel-*` crate the daemon must load explicitly.
    expected.insert("emo-channel-xiaohongshu".to_owned());

    assert_eq!(
        linked, expected,
        "emo-daemon's channel dependencies must match the host-native adapter table"
    );
}

#[test]
fn daemon_never_links_plugin_backed_channel_adapters() {
    let linked = channel_dependencies(&manifest_dependencies());
    for plugin_backed in ["emo-channel-feishu", "emo-channel-wecom"] {
        assert!(
            !linked.contains(plugin_backed),
            "{plugin_backed} is plugin-backed and must not be statically linked by the daemon"
        );
    }
}
