//! Environment-only configuration for the unified email channel. Multiple
//! internal accounts are implementation details; there is exactly one channel.

use std::collections::BTreeSet;
use std::fmt;
use std::time::Duration;

use emo_core::{EmoError, EmoResult, SecretBytes};
use zeroize::Zeroizing;

use crate::transport::{AuthCredentials, Endpoint};

pub const ENV_ACCOUNTS: &str = "EMO_EMAIL_ACCOUNTS";
pub const ENV_ALLOW_ATTACHMENTS: &str = "EMO_EMAIL_ALLOW_ATTACHMENTS";
pub const ENV_CONFIRM_TTL: &str = "EMO_EMAIL_CONFIRM_TTL_SECONDS";
pub const ENV_ALLOW_BCC: &str = "EMO_EMAIL_ALLOW_BCC";
pub const ENV_POLL_MS: &str = "EMO_EMAIL_POLL_MS";

/// Per-account environment-variable *names*. Values are supplied by the owner
/// only to the daemon process; docs list names, never values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountEnvNames {
    pub imap_host: String,
    pub smtp_host: String,
    pub auth_mode: String,
    pub credential: String,
    pub from: String,
}

/// One internal mailbox. Never exposed as a channel or channel instance.
#[derive(Clone, PartialEq, Eq)]
pub struct EmailAccount {
    pub account_id: String,
    pub imap: Endpoint,
    pub smtp: Endpoint,
    pub credentials: AuthCredentials,
    pub from: String,
    pub watched_folders: Vec<String>,
    pub default_identity: bool,
    pub external_recipients: BTreeSet<String>,
}

impl fmt::Debug for EmailAccount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EmailAccount")
            .field("account_id", &self.account_id)
            .field("imap", &self.imap)
            .field("smtp", &self.smtp)
            .field("credentials", &"<redacted>")
            .field("from", &"<redacted>")
            .field("watched_folders", &self.watched_folders)
            .field("default_identity", &self.default_identity)
            .finish_non_exhaustive()
    }
}

impl EmailAccount {
    pub fn validate(&self) -> EmoResult<()> {
        validate_account_id(&self.account_id)?;
        validate_from_identity(&self.from)?;
        self.imap.validate()?;
        self.smtp.validate()?;
        validate_watched_folders(&self.watched_folders)
    }

    pub fn allows_external_recipient(&self, address: &str) -> bool {
        let normalized = address.trim().to_ascii_lowercase();
        self.external_recipients
            .iter()
            .any(|allowed| allowed.eq_ignore_ascii_case(&normalized))
    }
}

/// Validate the syntax used for an internal account id.
pub fn validate_account_id(account_id: &str) -> EmoResult<()> {
    if account_id.is_empty() || account_id.contains(':') {
        return Err(EmoError::InvalidInput("email account id is invalid".into()));
    }
    Ok(())
}

/// Validate one configured sender identity without exposing it in errors.
pub fn validate_from_identity(from: &str) -> EmoResult<()> {
    if !crate::model::is_valid_address(from) {
        return Err(EmoError::InvalidInput(
            "email from identity is invalid".into(),
        ));
    }
    Ok(())
}

/// Canonicalize only RFC 3501's case-insensitive INBOX name. Every other IMAP
/// folder name retains its exact case.
pub fn canonical_folder_name(folder: &str) -> &str {
    if folder.eq_ignore_ascii_case("INBOX") {
        "INBOX"
    } else {
        folder
    }
}

/// Validate folder names while treating only RFC 3501's INBOX alias as
/// case-insensitive. All other IMAP folder names retain their exact case.
pub fn validate_watched_folders(folders: &[String]) -> EmoResult<()> {
    if folders.is_empty() {
        return Err(EmoError::InvalidInput(
            "email account must watch INBOX or an explicit folder".into(),
        ));
    }
    let mut seen_folders = BTreeSet::new();
    for folder in folders {
        let identity = canonical_folder_name(folder);
        if folder.is_empty() || folder.len() > 255 || !seen_folders.insert(identity) {
            return Err(EmoError::InvalidInput(
                "email watched folder is invalid or duplicated".into(),
            ));
        }
    }
    Ok(())
}

/// Parse a nonblank account selection. A present value that contains no account
/// ids is invalid rather than an unconfigured channel.
pub fn parse_account_list(spec: &str) -> EmoResult<Vec<&str>> {
    let tokens = spec
        .split(',')
        .map(str::trim)
        .filter(|account_id| !account_id.is_empty())
        .collect::<Vec<_>>();
    if tokens.is_empty() {
        return Err(EmoError::InvalidInput(
            "email account selection must not be empty".into(),
        ));
    }
    Ok(tokens)
}

/// Parse the comma-separated watched-folder environment value, preserving
/// ordinary folder case and canonicalizing INBOX aliases.
pub fn parse_watched_folders(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|folder| !folder.is_empty())
        .map(|folder| canonical_folder_name(folder).to_owned())
        .collect()
}

/// Return a copy of the configuration with all watched folders canonicalized.
/// This is the programmatic-construction boundary; environment parsing also
/// canonicalizes before validation so duplicate aliases cannot be installed.
pub fn canonicalize_watched_folders(config: &mut EmailConfig) {
    for account in &mut config.accounts {
        for folder in &mut account.watched_folders {
            *folder = String::from(canonical_folder_name(folder));
        }
    }
}

/// Validate the authentication mode accepted by daemon startup.
pub fn validate_auth_mode(mode: &str) -> EmoResult<()> {
    if !matches!(mode, "oauth2" | "app_password") {
        return Err(EmoError::InvalidInput(
            "email auth mode must be oauth2 or explicit app_password".into(),
        ));
    }
    Ok(())
}

/// Parse the boolean spellings accepted by the email daemon environment.
pub fn parse_email_flag(value: &str) -> Option<bool> {
    match value {
        "1" | "true" | "TRUE" => Some(true),
        "0" | "false" | "FALSE" | "" => Some(false),
        _ => None,
    }
}

/// Parse one global email flag with daemon startup semantics. The offline
/// doctor uses this same contract instead of silently defaulting malformed
/// values; the returned variable name contains no supplied value.
pub fn parse_global_flag(name: &str, value: Option<&str>) -> EmoResult<bool> {
    match value {
        None => Ok(false),
        Some(value) => parse_email_flag(value)
            .ok_or_else(|| EmoError::InvalidInput(format!("{name} must be 0 or 1"))),
    }
}

/// Parse one global email duration with daemon startup semantics. The offline
/// doctor uses this same contract instead of silently defaulting malformed
/// values; the returned variable name contains no supplied value.
pub fn parse_global_duration(
    name: &str,
    value: Option<&str>,
    default: u64,
    min: u64,
    max: u64,
    unit: Duration,
) -> EmoResult<Duration> {
    let count = match value {
        None => default,
        Some(value) => value
            .parse::<u64>()
            .map_err(|_| EmoError::InvalidInput(format!("{name} must be an unsigned integer")))?,
    };
    if !(min..=max).contains(&count) {
        return Err(EmoError::InvalidInput(format!(
            "{name} must be between {min} and {max}"
        )));
    }
    let count =
        u32::try_from(count).map_err(|_| EmoError::InvalidInput(format!("{name} is too large")))?;
    Ok(unit.saturating_mul(count))
}

/// Global settings shared by daemon startup and offline doctor validation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GlobalEmailSettings {
    pub allow_attachments: bool,
    pub allow_bcc: bool,
    pub confirmation_ttl: Duration,
    pub poll_interval: Duration,
}

/// Validate the four process-wide email settings without reading the process
/// environment. Both daemon startup and the offline doctor use this contract.
/// The lookup returns only variable names in errors, never supplied values.
pub fn parse_global_email_settings<F>(mut lookup: F) -> EmoResult<GlobalEmailSettings>
where
    F: FnMut(&str) -> EmoResult<Option<String>>,
{
    Ok(GlobalEmailSettings {
        allow_attachments: parse_global_flag(
            ENV_ALLOW_ATTACHMENTS,
            lookup(ENV_ALLOW_ATTACHMENTS)?.as_deref(),
        )?,
        allow_bcc: parse_global_flag(ENV_ALLOW_BCC, lookup(ENV_ALLOW_BCC)?.as_deref())?,
        confirmation_ttl: parse_global_duration(
            ENV_CONFIRM_TTL,
            lookup(ENV_CONFIRM_TTL)?.as_deref(),
            120,
            1,
            300,
            Duration::from_secs(1),
        )?,
        poll_interval: parse_global_duration(
            ENV_POLL_MS,
            lookup(ENV_POLL_MS)?.as_deref(),
            30_000,
            250,
            300_000,
            Duration::from_millis(1),
        )?,
    })
}

/// Channel configuration. `accounts` can be empty for an unconfigured channel;
/// it has no connected mailbox and cannot send.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmailConfig {
    pub accounts: Vec<EmailAccount>,
    pub allow_attachments: bool,
    pub allow_bcc: bool,
    pub confirmation_ttl: Duration,
    pub poll_interval: Duration,
}

impl Default for EmailConfig {
    fn default() -> Self {
        Self {
            accounts: Vec::new(),
            allow_attachments: false,
            allow_bcc: false,
            confirmation_ttl: Duration::from_secs(120),
            poll_interval: Duration::from_secs(30),
        }
    }
}

impl EmailConfig {
    pub fn validate(&self) -> EmoResult<()> {
        let mut ids = BTreeSet::new();
        let mut defaults = 0;
        for account in &self.accounts {
            account.validate()?;
            if !ids.insert(account.account_id.clone()) {
                return Err(EmoError::InvalidInput(
                    "duplicate internal email account id".into(),
                ));
            }
            defaults += usize::from(account.default_identity);
        }
        if defaults > 1 {
            return Err(EmoError::InvalidInput(
                "at most one internal email account may be the default identity".into(),
            ));
        }
        if self.confirmation_ttl.is_zero() || self.confirmation_ttl > Duration::from_secs(300) {
            return Err(EmoError::InvalidInput(
                "email confirmation TTL must be between 1 and 300 seconds".into(),
            ));
        }
        if self.poll_interval < Duration::from_millis(250)
            || self.poll_interval > Duration::from_secs(300)
        {
            return Err(EmoError::InvalidInput(
                "email poll interval must be between 250ms and 300s".into(),
            ));
        }
        Ok(())
    }

    pub fn resolve_identity(&self, from: Option<&str>) -> EmoResult<&EmailAccount> {
        if let Some(requested) = from {
            let normalized = requested.trim().to_ascii_lowercase();
            let mut matches = self
                .accounts
                .iter()
                .filter(|account| account.from.to_ascii_lowercase() == normalized);
            let account = matches.next().ok_or(EmoError::NotPermitted)?;
            if matches.next().is_some() {
                return Err(EmoError::NotPermitted);
            }
            return Ok(account);
        }
        if self.accounts.len() == 1 {
            return Ok(&self.accounts[0]);
        }
        // Exactly one explicitly configured default is unambiguous. With no
        // default, multiple accounts always require an explicit identity.
        let mut defaults = self
            .accounts
            .iter()
            .filter(|account| account.default_identity);
        let account = defaults.next().ok_or(EmoError::NotPermitted)?;
        if defaults.next().is_some() {
            return Err(EmoError::NotPermitted);
        }
        Ok(account)
    }

    /// No network I/O; only environment variable names are read.
    pub fn from_env() -> EmoResult<Option<Self>> {
        let spec = match std::env::var(ENV_ACCOUNTS) {
            Ok(value) if value.trim().is_empty() => return Ok(None),
            Ok(value) => value,
            Err(std::env::VarError::NotPresent) => return Ok(None),
            Err(std::env::VarError::NotUnicode(_)) => {
                return Err(EmoError::InvalidInput(
                    "email account selection is invalid".into(),
                ));
            }
        };
        let tokens = parse_account_list(&spec)?;
        let mut prefixes = BTreeSet::new();
        let mut accounts = Vec::with_capacity(tokens.len());
        for token in tokens {
            let sanitized = account_env_prefix(token);
            if !prefixes.insert(sanitized.clone()) {
                return Err(EmoError::InvalidInput(
                    "email account ids produce colliding environment prefixes".into(),
                ));
            }
            accounts.push((token, format!("EMO_EMAIL_ACCOUNT_{sanitized}")));
        }
        let globals = parse_global_email_settings(optional_env)?;
        let mut config = Self {
            allow_attachments: globals.allow_attachments,
            allow_bcc: globals.allow_bcc,
            confirmation_ttl: globals.confirmation_ttl,
            poll_interval: globals.poll_interval,
            ..Self::default()
        };
        for (token, prefix) in accounts {
            let names = AccountEnvNames {
                imap_host: format!("{prefix}_IMAP_HOST"),
                smtp_host: format!("{prefix}_SMTP_HOST"),
                auth_mode: format!("{prefix}_AUTH_MODE"),
                credential: format!("{prefix}_CREDENTIAL"),
                from: format!("{prefix}_FROM"),
            };
            let imap_host = required_env(&names.imap_host)?;
            let smtp_host = required_env(&names.smtp_host)?;
            let auth_mode = required_env(&names.auth_mode)?;
            validate_auth_mode(&auth_mode)?;
            let credential = required_credential(&names.credential)?;
            let from = required_env(&names.from)?;
            let credentials = match auth_mode.as_str() {
                "oauth2" => AuthCredentials::OAuth2(credential),
                "app_password" => AuthCredentials::AppPassword(credential),
                _ => unreachable!("validated email auth mode"),
            };
            let watched_folders = match std::env::var(format!("{prefix}_WATCH_FOLDERS")) {
                Ok(value) => parse_watched_folders(&value),
                Err(std::env::VarError::NotPresent) => vec!["INBOX".to_owned()],
                Err(std::env::VarError::NotUnicode(_)) => {
                    return Err(EmoError::InvalidInput(
                        "email watched-folder configuration is invalid".into(),
                    ));
                }
            };
            let external_recipients = std::env::var(format!("{prefix}_EXTERNAL_RECIPIENTS"))
                .unwrap_or_default()
                .split(',')
                .map(str::trim)
                .filter(|address| !address.is_empty())
                .map(str::to_owned)
                .collect();
            config.accounts.push(EmailAccount {
                account_id: token.to_owned(),
                imap: Endpoint {
                    host: imap_host,
                    port: 993,
                    implicit_tls: true,
                },
                smtp: Endpoint {
                    host: smtp_host,
                    port: 465,
                    implicit_tls: true,
                },
                credentials,
                from,
                watched_folders,
                default_identity: env_flag(&format!("{prefix}_DEFAULT_IDENTITY"))?,
                external_recipients,
            });
        }
        config.validate()?;
        Ok(Some(config))
    }
}

/// Derive the environment-variable prefix for an internal account id.
pub fn account_env_prefix(account_id: &str) -> String {
    account_id
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() {
                character.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect()
}

fn required_env(name: &str) -> EmoResult<String> {
    let value = std::env::var(name)
        .map_err(|_| EmoError::InvalidInput(format!("missing email configuration {name}")))?;
    if value.trim().is_empty() {
        return Err(EmoError::InvalidInput(format!(
            "email configuration {name} must not be empty"
        )));
    }
    Ok(value)
}

fn required_credential(name: &str) -> EmoResult<SecretBytes> {
    let missing = || EmoError::InvalidInput(format!("missing email configuration {name}"));
    let value = match std::env::var(name) {
        Ok(value) => Zeroizing::new(value),
        Err(std::env::VarError::NotUnicode(value)) => {
            drop(Zeroizing::new(value.into_encoded_bytes()));
            return Err(missing());
        }
        Err(std::env::VarError::NotPresent) => return Err(missing()),
    };
    if value.trim().is_empty() {
        return Err(EmoError::InvalidInput(format!(
            "email configuration {name} must not be empty"
        )));
    }
    Ok(SecretBytes::from_zeroizing_text(value))
}

fn optional_env(name: &str) -> EmoResult<Option<String>> {
    match std::env::var(name) {
        Ok(value) => Ok(Some(value)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => Err(EmoError::InvalidInput(format!(
            "email configuration {name} is invalid"
        ))),
    }
}

fn env_flag(name: &str) -> EmoResult<bool> {
    parse_global_flag(name, optional_env(name)?.as_deref())
}
