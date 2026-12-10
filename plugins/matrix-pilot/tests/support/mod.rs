//! Shared helpers for the pilot's integration tests.
//!
//! The pilot is built outside the root workspace, so the running core
//! version is not reachable through `CARGO_PKG_VERSION`: that names the
//! pilot's own package version. The core version is therefore read from the
//! root workspace manifest, which is the version the daemon reports as the
//! running core. Reading it keeps a test from hardcoding a version literal
//! that silently drifts away from the core the pilot actually ships with.
//!
//! The helpers are shared by more than one integration test binary, so a
//! helper that one binary does not use is not dead code there.

#![allow(dead_code)]

use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

/// The pilot binary built for this test run.
pub const BINARY: &str = env!("CARGO_BIN_EXE_emo-plugin-matrix-pilot");

/// The checked-in pilot manifest, with the integrity digest still templated.
pub const PILOT_MANIFEST: &str = include_str!("../../plugin.json.in");

/// The root workspace manifest that stamps the version on every workspace
/// crate, including `emo-core`, `emo-plugin-host` and the daemon.
fn workspace_manifest() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("the pilot package must live under plugins/")
        .join("Cargo.toml")
}

/// The pilot's own lockfile.
fn lockfile() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.lock")
}

/// The version the root workspace stamps on every workspace crate.
///
/// This is the version the daemon reports as the running core, so it is the
/// version a channel manifest has to accept for the host to install it.
pub fn core_version() -> String {
    let source = std::fs::read_to_string(workspace_manifest()).unwrap();
    let document: toml_edit::DocumentMut = source.parse().unwrap();
    document
        .get("workspace")
        .and_then(toml_edit::Item::as_table_like)
        .and_then(|table| table.get("package"))
        .and_then(toml_edit::Item::as_table_like)
        .and_then(|table| table.get("version"))
        .and_then(toml_edit::Item::as_str)
        .expect("the root workspace must declare workspace.package.version")
        .to_owned()
}

/// Build a package directory that holds the real pilot binary and the pilot
/// manifest with its integrity digest filled in.
///
/// The result is the same package shape the host installs: a manifest and
/// one relative entrypoint, never a symlink or a shell fragment.
pub fn package(root: &Path) -> PathBuf {
    let source = root.join("package");
    std::fs::create_dir_all(source.join("bin")).unwrap();
    let entrypoint = source.join("bin/emo-plugin-matrix-pilot");
    std::fs::copy(BINARY, &entrypoint).unwrap();
    let digest = Sha256::digest(std::fs::read(&entrypoint).unwrap());
    std::fs::write(
        source.join("plugin.json"),
        PILOT_MANIFEST.replace("@SHA256@", &format!("{digest:x}")),
    )
    .unwrap();
    source
}

/// The locked version of one workspace crate the pilot depends on.
///
/// The lockfile pins the workspace crates it builds against. If it records a
/// different version than the workspace declares, the pilot is built against
/// a stale core and `--locked` builds refuse to proceed.
pub fn locked_version(crate_name: &str) -> String {
    let source = std::fs::read_to_string(lockfile()).unwrap();
    let document: toml_edit::DocumentMut = source.parse().unwrap();
    let packages = document
        .get("package")
        .and_then(toml_edit::Item::as_array_of_tables)
        .expect("a lockfile must carry a package array");
    packages
        .iter()
        .find(|entry| {
            entry
                .get("name")
                .and_then(toml_edit::Item::as_str)
                .is_some_and(|name| name == crate_name)
        })
        .and_then(|entry| entry.get("version"))
        .and_then(toml_edit::Item::as_str)
        .unwrap_or_else(|| panic!("the lockfile must record {crate_name}"))
        .to_owned()
}
