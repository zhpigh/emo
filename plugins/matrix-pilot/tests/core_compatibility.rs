//! The pilot's declared core compatibility must match the core it ships with.
//!
//! The host gates every install on the manifest's `core_compatibility`
//! range: a package whose range excludes the running core version is
//! refused with `CoreVersionIncompatible` and never becomes an available
//! channel. A pilot that declared the wrong range would therefore look
//! like a working contract test while the host rejected it outright.
//!
//! These tests read the real core version from the root workspace instead
//! of hardcoding a literal, so a future core bump fails the test instead of
//! silently leaving the pilot uninstallable.

mod support;

use emo_plugin_host::{PluginError, PluginManager, core_compatible};
use support::{core_version, locked_version, package};

/// The pilot's own manifest declares the compatibility range the host reads.
fn declared_range() -> (String, String) {
    let source = support::PILOT_MANIFEST;
    let value: serde_json::Value = serde_json::from_str(source).unwrap();
    let range = &value["core_compatibility"];
    (
        range["min_core_version"].as_str().unwrap().to_owned(),
        range["max_core_version"].as_str().unwrap().to_owned(),
    )
}

/// The host must install the pilot with the core version that ships it.
///
/// This is the defect the review found: the manifest pinned `0.1.0` while
/// the workspace had moved to `0.2.0`, so `PluginManager::install` refused
/// the package with `CoreVersionIncompatible`. The version comes from the
/// workspace, not from a literal, so the test tracks the real core.
#[test]
fn the_host_installs_the_pilot_with_the_core_version_it_ships_with() {
    let temp = tempfile::tempdir().unwrap();
    let core = core_version();
    let source = package(temp.path());

    let host = PluginManager::new(temp.path().join("plugins"), &core);
    let installed = host.install(&source).unwrap();

    assert_eq!(installed.manifest.id, "matrix-pilot");
    assert!(
        installed.core_compatible,
        "the pilot must be compatible with the core that ships it ({core})"
    );
    assert!(!installed.enabled, "a fresh install stays disabled");
}

/// The declared range must actually contain the running core version.
///
/// This is the manifest-side half of the same defect: the install above
/// fails for a range reason, and this assertion names the range that
/// excluded the core.
#[test]
fn the_declared_range_contains_the_core_version_it_ships_with() {
    let core = core_version();
    let (minimum, maximum) = declared_range();
    assert!(
        core_compatible(&core, &declared_compatibility()),
        "the pilot's declared range {minimum}..={maximum} must contain the core it ships with ({core})"
    );
}

/// The range's upper bound is the core the pilot ships with.
///
/// A plugin must not claim compatibility with a core release that did not
/// exist when it was built. The upper bound is the running core, so a core
/// bump makes the range stale in the visible way rather than silently
/// keeping an unverified claim.
#[test]
fn the_declared_range_stays_bounded_by_the_shipping_core() {
    let core = core_version();
    let (_, maximum) = declared_range();
    assert_eq!(
        maximum, core,
        "the pilot's maximum core version must be the core it ships with"
    );
}

/// A core version outside the declared range must still be refused.
///
/// The range check keeps teeth only if it rejects. Without this test a
/// range of `0.0.0..=999.0.0` would also make the install above pass, and
/// the host would accept a core the pilot was never built against.
#[test]
fn the_host_refuses_an_incompatible_core_version() {
    let temp = tempfile::tempdir().unwrap();
    let source = package(temp.path());

    // One past the declared upper bound is outside the range by definition.
    let (_, maximum) = declared_range();
    let major: u64 = maximum.split('.').next().unwrap().parse().unwrap();
    let incompatible = format!("{}.0.0", major + 1);
    assert!(
        !core_compatible(&incompatible, &declared_compatibility()),
        "a version above the declared maximum must be outside the range"
    );

    let host = PluginManager::new(temp.path().join("plugins"), &incompatible);
    assert!(
        matches!(
            host.install(&source),
            Err(PluginError::CoreVersionIncompatible)
        ),
        "the host must refuse a package whose range excludes the running core"
    );
}

/// The pilot's lockfile must pin the workspace crates it builds against.
///
/// The pilot is built with `--locked` in the hosted gates. A lockfile that
/// still records the old workspace version makes those builds fail with
/// "cannot update the lock file", so the recorded versions have to track the
/// workspace's current version.
#[test]
fn the_lockfile_pins_the_workspace_crates_at_the_workspace_version() {
    let core = core_version();
    for crate_name in ["emo-core", "emo-plugin-host"] {
        assert_eq!(
            locked_version(crate_name),
            core,
            "the lockfile must record {crate_name} at the workspace version ({core})"
        );
    }
}

/// The compatibility helper used above reads the manifest the host reads.
fn declared_compatibility() -> emo_plugin_host::Compatibility {
    let source = support::PILOT_MANIFEST;
    let value: serde_json::Value = serde_json::from_str(source).unwrap();
    serde_json::from_value(value["core_compatibility"].clone()).unwrap()
}
