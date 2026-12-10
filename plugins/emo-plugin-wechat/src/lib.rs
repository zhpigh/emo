//! Standalone WeChat (`wechat` / `微信`) channel plugin for emo v2.
//!
//! Speaks frozen Channel Plugin Protocol v1 (NDJSON over stdin/stdout).
//! Supports the official outbound HTTPS JSON long-polling transport by default
//! and an optional internal `kf` transport mode selected via config/env.
//! Message bodies are never persisted to disk or written to logs.

pub mod config;
pub mod login;
pub mod reconnect;
pub mod runtime;
pub mod transport_default;
pub mod transport_kf;
