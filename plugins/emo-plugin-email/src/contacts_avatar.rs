//! Non-prompting, strictly read-only, strictly in-memory Contacts avatar lookup.
//!
//! On macOS, queries Contacts.framework ONLY when `CNContactStore.authorizationStatus`
//! is already `.authorized` (never triggers a background TCC permission dialog!).
//! On non-macOS platforms, compiles to a zero-overhead `None` no-op.

use std::collections::{HashMap, VecDeque};

const MAX_AVATAR_CACHE: usize = 256;

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn emo_email_contacts_authorized() -> i32;
    fn emo_email_lookup_contact_avatar_jpeg(
        email_utf8: *const std::ffi::c_char,
        out_bytes: *mut *mut u8,
        out_len: *mut usize,
    ) -> i32;
    fn emo_email_free_bytes(ptr: *mut u8);
}

/// Returns `true` ONLY on macOS when Contacts access is ALREADY `.authorized`.
/// Never prompts the user.
pub fn is_contacts_already_authorized() -> bool {
    #[cfg(target_os = "macos")]
    {
        unsafe { emo_email_contacts_authorized() != 0 }
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

/// Look up a 64x64 JPEG `data:image/jpeg;base64,...` avatar for `email` strictly in RAM.
/// Returns `None` immediately if Contacts is not already authorized or on non-macOS hosts.
pub fn lookup_contact_avatar_uncached(email: &str) -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        let trimmed = email.trim();
        if trimmed.is_empty() || trimmed.len() > 254 || !is_contacts_already_authorized() {
            return None;
        }
        let c_email = std::ffi::CString::new(trimmed).ok()?;
        let mut ptr: *mut u8 = std::ptr::null_mut();
        let mut len: usize = 0;
        let ok =
            unsafe { emo_email_lookup_contact_avatar_jpeg(c_email.as_ptr(), &mut ptr, &mut len) };
        if ok == 0 || ptr.is_null() || len == 0 {
            if !ptr.is_null() {
                unsafe { emo_email_free_bytes(ptr) };
            }
            return None;
        }
        let slice = unsafe { std::slice::from_raw_parts(ptr, len) };
        let uri = emo_proto::encode_avatar_data_uri("image/jpeg", slice);
        unsafe { emo_email_free_bytes(ptr) };
        uri
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = email;
        None
    }
}

/// Bounded RAM-only cache of email -> optional `data:image/jpeg;base64,...` avatar URI.
#[derive(Default)]
pub struct ContactsAvatarCache {
    map: HashMap<String, Option<String>>,
    order: VecDeque<String>,
}

impl ContactsAvatarCache {
    pub fn lookup(&mut self, email: &str, offline_mock: bool) -> Option<String> {
        let key = email.trim().to_ascii_lowercase();
        if key.is_empty() {
            return None;
        }
        if let Some(cached) = self.map.get(&key) {
            return cached.clone();
        }
        let fetched = if offline_mock {
            None
        } else {
            lookup_contact_avatar_uncached(&key)
        };
        self.map.insert(key.clone(), fetched.clone());
        self.order.push_back(key);
        while self.order.len() > MAX_AVATAR_CACHE {
            if let Some(old) = self.order.pop_front() {
                self.map.remove(&old);
            }
        }
        fetched
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offline_mock_never_prompts_and_returns_none_gracefully() {
        let mut cache = ContactsAvatarCache::default();
        assert_eq!(cache.lookup("alice@example.com", true), None);
        assert_eq!(cache.lookup("", false), None);
        // Non-prompting authorization check must succeed without blocking or panicking.
        let _ = is_contacts_already_authorized();
    }
}
