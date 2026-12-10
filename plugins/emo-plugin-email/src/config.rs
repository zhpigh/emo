use std::fmt;
use std::time::Duration;

use serde_json::Value;
use zeroize::Zeroizing;

use crate::discovery::{
    MailEndpoint, ProviderId, SecurityMode, discover_email, is_valid_email_address,
};

pub const ENV_MODE: &str = "EMO_EMAIL_MODE";
pub const ENV_ADDRESS: &str = "EMO_EMAIL_ADDRESS";
pub const ENV_CREDENTIAL: &str = "EMO_EMAIL_CREDENTIAL";
pub const ENV_AUTH_MODE: &str = "EMO_EMAIL_AUTH_MODE";
pub const ENV_PROVIDER: &str = "EMO_EMAIL_PROVIDER";
pub const ENV_IMAP_HOST: &str = "EMO_EMAIL_IMAP_HOST";
pub const ENV_IMAP_PORT: &str = "EMO_EMAIL_IMAP_PORT";
pub const ENV_IMAP_SECURITY: &str = "EMO_EMAIL_IMAP_SECURITY";
pub const ENV_SMTP_HOST: &str = "EMO_EMAIL_SMTP_HOST";
pub const ENV_SMTP_PORT: &str = "EMO_EMAIL_SMTP_PORT";
pub const ENV_SMTP_SECURITY: &str = "EMO_EMAIL_SMTP_SECURITY";
pub const ENV_FOLDER: &str = "EMO_EMAIL_FOLDER";
pub const ENV_POLL_MS: &str = "EMO_EMAIL_POLL_MS";
pub const ENV_MAX_RECONNECT_ATTEMPTS: &str = "EMO_EMAIL_MAX_RECONNECT_ATTEMPTS";

pub const DEFAULT_POLL_MS: u64 = 15_000;
pub const DEFAULT_MAX_RECONNECT_ATTEMPTS: u32 = 10;
pub const DEFAULT_INITIAL_BACKOFF_MS: u64 = 1_000;
pub const DEFAULT_MAX_BACKOFF_MS: u64 = 60_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmailMode {
    Auto,
    LocalMail,
    LarkMail,
    Outlook,
    ImapSmtp,
}

impl EmailMode {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "auto" => Ok(Self::Auto),
            "local_mail" | "apple_mail" | "mail_app" => Ok(Self::LocalMail),
            "lark_mail" | "lark_cli" | "feishu_mail" => Ok(Self::LarkMail),
            "outlook" | "microsoft_outlook" => Ok(Self::Outlook),
            "imap_smtp" | "imap" | "native" => Ok(Self::ImapSmtp),
            other => Err(format!(
                "invalid EMO_EMAIL_MODE `{other}` (expected auto, local_mail, lark_mail, outlook, or imap_smtp)"
            )),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthMode {
    Password,
    OAuth2,
}

impl AuthMode {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "password" | "app_password" | "app-password" | "authorization_code" | "auth_code" => {
                Ok(Self::Password)
            }
            "oauth2" | "xoauth2" | "oauthbearer" => Ok(Self::OAuth2),
            _ => Err(
                "EMO_EMAIL_AUTH_MODE must be app_password, authorization_code, or oauth2"
                    .to_owned(),
            ),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReconnectBudgetConfig {
    pub max_attempts: u32,
    pub initial_backoff: Duration,
    pub max_backoff: Duration,
}

impl Default for ReconnectBudgetConfig {
    fn default() -> Self {
        Self {
            max_attempts: DEFAULT_MAX_RECONNECT_ATTEMPTS,
            initial_backoff: Duration::from_millis(DEFAULT_INITIAL_BACKOFF_MS),
            max_backoff: Duration::from_millis(DEFAULT_MAX_BACKOFF_MS),
        }
    }
}

#[derive(Clone)]
pub struct EmailConfig {
    address: Zeroizing<String>,
    credential: Zeroizing<String>,
    auth_mode: AuthMode,
    provider: ProviderId,
    imap: MailEndpoint,
    smtp: MailEndpoint,
    folder: String,
    poll_interval: Duration,
    reconnect: ReconnectBudgetConfig,
    /// Optional loopback-only pinned CA certificate PEM for local TLS tests.
    test_ca_pem: Option<String>,
    /// Optional starting UID (default `None` tracks from existing UIDNEXT;
    /// tests can pass `Some(1)` to ingest seeded mock messages immediately).
    initial_uid: Option<u32>,
}

impl EmailConfig {
    pub fn from_env_and_connect_config(connect_config: &Value) -> Result<Self, String> {
        let address = read_required_env(ENV_ADDRESS)?;
        if !is_valid_email_address(&address) {
            return Err("EMO_EMAIL_ADDRESS is malformed".to_owned());
        }
        let credential = read_required_env(ENV_CREDENTIAL)?;
        if credential.contains(['\r', '\n', '\0']) || credential.len() > 8192 {
            return Err(
                "EMO_EMAIL_CREDENTIAL contains invalid control characters or exceeds limit"
                    .to_owned(),
            );
        }

        let auth_mode = match std::env::var(ENV_AUTH_MODE) {
            Ok(v) if !v.trim().is_empty() => AuthMode::parse(&v)?,
            _ => AuthMode::Password,
        };

        let explicit_provider = match std::env::var(ENV_PROVIDER) {
            Ok(v) if !v.trim().is_empty() => Some(
                ProviderId::from_name(&v)
                    .ok_or_else(|| "unknown EMO_EMAIL_PROVIDER value".to_owned())?,
            ),
            _ => None,
        };

        let discovery = discover_email(&address, explicit_provider)?;
        let mut imap = discovery.profile.imap;
        let mut smtp = discovery.profile.smtp;

        apply_endpoint_env(
            &mut imap,
            ENV_IMAP_HOST,
            ENV_IMAP_PORT,
            ENV_IMAP_SECURITY,
            993,
            SecurityMode::ImplicitTls,
        )?;
        apply_endpoint_env(
            &mut smtp,
            ENV_SMTP_HOST,
            ENV_SMTP_PORT,
            ENV_SMTP_SECURITY,
            465,
            SecurityMode::ImplicitTls,
        )?;

        let mut folder = std::env::var(ENV_FOLDER)
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "INBOX".to_owned());
        if folder.eq_ignore_ascii_case("INBOX") {
            folder = "INBOX".to_owned();
        }
        if folder.contains(['\r', '\n', '\0', '"', '\\']) || folder.len() > 256 {
            return Err("EMO_EMAIL_FOLDER contains invalid characters".to_owned());
        }

        let mut poll_ms = DEFAULT_POLL_MS;
        if let Ok(raw) = std::env::var(ENV_POLL_MS)
            && !raw.trim().is_empty()
        {
            poll_ms = raw
                .trim()
                .parse::<u64>()
                .map_err(|_| format!("{ENV_POLL_MS} must be a positive integer"))?
                .max(10);
        }

        let mut reconnect = ReconnectBudgetConfig::default();
        if let Ok(raw) = std::env::var(ENV_MAX_RECONNECT_ATTEMPTS)
            && !raw.trim().is_empty()
        {
            let parsed = raw
                .trim()
                .parse::<u32>()
                .map_err(|_| format!("{ENV_MAX_RECONNECT_ATTEMPTS} must be a positive integer"))?;
            if parsed == 0 {
                return Err(format!("{ENV_MAX_RECONNECT_ATTEMPTS} must be >= 1"));
            }
            reconnect.max_attempts = parsed;
        }

        let mut test_ca_pem = None;
        let mut initial_uid = None;

        if let Some(obj) = connect_config.as_object() {
            if let Some(host) = obj.get("imap_host").and_then(Value::as_str) {
                let port = obj
                    .get("imap_port")
                    .and_then(Value::as_u64)
                    .and_then(|p| u16::try_from(p).ok())
                    .unwrap_or(993);
                let security = obj
                    .get("imap_security")
                    .and_then(Value::as_str)
                    .map(SecurityMode::parse)
                    .transpose()?
                    .unwrap_or(SecurityMode::ImplicitTls);
                imap = Some(MailEndpoint {
                    host: host.to_owned(),
                    port,
                    security,
                });
            }
            if let Some(host) = obj.get("smtp_host").and_then(Value::as_str) {
                let port = obj
                    .get("smtp_port")
                    .and_then(Value::as_u64)
                    .and_then(|p| u16::try_from(p).ok())
                    .unwrap_or(465);
                let security = obj
                    .get("smtp_security")
                    .and_then(Value::as_str)
                    .map(SecurityMode::parse)
                    .transpose()?
                    .unwrap_or(SecurityMode::ImplicitTls);
                smtp = Some(MailEndpoint {
                    host: host.to_owned(),
                    port,
                    security,
                });
            }
            if let Some(ms) = obj.get("poll_ms").and_then(Value::as_u64) {
                poll_ms = ms.max(10);
            }
            if let Some(max_attempts) = obj.get("max_reconnect_attempts").and_then(Value::as_u64) {
                let bounded = u32::try_from(max_attempts)
                    .ok()
                    .filter(|n| *n >= 1)
                    .ok_or_else(|| "max_reconnect_attempts must be >= 1".to_owned())?;
                reconnect.max_attempts = bounded;
            }
            if let Some(ms) = obj.get("initial_backoff_ms").and_then(Value::as_u64) {
                reconnect.initial_backoff = Duration::from_millis(ms.max(1));
            }
            if let Some(ms) = obj.get("max_backoff_ms").and_then(Value::as_u64) {
                reconnect.max_backoff = Duration::from_millis(ms.max(1));
            }
            if let Some(pem) = obj.get("test_ca_pem").and_then(Value::as_str) {
                test_ca_pem = Some(pem.to_owned());
            }
            if let Some(uid) = obj.get("initial_uid").and_then(Value::as_u64) {
                initial_uid = u32::try_from(uid).ok().filter(|u| *u >= 1);
            }
        }

        let imap = imap.ok_or_else(|| {
            "unable to discover IMAP endpoint for this domain; set EMO_EMAIL_IMAP_HOST".to_owned()
        })?;
        let smtp = smtp.ok_or_else(|| {
            "unable to discover SMTP endpoint for this domain; set EMO_EMAIL_SMTP_HOST".to_owned()
        })?;
        imap.validate()?;
        smtp.validate()?;

        if test_ca_pem.is_some() && (!is_loopback_host(&imap.host) || !is_loopback_host(&smtp.host))
        {
            return Err("test_ca_pem is strictly restricted to loopback mail hosts".to_owned());
        }

        Ok(Self {
            address: Zeroizing::new(address.trim().to_owned()),
            credential: Zeroizing::new(credential),
            auth_mode,
            provider: discovery.provider,
            imap,
            smtp,
            folder,
            poll_interval: Duration::from_millis(poll_ms),
            reconnect,
            test_ca_pem,
            initial_uid,
        })
    }

    pub fn address(&self) -> &str {
        &self.address
    }

    pub fn credential(&self) -> &str {
        &self.credential
    }

    pub fn auth_mode(&self) -> AuthMode {
        self.auth_mode
    }

    pub fn provider(&self) -> ProviderId {
        self.provider
    }

    pub fn imap(&self) -> &MailEndpoint {
        &self.imap
    }

    pub fn smtp(&self) -> &MailEndpoint {
        &self.smtp
    }

    pub fn folder(&self) -> &str {
        &self.folder
    }

    pub fn poll_interval(&self) -> Duration {
        self.poll_interval
    }

    pub fn reconnect(&self) -> ReconnectBudgetConfig {
        self.reconnect
    }

    pub fn test_ca_pem(&self) -> Option<&str> {
        self.test_ca_pem.as_deref()
    }

    pub fn initial_uid(&self) -> Option<u32> {
        self.initial_uid
    }
}

impl fmt::Debug for EmailConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EmailConfig")
            .field("address", &"<redacted>")
            .field("credential", &"<redacted>")
            .field("auth_mode", &self.auth_mode)
            .field("provider", &self.provider)
            .field("imap", &self.imap)
            .field("smtp", &self.smtp)
            .field("folder", &self.folder)
            .field("poll_interval", &self.poll_interval)
            .field("reconnect", &self.reconnect)
            .finish()
    }
}

fn is_loopback_host(host: &str) -> bool {
    matches!(host, "127.0.0.1" | "localhost")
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

fn apply_endpoint_env(
    slot: &mut Option<MailEndpoint>,
    host_env: &str,
    port_env: &str,
    sec_env: &str,
    default_port: u16,
    default_sec: SecurityMode,
) -> Result<(), String> {
    if let Ok(host) = std::env::var(host_env)
        && !host.trim().is_empty()
    {
        let existing = slot.take();
        *slot = Some(MailEndpoint {
            host: host.trim().to_owned(),
            port: existing.as_ref().map(|e| e.port).unwrap_or(default_port),
            security: existing.as_ref().map(|e| e.security).unwrap_or(default_sec),
        });
    }
    if let Ok(port_raw) = std::env::var(port_env)
        && !port_raw.trim().is_empty()
    {
        let port = port_raw
            .trim()
            .parse::<u16>()
            .map_err(|_| format!("{port_env} must be a valid TCP port"))?;
        if let Some(ep) = slot.as_mut() {
            ep.port = port;
        }
    }
    if let Ok(sec_raw) = std::env::var(sec_env)
        && !sec_raw.trim().is_empty()
    {
        let sec = SecurityMode::parse(&sec_raw)?;
        if let Some(ep) = slot.as_mut() {
            ep.security = sec;
        }
    }
    Ok(())
}
