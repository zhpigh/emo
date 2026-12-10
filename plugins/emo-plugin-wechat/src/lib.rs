//! Standalone personal WeChat (`wechat` / `微信`) channel plugin for emo v2.
//!
//! Speaks frozen Channel Plugin Protocol v1 (NDJSON over stdin/stdout).
//! Default mode (`EMO_WECHAT_MODE=desktop`) provides desktop-parity personal
//! WeChat access via zero-focus on-device window capture + OCR, real-time
//! inbound diff + Notification Center observation, targeted single/multi/group
//! outbound send with strict fail-closed header verification, and unique WeChat
//! extension actions (`moments_browse`, `moments_like`, `miniprogram_open`, `locate_target`).
//!
//! Strictly zero message bodies or private contact lists on disk or in logs.

pub mod config;
pub mod desktop;
pub mod login;
pub mod reconnect;
pub mod runtime;
pub mod transport_default;
pub mod transport_kf;
