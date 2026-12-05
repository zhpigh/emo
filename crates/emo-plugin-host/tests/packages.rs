use std::path::Path;

use emo_plugin_host::{PluginManifest, PluginType};
use serde_json::Value;

fn repository_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("plugin host crate must be under crates/")
}

fn template(id: &str) -> PluginManifest {
    let path = repository_root()
        .join("packaging/plugins")
        .join(id)
        .join("plugin.json.in");
    let source = std::fs::read_to_string(path)
        .unwrap()
        .replace("@SHA256@", &"0".repeat(64));
    let value: Value = serde_json::from_str(&source).unwrap();
    serde_json::from_value(value).unwrap()
}

#[test]
fn feishu_template_preserves_identity_and_domain_configuration() {
    let manifest = template("feishu");
    assert_eq!(manifest.id, "feishu");
    assert_eq!(manifest.display_name, "飞书");
    assert_eq!(manifest.plugin_type, PluginType::Channel);
    assert!(
        manifest
            .permissions
            .environment_variables
            .iter()
            .any(|name| name == "EMO_FEISHU_DOMAIN")
    );
    assert!(!manifest.permissions.attachments);
}

#[test]
fn wecom_template_remains_a_distinct_channel_with_its_display_name() {
    let manifest = template("wecom");
    assert_eq!(manifest.id, "wecom");
    assert_eq!(manifest.display_name, "企业微信");
    assert_eq!(manifest.plugin_type, PluginType::Channel);
    assert!(
        manifest
            .permissions
            .environment_variables
            .iter()
            .any(|name| name == "EMO_WECOM_WS_URL")
    );
    assert!(!manifest.permissions.attachments);
}

#[test]
fn default_profile_covers_a_harness_and_two_opt_in_channels() {
    let path = repository_root().join("plugins/default-profile.json");
    let profile: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(profile["profile_version"], 1);
    let plugins = profile["plugins"].as_array().unwrap();
    assert_eq!(plugins.len(), 3);
    assert!(
        plugins
            .iter()
            .any(|plugin| plugin["plugin_type"] == "harness")
    );
    assert_eq!(
        plugins
            .iter()
            .filter(|plugin| plugin["plugin_type"] == "channel")
            .count(),
        2
    );
    assert!(
        plugins
            .iter()
            .filter(|plugin| plugin["plugin_type"] == "channel")
            .all(|plugin| { plugin["recommended_enabled"] == Value::Bool(false) })
    );
}
