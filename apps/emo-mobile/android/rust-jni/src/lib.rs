//! Thin JNI bridge exposing the shared `emo-mobile-core` Rust engine to native Android.
//!
//! Security & privacy invariants:
//! - Delegates 100% of pairing URI parsing, X25519 + HKDF-SHA256 + ChaCha20-Poly1305 E2EE
//!   session derivation, and bounded zero-disk-body RAM state to `emo-mobile-core`.
//! - Every `extern "system"` JNI export is wrapped in `catch_unwind` so Rust panics never
//!   unwind across the JNI boundary.
//! - Never persists message bodies, avatars, or session keys to disk; never logs untrusted
//!   message bodies or pairing secrets.

use emo_mobile_core::{emo_mobile_version, handle_bridge_request, parse_pairing_uri};
use jni::JNIEnv;
use jni::objects::{JClass, JString};
use jni::sys::{jboolean, jlong, jstring};
use serde_json::{Value, json};
use std::ffi::CStr;
use std::panic::{AssertUnwindSafe, catch_unwind};

/// Canonical cipher suite label exposed to the Android shell.
pub const E2EE_CIPHER_LABEL: &str = "X25519+HKDF-SHA256+ChaCha20-Poly1305";

/// Return the shared `emo-mobile-core` semantic version string.
pub fn core_version_string() -> String {
    // SAFETY: `emo_mobile_version()` returns a static NUL-terminated UTF-8 C string.
    let cstr = unsafe { CStr::from_ptr(emo_mobile_version()) };
    cstr.to_str()
        .unwrap_or(env!("CARGO_PKG_VERSION"))
        .to_string()
}

/// Dispatch any unified `emo-mobile-core` JSON-RPC request string.
pub fn dispatch_json_str(request_json: &str) -> String {
    if request_json.trim().is_empty() {
        return json_error("empty_request", "JSON-RPC request must not be empty");
    }
    handle_bridge_request(request_json)
}

/// Parse and validate an `emo-pair://v1?...` URI using `emo-mobile-core` and return a
/// non-secret `PairingPreview` JSON envelope. Short-lived pairing code is zeroized on drop.
pub fn parse_pairing_uri_json(uri: &str, now_ms: Option<u64>) -> String {
    match parse_pairing_uri(uri, now_ms) {
        Ok(payload) => {
            let preview = payload.to_preview();
            json!({
                "ok": true,
                "result": preview,
            })
            .to_string()
        }
        Err(err) => json_error("pairing_invalid", &err.to_string()),
    }
}

/// Derive a bidirectional X25519 + HKDF-SHA256 + ChaCha20-Poly1305 E2EE session via the
/// shared `emo-mobile-core` engine.
pub fn handshake_init_json(uri: &str, device_key_id: Option<&str>, now_ms: Option<u64>) -> String {
    let mut params = json!({ "uri": uri });
    if let Some(id) = device_key_id.map(str::trim).filter(|s| !s.is_empty()) {
        params["device_key_id"] = Value::String(id.to_string());
    }
    if let Some(ts) = now_ms {
        params["now_ms"] = Value::from(ts);
    }
    let req = json!({
        "id": "android-jni-handshake",
        "method": "handshake_init",
        "params": params,
    });
    handle_bridge_request(&req.to_string())
}

/// Query the zero-disk-body RAM boundary status directly from `emo-mobile-core`.
pub fn zero_disk_status_json() -> String {
    let raw = handle_bridge_request(
        r#"{"id":"android-jni-status","method":"state_snapshot","params":{}}"#,
    );
    let parsed: Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(err) => return json_error("internal_error", &format!("snapshot parse error: {err}")),
    };
    let result = parsed.get("result").cloned().unwrap_or(Value::Null);
    let stats = result.get("stats").cloned().unwrap_or(Value::Null);
    let disk_body_bytes = stats
        .get("disk_body_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let disk_avatar_bytes = stats
        .get("disk_avatar_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(0);

    json!({
        "ok": true,
        "result": {
            "platform": "android-jni",
            "core_version": core_version_string(),
            "e2ee_cipher": E2EE_CIPHER_LABEL,
            "zero_disk_body": disk_body_bytes == 0 && disk_avatar_bytes == 0,
            "disk_body_bytes": disk_body_bytes,
            "disk_avatar_bytes": disk_avatar_bytes,
            "paired": result.get("paired").and_then(Value::as_bool).unwrap_or(false),
            "session_id": result.get("session_id").cloned().unwrap_or(Value::Null),
            "connection_state": result.get("connection_state").cloned().unwrap_or(Value::Null),
            "roster_count": stats.get("roster_count").and_then(Value::as_u64).unwrap_or(0),
            "live_message_count": stats.get("live_message_count").and_then(Value::as_u64).unwrap_or(0),
            "pending_approval_count": stats.get("pending_approval_count").and_then(Value::as_u64).unwrap_or(0),
        }
    })
    .to_string()
}

/// Explicitly zeroize all RAM messages, drafts, previews, avatars, and active E2EE keys.
pub fn clear_memory_json(keep_pairing_metadata: bool) -> String {
    let req = json!({
        "id": "android-jni-clear",
        "method": "clear_memory",
        "params": {
            "keep_pairing_metadata": keep_pairing_metadata,
        }
    });
    handle_bridge_request(&req.to_string())
}

fn json_error(code: &str, message: &str) -> String {
    json!({
        "ok": false,
        "error": {
            "code": code,
            "message": message,
        }
    })
    .to_string()
}

fn read_jstring(env: &mut JNIEnv<'_>, value: &JString<'_>) -> Result<String, String> {
    if value.is_null() {
        return Err("JNI string argument was null".to_string());
    }
    env.get_string(value)
        .map(Into::into)
        .map_err(|e| format!("failed to decode JNI string: {e}"))
}

fn read_optional_jstring(env: &mut JNIEnv<'_>, value: &JString<'_>) -> Option<String> {
    if value.is_null() {
        return None;
    }
    env.get_string(value).ok().map(Into::into)
}

fn return_jstring(env: &mut JNIEnv<'_>, output: String) -> jstring {
    match env.new_string(output) {
        Ok(s) => s.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

fn jni_guarded<F>(env: &mut JNIEnv<'_>, f: F) -> jstring
where
    F: FnOnce(&mut JNIEnv<'_>) -> String,
{
    let text = match catch_unwind(AssertUnwindSafe(|| f(env))) {
        Ok(out) => out,
        Err(_) => json_error(
            "internal_panic",
            "unexpected panic caught at Android JNI boundary",
        ),
    };
    return_jstring(env, text)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_emo_mobile_EmoRustCore_nativeVersion<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
) -> jstring {
    jni_guarded(&mut env, |_| core_version_string())
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_emo_mobile_EmoRustCore_nativeDispatchJson<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    request_json: JString<'local>,
) -> jstring {
    jni_guarded(&mut env, |env| match read_jstring(env, &request_json) {
        Ok(req) => dispatch_json_str(&req),
        Err(msg) => json_error("invalid_argument", &msg),
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_emo_mobile_EmoRustCore_nativeParsePairingUri<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    uri: JString<'local>,
    now_ms: jlong,
) -> jstring {
    jni_guarded(&mut env, |env| match read_jstring(env, &uri) {
        Ok(raw_uri) => {
            let ts = u64::try_from(now_ms).ok().filter(|&v| v > 0);
            parse_pairing_uri_json(&raw_uri, ts)
        }
        Err(msg) => json_error("invalid_argument", &msg),
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_emo_mobile_EmoRustCore_nativeHandshakeInit<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    uri: JString<'local>,
    device_key_id: JString<'local>,
    now_ms: jlong,
) -> jstring {
    jni_guarded(&mut env, |env| match read_jstring(env, &uri) {
        Ok(raw_uri) => {
            let dev_id = read_optional_jstring(env, &device_key_id);
            let ts = u64::try_from(now_ms).ok().filter(|&v| v > 0);
            handshake_init_json(&raw_uri, dev_id.as_deref(), ts)
        }
        Err(msg) => json_error("invalid_argument", &msg),
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_emo_mobile_EmoRustCore_nativeZeroDiskStatus<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
) -> jstring {
    jni_guarded(&mut env, |_| zero_disk_status_json())
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_emo_mobile_EmoRustCore_nativeClearMemory<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    keep_pairing_metadata: jboolean,
) -> jstring {
    jni_guarded(&mut env, |_| clear_memory_json(keep_pairing_metadata != 0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use emo_mobile_core::{X25519Keypair, format_pairing_uri};
    use std::sync::Mutex;

    // Global `emo-mobile-core` engine is process-wide; serialize tests that mutate it.
    static TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn core_version_matches_shared_crate() {
        let ver = core_version_string();
        assert!(!ver.is_empty());
        assert_eq!(ver, env!("CARGO_PKG_VERSION"));
    }

    #[test]
    fn pairing_uri_validation_accepts_valid_and_rejects_invalid() {
        let _guard = TEST_LOCK.lock().unwrap();
        let desktop_kp = X25519Keypair::generate();
        let uri = format_pairing_uri(
            "wss://192.168.1.20:7878/ws",
            &desktop_kp.public_bytes(),
            "PAIR-ANDROID-99",
            None,
            Some("mac-mini"),
            Some(2_000_000_000_000),
        )
        .unwrap();

        let ok_resp: Value =
            serde_json::from_str(&parse_pairing_uri_json(&uri, Some(1_900_000_000_000))).unwrap();
        assert_eq!(ok_resp["ok"], true);
        assert_eq!(ok_resp["result"]["endpoint"], "wss://192.168.1.20:7878/ws");
        assert_eq!(ok_resp["result"]["pairing_code_len"], 15);
        // Hard privacy invariant: preview never leaks raw pairing code.
        assert!(ok_resp["result"].get("pairing_code").is_none());

        let bad_resp: Value =
            serde_json::from_str(&parse_pairing_uri_json("https://example.com", None)).unwrap();
        assert_eq!(bad_resp["ok"], false);
        assert_eq!(bad_resp["error"]["code"], "pairing_invalid");
    }

    #[test]
    fn handshake_e2ee_and_zero_disk_boundary_roundtrip() {
        let _guard = TEST_LOCK.lock().unwrap();
        let _ = clear_memory_json(false);

        let desktop_kp = X25519Keypair::generate();
        let uri = format_pairing_uri(
            "wss://192.168.1.25:7878/ws",
            &desktop_kp.public_bytes(),
            "CODE-E2EE-42",
            None,
            Some("studio-mac"),
            Some(2_000_000_000_000),
        )
        .unwrap();

        let hs: Value = serde_json::from_str(&handshake_init_json(
            &uri,
            Some("android-oppo-pdym20"),
            Some(1_900_000_000_000),
        ))
        .unwrap();
        assert_eq!(hs["ok"], true);
        let session_id = hs["result"]["session_id"].as_str().unwrap();
        assert!(!session_id.is_empty());
        assert_eq!(hs["result"]["e2ee_cipher"], E2EE_CIPHER_LABEL);

        // Encrypt a live frame through the unified JSON-RPC bridge.
        let enc: Value = serde_json::from_str(&dispatch_json_str(
            r#"{"id":"t1","method":"encrypt_frame","params":{"plaintext":"hello android jni"}}"#,
        ))
        .unwrap();
        assert_eq!(enc["ok"], true);
        assert_eq!(enc["result"]["frame"]["session_id"], session_id);

        // Sync messages for both `wecom` and `wechat` and verify channel separation + 0 B disk.
        let sync_req = json!({
            "id": "t2",
            "method": "sync_apply",
            "params": {
                "messages": [
                    {
                        "message_id": "m-wecom-1",
                        "conversation_id": "conv-wecom",
                        "conversation_title": "Ops",
                        "channel_id": "wecom",
                        "sender_id": "u1",
                        "sender_name": "Ops Lead",
                        "direction": "inbound",
                        "body": "ram only wecom body",
                        "timestamp_ms": 1_900_000_001_000u64,
                        "auto_surface": true
                    },
                    {
                        "message_id": "m-wechat-1",
                        "conversation_id": "conv-wechat",
                        "conversation_title": "Personal",
                        "channel_id": "wechat",
                        "sender_id": "u2",
                        "sender_name": "Friend",
                        "direction": "inbound",
                        "body": "ram only wechat body",
                        "timestamp_ms": 1_900_000_002_000u64,
                        "auto_surface": true
                    }
                ]
            }
        });
        let sync_resp: Value =
            serde_json::from_str(&dispatch_json_str(&sync_req.to_string())).unwrap();
        assert_eq!(sync_resp["ok"], true);
        assert_eq!(sync_resp["result"]["applied_messages"], 2);

        let status: Value = serde_json::from_str(&zero_disk_status_json()).unwrap();
        assert_eq!(status["ok"], true);
        assert_eq!(status["result"]["zero_disk_body"], true);
        assert_eq!(status["result"]["disk_body_bytes"], 0);
        assert_eq!(status["result"]["disk_avatar_bytes"], 0);
        assert_eq!(status["result"]["paired"], true);
        assert_eq!(status["result"]["live_message_count"], 2);
        assert_eq!(status["result"]["roster_count"], 2);

        // Verify `wecom` ("企业微信") and `wechat` ("微信") remain strictly separate.
        let wecom_only: Value = serde_json::from_str(&dispatch_json_str(
            r#"{"id":"t3","method":"roster_filter","params":{"channel_id":"wecom"}}"#,
        ))
        .unwrap();
        assert_eq!(wecom_only["result"]["count"], 1);
        assert_eq!(
            wecom_only["result"]["roster"][0]["channel_badge"],
            "企业微信"
        );

        let wechat_only: Value = serde_json::from_str(&dispatch_json_str(
            r#"{"id":"t4","method":"roster_filter","params":{"channel_id":"wechat"}}"#,
        ))
        .unwrap();
        assert_eq!(wechat_only["result"]["count"], 1);
        assert_eq!(wechat_only["result"]["roster"][0]["channel_badge"], "微信");

        // Wipe RAM and verify zero messages & unpaired state while keeping 0 B disk invariant.
        let wiped: Value = serde_json::from_str(&clear_memory_json(false)).unwrap();
        assert_eq!(wiped["ok"], true);
        assert_eq!(wiped["result"]["disk_body_bytes"], 0);

        let after: Value = serde_json::from_str(&zero_disk_status_json()).unwrap();
        assert_eq!(after["result"]["paired"], false);
        assert_eq!(after["result"]["live_message_count"], 0);
        assert_eq!(after["result"]["roster_count"], 0);
        assert_eq!(after["result"]["zero_disk_body"], true);
    }

    #[test]
    fn empty_dispatch_request_returns_structured_error() {
        let resp: Value = serde_json::from_str(&dispatch_json_str("   ")).unwrap();
        assert_eq!(resp["ok"], false);
        assert_eq!(resp["error"]["code"], "empty_request");
    }
}
