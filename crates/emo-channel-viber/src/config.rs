use std::fmt;

use emo_core::{EmoError, EmoResult};
use zeroize::Zeroizing;

pub const ENV_BOT_TOKEN: &str = "EMO_VIBER_BOT_TOKEN";
pub const ENV_SENDER_NAME: &str = "EMO_VIBER_SENDER_NAME";
pub const ENV_ALLOWED_RECEIVERS: &str = "EMO_VIBER_ALLOWED_RECEIVERS";
pub const API_BASE: &str = "https://chatapi.viber.com/pa";
pub const MAX_TOKEN_BYTES: usize = 512;
pub const MAX_SENDER_CHARS: usize = 28;
pub const MAX_RECEIVERS: usize = 64;
pub const MAX_RECEIVER_BYTES: usize = 256;

#[derive(Clone)]
pub struct ViberConfig {
    token: Zeroizing<String>,
    sender_name: String,
    allowed_receivers: Vec<String>,
}

impl ViberConfig {
    pub fn new(
        token: impl Into<String>,
        sender_name: impl Into<String>,
        allowed_receivers: Vec<String>,
    ) -> Self {
        Self {
            token: Zeroizing::new(token.into()),
            sender_name: sender_name.into(),
            allowed_receivers,
        }
    }

    pub fn token(&self) -> &str {
        &self.token
    }

    pub fn sender_name(&self) -> &str {
        &self.sender_name
    }

    pub fn allowed_receivers(&self) -> &[String] {
        &self.allowed_receivers
    }

    pub fn allows_receiver(&self, receiver: &str) -> bool {
        self.allowed_receivers
            .iter()
            .any(|allowed| allowed == receiver)
    }

    pub fn validate(&self) -> EmoResult<()> {
        let token = self.token.as_str();
        if token.is_empty()
            || token.len() > MAX_TOKEN_BYTES
            || !token
                .bytes()
                .all(|byte| byte.is_ascii_graphic() && byte != b',')
        {
            return Err(EmoError::Channel(format!(
                "{ENV_BOT_TOKEN} must be a bounded non-whitespace token"
            )));
        }
        validate_sender_name(&self.sender_name)?;
        if self.allowed_receivers.is_empty() || self.allowed_receivers.len() > MAX_RECEIVERS {
            return Err(EmoError::Channel(format!(
                "{ENV_ALLOWED_RECEIVERS} must contain 1..={MAX_RECEIVERS} receivers"
            )));
        }
        let mut unique = std::collections::BTreeSet::new();
        for receiver in &self.allowed_receivers {
            validate_receiver(receiver)?;
            if !unique.insert(receiver) {
                return Err(EmoError::Channel(format!(
                    "{ENV_ALLOWED_RECEIVERS} contains a duplicate receiver"
                )));
            }
        }
        Ok(())
    }

    /// Read only environment values; no network access is performed. Any partial
    /// Viber configuration is an error rather than a silently disabled channel.
    pub fn from_env() -> EmoResult<Option<Self>> {
        let token = std::env::var_os(ENV_BOT_TOKEN);
        let sender_name = std::env::var_os(ENV_SENDER_NAME);
        let allowed_receivers = std::env::var_os(ENV_ALLOWED_RECEIVERS);
        if token.is_none() && sender_name.is_none() && allowed_receivers.is_none() {
            return Ok(None);
        }
        let token = token.ok_or_else(|| {
            EmoError::Channel(format!(
                "{ENV_BOT_TOKEN} is required when Viber options are set"
            ))
        })?;
        let token = token
            .to_str()
            .ok_or_else(|| EmoError::Channel(format!("{ENV_BOT_TOKEN} must be valid UTF-8")))?;
        let sender_name = sender_name.ok_or_else(|| {
            EmoError::Channel(format!(
                "{ENV_SENDER_NAME} is required when Viber options are set"
            ))
        })?;
        let sender_name = sender_name
            .to_str()
            .ok_or_else(|| EmoError::Channel(format!("{ENV_SENDER_NAME} must be valid UTF-8")))?;
        let allowed_receivers = allowed_receivers.ok_or_else(|| {
            EmoError::Channel(format!(
                "{ENV_ALLOWED_RECEIVERS} is required when Viber options are set"
            ))
        })?;
        let allowed_receivers = allowed_receivers.to_str().ok_or_else(|| {
            EmoError::Channel(format!("{ENV_ALLOWED_RECEIVERS} must be valid UTF-8"))
        })?;
        let config = Self::new(
            token,
            sender_name,
            parse_allowed_receivers(allowed_receivers)?,
        );
        config.validate()?;
        Ok(Some(config))
    }
}

impl fmt::Debug for ViberConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ViberConfig")
            .field("token", &"<redacted>")
            .field("sender_name", &self.sender_name)
            .field("allowed_receivers", &self.allowed_receivers)
            .finish()
    }
}

pub fn parse_allowed_receivers(value: &str) -> EmoResult<Vec<String>> {
    if value.len() > MAX_RECEIVERS * (MAX_RECEIVER_BYTES + 1) {
        return Err(EmoError::Channel(format!(
            "{ENV_ALLOWED_RECEIVERS} is too long"
        )));
    }
    let receivers = value
        .split(',')
        .map(str::trim)
        .map(|receiver| {
            validate_receiver(receiver)?;
            Ok(receiver.to_owned())
        })
        .collect::<EmoResult<Vec<_>>>()?;
    if receivers.is_empty() || receivers.len() > MAX_RECEIVERS {
        return Err(EmoError::Channel(format!(
            "{ENV_ALLOWED_RECEIVERS} must contain 1..={MAX_RECEIVERS} receivers"
        )));
    }
    if receivers
        .iter()
        .collect::<std::collections::BTreeSet<_>>()
        .len()
        != receivers.len()
    {
        return Err(EmoError::Channel(format!(
            "{ENV_ALLOWED_RECEIVERS} contains a duplicate receiver"
        )));
    }
    Ok(receivers)
}

pub(crate) fn validate_sender_name(sender_name: &str) -> EmoResult<()> {
    if sender_name.trim().is_empty()
        || sender_name.chars().count() > MAX_SENDER_CHARS
        || sender_name.chars().any(char::is_control)
    {
        return Err(EmoError::Channel(format!(
            "{ENV_SENDER_NAME} must contain 1..={MAX_SENDER_CHARS} non-control characters"
        )));
    }
    Ok(())
}

/// Accept opaque ASCII Viber user IDs without accepting target syntax or glob
/// patterns. Viber IDs come from signed callbacks, not from a documented public
/// character grammar; reject separators/control bytes but preserve the ID exactly.
pub fn validate_receiver(receiver: &str) -> EmoResult<()> {
    if receiver.is_empty()
        || receiver.len() > MAX_RECEIVER_BYTES
        || !receiver
            .bytes()
            .all(|byte| byte.is_ascii_graphic() && !matches!(byte, b',' | b':' | b'*' | b'?'))
    {
        return Err(EmoError::InvalidInput(
            "Viber receiver must be a bounded opaque user id".into(),
        ));
    }
    Ok(())
}

pub(crate) fn parse_user_target(conversation_id: &str) -> EmoResult<&str> {
    let receiver = conversation_id.strip_prefix("user:").ok_or_else(|| {
        EmoError::InvalidInput("Viber target must use user:<viber_user_id>".into())
    })?;
    validate_receiver(receiver)?;
    Ok(receiver)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(token: &str, sender: &str, receivers: &[&str]) -> ViberConfig {
        ViberConfig::new(
            token,
            sender,
            receivers.iter().map(|value| (*value).to_owned()).collect(),
        )
    }

    #[test]
    fn requires_nonempty_allowlist_and_exact_receiver_syntax() {
        assert!(config("token", "emo", &[]).validate().is_err());
        let valid = config("token", "emo", &["abc123=", "xyz-._+/"]);
        valid.validate().unwrap();
        assert!(valid.allows_receiver("abc123="));
        assert!(!valid.allows_receiver("ABC123="));
        assert!(!valid.allows_receiver("abc"));
        for invalid in ["", "*", "a:b", "a,b", "a b", "a\nb"] {
            assert!(parse_user_target(&format!("user:{invalid}")).is_err());
        }
        assert!(parse_user_target("abc123=").is_err());
        assert_eq!(parse_user_target("user:abc123=").unwrap(), "abc123=");
    }

    #[test]
    fn validates_bounds_and_redacts_secret() {
        config("secret-token-canary", "emo", &["receiver"])
            .validate()
            .unwrap();
        let debug = format!("{:?}", config("secret-token-canary", "emo", &["receiver"]));
        assert!(debug.contains("<redacted>"));
        assert!(!debug.contains("secret-token-canary"));
        assert!(config("", "emo", &["receiver"]).validate().is_err());
        assert!(
            config("bad token", "emo", &["receiver"])
                .validate()
                .is_err()
        );
        assert!(config("token", " ", &["receiver"]).validate().is_err());
        assert!(
            config("token", &"界".repeat(MAX_SENDER_CHARS), &["receiver"])
                .validate()
                .is_ok()
        );
        assert!(
            config("token", &"界".repeat(MAX_SENDER_CHARS + 1), &["receiver"])
                .validate()
                .is_err()
        );
        assert!(config("token", "emo\n", &["receiver"]).validate().is_err());
    }

    #[test]
    fn parses_bounded_receiver_list() {
        assert_eq!(
            parse_allowed_receivers("one=, two-").unwrap(),
            ["one=", "two-"]
        );
        for invalid in ["", " ", "one,,two", "one,one", "*", "user:one"] {
            assert!(parse_allowed_receivers(invalid).is_err(), "{invalid:?}");
        }
    }
}
