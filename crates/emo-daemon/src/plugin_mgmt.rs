use std::fs;
use std::path::{Path, PathBuf};

use emo_proto::{PluginInfo, PluginManifest, resolve_host_apps_icon};

use crate::secrets::inspect_plugin_secrets;
use crate::{DaemonError, EmoHome};

#[derive(Debug, Clone)]
pub struct InstalledPlugin {
    pub manifest: PluginManifest,
    pub dir: PathBuf,
    pub entrypoint_path: PathBuf,
    pub enabled: bool,
}

/// Validates and loads a plugin package from a directory without following symlinks.
pub fn load_plugin_dir(dir: &Path) -> Result<InstalledPlugin, DaemonError> {
    let manifest_path = dir.join("plugin.json");
    let raw = fs::read_to_string(&manifest_path)
        .map_err(|e| DaemonError::Plugin(format!("failed to read plugin.json: {e}")))?;
    let manifest: PluginManifest = serde_json::from_str(&raw)
        .map_err(|e| DaemonError::Plugin(format!("invalid plugin.json: {e}")))?;
    manifest.validate()?;

    let dir_name = dir
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| DaemonError::Plugin("invalid plugin directory name".into()))?;
    if dir_name != manifest.id {
        return Err(DaemonError::Plugin(format!(
            "plugin directory name `{dir_name}` does not match manifest id `{}`",
            manifest.id
        )));
    }

    let entrypoint_path = resolve_safe_entrypoint(dir, &manifest.entrypoint)?;
    let enabled = dir.join("enabled").exists();

    Ok(InstalledPlugin {
        manifest,
        dir: dir.to_path_buf(),
        entrypoint_path,
        enabled,
    })
}

fn resolve_safe_entrypoint(dir: &Path, rel: &str) -> Result<PathBuf, DaemonError> {
    let segments: Vec<&str> = rel.split('/').collect();
    let mut current = dir.to_path_buf();
    for (idx, segment) in segments.iter().enumerate() {
        let is_last = idx + 1 == segments.len();
        #[cfg(windows)]
        let next = {
            let candidate = current.join(segment);
            if is_last && !candidate.exists() && !segment.to_ascii_lowercase().ends_with(".exe") {
                let exe_candidate = current.join(format!("{segment}.exe"));
                if exe_candidate.exists() {
                    exe_candidate
                } else {
                    candidate
                }
            } else {
                candidate
            }
        };
        #[cfg(not(windows))]
        let next = {
            let _ = is_last;
            current.join(segment)
        };

        let meta = fs::symlink_metadata(&next).map_err(|e| {
            DaemonError::Plugin(format!("entrypoint component `{segment}` invalid: {e}"))
        })?;
        if meta.file_type().is_symlink() {
            return Err(DaemonError::Plugin(format!(
                "entrypoint must not traverse symlink `{segment}`"
            )));
        }
        current = next;
    }
    let meta = fs::symlink_metadata(&current)?;
    if !meta.is_file() {
        return Err(DaemonError::Plugin(
            "entrypoint must be a regular file".into(),
        ));
    }
    Ok(current)
}

pub fn list_installed_plugins(home: &EmoHome) -> Result<Vec<InstalledPlugin>, DaemonError> {
    let plugins_dir = home.plugins_dir();
    if !plugins_dir.exists() {
        return Ok(Vec::new());
    }
    let mut list = Vec::new();
    for entry in fs::read_dir(&plugins_dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() && path.join("plugin.json").is_file() {
            match load_plugin_dir(&path) {
                Ok(plugin) => list.push(plugin),
                Err(err) => {
                    tracing::warn!(
                        dir = %path.display(),
                        error = %err,
                        "skipping invalid installed plugin directory"
                    );
                }
            }
        }
    }
    list.sort_by(|a, b| a.manifest.id.cmp(&b.manifest.id));
    Ok(list)
}

/// Installs a local plugin package directory into `$EMO_HOME/plugins/<id>/`.
/// Installed plugins are disabled by default and require explicit `enable`.
pub fn install_plugin(home: &EmoHome, source_dir: &Path) -> Result<PluginInfo, DaemonError> {
    home.ensure_private_dirs()?;
    let manifest_path = source_dir.join("plugin.json");
    let raw = fs::read_to_string(&manifest_path)
        .map_err(|e| DaemonError::Plugin(format!("cannot read source plugin.json: {e}")))?;
    let manifest: PluginManifest = serde_json::from_str(&raw)
        .map_err(|e| DaemonError::Plugin(format!("invalid source plugin.json: {e}")))?;
    manifest.validate()?;

    let src_entry = resolve_safe_entrypoint(source_dir, &manifest.entrypoint)?;

    let dest_dir = home.plugins_dir().join(&manifest.id);
    if dest_dir.exists() {
        fs::remove_dir_all(&dest_dir)?;
    }
    fs::create_dir_all(&dest_dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&dest_dir, fs::Permissions::from_mode(0o700))?;
    }

    fs::write(dest_dir.join("plugin.json"), raw.as_bytes())?;

    let rel_entry = src_entry
        .strip_prefix(source_dir)
        .unwrap_or_else(|_| Path::new(&manifest.entrypoint));
    let dest_entry = dest_dir.join(rel_entry);
    if let Some(parent) = dest_entry.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::copy(&src_entry, &dest_entry)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&dest_entry, fs::Permissions::from_mode(0o755))?;
    }

    let icon = resolve_host_apps_icon(&manifest.host_apps);
    let secret_status = inspect_plugin_secrets(home, &manifest.id).ok();
    Ok(PluginInfo {
        id: manifest.id,
        channel_id: manifest.channel_id,
        display_name: manifest.display_name,
        version: manifest.version,
        enabled: false,
        connected: false,
        capabilities: manifest.capabilities,
        required_env: manifest.required_env,
        optional_env: manifest.optional_env,
        configured: secret_status.as_ref().is_some_and(|s| s.configured),
        configured_keys: secret_status.map(|s| s.configured_keys).unwrap_or_default(),
        last_error: None,
        actions: manifest.actions,
        icon,
    })
}

pub fn enable_plugin(home: &EmoHome, plugin_id: &str) -> Result<PluginInfo, DaemonError> {
    let dir = home.plugins_dir().join(plugin_id);
    let installed = load_plugin_dir(&dir)?;
    fs::write(dir.join("enabled"), b"1\n")?;
    let icon = resolve_host_apps_icon(&installed.manifest.host_apps);
    let secret_status = inspect_plugin_secrets(home, &installed.manifest.id).ok();
    Ok(PluginInfo {
        id: installed.manifest.id,
        channel_id: installed.manifest.channel_id,
        display_name: installed.manifest.display_name,
        version: installed.manifest.version,
        enabled: true,
        connected: false,
        capabilities: installed.manifest.capabilities,
        required_env: installed.manifest.required_env,
        optional_env: installed.manifest.optional_env,
        configured: secret_status.as_ref().is_some_and(|s| s.configured),
        configured_keys: secret_status.map(|s| s.configured_keys).unwrap_or_default(),
        last_error: None,
        actions: installed.manifest.actions,
        icon,
    })
}

pub fn disable_plugin(home: &EmoHome, plugin_id: &str) -> Result<PluginInfo, DaemonError> {
    let dir = home.plugins_dir().join(plugin_id);
    let installed = load_plugin_dir(&dir)?;
    let marker = dir.join("enabled");
    if marker.exists() {
        fs::remove_file(marker)?;
    }
    let icon = resolve_host_apps_icon(&installed.manifest.host_apps);
    let secret_status = inspect_plugin_secrets(home, &installed.manifest.id).ok();
    Ok(PluginInfo {
        id: installed.manifest.id,
        channel_id: installed.manifest.channel_id,
        display_name: installed.manifest.display_name,
        version: installed.manifest.version,
        enabled: false,
        connected: false,
        capabilities: installed.manifest.capabilities,
        required_env: installed.manifest.required_env,
        optional_env: installed.manifest.optional_env,
        configured: secret_status.as_ref().is_some_and(|s| s.configured),
        configured_keys: secret_status.map(|s| s.configured_keys).unwrap_or_default(),
        last_error: None,
        actions: installed.manifest.actions,
        icon,
    })
}

pub fn remove_plugin(home: &EmoHome, plugin_id: &str) -> Result<(), DaemonError> {
    let dir = home.plugins_dir().join(plugin_id);
    let _ = load_plugin_dir(&dir)?;
    fs::remove_dir_all(&dir)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plugin_install_is_disabled_by_default_and_lifecycle_works() {
        let tmp = tempfile::tempdir().unwrap();
        let home = EmoHome::new(tmp.path().join("home"));
        let pkg = tmp.path().join("pkg");
        fs::create_dir_all(pkg.join("bin")).unwrap();
        fs::write(pkg.join("bin/demo"), b"#!/bin/sh\n").unwrap();
        fs::write(
            pkg.join("plugin.json"),
            r#"{
                "manifest_version": 1,
                "id": "demo",
                "channel_id": "demo",
                "display_name": "Demo",
                "version": "0.1.0",
                "protocol_version": 1,
                "entrypoint": "bin/demo",
                "capabilities": ["receive_text"]
            }"#,
        )
        .unwrap();

        let installed = install_plugin(&home, &pkg).unwrap();
        assert!(!installed.enabled);

        let enabled = enable_plugin(&home, "demo").unwrap();
        assert!(enabled.enabled);

        let disabled = disable_plugin(&home, "demo").unwrap();
        assert!(!disabled.enabled);

        remove_plugin(&home, "demo").unwrap();
        assert!(list_installed_plugins(&home).unwrap().is_empty());
    }
}
