//! Offline request skeleton for the official Matrix Client-Server API.
//!
//! There is intentionally no HTTP executor or credential reader in the pilot.

use url::Url;

pub const HOMESERVER_ENV: &str = "EMO_MATRIX_PILOT_HOMESERVER";

pub struct MatrixConfig {
    homeserver: Url,
}

impl MatrixConfig {
    /// Accept only an HTTPS origin, not credentials, paths, or query strings.
    pub fn parse(value: &str) -> Option<Self> {
        let homeserver = Url::parse(value).ok()?;
        if homeserver.scheme() != "https"
            || homeserver.host_str().is_none()
            || !homeserver.username().is_empty()
            || homeserver.password().is_some()
            || homeserver.port() == Some(0)
            || homeserver.path() != "/"
            || homeserver.query().is_some()
            || homeserver.fragment().is_some()
        {
            return None;
        }
        Some(Self { homeserver })
    }
}

/// Method and URL only: this object cannot make an HTTP request.
pub struct MatrixEndpoint {
    pub method: &'static str,
    pub url: Url,
}

pub struct MatrixClient(MatrixConfig);

impl MatrixClient {
    pub fn new(config: MatrixConfig) -> Self {
        Self(config)
    }

    /// GET /_matrix/client/v3/sync. No query, filter or cursor is sent by the pilot.
    pub fn sync_endpoint(&self) -> MatrixEndpoint {
        self.endpoint("GET", &["sync"])
    }

    /// PUT /_matrix/client/v3/rooms/{roomId}/send/m.room.message/{txnId}.
    /// This builds a URL, not an approval to send. It accepts no message or token.
    pub fn text_endpoint(&self, room: &str, transaction: &str) -> Option<MatrixEndpoint> {
        if room.len() > 255
            || room.strip_prefix('!').is_none_or(str::is_empty)
            || !room.bytes().all(|byte| byte.is_ascii_graphic())
            || transaction.is_empty()
            || transaction.len() > 64
            || !transaction
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            return None;
        }
        Some(self.endpoint(
            "PUT",
            &["rooms", room, "send", "m.room.message", transaction],
        ))
    }

    fn endpoint(&self, method: &'static str, suffix: &[&str]) -> MatrixEndpoint {
        let mut url = self.0.homeserver.clone();
        url.path_segments_mut()
            .expect("HTTPS origin is a hierarchical URL")
            .extend(["_matrix", "client", "v3"])
            .extend(suffix.iter().copied());
        MatrixEndpoint { method, url }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn homeserver_must_be_an_https_origin() {
        for invalid in [
            "http://example.invalid",
            "https://user@example.invalid",
            "https://example.invalid/prefix",
            "https://example.invalid/?query",
            "https://example.invalid/#fragment",
            "https://example.invalid:0",
        ] {
            assert!(MatrixConfig::parse(invalid).is_none());
        }
        assert!(MatrixConfig::parse("https://example.invalid:8448/").is_some());
    }

    #[test]
    fn endpoints_match_matrix_client_server_paths_and_encode_room_as_one_segment() {
        let client = MatrixClient::new(MatrixConfig::parse("https://example.invalid").unwrap());
        let sync = client.sync_endpoint();
        assert_eq!(sync.method, "GET");
        assert_eq!(
            sync.url.as_str(),
            "https://example.invalid/_matrix/client/v3/sync"
        );
        let send = client
            .text_endpoint("!room:example.invalid", "txn-1")
            .unwrap();
        assert_eq!(send.method, "PUT");
        assert_eq!(
            send.url.as_str(),
            "https://example.invalid/_matrix/client/v3/rooms/!room:example.invalid/send/m.room.message/txn-1"
        );
        let escaped = client.text_endpoint("!room/?#%", "txn-1").unwrap();
        assert_eq!(
            escaped.url.path(),
            "/_matrix/client/v3/rooms/!room%2F%3F%23%25/send/m.room.message/txn-1"
        );
        assert!(
            client
                .text_endpoint("#alias:example.invalid", "txn-1")
                .is_none()
        );
        assert!(
            client
                .text_endpoint("!room:example.invalid", "..")
                .is_none()
        );
    }
}
