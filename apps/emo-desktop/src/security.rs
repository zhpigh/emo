//! Fail-closed origin validation and external link handling for the WebView.
//!
//! Security invariants:
//! - The privileged desktop WebView may ONLY navigate within the exact
//!   `http://127.0.0.1:<port>` origin bound by `emo ui` (or `--url`).
//! - Arbitrary external `https://` links are never loaded inside the WebView;
//!   they are opened in the OS default browser after strict validation.
//! - Dangerous or unexpected schemes (`file://`, `javascript:`, `data:`,
//!   `blob:`, non-loopback `http://`, other loopback ports, userinfo spoofs)
//!   are strictly blocked.

use std::process::{Command, Stdio};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AllowedOrigin {
    pub port: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NavigationDecision {
    AllowInWebView,
    OpenExternalBrowser,
    Block,
}

/// Strictly parse an `http://127.0.0.1:<port>...` URL and return its allowed origin.
pub fn parse_loopback_origin(url: &str) -> Result<AllowedOrigin, String> {
    if url.is_empty() || url.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err("URL must not be empty or contain whitespace/control characters".to_string());
    }

    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| "URL must use the `http://` loopback scheme".to_string())?;

    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];

    if authority.contains('@') || authority.contains('\\') {
        return Err("URL authority must not contain userinfo or backslashes".to_string());
    }

    let port_str = authority
        .strip_prefix("127.0.0.1:")
        .ok_or_else(|| "URL host must be strictly `127.0.0.1:<port>`".to_string())?;

    if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("invalid loopback port `{port_str}`"));
    }

    let port: u16 = port_str
        .parse()
        .map_err(|_| format!("port out of range: `{port_str}`"))?;
    if port == 0 {
        return Err("loopback port must be non-zero".to_string());
    }

    Ok(AllowedOrigin { port })
}

/// Decide whether a WebView navigation request is allowed, routed to the
/// external system browser, or blocked fail-closed.
pub fn classify_navigation(url: &str, allowed: &AllowedOrigin) -> NavigationDecision {
    if let Ok(origin) = parse_loopback_origin(url) {
        if origin.port == allowed.port {
            return NavigationDecision::AllowInWebView;
        }
        return NavigationDecision::Block;
    }

    if is_safe_external_https_url(url) {
        return NavigationDecision::OpenExternalBrowser;
    }

    NavigationDecision::Block
}

/// Validate that `url` is a clean `https://` URL safe to hand off to the OS
/// default browser.
pub fn is_safe_external_https_url(url: &str) -> bool {
    if url.len() > 4096 || url.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return false;
    }

    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };

    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty()
        || authority.contains('@')
        || authority.contains('\\')
        || authority.starts_with('.')
        || authority.ends_with('.')
    {
        return false;
    }

    let host = match authority.split_once(':') {
        Some((h, port)) => {
            if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
                return false;
            }
            if port.parse::<u16>().ok().filter(|&p| p > 0).is_none() {
                return false;
            }
            h
        }
        None => authority,
    };

    !host.is_empty()
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
}

/// Open a validated external `https://` URL in the system default browser.
pub fn open_external_url(url: &str) {
    if !is_safe_external_https_url(url) {
        return;
    }

    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut c = Command::new("/usr/bin/open");
        c.arg(url);
        c
    };

    #[cfg(target_os = "windows")]
    let mut cmd = {
        let mut c = Command::new("cmd");
        c.args(["/C", "start", "", url]);
        c
    };

    #[cfg(all(unix, not(target_os = "macos")))]
    let mut cmd = {
        let mut c = Command::new("xdg-open");
        c.arg(url);
        c
    };

    let _ = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valid_loopback_urls() {
        let origin = parse_loopback_origin("http://127.0.0.1:51234/?token=deadbeef")
            .expect("valid loopback");
        assert_eq!(origin, AllowedOrigin { port: 51234 });

        let origin2 = parse_loopback_origin("http://127.0.0.1:8080").expect("valid bare");
        assert_eq!(origin2, AllowedOrigin { port: 8080 });
    }

    #[test]
    fn rejects_non_loopback_or_spoofed_origins() {
        let bad_urls = [
            "",
            "https://127.0.0.1:8080/",
            "http://localhost:8080/",
            "http://0.0.0.0:8080/",
            "http://127.0.0.1:0/",
            "http://127.0.0.1:99999/",
            "http://127.0.0.1/",
            "http://127.0.0.1:8080@evil.example/",
            "http://127.0.0.1.evil.example:8080/",
            "http://127.0.0.1:8080\\@evil.example/",
            "http://127.0.0.1:8080/\r\nInjected: 1",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "data:text/html,<h1>hi</h1>",
        ];
        for bad in bad_urls {
            assert!(
                parse_loopback_origin(bad).is_err(),
                "expected `{bad}` to be rejected"
            );
        }
    }

    #[test]
    fn navigation_guard_allows_only_exact_origin_and_routes_https_externally() {
        let allowed = AllowedOrigin { port: 54321 };

        assert_eq!(
            classify_navigation("http://127.0.0.1:54321/?token=abc", &allowed),
            NavigationDecision::AllowInWebView
        );
        assert_eq!(
            classify_navigation("http://127.0.0.1:54321/index.html#chats", &allowed),
            NavigationDecision::AllowInWebView
        );

        // Different loopback port must be blocked fail-closed.
        assert_eq!(
            classify_navigation("http://127.0.0.1:54322/?token=abc", &allowed),
            NavigationDecision::Block
        );

        // External HTTPS links open in system browser instead of the privileged WebView.
        assert_eq!(
            classify_navigation("https://github.com/zhpigh/emo", &allowed),
            NavigationDecision::OpenExternalBrowser
        );

        // Plain HTTP external, file, javascript, data, about, spoofed HTTPS are blocked.
        for blocked in [
            "http://example.com/",
            "file:///Users/test/secret.txt",
            "javascript:void(0)",
            "data:text/html,hello",
            "about:blank",
            "https://user@evil.example/",
            "https://evil.example/path with space",
            "https://evil.example/\nfoo",
        ] {
            assert_eq!(
                classify_navigation(blocked, &allowed),
                NavigationDecision::Block,
                "expected `{blocked}` to be blocked"
            );
        }
    }
}
