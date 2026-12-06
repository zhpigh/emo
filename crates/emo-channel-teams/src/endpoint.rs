use std::fmt;

use emo_core::{EmoError, EmoResult};
use reqwest::Url;

/// The ACS response contains a short-lived HTTPS SignalR hub URL. Never render
/// its query: it contains service-routing data for this connection.
pub(crate) struct SignalREndpoint(Url);

impl fmt::Debug for SignalREndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SignalREndpoint(<redacted>)")
    }
}

impl SignalREndpoint {
    pub(crate) fn parse(value: &str) -> EmoResult<Self> {
        let error = || EmoError::Channel("Teams ACS returned an invalid SignalR URL".into());
        let (authority, path) = raw_https_parts(value).ok_or_else(error)?;
        let url = Url::parse(value).map_err(|_| error())?;
        let host_ok = url.host_str().is_some_and(|host| {
            host.strip_suffix(".service.signalr.net")
                .is_some_and(|label| {
                    !label.is_empty()
                        && label
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                })
        });
        let mut hubs = url
            .query_pairs()
            .filter(|(key, _)| key.eq_ignore_ascii_case("hub"));
        let hub_ok = hubs
            .next()
            .is_some_and(|(key, value)| key == "hub" && value == "bothub")
            && hubs.next().is_none();
        if !host_ok
            || url.port_or_known_default() != Some(443)
            || authority.contains('@')
            || path.split('?').next() != Some("/client/")
            || url.fragment().is_some()
            || url.query_pairs().any(|(key, _)| {
                matches!(
                    key.to_ascii_lowercase().as_str(),
                    "access_token" | "id" | "negotiateversion"
                )
            })
            || !hub_ok
        {
            return Err(error());
        }
        Ok(Self(url))
    }

    pub(crate) fn url(&self) -> &Url {
        &self.0
    }
}

fn raw_https_parts(value: &str) -> Option<(&str, &str)> {
    if value.len() > 2048 || !value.bytes().all(|b| b.is_ascii_graphic() && b != b'\\') {
        return None;
    }
    let rest = value.strip_prefix("https://")?;
    let index = rest.find('/')?;
    Some(rest.split_at(index))
}

fn is_approved_service_prefix(segment: Option<&str>) -> bool {
    matches!(
        segment,
        Some("amer" | "emea" | "apac" | "teams" | "amer-client-ss.msg")
    )
}

/// Only send credentials to the exact documented public Teams connector host.
/// Inspect the raw path before `Url` can normalize dot segments or escapes.
pub fn validate_service_url(value: &str) -> EmoResult<Url> {
    let error = || {
        EmoError::InvalidInput(
            "Teams serviceUrl is not an allowed official connector endpoint".into(),
        )
    };
    let (authority, path) = raw_https_parts(value).ok_or_else(error)?;
    if !matches!(
        authority,
        "smba.trafficmanager.net" | "smba.trafficmanager.net:443"
    ) {
        return Err(error());
    }
    let segments = path
        .strip_suffix('/')
        .unwrap_or(path)
        .strip_prefix('/')
        .ok_or_else(error)?;
    let mut segments = segments.split('/');
    if !is_approved_service_prefix(segments.next())
        || segments.any(|segment| {
            segment.is_empty()
                || !segment
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        })
    {
        return Err(error());
    }
    Url::parse(value).map_err(|_| error())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signalr_url_must_be_official_and_redacted() {
        let endpoint = SignalREndpoint::parse(
            "https://example.service.signalr.net/client/?hub=bothub&asrs.op=private-routing-data",
        )
        .unwrap();
        assert!(!format!("{endpoint:?}").contains("private-routing-data"));
        for url in [
            "https://other.example/client/?hub=bothub",
            "https://example.service.signalr.net:8443/client/?hub=bothub",
            "https://example.service.signalr.net/client/?hub=bothub&%61ccess_token=placeholder",
            "https://example.service.signalr.net/client/other?hub=bothub",
            "https://example.service.signalr.net/client/?hub=bothub&hub=other",
            "https://example.service.signalr.net/client/",
        ] {
            assert!(SignalREndpoint::parse(url).is_err());
        }
    }

    #[test]
    fn restricts_connector_to_approved_host_and_safe_path() {
        for url in [
            "https://smba.trafficmanager.net/amer/",
            "https://smba.trafficmanager.net:443/teams/",
            "https://smba.trafficmanager.net/emea/example-id/",
            "https://smba.trafficmanager.net/amer-client-ss.msg/",
        ] {
            assert!(validate_service_url(url).is_ok());
        }
        for url in [
            "http://smba.trafficmanager.net/amer/",
            "https://smba.trafficmanager.net.evil.example/amer/",
            "https://user@smba.trafficmanager.net/amer/",
            "https://smba.trafficmanager.net:8443/amer/",
            "https://smba.trafficmanager.net/amer/?foo=bar",
            "https://smba.trafficmanager.net/amer/#fragment",
            "https://smba.trafficmanager.net/amer/../teams/",
            "https://smba.trafficmanager.net/amer/%2e%2e/teams/",
            "https://smba.trafficmanager.net/amer//",
            "https://smba.trafficmanager.net/other/",
            "https://smba.trafficmanager.net/amer-client-ss.msg.evil/",
        ] {
            assert!(validate_service_url(url).is_err());
        }
    }
}
