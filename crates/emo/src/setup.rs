//! Atomic Harness configuration registration (`emo setup`).
//!
//! Installs a stable copy of `emo` at `$EMO_HOME/bin/emo` (never `/tmp`)
//! and atomically registers Claude Code, Codex, and Antigravity MCP entries.

use std::fs;
use std::path::{Path, PathBuf};

use emo_daemon::EmoHome;
use serde::Serialize;
use serde_json::{Map, Value, json};
use toml_edit::{Array, DocumentMut, Item, Table, value};

#[derive(Debug, Clone, Serialize)]
pub struct SetupAction {
    pub harness: String,
    pub config_path: String,
    pub binary_path: String,
    pub status: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct SetupReport {
    pub dry_run: bool,
    pub stable_binary: String,
    pub actions: Vec<SetupAction>,
}

/// Validates that the installed binary path is stable and NEVER inside `/tmp`.
pub fn validate_stable_binary_path(path: &Path) -> Result<(), String> {
    if !path.is_absolute() {
        return Err(format!(
            "stable binary path must be absolute: {}",
            path.display()
        ));
    }
    let s = path.to_string_lossy();
    if s.starts_with("/tmp/")
        || s == "/tmp"
        || s.starts_with("/private/tmp/")
        || s == "/private/tmp"
    {
        return Err(format!(
            "refusing ephemeral /tmp path for Harness registration: {}",
            path.display()
        ));
    }
    Ok(())
}

pub fn run_setup(
    home: &EmoHome,
    user_home_override: Option<PathBuf>,
    dry_run: bool,
) -> Result<SetupReport, String> {
    let stable_bin = home.bin_dir().join("emo");
    validate_stable_binary_path(&stable_bin)?;

    if !dry_run {
        home.ensure_private_dirs()
            .map_err(|e| format!("failed to prepare EMO_HOME: {e}"))?;
        install_stable_binary(&stable_bin)?;
    }

    let has_override = user_home_override.is_some();
    let user_home = user_home_override
        .or_else(dirs::home_dir)
        .ok_or_else(|| "cannot determine user home directory".to_string())?;

    let claude_path = match std::env::var_os("CLAUDE_CONFIG_DIR") {
        Some(dir) if !dir.is_empty() && !has_override => PathBuf::from(dir).join(".claude.json"),
        _ => user_home.join(".claude.json"),
    };
    let codex_path = match std::env::var_os("CODEX_HOME") {
        Some(dir) if !dir.is_empty() && !has_override => PathBuf::from(dir).join("config.toml"),
        _ => user_home.join(".codex").join("config.toml"),
    };
    let antigravity_path = user_home
        .join(".gemini")
        .join("config")
        .join("mcp_config.json");

    let emo_home_str = home.root().to_string_lossy().to_string();
    let bin_str = stable_bin.to_string_lossy().to_string();

    let actions = vec![
        register_json_harness(
            "claude-code",
            &claude_path,
            &bin_str,
            &emo_home_str,
            dry_run,
        )?,
        register_codex_toml(&codex_path, &bin_str, &emo_home_str, dry_run)?,
        register_json_harness(
            "antigravity",
            &antigravity_path,
            &bin_str,
            &emo_home_str,
            dry_run,
        )?,
    ];

    Ok(SetupReport {
        dry_run,
        stable_binary: bin_str,
        actions,
    })
}

fn install_stable_binary(dest: &Path) -> Result<(), String> {
    let current = std::env::current_exe()
        .map_err(|e| format!("cannot locate current emo executable: {e}"))?;
    let current_canon = fs::canonicalize(&current).unwrap_or(current.clone());
    let dest_canon = fs::canonicalize(dest).ok();
    if dest_canon.as_ref() == Some(&current_canon) {
        return Ok(());
    }

    let parent = dest
        .parent()
        .ok_or_else(|| "stable binary destination has no parent".to_string())?;
    fs::create_dir_all(parent).map_err(|e| format!("failed to create bin dir: {e}"))?;

    // Atomic copy + rename avoids ETXTBSY when updating a running binary.
    let tmp = parent.join(format!(".emo.tmp.{}", std::process::id()));
    fs::copy(&current, &tmp).map_err(|e| format!("failed to copy emo binary: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("failed to chmod stable binary: {e}"))?;
    }
    fs::rename(&tmp, dest).map_err(|e| format!("failed to rename stable binary: {e}"))?;
    Ok(())
}

fn register_json_harness(
    harness: &str,
    path: &Path,
    bin: &str,
    emo_home: &str,
    dry_run: bool,
) -> Result<SetupAction, String> {
    let mut root: Value = if path.exists() {
        let raw = fs::read_to_string(path)
            .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
        if raw.trim().is_empty() {
            json!({})
        } else {
            serde_json::from_str(&raw)
                .map_err(|e| format!("invalid JSON in {}: {e}", path.display()))?
        }
    } else {
        json!({})
    };

    let obj = root
        .as_object_mut()
        .ok_or_else(|| format!("{} top-level JSON must be an object", path.display()))?;
    let servers = obj
        .entry("mcpServers".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    let servers_obj = servers
        .as_object_mut()
        .ok_or_else(|| format!("{} mcpServers must be an object", path.display()))?;

    servers_obj.insert(
        "emo".to_string(),
        json!({
            "command": bin,
            "args": ["mcp", "--actor", harness],
            "env": {
                "EMO_HOME": emo_home
            }
        }),
    );

    if !dry_run {
        let serialized = serde_json::to_string_pretty(&root)
            .map_err(|e| format!("serialize error: {e}"))?
            + "\n";
        atomic_write(path, serialized.as_bytes())?;
    }

    Ok(SetupAction {
        harness: harness.to_string(),
        config_path: path.display().to_string(),
        binary_path: bin.to_string(),
        status: if dry_run { "would_write" } else { "written" }.to_string(),
    })
}

fn register_codex_toml(
    path: &Path,
    bin: &str,
    emo_home: &str,
    dry_run: bool,
) -> Result<SetupAction, String> {
    let mut doc: DocumentMut = if path.exists() {
        let raw = fs::read_to_string(path)
            .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
        raw.parse::<DocumentMut>()
            .map_err(|e| format!("invalid TOML in {}: {e}", path.display()))?
    } else {
        DocumentMut::new()
    };

    if !doc.contains_key("mcp_servers") {
        let mut t = Table::new();
        t.set_implicit(true);
        doc["mcp_servers"] = Item::Table(t);
    }
    let mcp_servers = doc["mcp_servers"]
        .as_table_mut()
        .ok_or_else(|| format!("{} [mcp_servers] must be a table", path.display()))?;

    let mut emo_table = Table::new();
    emo_table["command"] = value(bin);
    let mut args = Array::new();
    args.push("mcp");
    args.push("--actor");
    args.push("codex");
    emo_table["args"] = value(args);

    let mut env_table = Table::new();
    env_table["EMO_HOME"] = value(emo_home);
    emo_table["env"] = Item::Table(env_table);

    mcp_servers["emo"] = Item::Table(emo_table);

    if !dry_run {
        atomic_write(path, doc.to_string().as_bytes())?;
    }

    Ok(SetupAction {
        harness: "codex".to_string(),
        config_path: path.display().to_string(),
        binary_path: bin.to_string(),
        status: if dry_run { "would_write" } else { "written" }.to_string(),
    })
}

fn atomic_write(path: &Path, data: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
    }
    let parent = path
        .parent()
        .ok_or_else(|| format!("path has no parent: {}", path.display()))?;
    let tmp_name = format!(
        ".{}.tmp.{}",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("cfg"),
        std::process::id()
    );
    let tmp_path = parent.join(tmp_name);
    {
        use std::io::Write;
        let mut f = fs::File::create(&tmp_path)
            .map_err(|e| format!("failed to create temp file {}: {e}", tmp_path.display()))?;
        f.write_all(data)
            .map_err(|e| format!("failed to write temp file: {e}"))?;
        f.sync_all()
            .map_err(|e| format!("failed to sync temp file: {e}"))?;
    }
    fs::rename(&tmp_path, path)
        .map_err(|e| format!("failed to atomically replace {}: {e}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_tmp_binary_path() {
        assert!(validate_stable_binary_path(Path::new("/tmp/emo/bin/emo")).is_err());
        assert!(validate_stable_binary_path(Path::new("/private/tmp/emo/bin/emo")).is_err());
        assert!(validate_stable_binary_path(Path::new("/Users/tester/.emo/bin/emo")).is_ok());
    }

    #[test]
    fn setup_dry_run_and_apply_in_isolated_target_dir() {
        let base = std::env::current_dir()
            .unwrap()
            .join("target")
            .join("test-setup");
        fs::create_dir_all(&base).unwrap();
        let scratch = tempfile::tempdir_in(&base).unwrap();
        let emo_home = EmoHome::new(scratch.path().join("emo-home"));
        let fake_user_home = scratch.path().join("user-home");
        fs::create_dir_all(&fake_user_home).unwrap();

        let dry = run_setup(&emo_home, Some(fake_user_home.clone()), true).unwrap();
        assert!(dry.dry_run);
        assert_eq!(dry.actions.len(), 3);
        assert!(!fake_user_home.join(".claude.json").exists());
        assert!(!emo_home.bin_dir().join("emo").exists());

        let applied = run_setup(&emo_home, Some(fake_user_home.clone()), false).unwrap();
        assert!(!applied.dry_run);
        assert!(emo_home.bin_dir().join("emo").is_file());

        let claude: Value =
            serde_json::from_str(&fs::read_to_string(fake_user_home.join(".claude.json")).unwrap())
                .unwrap();
        assert_eq!(
            claude["mcpServers"]["emo"]["command"].as_str(),
            Some(applied.stable_binary.as_str())
        );

        let codex = fs::read_to_string(fake_user_home.join(".codex/config.toml")).unwrap();
        assert!(codex.contains("[mcp_servers.emo]"));
        assert!(codex.contains(&applied.stable_binary));

        let agy: Value = serde_json::from_str(
            &fs::read_to_string(fake_user_home.join(".gemini/config/mcp_config.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            agy["mcpServers"]["emo"]["args"],
            json!(["mcp", "--actor", "antigravity"])
        );
    }
}
