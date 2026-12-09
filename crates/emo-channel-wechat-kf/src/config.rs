//! Official WeChat Customer Service (微信客服) configuration.
//!
//! The configuration holds only the values the official `qyapi.weixin.qq.com`
//! contract requires: a CorpID, a CorpSecret, the callback `Token`, the
//! callback `EncodingAESKey`, and the customer-service account id
//! (`open_kfid`). Every secret lives in zeroizing memory and is never logged,
//! never written to disk, and never placed in a URL that emo logs.
//!
//! Reading the environment performs no network I/O. The daemon calls
//! [`crate::WeChatKfChannel::connect`] only after it owns the exclusive
//! per-home lock.

use std::fmt;

use emo_core::{EmoError, EmoResult};
use zeroize::Zeroizing;

/// Enterprise WeChat CorpID.
pub const ENV_CORP_ID: &str = "EMO_WECHAT_KF_CORP_ID";
/// Enterprise WeChat application secret used to mint an access token.
pub const ENV_CORP_SECRET: &str = "EMO_WECHAT_KF_CORP_SECRET";
/// Callback `Token`, at most 32 alphanumeric characters.
pub const ENV_CALLBACK_TOKEN: &str = "EMO_WECHAT_KF_CALLBACK_TOKEN";
/// Callback `EncodingAESKey`, exactly 43 alphanumeric characters.
pub const ENV_ENCODING_AES_KEY: &str = "EMO_WECHAT_KF_ENCODING_AES_KEY";
/// The customer-service account id (`open_kfid`) this connection serves.
pub const ENV_OPEN_KF_ID: &str = "EMO_WECHAT_KF_OPEN_KF_ID";

/// The official WeCom API host that serves every `kf/*` call.
pub const API_HOST: &str = "qyapi.weixin.qq.com";
/// Official access-token endpoint.
pub const TOKEN_PATH: &str = "/cgi-bin/gettoken";
/// Official "read messages and events" endpoint.
pub const SYNC_MSG_PATH: &str = "/cgi-bin/kf/sync_msg";
/// Official "send a customer-service message" endpoint.
pub const SEND_MSG_PATH: &str = "/cgi-bin/kf/send_msg";

/// The official callback `Token` is at most 32 characters.
pub const MAX_TOKEN_BYTES: usize = 32;
/// The official callback `EncodingAESKey` is exactly 43 characters.
pub const ENCODING_AES_KEY_LEN: usize = 43;
const MAX_CREDENTIAL_BYTES: usize = 4 * 1024;
const MAX_OPEN_KFID_BYTES: usize = 128;

/// A local configuration snapshot. It proves that the operator supplied the
/// official values; it does not prove that the tenant is entitled, that the
/// callback is registered, or that any message can be delivered.
pub struct WeChatKfConfig {
    corp_id: String,
    corp_secret: Zeroizing<String>,
    callback_token: Zeroizing<String>,
    encoding_aes_key: Zeroizing<String>,
    open_kfid: String,
}

impl WeChatKfConfig {
    pub fn new(
        corp_id: impl Into<String>,
        corp_secret: impl Into<String>,
        callback_token: impl Into<String>,
        encoding_aes_key: impl Into<String>,
        open_kfid: impl Into<String>,
    ) -> Self {
        Self {
            corp_id: corp_id.into(),
            corp_secret: Zeroizing::new(corp_secret.into()),
            callback_token: Zeroizing::new(callback_token.into()),
            encoding_aes_key: Zeroizing::new(encoding_aes_key.into()),
            open_kfid: open_kfid.into(),
        }
    }

    pub fn corp_id(&self) -> &str {
        &self.corp_id
    }

    pub fn corp_secret(&self) -> &Zeroizing<String> {
        &self.corp_secret
    }

    pub fn callback_token(&self) -> &Zeroizing<String> {
        &self.callback_token
    }

    pub fn encoding_aes_key(&self) -> &Zeroizing<String> {
        &self.encoding_aes_key
    }

    pub fn open_kfid(&self) -> &str {
        &self.open_kfid
    }

    /// Validate every official bound locally.
    ///
    /// A malformed value is a configuration error, never a silent fallback: the
    /// channel reports unavailable instead of pretending to be connected.
    pub fn validate(&self) -> EmoResult<()> {
        if self.corp_id.is_empty() || self.corp_id.len() > MAX_CREDENTIAL_BYTES {
            return Err(EmoError::InvalidInput(format!(
                "{ENV_CORP_ID} must be a non-empty bounded CorpID"
            )));
        }
        if self.corp_secret.is_empty() || self.corp_secret.len() > MAX_CREDENTIAL_BYTES {
            return Err(EmoError::InvalidInput(format!(
                "{ENV_CORP_SECRET} must be a non-empty bounded secret"
            )));
        }
        if !valid_callback_token(self.callback_token.as_str()) {
            return Err(EmoError::InvalidInput(format!(
                "{ENV_CALLBACK_TOKEN} must be at most {MAX_TOKEN_BYTES} alphanumeric characters"
            )));
        }
        if !valid_encoding_aes_key(self.encoding_aes_key.as_str()) {
            return Err(EmoError::InvalidInput(format!(
                "{ENV_ENCODING_AES_KEY} must be exactly {ENCODING_AES_KEY_LEN} alphanumeric characters"
            )));
        }
        if !valid_open_kfid(&self.open_kfid) {
            return Err(EmoError::InvalidInput(format!(
                "{ENV_OPEN_KF_ID} must be a bounded customer-service account id"
            )));
        }
        Ok(())
    }

    /// Read configuration from the environment. Performs no network I/O.
    ///
    /// A partially configured channel is an error rather than a silent
    /// fallback: the operator either configures the whole official contract or
    /// none of it.
    pub fn from_env() -> EmoResult<Option<Self>> {
        let corp_id = std::env::var(ENV_CORP_ID).ok();
        let corp_secret = std::env::var(ENV_CORP_SECRET).ok();
        let callback_token = std::env::var(ENV_CALLBACK_TOKEN).ok();
        let encoding_aes_key = std::env::var(ENV_ENCODING_AES_KEY).ok();
        let open_kfid = std::env::var(ENV_OPEN_KF_ID).ok();
        let present = [
            corp_id.is_some(),
            corp_secret.is_some(),
            callback_token.is_some(),
            encoding_aes_key.is_some(),
            open_kfid.is_some(),
        ];
        if present.iter().all(|value| !value) {
            return Ok(None);
        }
        if present.iter().any(|value| !value) {
            return Err(EmoError::InvalidInput(format!(
                "WeChat Customer Service requires {ENV_CORP_ID}, {ENV_CORP_SECRET}, {ENV_CALLBACK_TOKEN}, {ENV_ENCODING_AES_KEY}, and {ENV_OPEN_KF_ID}"
            )));
        }
        let config = Self::new(
            corp_id.expect("present"),
            corp_secret.expect("present"),
            callback_token.expect("present"),
            encoding_aes_key.expect("present"),
            open_kfid.expect("present"),
        );
        config.validate()?;
        Ok(Some(config))
    }
}

impl fmt::Debug for WeChatKfConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WeChatKfConfig")
            .field("corp_id", &self.corp_id)
            .field("corp_secret", &"<redacted>")
            .field("callback_token", &"<redacted>")
            .field("encoding_aes_key", &"<redacted>")
            .field("open_kfid", &self.open_kfid)
            .finish()
    }
}

/// The official callback `Token` is up to 32 alphanumeric characters.
pub fn valid_callback_token(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_TOKEN_BYTES
        && value.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

/// The official callback `EncodingAESKey` is exactly 43 alphanumeric
/// characters. The last character encodes the 48-byte AES key plus its
/// checksum, so a 43-character alphanumeric value is the official shape.
pub fn valid_encoding_aes_key(value: &str) -> bool {
    value.len() == ENCODING_AES_KEY_LEN && value.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

/// The customer-service account id is a short opaque platform identifier.
pub fn valid_open_kfid(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_OPEN_KFID_BYTES
        && !value.chars().any(char::is_control)
        && !value.chars().any(char::is_whitespace)
}

/// The customer identifier (`external_userid`) is an opaque platform value.
/// emo never accepts one from a caller: destinations are always opaque refs.
pub fn valid_external_userid(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_OPEN_KFID_BYTES
        && !value.chars().any(char::is_control)
        && !value.chars().any(char::is_whitespace)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_config() -> WeChatKfConfig {
        WeChatKfConfig::new(
            "ww-synthetic-corp",
            "synthetic-secret",
            "syntheticToken",
            "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8",
            "wkSYNTHETIC",
        )
    }

    #[test]
    fn official_bounds_are_enforced() {
        assert!(valid_callback_token("a"));
        assert!(valid_callback_token(&"a".repeat(MAX_TOKEN_BYTES)));
        assert!(!valid_callback_token(&"a".repeat(MAX_TOKEN_BYTES + 1)));
        assert!(!valid_callback_token(""));
        assert!(!valid_callback_token("token-with-dash"));
        assert!(!valid_callback_token("token with space"));

        assert!(valid_encoding_aes_key(
            "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8"
        ));
        assert!(!valid_encoding_aes_key(
            "abcdefghijklmnopqrstuvwxyz0123456789ABCDEF"
        ));
        assert!(!valid_encoding_aes_key(
            "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8H"
        ));
        assert!(!valid_encoding_aes_key(
            "abcdefghijklmnopqrstuvwxyz0123456789ABCDEF-"
        ));
    }

    #[test]
    fn configuration_debug_output_redacts_every_secret() {
        let config = test_config();
        let rendered = format!("{config:?}");
        assert!(!rendered.contains("synthetic-secret"));
        assert!(!rendered.contains("syntheticToken"));
        assert!(!rendered.contains("ABCDEFG"));
        assert!(rendered.contains("<redacted>"));
    }

    #[test]
    fn invalid_configuration_is_rejected_with_a_named_environment_variable() {
        let mut config = test_config();
        config.open_kfid = "  ".to_owned();
        let error = config.validate().unwrap_err();
        assert!(error.to_string().contains(ENV_OPEN_KF_ID));

        let mut config = test_config();
        config.callback_token = Zeroizing::new("x".repeat(MAX_TOKEN_BYTES + 1));
        assert!(
            config
                .validate()
                .unwrap_err()
                .to_string()
                .contains(ENV_CALLBACK_TOKEN)
        );

        let mut config = test_config();
        config.encoding_aes_key = Zeroizing::new("short".to_owned());
        assert!(
            config
                .validate()
                .unwrap_err()
                .to_string()
                .contains(ENV_ENCODING_AES_KEY)
        );
    }

    #[test]
    fn a_fully_configured_channel_validates() {
        test_config().validate().unwrap();
    }
}
