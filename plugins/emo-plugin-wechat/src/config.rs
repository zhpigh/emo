use std::collections::BTreeSet;
use std::fmt;
use std::time::Duration;

use serde_json::Value;
use url::Url;
use zeroize::Zeroizing;

use crate::reconnect::{
    DEFAULT_MAX_RECONNECT_ATTEMPTS, DEFAULT_RECONNECT_BASE_MS, DEFAULT_RECONNECT_MAX_MS,
    ReconnectPolicy,
};

pub const PLUGIN_ID: &str = "wechat";
pub const CHANNEL_ID: &str = "wechat";
pub const DISPLAY_NAME: &str = "微信";

pub const ENV_MODE: &str = "EMO_WECHAT_MODE";
pub const ENV_AUTO_LAUNCH: &str = "EMO_WECHAT_AUTO_LAUNCH";
pub const ENV_POLL_INTERVAL_MS: &str = "EMO_WECHAT_POLL_INTERVAL_MS";
pub const ENV_OCR_LEVEL: &str = "EMO_WECHAT_OCR_LEVEL";
pub const ENV_NOTIFICATIONS: &str = "EMO_WECHAT_NOTIFICATIONS";
pub const ENV_TRANSPORT: &str = "EMO_WECHAT_TRANSPORT";

// Default official outbound HTTPS JSON long-polling env vars (with v1 fallback names).
pub const ENV_TOKEN: &str = "EMO_WECHAT_TOKEN";
pub const ENV_USER_ID: &str = "EMO_WECHAT_USER_ID";
pub const ENV_BOT_ID: &str = "EMO_WECHAT_BOT_ID";
pub const ENV_BASE_URL: &str = "EMO_WECHAT_BASE_URL";
pub const ENV_ALLOWED_TARGETS: &str = "EMO_WECHAT_ALLOWED_TARGETS";
pub const ENV_POLL_TIMEOUT_MS: &str = "EMO_WECHAT_POLL_TIMEOUT_MS";
pub const ENV_REQUEST_TIMEOUT_MS: &str = "EMO_WECHAT_REQUEST_TIMEOUT_MS";
pub const ENV_ROUTE_TAG: &str = "EMO_WECHAT_ROUTE_TAG";

pub const ENV_LEGACY_TOKEN: &str = "EMO_WECHAT_ILINK_TOKEN";
pub const ENV_LEGACY_USER_ID: &str = "EMO_WECHAT_ILINK_USER_ID";
pub const ENV_LEGACY_BOT_ID: &str = "EMO_WECHAT_ILINK_BOT_ID";
pub const ENV_LEGACY_BASE_URL: &str = "EMO_WECHAT_ILINK_BASE_URL";
pub const ENV_LEGACY_ALLOWED_TARGETS: &str = "EMO_WECHAT_ILINK_ALLOWED_TARGETS";
pub const ENV_LEGACY_POLL_TIMEOUT_MS: &str = "EMO_WECHAT_ILINK_POLL_TIMEOUT_MS";
pub const ENV_LEGACY_REQUEST_TIMEOUT_MS: &str = "EMO_WECHAT_ILINK_REQUEST_TIMEOUT_MS";
pub const ENV_LEGACY_ROUTE_TAG: &str = "EMO_WECHAT_ILINK_ROUTE_TAG";

// Optional internal WeChat Customer Service (kf) transport env vars.
pub const ENV_KF_CORP_ID: &str = "EMO_WECHAT_KF_CORP_ID";
pub const ENV_KF_CORP_SECRET: &str = "EMO_WECHAT_KF_CORP_SECRET";
pub const ENV_KF_CALLBACK_TOKEN: &str = "EMO_WECHAT_KF_CALLBACK_TOKEN";
pub const ENV_KF_ENCODING_AES_KEY: &str = "EMO_WECHAT_KF_ENCODING_AES_KEY";
pub const ENV_KF_OPEN_KF_ID: &str = "EMO_WECHAT_KF_OPEN_KF_ID";
pub const ENV_KF_API_BASE: &str = "EMO_WECHAT_KF_API_BASE";
pub const ENV_KF_POLL_INTERVAL_MS: &str = "EMO_WECHAT_KF_POLL_INTERVAL_MS";

// Shared reconnect budget env vars.
pub const ENV_MAX_RECONNECT_ATTEMPTS: &str = "EMO_WECHAT_MAX_RECONNECT_ATTEMPTS";
pub const ENV_RECONNECT_BASE_MS: &str = "EMO_WECHAT_RECONNECT_BASE_MS";
pub const ENV_RECONNECT_MAX_MS: &str = "EMO_WECHAT_RECONNECT_MAX_MS";

pub const DEFAULT_BASE_URL: &str = "https://ilinkai.weixin.qq.com";
pub const DEFAULT_KF_API_BASE: &str = "https://qyapi.weixin.qq.com";
pub const DEFAULT_POLL_TIMEOUT_MS: u64 = 35_000;
pub const DEFAULT_REQUEST_TIMEOUT_MS: u64 = 45_000;
pub const DEFAULT_DESKTOP_POLL_INTERVAL_MS: u64 = 750;
pub const DEFAULT_KF_POLL_INTERVAL_MS: u64 = 1_000;

pub const MAX_TOKEN_BYTES: usize = 4_096;
pub const MAX_ID_BYTES: usize = 512;
pub const MAX_TARGETS: usize = 256;
pub const MAX_KF_CALLBACK_TOKEN_BYTES: usize = 32;
pub const KF_ENCODING_AES_KEY_LEN: usize = 43;
pub const MAX_OPEN_KFID_BYTES: usize = 128;

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("wechat configuration error: {0}")]
    Invalid(String),
}

#[derive(Clone)]
pub struct DefaultTransportConfig {
    pub token: Zeroizing<String>,
    pub user_id: String,
    pub bot_id: Option<String>,
    pub base_url: Url,
    pub allowed_targets: BTreeSet<String>,
    pub poll_timeout: Duration,
    pub request_timeout: Duration,
    pub route_tag: Option<String>,
}

impl fmt::Debug for DefaultTransportConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DefaultTransportConfig")
            .field("token", &"<redacted>")
            .field("user_id_len", &self.user_id.len())
            .field("has_bot_id", &self.bot_id.is_some())
            .field("base_url_host", &self.base_url.host_str())
            .field("allowed_targets_count", &self.allowed_targets.len())
            .field("poll_timeout", &self.poll_timeout)
            .field("request_timeout", &self.request_timeout)
            .field("has_route_tag", &self.route_tag.is_some())
            .finish()
    }
}

#[derive(Clone)]
pub struct KfTransportConfig {
    pub corp_id: String,
    pub corp_secret: Zeroizing<String>,
    pub callback_token: Zeroizing<String>,
    pub encoding_aes_key: Option<Zeroizing<String>>,
    pub open_kfid: String,
    pub api_base: Url,
    pub poll_interval: Duration,
    pub request_timeout: Duration,
}

impl fmt::Debug for KfTransportConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KfTransportConfig")
            .field("corp_id_len", &self.corp_id.len())
            .field("corp_secret", &"<redacted>")
            .field("callback_token", &"<redacted>")
            .field("has_encoding_aes_key", &self.encoding_aes_key.is_some())
            .field("open_kfid_len", &self.open_kfid.len())
            .field("api_base_host", &self.api_base.host_str())
            .field("poll_interval", &self.poll_interval)
            .finish()
    }
}

#[derive(Clone)]
pub struct DesktopModeConfig {
    pub poll_interval: Duration,
    pub fast_ocr: bool,
    pub notifications_enabled: bool,
    pub auto_launch: bool,
    pub allowed_targets: BTreeSet<String>,
}

impl Default for DesktopModeConfig {
    fn default() -> Self {
        Self {
            poll_interval: Duration::from_millis(DEFAULT_DESKTOP_POLL_INTERVAL_MS),
            fast_ocr: false,
            notifications_enabled: true,
            // Disabled by default in Rust unit tests to avoid spawning real GUI apps.
            auto_launch: !cfg!(test),
            allowed_targets: BTreeSet::new(),
        }
    }
}

impl fmt::Debug for DesktopModeConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DesktopModeConfig")
            .field("poll_interval", &self.poll_interval)
            .field("fast_ocr", &self.fast_ocr)
            .field("notifications_enabled", &self.notifications_enabled)
            .field("auto_launch", &self.auto_launch)
            .field("allowed_targets_count", &self.allowed_targets.len())
            .finish()
    }
}

#[derive(Debug, Clone)]
pub enum WeChatTransportConfig {
    Desktop(DesktopModeConfig),
    Mock(DesktopModeConfig, Value),
    Default(DefaultTransportConfig),
    Kf(KfTransportConfig),
}

#[derive(Debug, Clone)]
pub struct WeChatConfig {
    pub transport: WeChatTransportConfig,
    pub reconnect: ReconnectPolicy,
}

impl WeChatConfig {
    pub fn from_env_and_json(config_json: &Value) -> Result<Self, ConfigError> {
        let explicit_mode =
            read_opt_str(config_json, "mode", &[ENV_MODE]).map(|s| s.to_ascii_lowercase());
        let explicit_transport = read_opt_str(config_json, "transport", &[ENV_TRANSPORT])
            .map(|s| s.to_ascii_lowercase());

        let max_attempts = read_opt_u64(
            config_json,
            "max_reconnect_attempts",
            &[ENV_MAX_RECONNECT_ATTEMPTS],
        )
        .map(|v| u32::try_from(v).unwrap_or(u32::MAX))
        .unwrap_or(DEFAULT_MAX_RECONNECT_ATTEMPTS);
        let reconnect_base_ms =
            read_opt_u64(config_json, "reconnect_base_ms", &[ENV_RECONNECT_BASE_MS])
                .unwrap_or(DEFAULT_RECONNECT_BASE_MS);
        let reconnect_max_ms =
            read_opt_u64(config_json, "reconnect_max_ms", &[ENV_RECONNECT_MAX_MS])
                .unwrap_or(DEFAULT_RECONNECT_MAX_MS);
        let reconnect =
            ReconnectPolicy::validated(max_attempts, reconnect_base_ms, reconnect_max_ms);

        let transport = if let Some(mode) = explicit_mode {
            match mode.as_str() {
                "desktop" | "personal" | "" => {
                    WeChatTransportConfig::Desktop(load_desktop_config(config_json)?)
                }
                "mock" => WeChatTransportConfig::Mock(
                    load_desktop_config(config_json)?,
                    config_json.clone(),
                ),
                "legacy" | "ilink" | "default" | "longpoll" | "bot" => {
                    WeChatTransportConfig::Default(load_default_config(config_json)?)
                }
                "kf" => WeChatTransportConfig::Kf(load_kf_config(config_json)?),
                other => {
                    return Err(ConfigError::Invalid(format!(
                        "unsupported EMO_WECHAT_MODE `{other}` (expected `desktop`, `mock`, `legacy`, or `kf`)"
                    )));
                }
            }
        } else if let Some(tr) = explicit_transport {
            match tr.as_str() {
                "desktop" => WeChatTransportConfig::Desktop(load_desktop_config(config_json)?),
                "mock" => WeChatTransportConfig::Mock(
                    load_desktop_config(config_json)?,
                    config_json.clone(),
                ),
                "default" | "longpoll" | "bot" => {
                    WeChatTransportConfig::Default(load_default_config(config_json)?)
                }
                "kf" => WeChatTransportConfig::Kf(load_kf_config(config_json)?),
                other => {
                    return Err(ConfigError::Invalid(format!(
                        "unsupported wechat transport mode `{other}`"
                    )));
                }
            }
        } else if read_opt_str(config_json, "token", &[ENV_TOKEN, ENV_LEGACY_TOKEN]).is_some() {
            // Optional legacy env-gated fallback when a legacy bot token is explicitly provided.
            WeChatTransportConfig::Default(load_default_config(config_json)?)
        } else {
            // Default: real personal WeChat desktop backend.
            WeChatTransportConfig::Desktop(load_desktop_config(config_json)?)
        };

        Ok(Self {
            transport,
            reconnect,
        })
    }
}

pub fn load_desktop_config(config_json: &Value) -> Result<DesktopModeConfig, ConfigError> {
    let poll_interval_ms = read_opt_u64(config_json, "poll_interval_ms", &[ENV_POLL_INTERVAL_MS])
        .unwrap_or(DEFAULT_DESKTOP_POLL_INTERVAL_MS)
        .clamp(100, 10_000);

    let fast_ocr = read_opt_str(config_json, "ocr_level", &[ENV_OCR_LEVEL])
        .map(|s| s.eq_ignore_ascii_case("fast"))
        .unwrap_or(false);

    let notifications_enabled = read_opt_str(config_json, "notifications", &[ENV_NOTIFICATIONS])
        .map(|s| {
            !matches!(
                s.to_ascii_lowercase().as_str(),
                "0" | "false" | "off" | "no"
            )
        })
        .unwrap_or(true);

    let auto_launch =
        read_opt_bool(config_json, "auto_launch", &[ENV_AUTO_LAUNCH]).unwrap_or(!cfg!(test));

    let mut allowed_targets = BTreeSet::new();
    if let Some(raw) = read_opt_str(
        config_json,
        "allowed_targets",
        &[ENV_ALLOWED_TARGETS, ENV_LEGACY_ALLOWED_TARGETS],
    ) {
        for item in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            if item.len() > MAX_ID_BYTES {
                return Err(ConfigError::Invalid(
                    "allowed target exceeds max length".into(),
                ));
            }
            if allowed_targets.len() >= MAX_TARGETS {
                return Err(ConfigError::Invalid("too many allowed targets".into()));
            }
            allowed_targets.insert(item.to_string());
        }
    }

    Ok(DesktopModeConfig {
        poll_interval: Duration::from_millis(poll_interval_ms),
        fast_ocr,
        notifications_enabled,
        auto_launch,
        allowed_targets,
    })
}

fn load_default_config(config_json: &Value) -> Result<DefaultTransportConfig, ConfigError> {
    let token = read_opt_str(config_json, "token", &[ENV_TOKEN, ENV_LEGACY_TOKEN])
        .ok_or_else(|| ConfigError::Invalid("missing required WeChat token".into()))?;
    if token.is_empty() || token.len() > MAX_TOKEN_BYTES {
        return Err(ConfigError::Invalid(
            "WeChat token must be 1..=4096 bytes".into(),
        ));
    }

    let user_id = read_opt_str(config_json, "user_id", &[ENV_USER_ID, ENV_LEGACY_USER_ID])
        .unwrap_or_default();
    if user_id.len() > MAX_ID_BYTES {
        return Err(ConfigError::Invalid(
            "WeChat user_id exceeds max length".into(),
        ));
    }

    let bot_id = read_opt_str(config_json, "bot_id", &[ENV_BOT_ID, ENV_LEGACY_BOT_ID]);
    if let Some(ref b) = bot_id
        && b.len() > MAX_ID_BYTES
    {
        return Err(ConfigError::Invalid(
            "WeChat bot_id exceeds max length".into(),
        ));
    }

    let base_url_raw = read_opt_str(
        config_json,
        "base_url",
        &[ENV_BASE_URL, ENV_LEGACY_BASE_URL],
    )
    .unwrap_or_else(|| DEFAULT_BASE_URL.to_string());
    let base_url = validate_api_url(&base_url_raw, "wechat base_url")?;

    let mut allowed_targets = BTreeSet::new();
    if let Some(raw) = read_opt_str(
        config_json,
        "allowed_targets",
        &[ENV_ALLOWED_TARGETS, ENV_LEGACY_ALLOWED_TARGETS],
    ) {
        for item in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            if item.len() > MAX_ID_BYTES {
                return Err(ConfigError::Invalid(
                    "allowed target exceeds max length".into(),
                ));
            }
            if allowed_targets.len() >= MAX_TARGETS {
                return Err(ConfigError::Invalid("too many allowed targets".into()));
            }
            allowed_targets.insert(item.to_string());
        }
    }

    let poll_timeout_ms = read_opt_u64(
        config_json,
        "poll_timeout_ms",
        &[ENV_POLL_TIMEOUT_MS, ENV_LEGACY_POLL_TIMEOUT_MS],
    )
    .unwrap_or(DEFAULT_POLL_TIMEOUT_MS)
    .clamp(50, 60_000);
    let request_timeout_ms = read_opt_u64(
        config_json,
        "request_timeout_ms",
        &[ENV_REQUEST_TIMEOUT_MS, ENV_LEGACY_REQUEST_TIMEOUT_MS],
    )
    .unwrap_or(DEFAULT_REQUEST_TIMEOUT_MS)
    .clamp(200, 120_000);

    let route_tag = read_opt_str(
        config_json,
        "route_tag",
        &[ENV_ROUTE_TAG, ENV_LEGACY_ROUTE_TAG],
    );
    if let Some(ref tag) = route_tag
        && (tag.len() > 64
            || !tag
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
    {
        return Err(ConfigError::Invalid("invalid route_tag format".into()));
    }

    Ok(DefaultTransportConfig {
        token: Zeroizing::new(token),
        user_id,
        bot_id,
        base_url,
        allowed_targets,
        poll_timeout: Duration::from_millis(poll_timeout_ms),
        request_timeout: Duration::from_millis(request_timeout_ms),
        route_tag,
    })
}

fn load_kf_config(config_json: &Value) -> Result<KfTransportConfig, ConfigError> {
    let corp_id = read_opt_str(config_json, "corp_id", &[ENV_KF_CORP_ID])
        .ok_or_else(|| ConfigError::Invalid(format!("missing {ENV_KF_CORP_ID}")))?;
    if corp_id.is_empty() || corp_id.len() > MAX_TOKEN_BYTES {
        return Err(ConfigError::Invalid("invalid corp_id".into()));
    }

    let corp_secret = read_opt_str(config_json, "corp_secret", &[ENV_KF_CORP_SECRET])
        .ok_or_else(|| ConfigError::Invalid(format!("missing {ENV_KF_CORP_SECRET}")))?;
    if corp_secret.is_empty() || corp_secret.len() > MAX_TOKEN_BYTES {
        return Err(ConfigError::Invalid("invalid corp_secret".into()));
    }

    let callback_token = read_opt_str(config_json, "callback_token", &[ENV_KF_CALLBACK_TOKEN])
        .ok_or_else(|| ConfigError::Invalid(format!("missing {ENV_KF_CALLBACK_TOKEN}")))?;
    if callback_token.is_empty()
        || callback_token.len() > MAX_KF_CALLBACK_TOKEN_BYTES
        || !callback_token.bytes().all(|b| b.is_ascii_alphanumeric())
    {
        return Err(ConfigError::Invalid(
            "callback_token must be 1..=32 ASCII alphanumeric chars".into(),
        ));
    }

    let encoding_aes_key =
        read_opt_str(config_json, "encoding_aes_key", &[ENV_KF_ENCODING_AES_KEY]);
    if let Some(ref key) = encoding_aes_key
        && (key.len() != KF_ENCODING_AES_KEY_LEN || !key.bytes().all(|b| b.is_ascii_alphanumeric()))
    {
        return Err(ConfigError::Invalid(
            "encoding_aes_key must be exactly 43 ASCII alphanumeric chars".into(),
        ));
    }

    let open_kfid = read_opt_str(config_json, "open_kfid", &[ENV_KF_OPEN_KF_ID])
        .ok_or_else(|| ConfigError::Invalid(format!("missing {ENV_KF_OPEN_KF_ID}")))?;
    if open_kfid.is_empty()
        || open_kfid.len() > MAX_OPEN_KFID_BYTES
        || !open_kfid
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(ConfigError::Invalid("invalid open_kfid".into()));
    }

    let api_base_raw = read_opt_str(config_json, "api_base", &[ENV_KF_API_BASE])
        .unwrap_or_else(|| DEFAULT_KF_API_BASE.to_string());
    let api_base = validate_api_url(&api_base_raw, "wechat kf api_base")?;

    let poll_interval_ms =
        read_opt_u64(config_json, "poll_interval_ms", &[ENV_KF_POLL_INTERVAL_MS])
            .unwrap_or(DEFAULT_KF_POLL_INTERVAL_MS)
            .clamp(20, 60_000);
    let request_timeout_ms =
        read_opt_u64(config_json, "request_timeout_ms", &[ENV_REQUEST_TIMEOUT_MS])
            .unwrap_or(DEFAULT_REQUEST_TIMEOUT_MS)
            .clamp(200, 120_000);

    Ok(KfTransportConfig {
        corp_id,
        corp_secret: Zeroizing::new(corp_secret),
        callback_token: Zeroizing::new(callback_token),
        encoding_aes_key: encoding_aes_key.map(Zeroizing::new),
        open_kfid,
        api_base,
        poll_interval: Duration::from_millis(poll_interval_ms),
        request_timeout: Duration::from_millis(request_timeout_ms),
    })
}

pub fn validate_api_url(raw: &str, label: &str) -> Result<Url, ConfigError> {
    let url = Url::parse(raw.trim())
        .map_err(|_| ConfigError::Invalid(format!("{label} is not a valid URL")))?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err(ConfigError::Invalid(format!(
            "{label} must not embed credentials"
        )));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(ConfigError::Invalid(format!(
            "{label} must not include query or fragment"
        )));
    }
    let host = url
        .host_str()
        .ok_or_else(|| ConfigError::Invalid(format!("{label} must include a host")))?;
    let is_loopback = matches!(host, "127.0.0.1" | "localhost" | "[::1]" | "::1");
    match url.scheme() {
        "https" => Ok(url),
        "http" if is_loopback => Ok(url),
        _ => Err(ConfigError::Invalid(format!(
            "{label} must use https:// (http:// is allowed only for loopback)"
        ))),
    }
}

fn read_opt_str(config_json: &Value, key: &str, env_keys: &[&str]) -> Option<String> {
    if let Some(val) = config_json
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(val.to_string());
    }
    for env_key in env_keys {
        if let Ok(val) = std::env::var(env_key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn read_opt_bool(config_json: &Value, key: &str, env_keys: &[&str]) -> Option<bool> {
    if let Some(val) = config_json.get(key) {
        if let Some(b) = val.as_bool() {
            return Some(b);
        }
        if let Some(s) = val.as_str() {
            return parse_bool_flag(s);
        }
    }
    for env_key in env_keys {
        if let Ok(val) = std::env::var(env_key)
            && let Some(parsed) = parse_bool_flag(&val)
        {
            return Some(parsed);
        }
    }
    None
}

fn parse_bool_flag(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "on" | "yes" => Some(true),
        "0" | "false" | "off" | "no" => Some(false),
        _ => None,
    }
}

fn read_opt_u64(config_json: &Value, key: &str, env_keys: &[&str]) -> Option<u64> {
    if let Some(val) = config_json.get(key).and_then(Value::as_u64) {
        return Some(val);
    }
    for env_key in env_keys {
        if let Ok(val) = std::env::var(env_key)
            && let Ok(parsed) = val.trim().parse::<u64>()
        {
            return Some(parsed);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn url_validation_enforces_https_except_loopback() {
        assert!(validate_api_url("https://ilinkai.weixin.qq.com", "base").is_ok());
        assert!(validate_api_url("http://127.0.0.1:8080", "base").is_ok());
        assert!(validate_api_url("http://example.com", "base").is_err());
        assert!(validate_api_url("https://user:pass@example.com", "base").is_err());
        assert!(validate_api_url("https://example.com?token=secret", "base").is_err());
    }

    #[test]
    fn debug_impl_redacts_secrets() {
        let cfg = WeChatConfig::from_env_and_json(&json!({
            "transport": "default",
            "token": "SUPER_SECRET_TOKEN_XYZ",
            "user_id": "owner_1",
            "base_url": "http://127.0.0.1:9999"
        }))
        .unwrap();
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains("SUPER_SECRET_TOKEN_XYZ"));
        assert!(dbg.contains("<redacted>"));

        let kf = WeChatConfig::from_env_and_json(&json!({
            "transport": "kf",
            "corp_id": "ww123",
            "corp_secret": "KF_SECRET_999",
            "callback_token": "CallBackToken123",
            "open_kfid": "wk_open_1",
            "api_base": "http://127.0.0.1:9999"
        }))
        .unwrap();
        let kf_dbg = format!("{kf:?}");
        assert!(!kf_dbg.contains("KF_SECRET_999"));
        assert!(!kf_dbg.contains("CallBackToken123"));
    }

    #[test]
    fn desktop_auto_launch_config_parses_bool_and_string_flags() {
        // Default inside unit tests is false.
        let def = load_desktop_config(&json!({})).unwrap();
        assert!(!def.auto_launch);

        let enabled = load_desktop_config(&json!({ "auto_launch": true })).unwrap();
        assert!(enabled.auto_launch);

        let enabled_str = load_desktop_config(&json!({ "auto_launch": "true" })).unwrap();
        assert!(enabled_str.auto_launch);

        let disabled = load_desktop_config(&json!({ "auto_launch": "false" })).unwrap();
        assert!(!disabled.auto_launch);
    }
}
