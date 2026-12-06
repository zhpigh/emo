use std::fmt;
use std::path::PathBuf;
use zeroize::Zeroizing;

use emo_core::{EmoError, EmoResult};

pub const ENV_SERVICE_ACCOUNT_FILE: &str = "EMO_GOOGLE_CHAT_SERVICE_ACCOUNT_FILE";
pub const ENV_SPACES: &str = "EMO_GOOGLE_CHAT_SPACES";
pub const ENV_POLL_INTERVAL_MS: &str = "EMO_GOOGLE_CHAT_POLL_INTERVAL_MS";
pub const DEFAULT_POLL_INTERVAL_MS: u64 = 5_000;
pub const MIN_POLL_INTERVAL_MS: u64 = 1_000;
pub const MAX_POLL_INTERVAL_MS: u64 = 60_000;
pub const MAX_SPACES: usize = 64;

#[derive(Clone)]
pub struct GoogleChatConfig {
    key_file: PathBuf,
    spaces: Vec<String>,
    poll_interval_ms: u64,
}

impl GoogleChatConfig {
    pub fn new(key_file: impl Into<PathBuf>, spaces: Vec<String>, poll_interval_ms: u64) -> Self {
        Self {
            key_file: key_file.into(),
            spaces,
            poll_interval_ms,
        }
    }

    pub fn key_file(&self) -> &PathBuf {
        &self.key_file
    }
    pub fn spaces(&self) -> &[String] {
        &self.spaces
    }
    pub fn poll_interval(&self) -> std::time::Duration {
        std::time::Duration::from_millis(self.poll_interval_ms)
    }

    pub fn validate(&self) -> EmoResult<()> {
        if self.key_file.as_os_str().is_empty() {
            return Err(EmoError::Channel(format!(
                "{ENV_SERVICE_ACCOUNT_FILE} must not be empty"
            )));
        }
        if self.spaces.len() > MAX_SPACES {
            return Err(EmoError::Channel(format!(
                "{ENV_SPACES} supports at most {MAX_SPACES} spaces"
            )));
        }
        for space in &self.spaces {
            if normalize_space(space)? != *space {
                return Err(EmoError::Channel(format!(
                    "{ENV_SPACES} entries must use canonical spaces/{{id}} names"
                )));
            }
        }
        if !(MIN_POLL_INTERVAL_MS..=MAX_POLL_INTERVAL_MS).contains(&self.poll_interval_ms) {
            return Err(EmoError::Channel(format!(
                "{ENV_POLL_INTERVAL_MS} must be between {MIN_POLL_INTERVAL_MS} and {MAX_POLL_INTERVAL_MS}"
            )));
        }
        Ok(())
    }

    /// Read only environment variable names; no network access is performed.
    pub fn from_env() -> EmoResult<Option<Self>> {
        let key_file = match std::env::var_os(ENV_SERVICE_ACCOUNT_FILE) {
            None if std::env::var_os(ENV_SPACES).is_some()
                || std::env::var_os(ENV_POLL_INTERVAL_MS).is_some() =>
            {
                return Err(EmoError::Channel(format!(
                    "{ENV_SERVICE_ACCOUNT_FILE} is required when Google Chat options are set"
                )));
            }
            None => return Ok(None),
            Some(value) if value.is_empty() => {
                return Err(EmoError::Channel(format!(
                    "{ENV_SERVICE_ACCOUNT_FILE} must not be empty"
                )));
            }
            Some(value) => PathBuf::from(value),
        };
        let spaces =
            match std::env::var_os(ENV_SPACES) {
                None => Vec::new(),
                Some(value) => parse_spaces(value.to_str().ok_or_else(|| {
                    EmoError::Channel(format!("{ENV_SPACES} must be valid UTF-8"))
                })?)?,
            };
        let poll_interval_ms = match std::env::var_os(ENV_POLL_INTERVAL_MS) {
            None => DEFAULT_POLL_INTERVAL_MS,
            Some(value) => value
                .to_str()
                .ok_or_else(|| {
                    EmoError::Channel(format!("{ENV_POLL_INTERVAL_MS} must be valid UTF-8"))
                })?
                .parse::<u64>()
                .map_err(|_| {
                    EmoError::Channel(format!("{ENV_POLL_INTERVAL_MS} must be an integer"))
                })?,
        };
        let config = Self::new(key_file, spaces, poll_interval_ms);
        config.validate()?;
        Ok(Some(config))
    }
}

impl fmt::Debug for GoogleChatConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GoogleChatConfig")
            .field("key_file", &"<owner-managed path>")
            .field("spaces", &self.spaces)
            .field("poll_interval_ms", &self.poll_interval_ms)
            .finish()
    }
}

pub fn parse_spaces(value: &str) -> EmoResult<Vec<String>> {
    let value = value.trim();
    if value.is_empty() {
        return Ok(Vec::new());
    }
    let spaces = value
        .split(',')
        .map(str::trim)
        .map(|space| {
            if space.is_empty() {
                Err(EmoError::Channel(format!(
                    "{ENV_SPACES} contains an empty space entry"
                )))
            } else {
                normalize_space(space)
            }
        })
        .collect::<EmoResult<Vec<_>>>()?;
    if spaces.len() > MAX_SPACES {
        return Err(EmoError::Channel(format!(
            "{ENV_SPACES} supports at most {MAX_SPACES} spaces"
        )));
    }
    Ok(spaces)
}

/// Normalize a Google Chat space resource name. Only a single spaces/{id}
/// resource is accepted; nested user/DM resource names must be supplied as
/// explicit space IDs after resolving them through the official API.
pub fn normalize_space(value: &str) -> EmoResult<String> {
    let id = value.strip_prefix("spaces/").unwrap_or(value);
    if id.is_empty()
        || id.len() > 128
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(EmoError::InvalidInput(
            "Google Chat space must be a bounded spaces/{id} resource".into(),
        ));
    }
    Ok(format!("spaces/{id}"))
}

pub(crate) fn read_secret_file(path: &std::path::Path) -> EmoResult<Zeroizing<Vec<u8>>> {
    use std::io::Read;

    const MAX_BYTES: u64 = 64 * 1024;
    let unavailable =
        |_| EmoError::Channel("Google Chat service-account file is unavailable".into());
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
    }
    let file = options.open(path).map_err(unavailable)?;
    let metadata = file.metadata().map_err(unavailable)?;
    if !metadata.is_file() || metadata.len() == 0 || metadata.len() > MAX_BYTES {
        return Err(EmoError::Channel(
            "Google Chat service-account file has invalid size".into(),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.mode() & 0o077 != 0 {
            return Err(EmoError::Channel(
                "Google Chat service-account file permissions must be 0600 or stricter".into(),
            ));
        }
    }
    let mut bytes = Zeroizing::new(Vec::new());
    file.take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(unavailable)?;
    if bytes.is_empty() || bytes.len() as u64 > MAX_BYTES {
        return Err(EmoError::Channel(
            "Google Chat service-account file has invalid size".into(),
        ));
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_only_single_space_resource_names() {
        assert_eq!(normalize_space("spaces/AAA_123").unwrap(), "spaces/AAA_123");
        assert_eq!(normalize_space("AAA-123").unwrap(), "spaces/AAA-123");
        for invalid in [
            "",
            "spaces/",
            "spaces/AAA/messages/x",
            "spaces/AAA?x=1",
            "../escape",
        ] {
            assert!(normalize_space(invalid).is_err(), "{invalid:?}");
        }
    }

    #[test]
    fn parses_bounded_explicit_space_list() {
        assert_eq!(
            parse_spaces("AAA, spaces/BBB").unwrap(),
            ["spaces/AAA", "spaces/BBB"]
        );
        assert!(parse_spaces("AAA,spaces/invalid/path").is_err());
    }

    #[test]
    fn debug_does_not_include_key_path() {
        let config =
            GoogleChatConfig::new("/secret/path/key.json", vec![], DEFAULT_POLL_INTERVAL_MS);
        assert!(!format!("{config:?}").contains("/secret/path"));
    }
}
