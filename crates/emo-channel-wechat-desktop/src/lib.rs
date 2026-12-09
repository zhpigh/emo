//! Opt-in personal WeChat desktop connector.
//!
//! The native adapter uses macOS Accessibility for detection only. It does
//! not read chats or interact with the installed WeChat client, and it does
//! not use injection, hooks, private protocols,
//! login-state forgery, cache/database access, screenshot OCR, or AppleScript.
//! Every operation reports an explicit [`DesktopConnectorState`]; locked and
//! unpermissioned sessions fail closed rather than looking empty.
//!
//! [`from_env`] does no platform I/O. The daemon invokes [`Channel::connect`]
//! only after acquiring its exclusive per-home lock, and every AX observation
//! re-checks lock, permission, app version, and UI structure.

mod channel;
pub mod config;
pub mod host;
pub mod model;
pub mod readiness;

#[cfg(target_os = "macos")]
pub mod macos;
#[cfg(not(target_os = "macos"))]
mod unsupported;

use std::sync::Arc;

use emo_core::{Channel, EmoError};

pub use channel::{CONNECTOR_ID, WeChatDesktopChannel};
pub use config::WeChatDesktopConfig;
pub use model::{DesktopUi, UiObservation, VisibleConversation, VisibleTarget, target_id_for};

#[cfg(target_os = "macos")]
use self::macos::MacDesktopUi;
#[cfg(not(target_os = "macos"))]
use self::unsupported::UnsupportedUi;

/// Build the channel only when `EMO_WECHAT_DESKTOP=1` is present. No platform
/// request is made here; the daemon starts the adapter after it owns the home
/// lock. An enabled but locked/unpermissioned connector starts in a degraded
/// state so the Harness can see the real reason.
pub fn from_env() -> Result<Option<Arc<dyn Channel>>, EmoError> {
    let Some(config) = WeChatDesktopConfig::from_env()? else {
        return Ok(None);
    };
    let ui: Arc<dyn DesktopUi> = Arc::new(platform_ui(&config));
    Ok(Some(WeChatDesktopChannel::new(config, ui)))
}

#[cfg(target_os = "macos")]
fn platform_ui(config: &WeChatDesktopConfig) -> MacDesktopUi {
    MacDesktopUi::new(config)
}

#[cfg(not(target_os = "macos"))]
fn platform_ui(_config: &WeChatDesktopConfig) -> UnsupportedUi {
    UnsupportedUi
}

#[cfg(test)]
mod tests;
