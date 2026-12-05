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

    pub fn config_path(&self, context: &InstallContext) -> PathBuf {
        match self.custom_path(context) {
            Some(path) if self.location_override == Some("GEMINI_CLI_HOME") => {
                path.join(Path::new(self.file).file_name().expect("registry filename"))
            }
            Some(path) if self.format == Format::ClineJson => path.clone(),
            Some(dir) => dir.join(Path::new(self.file).file_name().expect("registry filename")),
            None => context.user_home.join(self.file),
        }
    }

    pub fn skill_path(&self, context: &InstallContext) -> Option<PathBuf> {
        let directory = match self.format {
            Format::ClaudeJson => ".claude",
            Format::CodexToml => ".codex",
            _ => return None,
        };
        Some(
            self.custom_path(context)
                .cloned()
                .unwrap_or_else(|| context.user_home.join(directory))
                .join("skills/emo/SKILL.md"),
        )
    }

    /// Detect using local file metadata, never by executing a discovered CLI.
    pub fn detect(&self, context: &InstallContext) -> Vec<&'static str> {
        if self.custom_path(context).is_some() {
            return vec!["official location override set"];
        }
        let file = self.config_path(context);
        if file.is_file() {
            return vec!["user config present"];
        }
        // `kimi` and `openhands` are also binary names of incompatible legacy
        // clients. Neither their presence nor a shared OpenHands home proves
        // support for the JSON contract.
        if self.format == Format::OpenHandsJson {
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
        if self.format != Format::KimiJson
            && context.path_entries.iter().any(|d| {
                use std::os::unix::fs::PermissionsExt;
                d.join(self.binary)
                    .metadata()
                    .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            })
        {
            return vec!["binary present on PATH"];
        }
        vec![]
    }
}
