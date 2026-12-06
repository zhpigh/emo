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
    CopilotJson,
    AmazonQJson,
    KiloJson,
    OpenClawJson,
    HermesYaml,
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
                    | Format::CursorJson
                    | Format::ContinueYaml
                    | Format::ZedJson
                    | Format::DevinJson
                    | Format::RooJson
                    | Format::CopilotJson
                    | Format::AmazonQJson
                    | Format::KiloJson
                    | Format::OpenClawJson
                    | Format::HermesYaml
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
            | Format::CopilotJson
            | Format::AmazonQJson
            | Format::KiloJson
            | Format::OpenClawJson
            | Format::HermesYaml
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

    /// Return alternate config files that make the selected target ambiguous.
    /// Setup must not guess which file the client will read. Kilo's official
    /// pages disagree on the standard global filename and document no
    /// same-scope precedence, so every documented global variant is relevant.
    pub fn ambiguous_config_files(&self, context: &InstallContext) -> Vec<PathBuf> {
        let target = self.config_path(context);
        match self.format {
            Format::AmpJson => {
                let jsonc = target.with_extension("jsonc");
                if target.exists() && jsonc.exists() {
                    vec![jsonc]
                } else {
                    vec![]
                }
            }
            Format::OpenCodeJson => {
                let jsonc = target.with_extension("jsonc");
                // A JSONC-only default is not detected. An explicit directory
                // override is sufficient detection evidence even before the
                // strict-JSON target exists, so refuse to create a second
                // active filename beside an intentional JSONC config.
                if jsonc.exists() && (target.exists() || self.custom_path(context).is_some()) {
                    vec![jsonc]
                } else {
                    vec![]
                }
            }
            Format::KiloJson => {
                // A JSONC-only or alternate-only default install is not
                // detected in the first place. An exact override, however, is
                // sufficient evidence even before its target exists; reject
                // that case too rather than creating another active filename.
                if self.custom_path(context).is_none() && !target.exists() {
                    return vec![];
                }
                let directory = target.parent().unwrap_or_else(|| Path::new("."));
                [
                    "kilo.json",
                    "kilo.jsonc",
                    "config.json",
                    "opencode.json",
                    "opencode.jsonc",
                ]
                .into_iter()
                .map(|name| directory.join(name))
                .filter(|path| path != &target && path.exists())
                .collect()
            }
            _ => vec![],
        }
    }

    /// Backward-compatible predicate for callers that only need to know
    /// whether any alternate config file is present.
    pub fn has_ambiguous_jsonc(&self, context: &InstallContext) -> bool {
        !self.ambiguous_config_files(context).is_empty()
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
        // Copilot and OpenClaw can redirect their config through official
        // environment variables, Kilo accepts alternate global filenames,
        // Hermes owns a broader YAML config, and Amazon Q's legacy file is
        // read only by agents that opt in (including the built-in default).
        // Do not infer that the default path is active from a directory or
        // executable alone. An explicit emo file override is sufficient
        // evidence and may create the file.
        if self.custom_path(context).is_none()
            && matches!(
                self.format,
                Format::CopilotJson
                    | Format::AmazonQJson
                    | Format::KiloJson
                    | Format::OpenClawJson
                    | Format::HermesYaml
            )
            && !file.is_file()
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
