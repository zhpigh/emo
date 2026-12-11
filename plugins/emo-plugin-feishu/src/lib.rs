//! Standalone Feishu (`feishu` / `飞书`) channel plugin for emo v2.
//!
//! Speaks frozen Channel Plugin Protocol v1 (NDJSON over stdin/stdout).
//! Inbound events arrive over the official Feishu WebSocket long-connection
//! protocol (`/callback/ws/endpoint` + `pbbp2.Frame`); outbound sends use the
//! official Feishu OpenAPI REST endpoints. Message bodies are never persisted
//! to disk or written to logs.

pub mod avatar;
pub mod config;
pub mod content;
pub mod frame;
pub mod local;
pub mod reconnect;
pub mod runtime;
pub mod transport;
pub mod ws;
