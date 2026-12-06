//! Connector-style Harness adapters.
//!
//! A connector adapter does not write a user configuration file. It registers
//! the local `emo-mcp` executable with a Harness through that Harness's own
//! official command line, exactly the way the Harness documents its own
//! connector installation.
//!
//! This module only builds command lines. It never spawns a Harness, never
//! reads or writes a Harness's internal state files, never performs a human
//! sign-in on the user's behalf, and never carries message content. Every
//! planned command is a plain argument vector that the caller executes
//! directly, so no shell quoting is involved and no path can be re-interpreted
//! as a shell fragment.
//!
//! The installation path is fail closed:
//!
//! * the Harness's own listing is read first, and a tool with the same name
//!   is never overwritten, never removed first, and never replaced;
//! * a target that cannot be resolved is an error, never a guess;
//! * a sign-in that needs a browser stays with the human.

use std::{
    fmt,
    path::{Path, PathBuf},
};

/// Placeholder replaced with the absolute path of the local executable.
const TARGET_PLACEHOLDER: &str = "<TARGET>";
/// Placeholder replaced with the Harness-side bot handle.
const BOT_PLACEHOLDER: &str = "<BOT>";

/// Which local artifact a connector adapter registers with its Harness.
///
/// The registry entry stores the kind only; the absolute path is resolved per
/// plan and carried by the planned command, because a static entry cannot
/// hold a machine-specific path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallTargetKind {
    /// The local `emo-mcp` executable, started as a local stdio MCP server.
    McpBinary,
}

/// A resolved install target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallTarget {
    /// The absolute path of the local `emo-mcp` executable.
    McpBinary(PathBuf),
}

impl InstallTarget {
    /// Absolute path of the resolved executable.
    pub fn path(&self) -> &Path {
        match self {
            InstallTarget::McpBinary(path) => path.as_path(),
        }
    }
}

/// A connector-style Harness adapter.
///
/// The argument templates are argument vectors without the leading binary.
/// `<TARGET>` is replaced with the resolved absolute path of the local
/// executable and `<BOT>` with the Harness-side bot handle. Any other
/// placeholder is rejected rather than passed through literally.
#[derive(Debug, Clone, Copy)]
pub struct ConnectorAdapter {
    pub id: &'static str,
    pub label: &'static str,
    /// The Harness's own command line binary.
    pub cli_binary: &'static str,
    /// Name the tool is registered under on the Harness side.
    pub tool_name: &'static str,
    /// Which local artifact this connector registers.
    pub install_target: InstallTargetKind,
    /// `add` template.
    pub install_args: &'static [&'static str],
    /// `rm` template.
    pub remove_args: &'static [&'static str],
    /// Listing template used as the preflight read.
    pub preflight_args: &'static [&'static str],
    /// True when the connector cannot be installed without a human step.
    pub requires_human_auth: bool,
    /// Hint shown to the human. It is documentation only: this crate never
    /// runs it and never plans it.
    pub human_auth_command: Option<&'static str>,
    /// Only `harness.plan` is allowed for connector adapters.
    pub capabilities: &'static [&'static str],
    /// Harness commands this connector's contract covers. A command may be
    /// declared here and still be contract-only: the second and third stage
    /// directions are documented, not implemented, in this batch.
    pub commands: &'static [&'static str],
    pub docs_url: &'static str,
    pub adapter_version: &'static str,
    /// Honest verification label.
    pub verification: &'static str,
}

/// A tool the Harness already reports for the target bot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisteredTool {
    /// Name the Harness registers the tool under.
    pub name: String,
    /// Command or URL the Harness reports for the tool, when it reports one.
    /// It is kept for diagnostics only and is never used to decide that a
    /// same-name tool may be replaced.
    pub source: Option<String>,
}

/// A planned command. `argv` is a complete argument vector that the caller
/// executes directly. It is never handed to a shell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectorCommand {
    pub argv: Vec<String>,
    /// The resolved local target, when the command registers one.
    pub target: Option<InstallTarget>,
}

/// Why a connector step cannot be planned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectorError {
    /// A tool with the same name is already registered. The existing tool is
    /// never overwritten and never removed first.
    AlreadyInstalled {
        tool: String,
        source: Option<String>,
    },
    /// The tool is not registered, so there is nothing to remove.
    NotInstalled { tool: String },
    /// The local executable could not be resolved to an absolute path.
    TargetNotResolved { reason: &'static str },
    /// The connector needs a human step, such as a browser sign-in. The step
    /// is handed back to the human and is never automated.
    HumanAuthRequired { command: &'static str },
    /// The bot handle is not usable as a command-line argument.
    InvalidBotHandle { reason: &'static str },
    /// The Harness's own listing could not be read, so the preflight state is
    /// unknown and the step fails closed.
    PreflightUnreadable { reason: &'static str },
    /// An argument template still contains an unknown placeholder.
    InvalidTemplate { placeholder: String },
}

impl fmt::Display for ConnectorError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConnectorError::AlreadyInstalled { tool, .. } => {
                write!(
                    formatter,
                    "tool '{tool}' is already registered; it is not replaced"
                )
            }
            ConnectorError::NotInstalled { tool } => {
                write!(
                    formatter,
                    "tool '{tool}' is not registered; nothing to remove"
                )
            }
            ConnectorError::TargetNotResolved { reason } => {
                write!(
                    formatter,
                    "the local emo-mcp executable was not resolved: {reason}"
                )
            }
            ConnectorError::HumanAuthRequired { command } => write!(
                formatter,
                "this connector needs a human step; run '{command}' yourself"
            ),
            ConnectorError::InvalidBotHandle { reason } => {
                write!(formatter, "the bot handle is not usable: {reason}")
            }
            ConnectorError::PreflightUnreadable { reason } => {
                write!(
                    formatter,
                    "the registered tool list could not be read: {reason}"
                )
            }
            ConnectorError::InvalidTemplate { placeholder } => {
                write!(
                    formatter,
                    "the argument template still contains {placeholder}"
                )
            }
        }
    }
}

impl std::error::Error for ConnectorError {}

/// Inputs for resolving the local `emo-mcp` executable.
///
/// Every input is injectable so the resolution order can be checked offline,
/// without this machine's binaries and without touching the network.
#[derive(Debug, Clone, Default)]
pub struct TargetInputs {
    /// Value of `EMO_MCP_BIN`.
    pub env_override: Option<PathBuf>,
    /// Path of the running executable. A sibling `emo-mcp` is preferred.
    pub current_exe: Option<PathBuf>,
    /// `PATH` entries.
    pub path_entries: Vec<PathBuf>,
}

impl TargetInputs {
    /// Read the ambient environment. This only inspects environment
    /// variables and the running executable's path; it runs no binary.
    pub fn from_environment() -> Self {
        Self {
            env_override: std::env::var_os("EMO_MCP_BIN").map(PathBuf::from),
            current_exe: std::env::current_exe().ok(),
            path_entries: std::env::var_os("PATH")
                .map(|paths| std::env::split_paths(&paths).collect())
                .unwrap_or_default(),
        }
    }
}

/// Resolve the local `emo-mcp` executable.
///
/// The order matches the CLI's own `resolve_mcp_command`: `EMO_MCP_BIN`,
/// then a sibling of the running executable, then `PATH`. A candidate must be
/// an absolute path to an existing executable file; anything else fails
/// closed instead of registering a path that cannot start.
pub fn resolve_install_target(
    inputs: &TargetInputs,
    is_executable: impl Fn(&Path) -> bool,
) -> Result<InstallTarget, ConnectorError> {
    if let Some(candidate) = inputs.env_override.as_ref() {
        return checked_target(
            candidate,
            &is_executable,
            "EMO_MCP_BIN is not an absolute path",
        );
    }
    if let Some(current) = inputs.current_exe.as_ref()
        && let Some(parent) = current.parent()
    {
        let sibling = parent.join(format!("emo-mcp{}", std::env::consts::EXE_SUFFIX));
        if is_executable(&sibling) {
            return checked_target(
                &sibling,
                &is_executable,
                "the sibling emo-mcp path is not absolute",
            );
        }
    }
    for directory in &inputs.path_entries {
        let candidate = directory.join(format!("emo-mcp{}", std::env::consts::EXE_SUFFIX));
        if is_executable(&candidate) {
            return checked_target(
                &candidate,
                &is_executable,
                "the emo-mcp path on PATH is not absolute",
            );
        }
    }
    Err(ConnectorError::TargetNotResolved {
        reason: "EMO_MCP_BIN, a sibling of the running binary and PATH were all checked",
    })
}

fn checked_target(
    candidate: &Path,
    is_executable: &impl Fn(&Path) -> bool,
    not_absolute: &'static str,
) -> Result<InstallTarget, ConnectorError> {
    if !candidate.is_absolute() {
        return Err(ConnectorError::TargetNotResolved {
            reason: not_absolute,
        });
    }
    if !is_executable(candidate) {
        return Err(ConnectorError::TargetNotResolved {
            reason: "the resolved path is not an executable file",
        });
    }
    Ok(InstallTarget::McpBinary(candidate.to_path_buf()))
}

/// Command that lists the tools already registered for the target bot.
pub fn plan_preflight(
    adapter: &ConnectorAdapter,
    bot: &str,
) -> Result<ConnectorCommand, ConnectorError> {
    let bot = validate_bot(bot)?;
    Ok(ConnectorCommand {
        argv: render(adapter.cli_binary, adapter.preflight_args, None, &bot)?,
        target: None,
    })
}

/// Command that registers the local executable with the target bot.
///
/// The call fails closed when a tool with the same name is already
/// registered. No add, no remove and no overwrite is planned in that case.
pub fn plan_install(
    adapter: &ConnectorAdapter,
    target: &InstallTarget,
    bot: &str,
    registered: &[RegisteredTool],
) -> Result<ConnectorCommand, ConnectorError> {
    let bot = validate_bot(bot)?;
    if adapter.requires_human_auth {
        return Err(ConnectorError::HumanAuthRequired {
            command: adapter
                .human_auth_command
                .unwrap_or("the Harness's own sign-in command"),
        });
    }
    if let Some(existing) = registered
        .iter()
        .find(|tool| tool.name == adapter.tool_name)
    {
        return Err(ConnectorError::AlreadyInstalled {
            tool: adapter.tool_name.to_owned(),
            source: existing.source.clone(),
        });
    }
    Ok(ConnectorCommand {
        argv: render(
            adapter.cli_binary,
            adapter.install_args,
            Some(target.path()),
            &bot,
        )?,
        target: Some(target.clone()),
    })
}

/// Command that removes the registered tool from the target bot.
///
/// Removing a tool that is not registered is reported as
/// [`ConnectorError::NotInstalled`] so the caller can stay idempotent.
pub fn plan_remove(
    adapter: &ConnectorAdapter,
    bot: &str,
    registered: &[RegisteredTool],
) -> Result<ConnectorCommand, ConnectorError> {
    let bot = validate_bot(bot)?;
    if !registered.iter().any(|tool| tool.name == adapter.tool_name) {
        return Err(ConnectorError::NotInstalled {
            tool: adapter.tool_name.to_owned(),
        });
    }
    Ok(ConnectorCommand {
        argv: render(adapter.cli_binary, adapter.remove_args, None, &bot)?,
        target: None,
    })
}

/// Parse the Harness's own tool listing into registered tools.
///
/// The listing shape belongs to the Harness, not to emo, so the parser stays
/// tolerant of the documented shapes: a top-level array, an object with a
/// `tools` array, or an object with a `mcpServers` map. An entry whose name
/// cannot be read fails the whole parse, because a missed name would hide a
/// conflict.
pub fn parse_registered_tools(json_text: &str) -> Result<Vec<RegisteredTool>, ConnectorError> {
    let value: serde_json::Value =
        serde_json::from_str(json_text).map_err(|_| ConnectorError::PreflightUnreadable {
            reason: "the listing is not valid JSON",
        })?;
    let entries = tool_entries(&value).ok_or(ConnectorError::PreflightUnreadable {
        reason: "the listing has no recognizable tool list",
    })?;
    let mut tools = Vec::new();
    for entry in entries {
        let (name, source) = match entry {
            ToolEntry::Named(name, source) => (name.to_owned(), source.map(str::to_owned)),
            ToolEntry::Object(object) => {
                let name = object
                    .get("name")
                    .and_then(serde_json::Value::as_str)
                    .ok_or(ConnectorError::PreflightUnreadable {
                        reason: "a listed tool has no readable name",
                    })?;
                let source = object
                    .get("source")
                    .or_else(|| object.get("command"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned);
                (name.to_owned(), source)
            }
        };
        tools.push(RegisteredTool { name, source });
    }
    Ok(tools)
}

enum ToolEntry<'a> {
    Named(&'a str, Option<&'a str>),
    Object(&'a serde_json::Map<String, serde_json::Value>),
}

/// Normalize the documented listing shapes into a flat entry list.
fn tool_entries(value: &serde_json::Value) -> Option<Vec<ToolEntry<'_>>> {
    match value {
        serde_json::Value::Array(items) => items.iter().map(tool_entry).collect(),
        serde_json::Value::Object(object) => {
            for key in ["tools", "mcpServers", "servers"] {
                match object.get(key) {
                    Some(serde_json::Value::Array(items)) => {
                        return items.iter().map(tool_entry).collect();
                    }
                    Some(serde_json::Value::Object(map)) => {
                        return Some(
                            map.iter()
                                .map(|(name, entry)| {
                                    let source = entry
                                        .get("command")
                                        .or_else(|| entry.get("source"))
                                        .and_then(serde_json::Value::as_str);
                                    ToolEntry::Named(name, source)
                                })
                                .collect(),
                        );
                    }
                    Some(_) => return None,
                    None => {}
                }
            }
            None
        }
        _ => None,
    }
}

fn tool_entry(value: &serde_json::Value) -> Option<ToolEntry<'_>> {
    match value {
        serde_json::Value::String(name) => Some(ToolEntry::Named(name, None)),
        serde_json::Value::Object(object) => Some(ToolEntry::Object(object)),
        _ => None,
    }
}

fn validate_bot(bot: &str) -> Result<String, ConnectorError> {
    let trimmed = bot.trim();
    if trimmed.is_empty() {
        return Err(ConnectorError::InvalidBotHandle {
            reason: "the handle is empty",
        });
    }
    if trimmed.chars().any(char::is_whitespace) {
        return Err(ConnectorError::InvalidBotHandle {
            reason: "the handle contains whitespace",
        });
    }
    if trimmed.starts_with('-') {
        return Err(ConnectorError::InvalidBotHandle {
            reason: "the handle starts with a dash",
        });
    }
    Ok(trimmed.to_owned())
}

fn render(
    binary: &str,
    template: &[&str],
    target: Option<&Path>,
    bot: &str,
) -> Result<Vec<String>, ConnectorError> {
    let mut argv = Vec::with_capacity(template.len() + 1);
    argv.push(binary.to_owned());
    for argument in template {
        let rendered = match *argument {
            TARGET_PLACEHOLDER => target
                .map(|path| path.to_string_lossy().into_owned())
                .ok_or(ConnectorError::InvalidTemplate {
                    placeholder: TARGET_PLACEHOLDER.to_owned(),
                })?,
            BOT_PLACEHOLDER => bot.to_owned(),
            other if other.starts_with('<') && other.ends_with('>') => {
                return Err(ConnectorError::InvalidTemplate {
                    placeholder: other.to_owned(),
                });
            }
            other => other.to_owned(),
        };
        argv.push(rendered);
    }
    Ok(argv)
}
