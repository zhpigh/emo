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

#[test]
fn daemon_links_only_the_five_host_native_migration_exceptions() {
    let adapters: HashSet<_> = dependency_names("emo-daemon", "dependencies")
        .into_iter()
        .filter(|name| name.starts_with("emo-channel-"))
        .collect();
    let expected =
        ["email", "teams", "x", "line", "whatsapp"].map(|id| format!("emo-channel-{id}"));
    assert_eq!(adapters, HashSet::from(expected));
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
