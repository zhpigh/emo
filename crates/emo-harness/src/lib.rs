//! Official user-scope MCP stdio configuration contracts. Does not run any
//! Harness, start a daemon, read credentials, or connect to the network.
mod capability;
mod registry;
mod render;

pub use capability::{
    Format, HarnessAdapter, InstallContext, McpServerSpec, ProjectConfigSnapshot,
};
pub use registry::ADAPTERS;
pub use render::{parse_jsonc, parse_strict_json};
