use std::fmt;

use emo_core::{EmoError, EmoResult, SecretBytes};

pub const LINE_ACCESS_TOKEN_ENV: &str = "EMO_LINE_CHANNEL_ACCESS_TOKEN";
pub const LINE_CHANNEL_SECRET_ENV: &str = "EMO_LINE_CHANNEL_SECRET";
const MAX_CREDENTIAL_BYTES: usize = 4_096;

/// Environment-backed LINE credentials.
///
/// Both values are required so configuration cannot silently omit the secret
/// needed by the future, owner-approved webhook verifier. This slice does not
/// use the secret for receive because receive is not implemented.
#[derive(Clone)]
pub struct LineConfig {
    access_token: SecretBytes,
    channel_secret: SecretBytes,
}

impl LineConfig {
    pub(crate) fn access_token(&self) -> &SecretBytes {
        &self.access_token
    }

    #[allow(dead_code)]
    pub(crate) fn channel_secret(&self) -> &SecretBytes {
        &self.channel_secret
    }

    pub fn from_env() -> EmoResult<Option<Self>> {
        let token = std::env::var_os(LINE_ACCESS_TOKEN_ENV);
        let secret = std::env::var_os(LINE_CHANNEL_SECRET_ENV);
        match (token, secret) {
            (None, None) => return Ok(None),
            (Some(_), None) | (None, Some(_)) => {
                return Err(EmoError::InvalidInput(
                    "LINE requires both channel access token and channel secret references".into(),
                ));
            }
            (Some(token), Some(secret)) => {
                let token = zeroize::Zeroizing::new(token.into_string().map_err(|_| {
                    EmoError::InvalidInput("LINE channel access token must be UTF-8".into())
                })?);
                let secret = zeroize::Zeroizing::new(secret.into_string().map_err(|_| {
                    EmoError::InvalidInput("LINE channel secret must be UTF-8".into())
                })?);
                Ok(Some(Self::from_values(token.as_str(), secret.as_str())?))
            }
        }
    }

    pub(crate) fn from_values(access_token: &str, channel_secret: &str) -> EmoResult<Self> {
        validate_credential(access_token, "channel access token")?;
        validate_credential(channel_secret, "channel secret")?;
        Ok(Self {
            access_token: SecretBytes::from_text(access_token),
            channel_secret: SecretBytes::from_text(channel_secret),
        })
    }

    pub fn validate(&self) -> EmoResult<()> {
        validate_credential_bytes(self.access_token.as_bytes(), "channel access token")?;
        validate_credential_bytes(self.channel_secret.as_bytes(), "channel secret")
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

fn validate_credential(value: &str, label: &str) -> EmoResult<()> {
    validate_credential_bytes(value.as_bytes(), label)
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
    fn credentials_are_required_redacted_and_bounded() {
        let config = LineConfig::from_values("synthetic-token", "synthetic-secret").unwrap();
        assert_eq!(config.access_token().as_bytes(), b"synthetic-token");
        assert_eq!(config.channel_secret().as_bytes(), b"synthetic-secret");
        let debug = format!("{config:?}");
        assert!(!debug.contains("synthetic-token"));
        assert!(!debug.contains("synthetic-secret"));
        assert!(debug.contains("<redacted>"));

        for (token, secret) in [
            ("", "synthetic-secret"),
            ("synthetic-token", ""),
            ("token with spaces", "synthetic-secret"),
            ("synthetic-token", "secret\nvalue"),
            (&"x".repeat(4_097), "synthetic-secret"),
        ] {
            let error = LineConfig::from_values(token, secret)
                .unwrap_err()
                .to_string();
            assert!(!error.contains("synthetic-secret"));
            assert!(!error.contains("secret\nvalue"));
        }
    }
}
