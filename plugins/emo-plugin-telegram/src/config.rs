use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

use serde_json::Value;
use zeroize::Zeroizing;

pub const ENV_MODE: &str = "EMO_TELEGRAM_MODE";
pub const ENV_API_ID: &str = "EMO_TELEGRAM_API_ID";
pub const ENV_API_HASH: &str = "EMO_TELEGRAM_API_HASH";
pub const ENV_SESSION: &str = "EMO_TELEGRAM_SESSION";
pub const ENV_SESSION_FILE: &str = "EMO_TELEGRAM_SESSION_FILE";
pub const ENV_MAX_RECONNECT_ATTEMPTS: &str = "EMO_TELEGRAM_MAX_RECONNECT_ATTEMPTS";

pub const DEFAULT_MAX_RECONNECT_ATTEMPTS: u32 = 10;
pub const DEFAULT_INITIAL_BACKOFF_MS: u64 = 1_000;
pub const DEFAULT_MAX_BACKOFF_MS: u64 = 30_000;
pub const MAX_TEXT_CHARS: usize = 4_096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TelegramMode {
    Auto,
    Desktop,
    Mtproto,
}

impl TelegramMode {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "auto" => Ok(Self::Auto),
            "desktop" | "local" | "local_desktop" => Ok(Self::Desktop),
            "mtproto" | "native" | "native_protocol" | "user_api" => Ok(Self::Mtproto),
            other => Err(format!(
                "invalid Telegram mode `{other}` (expected auto, desktop, or mtproto)"
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Desktop => "desktop",
            Self::Mtproto => "mtproto",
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

/// Personal Telegram MTProto + Zero-Relogin Desktop configuration.
/// Construction and validation never perform network I/O.
#[derive(Clone)]
pub struct TelegramConfig {
    mode: TelegramMode,
    api_id: Option<i32>,
    api_hash: Option<Zeroizing<String>>,
    session_blob: Option<Zeroizing<String>>,
    session_file: Option<PathBuf>,
    loopback_addr: Option<String>,
    desktop_probe_override: Option<bool>,
    reconnect: ReconnectBudgetConfig,
}

impl TelegramConfig {
    pub fn new_mtproto(api_id: i32, api_hash: impl Into<String>) -> Self {
        Self {
            mode: TelegramMode::Mtproto,
            api_id: Some(api_id),
            api_hash: Some(Zeroizing::new(api_hash.into())),
            session_blob: None,
            session_file: None,
            loopback_addr: None,
            desktop_probe_override: None,
            reconnect: ReconnectBudgetConfig::default(),
        }
    }

    pub fn new_auto() -> Self {
        Self {
            mode: TelegramMode::Auto,
            api_id: None,
            api_hash: None,
            session_blob: None,
            session_file: None,
            loopback_addr: None,
            desktop_probe_override: None,
            reconnect: ReconnectBudgetConfig::default(),
        }
    }

    pub fn from_env_and_connect_config(connect_config: &Value) -> Result<Self, String> {
        let mode_raw = read_opt_str(connect_config, "mode", ENV_MODE).unwrap_or_default();
        let mode = TelegramMode::parse(&mode_raw)?;

        let api_id = match read_opt_str(connect_config, "api_id", ENV_API_ID) {
            Some(raw) => {
                let parsed = raw
                    .trim()
                    .parse::<i32>()
                    .map_err(|_| format!("{ENV_API_ID} must be a positive 32-bit integer"))?;
                if parsed <= 0 {
                    return Err(format!("{ENV_API_ID} must be > 0"));
                }
                Some(parsed)
            }
            None => connect_config
                .get("api_id")
                .and_then(Value::as_i64)
                .and_then(|v| i32::try_from(v).ok())
                .filter(|v| *v > 0),
        };

        let api_hash = read_opt_str(connect_config, "api_hash", ENV_API_HASH).map(Zeroizing::new);
        let session_blob = read_opt_str(connect_config, "session", ENV_SESSION).map(Zeroizing::new);
        let session_file =
            read_opt_str(connect_config, "session_file", ENV_SESSION_FILE).map(PathBuf::from);

        let mut cfg = Self {
            mode,
            api_id,
            api_hash,
            session_blob,
            session_file,
            loopback_addr: None,
            desktop_probe_override: None,
            reconnect: ReconnectBudgetConfig::default(),
        };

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
            cfg.reconnect.max_attempts = parsed;
        }

        if let Some(obj) = connect_config.as_object() {
            if let Some(base) = obj
                .get("loopback_addr")
                .or_else(|| obj.get("api_base"))
                .and_then(Value::as_str)
            {
                cfg.loopback_addr = Some(validate_loopback_addr(base)?);
            }
            if let Some(avail) = obj.get("desktop_available").and_then(Value::as_bool) {
                cfg.desktop_probe_override = Some(avail);
            }
            if let Some(max_attempts) = obj.get("max_reconnect_attempts").and_then(Value::as_u64) {
                let bounded = u32::try_from(max_attempts)
                    .ok()
                    .filter(|n| *n >= 1)
                    .ok_or_else(|| "max_reconnect_attempts must be >= 1".to_owned())?;
                cfg.reconnect.max_attempts = bounded;
            }
            if let Some(backoff_ms) = obj.get("initial_backoff_ms").and_then(Value::as_u64) {
                cfg.reconnect.initial_backoff = Duration::from_millis(backoff_ms.max(1));
            }
            if let Some(max_backoff_ms) = obj.get("max_backoff_ms").and_then(Value::as_u64) {
                cfg.reconnect.max_backoff = Duration::from_millis(max_backoff_ms.max(1));
            }
        }

        cfg.validate()?;
        Ok(cfg)
    }

    pub fn with_session_blob(mut self, blob: impl Into<String>) -> Self {
        self.session_blob = Some(Zeroizing::new(blob.into()));
        self
    }

    pub fn with_session_file(mut self, path: PathBuf) -> Self {
        self.session_file = Some(path);
        self
    }

    pub fn with_loopback_addr(mut self, addr: &str) -> Result<Self, String> {
        self.loopback_addr = Some(validate_loopback_addr(addr)?);
        Ok(self)
    }

    pub fn with_reconnect_budget(mut self, budget: ReconnectBudgetConfig) -> Self {
        self.reconnect = budget;
        self
    }

    pub fn validate(&self) -> Result<(), String> {
        if let Some(id) = self.api_id
            && id <= 0
        {
            return Err("Telegram api_id must be a positive integer".to_owned());
        }
        if let Some(hash) = &self.api_hash {
            validate_api_hash(hash.as_str())?;
        }
        if self.mode == TelegramMode::Mtproto
            && self.loopback_addr.is_none()
            && (self.api_id.is_none() || self.api_hash.is_none())
        {
            return Err(format!(
                "Telegram MTProto mode requires {ENV_API_ID} and {ENV_API_HASH}"
            ));
        }
        if self.reconnect.max_attempts == 0 {
            return Err("Telegram max_reconnect_attempts must be >= 1".to_owned());
        }
        Ok(())
    }

    pub fn has_mtproto_credentials(&self) -> bool {
        self.api_id.is_some() && self.api_hash.is_some()
    }

    pub fn mode(&self) -> TelegramMode {
        self.mode
    }

    pub fn api_id(&self) -> Option<i32> {
        self.api_id
    }

    pub fn api_hash(&self) -> Option<&str> {
        self.api_hash.as_ref().map(|s| s.as_str())
    }

    pub fn session_blob(&self) -> Option<&str> {
        self.session_blob.as_ref().map(|s| s.as_str())
    }

    pub fn session_file(&self) -> Option<&PathBuf> {
        self.session_file.as_ref()
    }

    pub fn loopback_addr(&self) -> Option<&str> {
        self.loopback_addr.as_deref()
    }

    pub fn desktop_probe_override(&self) -> Option<bool> {
        self.desktop_probe_override
    }

    pub fn reconnect(&self) -> ReconnectBudgetConfig {
        self.reconnect
    }
}

impl fmt::Debug for TelegramConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TelegramConfig")
            .field("mode", &self.mode)
            .field("api_id", &self.api_id)
            .field("api_hash", &self.api_hash.as_ref().map(|_| "<redacted>"))
            .field(
                "session_blob",
                &self.session_blob.as_ref().map(|_| "<redacted>"),
            )
            .field("has_session_file", &self.session_file.is_some())
            .field("has_loopback", &self.loopback_addr.is_some())
            .field("reconnect", &self.reconnect)
            .finish()
    }
}

pub fn validate_api_hash(hash: &str) -> Result<(), String> {
    let trimmed = hash.trim();
    if trimmed.len() < 16 || trimmed.len() > 128 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(
            "Telegram api_hash must be a 16..=128 hex string from https://my.telegram.org"
                .to_owned(),
        );
    }
    Ok(())
}

/// Restricts custom test transport strictly to `127.0.0.1:<port>` loopback.
pub fn validate_loopback_addr(raw: &str) -> Result<String, String> {
    let stripped = raw
        .trim()
        .strip_prefix("http://")
        .unwrap_or(raw.trim())
        .trim_end_matches('/');
    let (host, port_raw) = stripped
        .rsplit_once(':')
        .ok_or_else(|| "loopback test address must be 127.0.0.1:<port>".to_owned())?;
    if !matches!(host, "127.0.0.1" | "[::1]") {
        return Err("custom Telegram test address is restricted to 127.0.0.1 loopback".to_owned());
    }
    let port: u16 = port_raw
        .parse()
        .map_err(|_| "invalid loopback port".to_owned())?;
    if port == 0 {
        return Err("loopback port must be non-zero".to_owned());
    }
    Ok(format!("{host}:{port}"))
}

fn read_opt_str(config_json: &Value, key: &str, env_key: &str) -> Option<String> {
    if let Some(val) = config_json
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(val.to_owned());
    }
    if let Ok(val) = std::env::var(env_key) {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_owned());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_mtproto_credentials_and_redacts_debug() {
        let cfg = TelegramConfig::new_mtproto(123456, "0123456789abcdef0123456789abcdef")
            .with_session_blob("secret-session-key-canary");
        cfg.validate().unwrap();
        let rendered = format!("{cfg:?}");
        assert!(rendered.contains("<redacted>"));
        assert!(!rendered.contains("0123456789abcdef"));
        assert!(!rendered.contains("secret-session-key-canary"));

        assert!(validate_api_hash("not-hex-zzz").is_err());
        assert!(validate_api_hash("short").is_err());
        assert!(
            TelegramConfig::new_mtproto(0, "0123456789abcdef0123456789abcdef")
                .validate()
                .is_err()
        );
    }

    #[test]
    fn rejects_non_loopback_test_addresses() {
        assert_eq!(
            validate_loopback_addr("http://127.0.0.1:18080").unwrap(),
            "127.0.0.1:18080"
        );
        assert_eq!(
            validate_loopback_addr("127.0.0.1:9000").unwrap(),
            "127.0.0.1:9000"
        );
        assert!(validate_loopback_addr("https://evil.example:443").is_err());
        assert!(validate_loopback_addr("0.0.0.0:8080").is_err());
    }
}
