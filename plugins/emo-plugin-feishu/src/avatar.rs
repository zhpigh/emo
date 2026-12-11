//! Bounded, strictly in-memory LRU avatar thumbnail fetcher for Feishu/Lark.
//!
//! Hard invariants:
//! - Zero disk writes: downloaded bytes live strictly in RAM and are converted directly
//!   to validated `data:image/...;base64,...` URIs (<= 32 KiB).
//! - Bounded cache (max 200 entries), bounded raw download (<= 24 KiB), short timeout (2s).
//! - Fail-closed URL host allowlist: only official Feishu/Lark CDN HTTPS URLs (plus
//!   loopback HTTP exclusively when `allow_loopback` is enabled for hermetic tests).

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use emo_proto::{detect_raster_image_mime, encode_avatar_data_uri};
use futures_util::StreamExt;
use serde_json::Value;
use tokio::sync::{Mutex, Semaphore};
use url::Url;

pub const MAX_AVATAR_CACHE_ENTRIES: usize = 200;
pub const MAX_AVATAR_RAW_BYTES: usize = 24 * 1024;
pub const AVATAR_FETCH_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_CONCURRENT_FETCHES: usize = 6;

const ALLOWED_CDN_SUFFIXES: &[&str] = &[
    ".feishucdn.com",
    ".larksuitecdn.com",
    ".larkoffice.com",
    ".feishu.cn",
    ".larksuite.com",
    ".byteimg.com",
    ".ibytedtos.com",
    ".bytedance.com",
];

/// Extract the smallest crisp avatar thumbnail URL from a Feishu user/chat JSON object.
/// Prefers `avatar_72` / `avatar_thumb` over larger variants to keep payloads tiny.
pub fn extract_avatar_url(val: &Value) -> Option<String> {
    if let Some(s) = val
        .get("avatar_72")
        .or_else(|| val.get("avatar_thumb"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(s.to_owned());
    }
    if let Some(av) = val.get("avatar") {
        if let Some(s) = av.as_str().map(str::trim).filter(|s| !s.is_empty()) {
            return Some(s.to_owned());
        }
        if let Some(obj) = av.as_object() {
            for key in [
                "avatar_72",
                "avatar_thumb",
                "avatar_240",
                "avatar_middle",
                "avatar_url",
            ] {
                if let Some(s) = obj
                    .get(key)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    return Some(s.to_owned());
                }
            }
        }
    }
    val.get("avatar_url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// Fail-closed check ensuring avatar downloads only ever contact official Feishu/Lark
/// HTTPS CDNs (or loopback HTTP strictly when `allow_loopback` is set in tests).
pub fn is_allowed_avatar_url(raw: &str, allow_loopback: bool) -> bool {
    let Ok(parsed) = Url::parse(raw.trim()) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let host_low = host.to_ascii_lowercase();
    if parsed.scheme() == "https" {
        return ALLOWED_CDN_SUFFIXES.iter().any(|suffix| {
            let bare = suffix.trim_start_matches('.');
            host_low == bare || host_low.ends_with(suffix)
        });
    }
    if allow_loopback && parsed.scheme() == "http" {
        return matches!(
            host_low.as_str(),
            "127.0.0.1" | "localhost" | "[::1]" | "::1"
        );
    }
    false
}

#[derive(Default)]
struct LruInner {
    map: HashMap<String, Option<String>>,
    order: VecDeque<String>,
}

impl LruInner {
    fn get(&mut self, key: &str) -> Option<Option<String>> {
        let val = self.map.get(key)?.clone();
        if let Some(pos) = self.order.iter().position(|k| k == key) {
            self.order.remove(pos);
        }
        self.order.push_back(key.to_owned());
        Some(val)
    }

    fn put(&mut self, key: String, val: Option<String>, max_entries: usize) {
        if let Some(pos) = self.order.iter().position(|k| k == &key) {
            self.order.remove(pos);
        }
        self.map.insert(key.clone(), val);
        self.order.push_back(key);
        while self.order.len() > max_entries {
            if let Some(evicted) = self.order.pop_front() {
                self.map.remove(&evicted);
            }
        }
    }
}

pub struct AvatarCache {
    http: reqwest::Client,
    inner: Mutex<LruInner>,
    sem: Arc<Semaphore>,
    max_entries: usize,
    allow_loopback: bool,
}

impl AvatarCache {
    pub fn new(allow_loopback: bool) -> Self {
        let http = reqwest::Client::builder()
            .timeout(AVATAR_FETCH_TIMEOUT)
            .connect_timeout(AVATAR_FETCH_TIMEOUT)
            .redirect(reqwest::redirect::Policy::limited(3))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            http,
            inner: Mutex::new(LruInner::default()),
            sem: Arc::new(Semaphore::new(MAX_CONCURRENT_FETCHES)),
            max_entries: MAX_AVATAR_CACHE_ENTRIES,
            allow_loopback,
        }
    }

    pub async fn fetch_data_uri(&self, raw_url: &str) -> Option<String> {
        let trimmed = raw_url.trim();
        if !is_allowed_avatar_url(trimmed, self.allow_loopback) {
            return None;
        }
        if let Some(cached) = self.inner.lock().await.get(trimmed) {
            return cached;
        }

        let _permit = self.sem.acquire().await.ok()?;
        // Double-check after acquiring semaphore in case a sibling task populated it.
        if let Some(cached) = self.inner.lock().await.get(trimmed) {
            return cached;
        }

        let fetched = self.download_and_encode(trimmed).await;
        self.inner
            .lock()
            .await
            .put(trimmed.to_owned(), fetched.clone(), self.max_entries);
        fetched
    }

    pub async fn fetch_many(&self, urls: Vec<String>) -> HashMap<String, String> {
        let mut unique = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for u in urls {
            let trimmed = u.trim().to_owned();
            if !trimmed.is_empty() && seen.insert(trimmed.clone()) {
                unique.push(trimmed);
            }
        }
        let mut out = HashMap::new();
        let mut futures = futures_util::stream::iter(unique.into_iter().map(|url| async move {
            let uri = self.fetch_data_uri(&url).await;
            (url, uri)
        }))
        .buffer_unordered(MAX_CONCURRENT_FETCHES);

        while let Some((url, maybe_uri)) = futures.next().await {
            if let Some(uri) = maybe_uri {
                out.insert(url, uri);
            }
        }
        out
    }

    async fn download_and_encode(&self, url: &str) -> Option<String> {
        let resp = self.http.get(url).send().await.ok()?;
        if !resp.status().is_success() {
            return None;
        }
        if !is_allowed_avatar_url(resp.url().as_str(), self.allow_loopback) {
            return None;
        }
        if let Some(len) = resp.content_length()
            && len as usize > MAX_AVATAR_RAW_BYTES
        {
            return None;
        }
        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);

        let mut bytes = Vec::with_capacity(4096);
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.ok()?;
            if bytes.len().saturating_add(chunk.len()) > MAX_AVATAR_RAW_BYTES {
                return None;
            }
            bytes.extend_from_slice(&chunk);
        }
        if bytes.is_empty() {
            return None;
        }
        let mime = detect_raster_image_mime(&bytes, content_type.as_deref())?;
        encode_avatar_data_uri(mime, &bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn extracts_avatar_72_first_and_validates_cdn_hosts() {
        let user_obj = json!({
            "avatar": {
                "avatar_72": "https://s3-imfile.feishucdn.com/static-resource/v1/thumb_72",
                "avatar_240": "https://s3-imfile.feishucdn.com/static-resource/v1/thumb_240"
            }
        });
        assert_eq!(
            extract_avatar_url(&user_obj).as_deref(),
            Some("https://s3-imfile.feishucdn.com/static-resource/v1/thumb_72")
        );

        let chat_obj = json!({
            "avatar": "https://s1-imfile.feishucdn.com/static-resource/v1/v3_00abc"
        });
        assert_eq!(
            extract_avatar_url(&chat_obj).as_deref(),
            Some("https://s1-imfile.feishucdn.com/static-resource/v1/v3_00abc")
        );

        assert!(is_allowed_avatar_url(
            "https://s3-imfile.feishucdn.com/a/b",
            false
        ));
        assert!(is_allowed_avatar_url(
            "https://s1-imfile.larksuitecdn.com/a/b",
            false
        ));
        assert!(!is_allowed_avatar_url(
            "https://evil.example.com/a.png",
            false
        ));
        assert!(!is_allowed_avatar_url(
            "http://s3-imfile.feishucdn.com/a.png",
            false
        ));
        assert!(!is_allowed_avatar_url("file:///etc/passwd", true));
        assert!(is_allowed_avatar_url("http://127.0.0.1:18080/av.png", true));
    }

    #[test]
    fn lru_evicts_oldest_entry_when_capacity_exceeded() {
        let mut lru = LruInner::default();
        lru.put("u1".into(), Some("d1".into()), 2);
        lru.put("u2".into(), Some("d2".into()), 2);
        // Touch u1 so u2 becomes LRU
        assert_eq!(lru.get("u1"), Some(Some("d1".into())));
        lru.put("u3".into(), Some("d3".into()), 2);
        assert!(lru.get("u2").is_none());
        assert_eq!(lru.get("u1"), Some(Some("d1".into())));
        assert_eq!(lru.get("u3"), Some(Some("d3".into())));
    }
}
