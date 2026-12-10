//! Per-plugin isolated secret store (`$EMO_HOME/secrets/<plugin_id>.json`, 0600).
//!
//! Security invariants:
//! - Secrets live strictly under `$EMO_HOME/secrets/<plugin_id>.json` (`0600`)
//!   inside a `0700` `$EMO_HOME/secrets/` directory.
//! - Secrets are NEVER stored in `plugin.json`, `facts.db`, or logs.
//! - Management APIs (`set_plugin_secrets`, `clear_plugin_secrets`, `inspect_plugin_secrets`)
//!   are write-only / metadata-only: they NEVER echo secret values back over IPC or UI.
//! - When spawning plugin A, `PluginHost` loads ONLY `$EMO_HOME/secrets/A.json`
//!   so plugin A NEVER receives plugin B's secrets.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use emo_proto::PluginSecretStatus;
use zeroize::Zeroizing;

use crate::paths::{ensure_dir_0700, write_private_file_atomic};
use crate::{DaemonError, EmoHome};

const MAX_KEYS_PER_PLUGIN: usize = 64;
const MAX_SECRET_VALUE_BYTES: usize = 16 * 1024;

pub fn validate_plugin_slug(plugin_id: &str) -> Result<(), DaemonError> {
    let bytes = plugin_id.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 {
        return Err(DaemonError::InvalidInput(
            "plugin_id length must be 1..=64".into(),
        ));
    }
    if !matches!(bytes[0], b'a'..=b'z' | b'0'..=b'9') {
        return Err(DaemonError::InvalidInput(
            "plugin_id must start with [a-z0-9]".into(),
        ));
    }
    if !bytes
        .iter()
        .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_'))
    {
        return Err(DaemonError::InvalidInput(
            "plugin_id contains invalid characters".into(),
        ));
    }
    Ok(())
}

pub fn validate_env_key(key: &str) -> Result<(), DaemonError> {
    let bytes = key.as_bytes();
    if bytes.is_empty() || bytes.len() > 128 {
        return Err(DaemonError::InvalidInput(format!(
            "invalid secret env var name `{key}`"
        )));
    }
    if !matches!(bytes[0], b'A'..=b'Z' | b'_') {
        return Err(DaemonError::InvalidInput(format!(
            "secret env var name must start with [A-Z_]: `{key}`"
        )));
    }
    if !bytes
        .iter()
        .all(|b| matches!(b, b'A'..=b'Z' | b'0'..=b'9' | b'_'))
    {
        return Err(DaemonError::InvalidInput(format!(
            "secret env var name must be uppercase ASCII [A-Z0-9_]: `{key}`"
        )));
    }
    Ok(())
}

pub fn secret_file_path(home: &EmoHome, plugin_id: &str) -> Result<PathBuf, DaemonError> {
    validate_plugin_slug(plugin_id)?;
    Ok(home.secrets_dir().join(format!("{plugin_id}.json")))
}

/// Loads all secrets strictly for `plugin_id` from `$EMO_HOME/secrets/<plugin_id>.json`.
/// Returns an empty map if no secret file exists for this plugin.
/// Refuses symlinks to prevent traversal outside `$EMO_HOME/secrets/`.
pub fn load_plugin_secrets(
    home: &EmoHome,
    plugin_id: &str,
) -> Result<BTreeMap<String, Zeroizing<String>>, DaemonError> {
    let path = secret_file_path(home, plugin_id)?;
    let meta = match fs::symlink_metadata(&path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(e) => return Err(DaemonError::Io(e)),
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(DaemonError::Plugin(format!(
            "secret file for plugin `{plugin_id}` must be a regular non-symlink file"
        )));
    }

    let raw = Zeroizing::new(fs::read_to_string(&path)?);
    let parsed: BTreeMap<String, String> = serde_json::from_str(&raw).map_err(|_| {
        // Never echo parse error contents that might contain secret fragments.
        DaemonError::Plugin(format!(
            "corrupted secret store file for plugin `{plugin_id}`"
        ))
    })?;

    let mut out = BTreeMap::new();
    for (k, v) in parsed {
        if validate_env_key(&k).is_ok() && !v.is_empty() && v.len() <= MAX_SECRET_VALUE_BYTES {
            out.insert(k, Zeroizing::new(v));
        }
    }
    Ok(out)
}

/// Write-only update to `$EMO_HOME/secrets/<plugin_id>.json` (`0600`).
/// Never returns secret values — only configured env key names and boolean `configured`.
pub fn set_plugin_secrets(
    home: &EmoHome,
    plugin_id: &str,
    entries: BTreeMap<String, String>,
    merge: bool,
) -> Result<PluginSecretStatus, DaemonError> {
    validate_plugin_slug(plugin_id)?;
    ensure_dir_0700(home.root())?;
    ensure_dir_0700(&home.secrets_dir())?;

    let mut target: BTreeMap<String, Zeroizing<String>> = if merge {
        load_plugin_secrets(home, plugin_id)?
    } else {
        BTreeMap::new()
    };

    for (key, value) in entries {
        validate_env_key(&key)?;
        if value.is_empty() {
            if merge {
                target.remove(&key);
                continue;
            }
            return Err(DaemonError::InvalidInput(format!(
                "secret value for `{key}` must not be empty"
            )));
        }
        if value.len() > MAX_SECRET_VALUE_BYTES {
            return Err(DaemonError::InvalidInput(format!(
                "secret value for `{key}` exceeds {MAX_SECRET_VALUE_BYTES} bytes"
            )));
        }
        if value.bytes().any(|b| b == 0) {
            return Err(DaemonError::InvalidInput(format!(
                "secret value for `{key}` must not contain NUL bytes"
            )));
        }
        target.insert(key, Zeroizing::new(value));
    }

    if target.len() > MAX_KEYS_PER_PLUGIN {
        return Err(DaemonError::InvalidInput(format!(
            "too many secret keys for plugin `{plugin_id}` (max {MAX_KEYS_PER_PLUGIN})"
        )));
    }

    let path = secret_file_path(home, plugin_id)?;
    if target.is_empty() {
        if path.exists() {
            fs::remove_file(&path)?;
        }
        return Ok(PluginSecretStatus {
            plugin_id: plugin_id.to_string(),
            configured: false,
            configured_keys: Vec::new(),
        });
    }

    let mut plain_map = BTreeMap::new();
    for (k, v) in &target {
        plain_map.insert(k.as_str(), v.as_str());
    }
    let serialized = Zeroizing::new(serde_json::to_vec_pretty(&plain_map)?);
    write_private_file_atomic(&path, &serialized)?;

    let configured_keys: Vec<String> = target.keys().cloned().collect();
    Ok(PluginSecretStatus {
        plugin_id: plugin_id.to_string(),
        configured: !configured_keys.is_empty(),
        configured_keys,
    })
}

/// Removes `$EMO_HOME/secrets/<plugin_id>.json` if present.
pub fn clear_plugin_secrets(
    home: &EmoHome,
    plugin_id: &str,
) -> Result<PluginSecretStatus, DaemonError> {
    let path = secret_file_path(home, plugin_id)?;
    match fs::remove_file(&path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(DaemonError::Io(e)),
    }
    Ok(PluginSecretStatus {
        plugin_id: plugin_id.to_string(),
        configured: false,
        configured_keys: Vec::new(),
    })
}

/// Inspects which env var names are configured for `plugin_id` (NEVER returns values).
pub fn inspect_plugin_secrets(
    home: &EmoHome,
    plugin_id: &str,
) -> Result<PluginSecretStatus, DaemonError> {
    let secrets = load_plugin_secrets(home, plugin_id)?;
    let configured_keys: Vec<String> = secrets.keys().cloned().collect();
    Ok(PluginSecretStatus {
        plugin_id: plugin_id.to_string(),
        configured: !configured_keys.is_empty(),
        configured_keys,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_store_permissions_write_only_and_isolation() {
        let tmp = tempfile::tempdir().unwrap();
        let home = EmoHome::new(tmp.path().join("emo-home"));

        let mut a = BTreeMap::new();
        a.insert("EMO_ALPHA_SECRET".into(), "ALPHA_SECRET_VALUE_999".into());
        let st_a = set_plugin_secrets(&home, "alpha", a, false).unwrap();
        assert!(st_a.configured);
        assert_eq!(st_a.configured_keys, vec!["EMO_ALPHA_SECRET"]);

        let mut b = BTreeMap::new();
        b.insert("EMO_BETA_SECRET".into(), "BETA_SECRET_VALUE_888".into());
        let st_b = set_plugin_secrets(&home, "beta", b, false).unwrap();
        assert!(st_b.configured);
        assert_eq!(st_b.configured_keys, vec!["EMO_BETA_SECRET"]);

        // Status JSON never leaks secret values.
        let st_json = serde_json::to_string(&st_a).unwrap();
        assert!(!st_json.contains("ALPHA_SECRET_VALUE_999"));

        // Strictly isolated per plugin.
        let loaded_a = load_plugin_secrets(&home, "alpha").unwrap();
        assert_eq!(loaded_a.len(), 1);
        assert_eq!(
            loaded_a["EMO_ALPHA_SECRET"].as_str(),
            "ALPHA_SECRET_VALUE_999"
        );
        assert!(!loaded_a.contains_key("EMO_BETA_SECRET"));

        // Verify strict 0700 dir and 0600 file permissions on Unix.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir_mode = fs::metadata(home.secrets_dir())
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            let file_mode = fs::metadata(secret_file_path(&home, "alpha").unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(dir_mode, 0o700);
            assert_eq!(file_mode, 0o600);
        }

        // Merge preserves existing keys and adds new ones.
        let mut a_extra = BTreeMap::new();
        a_extra.insert("EMO_ALPHA_EXTRA".into(), "EXTRA_VAL".into());
        let st_merged = set_plugin_secrets(&home, "alpha", a_extra, true).unwrap();
        assert_eq!(
            st_merged.configured_keys,
            vec!["EMO_ALPHA_EXTRA", "EMO_ALPHA_SECRET"]
        );

        // Clear removes file cleanly.
        let cleared = clear_plugin_secrets(&home, "alpha").unwrap();
        assert!(!cleared.configured);
        assert!(cleared.configured_keys.is_empty());
        assert!(load_plugin_secrets(&home, "alpha").unwrap().is_empty());

        // Path traversal rejected.
        assert!(secret_file_path(&home, "../escape").is_err());
        assert!(secret_file_path(&home, "bad/id").is_err());
    }
}
