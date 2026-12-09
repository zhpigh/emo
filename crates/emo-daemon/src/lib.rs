//! Resident process owning channel connections and the in-memory event ring.
//!
//! No channel implementation runs inside an MCP server or CLI process. Those
//! processes authenticate to this daemon over a local Unix socket.

pub mod client;
pub mod collab;
pub mod confirmation;
pub mod host_channels;
pub mod ipc;
pub mod lock;
pub mod login;
pub mod paths;
pub mod ring;
pub mod server;
pub mod staged;

pub use client::{IpcClient, ensure_running};
pub use collab::{BoundActor, SessionAuthority};
pub use ipc::{Command, Request, Response, ResponseBody};
pub use lock::ExclusiveFileLock;
pub use paths::EmoPaths;
pub use ring::{BoundedRing, RingConfig, RingStats};
pub use server::{
    ChannelFactory, ChannelSource, DaemonHandle, ServerConfig, start, start_with_channels,
};
