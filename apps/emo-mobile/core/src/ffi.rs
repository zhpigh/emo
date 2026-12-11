//! C-ABI FFI surface for HarmonyOS NEXT (ArkTS/NAPI), iOS (Swift/ObjC), and Android (JNI).
//!
//! All exported symbols are panic-safe (`catch_unwind`) and strictly validate pointers.

use crate::bridge::handle_bridge_request;
use std::ffi::{CStr, CString, c_char};
use std::panic::catch_unwind;

const VERSION_CSTR: &CStr =
    match CStr::from_bytes_with_nul(concat!(env!("CARGO_PKG_VERSION"), "\0").as_bytes()) {
        Ok(c) => c,
        Err(_) => panic!("CARGO_PKG_VERSION contains interior NUL byte"),
    };

fn to_owned_c_string(s: String) -> *mut c_char {
    match CString::new(s) {
        Ok(cstr) => cstr.into_raw(),
        Err(err) => {
            // Strip any unexpected interior NUL bytes as a last-resort safeguard.
            let sanitized: Vec<u8> = err.into_vec().into_iter().filter(|&b| b != 0).collect();
            CString::new(sanitized)
                .map(CString::into_raw)
                .unwrap_or(std::ptr::null_mut())
        }
    }
}

/// Dispatch a UTF-8 JSON-RPC request string into the shared `emo-mobile-core` engine.
///
/// # Safety
/// - `request_json` must be either null (handled gracefully with a JSON error response)
///   or a valid pointer to a NUL-terminated C string for the duration of this call.
/// - The returned pointer MUST be freed by calling [`emo_mobile_free_string`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn emo_mobile_dispatch_json(request_json: *const c_char) -> *mut c_char {
    let result = catch_unwind(|| {
        if request_json.is_null() {
            return r#"{"ok":false,"error":{"code":"null_pointer","message":"request_json pointer was null"}}"#
                .to_string();
        }
        // SAFETY: Caller guarantees `request_json` points to a valid NUL-terminated C string.
        let cstr = unsafe { CStr::from_ptr(request_json) };
        let req_str = match cstr.to_str() {
            Ok(s) => s,
            Err(_) => {
                return r#"{"ok":false,"error":{"code":"invalid_utf8","message":"request_json is not valid UTF-8"}}"#
                    .to_string();
            }
        };
        handle_bridge_request(req_str)
    });

    let response = match result {
        Ok(resp) => resp,
        Err(_) => r#"{"ok":false,"error":{"code":"internal_panic","message":"unexpected panic caught at FFI boundary"}}"#.to_string(),
    };
    to_owned_c_string(response)
}

/// Free a string previously returned by [`emo_mobile_dispatch_json`].
///
/// # Safety
/// - `ptr` must be null or a pointer previously returned by [`emo_mobile_dispatch_json`]
///   and not yet freed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn emo_mobile_free_string(ptr: *mut c_char) {
    if ptr.is_null() {
        return;
    }
    let _ = catch_unwind(|| {
        // SAFETY: Pointer was allocated by `CString::into_raw` in `emo_mobile_dispatch_json`.
        unsafe {
            let _ = CString::from_raw(ptr);
        }
    });
}

/// Return a static NUL-terminated version string for `emo-mobile-core`.
/// Callers must NOT free the returned pointer.
#[unsafe(no_mangle)]
pub extern "C" fn emo_mobile_version() -> *const c_char {
    VERSION_CSTR.as_ptr()
}
