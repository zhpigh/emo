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
//! * an argument template that does not name the tool through the `<NAME>`
//!   placeholder is refused, so a command can never act on a name the
//!   planner did not check;
//! * a sign-in that needs a browser stays with the human.

use std::{
    fmt,
    path::{Path, PathBuf},
};

/// Placeholder replaced with the absolute path of the local executable.
const TARGET_PLACEHOLDER: &str = "<TARGET>";
/// Placeholder replaced with the Harness-side bot handle.
const BOT_PLACEHOLDER: &str = "<BOT>";
/// Placeholder replaced with the adapter's guarded tool name.
///
/// The name of the tool a command acts on is never written into a template.
/// It comes from the adapter's `tool_name` through this placeholder, so the
/// name the planner checks for a conflict and the name the command registers
/// or removes are the same name by construction.
const NAME_PLACEHOLDER: &str = "<NAME>";

// The only write grammar this planner supports. The registry uses the same
// templates so validation and the default command cannot drift apart.
pub(crate) const ORCA_ADD_ARGS: &[&str] = &[
    "bot",
    "tools",
    "add",
    TARGET_PLACEHOLDER,
    "--name",
    NAME_PLACEHOLDER,
    "--bot",
    BOT_PLACEHOLDER,
];
pub(crate) const ORCA_REMOVE_ARGS: &[&str] = &[
    "bot",
    "tools",
    "rm",
    NAME_PLACEHOLDER,
    "--bot",
    BOT_PLACEHOLDER,
];
pub(crate) const ORCA_BINARY: &str = "orca";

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
///
/// The fields are private on purpose. A target can only be built by
/// [`resolve_install_target`], which proves that the path is absolute and
/// names an executable file, so an invalid target cannot be handed to
/// [`plan_install`] from outside this module. [`plan_install`] re-checks the
/// path anyway, so a target that was forged inside the crate is still
/// refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallTarget {
    kind: InstallTargetKind,
    path: PathBuf,
}

impl InstallTarget {
    /// Which local artifact this target names.
    pub fn kind(&self) -> InstallTargetKind {
        self.kind
    }

    /// Absolute path of the resolved executable.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Build a target, refusing anything that is not an absolute path.
    fn mcp_binary(path: PathBuf) -> Result<Self, ConnectorError> {
        if !path.is_absolute() {
            return Err(ConnectorError::TargetNotResolved {
                reason: "the install target is not an absolute path",
            });
        }
        Ok(Self {
            kind: InstallTargetKind::McpBinary,
            path,
        })
    }
}

/// A connector-style Harness adapter.
///
/// The argument templates are argument vectors without the leading binary.
/// `<TARGET>` is replaced with the resolved absolute path of the local
/// executable, `<BOT>` with the Harness-side bot handle and `<NAME>` with the
/// adapter's `tool_name`. Any other placeholder is rejected rather than
/// passed through literally.
///
/// The `add` and `rm` templates must match the supported CLI grammar, with
/// `<NAME>` in the actual tool-name slot. The planner uses `tool_name` for
/// both that argument and the conflict or ownership check. Orca is currently
/// the only supported CLI grammar for these operations.
#[derive(Debug, Clone, Copy)]
pub struct ConnectorAdapter {
    pub id: &'static str,
    pub label: &'static str,
    /// The Harness's own command line binary.
    pub cli_binary: &'static str,
    /// Name the tool is registered under on the Harness side.
    ///
    /// The templates carry this name through the `<NAME>` placeholder, so the
    /// guarded name and the name a command acts on cannot drift apart.
    pub tool_name: &'static str,
    /// Which local artifact this connector registers.
    pub install_target: InstallTargetKind,
    /// `add` template. It must carry `<NAME>` exactly once.
    pub install_args: &'static [&'static str],
    /// `rm` template. It must carry `<NAME>` exactly once.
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

/// Where a listed tool comes from.
///
/// The origin decides how a listed name is treated. A name the bot owns and a
/// name it inherits both occupy the tool name, so both refuse an install.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolOrigin {
    /// The bot's own tool: it is registered on the bot itself.
    Own,
    /// A tool the bot inherits from its owner's own agent setup.
    Inherited,
    /// A tool from a listing shape that does not say where it comes from.
    Unknown,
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
    /// Where the listed tool comes from.
    pub origin: ToolOrigin,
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
        origin: ToolOrigin,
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
    /// The argument template does not act on the tool name the planner
    /// guards, so the command would touch a tool whose name was never
    /// checked.
    ToolNameNotGuarded {
        /// The name the planner guards.
        tool: String,
        /// Why the template does not act on it.
        reason: &'static str,
    },
}

impl fmt::Display for ConnectorError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConnectorError::AlreadyInstalled { tool, origin, .. } => {
                let origin = match origin {
                    ToolOrigin::Own => "its own tool",
                    ToolOrigin::Inherited => "a tool it inherits",
                    ToolOrigin::Unknown => "a listed tool",
                };
                write!(
                    formatter,
                    "tool '{tool}' is already taken by {origin}; it is not replaced"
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
            ConnectorError::ToolNameNotGuarded { tool, reason } => {
                write!(
                    formatter,
                    "the argument template does not act on the guarded tool name '{tool}': {reason}"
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
///
/// This is the only way to obtain an [`InstallTarget`], so a target handed to
/// [`plan_install`] has already been proven absolute and executable.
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
    InstallTarget::mcp_binary(candidate.to_path_buf())
}

/// Command that lists the tools already registered for the target bot.
pub fn plan_preflight(
    adapter: &ConnectorAdapter,
    bot: &str,
) -> Result<ConnectorCommand, ConnectorError> {
    let bot = validate_bot(bot)?;
    Ok(ConnectorCommand {
        argv: render(adapter.cli_binary, adapter.preflight_args, None, &bot, None)?,
        target: None,
    })
}

/// Command that registers the local executable with the target bot.
///
/// The call fails closed when a tool with the same name is already
/// registered. No add, no remove and no overwrite is planned in that case.
/// A name the bot inherits counts as taken too: registering the same name
/// again would collide with the inherited tool.
///
/// The template must name the tool through the `<NAME>` placeholder, so the
/// name that is registered is the name the conflict check guards.
pub fn plan_install(
    adapter: &ConnectorAdapter,
    target: &InstallTarget,
    bot: &str,
    registered: &[RegisteredTool],
) -> Result<ConnectorCommand, ConnectorError> {
    let bot = validate_bot(bot)?;
    if target.kind() != adapter.install_target {
        return Err(ConnectorError::TargetNotResolved {
            reason: "the install target is not the artifact this connector registers",
        });
    }
    if !target.path().is_absolute() {
        return Err(ConnectorError::TargetNotResolved {
            reason: "the install target is not an absolute path",
        });
    }
    if adapter.requires_human_auth {
        return Err(ConnectorError::HumanAuthRequired {
            command: adapter
                .human_auth_command
                .unwrap_or("the Harness's own sign-in command"),
        });
    }
    // Bind the placeholder to Orca's actual `--name` value. Counting it
    // alone would allow it in an unrelated argument while `--name` is fixed.
    require_guarded_tool_name(adapter, adapter.install_args, ORCA_ADD_ARGS)?;
    if let Some(existing) = registered
        .iter()
        .find(|tool| tool.name == adapter.tool_name)
    {
        return Err(ConnectorError::AlreadyInstalled {
            tool: adapter.tool_name.to_owned(),
            source: existing.source.clone(),
            origin: existing.origin,
        });
    }
    Ok(ConnectorCommand {
        argv: render(
            adapter.cli_binary,
            adapter.install_args,
            Some(target.path()),
            &bot,
            Some(adapter.tool_name),
        )?,
        target: Some(target.clone()),
    })
}

/// Command that removes the registered tool from the target bot.
///
/// Removing a tool that is not registered is reported as
/// [`ConnectorError::NotInstalled`] so the caller can stay idempotent. Only
/// a tool the bot owns is removable: a name it inherits belongs to the
/// owner's setup, not to the bot.
///
/// The template must name the tool through the `<NAME>` placeholder, so the
/// name that is removed is the name the ownership check guards.
pub fn plan_remove(
    adapter: &ConnectorAdapter,
    bot: &str,
    registered: &[RegisteredTool],
) -> Result<ConnectorCommand, ConnectorError> {
    let bot = validate_bot(bot)?;
    require_guarded_tool_name(adapter, adapter.remove_args, ORCA_REMOVE_ARGS)?;
    if !registered
        .iter()
        .any(|tool| tool.name == adapter.tool_name && tool.origin == ToolOrigin::Own)
    {
        return Err(ConnectorError::NotInstalled {
            tool: adapter.tool_name.to_owned(),
        });
    }
    Ok(ConnectorCommand {
        argv: render(
            adapter.cli_binary,
            adapter.remove_args,
            None,
            &bot,
            Some(adapter.tool_name),
        )?,
        target: None,
    })
}

fn require_guarded_tool_name(
    adapter: &ConnectorAdapter,
    template: &[&str],
    expected: &[&str],
) -> Result<(), ConnectorError> {
    // Do not apply Orca's argument semantics to a different executable.
    let name = adapter.tool_name;
    let reason = if adapter.cli_binary != ORCA_BINARY || template != expected {
        "the template must match the supported Orca grammar with <NAME> in the tool-name slot"
    } else if name.is_empty()
        || name.starts_with('-')
        || name.chars().any(|ch| ch.is_whitespace() || ch.is_control())
    {
        "the tool name must be a non-empty, unambiguous argument"
    } else {
        return Ok(());
    };
    Err(ConnectorError::ToolNameNotGuarded {
        tool: name.to_owned(),
        reason,
    })
}

/// Parse the Harness's own tool listing into registered tools.
///
/// Orca's official listing is an envelope, not a bare list. The shape was
/// checked against `orca bot tools --bot <handle> --json` on Orca 1.4.291 on
/// 2026-12-06:
///
/// ```text
/// {"id":<request id>,"ok":true,
///  "result":{"agent":<str>,"own":[…],"inherited":[{"name":<str>}],
///            "hostMcpServers":<bool>,"problems":{}},
///  "_meta":{"runtimeId":<str>}}
/// ```
///
/// An error envelope (`"ok":false` with an `error` object) and any entry
/// without a readable name fail closed, because a missed name would hide a
/// conflict. `ok` has to be the boolean `true`: every other value, including
/// a missing field, is an unreadable listing rather than a successful empty
/// one. The tool name is the only field the parser reads; the other fields
/// Orca reports are diagnostics.
pub fn parse_registered_tools(json_text: &str) -> Result<Vec<RegisteredTool>, ConnectorError> {
    let value =
        crate::parse_strict_json(json_text).map_err(|_| ConnectorError::PreflightUnreadable {
            reason: "the listing is not valid JSON with unique object keys",
        })?;
    if let Some(object) = value.as_object()
        && (object.contains_key("ok")
            || object.contains_key("error")
            || object.contains_key("result"))
    {
        return parse_listing_envelope(object);
    }
    let entries = listing_entries(&value).ok_or(ConnectorError::PreflightUnreadable {
        reason: "the listing has no recognizable tool list",
    })?;
    let mut tools = Vec::new();
    for entry in entries {
        tools.push(named_tool(entry, ToolOrigin::Unknown)?);
    }
    Ok(tools)
}

/// Read the official listing envelope.
fn parse_listing_envelope(
    object: &serde_json::Map<String, serde_json::Value>,
) -> Result<Vec<RegisteredTool>, ConnectorError> {
    if object.contains_key("error") {
        return Err(ConnectorError::PreflightUnreadable {
            reason: "the listing carries an error",
        });
    }
    match object.get("ok") {
        Some(serde_json::Value::Bool(true)) => {}
        Some(_) => {
            return Err(ConnectorError::PreflightUnreadable {
                reason: "the listing does not report ok: true",
            });
        }
        None => {
            return Err(ConnectorError::PreflightUnreadable {
                reason: "the listing envelope has no ok field",
            });
        }
    }
    let result = object
        .get("result")
        .and_then(serde_json::Value::as_object)
        .ok_or(ConnectorError::PreflightUnreadable {
            reason: "the listing envelope has no result object",
        })?;
    let mut tools = Vec::new();
    for (key, origin) in [
        ("own", ToolOrigin::Own),
        ("inherited", ToolOrigin::Inherited),
    ] {
        let entries = result
            .get(key)
            .and_then(serde_json::Value::as_array)
            .ok_or(ConnectorError::PreflightUnreadable {
                reason: "the listing result has no readable tool list",
            })?;
        for entry in entries {
            tools.push(named_tool(strict_tool_entry(entry)?, origin)?);
        }
    }
    Ok(tools)
}

/// Read one entry of the official listing.
///
/// The official listing reports each tool as an object. Only an object with a
/// non-empty `name` string is accepted; every other shape fails closed,
/// because an entry the parser cannot name might be a conflict it would
/// otherwise miss.
fn strict_tool_entry(value: &serde_json::Value) -> Result<ToolEntry<'_>, ConnectorError> {
    match value {
        serde_json::Value::Object(object) => Ok(ToolEntry::Object(object)),
        _ => Err(ConnectorError::PreflightUnreadable {
            reason: "a listed tool is not an object with a readable name",
        }),
    }
}

enum ToolEntry<'a> {
    Named(&'a str, Option<&'a str>),
    Object(&'a serde_json::Map<String, serde_json::Value>),
}

/// Read the name of one listed tool.
///
/// The name must be a non-empty string. Every other shape fails closed: an
/// entry the parser cannot name might be a conflict it would otherwise miss.
fn named_tool(entry: ToolEntry<'_>, origin: ToolOrigin) -> Result<RegisteredTool, ConnectorError> {
    let (name, source) = match entry {
        ToolEntry::Named(name, source) => (name, source),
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
                .and_then(serde_json::Value::as_str);
            (name, source)
        }
    };
    let name = name.trim();
    if name.is_empty() {
        return Err(ConnectorError::PreflightUnreadable {
            reason: "a listed tool has no readable name",
        });
    }
    Ok(RegisteredTool {
        name: name.to_owned(),
        source: source.map(str::to_owned),
        origin,
    })
}

/// Normalize a bare listing shape into a flat entry list.
///
/// These shapes are not Orca's: Orca's own listing is an envelope. They stay
/// here so another connector can be added without changing this module's
/// contract, and a listing in one of these shapes is read with an unknown
/// origin, which is treated as a taken name.
fn listing_entries(value: &serde_json::Value) -> Option<Vec<ToolEntry<'_>>> {
    match value {
        serde_json::Value::Array(items) => Some(items.iter().map(tool_entry).collect::<Vec<_>>()),
        serde_json::Value::Object(object) => {
            for key in ["tools", "mcpServers", "servers"] {
                match object.get(key) {
                    Some(serde_json::Value::Array(items)) => {
                        return Some(items.iter().map(tool_entry).collect::<Vec<_>>());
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

fn tool_entry(value: &serde_json::Value) -> ToolEntry<'_> {
    match value {
        serde_json::Value::String(name) => ToolEntry::Named(name, None),
        serde_json::Value::Object(object) => ToolEntry::Object(object),
        // A listed entry that is neither a name nor an object has no readable
        // name, and the caller turns that into a fail-closed error.
        _ => ToolEntry::Named("", None),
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
    name: Option<&str>,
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
            NAME_PLACEHOLDER => name
                .map(str::to_owned)
                .ok_or(ConnectorError::InvalidTemplate {
                    placeholder: NAME_PLACEHOLDER.to_owned(),
                })?,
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ORCA;

    /// A target that never went through [`resolve_install_target`] must still
    /// be refused by the plan, and no command may be produced for it.
    ///
    /// The target's fields are private, so this is the only way to hold one
    /// that skipped the resolver, and it proves the plan does its own check
    /// instead of trusting where the target came from.
    #[test]
    fn a_forged_relative_target_is_refused_by_the_plan() {
        let forged = InstallTarget {
            kind: InstallTargetKind::McpBinary,
            path: PathBuf::from("relative/emo-mcp"),
        };
        let error = plan_install(&ORCA, &forged, "emo-bot", &[]).unwrap_err();
        assert!(matches!(error, ConnectorError::TargetNotResolved { .. }));
    }

    /// The same holds for the constructor every target goes through.
    #[test]
    fn the_constructor_refuses_a_relative_path() {
        let error = InstallTarget::mcp_binary(PathBuf::from("relative/emo-mcp")).unwrap_err();
        assert!(matches!(error, ConnectorError::TargetNotResolved { .. }));
    }

    /// A target must be the artifact the connector declares. Only one kind
    /// exists today, so the invariant is asserted rather than a mismatch
    /// manufactured; the check in the plan guards the day a second kind is
    /// added.
    #[test]
    fn a_target_matches_the_kind_its_connector_declares() {
        let path = PathBuf::from("/fixture/bin/emo-mcp");
        let inputs = TargetInputs {
            env_override: Some(path.clone()),
            current_exe: None,
            path_entries: Vec::new(),
        };
        let target = resolve_install_target(&inputs, |candidate| candidate == path).unwrap();
        assert_eq!(target.kind(), ORCA.install_target);
        assert!(plan_install(&ORCA, &target, "emo-bot", &[]).is_ok());
    }

    /// A target the resolver produced is accepted and keeps its path.
    #[test]
    fn a_resolved_target_is_accepted_by_the_plan() {
        let path = PathBuf::from("/fixture/bin/emo-mcp");
        let inputs = TargetInputs {
            env_override: Some(path.clone()),
            current_exe: None,
            path_entries: Vec::new(),
        };
        let target = resolve_install_target(&inputs, |candidate| candidate == path).unwrap();
        let command = plan_install(&ORCA, &target, "emo-bot", &[]).unwrap();
        assert_eq!(command.argv[4], "/fixture/bin/emo-mcp");
        assert_eq!(command.target, Some(target));
    }
}
