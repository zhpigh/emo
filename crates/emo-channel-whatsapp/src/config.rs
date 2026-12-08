use std::fmt;

use emo_core::{
    EmoError, EmoResult,
    config::{
        parse_config_bool, parse_whatsapp_allowed_recipients, valid_whatsapp_account_id,
        valid_whatsapp_destination, valid_whatsapp_graph_version, valid_whatsapp_recipient_list,
    },
};
use zeroize::Zeroizing;

pub const ENV_ACCESS_TOKEN: &str = "EMO_WHATSAPP_ACCESS_TOKEN";
pub const ENV_PHONE_NUMBER_ID: &str = "EMO_WHATSAPP_PHONE_NUMBER_ID";
pub const ENV_GRAPH_VERSION: &str = "EMO_WHATSAPP_GRAPH_VERSION";
pub const ENV_ALLOWED_RECIPIENTS: &str = "EMO_WHATSAPP_ALLOWED_RECIPIENTS";
pub const ENV_SEND_AUTHORIZED: &str = "EMO_WHATSAPP_SEND_AUTHORIZED";
pub const ENV_VERIFY_TOKEN: &str = "EMO_WHATSAPP_VERIFY_TOKEN";
pub const DEFAULT_GRAPH_VERSION: &str = "v27.0";
const MAX_TOKEN_BYTES: usize = 16 * 1024;

/// Local outbound configuration readiness. This does not prove that the token
/// is valid, the business is authorized, the number is registered, or a message
/// can be delivered.
pub struct WhatsAppConfig {
    access_token: Zeroizing<String>,
    phone_number_id: String,
    graph_version: String,
    allowed_recipients: Zeroizing<Vec<String>>,
    send_authorized: bool,
}

impl WhatsAppConfig {
    pub fn new(
        access_token: impl Into<String>,
        phone_number_id: impl Into<String>,
        graph_version: impl Into<String>,
        allowed_recipients: impl Into<Vec<String>>,
        send_authorized: bool,
    ) -> Self {
        Self {
            access_token: Zeroizing::new(access_token.into()),
            phone_number_id: phone_number_id.into(),
            graph_version: graph_version.into(),
            allowed_recipients: Zeroizing::new(allowed_recipients.into()),
            send_authorized,
        }
    }

    pub fn validate(&self) -> EmoResult<()> {
        if self.access_token.is_empty()
            || self.access_token.len() > MAX_TOKEN_BYTES
            || self.access_token.trim().is_empty()
        {
            return Err(EmoError::Channel(format!(
                "{ENV_ACCESS_TOKEN} must be a non-empty bounded token"
            )));
        }
        if !valid_whatsapp_account_id(&self.phone_number_id) {
            return Err(EmoError::Channel(format!(
                "{ENV_PHONE_NUMBER_ID} must be a bounded decimal phone-number id"
            )));
        }
        if !valid_whatsapp_graph_version(&self.graph_version) {
            return Err(EmoError::Channel(format!(
                "{ENV_GRAPH_VERSION} must use the canonical v{{major}}.{{minor}} form"
            )));
        }
        if !valid_whatsapp_recipient_list(&self.allowed_recipients) {
            return Err(EmoError::Channel(format!(
                "{ENV_ALLOWED_RECIPIENTS} must contain 1..=128 unique canonical phone:<8-15 decimal digits> targets within 8192 bytes"
            )));
        }
        if !self.send_authorized {
            return Err(EmoError::Channel(format!(
                "{ENV_SEND_AUTHORIZED} must be explicitly set to true"
            )));
        }
        Ok(())
    }

    pub fn phone_number_id(&self) -> &str {
        &self.phone_number_id
    }

    pub fn graph_version(&self) -> &str {
        &self.graph_version
    }

    pub fn allows_destination(&self, destination: &str) -> bool {
        self.allowed_recipients
            .iter()
            .any(|allowed| allowed == destination)
    }

    pub fn into_parts(
        self,
    ) -> (
        Zeroizing<String>,
        String,
        String,
        Zeroizing<Vec<String>>,
        bool,
    ) {
        (
            self.access_token,
            self.phone_number_id,
            self.graph_version,
            self.allowed_recipients,
            self.send_authorized,
        )
    }

    /// Read environment variable names and values only in the daemon process.
    /// No network request, file access, or live account check is performed.
    pub fn from_env() -> EmoResult<Option<Self>> {
        let token = std::env::var_os(ENV_ACCESS_TOKEN);
        let phone_number_id = std::env::var_os(ENV_PHONE_NUMBER_ID);
        let graph_version = std::env::var_os(ENV_GRAPH_VERSION);
        let allowed_recipients = std::env::var_os(ENV_ALLOWED_RECIPIENTS);
        let send_authorized = std::env::var_os(ENV_SEND_AUTHORIZED);
        if token.is_none() {
            if phone_number_id.is_some()
                || graph_version.is_some()
                || allowed_recipients.is_some()
                || send_authorized.is_some()
            {
                return Err(EmoError::Channel(format!(
                    "{ENV_ACCESS_TOKEN} is required when WhatsApp Cloud options are set"
                )));
            }
            return Ok(None);
        }
        let access_token = Zeroizing::new(
            token
                .and_then(|value| value.into_string().ok())
                .ok_or_else(|| {
                    EmoError::Channel(format!("{ENV_ACCESS_TOKEN} must be valid UTF-8"))
                })?,
        );
        let phone_number_id = phone_number_id
            .ok_or_else(|| {
                EmoError::Channel(format!(
                    "{ENV_PHONE_NUMBER_ID} is required when {ENV_ACCESS_TOKEN} is set"
                ))
            })?
            .into_string()
            .map_err(|_| EmoError::Channel(format!("{ENV_PHONE_NUMBER_ID} must be valid UTF-8")))?;
        let graph_version = match graph_version {
            Some(value) => value.into_string().map_err(|_| {
                EmoError::Channel(format!("{ENV_GRAPH_VERSION} must be valid UTF-8"))
            })?,
            None => DEFAULT_GRAPH_VERSION.to_owned(),
        };
        let allowed_recipients = Zeroizing::new(
            allowed_recipients
                .ok_or_else(|| {
                    EmoError::Channel(format!(
                        "{ENV_ALLOWED_RECIPIENTS} is required when {ENV_ACCESS_TOKEN} is set"
                    ))
                })?
                .into_string()
                .map_err(|_| {
                    EmoError::Channel(format!("{ENV_ALLOWED_RECIPIENTS} must be valid UTF-8"))
                })?,
        );
        let allowed_recipients = parse_whatsapp_allowed_recipients(&allowed_recipients)
            .ok_or_else(|| {
                EmoError::Channel(format!(
                    "{ENV_ALLOWED_RECIPIENTS} must contain 1..=128 unique canonical phone:<8-15 decimal digits> targets within 8192 bytes"
                ))
            })?;
        let send_authorized = send_authorized
            .ok_or_else(|| {
                EmoError::Channel(format!(
                    "{ENV_SEND_AUTHORIZED} is required when {ENV_ACCESS_TOKEN} is set"
                ))
            })?
            .into_string()
            .map_err(|_| EmoError::Channel(format!("{ENV_SEND_AUTHORIZED} must be valid UTF-8")))
            .and_then(|value| {
                parse_config_bool(&value).ok_or_else(|| {
                    EmoError::Channel(format!("{ENV_SEND_AUTHORIZED} must be a boolean"))
                })
            })?;
        let config = Self {
            access_token,
            phone_number_id,
            graph_version,
            allowed_recipients: Zeroizing::new(allowed_recipients),
            send_authorized,
        };
        config.validate()?;
        Ok(Some(config))
    }
}

impl fmt::Debug for WhatsAppConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("WhatsAppConfig")
            .field("access_token", &"<redacted>")
            .field("phone_number_id", &self.phone_number_id)
            .field("graph_version", &self.graph_version)
            .field("allowed_recipients", &"<redacted>")
            .field("send_authorized", &self.send_authorized)
            .finish()
    }
}

/// Destinations are explicit E.164 phone numbers in canonical `phone:<digits>`
/// form. The plus sign and all other punctuation are rejected so a target cannot
/// silently change meaning between policy matching and the API request.
pub fn normalize_destination(value: &str) -> EmoResult<&str> {
    if !valid_whatsapp_destination(value) {
        return Err(EmoError::InvalidInput(
            "WhatsApp destination must be phone:<8-15 decimal digits>".into(),
        ));
    }
    Ok(value.strip_prefix("phone:").expect("validated destination"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_config() -> WhatsAppConfig {
        WhatsAppConfig::new(
            "synthetic-token-canary",
            "106540352242922",
            DEFAULT_GRAPH_VERSION,
            vec!["phone:8613812345678".to_owned()],
            true,
        )
    }

    #[test]
    fn validates_outbound_readiness_without_exposing_secrets_or_recipients() {
        let config = valid_config();
        config.validate().unwrap();
        assert_eq!(config.phone_number_id(), "106540352242922");
        assert_eq!(config.graph_version(), DEFAULT_GRAPH_VERSION);
        assert!(config.allows_destination("phone:8613812345678"));
        assert!(!config.allows_destination("phone:8613812345679"));
        let debug = format!("{config:?}");
        assert!(!debug.contains("synthetic-token-canary"));
        assert!(!debug.contains("8613812345678"));

        for config in [
            WhatsAppConfig::new(
                "",
                "106540352242922",
                DEFAULT_GRAPH_VERSION,
                vec!["phone:8613812345678".into()],
                true,
            ),
            WhatsAppConfig::new(
                "   ",
                "106540352242922",
                DEFAULT_GRAPH_VERSION,
                vec!["phone:8613812345678".into()],
                true,
            ),
            WhatsAppConfig::new(
                "synthetic-token-canary",
                "",
                DEFAULT_GRAPH_VERSION,
                vec!["phone:8613812345678".into()],
                true,
            ),
            WhatsAppConfig::new(
                "synthetic-token-canary",
                "+106540352242922",
                DEFAULT_GRAPH_VERSION,
                vec!["phone:8613812345678".into()],
                true,
            ),
            WhatsAppConfig::new(
                "synthetic-token-canary",
                "106540352242922",
                "latest",
                vec!["phone:8613812345678".into()],
                true,
            ),
            WhatsAppConfig::new(
                "synthetic-token-canary",
                "106540352242922",
                DEFAULT_GRAPH_VERSION,
                Vec::new(),
                true,
            ),
            WhatsAppConfig::new(
                "synthetic-token-canary",
                "106540352242922",
                DEFAULT_GRAPH_VERSION,
                vec!["8613812345678".into()],
                true,
            ),
            WhatsAppConfig::new(
                "synthetic-token-canary",
                "106540352242922",
                DEFAULT_GRAPH_VERSION,
                vec!["phone:8613812345678".into(), "phone:8613812345678".into()],
                true,
            ),
            WhatsAppConfig::new(
                "synthetic-token-canary",
                "106540352242922",
                DEFAULT_GRAPH_VERSION,
                vec!["phone:8613812345678".into()],
                false,
            ),
        ] {
            assert!(config.validate().is_err());
        }
    }

    #[test]
    fn destinations_require_explicit_canonical_phone_targets() {
        assert_eq!(
            normalize_destination("phone:8613812345678").unwrap(),
            "8613812345678"
        );
        for value in [
            "",
            "8613812345678",
            "+8613812345678",
            "phone:+8613812345678",
            "phone:1234567",
            "phone:1234567890123456",
            "phone:8613 81234567",
            "user:8613812345678",
        ] {
            assert!(normalize_destination(value).is_err(), "{value:?}");
        }
    }
}
