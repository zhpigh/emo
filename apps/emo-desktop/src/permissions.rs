//! Native macOS TCC permission registration, preflight checks, and clean app
//! relaunch helpers for `emo-desktop`.
//!
//! All CoreGraphics / CoreFoundation / ApplicationServices framework bindings
//! are strictly gated behind `#[cfg(target_os = "macos")]` so Linux and Windows
//! builds compile cleanly with zero warnings and zero extra dependencies.

#[cfg(any(test, target_os = "macos"))]
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::json::JsonValue;

pub const APP_BUNDLE_ID: &str = "io.emo.desktop";

#[cfg(target_os = "macos")]
const SCREEN_CAPTURE_SETTINGS_URL: &str =
    "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture";
#[cfg(target_os = "macos")]
const ACCESSIBILITY_SETTINGS_URL: &str =
    "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PermissionSnapshot {
    pub screen_recording: bool,
    pub accessibility: bool,
    pub app_bundle_id: &'static str,
    pub supported: bool,
}

impl PermissionSnapshot {
    pub fn to_json(self) -> String {
        format!(
            "{{\"screen_recording\":{},\"accessibility\":{},\"app_bundle_id\":\"{}\",\"supported\":{}}}",
            self.screen_recording, self.accessibility, self.app_bundle_id, self.supported
        )
    }

    pub fn to_action_json(self, opened: bool) -> String {
        format!(
            "{{\"screen_recording\":{},\"accessibility\":{},\"app_bundle_id\":\"{}\",\"supported\":{},\"opened\":{}}}",
            self.screen_recording, self.accessibility, self.app_bundle_id, self.supported, opened
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DesktopIpcRequest {
    CheckPermissions { req_id: u64 },
    RequestScreenRecording { req_id: u64 },
    RequestAccessibility { req_id: u64 },
    RelaunchApp { req_id: u64 },
    DragWindow,
    ToggleMaximize,
}

/// Parse non-overlay `window.__EMO_DESKTOP__` IPC messages via the shared
/// zero-dependency RFC 8259 JSON parser.
pub fn parse_desktop_ipc_message(body: &str) -> Option<DesktopIpcRequest> {
    if body.len() > 8192 {
        return None;
    }
    let root = JsonValue::parse(body).ok()?;
    let obj = root.as_object()?;
    let msg_type = obj.get("type")?.as_str()?;
    let req_id = obj.get("id").and_then(JsonValue::as_u64).unwrap_or(0);
    match msg_type {
        "check_permissions" => Some(DesktopIpcRequest::CheckPermissions { req_id }),
        "request_screen_recording" => Some(DesktopIpcRequest::RequestScreenRecording { req_id }),
        "request_accessibility" => Some(DesktopIpcRequest::RequestAccessibility { req_id }),
        "relaunch_app" => Some(DesktopIpcRequest::RelaunchApp { req_id }),
        "drag_window" => Some(DesktopIpcRequest::DragWindow),
        "toggle_maximize" => Some(DesktopIpcRequest::ToggleMaximize),
        _ => None,
    }
}

#[cfg(target_os = "macos")]
mod macos_ffi {
    use std::ffi::c_void;

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        pub fn CGPreflightScreenCaptureAccess() -> u8;
        pub fn CGRequestScreenCaptureAccess() -> u8;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        pub static kCFBooleanTrue: *const c_void;
        #[cfg(test)]
        pub static kCFBooleanFalse: *const c_void;
        pub static kCFTypeDictionaryKeyCallBacks: c_void;
        pub static kCFTypeDictionaryValueCallBacks: c_void;
        pub fn CFDictionaryCreate(
            allocator: *const c_void,
            keys: *const *const c_void,
            values: *const *const c_void,
            num_values: isize,
            key_callbacks: *const c_void,
            value_callbacks: *const c_void,
        ) -> *const c_void;
        pub fn CFRelease(cf: *const c_void);
    }

    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        pub static kAXTrustedCheckOptionPrompt: *const c_void;
        pub fn AXIsProcessTrusted() -> u8;
        pub fn AXIsProcessTrustedWithOptions(options: *const c_void) -> u8;
    }

    pub fn ax_is_trusted_with_prompt(prompt_bool: *const c_void) -> bool {
        // SAFETY: CoreFoundation & ApplicationServices framework globals and
        // `CFDictionaryCreate`/`AXIsProcessTrustedWithOptions`/`CFRelease` are
        // called with valid 1-element key/value arrays and released on exit.
        unsafe {
            let keys: [*const c_void; 1] = [kAXTrustedCheckOptionPrompt];
            let values: [*const c_void; 1] = [prompt_bool];
            let dict = CFDictionaryCreate(
                std::ptr::null(),
                keys.as_ptr(),
                values.as_ptr(),
                1,
                std::ptr::addr_of!(kCFTypeDictionaryKeyCallBacks),
                std::ptr::addr_of!(kCFTypeDictionaryValueCallBacks),
            );
            if dict.is_null() {
                return AXIsProcessTrusted() != 0;
            }
            let trusted = AXIsProcessTrustedWithOptions(dict) != 0;
            CFRelease(dict);
            trusted
        }
    }
}

/// Non-prompting native TCC permission check directly inside `emo-desktop`.
pub fn check_permissions() -> PermissionSnapshot {
    #[cfg(target_os = "macos")]
    {
        // SAFETY: Both APIs are read-only TCC preflight checks taking no pointers.
        let screen_recording = unsafe { macos_ffi::CGPreflightScreenCaptureAccess() != 0 };
        let accessibility = unsafe { macos_ffi::AXIsProcessTrusted() != 0 };
        PermissionSnapshot {
            screen_recording,
            accessibility,
            app_bundle_id: APP_BUNDLE_ID,
            supported: true,
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        PermissionSnapshot {
            screen_recording: true,
            accessibility: true,
            app_bundle_id: APP_BUNDLE_ID,
            supported: false,
        }
    }
}

/// Register `io.emo.desktop` into macOS Screen Recording TCC list via
/// `CGRequestScreenCaptureAccess()`, then open System Settings directly to
/// Privacy -> Screen Recording.
pub fn request_screen_recording() -> (PermissionSnapshot, bool) {
    #[cfg(target_os = "macos")]
    {
        // SAFETY: `CGRequestScreenCaptureAccess` takes no arguments and
        // registers the running app bundle (`io.emo.desktop`) in macOS TCC.
        let _ = unsafe { macos_ffi::CGRequestScreenCaptureAccess() };
        let opened = open_macos_settings_url(SCREEN_CAPTURE_SETTINGS_URL);
        (check_permissions(), opened)
    }
    #[cfg(not(target_os = "macos"))]
    {
        (check_permissions(), false)
    }
}

/// Register `io.emo.desktop` into macOS Accessibility TCC list via
/// `AXIsProcessTrustedWithOptions` with `kAXTrustedCheckOptionPrompt = true`,
/// then open System Settings directly to Privacy -> Accessibility.
pub fn request_accessibility() -> (PermissionSnapshot, bool) {
    #[cfg(target_os = "macos")]
    {
        // SAFETY: `kCFBooleanTrue` is a valid CoreFoundation boolean constant.
        let _ = unsafe { macos_ffi::ax_is_trusted_with_prompt(macos_ffi::kCFBooleanTrue) };
        let opened = open_macos_settings_url(ACCESSIBILITY_SETTINGS_URL);
        (check_permissions(), opened)
    }
    #[cfg(not(target_os = "macos"))]
    {
        (check_permissions(), false)
    }
}

#[cfg(target_os = "macos")]
fn open_macos_settings_url(url: &str) -> bool {
    Command::new("/usr/bin/open")
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .is_ok()
}

/// Resolve the enclosing `.app` bundle path when `exe` lives at
/// `<Bundle>.app/Contents/MacOS/<binary>`.
#[cfg(any(test, target_os = "macos"))]
pub fn resolve_macos_app_bundle(exe: &Path) -> Option<PathBuf> {
    let macos_dir = exe.parent()?;
    if macos_dir.file_name().and_then(|s| s.to_str()) != Some("MacOS") {
        return None;
    }
    let contents_dir = macos_dir.parent()?;
    if contents_dir.file_name().and_then(|s| s.to_str()) != Some("Contents") {
        return None;
    }
    let bundle = contents_dir.parent()?;
    if bundle.extension().and_then(|s| s.to_str()) == Some("app") {
        Some(bundle.to_path_buf())
    } else {
        None
    }
}

/// Spawn a detached relaunch helper (`sleep 0.4 && open -n -a <app_bundle>` on
/// macOS `.app`, or direct binary re-exec in dev builds) so the current
/// `emo-desktop` process can exit cleanly and pick up newly granted TCC grants.
pub fn spawn_detached_relaunch() -> Result<(), String> {
    let current_exe = std::env::current_exe()
        .map_err(|e| format!("failed to locate current emo-desktop binary: {e}"))?;

    #[cfg(target_os = "macos")]
    {
        if let Some(bundle_path) = resolve_macos_app_bundle(&current_exe) {
            return spawn_unix_detached_shell(
                "sleep 0.4 && /usr/bin/open -n -a \"$1\"",
                bundle_path.as_os_str(),
            );
        }
        spawn_unix_detached_shell(
            "sleep 0.4 && \"$1\" >/dev/null 2>&1 &",
            current_exe.as_os_str(),
        )
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        spawn_unix_detached_shell(
            "sleep 0.4 && \"$1\" >/dev/null 2>&1 &",
            current_exe.as_os_str(),
        )
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;

        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        Command::new(&current_exe)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NEW_PROCESS_GROUP)
            .spawn()
            .map_err(|e| format!("failed to spawn relaunched emo-desktop: {e}"))?;
        Ok(())
    }
}

#[cfg(unix)]
fn spawn_unix_detached_shell(script: &str, arg1: &std::ffi::OsStr) -> Result<(), String> {
    use std::os::unix::process::CommandExt;

    let mut cmd = Command::new("/bin/sh");
    cmd.args(["-c", script, "emo-relaunch"])
        .arg(arg1)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    cmd.process_group(0);
    cmd.spawn()
        .map_err(|e| format!("failed to spawn detached relaunch helper: {e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_desktop_permission_and_relaunch_ipc_messages() {
        assert_eq!(
            parse_desktop_ipc_message(r#"{"type":"check_permissions","id":7}"#),
            Some(DesktopIpcRequest::CheckPermissions { req_id: 7 })
        );
        assert_eq!(
            parse_desktop_ipc_message(r#"{"id": 12, "type": "request_screen_recording"}"#),
            Some(DesktopIpcRequest::RequestScreenRecording { req_id: 12 })
        );
        assert_eq!(
            parse_desktop_ipc_message(r#"{"type":"request_accessibility","id":99}"#),
            Some(DesktopIpcRequest::RequestAccessibility { req_id: 99 })
        );
        assert_eq!(
            parse_desktop_ipc_message(r#"{"type":"relaunch_app","id":4}"#),
            Some(DesktopIpcRequest::RelaunchApp { req_id: 4 })
        );
        assert_eq!(
            parse_desktop_ipc_message(r#"{"type":"drag_window"}"#),
            Some(DesktopIpcRequest::DragWindow)
        );
        assert_eq!(
            parse_desktop_ipc_message(r#"{"type":"toggle_maximize"}"#),
            Some(DesktopIpcRequest::ToggleMaximize)
        );
        assert_eq!(
            parse_desktop_ipc_message(
                r#"{"type":"flash_rect","rect":{"x":1,"y":2,"width":3,"height":4}}"#
            ),
            None
        );
        assert_eq!(
            parse_desktop_ipc_message(
                "{\n  \"note\": \"\\\"type\\\": \\\"relaunch_app\\\"\",\n  \"type\": \"check_permissions\",\n  \"id\": 42\n}\n"
            ),
            Some(DesktopIpcRequest::CheckPermissions { req_id: 42 })
        );
        assert_eq!(parse_desktop_ipc_message("not-json"), None);
    }

    #[test]
    fn resolves_macos_app_bundle_only_for_valid_bundle_hierarchy() {
        let bundled = Path::new("/Applications/emo.app/Contents/MacOS/emo-desktop");
        assert_eq!(
            resolve_macos_app_bundle(bundled),
            Some(PathBuf::from("/Applications/emo.app"))
        );

        let spaced = Path::new("/Users/me/My Apps/emo.app/Contents/MacOS/emo-desktop");
        assert_eq!(
            resolve_macos_app_bundle(spaced),
            Some(PathBuf::from("/Users/me/My Apps/emo.app"))
        );

        let bare = Path::new("/Users/me/target/release/emo-desktop");
        assert_eq!(resolve_macos_app_bundle(bare), None);
    }

    #[test]
    fn check_permissions_serializes_expected_fields() {
        let snap = check_permissions();
        assert_eq!(snap.app_bundle_id, APP_BUNDLE_ID);
        assert_eq!(snap.supported, cfg!(target_os = "macos"));
        let json = snap.to_json();
        assert!(json.contains("\"screen_recording\":"));
        assert!(json.contains("\"accessibility\":"));
        assert!(json.contains("\"app_bundle_id\":\"io.emo.desktop\""));
        assert!(json.contains(&format!("\"supported\":{}", cfg!(target_os = "macos"))));

        let action_json = snap.to_action_json(false);
        assert!(action_json.contains("\"opened\":false"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_ax_options_dictionary_links_and_executes_without_prompt() {
        // Passing kCFBooleanFalse exercises the exact CFDictionaryCreate +
        // AXIsProcessTrustedWithOptions + CFRelease path without popping a UI dialog.
        let _trusted = unsafe { macos_ffi::ax_is_trusted_with_prompt(macos_ffi::kCFBooleanFalse) };
    }
}
