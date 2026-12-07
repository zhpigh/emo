//! Official user-scope MCP stdio configuration contracts and connector-style
//! Harness registrations. Does not run any Harness, start a daemon, read
//! credentials, or connect to the network.
mod capability;
pub mod connector;
mod registry;
mod registry_connector;
mod render;

pub use capability::{
    Format, HarnessAdapter, InstallContext, McpServerSpec, ProjectConfigSnapshot,
};
pub use connector::{
    ConnectorAdapter, ConnectorCommand, ConnectorError, InstallTarget, InstallTargetKind,
    RegisteredTool, TargetInputs, ToolOrigin, parse_registered_tools, plan_install, plan_preflight,
    plan_remove, resolve_install_target,
};
pub use registry::ADAPTERS;
pub use registry_connector::{CONNECTOR_ADAPTERS, ORCA};
pub use render::{
    ExistingEmoEntryConflict, parse_jsonc, parse_strict_json, validate_antigravity_config,
};
