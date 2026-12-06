use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::Duration;

use emo_core::{DesktopReasonCode, EmoError};

use crate::readiness::valid_supported_version_prefix;

pub const ENV_ENABLE: &str = "EMO_WECHAT_DESKTOP";
pub const ENV_APP_PATH: &str = "EMO_WECHAT_DESKTOP_APP_PATH";
pub const ENV_ALLOWED_TARGETS: &str = "EMO_WECHAT_DESKTOP_ALLOWED_TARGETS";
pub const ENV_SUPPORTED_VERSION: &str = "EMO_WECHAT_DESKTOP_SUPPORTED_VERSION_PREFIX";
pub const ENV_POLL_MS: &str = "EMO_WECHAT_DESKTOP_POLL_MS";

pub const DEFAULT_APP_PATH: &str = "/Applications/WeChat.app";
pub const DEFAULT_SUPPORTED_VERSION_PREFIX: &str = "4.2.1";
pub const DEFAULT_POLL_MS: u64 = 750;

/// Opt-in configuration for the accessibility-driven personal WeChat desktop
/// connector. It contains no message content and performs no I/O.
#[derive(Debug, Clone)]
pub struct WeChatDesktopConfig {
    app_path: PathBuf,
    supported_version_prefix: String,
    allowed_targets: BTreeSet<String>,
    poll_interval: Duration,
}

impl WeChatDesktopConfig {
    /// Build a configuration without performing platform I/O.
    ///
    /// The supported-version prefix is trimmed and must be a non-empty literal
    /// using only ASCII letters, digits, `.`, `-`, `_`, or `+`. Invalid values
    /// fail here before a desktop UI, readiness evaluation, or send path can be
    /// constructed.
    pub fn new(
        app_path: impl Into<PathBuf>,
        supported_version_prefix: impl Into<String>,
        allowed_targets: impl IntoIterator<Item = String>,
        poll_interval: Duration,
    ) -> Result<Self, EmoError> {
        let supported_version_prefix = supported_version_prefix.into();
        let supported_version_prefix =
            normalize_supported_version_prefix(&supported_version_prefix)?;
        Ok(Self {
            app_path: app_path.into(),
            supported_version_prefix,
            allowed_targets: allowed_targets.into_iter().collect(),
            poll_interval,
        })
    }

    /// Returns `None` unless the owner explicitly sets `EMO_WECHAT_DESKTOP=1`.
    /// Enabling the connector never grants Accessibility permission and never
    /// unlocks the screen; those remain operating-system owner actions.
    pub fn from_env() -> Result<Option<Self>, EmoError> {
        let enabled = std::env::var(ENV_ENABLE).ok();
        let Some(enabled) = enabled else {
            return Ok(None);
        };
        if emo_core::config::parse_config_bool(&enabled) != Some(true) {
            return Ok(None);
        }

        let app_path = std::env::var_os(ENV_APP_PATH)
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(DEFAULT_APP_PATH));
        let supported_version_prefix = std::env::var(ENV_SUPPORTED_VERSION)
            .unwrap_or_else(|_| DEFAULT_SUPPORTED_VERSION_PREFIX.to_owned());
        let allowed_targets = comma_list(ENV_ALLOWED_TARGETS)?;
        let poll_interval = match std::env::var(ENV_POLL_MS) {
            Ok(value) => {
                let millis = emo_core::config::parse_wechat_poll_ms(&value).ok_or_else(|| {
                    EmoError::InvalidInput(format!("{ENV_POLL_MS} must be an unsigned integer"))
                })?;
                Duration::from_millis(millis)
            }
            Err(std::env::VarError::NotPresent) => Duration::from_millis(DEFAULT_POLL_MS),
            Err(error) => {
                return Err(EmoError::InvalidInput(format!(
                    "{ENV_POLL_MS} is not valid UTF-8: {error}"
                )));
            }
        };

        Ok(Some(Self::new(
            app_path,
            supported_version_prefix,
            allowed_targets,
            poll_interval,
        )?))
    }

    pub fn app_path(&self) -> &std::path::Path {
        &self.app_path
    }

    pub fn supported_version_prefix(&self) -> &str {
        &self.supported_version_prefix
    }

    pub fn allowed_targets(&self) -> &BTreeSet<String> {
        &self.allowed_targets
    }

    pub fn allows_target(&self, target_id: &str) -> bool {
        self.allowed_targets.contains(target_id)
    }

    pub fn send_allowlist_configured(&self) -> bool {
        !self.allowed_targets.is_empty()
    }

    pub fn poll_interval(&self) -> Duration {
        self.poll_interval
    }

    pub fn opt_in_required_error() -> EmoError {
        DesktopFailureError::make(
            emo_core::DesktopConnectorState::Error,
            DesktopReasonCode::OptInRequired,
        )
    }
}

struct DesktopFailureError;

impl DesktopFailureError {
    fn make(state: emo_core::DesktopConnectorState, reason: DesktopReasonCode) -> EmoError {
        emo_core::DesktopFailure::error(state, reason)
    }
}

fn normalize_supported_version_prefix(prefix: &str) -> Result<String, EmoError> {
    if !valid_supported_version_prefix(prefix) {
        return Err(EmoError::InvalidInput(
            "WeChat desktop supported version prefix must be a non-empty literal using only ASCII letters, digits, '.', '-', '_', or '+'".into(),
        ));
    }
    Ok(prefix.trim().to_owned())
}

fn comma_list(name: &str) -> Result<Vec<String>, EmoError> {
    match std::env::var(name) {
        Ok(value) => Ok(value
            .split(',')
            .map(str::trim)
            .filter(|item| !item.is_empty())
            .map(str::to_owned)
            .collect()),
        Err(std::env::VarError::NotPresent) => Ok(Vec::new()),
        Err(error) => Err(EmoError::InvalidInput(format!(
            "{name} is not valid UTF-8: {error}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_constructor_rejects_invalid_prefixes_before_any_consumer() {
        for prefix in [
            "",
            " ",
            " \t\n",
            "*",
            " * ",
            "4.*",
            "*4.2",
            "4.?",
            "4.[2]",
            "4.2|3",
            "4.2/3",
            "4.2\\3",
            "4.2 {3}",
            "4.2 beta",
            "4.2\0beta",
        ] {
            let result = WeChatDesktopConfig::new(
                "/Applications/WeChat.app",
                prefix,
                Vec::new(),
                Duration::from_millis(500),
            );
            assert!(
                matches!(result, Err(EmoError::InvalidInput(_))),
                "prefix {prefix:?} must fail configuration before a UI or send path exists"
            );
        }
    }

    #[test]
    fn public_constructor_normalizes_a_valid_prefix() {
        let config = WeChatDesktopConfig::new(
            "/Applications/WeChat.app",
            " 4.2.1\t",
            Vec::new(),
            Duration::from_millis(500),
        )
        .unwrap();
        assert_eq!(config.supported_version_prefix(), "4.2.1");
    }

    #[test]
    fn send_allowlist_is_exact_and_empty_means_no_send() {
        let config = WeChatDesktopConfig::new(
            "/Applications/WeChat.app",
            "4.2.",
            vec!["abc".to_owned()],
            Duration::from_millis(500),
        )
        .unwrap();
        assert!(config.allows_target("abc"));
        assert!(!config.allows_target("abcd"));
        let empty = WeChatDesktopConfig::new(
            "/Applications/WeChat.app",
            "4.2.",
            Vec::new(),
            Duration::from_millis(500),
        )
        .unwrap();
        assert!(!empty.send_allowlist_configured());
        assert!(!empty.allows_target("abc"));
    }
}
