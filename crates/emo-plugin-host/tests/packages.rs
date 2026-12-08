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

/// Every Harness adapter descriptor that ships with the repository.
const HARNESS_DESCRIPTOR_IDS: &[&str] = &[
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
];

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

/// Every first-party package must accept the core that ships it.
///
/// The upper bound of the shipped range must be the running core version. If
/// the core is bumped and the manifests keep the old literal, the packages
/// that ship with the new core declare a range that excludes it, and a fresh
/// install would refuse to load its own first-party plugins. Deriving the
/// bound from the running core turns that silent failure into a failing
/// test.
///
/// The lower bound is the oldest core the package build actually works with.
/// It is not derived: a package that depends on a newer core command keeps
/// a higher floor, which the dedicated assertions below pin down.
#[test]
fn every_first_party_package_accepts_the_core_that_ships_it() {
    let current_core = env!("CARGO_PKG_VERSION");

    for id in ["feishu", "wecom", "codex"] {
        let manifest = template(id);
        assert!(
            core_compatible(current_core, &manifest.core_compatibility),
            "{id} must accept the core version it ships with ({current_core}); \
             its range is {min}..={max}",
            min = manifest.core_compatibility.min_core_version,
            max = manifest.core_compatibility.max_core_version,
        );
    }

    for id in HARNESS_DESCRIPTOR_IDS {
        let descriptor = harness_descriptor(id);
        let compatibility: Compatibility =
            serde_json::from_value(descriptor["core_compatibility"].clone()).unwrap();
        assert!(
            core_compatible(current_core, &compatibility),
            "{id} must accept the core version it ships with ({current_core}); \
             its range is {min}..={max}",
            min = compatibility.min_core_version,
            max = compatibility.max_core_version,
        );
    }
}

/// The channel packages have no dependency on a core command that a later
/// core introduced, so a package built for one release keeps working on the
/// next one.
///
/// This is the direction the upgrade needs: the owner installs a package with
/// the previous release, upgrades the core binaries, and the package must
/// still load.
#[test]
fn channel_packages_survive_the_next_core_upgrade() {
    let previous_core = "0.1.0";
    for id in ["feishu", "wecom"] {
        let manifest = template(id);
        assert!(
            core_compatible(previous_core, &manifest.core_compatibility),
            "{id} must accept the previous core release ({previous_core})"
        );
    }
}

/// The Codex package writes a Codex Skill that points at the `access-guide`
/// CLI command, which only the `0.2.0` core provides.
///
/// Its range therefore starts at the release that introduced that command.
/// A range that claimed to support an older core would let the package load
/// on a core whose CLI cannot run the command the installed Skill names.
#[test]
fn the_codex_package_requires_the_core_that_provides_access_guide() {
    let manifest = template("codex");
    assert!(
        !core_compatible("0.1.0", &manifest.core_compatibility),
        "the codex package must not claim support for a core without access-guide"
    );
    assert!(
        core_compatible(env!("CARGO_PKG_VERSION"), &manifest.core_compatibility),
        "the codex package must accept the core version it ships with"
    );
}

/// The Harness adapter descriptors are planning metadata for the current
/// registry, so they accept the previous core release as well.
#[test]
fn harness_descriptors_span_the_previous_and_current_core_releases() {
    let previous_core = "0.1.0";
    let current_core = env!("CARGO_PKG_VERSION");
    for id in HARNESS_DESCRIPTOR_IDS {
        let descriptor = harness_descriptor(id);
        let compatibility: Compatibility =
            serde_json::from_value(descriptor["core_compatibility"].clone()).unwrap();
        assert!(
            core_compatible(previous_core, &compatibility),
            "{id} must accept the previous core release ({previous_core})"
        );
        assert!(
            core_compatible(current_core, &compatibility),
            "{id} must accept the current core release ({current_core})"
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

/// The descriptor list must cover every shipped descriptor.
///
/// A descriptor that is added without being listed here would skip the range
/// checks, so the test enumerates the directory instead of trusting a
/// hand-maintained list.
#[test]
fn the_harness_descriptor_list_covers_every_shipped_descriptor() {
    let directory = repository_root().join("packaging/harness-adapters");
    let mut shipped: Vec<String> = std::fs::read_dir(&directory)
        .unwrap()
        .filter_map(|entry| {
            let name = entry.unwrap().file_name().to_str().unwrap().to_owned();
            if directory.join(&name).join("plugin.json.in").is_file() {
                Some(name)
            } else {
                None
            }
        })
        .collect();
    shipped.sort();
    let mut listed: Vec<String> = HARNESS_DESCRIPTOR_IDS
        .iter()
        .map(|id| (*id).to_owned())
        .collect();
    listed.sort();
    assert_eq!(
        listed, shipped,
        "every shipped descriptor must be range checked"
    );
}
