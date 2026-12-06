use std::{
    collections::BTreeMap,
    path::{Component, Path, PathBuf},
};

use anyhow::{Result, anyhow, ensure};

/// Only explicit, user-scope local stdio adapters belong in the registry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    ClaudeJson,
    CodexToml,
    IncludeToolsJson,
    KimiJson,
    ClineJson,
    OpenHandsJson,
    CursorJson,
    JunieJson,
    FactoryDroidJson,
    AmpJson,
    OpenCodeJson,
    ContinueYaml,
    ZedJson,
    DevinJson,
    RooJson,
    CodewhaleJson,
    JcodeJson,
    DeepCodeJson,
    OhMyPiJson,
    GrokToml,
}

#[derive(Debug)]
pub struct HarnessAdapter {
    pub id: &'static str,
    pub label: &'static str,
    pub binary: &'static str,
    /// Relative to user home. Never a workspace path.
    pub file: &'static str,
    pub format: Format,
    pub docs_url: &'static str,
    pub location_override: Option<&'static str>,
    /// Adapter artifact and plugin contract versions are deliberately separate.
    pub adapter_version: &'static str,
    pub api_version: u32,
    pub protocol_version: u32,
    pub core_min_version: &'static str,
    pub core_max_version: &'static str,
    pub capabilities: &'static [&'static str],
    pub verification: &'static str,
}

#[derive(Default, Debug, Clone)]
pub struct InstallContext {
    pub user_home: PathBuf,
    pub overrides: BTreeMap<&'static str, PathBuf>,
    pub path_entries: Vec<PathBuf>,
}

pub struct McpServerSpec<'a> {
    pub command: &'a Path,
    pub emo_home: &'a Path,
}

fn normalize_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if normalized.file_name().is_some() {
                    normalized.pop();
                } else if normalized.as_os_str().is_empty() {
                    normalized.push("..");
                }
            }
            _ => normalized.push(component.as_os_str()),
        }
    }
    normalized
}

/// Match Node's `path.join(home, value)`: an absolute-looking second path is
/// still appended to home, and `.`/`..` segments are normalized lexically.
fn join_home_relative(home: &Path, value: &Path) -> PathBuf {
    let mut joined = home.to_path_buf();
    for component in value.components() {
        if !matches!(component, Component::RootDir | Component::Prefix(_)) {
            joined.push(component.as_os_str());
        }
    }
    normalize_path(&joined)
}

fn is_default_profile(value: &str) -> bool {
    let normalized = value.trim();
    normalized.is_empty() || normalized == "default"
}

fn is_representable_path(path: &Path) -> bool {
    path.to_str().is_some_and(|value| !value.contains('\0'))
}

fn normalize_profile_name(value: &str) -> Option<&str> {
    let normalized = value.trim();
    if is_default_profile(normalized) {
        return None;
    }
    let bytes = normalized.as_bytes();
    if !(1..=64).contains(&bytes.len())
        || !(bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        || bytes.last() == Some(&b'.')
        || !bytes.iter().all(|byte| {
            byte.is_ascii_lowercase()
                || byte.is_ascii_digit()
                || matches!(*byte, b'.' | b'_' | b'-')
        })
    {
        return None;
    }
    let basename = normalized.split('.').next().unwrap_or_default();
    let reserved = matches!(basename, "con" | "prn" | "aux" | "nul")
        || [("com", b'0'..=b'9'), ("lpt", b'0'..=b'9')]
            .into_iter()
            .any(|(prefix, digits)| {
                basename.strip_prefix(prefix).is_some_and(|suffix| {
                    suffix.len() == 1 && digits.contains(&suffix.as_bytes()[0])
                })
            });
    (!reserved).then_some(normalized)
}

impl HarnessAdapter {
    fn custom_path<'a>(&self, context: &'a InstallContext) -> Option<&'a PathBuf> {
        self.location_override
            .and_then(|name| context.overrides.get(name))
    }

    fn has_location_override(&self, context: &InstallContext) -> bool {
        if self.format == Format::OhMyPiJson {
            [
                "PI_CONFIG_DIR",
                "PI_CODING_AGENT_DIR",
                "OMP_PROFILE",
                "PI_PROFILE",
            ]
            .into_iter()
            .any(|name| context.overrides.contains_key(name))
        } else {
            self.custom_path(context).is_some()
        }
    }

    fn oh_my_pi_profile<'a>(&self, context: &'a InstallContext) -> Option<&'a str> {
        let value = context
            .overrides
            .get("OMP_PROFILE")
            .or_else(|| context.overrides.get("PI_PROFILE"))?;
        normalize_profile_name(value.to_str()?)
    }

    /// Validate selectors whose values are not ordinary absolute path overrides.
    /// Invalid values must abort setup before a path can be reported as active.
    pub fn validate_overrides(&self, context: &InstallContext) -> Result<()> {
        if self.format != Format::OhMyPiJson {
            return Ok(());
        }
        if let Some(config_dir) = context.overrides.get("PI_CONFIG_DIR") {
            ensure!(
                is_representable_path(config_dir),
                "invalid oh-my-pi mcp.json config selector"
            );
        }
        let selected_profile = context
            .overrides
            .get("OMP_PROFILE")
            .or_else(|| context.overrides.get("PI_PROFILE"));
        if let Some(profile) = selected_profile {
            ensure!(
                profile.to_str().is_some_and(|value| {
                    is_default_profile(value) || normalize_profile_name(value).is_some()
                }),
                "invalid oh-my-pi mcp.json profile selector"
            );
        }
        if self.oh_my_pi_profile(context).is_none()
            && let Some(agent_dir) = context.overrides.get("PI_CODING_AGENT_DIR")
            && !agent_dir.as_os_str().is_empty()
        {
            ensure!(
                is_representable_path(agent_dir),
                "invalid oh-my-pi mcp.json agent selector"
            );
            if !agent_dir.is_absolute() {
                std::env::current_dir()
                    .map_err(|_| anyhow!("cannot resolve oh-my-pi mcp.json agent selector"))?;
            }
        }
        Ok(())
    }

    fn oh_my_pi_config_path(&self, context: &InstallContext) -> PathBuf {
        let config_dir = context
            .overrides
            .get("PI_CONFIG_DIR")
            .filter(|path| !path.as_os_str().is_empty())
            .map(PathBuf::as_path)
            .unwrap_or_else(|| Path::new(".omp"));
        let config_root = join_home_relative(&context.user_home, config_dir);
        if let Some(profile) = self.oh_my_pi_profile(context) {
            return config_root
                .join("profiles")
                .join(profile)
                .join("agent/mcp.json");
        }
        if let Some(agent_dir) = context
            .overrides
            .get("PI_CODING_AGENT_DIR")
            .filter(|path| !path.as_os_str().is_empty())
        {
            let agent_dir = if agent_dir.is_absolute() {
                normalize_path(agent_dir)
            } else {
                let current_dir = std::env::current_dir().unwrap_or_default();
                normalize_path(&current_dir.join(agent_dir))
            };
            return agent_dir.join("mcp.json");
        }
        config_root.join("agent/mcp.json")
    }

    /// Default user-scope path for the current Unix platform. Most adapters use
    /// the registry spelling directly; Linux-only official locations are
    /// selected here rather than guessed by the caller.
    pub fn default_file(&self) -> &'static str {
        #[cfg(target_os = "linux")]
        {
            match self.format {
                Format::RooJson => {
                    ".config/Code/User/globalStorage/rooveterinaryinc.roo-cline/settings/mcp_settings.json"
                }
                Format::GrokToml => ".grok/config.toml",
                _ => self.file,
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            self.file
        }
    }

    pub fn config_path(&self, context: &InstallContext) -> PathBuf {
        if self.format == Format::OhMyPiJson {
            return self.oh_my_pi_config_path(context);
        }
        if let Some(path) = self.custom_path(context) {
            if self.location_override == Some("DEEPCODE_HOME") {
                return path.join("deepcode_config.json");
            }
            if self.location_override == Some("GEMINI_CLI_HOME") {
                return path.join(self.default_file());
            }
            if self.location_override == Some("GROK_HOME") {
                return path.join("config.toml");
            }
            if matches!(
                self.location_override,
                Some("CLINE_MCP_SETTINGS_PATH")
                    | Some("EMO_CURSOR_MCP_PATH")
                    | Some("CODEWHALE_MCP_CONFIG")
                    | Some("EMO_CONTINUE_CONFIG_PATH")
                    | Some("EMO_ZED_SETTINGS_PATH")
                    | Some("EMO_DEVIN_MCP_PATH")
                    | Some("EMO_ROO_MCP_SETTINGS_PATH")
            ) {
                return path.clone();
            }
            if self.location_override == Some("EMO_OPENCODE_CONFIG_DIR") {
                return path.join("opencode.json");
            }
            return path.join(
                Path::new(self.default_file())
                    .file_name()
                    .expect("registry filename"),
            );
        }
        context.user_home.join(self.default_file())
    }

    pub fn skill_path(&self, context: &InstallContext) -> Option<PathBuf> {
        let directory = match self.format {
            Format::ClaudeJson => ".claude",
            Format::CodexToml => ".codex",
            Format::OpenHandsJson
            | Format::CursorJson
            | Format::JunieJson
            | Format::FactoryDroidJson
            | Format::AmpJson
            | Format::OpenCodeJson
            | Format::ContinueYaml
            | Format::ZedJson
            | Format::DevinJson
            | Format::RooJson
            | Format::CodewhaleJson
            | Format::JcodeJson
            | Format::DeepCodeJson
            | Format::OhMyPiJson
            | Format::GrokToml
            | Format::IncludeToolsJson
            | Format::KimiJson
            | Format::ClineJson => return None,
        };
        Some(
            self.custom_path(context)
                .cloned()
                .unwrap_or_else(|| context.user_home.join(directory))
                .join("skills/emo/SKILL.md"),
        )
    }

    /// JSONC-capable clients are ambiguous when both strict JSON and JSONC
    /// files exist. Setup must not guess which file the client will read.
    pub fn has_ambiguous_jsonc(&self, context: &InstallContext) -> bool {
        matches!(self.format, Format::AmpJson | Format::OpenCodeJson)
            && self.config_path(context).exists()
            && self.config_path(context).with_extension("jsonc").exists()
    }

    /// Detect using local file metadata, never by executing a discovered CLI.
    pub fn detect(&self, context: &InstallContext) -> Vec<&'static str> {
        let file = self.config_path(context);
        // Continue's YAML schema requires user-owned metadata, and Roo Code's
        // global storage can be redirected by the editor. Neither contract is
        // safe to create at a merely inferred path, even with an override.
        if matches!(self.format, Format::ContinueYaml | Format::RooJson) && !file.is_file() {
            return vec![];
        }
        if self.has_location_override(context) {
            return vec!["official location override set"];
        }
        if file.is_file() {
            return vec!["user config present"];
        }
        // `kimi` and `openhands` are also binary names of incompatible legacy
        // clients. Neither their presence nor a shared OpenHands home proves
        // support for the JSON contract.
        if matches!(
            self.format,
            Format::OpenHandsJson | Format::AmpJson | Format::OpenCodeJson
        ) {
            // Legacy OpenHands binaries are ambiguous. Amp and OpenCode also
            // accept JSONC: a directory or executable alone proves neither
            // that a strict-JSON adapter can safely edit the user's real file.
            return vec![];
        }
        let dir = if self.format == Format::ClaudeJson {
            context.user_home.join(".claude")
        } else {
            file.parent().unwrap().to_owned()
        };
        if dir.is_dir() {
            return vec!["user settings directory present"];
        }
        if !matches!(
            self.format,
            Format::KimiJson
                | Format::AmpJson
                | Format::OpenCodeJson
                | Format::ContinueYaml
                | Format::RooJson
        ) && context.path_entries.iter().any(|d| {
            use std::os::unix::fs::PermissionsExt;
            d.join(self.binary)
                .metadata()
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        }) {
            return vec!["binary present on PATH"];
        }
        vec![]
    }
}
