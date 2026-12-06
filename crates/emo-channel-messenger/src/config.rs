use std::collections::BTreeSet;
use std::fmt;

use emo_core::config::parse_config_bool;
use emo_core::{EmoError, EmoResult};
use zeroize::Zeroizing;

pub const ENV_PAGE_ACCESS_TOKEN: &str = "EMO_MESSENGER_PAGE_ACCESS_TOKEN";
pub const ENV_PAGE_ID: &str = "EMO_MESSENGER_PAGE_ID";
pub const ENV_ALLOWED_PSIDS: &str = "EMO_MESSENGER_ALLOWED_PSIDS";
pub const ENV_SEND_AUTHORIZED: &str = "EMO_MESSENGER_SEND_AUTHORIZED";
pub const API_BASE: &str = "https://graph.facebook.com/v27.0";
pub const RECEIVE_REASON_CODE: &str = "public_ingress_paused";

const MAX_TOKEN_BYTES: usize = 4_096;
const MAX_ALLOWLIST_ENTRIES: usize = 128;
const MAX_ALLOWLIST_BYTES: usize = 8_192;
const MAX_NUMERIC_ID_LEN: usize = 32;

/// Locally validated Messenger outbound configuration. Construction performs no
/// network I/O. Secret values and recipient identifiers are redacted from Debug.
#[derive(Clone)]
pub struct MessengerConfig {
    page_access_token: Zeroizing<String>,
    page_id: String,
    allowed_psids: BTreeSet<String>,
    send_authorized: bool,
}

/// Honest readiness for the implemented slice. `outbound_configured` is only a
/// local configuration fact; it does not prove Meta authorization or delivery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MessengerReadiness {
    pub outbound_configured: bool,
    pub send_authorized: bool,
    pub receive_available: bool,
    pub receive_reason_code: &'static str,
}

impl MessengerConfig {
    pub fn new(
        page_access_token: impl Into<String>,
        page_id: impl Into<String>,
        allowed_psids: impl Into<String>,
        send_authorized: bool,
    ) -> EmoResult<Self> {
        Self::new_zeroizing(
            Zeroizing::new(page_access_token.into()),
            page_id.into(),
            allowed_psids.into(),
            send_authorized,
        )
    }

    fn new_zeroizing(
        page_access_token: Zeroizing<String>,
        page_id: String,
        allowed_psids: String,
        send_authorized: bool,
    ) -> EmoResult<Self> {
        let config = Self {
            page_access_token,
            page_id,
            allowed_psids: BTreeSet::new(),
            send_authorized,
        };
        config.validate()?;
        let allowed_psids = parse_allowed_psids(&allowed_psids)?;
        Ok(Self {
            allowed_psids,
            ..config
        })
    }

    /// Return `None` only when no Messenger setting is present. Partial or
    /// explicitly disabled outbound configuration fails closed.
    pub fn from_env() -> EmoResult<Option<Self>> {
        let names = [
            ENV_PAGE_ACCESS_TOKEN,
            ENV_PAGE_ID,
            ENV_ALLOWED_PSIDS,
            ENV_SEND_AUTHORIZED,
        ];
        if !names.iter().any(|name| std::env::var_os(name).is_some()) {
            return Ok(None);
        }

        let page_access_token = Zeroizing::new(read_required(ENV_PAGE_ACCESS_TOKEN)?);
        let page_id = read_required(ENV_PAGE_ID)?;
        let allowed_psids = read_required(ENV_ALLOWED_PSIDS)?;
        let send_authorized = read_required(ENV_SEND_AUTHORIZED)?;
        let send_authorized = parse_config_bool(&send_authorized).ok_or_else(|| {
            EmoError::InvalidInput(format!("{ENV_SEND_AUTHORIZED} must be true or false"))
        })?;
        Ok(Some(Self::new_zeroizing(
            page_access_token,
            page_id,
            allowed_psids,
            send_authorized,
        )?))
    }

    pub fn validate(&self) -> EmoResult<()> {
        let token = self.page_access_token.as_str();
        if token.is_empty()
            || token.len() > MAX_TOKEN_BYTES
            || token
                .bytes()
                .any(|byte| byte.is_ascii_whitespace() || byte.is_ascii_control())
        {
            return Err(EmoError::InvalidInput(
                "Messenger Page access token is empty, too long, or contains whitespace".into(),
            ));
        }
        validate_numeric_id(&self.page_id, ENV_PAGE_ID)?;
        if !self.send_authorized {
            return Err(EmoError::NotPermitted);
        }
        Ok(())
    }

    pub fn page_access_token(&self) -> &str {
        &self.page_access_token
    }

    pub fn page_id(&self) -> &str {
        &self.page_id
    }

    pub fn allows_psid(&self, psid: &str) -> bool {
        self.allowed_psids.contains(psid)
    }

    pub fn readiness(&self) -> MessengerReadiness {
        MessengerReadiness {
            outbound_configured: true,
            send_authorized: self.send_authorized,
            receive_available: false,
            receive_reason_code: RECEIVE_REASON_CODE,
        }
    }
}

impl fmt::Debug for MessengerConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("MessengerConfig")
            .field("page_access_token", &"<redacted>")
            .field("page_id", &"<redacted>")
            .field("allowed_psids", &"<redacted>")
            .field("send_authorized", &self.send_authorized)
            .finish()
    }
}

fn read_required(name: &str) -> EmoResult<String> {
    std::env::var(name).map_err(|_| {
        EmoError::InvalidInput(format!(
            "{name} is required when the Messenger channel is configured"
        ))
    })
}

pub(crate) fn validate_numeric_id(value: &str, field: &str) -> EmoResult<()> {
    if value.is_empty()
        || value.len() > MAX_NUMERIC_ID_LEN
        || !value.bytes().all(|byte| byte.is_ascii_digit())
        || value.parse::<u64>().is_err()
        || value.bytes().all(|byte| byte == b'0')
    {
        return Err(EmoError::InvalidInput(format!(
            "{field} must be a positive numeric identifier"
        )));
    }
    Ok(())
}

fn parse_allowed_psids(value: &str) -> EmoResult<BTreeSet<String>> {
    if value.len() > MAX_ALLOWLIST_BYTES {
        return Err(EmoError::InvalidInput(
            "Messenger PSID allowlist exceeds the local safety limit".into(),
        ));
    }
    let mut allowed = BTreeSet::new();
    let mut entries = 0;
    for item in value.split(',') {
        entries += 1;
        if entries > MAX_ALLOWLIST_ENTRIES {
            return Err(EmoError::InvalidInput(
                "Messenger PSID allowlist contains too many entries".into(),
            ));
        }
        let psid = item.trim();
        validate_numeric_id(psid, ENV_ALLOWED_PSIDS)?;
        allowed.insert(psid.to_owned());
    }
    if allowed.is_empty() {
        return Err(EmoError::InvalidInput(
            "Messenger requires a non-empty PSID allowlist".into(),
        ));
    }
    Ok(allowed)
}

pub(crate) fn validate_message_id(value: &str) -> EmoResult<()> {
    if value.is_empty()
        || value.len() > 512
        || value
            .bytes()
            .any(|byte| byte.is_ascii_whitespace() || byte.is_ascii_control())
    {
        return Err(EmoError::InvalidInput(
            "Messenger reply message id is malformed".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> MessengerConfig {
        MessengerConfig::new("fixture-page-token", "123456789", "111, 222", true).unwrap()
    }

    #[test]
    fn configuration_is_strict_and_redacts_identifiers() {
        let config = config();
        assert!(config.allows_psid("111"));
        assert!(config.allows_psid("222"));
        assert!(!config.allows_psid("333"));
        let rendered = format!("{config:?}");
        for secret in ["fixture-page-token", "123456789", "111", "222"] {
            assert!(!rendered.contains(secret), "debug output leaked {secret}");
        }
        assert_eq!(
            config.readiness(),
            MessengerReadiness {
                outbound_configured: true,
                send_authorized: true,
                receive_available: false,
                receive_reason_code: RECEIVE_REASON_CODE,
            }
        );
    }

    #[test]
    fn invalid_or_unauthorized_configuration_fails_closed() {
        for (token, page, allowlist, authorized) in [
            ("", "123", "111", true),
            ("bad token", "123", "111", true),
            ("token", "not-numeric", "111", true),
            ("token", "0", "111", true),
            ("token", "123", "", true),
            ("token", "123", "111,", true),
            ("token", "123", "111,abc", true),
            ("token", "123", "111", false),
        ] {
            assert!(
                MessengerConfig::new(token, page, allowlist, authorized).is_err(),
                "invalid configuration was accepted"
            );
        }
    }
}
