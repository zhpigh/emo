use std::{
    collections::BTreeMap,
    fmt,
    path::{Component, Path, PathBuf},
};

use anyhow::{Result, anyhow, bail, ensure};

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
    PiJson,
    T3CodeJson,
    GptmeToml,
    GooseYaml,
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

/// Resolve the longest existing prefix without requiring the final config file
/// to exist. This follows symlinks in existing ancestors so a path that looks
/// outside the workspace cannot redirect a write back into it.
fn resolve_existing_prefix(path: &Path) -> Result<PathBuf> {
    let mut ancestor = path.to_path_buf();
    let mut missing = Vec::new();
    loop {
        match std::fs::canonicalize(&ancestor) {
            Ok(mut resolved) => {
                for name in missing.into_iter().rev() {
                    resolved.push(name);
                }
                return Ok(resolved);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let name = ancestor
                    .file_name()
                    .ok_or_else(|| anyhow!("cannot resolve oh-my-pi mcp.json selector"))?;
                missing.push(name.to_owned());
                if !ancestor.pop() {
                    bail!("cannot resolve oh-my-pi mcp.json selector");
                }
            }
            Err(_) => bail!("cannot resolve oh-my-pi mcp.json selector"),
        }
    }
}

fn path_is_within_project(path: &Path, project_root: &Path) -> Result<bool> {
    let lexical_match = normalize_path(path).starts_with(normalize_path(project_root));
    let resolved_path = resolve_existing_prefix(path)?;
    let resolved_root = std::fs::canonicalize(project_root)
        .map_err(|_| anyhow!("cannot resolve workspace root for project config validation"))?;
    Ok(lexical_match || resolved_path.starts_with(resolved_root))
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
        if self.format == Format::PiJson {
            return self.custom_path(context).is_some()
                || context
                    .overrides
                    .get("PI_CODING_AGENT_DIR")
                    .is_some_and(|path| {
                        !path.as_os_str().is_empty()
                            && path.is_absolute()
                            && has_pi_context(context)
                            && !self.oh_my_pi_consumes_agent_selector(context)
                    });
        }
        if self.format == Format::OhMyPiJson {
            if has_valid_oh_my_pi_selector(context) {
                return true;
            }
            // The agent-directory variable is shared. Pi-owned evidence keeps
            // it Pi-only unless oh-my-pi has independent context of its own.
            return context.overrides.contains_key("PI_CODING_AGENT_DIR")
                && has_oh_my_pi_context(context);
        }
        self.custom_path(context).is_some()
    }
}

/// Invalid selectors abort setup, but they are not evidence that the native
/// client selected an oh-my-pi location. Counting their mere presence could
/// suppress Pi's valid shared agent-directory override before that abort.
fn has_valid_oh_my_pi_selector(context: &InstallContext) -> bool {
    if context
        .overrides
        .get("PI_CONFIG_DIR")
        .is_some_and(|path| is_representable_path(path))
    {
        return true;
    }
    context
        .overrides
        .get("OMP_PROFILE")
        .or_else(|| context.overrides.get("PI_PROFILE"))
        .is_some_and(|profile| {
            profile.to_str().is_some_and(|value| {
                is_default_profile(value) || normalize_profile_name(value).is_some()
            })
        })
}

/// Oh-my-pi-specific selectors or installation evidence establish oh-my-pi
/// context. Whether the shared agent-directory variable is actually consumed
/// also depends on the selected profile.
fn has_oh_my_pi_context(context: &InstallContext) -> bool {
    if has_valid_oh_my_pi_selector(context) {
        return true;
    }
    if context.user_home.join(".omp/agent").is_dir() {
        return true;
    }
    context.path_entries.iter().any(|dir| {
        use std::os::unix::fs::PermissionsExt;
        dir.join("omp")
            .metadata()
            .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
    })
}

/// Independent Pi evidence prevents an otherwise ambiguous shared agent
/// selector from creating a second, overlapping oh-my-pi destination.
fn has_pi_context(context: &InstallContext) -> bool {
    if context.overrides.contains_key("EMO_PI_MCP_PATH") {
        return true;
    }
    if context.user_home.join(".pi/agent").is_dir() {
        return true;
    }
    context.path_entries.iter().any(|dir| {
        use std::os::unix::fs::PermissionsExt;
        dir.join("pi")
            .metadata()
            .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
    })
}

/// The native agent-directory variable belongs to both Pi and oh-my-pi, whose
/// path contracts differ. Without independent evidence setup cannot choose an
/// owner safely, so reject it during planning rather than allowing two adapters
/// to select one file or letting Pi validation mask oh-my-pi's relative paths.
pub fn validate_shared_agent_selector(context: &InstallContext) -> Result<()> {
    if context.overrides.contains_key("PI_CODING_AGENT_DIR")
        && !has_pi_context(context)
        && !has_oh_my_pi_context(context)
    {
        bail!(
            "PI_CODING_AGENT_DIR is ambiguous for mcp.json without independent Pi or oh-my-pi evidence; \
             Pi requires a non-empty absolute path, while oh-my-pi also accepts relative default-profile paths; \
             set EMO_PI_MCP_PATH or an oh-my-pi config/profile selector"
        );
    }
    Ok(())
}

impl HarnessAdapter {
    fn oh_my_pi_profile<'a>(&self, context: &'a InstallContext) -> Option<&'a str> {
        let value = context
            .overrides
            .get("OMP_PROFILE")
            .or_else(|| context.overrides.get("PI_PROFILE"))?;
        normalize_profile_name(value.to_str()?)
    }

    /// Named oh-my-pi profiles ignore `PI_CODING_AGENT_DIR`. Only the default
    /// profile consumes it, so only that case makes the shared selector
    /// oh-my-pi-owned for Pi's native path resolution.
    fn oh_my_pi_consumes_agent_selector(&self, context: &InstallContext) -> bool {
        has_oh_my_pi_context(context) && self.oh_my_pi_profile(context).is_none()
    }

    /// Validate selectors whose values are not ordinary absolute path overrides.
    /// Invalid values must abort setup before a path can be reported as active.
    pub fn validate_overrides(&self, context: &InstallContext) -> Result<()> {
        if self.format == Format::PiJson
            && self.custom_path(context).is_none()
            && let Some(agent_dir) = context.overrides.get("PI_CODING_AGENT_DIR")
        {
            let pi_consumes_agent_selector =
                has_pi_context(context) && !self.oh_my_pi_consumes_agent_selector(context);
            if pi_consumes_agent_selector {
                ensure!(
                    is_representable_path(agent_dir),
                    "invalid mcp.json agent selector"
                );
                ensure!(
                    !agent_dir.as_os_str().is_empty() && agent_dir.is_absolute(),
                    "PI_CODING_AGENT_DIR must be a non-empty absolute path for mcp.json"
                );
            }
        }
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
        let agent_selector = if self.oh_my_pi_profile(context).is_none() {
            context
                .overrides
                .get("PI_CODING_AGENT_DIR")
                .filter(|path| !path.as_os_str().is_empty())
        } else {
            None
        };
        if let Some(agent_dir) = agent_selector {
            ensure!(
                is_representable_path(agent_dir),
                "invalid oh-my-pi mcp.json agent selector"
            );
            if !agent_dir.is_absolute() {
                std::env::current_dir()
                    .map_err(|_| anyhow!("cannot resolve oh-my-pi mcp.json agent selector"))?;
            }
        }
        let config_selector = context
            .overrides
            .get("PI_CONFIG_DIR")
            .filter(|path| !path.as_os_str().is_empty());
        if (config_selector.is_some()
            || (agent_selector.is_some() && has_oh_my_pi_context(context)))
            && let Some(project_root) = context.project_root.as_deref()
        {
            ensure!(
                !path_is_within_project(&self.oh_my_pi_config_path(context), project_root)?,
                "oh-my-pi mcp.json selector resolves inside the project; \
                 project-layer writes are not supported"
            );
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
            .filter(|_| has_oh_my_pi_context(context))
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
                self.format,
                Format::ClineJson
                    | Format::CursorJson
                    | Format::ContinueYaml
                    | Format::ZedJson
                    | Format::DevinJson
                    | Format::RooJson
                    | Format::PiJson
                    | Format::T3CodeJson
                    | Format::GptmeToml
                    | Format::GooseYaml
                    | Format::CodewhaleJson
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
        if self.format == Format::PiJson
            && let Some(agent_dir) = context.overrides.get("PI_CODING_AGENT_DIR")
            && !agent_dir.as_os_str().is_empty()
            && agent_dir.is_absolute()
            && has_pi_context(context)
            && !self.oh_my_pi_consumes_agent_selector(context)
        {
            return agent_dir.join("mcp.json");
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
            | Format::PiJson
            | Format::T3CodeJson
            | Format::GptmeToml
            | Format::GooseYaml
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
            Format::PiJson => {
                let root = crate::parse_strict_json(text)
                    .map_err(|_| anyhow::anyhow!("invalid project JSON"))?;
                Ok(root.pointer("/mcpServers/emo").is_some())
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
        // Continue requires user-owned metadata, Roo Code storage is
        // editor-specific, and Goose shares a provider/model/permission config.
        // None is safe to create at a merely inferred path, even with an override.
        if matches!(
            self.format,
            Format::ContinueYaml | Format::RooJson | Format::GooseYaml
        ) && !file.is_file()
        {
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
