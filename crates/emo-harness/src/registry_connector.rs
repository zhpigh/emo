use crate::connector::{ConnectorAdapter, InstallTargetKind};

/// Connector-style adapters, separate from the file-writing
/// [`crate::ADAPTERS`] registry.
///
/// Each entry registers the local `emo-mcp` executable through the Harness's
/// own official CLI instead of editing a user configuration file. The CLI
/// command vectors and the fail-closed planning rules live in
/// [`crate::connector`].
pub const CONNECTOR_ADAPTERS: &[ConnectorAdapter] = &[ORCA];

/// Orca's official installation surface is `orca bot tools add`. Registering
/// `emo-mcp` under the name `emo` gives an Orca agent the same channel surface
/// that an Orca-managed MCP tool would otherwise get: list channels, list
/// conversations, read messages and send messages.
///
/// The command shapes are taken from Orca 1.4.291's official
/// `orca agent-context --json` schema (`schemaVersion` 1, 429 commands),
/// captured on 2026-12-06 and pinned by the offline fixture. The listing shape
/// is taken from Orca 1.4.291's `orca bot tools --bot <handle> --json`, checked
/// the same day. This entry does not claim that a live installation was
/// performed.
pub const ORCA: ConnectorAdapter = ConnectorAdapter {
    id: "orca",
    label: "Orca",
    cli_binary: "orca",
    tool_name: "emo",
    install_target: InstallTargetKind::McpBinary,
    install_args: &[
        "bot", "tools", "add", "<TARGET>", "--name", "emo", "--bot", "<BOT>",
    ],
    remove_args: &["bot", "tools", "rm", "emo", "--bot", "<BOT>"],
    preflight_args: &["bot", "tools", "--bot", "<BOT>", "--json"],
    requires_human_auth: false,
    // Documentation hint only. The local stdio emo-mcp server needs no browser
    // sign-in, and this string is never executed or planned by the library.
    human_auth_command: Some("orca bot tools connect emo"),
    capabilities: &["harness.plan"],
    commands: &[
        "bot tools",
        "bot tools add",
        "bot tools rm",
        "bot tools connect",
        "bot chats",
        "orchestration send",
    ],
    docs_url: "https://github.com/zhpigh/emo/blob/master/docs/orca-integration.md",
    adapter_version: "0.1.0",
    verification: "official Orca CLI surface, orca agent-context schemaVersion 1 snapshot (429 commands) and the official orca bot tools --json listing envelope, all captured 2026-12-06, plus offline fixtures; live orca bot tools add/rm installation was not executed in this batch",
};
