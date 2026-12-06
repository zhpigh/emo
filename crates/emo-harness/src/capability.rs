use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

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
    CodeBuddyJson,
    QoderJson,
    WarpCliJson,
    OpenInterpreterToml,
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

impl HarnessAdapter {
    fn custom_path<'a>(&self, context: &'a InstallContext) -> Option<&'a PathBuf> {
        self.location_override
            .and_then(|name| context.overrides.get(name))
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
                _ => self.file,
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            self.file
        }
    }

    pub fn config_path(&self, context: &InstallContext) -> PathBuf {
        if let Some(path) = self.custom_path(context) {
            if self.location_override == Some("GEMINI_CLI_HOME") {
                return path.join(self.default_file());
            }
            if matches!(
                self.format,
                Format::ClineJson
                    | Format::CodeBuddyJson
                    | Format::QoderJson
                    | Format::WarpCliJson
                    | Format::OpenInterpreterToml
                    | Format::CursorJson
                    | Format::ContinueYaml
                    | Format::ZedJson
                    | Format::DevinJson
                    | Format::RooJson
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
            | Format::IncludeToolsJson
            | Format::KimiJson
            | Format::ClineJson
            | Format::CodeBuddyJson
            | Format::QoderJson
            | Format::WarpCliJson
            | Format::OpenInterpreterToml => return None,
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
        matches!(
            self.format,
            Format::AmpJson | Format::OpenCodeJson | Format::CodeBuddyJson
        ) && self.config_path(context).exists()
            && self.config_path(context).with_extension("jsonc").exists()
    }

    /// Detect using local file metadata, never by executing a discovered CLI.
    pub fn detect(&self, context: &InstallContext) -> Vec<&'static str> {
        let file = self.config_path(context);
        // Warp documents its global CLI config only on macOS. An exact-file
        // override is portable, but the inferred default is not evidence of a
        // supported installation on other platforms.
        if self.format == Format::WarpCliJson
            && self.custom_path(context).is_none()
            && !cfg!(target_os = "macos")
        {
            return vec![];
        }
        // Continue's YAML schema requires user-owned metadata, and Roo Code's
        // global storage can be redirected by the editor. CodeBuddy documents
        // JSONC and deprecated fallback files, so a directory or executable is
        // not enough evidence for its strict-JSON writer. None of these
        // contracts is safe to create at a merely inferred path.
        if matches!(
            self.format,
            Format::ContinueYaml | Format::RooJson | Format::CodeBuddyJson
        ) && !file.is_file()
        {
            return vec![];
        }
        if self.custom_path(context).is_some() {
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
            Format::OpenHandsJson
                | Format::AmpJson
                | Format::OpenCodeJson
                | Format::CodeBuddyJson
                | Format::WarpCliJson
        ) {
            // Legacy OpenHands binaries are ambiguous. Amp, OpenCode and
            // CodeBuddy also accept JSONC, and Warp documents only a macOS CLI
            // path. A directory or executable alone proves neither that the
            // strict writer can safely edit the user's real file. CodeBuddy's
            // existing-file guard above handles its fallback files; this keeps
            // both adapters conservative.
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
                | Format::WarpCliJson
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
