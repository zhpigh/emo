use std::ffi::OsStr;
use std::fmt;

use emo_core::{EmoError, EmoResult, SecretBytes};

pub const LINE_ACCESS_TOKEN_ENV: &str = "EMO_LINE_CHANNEL_ACCESS_TOKEN";
pub const LINE_CHANNEL_SECRET_ENV: &str = "EMO_LINE_CHANNEL_SECRET";
const MAX_CREDENTIAL_BYTES: usize = 4_096;

/// Environment-backed LINE credentials.
///
/// Push requires only the channel access token. The channel secret is optional
/// until a future owner-approved webhook verifier exists; receive remains blocked
/// whether or not the secret is present.
#[derive(Clone)]
pub struct LineConfig {
    access_token: SecretBytes,
    channel_secret: Option<SecretBytes>,
}

impl LineConfig {
    pub(crate) fn access_token(&self) -> &SecretBytes {
        &self.access_token
    }

    #[allow(dead_code)]
    pub(crate) fn channel_secret(&self) -> Option<&SecretBytes> {
        self.channel_secret.as_ref()
    }

    pub fn from_env() -> EmoResult<Option<Self>> {
        let token = std::env::var_os(LINE_ACCESS_TOKEN_ENV);
        let secret = std::env::var_os(LINE_CHANNEL_SECRET_ENV);
        validate_credentials(token.as_deref(), secret.as_deref())?;
        match (token, secret) {
            (None, None) => Ok(None),
            (None, Some(_)) => Err(EmoError::InvalidInput(
                "LINE channel secret requires a channel access token".into(),
            )),
            (Some(token), secret) => {
                let token = zeroize::Zeroizing::new(token.into_string().map_err(|_| {
                    EmoError::InvalidInput("LINE channel access token must be UTF-8".into())
                })?);
                let secret = secret
                    .map(|secret| {
                        let secret =
                            zeroize::Zeroizing::new(secret.into_string().map_err(|_| {
                                EmoError::InvalidInput("LINE channel secret must be UTF-8".into())
                            })?);
                        Ok::<_, EmoError>(secret)
                    })
                    .transpose()?;
                Ok(Some(Self::from_values(
                    token.as_str(),
                    secret.as_ref().map(|secret| secret.as_str()),
                )?))
            }
        }
    }

    /// Construct a validated configuration from hermetic fixture values.
    #[cfg(any(test, feature = "test-transport"))]
    pub fn for_test(access_token: &str, channel_secret: Option<&str>) -> EmoResult<Self> {
        Self::from_values(access_token, channel_secret)
    }

    pub(crate) fn from_values(access_token: &str, channel_secret: Option<&str>) -> EmoResult<Self> {
        validate_credentials(
            Some(OsStr::new(access_token)),
            channel_secret.map(OsStr::new),
        )?;
        let channel_secret = channel_secret.map(SecretBytes::from_text);
        Ok(Self {
            access_token: SecretBytes::from_text(access_token),
            channel_secret,
        })
    }

    pub fn validate(&self) -> EmoResult<()> {
        validate_credential_bytes(self.access_token.as_bytes(), "channel access token")?;
        if let Some(secret) = &self.channel_secret {
            validate_credential_bytes(secret.as_bytes(), "channel secret")?;
        }
        Ok(())
    }
}

impl fmt::Debug for LineConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("LineConfig")
            .field("access_token", &self.access_token)
            .field("channel_secret", &self.channel_secret)
            .finish()
    }
}

/// Apply the complete daemon-startup LINE credential contract without network
/// access or exposing credential values.
///
/// Both values absent means LINE is not configured. A channel secret without an
/// access token is invalid. Present values must be UTF-8, contain 1..=4096
/// printable ASCII bytes without whitespace, and the access token is required
/// whenever either value is present.
pub fn validate_credentials(
    access_token: Option<&OsStr>,
    channel_secret: Option<&OsStr>,
) -> EmoResult<()> {
    match (access_token, channel_secret) {
        (None, None) => Ok(()),
        (None, Some(_)) => Err(EmoError::InvalidInput(
            "LINE channel secret requires a channel access token".into(),
        )),
        (Some(access_token), channel_secret) => {
            let access_token = access_token.to_str().ok_or_else(|| {
                EmoError::InvalidInput("LINE channel access token must be UTF-8".into())
            })?;
            validate_credential_bytes(access_token.as_bytes(), "channel access token")?;
            if let Some(secret) = channel_secret {
                let secret = secret.to_str().ok_or_else(|| {
                    EmoError::InvalidInput("LINE channel secret must be UTF-8".into())
                })?;
                validate_credential_bytes(secret.as_bytes(), "channel secret")?;
            }
            Ok(())
        }
    }
}

fn validate_credential_bytes(value: &[u8], label: &str) -> EmoResult<()> {
    if value.is_empty() || value.len() > MAX_CREDENTIAL_BYTES {
        return Err(EmoError::InvalidInput(format!(
            "LINE {label} must contain 1..={MAX_CREDENTIAL_BYTES} bytes"
        )));
    }
    if !value.iter().all(|byte| (0x21..=0x7e).contains(byte)) {
        return Err(EmoError::InvalidInput(format!(
            "LINE {label} must contain printable ASCII without whitespace"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn access_token_is_required_redacted_and_bounded() {
        let config = LineConfig::from_values("synthetic-token", Some("synthetic-secret")).unwrap();
        assert_eq!(config.access_token().as_bytes(), b"synthetic-token");
        assert_eq!(
            config.channel_secret().unwrap().as_bytes(),
            b"synthetic-secret"
        );
        let debug = format!("{config:?}");
        assert!(!debug.contains("synthetic-token"));
        assert!(!debug.contains("synthetic-secret"));
        assert!(debug.contains("<redacted>"));

        for (token, secret) in [
            ("", Some("synthetic-secret")),
            ("synthetic-token", Some("")),
            ("token with spaces", Some("synthetic-secret")),
            ("synthetic-token", Some("secret\nvalue")),
            (&"x".repeat(4_097), None),
            ("synthetic-token", Some(&"x".repeat(4_097))),
        ] {
            let error = LineConfig::from_values(token, secret)
                .unwrap_err()
                .to_string();
            assert!(!error.contains("synthetic-secret"));
            assert!(!error.contains("secret\nvalue"));
        }
    }

    #[test]
    fn push_configuration_does_not_require_the_future_webhook_secret() {
        let config = LineConfig::from_values("synthetic-token", None).unwrap();
        config.validate().unwrap();
        assert!(config.channel_secret().is_none());
        let debug = format!("{config:?}");
        assert!(!debug.contains("synthetic-token"));
        assert!(debug.contains("channel_secret: None"));
    }

    #[test]
    fn pure_credential_validation_matches_startup_presence_and_value_rules() {
        validate_credentials(None, None).unwrap();
        validate_credentials(Some(OsStr::new("synthetic-token")), None).unwrap();
        validate_credentials(
            Some(OsStr::new("synthetic-token")),
            Some(OsStr::new("synthetic-secret")),
        )
        .unwrap();
        let oversized = "x".repeat(4_097);
        for (token, secret) in [
            (None, Some(OsStr::new("synthetic-secret"))),
            (Some(OsStr::new("")), None),
            (Some(OsStr::new("token with spaces")), None),
            (
                Some(OsStr::new("synthetic-token")),
                Some(OsStr::new("secret\nvalue")),
            ),
            (Some(OsStr::new(&oversized)), None),
        ] {
            let error = validate_credentials(token, secret).unwrap_err().to_string();
            assert!(!error.contains("synthetic-secret"));
            assert!(!error.contains("secret\nvalue"));
        }
    }

    #[cfg(unix)]
    #[test]
    fn pure_credential_validation_rejects_non_utf8_without_echoing_values() {
        use std::os::unix::ffi::OsStrExt;

        let invalid = OsStr::from_bytes(b"synthetic-\xff-token");
        let error = validate_credentials(Some(invalid), None)
            .unwrap_err()
            .to_string();
        assert!(error.contains("UTF-8"));
        assert!(!error.contains("synthetic-"));
    }
}
