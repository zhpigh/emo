use std::{
    collections::BTreeSet,
    fmt,
    net::{IpAddr, Ipv6Addr},
    time::Duration,
};

use emo_core::{EmoError, EmoResult, config::parse_config_bool};
use zeroize::Zeroizing;

pub const ENV_ACCESS_TOKEN: &str = "EMO_MATRIX_ACCESS_TOKEN";
pub const ENV_HOMESERVER: &str = "EMO_MATRIX_HOMESERVER";
pub const ENV_ROOMS: &str = "EMO_MATRIX_ROOMS";
pub const ENV_SEND_ENABLED: &str = "EMO_MATRIX_SEND_ENABLED";
pub const ENV_SEND_ROOMS: &str = "EMO_MATRIX_SEND_ROOMS";
pub const SYNC_TIMEOUT: Duration = Duration::from_secs(30);
pub const MIN_SYNC_TIMEOUT: Duration = Duration::from_secs(1);
pub const MAX_SYNC_TIMEOUT: Duration = Duration::from_secs(30);
pub const MAX_ROOMS: usize = 128;
const MAX_TOKEN_BYTES: usize = 8_192;
const MAX_MATRIX_ID_BYTES: usize = 255;

#[derive(Clone)]
pub struct MatrixConfig {
    access_token: Zeroizing<String>,
    homeserver: reqwest::Url,
    rooms: Vec<String>,
    send_enabled: bool,
    send_rooms: BTreeSet<String>,
}

impl MatrixConfig {
    pub fn new(
        access_token: impl Into<String>,
        homeserver: &str,
        rooms: Vec<String>,
        send_enabled: bool,
        send_rooms: Vec<String>,
    ) -> EmoResult<Self> {
        let send_room_count = send_rooms.len();
        let send_rooms: BTreeSet<_> = send_rooms.into_iter().collect();
        let config = Self {
            access_token: Zeroizing::new(access_token.into()),
            homeserver: validate_homeserver(homeserver)?,
            rooms,
            send_enabled,
            send_rooms,
        };
        if config.send_rooms.len() != send_room_count {
            return Err(EmoError::Channel(format!(
                "{ENV_SEND_ROOMS} must contain unique Matrix room IDs"
            )));
        }
        config.validate()?;
        Ok(config)
    }

    pub fn access_token(&self) -> &str {
        &self.access_token
    }

    pub fn homeserver(&self) -> &reqwest::Url {
        &self.homeserver
    }

    pub fn rooms(&self) -> &[String] {
        &self.rooms
    }

    pub fn can_send(&self, room_id: &str) -> bool {
        self.send_enabled && self.send_rooms.contains(room_id)
    }

    pub fn send_enabled(&self) -> bool {
        self.send_enabled
    }

    pub fn send_rooms(&self) -> &BTreeSet<String> {
        &self.send_rooms
    }

    pub fn validate(&self) -> EmoResult<()> {
        if self.access_token.is_empty()
            || self.access_token.len() > MAX_TOKEN_BYTES
            || self
                .access_token
                .chars()
                .any(|character| character.is_control() || character.is_whitespace())
        {
            return Err(EmoError::Channel(format!(
                "{ENV_ACCESS_TOKEN} must contain a bounded access token"
            )));
        }
        validate_homeserver(self.homeserver.as_str())?;
        if self.rooms.is_empty() || self.rooms.len() > MAX_ROOMS {
            return Err(EmoError::Channel(format!(
                "{ENV_ROOMS} must list 1..={MAX_ROOMS} rooms"
            )));
        }
        if self.rooms.iter().any(|room| !valid_room_id(room))
            || self.rooms.iter().collect::<BTreeSet<_>>().len() != self.rooms.len()
        {
            return Err(EmoError::Channel(format!(
                "{ENV_ROOMS} contains an invalid or duplicate Matrix room ID"
            )));
        }
        if self.send_rooms.len() > MAX_ROOMS
            || self.send_rooms.iter().any(|room| !valid_room_id(room))
        {
            return Err(EmoError::Channel(format!(
                "{ENV_SEND_ROOMS} must contain up to {MAX_ROOMS} unique Matrix room IDs"
            )));
        }
        if self.send_enabled && self.send_rooms.is_empty() {
            return Err(EmoError::Channel(format!(
                "{ENV_SEND_ROOMS} must be non-empty when {ENV_SEND_ENABLED} is true"
            )));
        }
        if self
            .send_rooms
            .iter()
            .any(|room| !self.rooms.iter().any(|allowed| allowed == room))
        {
            return Err(EmoError::Channel(format!(
                "{ENV_SEND_ROOMS} must be a subset of {ENV_ROOMS}"
            )));
        }
        Ok(())
    }

    /// Reads environment variable names and values only; does not contact the homeserver.
    pub fn from_env() -> EmoResult<Option<Self>> {
        let token = std::env::var(ENV_ACCESS_TOKEN);
        let homeserver = std::env::var(ENV_HOMESERVER);
        let token = match token {
            Ok(token) => token,
            Err(std::env::VarError::NotPresent)
                if std::env::var_os(ENV_HOMESERVER).is_none()
                    && std::env::var_os(ENV_ROOMS).is_none()
                    && std::env::var_os(ENV_SEND_ENABLED).is_none()
                    && std::env::var_os(ENV_SEND_ROOMS).is_none() =>
            {
                return Ok(None);
            }
            Err(_) => {
                return Err(EmoError::Channel(format!("{ENV_ACCESS_TOKEN} is required")));
            }
        };
        let homeserver = homeserver.map_err(|_| {
            EmoError::Channel(format!(
                "{ENV_HOMESERVER} is required when Matrix is configured"
            ))
        })?;
        let rooms = parse_room_list(
            std::env::var(ENV_ROOMS)
                .map_err(|_| {
                    EmoError::Channel(format!("{ENV_ROOMS} is required when Matrix is configured"))
                })?
                .as_str(),
            ENV_ROOMS,
        )?;
        let send_enabled = match std::env::var(ENV_SEND_ENABLED) {
            Err(std::env::VarError::NotPresent) => false,
            Ok(value) => parse_config_bool(&value).ok_or_else(|| {
                EmoError::Channel(format!("{ENV_SEND_ENABLED} must be 0/1/true/false"))
            })?,
            Err(_) => {
                return Err(EmoError::Channel(format!(
                    "{ENV_SEND_ENABLED} must be valid UTF-8"
                )));
            }
        };
        let send_rooms = match std::env::var(ENV_SEND_ROOMS) {
            Ok(value) => parse_room_list(&value, ENV_SEND_ROOMS)?,
            Err(std::env::VarError::NotPresent) => Vec::new(),
            Err(_) => {
                return Err(EmoError::Channel(format!(
                    "{ENV_SEND_ROOMS} must be valid UTF-8"
                )));
            }
        };
        Self::new(token, &homeserver, rooms, send_enabled, send_rooms).map(Some)
    }
}

impl fmt::Debug for MatrixConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MatrixConfig")
            .field("access_token", &"<redacted>")
            .field("homeserver", &self.homeserver)
            .field("rooms", &self.rooms)
            .field("send_enabled", &self.send_enabled)
            .field("send_rooms", &self.send_rooms)
            .finish()
    }
}

pub fn validate_homeserver(value: &str) -> EmoResult<reqwest::Url> {
    let invalid = || {
        EmoError::Channel(format!(
            "{ENV_HOMESERVER} must be an HTTPS homeserver base URL"
        ))
    };
    let mut url = reqwest::Url::parse(value).map_err(|_| invalid())?;
    if url.scheme() != "https"
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.port() == Some(0)
        || !matches!(url.path(), "/" | "")
    {
        return Err(invalid());
    }
    url.set_path("");
    Ok(url)
}

pub fn parse_room_list(value: &str, name: &str) -> EmoResult<Vec<String>> {
    let rooms: Vec<_> = value.split(',').map(str::trim).map(str::to_owned).collect();
    if rooms.is_empty()
        || rooms.len() > MAX_ROOMS
        || rooms.iter().any(|room| !valid_room_id(room))
        || rooms.iter().collect::<BTreeSet<_>>().len() != rooms.len()
    {
        return Err(EmoError::Channel(format!(
            "{name} must contain up to {MAX_ROOMS} unique Matrix room IDs"
        )));
    }
    Ok(rooms)
}

pub fn valid_room_id(value: &str) -> bool {
    if value.len() > MAX_MATRIX_ID_BYTES {
        return false;
    }
    let Some(rest) = value.strip_prefix('!') else {
        return false;
    };
    if !valid_opaque_id(rest) {
        return false;
    }
    match rest.split_once(':') {
        Some((local, server)) => {
            !local.is_empty() && !local.contains(':') && valid_server_name(server)
        }
        None => !rest.is_empty(),
    }
}

fn valid_user_id(value: &str) -> bool {
    if value.len() > MAX_MATRIX_ID_BYTES {
        return false;
    }
    let Some(rest) = value.strip_prefix('@') else {
        return false;
    };
    let Some((local, server)) = rest.split_once(':') else {
        return false;
    };
    valid_user_localpart(local) && valid_server_name(server)
}

fn valid_user_localpart(value: &str) -> bool {
    // Historical Matrix IDs may contain any Unicode scalar except colon and
    // NUL. Keep comparisons case-sensitive; this validator is not a normalizer.
    // New IDs are normally created with lowercase ASCII localparts.
    !value.is_empty()
        && value
            .chars()
            .all(|character| character != ':' && character != '\0')
}

fn valid_opaque_id(value: &str) -> bool {
    !value.chars().any(|character| character.is_control())
}

fn valid_server_name(value: &str) -> bool {
    if value.is_empty() || value.len() > MAX_MATRIX_ID_BYTES || !value.is_ascii() {
        return false;
    }
    let Some((host, port)) = split_server_name(value) else {
        return false;
    };
    if port == Some(0) {
        return false;
    }
    if host.parse::<IpAddr>().is_ok() {
        return true;
    }
    valid_dns_name(host)
}

fn split_server_name(value: &str) -> Option<(&str, Option<u16>)> {
    if let Some(rest) = value.strip_prefix('[') {
        let (host, suffix) = rest.split_once(']')?;
        if host.parse::<Ipv6Addr>().is_err() {
            return None;
        }
        let port = match suffix {
            "" => None,
            _ => Some(parse_port(suffix.strip_prefix(':')?)?),
        };
        return Some((host, port));
    }
    match value.split_once(':') {
        None => Some((value, None)),
        Some((host, port)) if !host.contains(':') => Some((host, Some(parse_port(port)?))),
        Some(_) => None,
    }
}

fn parse_port(value: &str) -> Option<u16> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    value.parse::<u16>().ok().filter(|port| *port != 0)
}

fn valid_dns_name(value: &str) -> bool {
    if value.is_empty() || value.len() > 253 || value.ends_with('.') {
        return false;
    }
    value.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    })
}

pub(crate) fn valid_event_id(value: &str) -> bool {
    value.len() <= MAX_MATRIX_ID_BYTES
        && value
            .strip_prefix('$')
            .is_some_and(|id| !id.is_empty() && valid_opaque_id(id))
}

pub(crate) fn valid_user_id_for_sync(value: &str) -> bool {
    valid_user_id(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_https_base_urls_and_rejects_ambiguous_or_insecure_values() {
        assert_eq!(
            validate_homeserver("https://matrix.example.org/")
                .unwrap()
                .as_str(),
            "https://matrix.example.org/"
        );
        assert!(validate_homeserver("https://matrix.example.org:8448").is_ok());
        for invalid in [
            "http://matrix.example.org",
            "https://user:pass@matrix.example.org",
            "https://matrix.example.org/_matrix",
            "https://matrix.example.org?token=x",
            "https://matrix.example.org#fragment",
            "https://matrix.example.org:0",
            "not a URL",
        ] {
            assert!(validate_homeserver(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn validates_room_user_and_event_references() {
        for room in [
            "!abc:matrix.example.org",
            "!abc:localhost:8448",
            "!abc:[::1]:8448",
            "!domainless-opaque",
        ] {
            assert!(valid_room_id(room), "{room}");
        }
        for room in [
            "abc:example.org",
            "!:example.org",
            "!abc:example.org/path",
            "!abc:example.org?x",
            "!abc:example.org:0",
        ] {
            assert!(!valid_room_id(room), "{room}");
        }
        assert!(valid_user_id_for_sync("@bot:matrix.example.org"));
        assert!(valid_user_id_for_sync(
            "@bot.name_1=2-3/4+5:matrix.example.org"
        ));
        assert!(valid_user_id_for_sync("@Bot:matrix.example.org"));
        assert!(valid_user_id_for_sync("@café:matrix.example.org"));
        assert!(!valid_user_id_for_sync("@bad:localpart:matrix.example.org"));
        assert!(!valid_user_id_for_sync("@bad\0local:matrix.example.org"));
        assert!(valid_event_id("$event_123:matrix.example.org"));
        assert!(valid_event_id("$opaque/with:punctuation"));
        assert!(!valid_event_id("$"));
        assert!(!valid_event_id("$bad\nreference"));
    }

    #[test]
    fn matrix_identifiers_are_byte_bounded() {
        assert!(valid_event_id(&format!("${}", "x".repeat(254))));
        assert!(!valid_event_id(&format!("${}", "x".repeat(255))));
        assert!(valid_room_id(&format!("!{}", "x".repeat(254))));
        assert!(!valid_room_id(&format!("!{}", "x".repeat(255))));
    }

    #[test]
    fn room_lists_reject_empty_duplicate_and_invalid_values() {
        assert_eq!(
            parse_room_list("!a:example.org, !b:example.org", ENV_ROOMS)
                .unwrap()
                .len(),
            2
        );
        for invalid in [
            "",
            "!a:example.org,!a:example.org",
            "!a:example.org,not-a-room",
        ] {
            assert!(parse_room_list(invalid, ENV_ROOMS).is_err());
        }
    }

    #[test]
    fn send_requires_a_nonempty_subset_of_receive_rooms() {
        assert!(
            MatrixConfig::new(
                "token",
                "https://matrix.example.org",
                vec!["!a:example.org".into()],
                false,
                vec![]
            )
            .is_ok()
        );
        assert!(
            MatrixConfig::new(
                "token",
                "https://matrix.example.org",
                vec!["!a:example.org".into()],
                true,
                vec![]
            )
            .is_err()
        );
        assert!(
            MatrixConfig::new(
                "token",
                "https://matrix.example.org",
                vec!["!a:example.org".into()],
                true,
                vec!["!b:example.org".into()]
            )
            .is_err()
        );
        assert!(
            MatrixConfig::new(
                "token",
                "https://matrix.example.org",
                vec!["!a:example.org".into()],
                true,
                vec!["!a:example.org".into(), "!a:example.org".into()]
            )
            .is_err()
        );
        assert!(
            MatrixConfig::new(
                "token",
                "https://matrix.example.org",
                vec!["!a:example.org".into()],
                true,
                vec!["!a:example.org".into()]
            )
            .unwrap()
            .can_send("!a:example.org")
        );
    }

    #[test]
    fn config_debug_redacts_access_token() {
        let config = MatrixConfig::new(
            "s3cr3t-token",
            "https://matrix.example.org",
            vec!["!a:example.org".into()],
            false,
            vec![],
        )
        .unwrap();
        assert!(!format!("{config:?}").contains("s3cr3t-token"));
    }
}
