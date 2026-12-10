//! Standalone DingTalk (`dingtalk` / `钉钉`) channel plugin for emo v2.
//!
//! Speaks frozen Channel Plugin Protocol v1 (NDJSON over stdin/stdout).
//! Inbound callbacks arrive over the official DingTalk Stream WebSocket
//! protocol (`/v1.0/gateway/connections/open`); outbound sends use the
//! official DingTalk Robot OpenAPI endpoints. Message bodies are never
//! persisted to disk or written to logs.

pub mod config;
pub mod desktop;
pub mod reconnect;
pub mod runtime;
pub mod stream;
pub mod transport;
