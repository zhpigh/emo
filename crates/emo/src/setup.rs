//! Atomic Harness configuration registration (`emo setup`).
//!
//! Installs a stable copy of `emo` at `$EMO_HOME/bin/emo` (never `/tmp`),
//! atomically registers Claude Code, Codex, and Antigravity MCP entries,
//! and installs the portable `SKILL.md` into each Harness skill directory.

use std::fs;
use std::path::{Path, PathBuf};

use emo_daemon::{EmoHome, list_installed_plugins};
use serde::Serialize;
use serde_json::{Map, Value, json};
use toml_edit::{Array, DocumentMut, Item, Table, value};

pub const EMBEDDED_SKILL_MD: &str = include_str!("SKILL.md");

#[derive(Debug, Clone, Serialize)]
pub struct SetupAction {
    pub harness: String,
    pub config_path: String,
    pub binary_path: String,
    pub status: String,
    pub skill_path: String,
    pub skill_status: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct SkillInstallAction {
    pub harness: String,
    pub skill_path: String,
    pub status: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct DiscoverySummary {
    pub emo_home: String,
    pub daemon_socket_present: bool,
    pub installed_plugins: Vec<String>,
    pub quick_commands: Vec<&'static str>,
    pub boundaries: Vec<&'static str>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SetupReport {
    pub dry_run: bool,
    pub stable_binary: String,
    pub actions: Vec<SetupAction>,
    pub skills: Vec<SkillInstallAction>,
    pub discovery: DiscoverySummary,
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
    let stable_bin = home
        .bin_dir()
        .join(format!("emo{}", std::env::consts::EXE_SUFFIX));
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

    let claude_dir = match std::env::var_os("CLAUDE_CONFIG_DIR") {
        Some(dir) if !dir.is_empty() && !has_override => PathBuf::from(dir),
        _ => user_home.join(".claude"),
    };
    let claude_path = match std::env::var_os("CLAUDE_CONFIG_DIR") {
        Some(dir) if !dir.is_empty() && !has_override => PathBuf::from(dir).join(".claude.json"),
        _ => user_home.join(".claude.json"),
    };
    let claude_skill_path = claude_dir.join("skills").join("emo").join("SKILL.md");

    let codex_dir = match std::env::var_os("CODEX_HOME") {
        Some(dir) if !dir.is_empty() && !has_override => PathBuf::from(dir),
        _ => user_home.join(".codex"),
    };
    let codex_path = codex_dir.join("config.toml");
    let codex_skill_path = codex_dir.join("skills").join("emo").join("SKILL.md");

    let antigravity_dir = user_home.join(".gemini").join("config");
    let antigravity_path = antigravity_dir.join("mcp_config.json");
    let antigravity_skill_path = antigravity_dir.join("skills").join("emo").join("SKILL.md");

    let emo_home_str = home.root().to_string_lossy().to_string();
    let bin_str = stable_bin.to_string_lossy().to_string();

    let claude_skill = install_skill("claude-code", &claude_skill_path, dry_run)?;
    let codex_skill = install_skill("codex", &codex_skill_path, dry_run)?;
    let agy_skill = install_skill("antigravity", &antigravity_skill_path, dry_run)?;

    let actions = vec![
        register_json_harness(
            "claude-code",
            &claude_path,
            &bin_str,
            &emo_home_str,
            &claude_skill,
            dry_run,
        )?,
        register_codex_toml(&codex_path, &bin_str, &emo_home_str, &codex_skill, dry_run)?,
        register_json_harness(
            "antigravity",
            &antigravity_path,
            &bin_str,
            &emo_home_str,
            &agy_skill,
            dry_run,
        )?,
    ];
    let skills = vec![claude_skill, codex_skill, agy_skill];
    let installed_plugins = list_installed_plugins(home)
        .map(|list| {
            list.into_iter()
                .map(|p| p.manifest.channel_id)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let discovery = DiscoverySummary {
        emo_home: emo_home_str,
        daemon_socket_present: home.socket_path().exists(),
        installed_plugins,
        quick_commands: vec![
            "emo status --json",
            "emo channels --json",
            "emo conversations --json",
            "emo contacts --json",
            "emo fetch --channel <ch> --conversation <id> --json",
            "emo approvals --json",
            "emo scope get --json",
            "emo batch --actor <id>",
            "emo rpc --actor <id>",
            "emo mcp --actor <id>",
            "emo schema",
        ],
        boundaries: vec![
            "zero_disk_body_and_avatar",
            "local_unix_socket_ipc_only",
            "explicit_human_approval_required",
            "server_side_actor_enforcement",
        ],
    };

    Ok(SetupReport {
        dry_run,
        stable_binary: bin_str,
        actions,
        skills,
        discovery,
    })
}

fn install_skill(harness: &str, path: &Path, dry_run: bool) -> Result<SkillInstallAction, String> {
    if !dry_run {
        atomic_write(path, EMBEDDED_SKILL_MD.as_bytes())?;
    }
    Ok(SkillInstallAction {
        harness: harness.to_string(),
        skill_path: path.display().to_string(),
        status: if dry_run { "would_write" } else { "written" }.to_string(),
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
    #[cfg(not(unix))]
    if dest.exists() {
        let _ = fs::remove_file(dest);
    }
    fs::rename(&tmp, dest).map_err(|e| format!("failed to rename stable binary: {e}"))?;
    Ok(())
}

fn register_json_harness(
    harness: &str,
    path: &Path,
    bin: &str,
    emo_home: &str,
    skill: &SkillInstallAction,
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
        skill_path: skill.skill_path.clone(),
        skill_status: skill.status.clone(),
    })
}

fn register_codex_toml(
    path: &Path,
    bin: &str,
    emo_home: &str,
    skill: &SkillInstallAction,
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
        skill_path: skill.skill_path.clone(),
        skill_status: skill.status.clone(),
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
    #[cfg(not(unix))]
    if path.exists() {
        let _ = fs::remove_file(path);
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
        #[cfg(windows)]
        let valid = Path::new(r"C:\Users\tester\.emo\bin\emo.exe");
        #[cfg(not(windows))]
        let valid = Path::new("/Users/tester/.emo/bin/emo");
        assert!(validate_stable_binary_path(valid).is_ok());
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
        assert_eq!(dry.skills.len(), 3);
        assert!(dry.skills.iter().all(|s| s.status == "would_write"));
        assert!(!fake_user_home.join(".claude.json").exists());
        assert!(!fake_user_home.join(".claude/skills/emo/SKILL.md").exists());
        assert!(!fake_user_home.join(".codex/skills/emo/SKILL.md").exists());
        assert!(
            !fake_user_home
                .join(".gemini/config/skills/emo/SKILL.md")
                .exists()
        );
        let expected_bin = emo_home
            .bin_dir()
            .join(format!("emo{}", std::env::consts::EXE_SUFFIX));
        assert!(!expected_bin.exists());

        let applied = run_setup(&emo_home, Some(fake_user_home.clone()), false).unwrap();
        assert!(!applied.dry_run);
        assert!(expected_bin.is_file());
        assert_eq!(applied.skills.len(), 3);
        assert!(applied.skills.iter().all(|s| s.status == "written"));

        for rel in [
            ".claude/skills/emo/SKILL.md",
            ".codex/skills/emo/SKILL.md",
            ".gemini/config/skills/emo/SKILL.md",
        ] {
            let content = fs::read_to_string(fake_user_home.join(rel)).unwrap();
            assert_eq!(content, EMBEDDED_SKILL_MD, "mismatch for {rel}");
        }

        let claude: Value =
            serde_json::from_str(&fs::read_to_string(fake_user_home.join(".claude.json")).unwrap())
                .unwrap();
        assert_eq!(
            claude["mcpServers"]["emo"]["command"].as_str(),
            Some(applied.stable_binary.as_str())
        );

        let codex = fs::read_to_string(fake_user_home.join(".codex/config.toml")).unwrap();
        assert!(codex.contains("[mcp_servers.emo]"));
        let codex_doc: DocumentMut = codex.parse().unwrap();
        assert_eq!(
            codex_doc["mcp_servers"]["emo"]["command"].as_str(),
            Some(applied.stable_binary.as_str())
        );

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
