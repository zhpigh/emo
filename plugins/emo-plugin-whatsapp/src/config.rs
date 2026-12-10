use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;
use sha2::{Digest, Sha256};
use url::Url;

pub const DEFAULT_WHATSAPP_WEB_URL: &str = "https://web.whatsapp.com";
pub const DEFAULT_STARTUP_TIMEOUT_MS: u64 = 15_000;
pub const DEFAULT_OP_TIMEOUT_MS: u64 = 12_000;
pub const DEFAULT_AUTO_LAUNCH_WAIT_MS: u64 = 8_000;
pub const DEFAULT_CHROME_USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

/// Transport selection mode (`EMO_WHATSAPP_MODE`, default `auto`).
/// - `Auto`: Priority 1 uses already-logged-in local `WhatsApp.app` (zero re-login);
///   Priority 2 falls back to isolated headless CDP WhatsApp Web.
/// - `Desktop`: Forces local macOS `WhatsApp.app` backend.
/// - `Web`: Forces isolated headless CDP WhatsApp Web backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WhatsAppMode {
    Auto,
    Desktop,
    Web,
}

impl WhatsAppMode {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "auto" => Ok(Self::Auto),
            "desktop" | "app" | "local" => Ok(Self::Desktop),
            "web" | "cdp" | "browser" => Ok(Self::Web),
            other => Err(format!(
                "invalid EMO_WHATSAPP_MODE `{other}`; expected auto, desktop, or web"
            )),
        }
    }
}

#[derive(Debug, Clone)]
pub struct WhatsAppWebConfig {
    pub mode: WhatsAppMode,
    pub auto_launch: bool,
    pub auto_launch_wait: Duration,
    pub profile_dir: PathBuf,
    pub browser_bin: Option<PathBuf>,
    pub web_url: String,
    pub startup_timeout: Duration,
    pub op_timeout: Duration,
}

impl WhatsAppWebConfig {
    pub fn from_env_and_params(params: &Value) -> Result<Self, String> {
        let raw_mode = params
            .get("mode")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .or_else(|| std::env::var("EMO_WHATSAPP_MODE").ok())
            .unwrap_or_default();
        let mode = WhatsAppMode::parse(&raw_mode)?;

        let auto_launch =
            parse_bool_env_or_param(params, "auto_launch", "EMO_WHATSAPP_AUTO_LAUNCH", true)?;
        let auto_launch_wait_ms = parse_u64_env_or_param(
            params,
            "auto_launch_wait_ms",
            "EMO_WHATSAPP_AUTO_LAUNCH_WAIT_MS",
            DEFAULT_AUTO_LAUNCH_WAIT_MS,
            500,
            30_000,
        );

        let param_profile = params
            .get("profile_dir")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let profile_dir = resolve_profile_dir(param_profile);

        let param_bin = params
            .get("browser_bin")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        let browser_bin = param_bin.or_else(|| {
            std::env::var("EMO_WHATSAPP_BROWSER_BIN")
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
        });

        let raw_url = params
            .get("web_url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| {
                std::env::var("EMO_WHATSAPP_WEB_URL")
                    .ok()
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or_else(|| DEFAULT_WHATSAPP_WEB_URL.to_owned());
        let web_url = validate_web_url(&raw_url)?;

        let startup_timeout_ms = parse_u64_env_or_param(
            params,
            "startup_timeout_ms",
            "EMO_WHATSAPP_STARTUP_TIMEOUT_MS",
            DEFAULT_STARTUP_TIMEOUT_MS,
            1_000,
            120_000,
        );
        let op_timeout_ms = parse_u64_env_or_param(
            params,
            "op_timeout_ms",
            "EMO_WHATSAPP_OP_TIMEOUT_MS",
            DEFAULT_OP_TIMEOUT_MS,
            1_000,
            60_000,
        );

        Ok(Self {
            mode,
            auto_launch,
            auto_launch_wait: Duration::from_millis(auto_launch_wait_ms),
            profile_dir,
            browser_bin,
            web_url,
            startup_timeout: Duration::from_millis(startup_timeout_ms),
            op_timeout: Duration::from_millis(op_timeout_ms),
        })
    }
}

pub fn parse_bool_flag(raw: &str, default: bool) -> Result<bool, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" => Ok(default),
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        other => Err(format!(
            "invalid boolean value `{other}`; expected true or false"
        )),
    }
}

fn parse_bool_env_or_param(
    params: &Value,
    param_key: &str,
    env_key: &str,
    default: bool,
) -> Result<bool, String> {
    if let Some(val) = params.get(param_key) {
        if let Some(b) = val.as_bool() {
            return Ok(b);
        }
        if let Some(s) = val.as_str() {
            return parse_bool_flag(s, default);
        }
        return Err(format!("invalid boolean parameter `{param_key}`"));
    }
    if let Ok(raw) = std::env::var(env_key) {
        return parse_bool_flag(&raw, default);
    }
    Ok(default)
}

fn parse_u64_env_or_param(
    params: &Value,
    param_key: &str,
    env_key: &str,
    default: u64,
    min: u64,
    max: u64,
) -> u64 {
    let from_param = params
        .get(param_key)
        .and_then(|v| v.as_u64().or_else(|| v.as_str()?.trim().parse().ok()));
    let from_env = std::env::var(env_key)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok());
    from_param.or(from_env).unwrap_or(default).clamp(min, max)
}

/// Resolves the isolated WhatsApp Chromium profile directory:
/// 1. Explicit override (param or `EMO_WHATSAPP_PROFILE_DIR`)
/// 2. `$EMO_HOME/browser-profiles/whatsapp`
/// 3. `$HOME/.emo/browser-profiles/whatsapp`
pub fn resolve_profile_dir(override_dir: Option<&str>) -> PathBuf {
    if let Some(dir) = override_dir.map(str::trim).filter(|s| !s.is_empty()) {
        return PathBuf::from(dir);
    }
    if let Ok(dir) = std::env::var("EMO_WHATSAPP_PROFILE_DIR")
        && !dir.trim().is_empty()
    {
        return PathBuf::from(dir.trim());
    }
    let emo_home = std::env::var("EMO_HOME")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("."))
                .join(".emo")
        });
    emo_home.join("browser-profiles").join("whatsapp")
}

/// Creates the isolated browser profile directory with strict `0700` permissions on Unix.
pub fn ensure_profile_dir_0700(profile_dir: &Path) -> Result<(), String> {
    if let Some(parent) = profile_dir.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create profile parent dir: {e}"))?;
        if parent.file_name().and_then(|n| n.to_str()) == Some("browser-profiles") {
            set_dir_0700(parent)?;
        }
    }
    fs::create_dir_all(profile_dir).map_err(|e| format!("failed to create profile dir: {e}"))?;
    set_dir_0700(profile_dir)?;
    Ok(())
}

fn set_dir_0700(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("failed to set 0700 permissions on {}: {e}", path.display()))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// Validates the WhatsApp Web target URL fail-closed:
/// only `https://web.whatsapp.com` or local loopback HTTP (`127.0.0.1`/`localhost`/`[::1]`)
/// for automated tests is allowed.
pub fn validate_web_url(raw: &str) -> Result<String, String> {
    let parsed = Url::parse(raw).map_err(|e| format!("invalid WhatsApp Web URL: {e}"))?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("WhatsApp Web URL must not embed credentials".into());
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| "WhatsApp Web URL must include a host".to_owned())?;
    match parsed.scheme() {
        "https" if host.eq_ignore_ascii_case("web.whatsapp.com") => {
            if let Some(port) = parsed.port()
                && port != 443
            {
                return Err("web.whatsapp.com URL must use standard HTTPS port 443".into());
            }
            Ok(parsed.to_string())
        }
        "http" if is_loopback_host(host) => Ok(parsed.to_string()),
        _ => Err(
            "WhatsApp Web URL must be https://web.whatsapp.com (or http://127.0.0.1 for local tests)"
                .into(),
        ),
    }
}

pub fn is_loopback_host(host: &str) -> bool {
    host == "127.0.0.1"
        || host.eq_ignore_ascii_case("localhost")
        || host == "[::1]"
        || host == "::1"
}

/// Discovers a usable Chromium/Chrome executable without touching any user browser profile.
pub fn discover_browser_binary(configured: Option<&Path>) -> Result<PathBuf, String> {
    if let Some(path) = configured {
        if path.is_file() {
            return Ok(path.to_path_buf());
        }
        return Err(format!(
            "configured browser binary does not exist: {}",
            path.display()
        ));
    }

    let mut candidates: Vec<PathBuf> = Vec::new();
    #[cfg(target_os = "macos")]
    {
        candidates.extend([
            PathBuf::from("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"),
            PathBuf::from(
                "/Applications/Google Chrome Canary.app/Contents/MacOS/Google Chrome Canary",
            ),
            PathBuf::from("/Applications/Chromium.app/Contents/MacOS/Chromium"),
            PathBuf::from("/Applications/Brave Browser.app/Contents/MacOS/Brave Browser"),
            PathBuf::from("/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge"),
        ]);
        if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
            candidates
                .push(home.join("Applications/Google Chrome.app/Contents/MacOS/Google Chrome"));
            candidates.push(home.join("Applications/Chromium.app/Contents/MacOS/Chromium"));
        }
    }

    #[cfg(not(target_os = "macos"))]
    {
        candidates.extend([
            PathBuf::from("/usr/bin/google-chrome"),
            PathBuf::from("/usr/bin/google-chrome-stable"),
            PathBuf::from("/usr/bin/chromium"),
            PathBuf::from("/usr/bin/chromium-browser"),
            PathBuf::from("/usr/bin/brave-browser"),
            PathBuf::from("/usr/bin/microsoft-edge"),
        ]);
    }

    for candidate in &candidates {
        if candidate.is_file() {
            return Ok(candidate.clone());
        }
    }

    if let Some(path_var) = std::env::var_os("PATH") {
        let names = [
            "google-chrome",
            "google-chrome-stable",
            "chromium",
            "chromium-browser",
            "brave-browser",
            "microsoft-edge",
        ];
        for dir in std::env::split_paths(&path_var) {
            for name in names {
                let full = dir.join(name);
                if full.is_file() {
                    return Ok(full);
                }
            }
        }
    }

    Err(
        "no Chrome or Chromium binary found; install Google Chrome/Chromium or set EMO_WHATSAPP_BROWSER_BIN"
            .into(),
    )
}

/// Returns a deterministic privacy-preserving `sha256:<hex>` identity hash.
pub fn hash_identity(raw: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(raw.as_bytes());
    format!("sha256:{}", hex::encode(hasher.finalize()))
}

/// Returns a short 16-hex-char deterministic hash suffix for fallback IDs.
pub fn short_hash(raw: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(raw.as_bytes());
    let digest = hex::encode(hasher.finalize());
    digest[..16].to_owned()
}

/// Sanitizes an identifier so it always satisfies `emo_proto::validate_identifier`
/// (non-empty, <= 512 UTF-8 bytes, no ASCII control characters).
pub fn sanitize_identifier(raw: &str, fallback_prefix: &str) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .filter(|&c| {
            let u = c as u32;
            u >= 0x20 && u != 0x7f
        })
        .collect();
    if cleaned.is_empty() {
        return format!("{fallback_prefix}:{}", short_hash(raw));
    }
    if cleaned.len() <= emo_proto::MAX_IDENTIFIER_BYTES {
        return cleaned;
    }
    // Truncate cleanly on a UTF-8 char boundary with hash suffix for uniqueness.
    let suffix = format!(":{}", short_hash(&cleaned));
    let max_prefix = emo_proto::MAX_IDENTIFIER_BYTES.saturating_sub(suffix.len());
    let mut end = 0usize;
    for (idx, ch) in cleaned.char_indices() {
        if idx + ch.len_utf8() > max_prefix {
            break;
        }
        end = idx + ch.len_utf8();
    }
    format!("{}{}", &cleaned[..end], suffix)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_allowed_whatsapp_web_and_loopback_urls() {
        assert!(validate_web_url("https://web.whatsapp.com").is_ok());
        assert!(validate_web_url("https://web.whatsapp.com/").is_ok());
        assert!(validate_web_url("http://127.0.0.1:18443/mock-wa").is_ok());
        assert!(validate_web_url("http://localhost:9000/").is_ok());

        assert!(validate_web_url("http://web.whatsapp.com").is_err());
        assert!(validate_web_url("https://evil.example.com").is_err());
        assert!(validate_web_url("file:///etc/passwd").is_err());
        assert!(validate_web_url("https://user:pass@web.whatsapp.com").is_err());
    }

    #[test]
    fn profile_dir_creation_sets_0700_permissions() {
        let tmp = tempfile::tempdir().unwrap();
        let profile = tmp.path().join("browser-profiles").join("whatsapp");
        ensure_profile_dir_0700(&profile).unwrap();
        assert!(profile.is_dir());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&profile).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700);
            let parent_mode = fs::metadata(profile.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(parent_mode, 0o700);
        }
    }

    #[test]
    fn sanitize_identifier_guarantees_valid_proto_identifiers() {
        let ctrl = sanitize_identifier("abc\n\r\t123", "wa");
        assert!(emo_proto::validate_identifier("id", &ctrl).is_ok());
        assert_eq!(ctrl, "abc123");

        let empty = sanitize_identifier("   \n ", "wa");
        assert!(emo_proto::validate_identifier("id", &empty).is_ok());
        assert!(empty.starts_with("wa:"));

        let huge = "x".repeat(1000);
        let bounded = sanitize_identifier(&huge, "wa");
        assert!(emo_proto::validate_identifier("id", &bounded).is_ok());
        assert!(bounded.len() <= emo_proto::MAX_IDENTIFIER_BYTES);
    }

    #[test]
    fn auto_launch_flag_defaults_true_and_parses_overrides() {
        assert!(parse_bool_flag("", true).unwrap());
        assert!(parse_bool_flag("true", false).unwrap());
        assert!(parse_bool_flag("1", false).unwrap());
        assert!(parse_bool_flag("YES", false).unwrap());
        assert!(!parse_bool_flag("false", true).unwrap());
        assert!(!parse_bool_flag("0", true).unwrap());
        assert!(!parse_bool_flag("off", true).unwrap());
        assert!(parse_bool_flag("maybe", true).is_err());

        let cfg_default = WhatsAppWebConfig::from_env_and_params(&serde_json::json!({})).unwrap();
        assert_eq!(
            cfg_default.auto_launch_wait,
            Duration::from_millis(DEFAULT_AUTO_LAUNCH_WAIT_MS)
        );

        let cfg_disabled = WhatsAppWebConfig::from_env_and_params(&serde_json::json!({
            "auto_launch": false,
            "auto_launch_wait_ms": 2500
        }))
        .unwrap();
        assert!(!cfg_disabled.auto_launch);
        assert_eq!(cfg_disabled.auto_launch_wait, Duration::from_millis(2500));
    }
}
