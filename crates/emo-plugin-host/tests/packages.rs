use std::path::Path;

use emo_plugin_host::{
    Compatibility, PROTOCOL_VERSION_V1, PROTOCOL_VERSION_V2, PluginManifest, PluginType,
    core_compatible,
};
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

fn harness_descriptor(id: &str) -> Value {
    let path = repository_root()
        .join("packaging/harness-adapters")
        .join(id)
        .join("plugin.json.in");
    let source = std::fs::read_to_string(path)
        .unwrap()
        .replace("@SHA256@", &"0".repeat(64));
    serde_json::from_str(&source).unwrap()
}

#[test]
fn feishu_template_preserves_identity_and_domain_configuration() {
    let manifest = template("feishu");
    assert_eq!(manifest.id, "feishu");
    assert_eq!(manifest.display_name, "飞书");
    assert_eq!(manifest.plugin_type, PluginType::Channel);
    assert_eq!(manifest.protocol_version, PROTOCOL_VERSION_V2);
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
    assert_eq!(manifest.protocol_version, PROTOCOL_VERSION_V2);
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
fn codex_template_keeps_the_harness_on_protocol_v1() {
    let manifest = template("codex");
    assert_eq!(manifest.id, "codex");
    assert_eq!(manifest.plugin_type, PluginType::Harness);
    assert_eq!(manifest.protocol_version, PROTOCOL_VERSION_V1);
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

    let rationale = plugins
        .iter()
        .find(|plugin| plugin["plugin_type"] == "harness")
        .and_then(|plugin| plugin["rationale"].as_str())
        .unwrap();
    assert!(rationale.contains("no host-mediated filesystem or network capability"));
    assert!(rationale.contains("inherits OS-user permissions"));
    assert!(rationale.contains("does not establish an OS sandbox"));

    let security =
        std::fs::read_to_string(repository_root().join("docs/plugins/security.md")).unwrap();
    let security = security.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(security.contains("Process separation is not a sandbox against malicious code"));
    assert!(security.contains("native child inherits the local user's OS permissions"));
    assert!(security.contains("process isolation does not establish OS-level confinement"));
}

/// Every first-party package must accept both the previous released core and
/// the current one.
///
/// A closed range pinned to one version makes the shipped package unusable
/// after the owner upgrades the core binaries, because the installed manifest
/// keeps the range it was built with. The range stays bounded and explicit.
#[test]
fn first_party_packages_span_the_previous_and_current_core_releases() {
    let previous_core = "0.1.0";
    let current_core = "0.2.0";

    for id in ["feishu", "wecom", "codex"] {
        let manifest = template(id);
        assert!(
            core_compatible(previous_core, &manifest.core_compatibility),
            "{id} must accept the previous core release"
        );
        assert!(
            core_compatible(current_core, &manifest.core_compatibility),
            "{id} must accept the current core release"
        );
    }

    for id in [
        "amazon-q-developer-cli",
        "amp",
        "antigravity",
        "codebuddy-cli",
        "continue",
        "cursor",
        "devin-local",
        "factory-droid",
        "github-copilot-cli",
        "goose",
        "gptme",
        "hermes-agent",
        "junie-cli",
        "kilocode",
        "open-interpreter",
        "openclaw",
        "opencode",
        "orca",
        "pi",
        "qoder",
        "roo-code",
        "t3-code",
        "warp-cli",
        "zed",
    ] {
        let descriptor = harness_descriptor(id);
        let compatibility: Compatibility =
            serde_json::from_value(descriptor["core_compatibility"].clone()).unwrap();
        assert!(
            core_compatible(previous_core, &compatibility),
            "{id} must accept the previous core release"
        );
        assert!(
            core_compatible(current_core, &compatibility),
            "{id} must accept the current core release"
        );
    }
}

/// The range must stay bounded: a package must not claim to support a core
/// release that did not exist when it was built.
#[test]
fn first_party_package_ranges_stay_bounded() {
    for id in ["feishu", "wecom", "codex"] {
        let manifest = template(id);
        assert!(
            !core_compatible("9.0.0", &manifest.core_compatibility),
            "{id} must not claim compatibility with an unbounded core range"
        );
        assert!(
            !core_compatible("0.0.1", &manifest.core_compatibility),
            "{id} must not claim compatibility with a core older than its range"
        );
    }
}
