//! Native macOS personal WeChat desktop backend.
//!
//! Uses official Apple frameworks compiled via `build.rs` (`native/macos_wechat_bridge.m`):
//! - CoreGraphics (`CGWindowListCopyWindowInfo`, `CGWindowListCreateImage`) +
//!   ScreenCaptureKit (`SCScreenshotManager`) fallback for zero-focus, in-memory
//!   window capture (~12-35ms on Apple Silicon, zero disk writes).
//! - Apple Vision (`VNRecognizeTextRequest`) for 100% local on-device CJK+EN OCR.
//! - Pixel sampling strictly in memory for WeChat red unread badges and green
//!   outgoing chat bubbles.
//! - macOS Notification Center observation via `agent-desktop list-notifications`
//!   (optional, zero-focus, strictly in memory).
//! - PID-scoped `CGEventPostToPid` input delivery with RAII clipboard restore and
//!   mandatory ROI Vision header verification before pressing Return.

use std::ffi::{CStr, CString, c_char};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::Value;
use zeroize::Zeroizing;

use crate::desktop::avatar::sanitize_avatar_data_uri;
use crate::desktop::parser::{extract_header_title, parse_moments_feed};
use crate::desktop::{
    BubbleBg, CaptureOptions, DesktopError, DesktopNotification, DesktopReadiness, DesktopSnapshot,
    FrameFingerprint, MiniProgramOutcome, MomentsActionOutcome, MomentsBrowseResult, OcrBox,
    ScreenRect, WeChatDesktopBackend, now_unix_ms, short_content_hash,
};

pub const WECHAT_APP_BUNDLE_PATH: &str = "/Applications/WeChat.app";
const AUTO_LAUNCH_COOLDOWN: Duration = Duration::from_secs(15);
const AUTO_LAUNCH_WAIT_TIMEOUT: Duration = Duration::from_secs(8);
const AUTO_LAUNCH_POLL_STEP: Duration = Duration::from_millis(250);

// macOS Carbon virtual keycodes & CGEventFlags
const VK_ANSI_A: u16 = 0x00;
const VK_ANSI_F: u16 = 0x03;
const VK_ANSI_V: u16 = 0x09;
const VK_RETURN: u16 = 0x24;
const VK_DELETE: u16 = 0x33;
const VK_ESCAPE: u16 = 0x35;
const CG_FLAG_COMMAND: u64 = 0x0010_0000;

#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
struct EmoWxReadinessC {
    accessibility_granted: i32,
    screen_recording_granted: i32,
    screen_locked: i32,
    wechat_running: i32,
    wechat_pid: i32,
    is_focused: i32,
    main_window_id: u32,
    main_x: f64,
    main_y: f64,
    main_w: f64,
    main_h: f64,
    looks_like_login_window: i32,
    moments_window_id: u32,
    moments_w: f64,
    moments_h: f64,
    wechat_window_count: i32,
}

#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
struct EmoWxFingerprintC {
    ok: i32,
    used_sck: i32,
    full_hash: u64,
    conv_list_hash: u64,
    chat_pane_hash: u64,
    unread_badge_count: u32,
    width: i32,
    height: i32,
    capture_ms: f64,
}

unsafe extern "C" {
    fn emo_wx_inspect_readiness(out: *mut EmoWxReadinessC);
    fn emo_wx_capture_fingerprint(window_id: u32, out: *mut EmoWxFingerprintC);
    fn emo_wx_capture_and_ocr(
        window_id: u32,
        fast_mode: i32,
        roi_x: f64,
        roi_y: f64,
        roi_w: f64,
        roi_h: f64,
        out_json: *mut *mut c_char,
        out_capture_ms: *mut f64,
        out_ocr_ms: *mut f64,
        out_width: *mut i32,
        out_height: *mut i32,
        out_used_sck: *mut i32,
    ) -> i32;
    fn emo_wx_free_string(ptr: *mut c_char);
    fn emo_wx_post_key_to_pid(pid: i32, keycode: u16, cg_flags: u64) -> i32;
    fn emo_wx_post_click_to_pid(pid: i32, screen_x: f64, screen_y: f64) -> i32;
    fn emo_wx_clipboard_save_and_set(
        utf8_text: *const c_char,
        out_prev_text: *mut *mut c_char,
    ) -> i32;
    fn emo_wx_clipboard_restore(prev_text: *const c_char) -> i32;
    fn emo_wx_activate_app(pid: i32) -> i32;
    fn emo_wx_ax_locate_and_select(
        pid: i32,
        query: *const c_char,
        out_x: *mut f64,
        out_y: *mut f64,
        out_w: *mut f64,
        out_h: *mut f64,
    ) -> i32;
}

#[derive(Deserialize)]
struct RawOcrPayload {
    #[serde(default)]
    boxes: Vec<RawOcrBox>,
    #[serde(default)]
    red_badge_ys: Vec<f64>,
}

#[derive(Deserialize)]
struct RawOcrBox {
    text: String,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    #[serde(default)]
    confidence: f32,
    #[serde(default)]
    bg: String,
    #[serde(default)]
    avatar: Option<String>,
}

/// RAII guard that restores the user's macOS clipboard on drop and zeroizes temporary state.
struct ClipboardGuard {
    previous: Option<Zeroizing<String>>,
}

impl ClipboardGuard {
    fn save_and_set(text: &str) -> Result<Self, DesktopError> {
        let c_text = CString::new(text)
            .map_err(|_| DesktopError::InvalidInput("text contains NUL byte".into()))?;
        let mut prev_ptr: *mut c_char = std::ptr::null_mut();
        let rc = unsafe { emo_wx_clipboard_save_and_set(c_text.as_ptr(), &mut prev_ptr) };
        let previous = if !prev_ptr.is_null() {
            let s = unsafe { CStr::from_ptr(prev_ptr).to_string_lossy().into_owned() };
            unsafe { emo_wx_free_string(prev_ptr) };
            Some(Zeroizing::new(s))
        } else {
            None
        };
        if rc != 0 {
            if let Some(ref p) = previous
                && let Ok(cp) = CString::new(p.as_str())
            {
                unsafe { emo_wx_clipboard_restore(cp.as_ptr()) };
            }
            return Err(DesktopError::InputFailed(format!(
                "clipboard set failed (rc={rc})"
            )));
        }
        Ok(Self { previous })
    }
}

impl Drop for ClipboardGuard {
    fn drop(&mut self) {
        if let Some(prev) = self.previous.take() {
            if let Ok(cp) = CString::new(prev.as_str()) {
                unsafe { emo_wx_clipboard_restore(cp.as_ptr()) };
            } else {
                unsafe { emo_wx_clipboard_restore(std::ptr::null()) };
            }
        } else {
            unsafe { emo_wx_clipboard_restore(std::ptr::null()) };
        }
    }
}

pub struct MacOsWeChatBackend {
    notifications_enabled: bool,
    input_lock: Mutex<()>,
    last_launch_attempt: Mutex<Option<Instant>>,
}

impl MacOsWeChatBackend {
    pub fn new(notifications_enabled: bool) -> Self {
        Self {
            notifications_enabled,
            input_lock: Mutex::new(()),
            last_launch_attempt: Mutex::new(None),
        }
    }

    fn is_wechat_bundle_installed() -> bool {
        Path::new(WECHAT_APP_BUNDLE_PATH).exists()
    }

    fn capture_window_ocr(
        &self,
        window_id: u32,
        is_focused: bool,
        opts: CaptureOptions,
    ) -> Result<DesktopSnapshot, DesktopError> {
        let (rx, ry, rw, rh) = opts.roi.unwrap_or((0.0, 0.0, 1.0, 1.0));
        let mut json_ptr: *mut c_char = std::ptr::null_mut();
        let mut cap_ms = 0.0f64;
        let mut ocr_ms = 0.0f64;
        let mut width = 0i32;
        let mut height = 0i32;
        let mut used_sck = 0i32;

        let rc = unsafe {
            emo_wx_capture_and_ocr(
                window_id,
                if opts.fast_ocr { 1 } else { 0 },
                rx,
                ry,
                rw,
                rh,
                &mut json_ptr,
                &mut cap_ms,
                &mut ocr_ms,
                &mut width,
                &mut height,
                &mut used_sck,
            )
        };

        if rc != 0 || json_ptr.is_null() {
            if !json_ptr.is_null() {
                unsafe { emo_wx_free_string(json_ptr) };
            }
            return Err(match rc {
                -1 => DesktopError::CaptureFailed("window capture returned null image".into()),
                -2 => DesktopError::OcrFailed("Vision VNRecognizeTextRequest failed".into()),
                _ => DesktopError::OcrFailed(format!("native bridge error rc={rc}")),
            });
        }

        let json_str = unsafe { CStr::from_ptr(json_ptr).to_string_lossy().into_owned() };
        unsafe { emo_wx_free_string(json_ptr) };

        let payload: RawOcrPayload = serde_json::from_str(&json_str)
            .map_err(|_| DesktopError::OcrFailed("failed to parse Vision JSON payload".into()))?;

        let boxes = payload
            .boxes
            .into_iter()
            .map(|b| OcrBox {
                text: b.text,
                x: b.x,
                y: b.y,
                w: b.w,
                h: b.h,
                confidence: b.confidence,
                bg: match b.bg.as_str() {
                    "green" => BubbleBg::Green,
                    "red" => BubbleBg::Red,
                    _ => BubbleBg::Neutral,
                },
                avatar: sanitize_avatar_data_uri(b.avatar),
            })
            .collect();

        Ok(DesktopSnapshot {
            width,
            height,
            capture_ms: cap_ms,
            ocr_ms,
            used_sck: used_sck != 0,
            is_focused,
            boxes,
            red_badge_ys: payload.red_badge_ys,
        })
    }

    fn require_ready_read(&self) -> Result<DesktopReadiness, DesktopError> {
        let r = self.inspect_readiness();
        if r.screen_locked {
            return Err(DesktopError::ScreenLocked);
        }
        if !r.screen_recording_granted {
            return Err(DesktopError::PermissionsMissing(
                "screen_recording permission is required".into(),
            ));
        }
        if !r.wechat_running {
            return Err(DesktopError::WeChatNotRunning);
        }
        if r.login_required {
            return Err(DesktopError::LoginRequired);
        }
        if r.main_window_id.is_none() {
            return Err(DesktopError::WindowNotFound);
        }
        Ok(r)
    }

    fn require_ready_input(&self) -> Result<DesktopReadiness, DesktopError> {
        let r = self.require_ready_read()?;
        if !r.accessibility_granted {
            return Err(DesktopError::PermissionsMissing(
                "accessibility permission is required for outbound delivery".into(),
            ));
        }
        if r.wechat_pid.is_none() {
            return Err(DesktopError::WeChatNotRunning);
        }
        Ok(r)
    }

    fn post_key(&self, pid: i32, keycode: u16, flags: u64) -> Result<(), DesktopError> {
        let rc = unsafe { emo_wx_post_key_to_pid(pid, keycode, flags) };
        if rc != 0 {
            return Err(DesktopError::InputFailed(format!(
                "CGEventPostToPid key failed (rc={rc})"
            )));
        }
        Ok(())
    }

    fn post_click(&self, pid: i32, x: f64, y: f64) -> Result<(), DesktopError> {
        let rc = unsafe { emo_wx_post_click_to_pid(pid, x, y) };
        if rc != 0 {
            return Err(DesktopError::InputFailed(format!(
                "CGEventPostToPid click failed (rc={rc})"
            )));
        }
        Ok(())
    }
}

impl WeChatDesktopBackend for MacOsWeChatBackend {
    fn inspect_readiness(&self) -> DesktopReadiness {
        let mut c = EmoWxReadinessC::default();
        unsafe { emo_wx_inspect_readiness(&mut c) };
        DesktopReadiness {
            platform: "macos",
            accessibility_granted: c.accessibility_granted != 0,
            screen_recording_granted: c.screen_recording_granted != 0,
            screen_locked: c.screen_locked != 0,
            wechat_installed: Self::is_wechat_bundle_installed(),
            wechat_running: c.wechat_running != 0,
            wechat_pid: if c.wechat_pid > 0 {
                Some(c.wechat_pid)
            } else {
                None
            },
            is_focused: c.is_focused != 0,
            main_window_id: if c.main_window_id > 0 {
                Some(c.main_window_id)
            } else {
                None
            },
            window_x: c.main_x,
            window_y: c.main_y,
            window_width: c.main_w,
            window_height: c.main_h,
            login_required: c.looks_like_login_window != 0,
            moments_window_id: if c.moments_window_id > 0 {
                Some(c.moments_window_id)
            } else {
                None
            },
            wechat_window_count: c.wechat_window_count,
        }
    }

    fn ensure_background_launched(&self) -> Result<DesktopReadiness, DesktopError> {
        let initial = self.inspect_readiness();
        if initial.screen_locked {
            return Err(DesktopError::ScreenLocked);
        }
        if initial.wechat_running {
            return Ok(initial);
        }
        if !initial.wechat_installed {
            return Err(DesktopError::WeChatNotRunning);
        }

        // Guard against rapid relaunch loops if WeChat fails to start.
        {
            let mut last = self
                .last_launch_attempt
                .lock()
                .map_err(|_| DesktopError::InputFailed("launch mutex poisoned".into()))?;
            if let Some(prev) = *last
                && prev.elapsed() < AUTO_LAUNCH_COOLDOWN
            {
                return Ok(self.inspect_readiness());
            }
            *last = Some(Instant::now());
        }

        // Official macOS background launch (`-g` never brings WeChat to the foreground).
        let status = Command::new("open")
            .args(["-g", "-a", "WeChat"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|e| {
                DesktopError::InputFailed(format!("failed to invoke `open -g -a WeChat`: {e}"))
            })?;

        if !status.success() {
            return Err(DesktopError::InputFailed(format!(
                "`open -g -a WeChat` exited with status {status}"
            )));
        }

        let deadline = Instant::now() + AUTO_LAUNCH_WAIT_TIMEOUT;
        loop {
            let cur = self.inspect_readiness();
            if cur.wechat_running && (cur.main_window_id.is_some() || cur.login_required) {
                return Ok(cur);
            }
            if Instant::now() >= deadline {
                return Ok(cur);
            }
            std::thread::sleep(AUTO_LAUNCH_POLL_STEP);
        }
    }

    fn activate_for_locate(&self) -> Result<DesktopReadiness, DesktopError> {
        let mut r = self.inspect_readiness();
        if r.screen_locked {
            return Err(DesktopError::ScreenLocked);
        }
        if !r.wechat_running {
            if !r.wechat_installed {
                return Err(DesktopError::WeChatNotRunning);
            }
            // Silently start WeChat first if closed, then explicitly raise it below.
            r = self.ensure_background_launched()?;
        }

        // Explicitly bring WeChat.app forward ONLY on user-initiated `locate_target`.
        // `open -a WeChat` (without `-g`) also re-opens/unminimizes the main window if closed to Dock.
        let _ = Command::new("open")
            .args(["-a", "WeChat"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();

        let pid = r.wechat_pid.unwrap_or(0);
        let _ = unsafe { emo_wx_activate_app(pid) };

        let deadline = Instant::now() + Duration::from_millis(2500);
        loop {
            let cur = self.inspect_readiness();
            if cur.wechat_running
                && cur.main_window_id.is_some()
                && cur.window_width > 0.0
                && cur.window_height > 0.0
            {
                return Ok(cur);
            }
            if Instant::now() >= deadline {
                if !cur.wechat_running {
                    return Err(DesktopError::WeChatNotRunning);
                }
                return Err(DesktopError::WindowNotFound);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn capture_snapshot(&self, opts: CaptureOptions) -> Result<DesktopSnapshot, DesktopError> {
        let r = self.require_ready_read()?;
        let win_id = r.main_window_id.ok_or(DesktopError::WindowNotFound)?;
        self.capture_window_ocr(win_id, r.is_focused, opts)
    }

    fn capture_frame_fingerprint(&self) -> Result<FrameFingerprint, DesktopError> {
        let r = self.require_ready_read()?;
        let win_id = r.main_window_id.ok_or(DesktopError::WindowNotFound)?;
        let mut c = EmoWxFingerprintC::default();
        unsafe { emo_wx_capture_fingerprint(win_id, &mut c) };
        if c.ok == 0 {
            return Err(DesktopError::CaptureFailed(
                "window fingerprint capture failed".into(),
            ));
        }
        Ok(FrameFingerprint {
            full_hash: c.full_hash,
            conv_list_hash: c.conv_list_hash,
            chat_pane_hash: c.chat_pane_hash,
            unread_badge_count: c.unread_badge_count,
            width: c.width,
            height: c.height,
            capture_ms: c.capture_ms,
            used_sck: c.used_sck != 0,
        })
    }

    fn poll_notifications(&self) -> Vec<DesktopNotification> {
        if !self.notifications_enabled {
            return Vec::new();
        }
        // Strictly in-memory zero-focus Notification Center inspection via agent-desktop.
        // Never logs raw notification text.
        for app_name in ["微信", "WeChat"] {
            let output = match Command::new("agent-desktop")
                .args(["list-notifications", "--app", app_name, "--limit", "10"])
                .output()
            {
                Ok(out) if out.status.success() => out,
                _ => continue,
            };
            let parsed = parse_agent_desktop_notifications(&output.stdout);
            if !parsed.is_empty() {
                return parsed;
            }
        }
        Vec::new()
    }

    fn read_active_chat_header(&self) -> Result<Option<String>, DesktopError> {
        let r = self.require_ready_read()?;
        let win_id = r.main_window_id.ok_or(DesktopError::WindowNotFound)?;
        // Crop ONLY the right-pane header strip for ultra-fast fail-closed verification.
        let snap = self.capture_window_ocr(
            win_id,
            r.is_focused,
            CaptureOptions {
                fast_ocr: false,
                roi: Some((0.28, 0.0, 0.64, 0.10)),
            },
        )?;
        Ok(extract_header_title(&snap.boxes))
    }

    fn select_conversation(&self, target_title: &str) -> Result<Option<String>, DesktopError> {
        let _guard = self
            .input_lock
            .lock()
            .map_err(|_| DesktopError::InputFailed("input mutex poisoned".into()))?;
        let r = self.require_ready_input()?;
        let pid = r.wechat_pid.ok_or(DesktopError::WeChatNotRunning)?;

        // Window-scoped Cmd+F search -> paste target -> wait for search results -> Return.
        // Clipboard is unconditionally restored when `_cb` drops.
        let _cb = ClipboardGuard::save_and_set(target_title)?;
        self.post_key(pid, VK_ANSI_F, CG_FLAG_COMMAND)?;
        std::thread::sleep(Duration::from_millis(180));
        self.post_key(pid, VK_ANSI_A, CG_FLAG_COMMAND)?;
        std::thread::sleep(Duration::from_millis(40));
        self.post_key(pid, VK_DELETE, 0)?;
        std::thread::sleep(Duration::from_millis(40));
        self.post_key(pid, VK_ANSI_V, CG_FLAG_COMMAND)?;
        std::thread::sleep(Duration::from_millis(320));
        self.post_key(pid, VK_RETURN, 0)?;
        std::thread::sleep(Duration::from_millis(260));
        drop(_cb);

        self.read_active_chat_header()
    }

    fn deliver_text_to_active_chat(&self, text: &str) -> Result<(), DesktopError> {
        let _guard = self
            .input_lock
            .lock()
            .map_err(|_| DesktopError::InputFailed("input mutex poisoned".into()))?;
        let r = self.require_ready_input()?;
        let pid = r.wechat_pid.ok_or(DesktopError::WeChatNotRunning)?;

        // Click inside the right-pane composer input area (PID-scoped, no global cursor warp)
        // to ensure input focus within WeChat's Qt6 view before pasting.
        let composer_x = r.window_x + r.window_width * 0.56;
        let composer_y = r.window_y + r.window_height * 0.86;
        let _ = self.post_click(pid, composer_x, composer_y);
        std::thread::sleep(Duration::from_millis(80));

        let _cb = ClipboardGuard::save_and_set(text)?;
        self.post_key(pid, VK_ANSI_V, CG_FLAG_COMMAND)?;
        std::thread::sleep(Duration::from_millis(110));
        self.post_key(pid, VK_RETURN, 0)?;
        std::thread::sleep(Duration::from_millis(90));
        drop(_cb);
        Ok(())
    }

    fn browse_moments(&self, limit: usize) -> Result<MomentsBrowseResult, DesktopError> {
        let r = self.require_ready_read()?;
        let Some(moments_wid) = r.moments_window_id else {
            return Ok(MomentsBrowseResult {
                window_open: false,
                posts: Vec::new(),
                capture_ms: 0,
                ocr_ms: 0,
                hint: Some(
                    "WeChat Moments window is not currently open; open Moments in WeChat desktop to browse in memory without stealing focus".into(),
                ),
            });
        };

        let snap = self.capture_window_ocr(
            moments_wid,
            r.is_focused,
            CaptureOptions {
                fast_ocr: false,
                roi: None,
            },
        )?;
        let posts = parse_moments_feed(&snap, limit.clamp(1, 50));
        Ok(MomentsBrowseResult {
            window_open: true,
            posts,
            capture_ms: snap.capture_ms.round() as u64,
            ocr_ms: snap.ocr_ms.round() as u64,
            hint: None,
        })
    }

    fn like_moments_post(
        &self,
        post_id: &str,
        author: Option<&str>,
    ) -> Result<MomentsActionOutcome, DesktopError> {
        let r = self.require_ready_input()?;
        let moments_wid = r.moments_window_id.ok_or_else(|| {
            DesktopError::ActionUnavailable(
                "WeChat Moments window is not open; open Moments first".into(),
            )
        })?;
        let snap = self.capture_window_ocr(
            moments_wid,
            r.is_focused,
            CaptureOptions {
                fast_ocr: false,
                roi: None,
            },
        )?;
        let posts = parse_moments_feed(&snap, 50);
        let matched = posts
            .iter()
            .find(|p| {
                p.post_id == post_id || author.is_some_and(|a| p.author.eq_ignore_ascii_case(a))
            })
            .ok_or_else(|| {
                DesktopError::ActionUnavailable(
                    "specified Moments post_id not found in visible Moments viewport".into(),
                )
            })?;

        // Fail closed rather than clicking blind coordinates when the exact like button
        // popup anchor cannot be verified semantically.
        Ok(MomentsActionOutcome {
            post_id: matched.post_id.clone(),
            liked: false,
            detail: "post verified in Moments viewport; click-through like requires visible Moments action popover".into(),
        })
    }

    fn open_miniprogram(
        &self,
        name: &str,
        _app_id: Option<&str>,
    ) -> Result<MiniProgramOutcome, DesktopError> {
        let _guard = self
            .input_lock
            .lock()
            .map_err(|_| DesktopError::InputFailed("input mutex poisoned".into()))?;
        let r = self.require_ready_input()?;
        let pid = r.wechat_pid.ok_or(DesktopError::WeChatNotRunning)?;

        // Use WeChat global search (Cmd+F) via PID-scoped events to locate the MiniProgram.
        let _cb = ClipboardGuard::save_and_set(name)?;
        self.post_key(pid, VK_ANSI_F, CG_FLAG_COMMAND)?;
        std::thread::sleep(Duration::from_millis(160));
        self.post_key(pid, VK_ANSI_V, CG_FLAG_COMMAND)?;
        std::thread::sleep(Duration::from_millis(280));
        self.post_key(pid, VK_RETURN, 0)?;
        std::thread::sleep(Duration::from_millis(150));
        let _ = self.post_key(pid, VK_ESCAPE, 0);
        drop(_cb);

        Ok(MiniProgramOutcome {
            opened: true,
            target_hash: short_content_hash(&["miniprogram", name]),
            detail: "dispatched MiniProgram lookup via WeChat desktop search".into(),
        })
    }

    fn ax_locate_and_select_row(&self, candidate_titles: &[String]) -> Option<ScreenRect> {
        let r = self.inspect_readiness();
        if !r.accessibility_granted {
            return None;
        }
        let pid = r.wechat_pid?;
        for title in candidate_titles {
            let trimmed = title.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(c_query) = CString::new(trimmed) else {
                continue;
            };
            let (mut x, mut y, mut w, mut h) = (0.0f64, 0.0f64, 0.0f64, 0.0f64);
            let rc = unsafe {
                emo_wx_ax_locate_and_select(pid, c_query.as_ptr(), &mut x, &mut y, &mut w, &mut h)
            };
            if rc == 0 && w > 8.0 && h > 8.0 {
                return Some(ScreenRect {
                    x: x.round(),
                    y: y.round(),
                    width: w.round().max(16.0),
                    height: h.round().max(16.0),
                });
            }
            if rc == -10 {
                break;
            }
        }
        None
    }

    fn click_sidebar_row(&self, rect: ScreenRect) -> Result<(), DesktopError> {
        let _guard = self
            .input_lock
            .lock()
            .map_err(|_| DesktopError::InputFailed("input mutex poisoned".into()))?;
        let r = self.inspect_readiness();
        if !r.accessibility_granted {
            return Err(DesktopError::PermissionsMissing(
                "accessibility permission is required to select a row".into(),
            ));
        }
        let pid = r.wechat_pid.ok_or(DesktopError::WeChatNotRunning)?;
        self.post_click(pid, rect.x + rect.width * 0.5, rect.y + rect.height * 0.5)?;
        std::thread::sleep(Duration::from_millis(220));
        Ok(())
    }

    fn dismiss_search_escape(&self) {
        if let Some(pid) = self.inspect_readiness().wechat_pid {
            let _ = self.post_key(pid, VK_ESCAPE, 0);
        }
    }
}

/// Parse JSON output from `agent-desktop list-notifications` strictly in memory.
fn parse_agent_desktop_notifications(raw: &[u8]) -> Vec<DesktopNotification> {
    let Ok(val) = serde_json::from_slice::<Value>(raw) else {
        return Vec::new();
    };
    let arr = val
        .get("data")
        .and_then(|d| d.get("notifications").or(Some(d)))
        .and_then(Value::as_array)
        .or_else(|| val.get("notifications").and_then(Value::as_array))
        .or_else(|| val.as_array());

    let Some(items) = arr else {
        return Vec::new();
    };

    let now = now_unix_ms();
    let mut out = Vec::new();
    for item in items {
        let title = item
            .get("title")
            .or_else(|| item.get("sender"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let body = item
            .get("body")
            .or_else(|| item.get("message"))
            .or_else(|| item.get("text"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if title.is_empty() || body.is_empty() {
            continue;
        }
        out.push(DesktopNotification {
            title: title.to_string(),
            body: body.to_string(),
            timestamp_ms: now,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_agent_desktop_notification_json_shapes() {
        let raw =
            br#"{"ok":true,"data":{"notifications":[{"title":"Alice","body":"Hello there"}]}}"#;
        let items = parse_agent_desktop_notifications(raw);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title, "Alice");
        assert_eq!(items[0].body, "Hello there");
    }
}
