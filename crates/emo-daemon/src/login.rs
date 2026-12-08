//! Owner-only channel login over local IPC.
//!
//! The daemon drives the official login flow in-process. Responses carry only
//! the QR content, an opaque login id and a redacted status view: a credential
//! issued by the platform is installed straight into the channel's in-memory
//! session and never crosses IPC, logs, argv or the store.

use std::sync::Arc;

use emo_core::{Channel, EmoError};

use crate::ipc::{Response, ResponseBody};

/// Channel id whose official QR login is exposed over IPC.
pub const WECHAT_LOGIN_CHANNEL: &str = "wechat";

fn unavailable(id: u64) -> Response {
    Response::error(
        id,
        "login_unavailable",
        "WeChat iLink is not enabled; set EMO_WECHAT_ILINK=1 and restart the daemon",
    )
}

fn error_code(error: &EmoError) -> &'static str {
    match error {
        EmoError::NotFound => "login_not_found",
        EmoError::InvalidInput(_) => "invalid_input",
        EmoError::NotPermitted => "policy_denied",
        EmoError::ChannelAuthorizationRevoked => "channel_authorization_revoked",
        _ => "login_failed",
    }
}

fn failure(id: u64, error: EmoError) -> Response {
    // EmoError display text for login paths is already credential-free.
    Response::error(id, error_code(&error), error.to_string())
}

/// Start a login. `permitted` is the daemon policy decision for the channel.
pub async fn start(id: u64, permitted: bool, channel: Option<Arc<dyn Channel>>) -> Response {
    if !permitted {
        return failure(id, EmoError::NotPermitted);
    }
    let Some(channel) = channel else {
        return unavailable(id);
    };
    let Some(login) = channel.login() else {
        return unavailable(id);
    };
    match login.login_start().await {
        Ok(start) => Response::new(id, ResponseBody::LoginStarted { start }),
        Err(error) => failure(id, error),
    }
}

/// Run one long-poll step for a pending login.
pub async fn status(
    id: u64,
    permitted: bool,
    channel: Option<Arc<dyn Channel>>,
    login_id: &str,
    verify_code: Option<&str>,
) -> Response {
    if !permitted {
        return failure(id, EmoError::NotPermitted);
    }
    let Some(channel) = channel else {
        return unavailable(id);
    };
    let Some(login) = channel.login() else {
        return unavailable(id);
    };
    match login.login_status(login_id, verify_code).await {
        Ok(status) => Response::new(id, ResponseBody::LoginStatus { status }),
        Err(error) => failure(id, error),
    }
}

/// Revoke and zeroize the in-memory session. Logout is always permitted so an
/// owner can drop a credential even after narrowing policy.
pub async fn logout(id: u64, channel: Option<Arc<dyn Channel>>) -> Response {
    let Some(channel) = channel else {
        return unavailable(id);
    };
    let Some(login) = channel.login() else {
        return unavailable(id);
    };
    match login.logout().await {
        Ok(()) => Response::new(id, ResponseBody::LoggedOut),
        Err(error) => failure(id, error),
    }
}
