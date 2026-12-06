use std::{
    collections::BTreeMap,
    fmt,
    path::{Component, Path, PathBuf},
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
    CodeBuddyJson,
    QoderJson,
    WarpCliJson,
    OpenInterpreterToml,
    PiJson,
    T3CodeJson,
    GptmeToml,
    GooseYaml,
    AntigravityJson,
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
    /// Current workspace root supplied by setup; project-layer inspection is
    /// limited to this directory and never walks parent directories.
    pub project_root: Option<PathBuf>,
}

/// Exact project-layer bytes observed while planning. The bytes stay private so
/// debug output cannot expose user configuration, while apply can prove that an
/// acknowledgement still describes the current on-disk state.
#[derive(Clone)]
pub struct ProjectConfigSnapshot {
    bytes: Option<Vec<u8>>,
}

impl ProjectConfigSnapshot {
    pub fn unchanged_since(&self, planned: &Self) -> bool {
        self.bytes == planned.bytes
    }
}

impl fmt::Debug for ProjectConfigSnapshot {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProjectConfigSnapshot")
            .field("present", &self.bytes.is_some())
            .finish_non_exhaustive()
    }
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
                    | Format::CopilotJson
                    | Format::AmazonQJson
                    | Format::KiloJson
                    | Format::OpenClawJson
                    | Format::HermesYaml
                    | Format::PiJson
                    | Format::T3CodeJson
                    | Format::GptmeToml
                    | Format::GooseYaml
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
            | Format::PiJson
            | Format::T3CodeJson
            | Format::GptmeToml
            | Format::GooseYaml
            | Format::IncludeToolsJson
            | Format::KimiJson
            | Format::ClineJson
            | Format::CodeBuddyJson
            | Format::QoderJson
            | Format::WarpCliJson
            | Format::OpenInterpreterToml
            | Format::AntigravityJson => return None,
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
    ///
    /// Amp and OpenCode accept an alternate sibling JSONC file, so setup must
    /// not guess which one they will read. CodeBuddy instead documents JSONC
    /// syntax inside `.mcp.json`; `.mcp.jsonc` is not a configured target.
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

    /// gptme merges sibling runtime/local TOML layers by server name. Editing
    /// only the main file without accounting for either layer could silently
    /// change, shadow or disable the planned entry, so setup aborts if present.
    pub fn has_unsafe_config_layers(&self, context: &InstallContext) -> bool {
        self.format == Format::GptmeToml
            && ["config.runtime.toml", "config.local.toml"]
                .iter()
                .any(|name| self.config_path(context).with_file_name(name).exists())
    }

    /// Project files are inspected only at the supplied workspace root. This
    /// intentionally does not search parents or execute Harness binaries. gptme
    /// selects a workspace or `.github` project file and merges a `gptme.local.toml`
    /// sibling, so every supported layer must be inspected conservatively.
    pub fn project_override_paths(&self, context: &InstallContext) -> Vec<PathBuf> {
        let Some(root) = context.project_root.as_ref() else {
            return Vec::new();
        };
        match self.format {
            Format::PiJson => vec![root.join(".pi/mcp.json")],
            // Antigravity documents a project-layer `.agents/mcp_config.json`
            // but not its precedence against the user-scope file. It is only
            // ever read, never written.
            Format::AntigravityJson => vec![root.join(".agents/mcp_config.json")],
            // T3 Code stores project-specific settings in the user settings file.
            Format::T3CodeJson => vec![self.config_path(context)],
            Format::GptmeToml => vec![
                root.join("gptme.toml"),
                root.join("gptme.local.toml"),
                root.join(".github/gptme.toml"),
                root.join(".github/gptme.local.toml"),
            ],
            _ => Vec::new(),
        }
    }

    /// Primary project path, retained for callers that need a single target.
    /// Setup checks every path returned by `project_override_paths`.
    pub fn project_override_path(&self, context: &InstallContext) -> Option<PathBuf> {
        self.project_override_paths(context).into_iter().next()
    }

    /// Detect a possible project override without exposing its contents. T3's
    /// docs do not define project-id derivation, so any project override for
    /// `emo` is conservatively treated as applicable to the current workspace.
    /// Pi treats any same-name project entry as a potential replacement or
    /// disablement of the user-level server, including `enabled = false`.
    pub fn has_project_emo_override(&self, context: &InstallContext) -> anyhow::Result<bool> {
        let mut present = false;
        for path in self.project_override_paths(context) {
            let snapshot =
                self.project_config_snapshot_at_scoped(&path, context.project_root.as_deref())?;
            present |= self.has_project_emo_override_in(&snapshot)?;
        }
        Ok(present)
    }

    /// Recheck a previously selected project-layer path before setup writes.
    /// Callers with a workspace root should use the scoped snapshot API so
    /// symlinked path components cannot escape that root.
    pub fn has_project_emo_override_at(&self, path: &Path) -> anyhow::Result<bool> {
        let snapshot = self.project_config_snapshot_at_scoped(path, None)?;
        self.has_project_emo_override_in(&snapshot)
    }

    /// Read a project-layer path without following symlinks inside the supplied
    /// workspace. T3 Code's effective settings file is user-scope rather than
    /// workspace-scope, so paths outside the root use the regular-file policy.
    pub fn project_config_snapshot_at_scoped(
        &self,
        path: &Path,
        project_root: Option<&Path>,
    ) -> anyhow::Result<ProjectConfigSnapshot> {
        let bytes = if let Some(root) = project_root
            && path.starts_with(root)
        {
            read_workspace_config(path, root)?
        } else {
            read_regular_config(path)?
        };
        Ok(ProjectConfigSnapshot { bytes })
    }

    /// Classify an already captured snapshot. No filesystem access occurs here.
    pub fn has_project_emo_override_in(
        &self,
        snapshot: &ProjectConfigSnapshot,
    ) -> anyhow::Result<bool> {
        let Some(bytes) = snapshot.bytes.as_deref() else {
            return Ok(false);
        };
        let text = std::str::from_utf8(bytes)
            .map_err(|_| anyhow::anyhow!("project config is not valid UTF-8"))?;
        match self.format {
            Format::PiJson | Format::AntigravityJson => {
                let root = crate::parse_strict_json(text)
                    .map_err(|_| anyhow::anyhow!("invalid project JSON"))?;
                // The documented shape is an object with an optional object
                // `mcpServers`. A non-object root or a non-object container is
                // not a config emo understands, so fail closed instead of
                // silently reporting "no emo entry".
                let object = root
                    .as_object()
                    .ok_or_else(|| anyhow::anyhow!("invalid project JSON"))?;
                let Some(servers) = object.get("mcpServers") else {
                    return Ok(false);
                };
                let servers = servers
                    .as_object()
                    .ok_or_else(|| anyhow::anyhow!("invalid project JSON"))?;
                Ok(servers.contains_key("emo"))
            }
            Format::T3CodeJson => {
                let root = crate::parse_strict_json(text)
                    .map_err(|_| anyhow::anyhow!("invalid T3 Code settings JSON"))?;
                Ok(root
                    .get("projectSettingsOverrides")
                    .and_then(serde_json::Value::as_object)
                    .is_some_and(|projects| {
                        projects
                            .values()
                            .any(|project| project.pointer("/mcpServers/emo").is_some())
                    }))
            }
            Format::GptmeToml => {
                let doc = text
                    .parse::<toml_edit::DocumentMut>()
                    .map_err(|_| anyhow::anyhow!("invalid project TOML"))?;
                let Some(mcp) = doc.get("mcp") else {
                    return Ok(false);
                };
                for key in ["enabled", "auto_start"] {
                    match mcp.get(key).and_then(toml_edit::Item::as_bool) {
                        Some(false) => return Ok(true),
                        Some(true) => {}
                        None if mcp.get(key).is_some() => {
                            return Err(anyhow::anyhow!("invalid project TOML"));
                        }
                        None => {}
                    }
                }
                let Some(servers) = mcp.get("servers") else {
                    return Ok(false);
                };
                Ok(servers.as_array_of_tables().is_some_and(|servers| {
                    servers.iter().any(|server| {
                        server.get("name").and_then(toml_edit::Item::as_str) == Some("emo")
                    })
                }) || servers.as_array().is_some_and(|servers| {
                    servers.iter().any(|server| {
                        server
                            .as_inline_table()
                            .and_then(|server| server.get("name"))
                            .and_then(toml_edit::Value::as_str)
                            == Some("emo")
                    })
                }))
            }
            _ => Ok(false),
        }
    }

    /// Detect using local file metadata, never by executing a discovered CLI.
    pub fn detect(&self, context: &InstallContext) -> Vec<&'static str> {
        let file = self.config_path(context);
        // The official TOML/MCP contract is documented on Open Interpreter's
        // current mainline, while the released pip package still uses YAML
        // profiles. A binary, settings directory or ignored/stale TOML file
        // cannot distinguish those installations without executing the client.
        // Fail closed unless the user explicitly selects this TOML adapter.
        if self.format == Format::OpenInterpreterToml && self.custom_path(context).is_none() {
            return vec![];
        }
        // Warp documents its global CLI config only on macOS. An exact-file
        // override is portable, but the inferred default is not evidence of a
        // supported installation on other platforms.
        if self.format == Format::WarpCliJson
            && self.custom_path(context).is_none()
            && !cfg!(target_os = "macos")
        {
            return vec![];
        }
        // Continue's YAML schema requires user-owned metadata, Roo Code's
        // global storage can be redirected by the editor, CodeBuddy documents
        // deprecated fallback files alongside `.mcp.json`, and Goose shares
        // provider/model/permission policy. None of these contracts is safe to
        // create at a merely inferred path.
        if matches!(
            self.format,
            Format::ContinueYaml | Format::RooJson | Format::CodeBuddyJson | Format::GooseYaml
        ) && !file.is_file()
        {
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
            Format::OpenHandsJson
                | Format::AmpJson
                | Format::OpenCodeJson
                | Format::CodeBuddyJson
                | Format::WarpCliJson
        ) {
            // Legacy OpenHands binaries are ambiguous. Amp and OpenCode accept
            // alternate JSONC files, and Warp documents only a macOS CLI path.
            // A directory or executable alone cannot identify a safe write
            // target. CodeBuddy's existing-file guard above handles its
            // current/deprecated-file precedence.
            return vec![];
        }
        let dir = if self.format == Format::ClaudeJson {
            context.user_home.join(".claude")
        } else {
            file.parent().unwrap().to_owned()
        };
        // Antigravity also creates `~/.gemini`, so that directory alone is not
        // evidence that Gemini CLI is installed. Require Gemini's own
        // `settings.json` (handled by the `is_file` branch above) or its
        // binary before claiming detection.
        if self.id != "gemini-cli" && dir.is_dir() {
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
                | Format::GooseYaml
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

fn read_workspace_config(path: &Path, root: &Path) -> anyhow::Result<Option<Vec<u8>>> {
    let canonical_root = std::fs::canonicalize(root).map_err(|_| {
        anyhow::anyhow!("cannot resolve workspace root for project config validation")
    })?;
    let relative = path
        .strip_prefix(root)
        .map_err(|_| anyhow::anyhow!("project config escapes the workspace validation scope"))?;
    let components: Vec<_> = relative.components().collect();
    if components.is_empty() {
        return Err(anyhow::anyhow!("project config is not a regular file"));
    }

    let mut current = canonical_root;
    for (index, component) in components.iter().enumerate() {
        let name = match component {
            Component::Normal(name) => name,
            Component::CurDir => continue,
            _ => {
                return Err(anyhow::anyhow!(
                    "project config escapes the workspace validation scope"
                ));
            }
        };
        current.push(name);
        let metadata = match std::fs::symlink_metadata(&current) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(anyhow::anyhow!("cannot inspect project config")),
        };
        if metadata.file_type().is_symlink() {
            return Err(anyhow::anyhow!(
                "project config path contains a symlink; refusing to read it"
            ));
        }
        let is_last = index + 1 == components.len();
        if is_last {
            if !metadata.is_file() {
                return Err(anyhow::anyhow!("project config is not a regular file"));
            }
            return std::fs::read(&current)
                .map(Some)
                .map_err(|_| anyhow::anyhow!("cannot read project config"));
        }
        if !metadata.is_dir() {
            return Err(anyhow::anyhow!("project config parent is not a directory"));
        }
    }
    Ok(None)
}

fn read_regular_config(path: &Path) -> anyhow::Result<Option<Vec<u8>>> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            Err(anyhow::anyhow!("project config must not be a symlink"))
        }
        Ok(metadata) if metadata.is_file() => std::fs::read(path)
            .map(Some)
            .map_err(|_| anyhow::anyhow!("cannot read project config")),
        Ok(_) => Err(anyhow::anyhow!("project config is not a regular file")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(anyhow::anyhow!("cannot inspect project config")),
    }
}
