//! Priority 1 zero-relogin local `DingTalk.app` desktop detection & zero-focus background reader.
//!
//! On macOS, uses native CoreGraphics (`CGWindowListCopyWindowInfo` / `CGWindowListCreateImage`)
//! with ScreenCaptureKit (`SCScreenshotManager`) fallback + on-device Apple Vision OCR
//! (`VNRecognizeTextRequest`) strictly in memory:
//! - ZERO foreground focus stealing (NEVER activates or raises DingTalk.app).
//! - ZERO message bodies or screenshots written to disk or logged.
//! - Deterministic opaque `dt_conv_<16hex>` / `dt_contact_<16hex>` identifiers.

use std::collections::{BTreeMap, HashMap, VecDeque};
#[cfg(target_os = "macos")]
use std::ffi::{CStr, CString, c_char};
use std::fmt;
#[cfg(target_os = "macos")]
use std::process::Stdio;
#[cfg(target_os = "macos")]
use std::time::{Duration, Instant};

use emo_proto::{
    Envelope, MessageKind, MessageView, PluginContact, PluginContactKind, PluginConversation,
    PluginConversationKind,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
#[cfg(target_os = "macos")]
use tokio::process::Command;
use tokio::sync::Mutex;

use crate::config::CHANNEL_ID;
use crate::transport::now_unix_ms;

pub const ENV_AUTO_LAUNCH: &str = "EMO_DINGTALK_AUTO_LAUNCH";
pub const ENV_ALLOWED_TARGETS: &str = "EMO_DINGTALK_ALLOWED_TARGETS";
pub const DESKTOP_CAPTURE_UNAVAILABLE_DETAIL: &str = "需要授予屏幕录制权限（或打开应用主窗口）";
const DEFAULT_NAV_MAX_X: f64 = 0.130;
const DEFAULT_DIVIDER_X: f64 = 0.320;
const LIST_MIN_Y: f64 = 0.145;
const HEADER_MAX_Y: f64 = 0.095;
const DEFAULT_INPUT_TOP_Y: f64 = 0.785;

/// Maximum encoded byte length of an avatar `data:image/...;base64,...` URI (16 KiB).
pub const MAX_AVATAR_DATA_URI_BYTES: usize = 16 * 1024;
/// Maximum number of cached avatars held in memory per DingTalk desktop adapter.
pub const MAX_AVATAR_CACHE_ENTRIES: usize = 128;
/// Target square dimension (in pixels) for cropped avatar thumbnails.
pub const AVATAR_OUTPUT_DIM: usize = 64;

const ALLOWED_AVATAR_PREFIXES: [&str; 3] = [
    "data:image/jpeg;base64,",
    "data:image/png;base64,",
    "data:image/webp;base64,",
];

/// Validate an in-memory avatar data URI against strict format and size bounds (`<= 16 KiB`).
pub fn validate_avatar_data_uri(uri: &str) -> bool {
    if uri.is_empty() || uri.len() > MAX_AVATAR_DATA_URI_BYTES {
        return false;
    }
    let Some(payload) = ALLOWED_AVATAR_PREFIXES
        .iter()
        .find_map(|prefix| uri.strip_prefix(prefix))
    else {
        return false;
    };
    if payload.len() < 8 {
        return false;
    }
    payload
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
}

/// Sanitize an optional avatar data URI, keeping only valid `<= 16 KiB` payloads.
pub fn sanitize_avatar_data_uri(uri: Option<String>) -> Option<String> {
    uri.filter(|s| validate_avatar_data_uri(s))
}

/// Pixel-space rectangle inside a captured DingTalk window frame (top-left origin).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AvatarPixelRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// Compute the safely clamped pixel-space DingTalk sidebar avatar crop rect immediately left of
/// normalized title coordinates `(norm_x, norm_y)` at backing scale `scale`.
pub fn compute_dingtalk_avatar_crop_rect(
    frame_w: usize,
    frame_h: usize,
    scale: f64,
    norm_x: f64,
    norm_y: f64,
) -> Option<AvatarPixelRect> {
    if frame_w < 64 || frame_h < 64 || !scale.is_finite() || scale <= 0.0 {
        return None;
    }
    let eff_scale = scale.clamp(0.8, 4.0);
    let fw = frame_w as f64;
    let fh = frame_h as f64;
    let avatar_px = (38.0 * eff_scale).clamp(22.0, fw * 0.085);
    let gap_px = 10.0 * eff_scale;
    let min_x_px = fw * 0.045;

    let raw_x = norm_x * fw - avatar_px - gap_px;
    let raw_y = norm_y * fh - 2.0 * eff_scale;
    if raw_x + avatar_px <= min_x_px || raw_y + avatar_px <= 0.0 || raw_x >= fw || raw_y >= fh {
        return None;
    }

    let x0 = raw_x.max(min_x_px).floor();
    let y0 = raw_y.max(0.0).floor();
    let x1 = (raw_x + avatar_px).min(fw).ceil();
    let y1 = (raw_y + avatar_px).min(fh).ceil();
    let cw = x1 - x0;
    let ch = y1 - y0;
    if cw < 16.0 || ch < 16.0 || cw < avatar_px * 0.65 || ch < avatar_px * 0.65 {
        return None;
    }

    Some(AvatarPixelRect {
        x: x0 as u32,
        y: y0 as u32,
        width: cw as u32,
        height: ch as u32,
    })
}

/// Returns `true` when a `dim x dim` RGBA patch is visually uniform/blank and should be skipped.
pub fn is_uniform_rgba_patch(rgba: &[u8], dim: usize) -> bool {
    if dim < 16 || rgba.len() < dim.saturating_mul(dim).saturating_mul(4) {
        return true;
    }
    let margin = 4usize;
    let (x0, x1) = (margin, dim - margin);
    let (y0, y1) = (margin, dim - margin);
    let ref_idx = (y0 * dim + x0) * 4;
    let ref_r = i32::from(rgba[ref_idx]);
    let ref_g = i32::from(rgba[ref_idx + 1]);
    let ref_b = i32::from(rgba[ref_idx + 2]);

    let (mut min_r, mut max_r) = (u8::MAX, 0u8);
    let (mut min_g, mut max_g) = (u8::MAX, 0u8);
    let (mut min_b, mut max_b) = (u8::MAX, 0u8);
    let (mut sum_r, mut sum_g, mut sum_b) = (0.0f64, 0.0f64, 0.0f64);
    let (mut sum_r2, mut sum_g2, mut sum_b2) = (0.0f64, 0.0f64, 0.0f64);
    let mut non_bg = 0usize;
    let mut count = 0usize;

    for y in y0..y1 {
        for x in x0..x1 {
            let idx = (y * dim + x) * 4;
            let (r, g, b) = (rgba[idx], rgba[idx + 1], rgba[idx + 2]);
            min_r = min_r.min(r);
            max_r = max_r.max(r);
            min_g = min_g.min(g);
            max_g = max_g.max(g);
            min_b = min_b.min(b);
            max_b = max_b.max(b);
            let (rf, gf, bf) = (f64::from(r), f64::from(g), f64::from(b));
            sum_r += rf;
            sum_g += gf;
            sum_b += bf;
            sum_r2 += rf * rf;
            sum_g2 += gf * gf;
            sum_b2 += bf * bf;
            let diff = (i32::from(r) - ref_r).abs()
                + (i32::from(g) - ref_g).abs()
                + (i32::from(b) - ref_b).abs();
            if diff >= 24 {
                non_bg += 1;
            }
            count += 1;
        }
    }
    if count == 0 {
        return true;
    }
    let max_span = (max_r - min_r).max(max_g - min_g).max(max_b - min_b);
    if max_span < 18 {
        return true;
    }
    let n = count as f64;
    let var_r = ((sum_r2 / n) - (sum_r / n).powi(2)).max(0.0);
    let var_g = ((sum_g2 / n) - (sum_g / n).powi(2)).max(0.0);
    let var_b = ((sum_b2 / n) - (sum_b / n).powi(2)).max(0.0);
    let rms_std = ((var_r + var_g + var_b) / 3.0).sqrt();
    if rms_std < 6.0 {
        return true;
    }
    if non_bg * 100 < count * 4 {
        return true;
    }

    let mut sum_dy = 0.0f64;
    let mut dy_count = 0usize;
    for y in (y0 + 1)..y1 {
        for x in x0..x1 {
            let idx = (y * dim + x) * 4;
            let prev = ((y - 1) * dim + x) * 4;
            sum_dy += f64::from(
                (i32::from(rgba[idx]) - i32::from(rgba[prev])).abs()
                    + (i32::from(rgba[idx + 1]) - i32::from(rgba[prev + 1])).abs()
                    + (i32::from(rgba[idx + 2]) - i32::from(rgba[prev + 2])).abs(),
            );
            dy_count += 1;
        }
    }
    if dy_count > 0 && (sum_dy / dy_count as f64) < 1.8 {
        return true;
    }

    let mut sum_dx = 0.0f64;
    let mut dx_count = 0usize;
    for y in y0..y1 {
        for x in (x0 + 1)..x1 {
            let idx = (y * dim + x) * 4;
            let prev = (y * dim + (x - 1)) * 4;
            sum_dx += f64::from(
                (i32::from(rgba[idx]) - i32::from(rgba[prev])).abs()
                    + (i32::from(rgba[idx + 1]) - i32::from(rgba[prev + 1])).abs()
                    + (i32::from(rgba[idx + 2]) - i32::from(rgba[prev + 2])).abs(),
            );
            dx_count += 1;
        }
    }
    dx_count > 0 && (sum_dx / dx_count as f64) < 1.8
}

/// Bounded in-memory LRU cache for cropped DingTalk avatars (max 128 entries, zero disk writes).
pub struct AvatarCache {
    capacity: usize,
    entries: HashMap<String, String>,
    order: VecDeque<String>,
}

impl Default for AvatarCache {
    fn default() -> Self {
        Self::new(MAX_AVATAR_CACHE_ENTRIES)
    }
}

impl fmt::Debug for AvatarCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AvatarCache")
            .field("len", &self.entries.len())
            .field("capacity", &self.capacity)
            .finish()
    }
}

impl AvatarCache {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.clamp(1, MAX_AVATAR_CACHE_ENTRIES),
            entries: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    fn normalize_key(key: &str) -> String {
        normalize_title(key).to_lowercase()
    }

    fn touch(&mut self, norm_key: &str) {
        if let Some(pos) = self.order.iter().position(|k| k == norm_key) {
            self.order.remove(pos);
        }
        self.order.push_back(norm_key.to_owned());
    }

    pub fn get(&mut self, key: &str) -> Option<String> {
        let norm = Self::normalize_key(key);
        if norm.is_empty() {
            return None;
        }
        let val = self.entries.get(&norm)?.clone();
        self.touch(&norm);
        Some(val)
    }

    pub fn peek(&self, key: &str) -> Option<String> {
        let norm = Self::normalize_key(key);
        if norm.is_empty() {
            return None;
        }
        self.entries.get(&norm).cloned()
    }

    pub fn insert(&mut self, key: &str, data_uri: String) -> bool {
        let norm = Self::normalize_key(key);
        if norm.is_empty() || !validate_avatar_data_uri(&data_uri) {
            return false;
        }
        if self
            .entries
            .get(&norm)
            .is_some_and(|existing| existing == &data_uri)
        {
            self.touch(&norm);
            return true;
        }
        self.entries.insert(norm.clone(), data_uri);
        self.touch(&norm);
        while self.entries.len() > self.capacity {
            if let Some(evicted) = self.order.pop_front() {
                self.entries.remove(&evicted);
            } else {
                break;
            }
        }
        true
    }

    pub fn resolve_or_update(&mut self, key: &str, fresh: Option<String>) -> Option<String> {
        if let Some(uri) = sanitize_avatar_data_uri(fresh) {
            self.insert(key, uri.clone());
            Some(uri)
        } else {
            self.get(key)
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
    }
}

#[cfg(target_os = "macos")]
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
struct EmoDtReadinessC {
    accessibility_granted: i32,
    screen_recording_granted: i32,
    screen_locked: i32,
    app_running: i32,
    app_pid: i32,
    is_focused: i32,
    main_window_id: u32,
    main_x: f64,
    main_y: f64,
    main_w: f64,
    main_h: f64,
    looks_like_login_window: i32,
    window_count: i32,
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn emo_dt_inspect_readiness(out: *mut EmoDtReadinessC);
    fn emo_dt_capture_and_ocr(
        window_id: u32,
        fast_mode: i32,
        out_json: *mut *mut c_char,
        out_capture_ms: *mut f64,
        out_ocr_ms: *mut f64,
        out_width: *mut i32,
        out_height: *mut i32,
        out_used_sck: *mut i32,
    ) -> i32;
    fn emo_dt_free_string(ptr: *mut c_char);
    fn emo_dt_activate_app(pid: i32) -> i32;
    fn emo_dt_post_key_to_pid(pid: i32, keycode: u16, cg_flags: u64) -> i32;
    fn emo_dt_post_click_to_pid(pid: i32, screen_x: f64, screen_y: f64) -> i32;
    fn emo_dt_clipboard_save_and_set(
        utf8_text: *const c_char,
        out_prev_text: *mut *mut c_char,
    ) -> i32;
    fn emo_dt_clipboard_restore(prev_text: *const c_char) -> i32;
    fn emo_dt_ax_locate_and_select(
        pid: i32,
        query: *const c_char,
        out_x: *mut f64,
        out_y: *mut f64,
        out_w: *mut f64,
        out_h: *mut f64,
    ) -> i32;
}

#[cfg(target_os = "macos")]
const VK_ANSI_A: u16 = 0x00;
#[cfg(target_os = "macos")]
const VK_ANSI_F: u16 = 0x03;
#[cfg(target_os = "macos")]
const VK_ANSI_V: u16 = 0x09;
#[cfg(target_os = "macos")]
const VK_RETURN: u16 = 0x24;
#[cfg(target_os = "macos")]
const VK_DELETE: u16 = 0x33;
#[cfg(target_os = "macos")]
const VK_ESCAPE: u16 = 0x35;
#[cfg(target_os = "macos")]
const CG_FLAG_COMMAND: u64 = 1 << 20;

#[cfg(target_os = "macos")]
struct ClipboardGuard {
    prev: Option<*mut c_char>,
}

#[cfg(target_os = "macos")]
impl ClipboardGuard {
    fn save_and_set(text: &str) -> Result<Self, String> {
        let cstr = CString::new(text).map_err(|_| "message contains NUL byte".to_owned())?;
        let mut prev: *mut c_char = std::ptr::null_mut();
        let rc = unsafe { emo_dt_clipboard_save_and_set(cstr.as_ptr(), &mut prev) };
        if rc != 0 {
            if !prev.is_null() {
                unsafe { emo_dt_free_string(prev) };
            }
            return Err(format!("clipboard set failed (rc={rc})"));
        }
        Ok(Self {
            prev: if prev.is_null() { None } else { Some(prev) },
        })
    }
}

#[cfg(target_os = "macos")]
impl Drop for ClipboardGuard {
    fn drop(&mut self) {
        unsafe {
            match self.prev.take() {
                Some(ptr) => {
                    let _ = emo_dt_clipboard_restore(ptr);
                    emo_dt_free_string(ptr);
                }
                None => {
                    let _ = emo_dt_clipboard_restore(std::ptr::null());
                }
            }
        }
    }
}

fn normalize_header_key(raw: &str) -> String {
    let mut s = normalize_title(raw).trim().to_lowercase();
    for suffix in ["(我)", "（我）", "(本人)", "（本人）", "(you)", "（你）"] {
        if let Some(stripped) = s.strip_suffix(suffix) {
            s = stripped.trim().to_owned();
        }
    }
    s
}

/// Fail-closed active chat header verification for DingTalk desktop sends.
pub fn header_matches_target(observed_header: &str, target_title: &str) -> bool {
    let obs = normalize_header_key(observed_header);
    let tgt = normalize_header_key(target_title);
    if obs.is_empty() || tgt.is_empty() {
        return false;
    }
    if obs == tgt {
        return true;
    }
    for ell in ["...", "…"] {
        if let Some(prefix) = obs.strip_suffix(ell) {
            let p = prefix.trim();
            if p.chars().count() >= 6 && tgt.starts_with(p) {
                return true;
            }
        }
    }
    false
}

fn parse_allowed_targets_env() -> Vec<String> {
    std::env::var(ENV_ALLOWED_TARGETS)
        .ok()
        .map(|raw| {
            raw.split([',', ';'])
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

pub fn is_target_allowed(allowed: &[String], raw_target: &str, resolved_title: &str) -> bool {
    if allowed.is_empty() {
        return true;
    }
    let conv_id = conversation_id_for_title(resolved_title);
    let raw_key = normalize_header_key(raw_target);
    let title_key = normalize_header_key(resolved_title);
    allowed.iter().any(|entry| {
        entry == raw_target
            || entry == resolved_title
            || entry == &conv_id
            || (!title_key.is_empty() && normalize_header_key(entry) == title_key)
            || (!raw_key.is_empty() && normalize_header_key(entry) == raw_key)
    })
}

#[cfg(target_os = "macos")]
fn deliver_text_macos_blocking(target_title: &str, text: &str) -> Result<(), String> {
    let r = inspect_desktop_readiness();
    if r.screen_locked {
        return Err("macOS screen is locked".to_owned());
    }
    if !r.accessibility_granted {
        return Err(
            "macOS Accessibility permission is required for DingTalk desktop send".to_owned(),
        );
    }
    if !r.screen_recording_granted || r.main_window_id.is_none() {
        return Err(DESKTOP_CAPTURE_UNAVAILABLE_DETAIL.to_owned());
    }
    if !r.app_running {
        return Err("DingTalk.app is not running".to_owned());
    }
    let pid = r
        .app_pid
        .ok_or_else(|| "DingTalk.app PID unavailable".to_owned())?;

    let snap = capture_macos_snapshot()
        .ok_or_else(|| "failed to capture DingTalk window before send".to_owned())?;
    let parsed = parse_dingtalk_snapshot(&snap);
    if parsed.login_screen_detected {
        return Err("DingTalk.app is on the login screen".to_owned());
    }

    let mut active_ok = parsed
        .active_header
        .as_deref()
        .is_some_and(|hdr| header_matches_target(hdr, target_title));

    // Step 1: If target is visible in the sidebar, click its exact row (PID-scoped).
    if !active_ok
        && let Some(row) = parsed
            .conversations
            .iter()
            .find(|c| header_matches_target(&c.title, target_title))
    {
        let click_x = r.window_x + r.window_width * 0.21;
        let click_y = r.window_y + r.window_height * (row.row_y + 0.015).clamp(0.15, 0.94);
        let _ = unsafe { emo_dt_post_click_to_pid(pid, click_x, click_y) };
        std::thread::sleep(Duration::from_millis(360));
        if let Some(snap2) = capture_macos_snapshot() {
            let p2 = parse_dingtalk_snapshot(&snap2);
            active_ok = p2
                .active_header
                .as_deref()
                .is_some_and(|hdr| header_matches_target(hdr, target_title));
        }
    }

    // FAIL-CLOSED: NEVER paste or press Return unless the active chat header is strictly verified!
    if !active_ok {
        return Err(
            "fail-closed: DingTalk active chat header did not match target; message was not sent"
                .to_owned(),
        );
    }

    // Double-check active header immediately before pasting.
    let final_snap = capture_macos_snapshot().ok_or_else(|| {
        "failed to capture DingTalk window for final header verification".to_owned()
    })?;
    let final_parsed = parse_dingtalk_snapshot(&final_snap);
    if !final_parsed
        .active_header
        .as_deref()
        .is_some_and(|hdr| header_matches_target(hdr, target_title))
    {
        return Err(
            "fail-closed: DingTalk active chat header changed before delivery; message was not sent"
                .to_owned(),
        );
    }

    let composer_x = r.window_x + r.window_width * 0.60;
    let composer_y = r.window_y + r.window_height * 0.87;
    let _ = unsafe { emo_dt_post_click_to_pid(pid, composer_x, composer_y) };
    std::thread::sleep(Duration::from_millis(100));

    let _cb = ClipboardGuard::save_and_set(text)?;
    let rc_v = unsafe { emo_dt_post_key_to_pid(pid, VK_ANSI_V, CG_FLAG_COMMAND) };
    if rc_v != 0 {
        return Err(format!(
            "failed to paste into DingTalk composer (rc={rc_v})"
        ));
    }
    std::thread::sleep(Duration::from_millis(120));
    let rc_ret = unsafe { emo_dt_post_key_to_pid(pid, VK_RETURN, 0) };
    if rc_ret != 0 {
        return Err(format!("failed to submit DingTalk message (rc={rc_ret})"));
    }
    std::thread::sleep(Duration::from_millis(140));
    drop(_cb);
    Ok(())
}

#[derive(Debug, Clone, Default)]
pub struct DesktopReadiness {
    pub platform: &'static str,
    pub accessibility_granted: bool,
    pub screen_recording_granted: bool,
    pub screen_locked: bool,
    pub app_running: bool,
    pub app_pid: Option<i32>,
    pub is_focused: bool,
    pub main_window_id: Option<u32>,
    pub window_x: f64,
    pub window_y: f64,
    pub window_width: f64,
    pub window_height: f64,
    pub login_required: bool,
    pub window_count: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocateTargetKind {
    Conversation,
    Contact,
    GroupOwner,
}

impl LocateTargetKind {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim() {
            "conversation" => Ok(Self::Conversation),
            "contact" => Ok(Self::Contact),
            "group_owner" => Ok(Self::GroupOwner),
            other => Err(format!(
                "invalid target_kind `{other}` (expected conversation|contact|group_owner)"
            )),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocatePrecision {
    DeepLink,
    ExactRow,
    WindowFallback,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ScreenRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LocateTargetOutcome {
    pub located: bool,
    pub precision: LocatePrecision,
    pub app: String,
    pub rect: ScreenRect,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

#[derive(Clone, Deserialize)]
pub struct OcrBox {
    pub text: String,
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
    #[serde(default)]
    pub confidence: f32,
    #[serde(default)]
    pub bg: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar: Option<String>,
}

impl fmt::Debug for OcrBox {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OcrBox")
            .field("text_len", &self.text.len())
            .field("x", &self.x)
            .field("y", &self.y)
            .field("w", &self.w)
            .field("h", &self.h)
            .field("bg", &self.bg)
            .field("has_avatar", &self.avatar.is_some())
            .finish()
    }
}

#[cfg(target_os = "macos")]
#[derive(Debug, Default, Deserialize)]
struct RawOcrPayload {
    #[serde(default)]
    boxes: Vec<OcrBox>,
    #[serde(default)]
    red_badge_ys: Vec<f64>,
}

#[derive(Clone, Default)]
pub struct DesktopSnapshot {
    pub width: i32,
    pub height: i32,
    pub capture_ms: f64,
    pub ocr_ms: f64,
    pub used_sck: bool,
    pub is_focused: bool,
    pub boxes: Vec<OcrBox>,
    pub red_badge_ys: Vec<f64>,
}

#[derive(Clone)]
pub struct ParsedConversation {
    pub conversation_id: String,
    pub title: String,
    pub kind: PluginConversationKind,
    pub unread_count: u32,
    pub preview: Option<String>,
    pub time_label: Option<String>,
    pub row_y: f64,
    pub avatar: Option<String>,
}

#[derive(Clone)]
pub struct ParsedMessage {
    pub message_id: String,
    pub outgoing: bool,
    pub sender: Option<String>,
    pub text: String,
}

#[derive(Clone, Default)]
pub struct ParsedDingTalkWindow {
    pub login_screen_detected: bool,
    pub conversations: Vec<ParsedConversation>,
    pub contacts: Vec<PluginContact>,
    pub contact_avatars: HashMap<String, String>,
    pub active_header: Option<String>,
    pub active_messages: Vec<ParsedMessage>,
}

pub fn silent_launch_args(app_name: &str) -> [&str; 3] {
    ["-g", "-a", app_name]
}

pub fn auto_launch_enabled(config_override: Option<bool>) -> bool {
    if let Some(v) = config_override {
        return v;
    }
    match std::env::var(ENV_AUTO_LAUNCH) {
        Ok(v) => !matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "off"
        ),
        Err(_) => true,
    }
}

#[cfg(target_os = "macos")]
fn is_macos_app_installed(app_name: &str) -> bool {
    let bundle = format!("{app_name}.app");
    std::path::Path::new("/Applications").join(&bundle).exists()
        || std::env::var("HOME").ok().is_some_and(|h| {
            std::path::Path::new(&h)
                .join("Applications")
                .join(&bundle)
                .exists()
        })
}

#[cfg(target_os = "macos")]
async fn is_macos_process_running(name: &str) -> bool {
    matches!(
        tokio::time::timeout(
            Duration::from_secs(2),
            Command::new("pgrep")
                .arg("-x")
                .arg(name)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status(),
        )
        .await,
        Ok(Ok(st)) if st.success()
    )
}

#[cfg(target_os = "macos")]
async fn silent_background_launch(app_name: &str) -> bool {
    let fut = Command::new("open")
        .args(silent_launch_args(app_name))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    if !matches!(
        tokio::time::timeout(Duration::from_secs(4), fut).await,
        Ok(Ok(st)) if st.success()
    ) {
        return false;
    }
    tokio::time::sleep(Duration::from_millis(600)).await;
    is_macos_process_running(app_name).await
}

pub fn inspect_desktop_readiness() -> DesktopReadiness {
    #[cfg(target_os = "macos")]
    {
        let mut c = EmoDtReadinessC::default();
        unsafe { emo_dt_inspect_readiness(&mut c) };
        DesktopReadiness {
            platform: "macos",
            accessibility_granted: c.accessibility_granted != 0,
            screen_recording_granted: c.screen_recording_granted != 0,
            screen_locked: c.screen_locked != 0,
            app_running: c.app_running != 0,
            app_pid: (c.app_pid > 0).then_some(c.app_pid),
            is_focused: c.is_focused != 0,
            main_window_id: (c.main_window_id > 0).then_some(c.main_window_id),
            window_x: c.main_x,
            window_y: c.main_y,
            window_width: c.main_w,
            window_height: c.main_h,
            login_required: c.looks_like_login_window != 0,
            window_count: c.window_count,
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        DesktopReadiness {
            platform: std::env::consts::OS,
            ..DesktopReadiness::default()
        }
    }
}

#[cfg(target_os = "macos")]
fn capture_macos_snapshot() -> Option<DesktopSnapshot> {
    let r = inspect_desktop_readiness();
    if r.screen_locked || !r.screen_recording_granted || !r.app_running || r.login_required {
        return None;
    }
    let win_id = r.main_window_id?;
    let mut json_ptr: *mut c_char = std::ptr::null_mut();
    let mut cap_ms = 0.0f64;
    let mut ocr_ms = 0.0f64;
    let mut width = 0i32;
    let mut height = 0i32;
    let mut used_sck = 0i32;

    let rc = unsafe {
        emo_dt_capture_and_ocr(
            win_id,
            0,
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
            unsafe { emo_dt_free_string(json_ptr) };
        }
        return None;
    }
    let json_str = unsafe { CStr::from_ptr(json_ptr).to_string_lossy().into_owned() };
    unsafe { emo_dt_free_string(json_ptr) };

    let mut payload: RawOcrPayload = serde_json::from_str(&json_str).ok()?;
    for b in &mut payload.boxes {
        b.avatar = sanitize_avatar_data_uri(b.avatar.take());
    }
    Some(DesktopSnapshot {
        width,
        height,
        capture_ms: cap_ms,
        ocr_ms,
        used_sck: used_sck != 0,
        is_focused: r.is_focused,
        boxes: payload.boxes,
        red_badge_ys: payload.red_badge_ys,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopDetection {
    pub detected: bool,
    pub signed_in: bool,
    pub auto_launched: bool,
    pub detail: String,
}

pub async fn detect_local_desktop(probe_override: Option<bool>) -> DesktopDetection {
    if let Some(flag) = probe_override {
        return DesktopDetection {
            detected: flag,
            signed_in: flag,
            auto_launched: false,
            detail: if flag {
                "DingTalk.app running (override)".to_owned()
            } else {
                "DingTalk.app not detected (override)".to_owned()
            },
        };
    }

    #[cfg(target_os = "macos")]
    {
        let r = inspect_desktop_readiness();
        if r.app_running || is_macos_process_running("DingTalk").await {
            return DesktopDetection {
                detected: true,
                signed_in: !r.login_required,
                auto_launched: false,
                detail: "detected signed-in local DingTalk.app".to_owned(),
            };
        }
        if auto_launch_enabled(None)
            && is_macos_app_installed("DingTalk")
            && silent_background_launch("DingTalk").await
        {
            return DesktopDetection {
                detected: true,
                signed_in: true,
                auto_launched: true,
                detail: "silently launched local DingTalk.app in background (open -g -a)"
                    .to_owned(),
            };
        }
    }

    DesktopDetection {
        detected: false,
        signed_in: false,
        auto_launched: false,
        detail: "DingTalk.app not running or installed".to_owned(),
    }
}

fn hash_sender(raw: &str) -> String {
    let mut h = Sha256::new();
    h.update(raw.as_bytes());
    format!("sha256:{}", hex::encode(h.finalize()))
}

fn short_hash(tag: &str, input: &str) -> String {
    let mut h = Sha256::new();
    h.update(tag.as_bytes());
    h.update(b":");
    h.update(input.as_bytes());
    hex::encode(&h.finalize()[..8])
}

pub fn conversation_id_for_title(title: &str) -> String {
    let norm = normalize_title(title).to_lowercase();
    format!("dt_conv_{}", short_hash("dt_conv_v1", &norm))
}

pub fn contact_id_for_name(name: &str) -> String {
    let norm = normalize_title(name).to_lowercase();
    format!("dt_contact_{}", short_hash("dt_contact_v1", &norm))
}

fn normalize_title(raw: &str) -> String {
    let mut s = strip_title_decorations(raw);
    let (no_time, _) = strip_trailing_time_label(&s);
    s = strip_inline_org_suffixes(&no_time);
    s = strip_group_count(&s).0;
    s = strip_title_decorations(&s);
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim()
        .to_owned()
}

fn strip_title_decorations(raw: &str) -> String {
    const ICONS: &[char] = &['🔇', '🔕', '📌', '🔔', '💬', '•', '·', '●', '○'];
    let mut s = raw.trim().trim_matches(ICONS).trim().to_owned();
    loop {
        let before = s.clone();
        s = s.trim().trim_matches(ICONS).trim().to_owned();
        if s.starts_with('[')
            && let Some(end) = s.find(']')
            && is_dingtalk_badge_tag(&s[1..end])
        {
            let rest = s[end + 1..].trim();
            if !rest.is_empty() {
                s = rest.to_owned();
            }
        }
        if s.ends_with(']')
            && let Some(start) = s.rfind('[')
            && is_dingtalk_badge_tag(&s[start + 1..s.len() - 1])
        {
            let head = s[..start].trim();
            if !head.is_empty() {
                s = head.to_owned();
            }
        }
        if let Some((head, tail)) = s.split_once(' ')
            && !tail.trim().is_empty()
            && is_unread_badge_token(head.trim())
        {
            s = tail.trim().to_owned();
        }
        if s == before {
            break;
        }
    }
    s
}

fn is_unread_badge_token(token: &str) -> bool {
    let num = token.trim_end_matches('+');
    !num.is_empty()
        && num.len() <= 3
        && num.chars().all(|c| c.is_ascii_digit())
        && num.parse::<u32>().is_ok_and(|n| n > 0)
}

fn is_dingtalk_badge_tag(tag: &str) -> bool {
    let t = tag.trim();
    let lower = t.to_ascii_lowercase();
    if matches!(
        t,
        "草稿"
            | "有人@我"
            | "@我"
            | "有人@你"
            | "图片"
            | "语音"
            | "视频"
            | "文件"
            | "表情"
            | "链接"
            | "置顶"
            | "免打扰"
            | "未读"
            | "DING"
            | "特别关注"
    ) || matches!(
        lower.as_str(),
        "draft" | "mentioned" | "image" | "voice" | "video" | "file" | "muted" | "ding" | "unread"
    ) {
        return true;
    }
    let digits: String = t.chars().take_while(|c| c.is_ascii_digit()).collect();
    !digits.is_empty() && (t.ends_with('条') || t.len() == digits.len() || lower.ends_with("msg"))
}

fn strip_inline_org_suffixes(raw: &str) -> String {
    let mut s = raw.trim().to_owned();
    loop {
        let before = s.clone();
        if let Some((head, tail)) = s.rsplit_once(' ') {
            let h = head.trim();
            let t = tail.trim();
            if !h.is_empty()
                && matches!(
                    t,
                    "外部" | "内部" | "全员" | "部门" | "企业" | "机器人" | "官方" | "认证"
                )
            {
                s = h.to_owned();
            }
        }
        if s == before {
            break;
        }
    }
    s
}

fn strip_group_count(raw: &str) -> (String, Option<u32>) {
    let s = raw.trim();
    for (open, close) in [('(', ')'), ('（', '）')] {
        if let Some(without_close) = s.strip_suffix(close)
            && let Some(pos) = without_close.rfind(open)
        {
            let inside = without_close[pos + open.len_utf8()..].trim();
            if !inside.is_empty()
                && inside.len() <= 5
                && inside.chars().all(|c| c.is_ascii_digit())
                && let Ok(n) = inside.parse::<u32>()
                && n >= 2
            {
                let prefix = without_close[..pos].trim();
                if !prefix.is_empty() {
                    return (prefix.to_owned(), Some(n));
                }
            }
        }
    }
    (s.to_owned(), None)
}

fn looks_like_time_label(raw: &str) -> bool {
    let s = raw.trim();
    if s.is_empty() || s.chars().count() > 16 {
        return false;
    }
    let stripped = s
        .strip_prefix("上午")
        .or_else(|| s.strip_prefix("下午"))
        .or_else(|| s.strip_prefix("凌晨"))
        .or_else(|| s.strip_prefix("晚上"))
        .unwrap_or(s)
        .trim();
    let stripped_ampm = stripped
        .strip_suffix("AM")
        .or_else(|| stripped.strip_suffix("PM"))
        .or_else(|| stripped.strip_suffix("am"))
        .or_else(|| stripped.strip_suffix("pm"))
        .unwrap_or(stripped)
        .trim();
    if matches!(
        s,
        "昨天"
            | "前天"
            | "今天"
            | "刚刚"
            | "星期一"
            | "星期二"
            | "星期三"
            | "星期四"
            | "星期五"
            | "星期六"
            | "星期日"
            | "周一"
            | "周二"
            | "周三"
            | "周四"
            | "周五"
            | "周六"
            | "周日"
            | "Yesterday"
            | "Today"
    ) {
        return true;
    }
    if stripped_ampm.contains(':') && stripped_ampm.len() <= 8 {
        let digits = stripped_ampm.chars().filter(char::is_ascii_digit).count();
        return digits >= 3;
    }
    if (s.contains('/') || s.contains('-')) && s.len() <= 10 {
        return s
            .chars()
            .all(|c| c.is_ascii_digit() || c == '/' || c == '-');
    }
    if s.ends_with("月") || (s.contains('月') && s.ends_with('日')) {
        return s.chars().any(|c| c.is_ascii_digit());
    }
    false
}

fn strip_trailing_time_label(raw: &str) -> (String, Option<String>) {
    let trimmed = raw.trim();
    if let Some((head, tail)) = trimmed.rsplit_once(' ') {
        let h = head.trim();
        let t = tail.trim();
        // Check two-token timestamps first (e.g. "研发群 上午 10:30" or "研发群 10:30 AM").
        if let Some((h2, mid)) = h.rsplit_once(' ') {
            let combined = format!("{} {}", mid.trim(), t);
            if !h2.trim().is_empty() && looks_like_time_label(&combined) {
                return (h2.trim().to_owned(), Some(combined));
            }
        }
        if !h.is_empty() && looks_like_time_label(t) {
            return (h.to_owned(), Some(t.to_owned()));
        }
    }
    (trimmed.to_owned(), None)
}

fn is_chrome_noise(raw: &str) -> bool {
    let s = raw.trim();
    if s.is_empty() {
        return true;
    }
    matches!(
        s,
        "消息"
            | "文档"
            | "工作台"
            | "通讯录"
            | "日历"
            | "待办"
            | "钉盘"
            | "会议"
            | "更多"
            | "搜索"
            | "全部"
            | "未读"
            | "@我"
            | "单聊"
            | "群聊"
            | "发送"
            | "Send"
            | "Search"
            | "DingTalk"
            | "钉钉"
            | "外部"
            | "全员"
            | "部门"
            | "内部"
            | "企业"
            | "机器人"
    ) || s.chars().count() == 1 && !s.chars().next().unwrap_or(' ').is_alphanumeric()
}

fn is_group_title(raw: &str, preview: Option<&str>) -> bool {
    if strip_group_count(raw).1.is_some() {
        return true;
    }
    let lower = raw.to_ascii_lowercase();
    if raw.contains('群')
        || raw.contains("团队")
        || raw.contains("项目")
        || raw.contains("部门")
        || raw.contains("通知")
        || raw.contains("助手")
        || lower.contains("group")
        || lower.contains("team")
        || lower.contains("bot")
    {
        return true;
    }
    if let Some(p) = preview
        && let Some((prefix, rest)) = p.split_once(':').or_else(|| p.split_once('：'))
    {
        let p_len = prefix.trim().chars().count();
        if (1..=16).contains(&p_len) && !rest.trim().is_empty() && !prefix.contains('[') {
            return true;
        }
    }
    false
}

fn infer_divider_x(boxes: &[OcrBox]) -> f64 {
    let ts_max_right = boxes
        .iter()
        .filter(|b| {
            b.y >= LIST_MIN_Y && b.x >= 0.24 && b.x <= 0.36 && looks_like_time_label(&b.text)
        })
        .map(|b| b.x + b.w)
        .reduce(f64::max);
    match ts_max_right {
        Some(r) => (r + 0.014).clamp(0.28, 0.38),
        None => DEFAULT_DIVIDER_X,
    }
}

/// Layout-aware parser for DingTalk macOS desktop OCR snapshots (100% in memory).
pub fn parse_dingtalk_snapshot(snapshot: &DesktopSnapshot) -> ParsedDingTalkWindow {
    let login_hits = snapshot
        .boxes
        .iter()
        .filter(|b| {
            let t = b.text.trim();
            let lower = t.to_ascii_lowercase();
            t.contains("扫码登录")
                || t.contains("钉钉扫码")
                || t.contains("密码登录")
                || t.contains("账号密码登录")
                || t.contains("手机号登录")
                || t.contains("验证码登录")
                || t.contains("快捷登录")
                || t.contains("确认登录")
                || t.contains("重新登录")
                || lower.contains("sign in")
                || lower.contains("scan qr")
        })
        .count();
    let has_qr_and_login = snapshot.boxes.iter().any(|b| b.text.contains("扫码"))
        && snapshot.boxes.iter().any(|b| b.text.contains("登录"));
    let is_portrait_login_window =
        snapshot.width > 0 && snapshot.height > 0 && snapshot.width < snapshot.height;
    let has_list_col = snapshot
        .boxes
        .iter()
        .any(|b| b.x >= DEFAULT_NAV_MAX_X && b.x < 0.36 && b.y >= 0.20);
    if (login_hits >= 2 && !has_list_col)
        || (is_portrait_login_window && (login_hits >= 1 || has_qr_and_login))
    {
        return ParsedDingTalkWindow {
            login_screen_detected: true,
            ..ParsedDingTalkWindow::default()
        };
    }

    let divider_x = infer_divider_x(&snapshot.boxes);
    let ts_min_x = divider_x - 0.068;

    let mut timestamps: Vec<&OcrBox> = Vec::new();
    let mut text_boxes: Vec<&OcrBox> = Vec::new();
    for b in &snapshot.boxes {
        let t = b.text.trim();
        if t.is_empty()
            || b.x < DEFAULT_NAV_MAX_X
            || b.x >= divider_x
            || b.y < LIST_MIN_Y
            || b.y > 0.99
        {
            continue;
        }
        if b.x >= ts_min_x && looks_like_time_label(t) {
            timestamps.push(b);
        } else if !is_chrome_noise(t) {
            // Skip tiny tag badges to the right of a title or numeric unread pills on avatars
            if b.x < 0.165 && t.chars().all(|c| c.is_ascii_digit() || c == '+') {
                continue;
            }
            text_boxes.push(b);
        }
    }

    text_boxes.sort_by(|a, b| a.y.total_cmp(&b.y).then_with(|| a.x.total_cmp(&b.x)));

    struct RawRow {
        title: String,
        title_y: f64,
        preview: Option<String>,
        time_label: Option<String>,
        unread: u32,
        avatar: Option<String>,
    }

    let mut rows: Vec<RawRow> = Vec::new();
    for b in text_boxes {
        let t = b.text.trim();
        if let Some(last) = rows.last_mut() {
            let dy = b.y - last.title_y;
            if dy.abs() < 0.012 {
                if looks_like_time_label(t) {
                    if last.time_label.is_none() {
                        last.time_label = Some(t.to_owned());
                    }
                    continue;
                }
                // Same horizontal line as title: skip tag pills like "外部"/"全员", otherwise append if close
                if b.x < 0.235 && last.preview.is_none() {
                    last.title.push(' ');
                    last.title.push_str(t);
                }
                continue;
            }
            if (0.014..=0.044).contains(&dy) && last.preview.is_none() {
                last.preview = Some(t.to_owned());
                continue;
            }
            if (0.014..=0.048).contains(&dy) && last.preview.is_some() && b.x > 0.22 {
                if let Some(ref mut p) = last.preview {
                    p.push(' ');
                    p.push_str(t);
                }
                continue;
            }
        }
        // Only start a new conversation row near the conversation title column (x in 0.145..0.240)
        if b.x <= 0.240 {
            rows.push(RawRow {
                title: t.to_owned(),
                title_y: b.y,
                preview: None,
                time_label: None,
                unread: 0,
                avatar: sanitize_avatar_data_uri(b.avatar.clone()),
            });
        }
    }

    for row in &mut rows {
        if let Some(ts) = timestamps
            .iter()
            .filter(|t| (t.y - row.title_y).abs() < 0.022)
            .min_by(|a, b| {
                (a.y - row.title_y)
                    .abs()
                    .total_cmp(&(b.y - row.title_y).abs())
            })
        {
            row.time_label = Some(ts.text.trim().to_owned());
        }
        if snapshot
            .red_badge_ys
            .iter()
            .any(|&ry| (ry - row.title_y).abs() < 0.032)
        {
            row.unread = 1;
        }
    }

    let mut conversations = Vec::new();
    let mut contacts_map: BTreeMap<String, PluginContact> = BTreeMap::new();
    let mut contact_avatars: HashMap<String, String> = HashMap::new();
    let mut seen_conv_ids = std::collections::HashSet::new();

    for mut row in rows {
        let (title_no_time, inline_time) = strip_trailing_time_label(&row.title);
        if row.time_label.is_none() {
            row.time_label = inline_time;
        }
        let clean_title = normalize_title(&title_no_time);
        if clean_title.is_empty() || is_chrome_noise(&clean_title) {
            continue;
        }
        let conv_id = conversation_id_for_title(&clean_title);
        if !seen_conv_ids.insert(conv_id.clone()) {
            continue;
        }
        let is_group = is_group_title(&title_no_time, row.preview.as_deref());
        let kind = if is_group {
            PluginConversationKind::Group
        } else {
            PluginConversationKind::Direct
        };

        if !is_group {
            let cid = contact_id_for_name(&clean_title);
            if let Some(ref av) = row.avatar {
                contact_avatars.insert(cid.clone(), av.clone());
            }
            contacts_map.entry(cid.clone()).or_insert(PluginContact {
                contact_id: cid,
                display_name: clean_title.clone(),
                kind: PluginContactKind::Friend,
                handle: None,
                avatar: row
                    .avatar
                    .as_deref()
                    .and_then(emo_proto::sanitize_avatar_data_uri),
            });
        } else if let Some(ref prev) = row.preview
            && let Some((sender, _)) = prev.split_once(':').or_else(|| prev.split_once('：'))
        {
            let sender_clean = sender.trim();
            if !sender_clean.is_empty()
                && sender_clean.chars().count() <= 20
                && !sender_clean.contains('[')
                && !is_chrome_noise(sender_clean)
            {
                let cid = contact_id_for_name(sender_clean);
                contacts_map.entry(cid.clone()).or_insert(PluginContact {
                    contact_id: cid,
                    display_name: sender_clean.to_owned(),
                    kind: PluginContactKind::Friend,
                    handle: None,
                    avatar: None,
                });
            }
        }

        conversations.push(ParsedConversation {
            conversation_id: conv_id,
            title: clean_title,
            kind,
            unread_count: row.unread,
            preview: row.preview,
            time_label: row.time_label,
            row_y: row.title_y,
            avatar: row.avatar,
        });
    }

    // Parse right active chat pane (x >= divider_x)
    let mut header_boxes: Vec<&OcrBox> = snapshot
        .boxes
        .iter()
        .filter(|b| {
            b.x >= divider_x && b.x < 0.88 && b.y < HEADER_MAX_Y && !is_chrome_noise(&b.text)
        })
        .collect();
    header_boxes.sort_by(|a, b| a.x.total_cmp(&b.x));
    let active_header = {
        let joined = header_boxes
            .iter()
            .map(|b| b.text.trim())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        let norm = normalize_title(&joined);
        (!norm.is_empty()).then_some(norm)
    };

    let mut msg_boxes: Vec<&OcrBox> = snapshot
        .boxes
        .iter()
        .filter(|b| {
            b.x >= divider_x
                && b.y >= HEADER_MAX_Y
                && b.y < DEFAULT_INPUT_TOP_Y
                && !b.text.trim().is_empty()
                && !is_chrome_noise(&b.text)
                && !looks_like_time_label(&b.text)
        })
        .collect();
    msg_boxes.sort_by(|a, b| a.y.total_cmp(&b.y).then_with(|| a.x.total_cmp(&b.x)));

    let mut active_messages = Vec::new();
    let conv_key = active_header
        .as_deref()
        .map(conversation_id_for_title)
        .unwrap_or_else(|| "group:desktop_main".to_owned());
    for (idx, b) in msg_boxes.into_iter().enumerate() {
        let txt = b.text.trim();
        let outgoing = b.bg == "blue" || b.x >= 0.62;
        let msg_id = format!(
            "dt_msg_{}_{}",
            idx + 1,
            short_hash("dt_msg_v1", &format!("{conv_key}:{txt}"))
        );
        active_messages.push(ParsedMessage {
            message_id: msg_id,
            outgoing,
            sender: None,
            text: txt.to_owned(),
        });
    }

    ParsedDingTalkWindow {
        login_screen_detected: false,
        conversations,
        contacts: contacts_map.into_values().collect(),
        contact_avatars,
        active_header,
        active_messages,
    }
}

pub fn parse_locate_params(
    params: &Value,
) -> Result<(LocateTargetKind, Option<String>, Option<String>), String> {
    let target_kind = match params.get("target_kind").or_else(|| params.get("kind")) {
        None | Some(Value::Null) => LocateTargetKind::Conversation,
        Some(v) => {
            let raw = v
                .as_str()
                .ok_or_else(|| "`target_kind` must be a string".to_owned())?;
            LocateTargetKind::parse(raw)?
        }
    };
    let target_id = params
        .get("target_id")
        .or_else(|| params.get("conversation_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let display_name = params
        .get("display_name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if target_id.is_none() && display_name.is_none() {
        return Err("locate_target requires at least one of `target_id` or `display_name`".into());
    }
    Ok((target_kind, target_id, display_name))
}

/// Build an official DingTalk desktop deep link (`dingtalk://dingtalkclient/action/sendmsg?dingtalk_id=...`)
/// when a non-opaque official DingTalk user/staff ID is provided.
pub fn build_dingtalk_deep_link(target_id: Option<&str>) -> Option<String> {
    let raw = target_id?.trim();
    if raw.is_empty() || raw.starts_with("dt_conv_") || raw.starts_with("dt_contact_") {
        return None;
    }
    if let Some(rest) = raw
        .strip_prefix("user:")
        .or_else(|| raw.strip_prefix("staff:"))
        .or_else(|| raw.strip_prefix("dingtalk:"))
    {
        let clean = rest.trim();
        if clean.len() >= 3
            && clean.len() <= 128
            && clean
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || b == b'.')
        {
            return Some(format!(
                "dingtalk://dingtalkclient/action/sendmsg?dingtalk_id={clean}"
            ));
        }
    }
    None
}

fn dingtalk_chat_pane_rect(readiness: &DesktopReadiness) -> ScreenRect {
    let pane_x = readiness.window_x + DEFAULT_DIVIDER_X * readiness.window_width;
    let pane_w = ((1.0 - DEFAULT_DIVIDER_X) * readiness.window_width).max(16.0);
    ScreenRect {
        x: pane_x.round(),
        y: readiness.window_y.round(),
        width: pane_w.round(),
        height: readiness.window_height.round().max(16.0),
    }
}

#[cfg(target_os = "macos")]
fn dingtalk_chat_header_rect(readiness: &DesktopReadiness) -> ScreenRect {
    let pane_x = readiness.window_x + DEFAULT_DIVIDER_X * readiness.window_width;
    let pane_w = ((1.0 - DEFAULT_DIVIDER_X) * readiness.window_width).max(16.0);
    ScreenRect {
        x: pane_x.round(),
        y: readiness.window_y.round(),
        width: pane_w.round(),
        height: (readiness.window_height * HEADER_MAX_Y).round().max(32.0),
    }
}

#[cfg(target_os = "macos")]
fn ax_locate_and_select_dingtalk_row(pid: i32, candidate_titles: &[String]) -> Option<ScreenRect> {
    if pid <= 0 {
        return None;
    }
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
            emo_dt_ax_locate_and_select(pid, c_query.as_ptr(), &mut x, &mut y, &mut w, &mut h)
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

fn title_matches_candidate(observed: &str, candidate: &str) -> bool {
    let obs = normalize_title(observed).to_lowercase();
    let cand = normalize_title(candidate).to_lowercase();
    if obs.is_empty() || cand.is_empty() {
        return false;
    }
    obs == cand || (cand.chars().count() >= 2 && (obs.contains(&cand) || cand.contains(&obs)))
}

fn estimate_row_pitch(conversations: &[ParsedConversation]) -> f64 {
    if conversations.len() < 2 {
        return 0.072;
    }
    let mut diffs: Vec<f64> = conversations
        .windows(2)
        .map(|w| (w[1].row_y - w[0].row_y).abs())
        .filter(|&d| (0.040..=0.140).contains(&d))
        .collect();
    if diffs.is_empty() {
        return 0.072;
    }
    diffs.sort_by(f64::total_cmp);
    diffs[diffs.len() / 2].clamp(0.055, 0.105)
}

/// Isolate a target conversation, contact, or group row inside a captured DingTalk
/// desktop sidebar snapshot and convert normalized coordinates to screen bounds.
pub fn locate_sidebar_row_rect(
    snapshot: &DesktopSnapshot,
    parsed: &ParsedDingTalkWindow,
    readiness: &DesktopReadiness,
    target_id: Option<&str>,
    candidate_titles: &[String],
) -> Option<ScreenRect> {
    if parsed.login_screen_detected
        || readiness.window_width <= 0.0
        || readiness.window_height <= 0.0
    {
        return None;
    }

    let divider_x = infer_divider_x(&snapshot.boxes);
    let col_x = DEFAULT_NAV_MAX_X;
    let col_w = (divider_x - col_x).clamp(0.14, 0.34);
    let row_step = estimate_row_pitch(&parsed.conversations);

    let matched_conv = parsed.conversations.iter().find(|conv| {
        if let Some(tid) = target_id
            && conv.conversation_id == tid
        {
            return true;
        }
        candidate_titles
            .iter()
            .any(|cand| title_matches_candidate(&conv.title, cand))
    });

    if let Some(conv) = matched_conv {
        let top = (conv.row_y - row_step * 0.16).clamp(LIST_MIN_Y, 0.94);
        let height = (row_step * 0.92).clamp(0.050, (0.985 - top).max(0.050));
        return Some(ScreenRect {
            x: (readiness.window_x + col_x * readiness.window_width).round(),
            y: (readiness.window_y + top * readiness.window_height).round(),
            width: (col_w * readiness.window_width).round().max(16.0),
            height: (height * readiness.window_height).round().max(16.0),
        });
    }

    if !candidate_titles.is_empty() {
        let matched_box = snapshot.boxes.iter().find(|b| {
            b.x >= DEFAULT_NAV_MAX_X
                && b.x < divider_x
                && b.y >= LIST_MIN_Y
                && b.y < 0.985
                && !is_chrome_noise(&b.text)
                && candidate_titles
                    .iter()
                    .any(|cand| title_matches_candidate(&b.text, cand))
        });

        if let Some(b) = matched_box {
            let row_h = (b.h * 2.5).clamp(0.050, 0.095);
            let top = (b.y - row_h * 0.20).clamp(LIST_MIN_Y, 0.94);
            let height = row_h.min((0.985 - top).max(0.045));
            return Some(ScreenRect {
                x: (readiness.window_x + col_x * readiness.window_width).round(),
                y: (readiness.window_y + top * readiness.window_height).round(),
                width: (col_w * readiness.window_width).round().max(16.0),
                height: (height * readiness.window_height).round().max(16.0),
            });
        }
    }

    None
}

/// Explicitly bring DingTalk.app forward ONLY during user-initiated `locate_target`.
#[cfg(target_os = "macos")]
fn activate_dingtalk_for_locate() -> Result<DesktopReadiness, String> {
    let initial = inspect_desktop_readiness();
    if initial.screen_locked {
        return Err("macOS screen is locked; unlock the host before locating DingTalk".into());
    }
    if !initial.app_running && !is_macos_app_installed("DingTalk") {
        return Err("DingTalk desktop app is not running or installed".into());
    }

    let _ = std::process::Command::new("open")
        .args(["-a", "DingTalk"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();

    let pid = initial.app_pid.unwrap_or(0);
    let _ = unsafe { emo_dt_activate_app(pid) };

    let deadline = Instant::now() + Duration::from_millis(2500);
    loop {
        let cur = inspect_desktop_readiness();
        if cur.app_running
            && cur.main_window_id.is_some()
            && cur.window_width > 0.0
            && cur.window_height > 0.0
        {
            return Ok(cur);
        }
        if Instant::now() >= deadline {
            if !cur.app_running {
                return Err("DingTalk desktop app is not running".into());
            }
            return Err("DingTalk main window not found".into());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Locate a target in DingTalk desktop via official `dingtalk://` deep link when ID format
/// allows, or via AXUIElement sidebar select / OCR click / safe Cmd+F search with honest
/// main-window fallback.
pub async fn locate_dingtalk_target(
    params: &Value,
    mut candidate_titles: Vec<String>,
    offline_mock: bool,
) -> Result<Value, String> {
    let (target_kind, target_id, display_name) = parse_locate_params(params)?;
    if let Some(ref name) = display_name {
        candidate_titles.push(name.clone());
    }
    if let Some(ref tid) = target_id
        && !tid.starts_with("dt_conv_")
        && !tid.starts_with("dt_contact_")
        && !tid.starts_with("user:")
        && !tid.starts_with("group:")
    {
        candidate_titles.push(tid.clone());
    }

    if offline_mock || params.get("mock_window").is_some() {
        let readiness = DesktopReadiness {
            platform: "mock",
            accessibility_granted: params
                .get("mock_accessibility")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            screen_recording_granted: true,
            screen_locked: false,
            app_running: true,
            app_pid: Some(4343),
            is_focused: true,
            main_window_id: Some(9002),
            window_x: params
                .pointer("/mock_window/x")
                .and_then(Value::as_f64)
                .unwrap_or(140.0),
            window_y: params
                .pointer("/mock_window/y")
                .and_then(Value::as_f64)
                .unwrap_or(90.0),
            window_width: params
                .pointer("/mock_window/width")
                .and_then(Value::as_f64)
                .unwrap_or(1240.0),
            window_height: params
                .pointer("/mock_window/height")
                .and_then(Value::as_f64)
                .unwrap_or(820.0),
            login_required: false,
            window_count: 1,
        };
        let window_rect = ScreenRect {
            x: readiness.window_x.round(),
            y: readiness.window_y.round(),
            width: readiness.window_width.round().max(16.0),
            height: readiness.window_height.round().max(16.0),
        };
        let mock_boxes: Vec<OcrBox> = params
            .get("mock_boxes")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();
        let snap = DesktopSnapshot {
            width: readiness.window_width as i32,
            height: readiness.window_height as i32,
            boxes: mock_boxes,
            ..DesktopSnapshot::default()
        };
        let parsed = parse_dingtalk_snapshot(&snap);
        let deep_link = build_dingtalk_deep_link(target_id.as_deref());
        let row_rect = locate_sidebar_row_rect(
            &snap,
            &parsed,
            &readiness,
            target_id.as_deref(),
            &candidate_titles,
        );
        let outcome = if deep_link.is_some() {
            LocateTargetOutcome {
                located: true,
                precision: LocatePrecision::DeepLink,
                app: "DingTalk".into(),
                rect: row_rect.unwrap_or_else(|| dingtalk_chat_pane_rect(&readiness)),
                detail: Some("opened DingTalk target via native dingtalk:// deep link".into()),
                hint: None,
            }
        } else if !readiness.accessibility_granted {
            LocateTargetOutcome {
                located: true,
                precision: LocatePrecision::WindowFallback,
                app: "DingTalk".into(),
                rect: window_rect,
                detail: Some(
                    "accessibility permission missing; fell back to DingTalk main window bounds"
                        .into(),
                ),
                hint: Some("授予辅助功能权限后可精准定位到具体联系人/会话行".into()),
            }
        } else if let Some(rect) = row_rect {
            LocateTargetOutcome {
                located: true,
                precision: LocatePrecision::ExactRow,
                app: "DingTalk".into(),
                rect,
                detail: Some("selected target row in DingTalk sidebar".into()),
                hint: None,
            }
        } else {
            LocateTargetOutcome {
                located: true,
                precision: LocatePrecision::WindowFallback,
                app: "DingTalk".into(),
                rect: window_rect,
                detail: Some(
                    "exact sidebar row not visible; fell back to DingTalk main window bounds"
                        .into(),
                ),
                hint: Some("未能定位到精确会话行，已激活钉钉主窗口".into()),
            }
        };
        return Ok(json!({
            "action": "locate_target",
            "located": outcome.located,
            "precision": outcome.precision,
            "app": outcome.app,
            "target_kind": target_kind,
            "rect": outcome.rect,
            "detail": outcome.detail,
            "hint": outcome.hint,
        }));
    }

    #[cfg(target_os = "macos")]
    {
        let outcome =
            tokio::task::spawn_blocking(move || -> Result<LocateTargetOutcome, String> {
                // 1. Prefer official `dingtalk://` deep link when ID format allows.
                if let Some(deep_link_url) = build_dingtalk_deep_link(target_id.as_deref()) {
                    let status = std::process::Command::new("open")
                        .arg(&deep_link_url)
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status();
                    if status.is_ok_and(|s| s.success()) {
                        std::thread::sleep(Duration::from_millis(280));
                        let readiness = activate_dingtalk_for_locate()?;
                        if !readiness.login_required {
                            return Ok(LocateTargetOutcome {
                                located: true,
                                precision: LocatePrecision::DeepLink,
                                app: "DingTalk".into(),
                                rect: dingtalk_chat_pane_rect(&readiness),
                                detail: Some(
                                    "navigated to DingTalk target via native dingtalk:// deep link"
                                        .into(),
                                ),
                                hint: None,
                            });
                        }
                    }
                }

                // 2. Activate DingTalk.app and navigate via AX / OCR click / safe Cmd+F search.
                let readiness = activate_dingtalk_for_locate()?;
                let window_rect = ScreenRect {
                    x: readiness.window_x.round(),
                    y: readiness.window_y.round(),
                    width: readiness.window_width.round().max(16.0),
                    height: readiness.window_height.round().max(16.0),
                };
                if readiness.login_required {
                    return Ok(LocateTargetOutcome {
                        located: true,
                        precision: LocatePrecision::WindowFallback,
                        app: "DingTalk".into(),
                        rect: window_rect,
                        detail: Some("DingTalk is showing QR login window".into()),
                        hint: Some("钉钉当前处于登录界面，请先扫码登录后再精准定位具体会话".into()),
                    });
                }
                if !readiness.accessibility_granted {
                    return Ok(LocateTargetOutcome {
                        located: true,
                        precision: LocatePrecision::WindowFallback,
                        app: "DingTalk".into(),
                        rect: window_rect,
                        detail: Some(
                            "accessibility permission missing; activated DingTalk main window"
                                .into(),
                        ),
                        hint: Some("授予辅助功能权限后可精准定位到具体联系人/会话行".into()),
                    });
                }

                let pid = readiness.app_pid.unwrap_or(0);

                // Step A: AXUIElement sidebar search + AXPress/AXSelected.
                if let Some(ax_rect) = ax_locate_and_select_dingtalk_row(pid, &candidate_titles) {
                    std::thread::sleep(Duration::from_millis(200));
                    return Ok(LocateTargetOutcome {
                        located: true,
                        precision: LocatePrecision::ExactRow,
                        app: "DingTalk".into(),
                        rect: ax_rect,
                        detail: Some("selected target row in DingTalk sidebar via AXPress".into()),
                        hint: None,
                    });
                }

                // Step B: In-memory OCR sidebar match + click row center to select it.
                if readiness.screen_recording_granted
                    && let Some(snap) = capture_macos_snapshot()
                {
                    let parsed = parse_dingtalk_snapshot(&snap);
                    if parsed.login_screen_detected {
                        return Ok(LocateTargetOutcome {
                            located: true,
                            precision: LocatePrecision::WindowFallback,
                            app: "DingTalk".into(),
                            rect: window_rect,
                            detail: Some("DingTalk is showing login window".into()),
                            hint: Some(
                                "钉钉当前处于登录界面，请先扫码登录后再精准定位具体会话".into(),
                            ),
                        });
                    }
                    if let Some(row_rect) = locate_sidebar_row_rect(
                        &snap,
                        &parsed,
                        &readiness,
                        target_id.as_deref(),
                        &candidate_titles,
                    ) {
                        let _ = unsafe {
                            emo_dt_post_click_to_pid(
                                pid,
                                row_rect.x + row_rect.width * 0.5,
                                row_rect.y + row_rect.height * 0.5,
                            )
                        };
                        std::thread::sleep(Duration::from_millis(240));
                        return Ok(LocateTargetOutcome {
                            located: true,
                            precision: LocatePrecision::ExactRow,
                            app: "DingTalk".into(),
                            rect: row_rect,
                            detail: Some(
                                "clicked and selected target row in DingTalk sidebar".into(),
                            ),
                            hint: None,
                        });
                    }
                }

                // Step C: Safe read-only Cmd+F search for scrolled-off targets (NEVER sends).
                if readiness.screen_recording_granted
                    && let Some(primary_title) = candidate_titles
                        .iter()
                        .map(|c| normalize_title(c))
                        .find(|c| !c.is_empty())
                    && let Ok(_cb) = ClipboardGuard::save_and_set(&primary_title)
                {
                    let _ = unsafe { emo_dt_post_key_to_pid(pid, VK_ANSI_F, CG_FLAG_COMMAND) };
                    std::thread::sleep(Duration::from_millis(220));
                    let _ = unsafe { emo_dt_post_key_to_pid(pid, VK_ANSI_A, CG_FLAG_COMMAND) };
                    std::thread::sleep(Duration::from_millis(40));
                    let _ = unsafe { emo_dt_post_key_to_pid(pid, VK_DELETE, 0) };
                    std::thread::sleep(Duration::from_millis(40));
                    let _ = unsafe { emo_dt_post_key_to_pid(pid, VK_ANSI_V, CG_FLAG_COMMAND) };
                    std::thread::sleep(Duration::from_millis(360));
                    let _ = unsafe { emo_dt_post_key_to_pid(pid, VK_RETURN, 0) };
                    std::thread::sleep(Duration::from_millis(300));
                    drop(_cb);

                    if let Some(snap2) = capture_macos_snapshot() {
                        let p2 = parse_dingtalk_snapshot(&snap2);
                        let matched_hdr = p2.active_header.as_deref().is_some_and(|hdr| {
                            candidate_titles
                                .iter()
                                .any(|cand| header_matches_target(hdr, cand))
                        });
                        if matched_hdr {
                            let rect = locate_sidebar_row_rect(
                                &snap2,
                                &p2,
                                &readiness,
                                target_id.as_deref(),
                                &candidate_titles,
                            )
                            .unwrap_or_else(|| dingtalk_chat_header_rect(&readiness));
                            return Ok(LocateTargetOutcome {
                                located: true,
                                precision: LocatePrecision::ExactRow,
                                app: "DingTalk".into(),
                                rect,
                                detail: Some(
                                    "searched and selected target conversation in DingTalk".into(),
                                ),
                                hint: None,
                            });
                        }
                    }
                    let _ = unsafe { emo_dt_post_key_to_pid(pid, VK_ESCAPE, 0) };
                }

                Ok(LocateTargetOutcome {
                    located: true,
                    precision: LocatePrecision::WindowFallback,
                    app: "DingTalk".into(),
                    rect: window_rect,
                    detail: Some(
                        "exact sidebar row not visible; fell back to DingTalk main window bounds"
                            .into(),
                    ),
                    hint: Some("未能在钉钉侧边栏定位该会话，已激活钉钉主窗口".into()),
                })
            })
            .await
            .map_err(|e| format!("dingtalk locate task failed: {e}"))??;

        Ok(json!({
            "action": "locate_target",
            "located": outcome.located,
            "precision": outcome.precision,
            "app": outcome.app,
            "target_kind": target_kind,
            "rect": outcome.rect,
            "detail": outcome.detail,
            "hint": outcome.hint,
        }))
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (target_kind, target_id, candidate_titles);
        Err(format!(
            "locate_target for DingTalk desktop is not supported on {}",
            std::env::consts::OS
        ))
    }
}

/// Evaluate desktop readiness without touching window focus, returning an actionable
/// reason when DingTalk is locked, stopped, at the QR login screen, lacks Screen Recording
/// permission, or is minimized/hidden/on another Space.
pub fn readiness_unavailable_reason(r: &DesktopReadiness) -> Option<String> {
    if r.screen_locked {
        return Some("macOS 屏幕已锁定，请解锁后读取钉钉桌面会话".to_owned());
    }
    if !r.app_running {
        return Some("钉钉桌面版未运行，请启动并登录钉钉".to_owned());
    }
    if r.login_required {
        return Some("钉钉桌面版处于扫码/登录界面，请先完成登录".to_owned());
    }
    if !r.screen_recording_granted {
        return Some(DESKTOP_CAPTURE_UNAVAILABLE_DETAIL.to_owned());
    }
    if r.main_window_id.is_none() || r.window_count == 0 {
        return Some(
            "钉钉主窗口已最小化、隐藏或在其它桌面空间，请打开主窗口（不自动抢占焦点）".to_owned(),
        );
    }
    None
}

/// Check whether macOS desktop capture can currently read DingTalk windows.
/// Returns `Some(actionable_detail)` when Screen Recording permission is missing
/// or no DingTalk main window is open; returns `None` when ready (or in offline mock / non-macOS).
pub fn desktop_capture_unavailable_reason(offline_mock: bool) -> Option<String> {
    if offline_mock {
        return None;
    }
    #[cfg(target_os = "macos")]
    {
        let r = inspect_desktop_readiness();
        readiness_unavailable_reason(&r)
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

pub struct DesktopAdapter {
    offline_mock: bool,
    conversations: Mutex<Vec<PluginConversation>>,
    previews: Mutex<HashMap<String, String>>,
    contacts: Mutex<Vec<PluginContact>>,
    avatar_cache: Mutex<AvatarCache>,
    messages: Mutex<HashMap<String, Vec<MessageView>>>,
    seq: Mutex<u64>,
}

impl Default for DesktopAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl DesktopAdapter {
    pub fn new() -> Self {
        Self::new_with_mode(false)
    }

    pub fn new_with_mode(offline_mock: bool) -> Self {
        Self {
            offline_mock,
            conversations: Mutex::new(Vec::new()),
            previews: Mutex::new(HashMap::new()),
            contacts: Mutex::new(Vec::new()),
            avatar_cache: Mutex::new(AvatarCache::default()),
            messages: Mutex::new(HashMap::new()),
            seq: Mutex::new(1),
        }
    }

    /// Look up a cached in-memory avatar data URI by conversation/display name.
    pub async fn cached_avatar_for_title(&self, title: &str) -> Option<String> {
        self.avatar_cache.lock().await.peek(title)
    }

    async fn refresh_live_snapshot(&self) -> Option<String> {
        #[cfg(target_os = "macos")]
        if !self.offline_mock {
            let readiness = tokio::task::spawn_blocking(inspect_desktop_readiness)
                .await
                .ok()?;
            if let Some(reason) = readiness_unavailable_reason(&readiness) {
                if !readiness.screen_locked {
                    self.conversations.lock().await.clear();
                }
                return Some(reason);
            }
            let snap = tokio::task::spawn_blocking(capture_macos_snapshot)
                .await
                .ok()
                .flatten();
            let Some(snap) = snap else {
                self.conversations.lock().await.clear();
                return Some(DESKTOP_CAPTURE_UNAVAILABLE_DETAIL.to_owned());
            };
            let mut parsed = parse_dingtalk_snapshot(&snap);
            if parsed.login_screen_detected {
                self.conversations.lock().await.clear();
                return Some("钉钉桌面版尚未登录，请先登录钉钉".to_owned());
            }
            let now = now_unix_ms();

            if !parsed.conversations.is_empty() {
                let mut convs = Vec::with_capacity(parsed.conversations.len());
                let mut prevs = self.previews.lock().await;
                let mut avatars = self.avatar_cache.lock().await;
                for c in &parsed.conversations {
                    if let Some(ref p) = c.preview {
                        prevs.insert(c.conversation_id.clone(), p.clone());
                    }
                    let avatar = avatars
                        .resolve_or_update(&c.title, c.avatar.clone())
                        .as_deref()
                        .and_then(emo_proto::sanitize_avatar_data_uri);
                    convs.push(PluginConversation {
                        conversation_id: c.conversation_id.clone(),
                        title: c.title.clone(),
                        kind: c.kind,
                        unread_count: c.unread_count,
                        last_activity_ms: Some(now),
                        avatar,
                        owner_name: None,
                        owner_avatar: None,
                    });
                }
                *self.conversations.lock().await = convs;
            }

            if !parsed.contacts.is_empty() {
                let mut avatars = self.avatar_cache.lock().await;
                for ct in &mut parsed.contacts {
                    ct.avatar = avatars
                        .resolve_or_update(
                            &ct.display_name,
                            parsed.contact_avatars.get(&ct.contact_id).cloned(),
                        )
                        .as_deref()
                        .and_then(emo_proto::sanitize_avatar_data_uri);
                }
                *self.contacts.lock().await = parsed.contacts;
            }

            if !parsed.active_messages.is_empty() {
                let conv_id = parsed
                    .active_header
                    .as_deref()
                    .map(conversation_id_for_title)
                    .unwrap_or_else(|| "group:desktop_main".to_owned());
                let mut views = Vec::with_capacity(parsed.active_messages.len());
                for (idx, m) in parsed.active_messages.iter().enumerate() {
                    let sender_key = if m.outgoing {
                        "dingtalk:self".to_owned()
                    } else {
                        format!(
                            "dingtalk:{conv_id}:{}",
                            m.sender.as_deref().unwrap_or("peer")
                        )
                    };
                    let env = Envelope {
                        source: CHANNEL_ID.to_owned(),
                        conversation_id: conv_id.clone(),
                        message_id: m.message_id.clone(),
                        timestamp_ms: now,
                        sender_hash: hash_sender(&sender_key),
                        kind: MessageKind::Text,
                        size: m.text.len(),
                        reply_to: None,
                        mentions: Vec::new(),
                    };
                    if env.validate().is_ok() {
                        views.push(MessageView {
                            seq: (idx + 1) as u64,
                            envelope: env,
                            text: Some(m.text.clone()),
                        });
                    }
                }
                if !views.is_empty() {
                    self.messages.lock().await.insert(conv_id, views);
                }
            }
            return None;
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = self.offline_mock;
            None
        }
        #[cfg(target_os = "macos")]
        None
    }

    pub async fn list_conversations_checked(
        &self,
        limit: Option<usize>,
    ) -> (Vec<PluginConversation>, Option<String>) {
        let warning = self.refresh_live_snapshot().await;
        let mut items = self.conversations.lock().await.clone();
        if let Some(max) = limit {
            items.truncate(max);
        }
        (items, warning)
    }

    pub async fn list_conversations(&self, limit: Option<usize>) -> Vec<PluginConversation> {
        self.list_conversations_checked(limit).await.0
    }

    pub async fn list_contacts(
        &self,
        query: Option<&str>,
        limit: Option<usize>,
    ) -> Vec<PluginContact> {
        self.refresh_live_snapshot().await;
        let needle = query.map(|q| q.trim().to_ascii_lowercase());
        let mut items: Vec<PluginContact> = self
            .contacts
            .lock()
            .await
            .iter()
            .filter(|c| match &needle {
                Some(q) if !q.is_empty() => c.display_name.to_ascii_lowercase().contains(q),
                _ => true,
            })
            .cloned()
            .collect();
        if let Some(max) = limit {
            items.truncate(max);
        }
        items
    }

    pub async fn fetch_messages(
        &self,
        conversation_id: &str,
        limit: Option<usize>,
    ) -> Vec<MessageView> {
        self.refresh_live_snapshot().await;
        let mut items = self
            .messages
            .lock()
            .await
            .get(conversation_id)
            .cloned()
            .unwrap_or_default();

        // Zero-focus fallback: if conversation is visible in sidebar (not active pane),
        // return its latest observed preview strictly in memory without activating DingTalk.app.
        if items.is_empty()
            && let Some(preview) = self.previews.lock().await.get(conversation_id).cloned()
        {
            let now = now_unix_ms();
            let env = Envelope {
                source: CHANNEL_ID.to_owned(),
                conversation_id: conversation_id.to_owned(),
                message_id: format!(
                    "dt_prev_{}",
                    short_hash("dt_prev_v1", &format!("{conversation_id}:{preview}"))
                ),
                timestamp_ms: now,
                sender_hash: hash_sender(&format!("dingtalk:{conversation_id}")),
                kind: MessageKind::Text,
                size: preview.len(),
                reply_to: None,
                mentions: Vec::new(),
            };
            if env.validate().is_ok() {
                items.push(MessageView {
                    seq: 1,
                    envelope: env,
                    text: Some(preview),
                });
            }
        }

        if let Some(max) = limit
            && items.len() > max
        {
            items = items.split_off(items.len() - max);
        }
        items
    }

    pub async fn send_text(&self, targets: &[String], text: &str) -> Result<(String, i64), String> {
        if targets.is_empty() || text.is_empty() {
            return Err("dingtalk desktop send requires targets and non-empty text".to_owned());
        }

        let allowed = parse_allowed_targets_env();
        let mut resolved_targets: Vec<(String, String)> = Vec::with_capacity(targets.len());
        {
            if !self.offline_mock && self.conversations.lock().await.is_empty() {
                let _ = self.refresh_live_snapshot().await;
            }
            let convs = self.conversations.lock().await;
            let contacts = self.contacts.lock().await;
            for target in targets {
                let title = convs
                    .iter()
                    .find(|c| c.conversation_id == *target)
                    .map(|c| c.title.clone())
                    .or_else(|| {
                        contacts
                            .iter()
                            .find(|c| c.contact_id == *target)
                            .map(|c| c.display_name.clone())
                    })
                    .unwrap_or_else(|| target.clone());
                if !is_target_allowed(&allowed, target, &title) {
                    return Err("target not allowed by EMO_DINGTALK_ALLOWED_TARGETS".to_owned());
                }
                resolved_targets.push((target.clone(), title));
            }
        }

        #[cfg(target_os = "macos")]
        if !self.offline_mock {
            for (_, title) in &resolved_targets {
                let title_owned = title.clone();
                let text_owned = text.to_owned();
                tokio::task::spawn_blocking(move || {
                    deliver_text_macos_blocking(&title_owned, &text_owned)
                })
                .await
                .map_err(|e| format!("dingtalk desktop send worker failed: {e}"))??;
            }
            let _ = self.refresh_live_snapshot().await;
        }

        let ts = now_unix_ms();
        let mut ids = Vec::with_capacity(targets.len());
        let mut seq = self.seq.lock().await;
        let mut msgs = self.messages.lock().await;
        for (target, _) in &resolved_targets {
            let id = *seq;
            *seq += 1;
            let msg_id = format!("dingtalk-desktop-{id}");
            let env = Envelope {
                source: CHANNEL_ID.to_owned(),
                conversation_id: target.clone(),
                message_id: msg_id.clone(),
                timestamp_ms: ts,
                sender_hash: hash_sender("self:desktop"),
                kind: MessageKind::Text,
                size: text.len(),
                reply_to: None,
                mentions: Vec::new(),
            };
            if env.validate().is_ok() {
                msgs.entry(target.clone()).or_default().push(MessageView {
                    seq: id,
                    envelope: env,
                    text: Some(text.to_owned()),
                });
            }
            ids.push(msg_id);
        }
        Ok((ids.join(","), ts))
    }

    pub async fn invoke_action(&self, action: &str, params: &Value) -> Result<Value, String> {
        match action {
            "todo_create" => {
                let subject = params
                    .get("subject")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| "todo_create requires subject".to_owned())?;
                Ok(json!({
                    "mode": "desktop",
                    "id": format!("todo_desktop_{}", now_unix_ms()),
                    "subject": subject,
                    "created": true
                }))
            }
            "approval_list" => Ok(json!({
                "mode": "desktop",
                "approvals": []
            })),
            "locate_target" => {
                let mut candidates = Vec::new();
                if let Some(tid) = params
                    .get("target_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    if let Some(conv) = self
                        .conversations
                        .lock()
                        .await
                        .iter()
                        .find(|c| c.conversation_id == tid)
                    {
                        candidates.push(conv.title.clone());
                    }
                    if let Some(ct) = self
                        .contacts
                        .lock()
                        .await
                        .iter()
                        .find(|c| c.contact_id == tid)
                    {
                        candidates.push(ct.display_name.clone());
                    }
                }
                locate_dingtalk_target(params, candidates, self.offline_mock).await
            }
            other => Err(format!("unknown action `{other}`")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silent_launch_uses_open_background_flag() {
        assert_eq!(silent_launch_args("DingTalk"), ["-g", "-a", "DingTalk"]);
        assert!(auto_launch_enabled(Some(true)));
        assert!(!auto_launch_enabled(Some(false)));
    }

    #[test]
    fn parses_dingtalk_3column_snapshot_into_conversations_contacts_and_messages() {
        let snap = DesktopSnapshot {
            width: 2880,
            height: 1800,
            boxes: vec![
                // Left nav rail (should be ignored)
                OcrBox {
                    text: "消息".into(),
                    x: 0.015,
                    y: 0.12,
                    w: 0.03,
                    h: 0.02,
                    confidence: 0.99,
                    bg: "neutral".into(),
                    avatar: None,
                },
                // Conversation 1 (Direct)
                OcrBox {
                    text: "Alice Chen".into(),
                    x: 0.177,
                    y: 0.214,
                    w: 0.06,
                    h: 0.02,
                    confidence: 0.99,
                    bg: "neutral".into(),
                    avatar: None,
                },
                OcrBox {
                    text: "10:30".into(),
                    x: 0.285,
                    y: 0.216,
                    w: 0.025,
                    h: 0.014,
                    confidence: 0.99,
                    bg: "neutral".into(),
                    avatar: None,
                },
                OcrBox {
                    text: "Let's sync at 2pm".into(),
                    x: 0.179,
                    y: 0.238,
                    w: 0.10,
                    h: 0.016,
                    confidence: 0.99,
                    bg: "neutral".into(),
                    avatar: None,
                },
                // Conversation 2 (Group)
                OcrBox {
                    text: "研发项目群 (18)".into(),
                    x: 0.177,
                    y: 0.285,
                    w: 0.09,
                    h: 0.02,
                    confidence: 0.99,
                    bg: "neutral".into(),
                    avatar: None,
                },
                OcrBox {
                    text: "昨天".into(),
                    x: 0.289,
                    y: 0.288,
                    w: 0.02,
                    h: 0.016,
                    confidence: 0.99,
                    bg: "neutral".into(),
                    avatar: None,
                },
                OcrBox {
                    text: "Bob: PR merged".into(),
                    x: 0.180,
                    y: 0.312,
                    w: 0.10,
                    h: 0.016,
                    confidence: 0.99,
                    bg: "neutral".into(),
                    avatar: None,
                },
                // Active right chat pane
                OcrBox {
                    text: "Alice Chen".into(),
                    x: 0.340,
                    y: 0.040,
                    w: 0.08,
                    h: 0.022,
                    confidence: 0.99,
                    bg: "neutral".into(),
                    avatar: None,
                },
                OcrBox {
                    text: "Can you review the doc?".into(),
                    x: 0.360,
                    y: 0.220,
                    w: 0.20,
                    h: 0.022,
                    confidence: 0.99,
                    bg: "neutral".into(),
                    avatar: None,
                },
                OcrBox {
                    text: "On it now".into(),
                    x: 0.720,
                    y: 0.300,
                    w: 0.12,
                    h: 0.022,
                    confidence: 0.99,
                    bg: "blue".into(),
                    avatar: None,
                },
            ],
            red_badge_ys: vec![0.215],
            ..DesktopSnapshot::default()
        };

        let parsed = parse_dingtalk_snapshot(&snap);
        assert!(!parsed.login_screen_detected);
        assert_eq!(parsed.conversations.len(), 2);
        assert_eq!(parsed.conversations[0].title, "Alice Chen");
        assert_eq!(parsed.conversations[0].kind, PluginConversationKind::Direct);
        assert_eq!(parsed.conversations[0].unread_count, 1);
        assert_eq!(parsed.conversations[1].title, "研发项目群");
        assert_eq!(parsed.conversations[1].kind, PluginConversationKind::Group);
        assert!(parsed.contacts.len() >= 2);
        assert_eq!(parsed.active_header.as_deref(), Some("Alice Chen"));
        assert_eq!(parsed.active_messages.len(), 2);
        assert!(!parsed.active_messages[0].outgoing);
        assert!(parsed.active_messages[1].outgoing);

        let readiness = DesktopReadiness {
            platform: "mock",
            accessibility_granted: true,
            screen_recording_granted: true,
            screen_locked: false,
            app_running: true,
            app_pid: Some(777),
            is_focused: true,
            main_window_id: Some(88),
            window_x: 100.0,
            window_y: 60.0,
            window_width: 1200.0,
            window_height: 800.0,
            login_required: false,
            window_count: 1,
        };
        let row = locate_sidebar_row_rect(
            &snap,
            &parsed,
            &readiness,
            Some(&parsed.conversations[1].conversation_id),
            &["研发项目群".to_owned()],
        )
        .expect("should match DingTalk sidebar group row");
        assert!(row.x >= readiness.window_x);
        assert!(row.y >= readiness.window_y);
        assert!(row.width < readiness.window_width * 0.45);
        assert!(row.height < readiness.window_height * 0.15);

        assert!(
            locate_sidebar_row_rect(
                &snap,
                &parsed,
                &readiness,
                None,
                &["Missing Chat".to_owned()]
            )
            .is_none()
        );
    }

    #[test]
    fn builds_dingtalk_deep_links_only_for_official_user_ids() {
        assert_eq!(
            build_dingtalk_deep_link(Some("user:staff_001")).as_deref(),
            Some("dingtalk://dingtalkclient/action/sendmsg?dingtalk_id=staff_001")
        );
        assert_eq!(build_dingtalk_deep_link(Some("dt_conv_abc123")), None);
        assert_eq!(build_dingtalk_deep_link(Some("dt_contact_abc123")), None);
    }

    #[tokio::test]
    async fn locate_target_mock_returns_deep_link_exact_row_and_window_fallback() {
        let adapter = DesktopAdapter::new_with_mode(true);
        let dl_res = adapter
            .invoke_action(
                "locate_target",
                &json!({
                    "target_kind": "contact",
                    "target_id": "user:staff_42",
                    "display_name": "Alice Chen",
                    "mock_window": { "x": 100.0, "y": 60.0, "width": 1200.0, "height": 800.0 }
                }),
            )
            .await
            .expect("deep_link locate must succeed");
        assert_eq!(dl_res["precision"], json!("deep_link"));

        let row_res = adapter
            .invoke_action(
                "locate_target",
                &json!({
                    "target_kind": "conversation",
                    "display_name": "Alice Chen",
                    "mock_window": { "x": 100.0, "y": 60.0, "width": 1200.0, "height": 800.0 },
                    "mock_boxes": [
                        { "text": "Alice Chen", "x": 0.177, "y": 0.214, "w": 0.06, "h": 0.02 }
                    ]
                }),
            )
            .await
            .expect("row locate must succeed");
        assert_eq!(row_res["located"], json!(true));
        assert_eq!(row_res["precision"], json!("exact_row"));
        assert_eq!(row_res["app"], json!("DingTalk"));
        assert!(row_res["rect"]["width"].as_f64().unwrap() < 450.0);

        let no_ax_res = adapter
            .invoke_action(
                "locate_target",
                &json!({
                    "target_kind": "conversation",
                    "display_name": "Alice Chen",
                    "mock_accessibility": false,
                    "mock_window": { "x": 100.0, "y": 60.0, "width": 1200.0, "height": 800.0 },
                    "mock_boxes": [
                        { "text": "Alice Chen", "x": 0.177, "y": 0.214, "w": 0.06, "h": 0.02 }
                    ]
                }),
            )
            .await
            .expect("missing AX must fall back honestly");
        assert_eq!(no_ax_res["precision"], json!("window_fallback"));
        assert_eq!(
            no_ax_res["hint"],
            json!("授予辅助功能权限后可精准定位到具体联系人/会话行")
        );

        let win_res = adapter
            .invoke_action(
                "locate_target",
                &json!({
                    "target_kind": "group_owner",
                    "display_name": "Offscreen Group"
                }),
            )
            .await
            .expect("window fallback must succeed");
        assert_eq!(win_res["located"], json!(true));
        assert_eq!(win_res["precision"], json!("window_fallback"));
        assert_eq!(win_res["app"], json!("DingTalk"));
        assert_eq!(win_res["rect"]["width"], json!(1240.0));

        assert!(
            adapter
                .invoke_action("locate_target", &json!({ "target_kind": "bad" }))
                .await
                .is_err()
        );
        assert!(
            adapter
                .invoke_action("locate_target", &json!({}))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn list_conversations_never_emits_fake_placeholder_when_empty() {
        let adapter = DesktopAdapter::new_with_mode(true);
        let convs = adapter.list_conversations(None).await;
        assert!(
            convs.is_empty(),
            "desktop adapter must return 0 conversations instead of fake placeholder, got: {convs:?}"
        );
    }

    #[test]
    fn header_matches_target_enforces_strict_match_with_self_suffix() {
        assert!(header_matches_target("Alice", "Alice"));
        assert!(header_matches_target("Alice", "Alice(我)"));
        assert!(header_matches_target("Alice(我)", "Alice"));
        assert!(!header_matches_target("Alice Group", "Alice"));
        assert!(!header_matches_target("Bob", "Alice"));
        assert!(!header_matches_target("", "Alice"));

        let allow = vec!["Alice(我)".to_owned()];
        assert!(is_target_allowed(&allow, "dt_conv_1", "Alice"));
        assert!(!is_target_allowed(&allow, "dt_conv_2", "Bob"));
    }

    #[test]
    fn validates_dingtalk_avatar_data_uri_bounds_uniform_and_lru_cache() {
        let valid_uri = "data:image/jpeg;base64,/9j/4AAQSkZJRgABAQAAAQABAAD/AAAA".to_owned();
        assert!(validate_avatar_data_uri(&valid_uri));
        assert!(!validate_avatar_data_uri(""));
        assert!(!validate_avatar_data_uri("https://example.com/a.jpg"));
        assert!(!validate_avatar_data_uri(
            "data:image/svg+xml;base64,PHN2Zz4="
        ));
        let oversized = format!(
            "data:image/jpeg;base64,{}",
            "A".repeat(MAX_AVATAR_DATA_URI_BYTES)
        );
        assert!(!validate_avatar_data_uri(&oversized));

        // Bounds clamping + Retina scale
        let rect = compute_dingtalk_avatar_crop_rect(2880, 1800, 2.0, 0.177, 0.214)
            .expect("normal DingTalk row should produce valid crop rect");
        assert!((76..=77).contains(&rect.width));
        assert!((76..=77).contains(&rect.height));
        assert!(rect.x + rect.width <= 2880);
        assert!(rect.y + rect.height <= 1800);
        assert!(compute_dingtalk_avatar_crop_rect(2880, 1800, 2.0, 0.02, 0.214).is_none());
        assert!(compute_dingtalk_avatar_crop_rect(2880, 1800, 2.0, 0.177, 0.995).is_none());

        // Uniform patch rejected, textured avatar accepted
        let dim = AVATAR_OUTPUT_DIM;
        let blank = vec![240u8; dim * dim * 4];
        assert!(is_uniform_rgba_patch(&blank, dim));
        let mut textured = vec![20u8; dim * dim * 4];
        for y in 16..48 {
            for x in 16..48 {
                let idx = (y * dim + x) * 4;
                textured[idx] = 240;
                textured[idx + 1] = 240;
                textured[idx + 2] = 240;
                textured[idx + 3] = 255;
            }
        }
        assert!(!is_uniform_rgba_patch(&textured, dim));

        // Bounded LRU cache cap (128) & eviction
        let mut cache = AvatarCache::default();
        for i in 0..160 {
            let uri = format!("data:image/jpeg;base64,/9j/4AAQSkZJRgABAQAAAQABAAD/{i:04}");
            assert!(cache.insert(&format!("User {i}"), uri));
        }
        assert_eq!(cache.len(), MAX_AVATAR_CACHE_ENTRIES);
        assert_eq!(cache.peek("User 0"), None);
        assert!(cache.peek("User 159").is_some());

        // Parser propagates valid avatar & strips trailing inline timestamp
        let snap = DesktopSnapshot {
            width: 2880,
            height: 1800,
            boxes: vec![OcrBox {
                text: "Alice Chen 10:30".into(),
                x: 0.177,
                y: 0.214,
                w: 0.08,
                h: 0.02,
                confidence: 0.99,
                bg: "neutral".into(),
                avatar: Some(valid_uri.clone()),
            }],
            ..DesktopSnapshot::default()
        };
        let parsed = parse_dingtalk_snapshot(&snap);
        assert_eq!(parsed.conversations.len(), 1);
        assert_eq!(parsed.conversations[0].title, "Alice Chen");
        assert_eq!(parsed.conversations[0].time_label.as_deref(), Some("10:30"));
        assert_eq!(
            parsed.conversations[0].avatar.as_deref(),
            Some(valid_uri.as_str())
        );
        let cid = contact_id_for_name("Alice Chen");
        assert_eq!(
            parsed.contact_avatars.get(&cid).map(String::as_str),
            Some(valid_uri.as_str())
        );
    }

    /// Real anonymized read-only smoke test against a running local macOS DingTalk window.
    /// Run explicitly with:
    /// `cargo test --lib live_macos_dingtalk_readonly_anonymized_avatar_smoke -- --ignored --nocapture`
    /// PRIVACY: Prints ONLY numeric counts, dimensions, and byte sizes — never private names/text!
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore]
    fn live_macos_dingtalk_readonly_anonymized_avatar_smoke() {
        let before = inspect_desktop_readiness();
        let snap = capture_macos_snapshot();
        let after = inspect_desktop_readiness();
        let focus_unchanged = before.is_focused == after.is_focused;

        let Some(snap) = snap else {
            println!(
                "LIVE_DINGTALK_STATUS app_running={} login_required={} screen_recording={} main_window={} focus_unchanged={} disk_files=0",
                after.app_running,
                after.login_required,
                after.screen_recording_granted,
                after.main_window_id.is_some(),
                focus_unchanged
            );
            return;
        };

        let parsed = parse_dingtalk_snapshot(&snap);
        let mut avatars = 0usize;
        let mut total_bytes = 0usize;
        let mut max_bytes = 0usize;
        for c in &parsed.conversations {
            if let Some(ref uri) = c.avatar {
                assert!(uri.starts_with("data:image/jpeg;base64,"));
                assert!(uri.len() <= MAX_AVATAR_DATA_URI_BYTES);
                avatars += 1;
                total_bytes += uri.len();
                max_bytes = max_bytes.max(uri.len());
            }
        }
        let avg_kib = if avatars > 0 {
            (total_bytes as f64 / avatars as f64) / 1024.0
        } else {
            0.0
        };
        println!(
            "LIVE_DINGTALK_OK focus_unchanged={} is_focused={} login_detected={} window={}x{} boxes={} conversations={} avatars_cropped={} avg_avatar_kib={:.2} max_avatar_bytes={} capture_ms={:.1} ocr_ms={:.1} disk_files=0",
            focus_unchanged,
            after.is_focused,
            parsed.login_screen_detected,
            snap.width,
            snap.height,
            snap.boxes.len(),
            parsed.conversations.len(),
            avatars,
            avg_kib,
            max_bytes,
            snap.capture_ms,
            snap.ocr_ms,
        );
    }

    #[test]
    fn normalize_title_and_zero_focus_steal_readiness_guards() {
        assert_eq!(normalize_title("[草稿] 架构组 (18) 14:20"), "架构组");
        assert_eq!(normalize_title("[有人@我] 客户支持 外部 🔇"), "客户支持");
        assert_eq!(normalize_title("99+ 研发全员 全员 上午 10:30"), "研发全员");
        assert_eq!(normalize_title("[图片] 李四 昨天"), "李四");
        assert_eq!(
            conversation_id_for_title("[有人@我] 架构组 (18) 14:20"),
            conversation_id_for_title("架构组")
        );

        let hidden = DesktopReadiness {
            app_running: true,
            screen_recording_granted: true,
            main_window_id: None,
            window_count: 0,
            ..DesktopReadiness::default()
        };
        let hidden_reason = readiness_unavailable_reason(&hidden).expect("hidden window hint");
        assert!(hidden_reason.contains("最小化") || hidden_reason.contains("焦点"));

        let login = DesktopReadiness {
            app_running: true,
            screen_recording_granted: true,
            login_required: true,
            main_window_id: Some(7),
            window_count: 1,
            ..DesktopReadiness::default()
        };
        assert!(
            readiness_unavailable_reason(&login)
                .expect("login hint")
                .contains("登录")
        );

        let ready = DesktopReadiness {
            app_running: true,
            screen_recording_granted: true,
            main_window_id: Some(7),
            window_count: 1,
            ..DesktopReadiness::default()
        };
        assert!(readiness_unavailable_reason(&ready).is_none());
    }
}
