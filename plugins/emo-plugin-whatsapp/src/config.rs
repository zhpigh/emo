use std::fmt;
use std::net::SocketAddr;
use std::time::Duration;

use serde_json::Value;
use url::Url;
use zeroize::Zeroizing;

pub const ENV_ACCESS_TOKEN: &str = "EMO_WHATSAPP_ACCESS_TOKEN";
pub const ENV_PHONE_NUMBER_ID: &str = "EMO_WHATSAPP_PHONE_NUMBER_ID";
pub const ENV_APP_SECRET: &str = "EMO_WHATSAPP_APP_SECRET";
pub const ENV_GRAPH_VERSION: &str = "EMO_WHATSAPP_GRAPH_VERSION";
pub const ENV_ALLOWED_RECIPIENTS: &str = "EMO_WHATSAPP_ALLOWED_RECIPIENTS";
pub const ENV_SEND_AUTHORIZED: &str = "EMO_WHATSAPP_SEND_AUTHORIZED";
pub const ENV_VERIFY_TOKEN: &str = "EMO_WHATSAPP_VERIFY_TOKEN";
pub const ENV_INGRESS_ADDR: &str = "EMO_WHATSAPP_INGRESS_ADDR";
pub const ENV_MAX_RETRY_ATTEMPTS: &str = "EMO_WHATSAPP_MAX_RETRY_ATTEMPTS";

pub const OFFICIAL_GRAPH_API_BASE: &str = "https://graph.facebook.com";
pub const DEFAULT_GRAPH_VERSION: &str = "v27.0";
pub const DEFAULT_MAX_RETRY_ATTEMPTS: u32 = 3;
pub const DEFAULT_INITIAL_BACKOFF_MS: u64 = 1_000;
pub const DEFAULT_MAX_BACKOFF_MS: u64 = 30_000;
const MAX_TOKEN_BYTES: usize = 16 * 1024;
const MAX_ALLOWED_RECIPIENTS: usize = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryBudgetConfig {
    pub max_attempts: u32,
    pub initial_backoff: Duration,
    pub max_backoff: Duration,
}

impl Default for RetryBudgetConfig {
    fn default() -> Self {
        Self {
            max_attempts: DEFAULT_MAX_RETRY_ATTEMPTS,
            initial_backoff: Duration::from_millis(DEFAULT_INITIAL_BACKOFF_MS),
            max_backoff: Duration::from_millis(DEFAULT_MAX_BACKOFF_MS),
        }
    }
}

/// WhatsApp Cloud API + signed loopback ingress configuration.
/// Secrets are zeroized on drop and redacted in Debug output.
#[derive(Clone)]
pub struct WhatsAppConfig {
    access_token: Zeroizing<String>,
    phone_number_id: String,
    app_secret: Zeroizing<String>,
    graph_version: String,
    api_base: String,
    verify_token: Option<Zeroizing<String>>,
    ingress_addr: Option<SocketAddr>,
    allowed_recipients: Zeroizing<Vec<String>>,
    send_authorized: bool,
    retry_budget: RetryBudgetConfig,
}

impl WhatsAppConfig {
    pub fn new(
        access_token: impl Into<String>,
        phone_number_id: impl Into<String>,
        app_secret: impl Into<String>,
    ) -> Self {
        Self {
            access_token: Zeroizing::new(access_token.into()),
            phone_number_id: phone_number_id.into(),
            app_secret: Zeroizing::new(app_secret.into()),
            graph_version: DEFAULT_GRAPH_VERSION.to_owned(),
            api_base: OFFICIAL_GRAPH_API_BASE.to_owned(),
            verify_token: None,
            ingress_addr: None,
            allowed_recipients: Zeroizing::new(Vec::new()),
            send_authorized: true,
            retry_budget: RetryBudgetConfig::default(),
        }
    }

    pub fn from_env_and_connect_config(connect_config: &Value) -> Result<Self, String> {
        let access_token = read_required_env(ENV_ACCESS_TOKEN)?;
        let phone_number_id = read_required_env(ENV_PHONE_NUMBER_ID)?;
        let app_secret = read_required_env(ENV_APP_SECRET)?;

        let mut cfg = Self::new(access_token, phone_number_id, app_secret);

        if let Ok(v) = std::env::var(ENV_GRAPH_VERSION)
            && !v.trim().is_empty()
        {
            cfg.graph_version = v.trim().to_owned();
        }
        if let Ok(v) = std::env::var(ENV_VERIFY_TOKEN)
            && !v.trim().is_empty()
        {
            cfg.verify_token = Some(Zeroizing::new(v.trim().to_owned()));
        }
        if let Ok(v) = std::env::var(ENV_INGRESS_ADDR)
            && !v.trim().is_empty()
        {
            cfg.ingress_addr = Some(parse_loopback_socket_addr(v.trim())?);
        }
        if let Ok(v) = std::env::var(ENV_ALLOWED_RECIPIENTS)
            && !v.trim().is_empty()
        {
            cfg.allowed_recipients = Zeroizing::new(parse_allowed_recipients(&v)?);
        }
        if let Ok(v) = std::env::var(ENV_SEND_AUTHORIZED)
            && !v.trim().is_empty()
        {
            cfg.send_authorized = parse_bool(&v, ENV_SEND_AUTHORIZED)?;
        }
        if let Ok(v) = std::env::var(ENV_MAX_RETRY_ATTEMPTS)
            && !v.trim().is_empty()
        {
            let parsed = v
                .trim()
                .parse::<u32>()
                .map_err(|_| format!("{ENV_MAX_RETRY_ATTEMPTS} must be a positive integer"))?;
            if parsed == 0 {
                return Err(format!("{ENV_MAX_RETRY_ATTEMPTS} must be >= 1"));
            }
            cfg.retry_budget.max_attempts = parsed;
        }

        if let Some(obj) = connect_config.as_object() {
            if let Some(base) = obj.get("api_base").and_then(Value::as_str) {
                validate_api_base(base)?;
                cfg.api_base = base.trim_end_matches('/').to_owned();
            }
            if let Some(addr_str) = obj.get("ingress_addr").and_then(Value::as_str) {
                cfg.ingress_addr = Some(parse_loopback_socket_addr(addr_str)?);
            }
            if let Some(max_retries) = obj.get("max_retry_attempts").and_then(Value::as_u64) {
                let bounded = u32::try_from(max_retries)
                    .ok()
                    .filter(|n| *n >= 1)
                    .ok_or_else(|| "max_retry_attempts must be >= 1".to_owned())?;
                cfg.retry_budget.max_attempts = bounded;
            }
            if let Some(backoff_ms) = obj.get("initial_backoff_ms").and_then(Value::as_u64) {
                cfg.retry_budget.initial_backoff = Duration::from_millis(backoff_ms.max(1));
            }
            if let Some(max_backoff_ms) = obj.get("max_backoff_ms").and_then(Value::as_u64) {
                cfg.retry_budget.max_backoff = Duration::from_millis(max_backoff_ms.max(1));
            }
        }

        cfg.validate()?;
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.access_token.is_empty()
            || self.access_token.len() > MAX_TOKEN_BYTES
            || self.access_token.trim().is_empty()
        {
            return Err(format!(
                "{ENV_ACCESS_TOKEN} must be a non-empty bounded token"
            ));
        }
        if !valid_phone_number_id(&self.phone_number_id) {
            return Err(format!(
                "{ENV_PHONE_NUMBER_ID} must be a bounded decimal phone-number id"
            ));
        }
        if self.app_secret.is_empty()
            || self.app_secret.len() > MAX_TOKEN_BYTES
            || self.app_secret.trim().is_empty()
        {
            return Err(format!(
                "{ENV_APP_SECRET} must be a non-empty bounded app secret"
            ));
        }
        if !valid_graph_version(&self.graph_version) {
            return Err(format!(
                "{ENV_GRAPH_VERSION} must use canonical v<major>.<minor> form"
            ));
        }
        if let Some(addr) = self.ingress_addr
            && !addr.ip().is_loopback()
        {
            return Err("WhatsApp ingress address must strictly be loopback".to_owned());
        }
        if self.retry_budget.max_attempts == 0 {
            return Err("WhatsApp max_retry_attempts must be >= 1".to_owned());
        }
        Ok(())
    }

    pub fn access_token(&self) -> &str {
        &self.access_token
    }

    pub fn phone_number_id(&self) -> &str {
        &self.phone_number_id
    }

    pub fn app_secret(&self) -> &str {
        &self.app_secret
    }

    pub fn graph_version(&self) -> &str {
        &self.graph_version
    }

    pub fn api_base(&self) -> &str {
        &self.api_base
    }

    pub fn verify_token(&self) -> Option<&str> {
        self.verify_token.as_ref().map(|s| s.as_str())
    }

    pub fn ingress_addr(&self) -> Option<SocketAddr> {
        self.ingress_addr
    }

    pub fn send_authorized(&self) -> bool {
        self.send_authorized
    }

    pub fn allows_explicit_destination(&self, canonical_phone: &str) -> bool {
        if self.allowed_recipients.is_empty() {
            return false;
        }
        self.allowed_recipients
            .iter()
            .any(|allowed| allowed == canonical_phone)
    }

    pub fn retry_budget(&self) -> RetryBudgetConfig {
        self.retry_budget
    }
}

impl fmt::Debug for WhatsAppConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WhatsAppConfig")
            .field("access_token", &"<redacted>")
            .field("app_secret", &"<redacted>")
            .field(
                "verify_token",
                &self.verify_token.as_ref().map(|_| "<redacted>"),
            )
            .field("phone_number_id", &self.phone_number_id)
            .field("graph_version", &self.graph_version)
            .field("api_base", &self.api_base)
            .field("ingress_addr", &self.ingress_addr)
            .field("allowed_recipients_count", &self.allowed_recipients.len())
            .field("send_authorized", &self.send_authorized)
            .field("retry_budget", &self.retry_budget)
            .finish()
    }
}

fn read_required_env(name: &str) -> Result<String, String> {
    match std::env::var(name) {
        Ok(val) if !val.trim().is_empty() => Ok(val),
        Ok(_) | Err(std::env::VarError::NotPresent) => {
            Err(format!("missing required environment variable {name}"))
        }
        Err(std::env::VarError::NotUnicode(_)) => Err(format!("{name} must contain valid Unicode")),
    }
}

pub fn valid_phone_number_id(value: &str) -> bool {
    (5..=32).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_digit())
}

pub fn valid_graph_version(value: &str) -> bool {
    let Some(rest) = value.strip_prefix('v') else {
        return false;
    };
    let Some((major, minor)) = rest.split_once('.') else {
        return false;
    };
    !major.is_empty()
        && major.len() <= 3
        && major.bytes().all(|b| b.is_ascii_digit())
        && !minor.is_empty()
        && minor.len() <= 3
        && minor.bytes().all(|b| b.is_ascii_digit())
}

pub fn valid_phone_digits(value: &str) -> bool {
    (8..=15).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_digit())
}

pub fn parse_canonical_phone(value: &str) -> Option<&str> {
    let digits = value.strip_prefix("phone:")?;
    valid_phone_digits(digits).then_some(digits)
}

fn parse_allowed_recipients(raw: &str) -> Result<Vec<String>, String> {
    let mut list = Vec::new();
    for item in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        if parse_canonical_phone(item).is_none() {
            return Err(format!(
                "{ENV_ALLOWED_RECIPIENTS} entries must use canonical phone:<8-15 digits> form"
            ));
        }
        if list.len() >= MAX_ALLOWED_RECIPIENTS {
            return Err(format!(
                "{ENV_ALLOWED_RECIPIENTS} exceeds maximum of {MAX_ALLOWED_RECIPIENTS}"
            ));
        }
        if !list.iter().any(|existing| existing == item) {
            list.push(item.to_owned());
        }
    }
    Ok(list)
}

fn parse_bool(raw: &str, name: &str) -> Result<bool, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" => Ok(true),
        "0" | "false" | "no" => Ok(false),
        _ => Err(format!("{name} must be true or false")),
    }
}

/// Strictly validates that an ingress bind address is loopback (`127.0.0.1` or `[::1]`).
pub fn parse_loopback_socket_addr(raw: &str) -> Result<SocketAddr, String> {
    let addr: SocketAddr = raw
        .parse()
        .map_err(|_| "WhatsApp ingress address must be a valid loopback ip:port".to_owned())?;
    if !addr.ip().is_loopback() {
        return Err("WhatsApp ingress address must strictly bind to loopback only".to_owned());
    }
    Ok(addr)
}

pub fn validate_api_base(raw: &str) -> Result<(), String> {
    if raw == OFFICIAL_GRAPH_API_BASE {
        return Ok(());
    }
    let parsed = Url::parse(raw).map_err(|_| "invalid WhatsApp api_base URL".to_owned())?;
    let host_ok = matches!(parsed.host_str(), Some("127.0.0.1" | "[::1]" | "::1"));
    if parsed.scheme() != "http"
        || !host_ok
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err(
            "custom WhatsApp api_base is restricted to http://127.0.0.1 loopback".to_owned(),
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_config_and_redacts_secrets_in_debug() {
        let mut cfg =
            WhatsAppConfig::new("EAA_SECRET_CANARY", "106540352242922", "APP_SECRET_CANARY");
        cfg.verify_token = Some(Zeroizing::new("VERIFY_CANARY".into()));
        cfg.allowed_recipients = Zeroizing::new(vec!["phone:8613812345678".into()]);
        cfg.validate().unwrap();

        let debug = format!("{cfg:?}");
        assert!(!debug.contains("EAA_SECRET_CANARY"));
        assert!(!debug.contains("APP_SECRET_CANARY"));
        assert!(!debug.contains("VERIFY_CANARY"));
        assert!(!debug.contains("8613812345678"));
    }

    #[test]
    fn rejects_non_loopback_ingress_addresses() {
        assert!(parse_loopback_socket_addr("127.0.0.1:0").is_ok());
        assert!(parse_loopback_socket_addr("[::1]:18080").is_ok());
        assert!(parse_loopback_socket_addr("0.0.0.0:8080").is_err());
        assert!(parse_loopback_socket_addr("[::]:8080").is_err());
        assert!(parse_loopback_socket_addr("192.168.1.10:8080").is_err());
    }
}
