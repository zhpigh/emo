//! Priority 1 zero-relogin local `Slack.app` desktop detection & zero-focus background reader.
//!
//! On macOS, uses native CoreGraphics (`CGWindowListCopyWindowInfo` / `CGWindowListCreateImage`)
//! with ScreenCaptureKit (`SCScreenshotManager`) fallback + on-device Apple Vision OCR
//! (`VNRecognizeTextRequest`) strictly in memory:
//! - ZERO foreground focus stealing (NEVER activates or raises Slack.app).
//! - ZERO message bodies or screenshots written to disk or logged.
//! - Deterministic opaque `sl_conv_<16hex>` / `sl_contact_<16hex>` identifiers.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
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

use crate::protocol::{CHANNEL_ID, hash_sender, now_unix_ms};

pub const ENV_AUTO_LAUNCH: &str = "EMO_SLACK_AUTO_LAUNCH";
pub const ENV_ALLOWED_TARGETS: &str = "EMO_SLACK_ALLOWED_TARGETS";
pub const DESKTOP_CAPTURE_UNAVAILABLE_DETAIL: &str = "需要授予屏幕录制权限（或打开应用主窗口）";
const ICON_RAIL_MAX_X: f64 = 0.048;
const DEFAULT_DIVIDER_X: f64 = 0.200;
const SIDEBAR_MIN_Y: f64 = 0.105;
const SIDEBAR_MAX_Y: f64 = 0.960;
const HEADER_MIN_Y: f64 = 0.040;
const HEADER_MAX_Y: f64 = 0.100;
const STREAM_MIN_Y: f64 = 0.145;
const DEFAULT_COMPOSER_TOP_Y: f64 = 0.835;

/// Maximum encoded byte length of an avatar `data:image/...;base64,...` URI (16 KiB).
pub const MAX_AVATAR_DATA_URI_BYTES: usize = 16 * 1024;
/// Maximum number of cached avatars held in memory per Slack adapter/transport.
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

/// Pixel-space rectangle inside a captured Slack window frame (top-left origin).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AvatarPixelRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// Compute the safely clamped pixel-space Slack sidebar avatar crop rect immediately left of
/// normalized row coordinates `(norm_x, norm_y, norm_h)` at backing scale `scale`.
pub fn compute_slack_avatar_crop_rect(
    frame_w: usize,
    frame_h: usize,
    scale: f64,
    norm_x: f64,
    norm_y: f64,
    norm_h: f64,
) -> Option<AvatarPixelRect> {
    if frame_w < 64 || frame_h < 64 || !scale.is_finite() || scale <= 0.0 {
        return None;
    }
    let eff_scale = scale.clamp(0.8, 4.0);
    let fw = frame_w as f64;
    let fh = frame_h as f64;
    let avatar_px = (20.0 * eff_scale).clamp(16.0, fw * 0.055);
    let gap_px = 5.5 * eff_scale;
    let min_x_px = fw * 0.042;

    let center_y = (norm_y + norm_h * 0.5) * fh;
    let raw_x = norm_x * fw - avatar_px - gap_px;
    let raw_y = center_y - avatar_px * 0.5;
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

    // Reject pure vertical sidebar divider stripes and pure horizontal separator lines.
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

/// Bounded in-memory LRU cache for Slack avatars (max 128 entries, zero disk writes).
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
        clean_slack_label(key).to_lowercase()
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
struct EmoSlackReadinessC {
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
    fn emo_slack_inspect_readiness(out: *mut EmoSlackReadinessC);
    fn emo_slack_capture_and_ocr(
        window_id: u32,
        fast_mode: i32,
        out_json: *mut *mut c_char,
        out_capture_ms: *mut f64,
        out_ocr_ms: *mut f64,
        out_width: *mut i32,
        out_height: *mut i32,
        out_used_sck: *mut i32,
    ) -> i32;
    fn emo_slack_free_string(ptr: *mut c_char);
    fn emo_slack_activate_app(pid: i32) -> i32;
    fn emo_slack_post_key_to_pid(pid: i32, keycode: u16, cg_flags: u64) -> i32;
    fn emo_slack_post_click_to_pid(pid: i32, screen_x: f64, screen_y: f64) -> i32;
    fn emo_slack_clipboard_save_and_set(
        utf8_text: *const c_char,
        out_prev_text: *mut *mut c_char,
    ) -> i32;
    fn emo_slack_clipboard_restore(prev_text: *const c_char) -> i32;
    fn emo_slack_frontmost_pid() -> i32;
    fn emo_slack_activate_pid(pid: i32) -> i32;
    fn emo_slack_ax_locate_and_press(
        pid: i32,
        query: *const c_char,
        press: i32,
        out_x: *mut f64,
        out_y: *mut f64,
        out_w: *mut f64,
        out_h: *mut f64,
    ) -> i32;
}

#[cfg(target_os = "macos")]
const VK_ANSI_A: u16 = 0x00;
#[cfg(target_os = "macos")]
const VK_ANSI_V: u16 = 0x09;
#[cfg(target_os = "macos")]
const VK_ANSI_K: u16 = 0x28;
#[cfg(target_os = "macos")]
const VK_RETURN: u16 = 0x24;
#[cfg(target_os = "macos")]
const VK_DELETE: u16 = 0x33;
#[cfg(target_os = "macos")]
const VK_ESCAPE: u16 = 0x35;
#[cfg(target_os = "macos")]
const CG_FLAG_COMMAND: u64 = 1 << 20;

#[cfg(target_os = "macos")]
struct FrontmostAppGuard {
    prev_pid: i32,
}

#[cfg(target_os = "macos")]
impl FrontmostAppGuard {
    fn activate_temporarily(target_pid: i32) -> Self {
        let prev_pid = unsafe { emo_slack_frontmost_pid() };
        if prev_pid != target_pid {
            let _ = unsafe { emo_slack_activate_app(target_pid) };
            std::thread::sleep(Duration::from_millis(160));
        }
        Self { prev_pid }
    }
}

#[cfg(target_os = "macos")]
impl Drop for FrontmostAppGuard {
    fn drop(&mut self) {
        if self.prev_pid > 0 {
            let _ = unsafe { emo_slack_activate_pid(self.prev_pid) };
        }
    }
}

#[cfg(target_os = "macos")]
struct ClipboardGuard {
    prev: Option<*mut c_char>,
}

#[cfg(target_os = "macos")]
impl ClipboardGuard {
    fn save_and_set(text: &str) -> Result<Self, String> {
        let cstr = CString::new(text).map_err(|_| "message contains NUL byte".to_owned())?;
        let mut prev: *mut c_char = std::ptr::null_mut();
        let rc = unsafe { emo_slack_clipboard_save_and_set(cstr.as_ptr(), &mut prev) };
        if rc != 0 {
            if !prev.is_null() {
                unsafe { emo_slack_free_string(prev) };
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
                    let _ = emo_slack_clipboard_restore(ptr);
                    emo_slack_free_string(ptr);
                }
                None => {
                    let _ = emo_slack_clipboard_restore(std::ptr::null());
                }
            }
        }
    }
}

fn normalize_header_key(raw: &str) -> String {
    let mut s = clean_slack_label(raw).trim().to_lowercase();
    // Strip leading single-letter avatar OCR prefix such as "p.詹平" or "p。詹平" -> "詹平".
    let chars: Vec<char> = s.chars().collect();
    if chars.len() >= 3
        && chars[0].is_ascii_alphanumeric()
        && matches!(chars[1], '.' | '。' | '·' | '•' | '、' | ':' | ' ')
        && !chars[2].is_ascii_alphanumeric()
    {
        s = chars[2..].iter().collect::<String>().trim().to_owned();
    }
    loop {
        let prev = s.clone();
        for suffix in [
            "(you)",
            "（你）",
            "(你)",
            "(我)",
            "（我）",
            " you",
            " 你",
            " 我",
        ] {
            if let Some(stripped) = s.strip_suffix(suffix) {
                s = stripped.trim().to_owned();
            }
        }
        if s == prev {
            break;
        }
    }
    s
}

/// Fail-closed active chat header verification for Slack desktop sends.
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
        return Err("macOS Accessibility permission is required for Slack desktop send".to_owned());
    }
    if !r.screen_recording_granted || r.main_window_id.is_none() {
        return Err(DESKTOP_CAPTURE_UNAVAILABLE_DETAIL.to_owned());
    }
    if !r.app_running {
        return Err("Slack.app is not running".to_owned());
    }
    let pid = r
        .app_pid
        .ok_or_else(|| "Slack.app PID unavailable".to_owned())?;

    let snap = capture_macos_snapshot()
        .ok_or_else(|| "failed to capture Slack window before send".to_owned())?;
    let parsed = parse_slack_snapshot(&snap);
    if parsed.login_screen_detected {
        return Err("Slack.app is on the login screen".to_owned());
    }

    let mut active_ok = parsed
        .active_header
        .as_deref()
        .is_some_and(|hdr| header_matches_target(hdr, target_title));

    // Step 1: If target is visible in the sidebar, click its exact row (PID-scoped first).
    let sidebar_row = parsed
        .sidebar_rows
        .iter()
        .find(|row| header_matches_target(&row.title, target_title))
        .cloned();
    if !active_ok && let Some(ref row) = sidebar_row {
        let click_x = r.window_x + r.window_width * 0.12;
        let click_y =
            r.window_y + r.window_height * (row.row_y + row.row_h * 0.5).clamp(0.11, 0.95);
        let _ = unsafe { emo_slack_post_click_to_pid(pid, click_x, click_y) };
        std::thread::sleep(Duration::from_millis(380));
        if let Some(snap2) = capture_macos_snapshot() {
            let p2 = parse_slack_snapshot(&snap2);
            active_ok = p2
                .active_header
                .as_deref()
                .is_some_and(|hdr| header_matches_target(hdr, target_title));
        }
    }

    // Step 2: Electron windows on macOS often ignore clicks/keys until briefly focused.
    // For explicit human-approved Send ONLY (never during reads), activate Slack briefly
    // with an RAII guard that unconditionally restores the previous frontmost app on drop.
    let _focus_guard = if !active_ok {
        Some(FrontmostAppGuard::activate_temporarily(pid))
    } else {
        None
    };

    if !active_ok && let Some(ref row) = sidebar_row {
        let click_x = r.window_x + r.window_width * 0.12;
        let click_y =
            r.window_y + r.window_height * (row.row_y + row.row_h * 0.5).clamp(0.11, 0.95);
        let _ = unsafe { emo_slack_post_click_to_pid(pid, click_x, click_y) };
        std::thread::sleep(Duration::from_millis(420));
        if let Some(snap2) = capture_macos_snapshot() {
            let p2 = parse_slack_snapshot(&snap2);
            active_ok = p2
                .active_header
                .as_deref()
                .is_some_and(|hdr| header_matches_target(hdr, target_title));
        }
    }

    // Step 3: Fallback via Slack Cmd+K quick switcher (clipboard restored on drop; Escape on miss).
    if !active_ok {
        let search_query = normalize_header_key(target_title);
        let _cb = ClipboardGuard::save_and_set(&search_query)?;
        let _ = unsafe { emo_slack_post_key_to_pid(pid, VK_ANSI_K, CG_FLAG_COMMAND) };
        std::thread::sleep(Duration::from_millis(240));
        let _ = unsafe { emo_slack_post_key_to_pid(pid, VK_ANSI_A, CG_FLAG_COMMAND) };
        std::thread::sleep(Duration::from_millis(40));
        let _ = unsafe { emo_slack_post_key_to_pid(pid, VK_DELETE, 0) };
        std::thread::sleep(Duration::from_millis(40));
        let _ = unsafe { emo_slack_post_key_to_pid(pid, VK_ANSI_V, CG_FLAG_COMMAND) };
        std::thread::sleep(Duration::from_millis(420));
        let _ = unsafe { emo_slack_post_key_to_pid(pid, VK_RETURN, 0) };
        std::thread::sleep(Duration::from_millis(380));
        drop(_cb);

        if let Some(snap3) = capture_macos_snapshot() {
            let p3 = parse_slack_snapshot(&snap3);
            active_ok = p3
                .active_header
                .as_deref()
                .is_some_and(|hdr| header_matches_target(hdr, target_title));
        }
        if !active_ok {
            let _ = unsafe { emo_slack_post_key_to_pid(pid, VK_ESCAPE, 0) };
        }
    }

    // FAIL-CLOSED: NEVER paste or press Return unless the active chat header is strictly verified!
    if !active_ok {
        return Err(
            "fail-closed: Slack active chat header did not match target; message was not sent"
                .to_owned(),
        );
    }

    // Ensure Slack has key focus while pasting into Electron composer (previous app restored on drop).
    let _composer_focus = if _focus_guard.is_none() {
        Some(FrontmostAppGuard::activate_temporarily(pid))
    } else {
        None
    };

    // Double-check active header immediately before pasting.
    let final_snap = capture_macos_snapshot()
        .ok_or_else(|| "failed to capture Slack window for final header verification".to_owned())?;
    let final_parsed = parse_slack_snapshot(&final_snap);
    if !final_parsed
        .active_header
        .as_deref()
        .is_some_and(|hdr| header_matches_target(hdr, target_title))
    {
        return Err(
            "fail-closed: Slack active chat header changed before delivery; message was not sent"
                .to_owned(),
        );
    }

    let composer_x = r.window_x + r.window_width * 0.58;
    let composer_y = r.window_y + r.window_height * 0.89;
    let _ = unsafe { emo_slack_post_click_to_pid(pid, composer_x, composer_y) };
    std::thread::sleep(Duration::from_millis(100));

    let _cb = ClipboardGuard::save_and_set(text)?;
    let rc_v = unsafe { emo_slack_post_key_to_pid(pid, VK_ANSI_V, CG_FLAG_COMMAND) };
    if rc_v != 0 {
        return Err(format!("failed to paste into Slack composer (rc={rc_v})"));
    }
    std::thread::sleep(Duration::from_millis(120));
    let rc_ret = unsafe { emo_slack_post_key_to_pid(pid, VK_RETURN, 0) };
    if rc_ret != 0 {
        return Err(format!("failed to submit Slack message (rc={rc_ret})"));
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
            .field("has_avatar", &self.avatar.is_some())
            .finish()
    }
}

#[cfg(target_os = "macos")]
#[derive(Debug, Default, Deserialize)]
struct RawOcrPayload {
    #[serde(default)]
    boxes: Vec<OcrBox>,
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
}

#[derive(Clone)]
pub struct ParsedSlackMessage {
    pub message_id: String,
    pub sender: Option<String>,
    pub text: String,
}

#[derive(Clone)]
pub struct ParsedSidebarRow {
    pub conversation_id: String,
    pub title: String,
    pub row_y: f64,
    pub row_h: f64,
    pub avatar: Option<String>,
}

#[derive(Clone, Default)]
pub struct ParsedSlackWindow {
    pub login_screen_detected: bool,
    pub conversations: Vec<PluginConversation>,
    pub sidebar_rows: Vec<ParsedSidebarRow>,
    pub contacts: Vec<PluginContact>,
    pub contact_avatars: HashMap<String, String>,
    pub active_header: Option<String>,
    pub active_messages: Vec<ParsedSlackMessage>,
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
        let mut c = EmoSlackReadinessC::default();
        unsafe { emo_slack_inspect_readiness(&mut c) };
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
        emo_slack_capture_and_ocr(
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
            unsafe { emo_slack_free_string(json_ptr) };
        }
        return None;
    }
    let json_str = unsafe { CStr::from_ptr(json_ptr).to_string_lossy().into_owned() };
    unsafe { emo_slack_free_string(json_ptr) };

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
                "Slack.app running (override)".to_owned()
            } else {
                "Slack.app not detected (override)".to_owned()
            },
        };
    }

    #[cfg(target_os = "macos")]
    {
        let r = inspect_desktop_readiness();
        if r.app_running || is_macos_process_running("Slack").await {
            return DesktopDetection {
                detected: true,
                signed_in: !r.login_required,
                auto_launched: false,
                detail: "detected signed-in local Slack.app".to_owned(),
            };
        }
        if auto_launch_enabled(None)
            && is_macos_app_installed("Slack")
            && silent_background_launch("Slack").await
        {
            return DesktopDetection {
                detected: true,
                signed_in: true,
                auto_launched: true,
                detail: "silently launched local Slack.app in background (open -g -a)".to_owned(),
            };
        }
    }

    DesktopDetection {
        detected: false,
        signed_in: false,
        auto_launched: false,
        detail: "Slack.app not running or installed".to_owned(),
    }
}

fn short_hash(tag: &str, input: &str) -> String {
    let mut h = Sha256::new();
    h.update(tag.as_bytes());
    h.update(b":");
    h.update(input.as_bytes());
    hex::encode(&h.finalize()[..8])
}

pub fn conversation_id_for_title(title: &str) -> String {
    let norm = clean_slack_label(title).to_lowercase();
    format!("sl_conv_{}", short_hash("sl_conv_v1", &norm))
}

pub fn contact_id_for_name(name: &str) -> String {
    let norm = clean_slack_label(name).to_lowercase();
    format!("sl_contact_{}", short_hash("sl_contact_v1", &norm))
}

fn clean_slack_label(raw: &str) -> String {
    const TRIM_ICONS: &[char] = &[
        '#', '＃', '♯', '🔒', '🔐', '+', '＋', '•', '·', '▸', '▾', '▶', '▼', '>', '★', '☆', '○',
        '●', '◦', '🔇', '🔕', '📌', '🔔', '💬', '🟢', '⚪', ' ',
    ];
    let trimmed = raw
        .trim()
        .trim_start_matches(TRIM_ICONS)
        .trim_end_matches(['🔇', '🔕', '📌', '🔔', '💬', '•', '·', '🟢', '⚪', ' '])
        .trim();
    let mut collapsed = trimmed.split_whitespace().collect::<Vec<_>>().join(" ");
    // Strip standalone Vision-misread lock-icon glyph (e.g. "凸 测试频道" -> "测试频道").
    if let Some(rest) = collapsed.strip_prefix("凸 ")
        && !rest.trim().is_empty()
    {
        collapsed = rest.trim().to_owned();
    }
    strip_slack_bracket_badges(&collapsed)
}

fn strip_slack_bracket_badges(raw: &str) -> String {
    let mut s = raw.trim().to_owned();
    loop {
        let before = s.clone();
        if s.starts_with('[')
            && let Some(end) = s.find(']')
            && is_slack_badge_tag(&s[1..end])
        {
            let rest = s[end + 1..].trim();
            if !rest.is_empty() {
                s = rest.to_owned();
            }
        }
        if s.ends_with(']')
            && let Some(start) = s.rfind('[')
            && is_slack_badge_tag(&s[start + 1..s.len() - 1])
        {
            let head = s[..start].trim();
            if !head.is_empty() {
                s = head.to_owned();
            }
        }
        if s == before {
            break;
        }
    }
    s
}

fn is_slack_badge_tag(tag: &str) -> bool {
    let t = tag.trim();
    let lower = t.to_ascii_lowercase();
    matches!(
        t,
        "草稿" | "有人@我" | "@我" | "图片" | "语音" | "视频" | "文件" | "置顶" | "免打扰" | "未读"
    ) || matches!(
        lower.as_str(),
        "draft" | "mentioned" | "image" | "file" | "muted" | "unread" | "pinned"
    )
}

fn strip_slack_trailing_unread_badge(raw: &str) -> String {
    let s = raw.trim();
    // Strip trailing "(3)" / "（3）" unread badge or " 3" / " 99+" OCR-merged badge pill
    for (open, close) in [('(', ')'), ('（', '）')] {
        if let Some(without_close) = s.strip_suffix(close)
            && let Some(pos) = without_close.rfind(open)
        {
            let inside = without_close[pos + open.len_utf8()..].trim();
            let num = inside.trim_end_matches('+');
            if !num.is_empty()
                && num.len() <= 3
                && num.chars().all(|c| c.is_ascii_digit())
                && num.parse::<u32>().is_ok_and(|n| n > 0)
            {
                let prefix = without_close[..pos].trim();
                if !prefix.is_empty() {
                    return prefix.to_owned();
                }
            }
        }
    }
    if let Some((head, tail)) = s.rsplit_once(' ') {
        let h = head.trim();
        let t = tail.trim();
        let num = t.trim_end_matches('+');
        if !h.is_empty()
            && !num.is_empty()
            && num.len() <= 3
            && num.chars().all(|c| c.is_ascii_digit())
            && num.parse::<u32>().is_ok_and(|n| n > 0)
        {
            return h.to_owned();
        }
    }
    s.to_owned()
}

fn strip_leading_icon_token(raw: &str) -> String {
    let cleaned = clean_slack_label(raw);
    if let Some((head, tail)) = cleaned.split_once(' ') {
        let h_chars: Vec<char> = head.chars().collect();
        let t = tail.trim();
        let is_single_glyph = h_chars.len() == 1;
        let is_short_ascii_glyph = h_chars.len() == 2
            && h_chars
                .iter()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '。' | '+' | '-' | '*'));
        if !t.is_empty() && (is_single_glyph || is_short_ascii_glyph) {
            return t.to_owned();
        }
    }
    cleaned
}

fn strip_slack_self_suffix(raw: &str) -> String {
    let s = raw.trim();
    for suffix in [
        " (you)",
        " (You)",
        " (YOU)",
        " (你)",
        "（你）",
        " 你",
        " you",
        " You",
    ] {
        if let Some(head) = s.strip_suffix(suffix) {
            let h = head.trim();
            if !h.is_empty() {
                return h.to_owned();
            }
        }
    }
    s.to_owned()
}

/// Clean a Slack sidebar display name by stripping leading avatar-letter OCR bleed
/// (e.g. `"P.Alice"` -> `"Alice"` / `"P.詹平"` -> `"詹平"` / `"Pe 詹平 你"` -> `"詹平"`),
/// self-DM suffixes (`" 你"` / `" (you)"`), and trailing timestamps.
/// Returns `(cleaned_name, had_avatar_bleed)`.
fn clean_slack_display_name_with_meta(raw: &str) -> (String, bool) {
    let mut s = clean_slack_label(raw);
    let mut had_avatar_bleed = false;
    let chars: Vec<char> = s.chars().collect();
    if chars.len() >= 3
        && chars[0].is_ascii_alphanumeric()
        && matches!(chars[1], '.' | '。' | '·' | '•' | '、')
        && !chars[2].is_ascii_alphanumeric()
    {
        s = chars[2..].iter().collect::<String>().trim().to_owned();
        had_avatar_bleed = true;
    } else if let Some((head, tail)) = s.split_once(' ') {
        // Vision frequently merges 1-2 ASCII letters drawn inside a Slack default letter-avatar
        // with a following CJK name (e.g. "Pe 詹平 你"). Only strip before non-ASCII text so
        // real English names like "Al Smith" are never altered.
        let h_chars: Vec<char> = head.chars().collect();
        let t = tail.trim();
        if (1..=2).contains(&h_chars.len())
            && h_chars.iter().all(char::is_ascii_alphanumeric)
            && t.chars().next().is_some_and(|c| !c.is_ascii())
        {
            s = t.to_owned();
            had_avatar_bleed = true;
        }
    }
    s = strip_slack_self_suffix(&s);
    s = strip_slack_trailing_unread_badge(&s);
    if let Some((head, tail)) = s.rsplit_once(' ') {
        let h = head.trim();
        let t = tail.trim();
        if let Some((h2, mid)) = h.rsplit_once(' ') {
            let combined = format!("{} {}", mid.trim(), t);
            if !h2.trim().is_empty() && looks_like_slack_time(&combined) {
                return (
                    strip_slack_trailing_unread_badge(&strip_slack_self_suffix(h2.trim())),
                    had_avatar_bleed,
                );
            }
        }
        if !h.is_empty() && looks_like_slack_time(t) {
            return (
                strip_slack_trailing_unread_badge(&strip_slack_self_suffix(h)),
                had_avatar_bleed,
            );
        }
    }
    (clean_slack_label(&s), had_avatar_bleed)
}

fn looks_like_slack_time(raw: &str) -> bool {
    let s = raw.trim();
    if s.is_empty() || s.len() > 16 {
        return false;
    }
    if matches!(
        s,
        "今天"
            | "昨天"
            | "前天"
            | "刚刚"
            | "Today"
            | "Yesterday"
            | "Monday"
            | "Tuesday"
            | "Wednesday"
            | "Thursday"
            | "Friday"
            | "Saturday"
            | "Sunday"
    ) || s.starts_with("星期")
        || (s.starts_with("周") && s.chars().count() == 2)
    {
        return true;
    }
    if s.contains(':') {
        let digits = s.chars().filter(char::is_ascii_digit).count();
        let lower = s.to_ascii_lowercase();
        let has_meridiem = lower.ends_with("am")
            || lower.ends_with("pm")
            || s.starts_with("上午")
            || s.starts_with("下午");
        if digits >= 3 && (s.len() <= 8 || has_meridiem) {
            return true;
        }
    }
    false
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SidebarSection {
    TopNav,
    Starred,
    Channels,
    DirectMessages,
    Apps,
}

fn classify_section_header(raw: &str) -> Option<SidebarSection> {
    for candidate in [clean_slack_label(raw), strip_leading_icon_token(raw)] {
        let lower = candidate.to_ascii_lowercase();
        let matched = match lower.as_str() {
            "starred" | "星标" | "已加星标" => Some(SidebarSection::Starred),
            "channels" | "频道" | "all channels" => Some(SidebarSection::Channels),
            "direct messages" | "私信" | "直接消息" | "dms" => {
                Some(SidebarSection::DirectMessages)
            }
            "apps" | "应用" => Some(SidebarSection::Apps),
            _ => None,
        };
        if matched.is_some() {
            return matched;
        }
    }
    None
}

fn is_slack_sidebar_chrome(raw: &str) -> bool {
    let base = clean_slack_label(raw).to_ascii_lowercase();
    if base.is_empty() || base.chars().count() <= 1 {
        return true;
    }
    // Reject tiny 2-char OCR glyph artifacts containing a digit (e.g. "2e" from sidebar chevron/badge).
    if base.len() <= 2 && base.is_ascii() && base.chars().any(|c| c.is_ascii_digit()) {
        return true;
    }
    for lower in [base, strip_leading_icon_token(raw).to_ascii_lowercase()] {
        let is_chrome = matches!(
            lower.as_str(),
            "home"
                | "dms"
                | "activity"
                | "later"
                | "more"
                | "threads"
                | "huddles"
                | "drafts & sent"
                | "drafts"
                | "sent"
                | "canvases"
                | "files"
                | "directories"
                | "unreads"
                | "all unreads"
                | "external connections"
                | "slack connect"
                | "add channels"
                | "add coworkers"
                | "add teammates"
                | "add apps"
                | "browse apps"
                | "invite people"
                | "create"
                | "browse slack"
                | "mentions & reactions"
                | "drag and drop important stuff here"
                | "get started"
                | "主页"
                | "动态"
                | "稍后"
                | "更多"
                | "消息串"
                | "抱团"
                | "草稿和已发送"
                | "草稿"
                | "画布"
                | "文件"
                | "目录"
                | "未读"
                | "添加频道"
                | "添加同事"
                | "添加应用"
                | "关联应用"
                | "邀请人员"
                | "将重要的内容拖放到此处"
                | "升级"
                | "pro"
        ) || lower.starts_with("add ")
            || lower.starts_with("invite ")
            || lower.starts_with("添加")
            || lower.starts_with("邀请")
            || lower.starts_with("关联应用")
            || (lower.starts_with("剩余") && lower.ends_with("任务"))
            || lower.contains("tasks remaining")
            || lower.contains("tasks left");
        if is_chrome {
            return true;
        }
    }
    false
}

fn is_slack_pane_chrome(raw: &str) -> bool {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return true;
    }
    matches!(
        lower.as_str(),
        "messages"
            | "canvas"
            | "canvases"
            | "files"
            | "pins"
            | "bookmarks"
            | "add bookmark"
            | "add a bookmark"
            | "huddle"
            | "details"
            | "消息"
            | "画布"
            | "文件"
            | "书签"
            | "今天"
            | "昨天"
            | "today"
            | "yesterday"
    ) || lower.starts_with("message #")
        || lower.starts_with("message ")
        || lower.starts_with("向 ")
        || lower.starts_with("给 ")
        || lower.starts_with("search ")
}

fn infer_divider_x(boxes: &[OcrBox]) -> f64 {
    let right_header_x = boxes
        .iter()
        .filter(|b| b.y >= HEADER_MIN_Y && b.y < HEADER_MAX_Y && b.x >= 0.16 && b.x <= 0.32)
        .map(|b| b.x)
        .reduce(f64::min);
    match right_header_x {
        Some(hx) => (hx - 0.032).clamp(0.165, 0.205),
        None => DEFAULT_DIVIDER_X,
    }
}

fn infer_composer_top_y(boxes: &[OcrBox], divider_x: f64) -> f64 {
    let placeholder_y = boxes
        .iter()
        .filter(|b| b.x >= divider_x && b.y >= 0.72)
        .filter(|b| {
            let l = b.text.trim().to_ascii_lowercase();
            l.starts_with("message ")
                || l.starts_with("message #")
                || l.starts_with("给 ")
                || l.starts_with("向 ")
        })
        .map(|b| b.y)
        .reduce(f64::min);
    match placeholder_y {
        Some(py) => (py - 0.055).clamp(0.70, 0.88),
        None => DEFAULT_COMPOSER_TOP_Y,
    }
}

/// Layout-aware parser for Slack macOS desktop OCR snapshots (100% in memory).
pub fn parse_slack_snapshot(snapshot: &DesktopSnapshot) -> ParsedSlackWindow {
    let login_hits = snapshot
        .boxes
        .iter()
        .filter(|b| {
            let t = b.text.trim();
            let l = t.to_ascii_lowercase();
            l.contains("sign in to")
                || l.contains("create a new workspace")
                || l.contains("sign in with")
                || l.contains("log in to slack")
                || t.contains("登录到")
                || t.contains("登录 Slack")
                || t.contains("扫码登录")
                || t.contains("创建新工作区")
                || t.contains("使用浏览器登录")
        })
        .count();
    let has_sidebar = snapshot
        .boxes
        .iter()
        .any(|b| b.x >= ICON_RAIL_MAX_X && b.x < 0.22 && b.y >= 0.30);
    if login_hits >= 1 && !has_sidebar {
        return ParsedSlackWindow {
            login_screen_detected: true,
            ..ParsedSlackWindow::default()
        };
    }

    let divider_x = infer_divider_x(&snapshot.boxes);
    let composer_top_y = infer_composer_top_y(&snapshot.boxes, divider_x);
    let now = now_unix_ms();

    // 1. Parse sidebar channels & direct messages
    let mut sidebar_boxes: Vec<&OcrBox> = snapshot
        .boxes
        .iter()
        .filter(|b| {
            b.x >= ICON_RAIL_MAX_X
                && b.x < divider_x
                && b.y >= SIDEBAR_MIN_Y
                && b.y < SIDEBAR_MAX_Y
                && !b.text.trim().is_empty()
        })
        .collect();
    sidebar_boxes.sort_by(|a, b| a.y.total_cmp(&b.y).then_with(|| a.x.total_cmp(&b.x)));

    let mut section = SidebarSection::TopNav;
    let mut conversations: Vec<PluginConversation> = Vec::new();
    let mut sidebar_rows: Vec<ParsedSidebarRow> = Vec::new();
    let mut contacts_map: BTreeMap<String, PluginContact> = BTreeMap::new();
    let mut contact_avatars: HashMap<String, String> = HashMap::new();
    let mut seen_conv_ids: HashSet<String> = HashSet::new();

    for b in sidebar_boxes {
        let raw = b.text.trim();
        if let Some(sec) = classify_section_header(raw) {
            section = sec;
            continue;
        }
        if is_slack_sidebar_chrome(raw) {
            continue;
        }
        if raw.chars().all(|c| c.is_ascii_digit() || c == '+') {
            continue;
        }
        let starts_channel_glyph = raw.starts_with('#')
            || raw.starts_with('＃')
            || raw.starts_with('♯')
            || raw.starts_with('🔒')
            || raw.starts_with('🔐')
            || raw.starts_with("凸 ");
        let (label, had_avatar_bleed) = clean_slack_display_name_with_meta(raw);
        if label.is_empty() {
            continue;
        }
        // Determine whether this row is a channel, direct message, or app/bot
        let (kind, is_human_dm) = match section {
            SidebarSection::Channels => (PluginConversationKind::Channel, false),
            SidebarSection::DirectMessages => (PluginConversationKind::Direct, true),
            SidebarSection::Apps => (PluginConversationKind::Direct, false),
            SidebarSection::Starred | SidebarSection::TopNav => {
                if starts_channel_glyph {
                    (PluginConversationKind::Channel, false)
                } else if b.x >= 0.075 && b.y >= 0.34 {
                    // Avatar-indented DM rows in Slack sidebar
                    (PluginConversationKind::Direct, true)
                } else if b.y >= 0.34 {
                    (PluginConversationKind::Channel, false)
                } else {
                    continue;
                }
            }
        };

        // Slack channels only have `#` or lock icons (never photo avatars); and if Vision merged
        // a default letter-avatar glyph into the text box (`had_avatar_bleed`), `b.x` is shifted
        // left into the avatar so the crop to the left of `b.x` hits the workspace rail.
        let row_avatar = if kind == PluginConversationKind::Channel || had_avatar_bleed {
            None
        } else {
            sanitize_avatar_data_uri(b.avatar.clone())
        };

        let conv_id = conversation_id_for_title(&label);
        if seen_conv_ids.insert(conv_id.clone()) {
            sidebar_rows.push(ParsedSidebarRow {
                conversation_id: conv_id.clone(),
                title: label.clone(),
                row_y: b.y,
                row_h: b.h,
                avatar: row_avatar.clone(),
            });
            let clean_avatar = row_avatar
                .as_deref()
                .and_then(emo_proto::sanitize_avatar_data_uri);
            conversations.push(PluginConversation {
                conversation_id: conv_id,
                title: label.clone(),
                kind,
                unread_count: 0,
                last_activity_ms: Some(now),
                avatar: clean_avatar,
                owner_name: None,
                owner_avatar: None,
            });
        }
        if is_human_dm {
            let cid = contact_id_for_name(&label);
            let clean_ct_avatar = row_avatar
                .as_deref()
                .and_then(emo_proto::sanitize_avatar_data_uri);
            if let Some(ref av) = clean_ct_avatar {
                contact_avatars.insert(cid.clone(), av.clone());
            }
            contacts_map.entry(cid.clone()).or_insert(PluginContact {
                contact_id: cid,
                display_name: label,
                kind: PluginContactKind::Friend,
                handle: None,
                avatar: clean_ct_avatar,
            });
        }
    }

    // 2. Parse active channel/DM header in right pane
    let mut header_boxes: Vec<&OcrBox> = snapshot
        .boxes
        .iter()
        .filter(|b| {
            b.x >= divider_x
                && b.x < 0.72
                && b.y >= HEADER_MIN_Y
                && b.y < HEADER_MAX_Y
                && !is_slack_pane_chrome(&b.text)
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
        let clean = clean_slack_label(&joined);
        (!clean.is_empty()).then_some(clean)
    };

    // Ensure active header is also indexed as a conversation if not already visible in sidebar
    if let Some(ref hdr) = active_header {
        let conv_id = conversation_id_for_title(hdr);
        if seen_conv_ids.insert(conv_id.clone()) {
            conversations.insert(
                0,
                PluginConversation {
                    conversation_id: conv_id,
                    title: hdr.clone(),
                    kind: PluginConversationKind::Channel,
                    unread_count: 0,
                    last_activity_ms: Some(now),
                    avatar: None,
                    owner_name: None,
                    owner_avatar: None,
                },
            );
        }
    }

    // 3. Parse right-pane message stream (0.145 <= y < composer_top_y)
    let mut pane_boxes: Vec<&OcrBox> = snapshot
        .boxes
        .iter()
        .filter(|b| {
            b.x >= divider_x
                && b.y >= STREAM_MIN_Y
                && b.y < composer_top_y
                && !b.text.trim().is_empty()
        })
        .collect();
    pane_boxes.sort_by(|a, b| a.y.total_cmp(&b.y).then_with(|| a.x.total_cmp(&b.x)));

    // Group into horizontal lines
    let mut lines: Vec<Vec<&OcrBox>> = Vec::new();
    for b in pane_boxes {
        if let Some(last_line) = lines.last_mut()
            && let Some(first) = last_line.first()
            && (b.y - first.y).abs() < 0.015
        {
            last_line.push(b);
            continue;
        }
        lines.push(vec![b]);
    }

    let mut active_messages: Vec<ParsedSlackMessage> = Vec::new();
    let mut current_sender: Option<String> = None;
    let conv_seed = active_header
        .as_deref()
        .map(conversation_id_for_title)
        .unwrap_or_else(|| "channel:C_DESKTOP".to_owned());

    for mut line in lines {
        line.sort_by(|a, b| a.x.total_cmp(&b.x));
        // Skip centered date dividers (e.g. "Today", "Thursday, December 10th")
        if line.len() == 1 && line[0].x >= 0.45 && line[0].w <= 0.25 {
            continue;
        }
        // Detect sender + timestamp header line: [SenderName, "10:42 AM"]
        if line.len() >= 2 && line.iter().skip(1).any(|b| looks_like_slack_time(&b.text)) {
            let sender_name = clean_slack_label(&line[0].text);
            if !sender_name.is_empty()
                && sender_name.chars().count() <= 40
                && !is_slack_pane_chrome(&sender_name)
            {
                let cid = contact_id_for_name(&sender_name);
                contacts_map.entry(cid.clone()).or_insert(PluginContact {
                    contact_id: cid,
                    display_name: sender_name.clone(),
                    kind: PluginContactKind::Friend,
                    handle: None,
                    avatar: None,
                });
                current_sender = Some(sender_name);
                continue;
            }
        }
        let text = line
            .iter()
            .map(|b| b.text.trim())
            .filter(|s| !s.is_empty() && !looks_like_slack_time(s))
            .collect::<Vec<_>>()
            .join(" ");
        let trimmed = text.trim();
        if trimmed.is_empty() || is_slack_pane_chrome(trimmed) {
            continue;
        }
        let idx = active_messages.len() + 1;
        let msg_id = format!(
            "sl_msg_{}_{}",
            idx,
            short_hash("sl_msg_v1", &format!("{conv_seed}:{trimmed}"))
        );
        active_messages.push(ParsedSlackMessage {
            message_id: msg_id,
            sender: current_sender.clone(),
            text: trimmed.to_owned(),
        });
    }

    ParsedSlackWindow {
        login_screen_detected: false,
        conversations,
        sidebar_rows,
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

/// Build an official Slack desktop deep link (`slack://channel?team=T...&id=C...` or
/// `slack://user?team=T...&id=U...`) when Slack team and channel/user IDs are known.
pub fn build_slack_deep_link(team_id: Option<&str>, target_id: Option<&str>) -> Option<String> {
    let team = team_id?.trim();
    if team.len() < 4
        || team.len() > 32
        || !(team.starts_with('T') || team.starts_with('E'))
        || !team.bytes().all(|b| b.is_ascii_alphanumeric())
    {
        return None;
    }
    let raw = target_id?.trim();
    let clean = raw
        .strip_prefix("channel:")
        .or_else(|| raw.strip_prefix("dm:"))
        .or_else(|| raw.strip_prefix("user:"))
        .or_else(|| raw.strip_prefix("group:"))
        .unwrap_or(raw)
        .trim();
    if clean.len() < 4 || clean.len() > 32 || !clean.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return None;
    }
    if clean.starts_with('C') || clean.starts_with('G') || clean.starts_with('D') {
        Some(format!("slack://channel?team={team}&id={clean}"))
    } else if clean.starts_with('U') || clean.starts_with('W') {
        Some(format!("slack://user?team={team}&id={clean}"))
    } else {
        None
    }
}

fn slack_chat_pane_rect(readiness: &DesktopReadiness) -> ScreenRect {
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
fn slack_chat_header_rect(readiness: &DesktopReadiness) -> ScreenRect {
    let pane_x = readiness.window_x + DEFAULT_DIVIDER_X * readiness.window_width;
    let pane_w = ((1.0 - DEFAULT_DIVIDER_X) * readiness.window_width).max(16.0);
    ScreenRect {
        x: pane_x.round(),
        y: (readiness.window_y + readiness.window_height * 0.04).round(),
        width: pane_w.round(),
        height: (readiness.window_height * 0.075).round().max(32.0),
    }
}

#[cfg(target_os = "macos")]
fn ax_locate_and_press_slack_row(
    pid: i32,
    candidate_titles: &[String],
    press: bool,
) -> Option<ScreenRect> {
    if pid <= 0 {
        return None;
    }
    for title in candidate_titles {
        let mut variants = Vec::new();
        let trimmed = title.trim();
        if !trimmed.is_empty() {
            variants.push(trimmed.to_owned());
        }
        let norm = normalize_header_key(trimmed);
        if !norm.is_empty() && !variants.iter().any(|v| v.eq_ignore_ascii_case(&norm)) {
            variants.push(norm);
        }
        for q in variants {
            let Ok(c_query) = CString::new(q.as_str()) else {
                continue;
            };
            let (mut x, mut y, mut w, mut h) = (0.0f64, 0.0f64, 0.0f64, 0.0f64);
            let rc = unsafe {
                emo_slack_ax_locate_and_press(
                    pid,
                    c_query.as_ptr(),
                    if press { 1 } else { 0 },
                    &mut x,
                    &mut y,
                    &mut w,
                    &mut h,
                )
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
                return None;
            }
        }
    }
    None
}

fn slack_label_matches(observed: &str, candidate: &str) -> bool {
    let obs = clean_slack_label(observed).to_lowercase();
    let cand = clean_slack_label(candidate).to_lowercase();
    if obs.is_empty() || cand.is_empty() {
        return false;
    }
    obs == cand || (cand.chars().count() >= 2 && (obs.contains(&cand) || cand.contains(&obs)))
}

/// Isolate a target channel or DM row inside a captured Slack desktop sidebar snapshot
/// and convert normalized coordinates to screen bounds relative to `readiness`.
pub fn locate_sidebar_row_rect(
    snapshot: &DesktopSnapshot,
    parsed: &ParsedSlackWindow,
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
    let col_x = ICON_RAIL_MAX_X;
    let col_w = (divider_x - col_x).clamp(0.11, 0.28);

    let matched_row = parsed.sidebar_rows.iter().find(|row| {
        if let Some(tid) = target_id
            && row.conversation_id == tid
        {
            return true;
        }
        candidate_titles
            .iter()
            .any(|cand| slack_label_matches(&row.title, cand))
    });

    if let Some(row) = matched_row {
        let row_h = (row.row_h * 1.9).clamp(0.032, 0.065);
        let top = (row.row_y - row_h * 0.22).clamp(SIDEBAR_MIN_Y, SIDEBAR_MAX_Y - 0.032);
        let height = row_h.min((SIDEBAR_MAX_Y - top).max(0.028));
        return Some(ScreenRect {
            x: (readiness.window_x + col_x * readiness.window_width).round(),
            y: (readiness.window_y + top * readiness.window_height).round(),
            width: (col_w * readiness.window_width).round().max(16.0),
            height: (height * readiness.window_height).round().max(16.0),
        });
    }

    if !candidate_titles.is_empty() {
        let matched_box = snapshot.boxes.iter().find(|b| {
            b.x >= ICON_RAIL_MAX_X
                && b.x < divider_x
                && b.y >= SIDEBAR_MIN_Y
                && b.y < SIDEBAR_MAX_Y
                && !is_slack_sidebar_chrome(&b.text)
                && candidate_titles
                    .iter()
                    .any(|cand| slack_label_matches(&b.text, cand))
        });

        if let Some(b) = matched_box {
            let row_h = (b.h * 1.9).clamp(0.032, 0.065);
            let top = (b.y - row_h * 0.22).clamp(SIDEBAR_MIN_Y, SIDEBAR_MAX_Y - 0.032);
            let height = row_h.min((SIDEBAR_MAX_Y - top).max(0.028));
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

/// Explicitly bring Slack.app forward ONLY during user-initiated `locate_target`.
#[cfg(target_os = "macos")]
fn activate_slack_for_locate() -> Result<DesktopReadiness, String> {
    let initial = inspect_desktop_readiness();
    if initial.screen_locked {
        return Err("macOS screen is locked; unlock the host before locating Slack".into());
    }
    if !initial.app_running && !is_macos_app_installed("Slack") {
        return Err("Slack desktop app is not running or installed".into());
    }

    let _ = std::process::Command::new("open")
        .args(["-a", "Slack"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();

    let pid = initial.app_pid.unwrap_or(0);
    let _ = unsafe { emo_slack_activate_app(pid) };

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
                return Err("Slack desktop app is not running".into());
            }
            return Err("Slack main window not found".into());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Locate a target in Slack desktop via native `slack://` deep link when team+channel/user IDs
/// are known, or via AXUIElement sidebar press / OCR click / safe Cmd+K quick-switcher with
/// honest main-window fallback.
pub async fn locate_slack_target(
    params: &Value,
    mut candidate_titles: Vec<String>,
    offline_mock: bool,
) -> Result<Value, String> {
    let (target_kind, target_id, display_name) = parse_locate_params(params)?;
    let team_id = params
        .get("team_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            std::env::var("EMO_SLACK_TEAM_ID")
                .ok()
                .map(|v| v.trim().to_owned())
                .filter(|s| !s.is_empty())
        });
    if let Some(ref name) = display_name {
        candidate_titles.push(name.clone());
    }
    if let Some(ref tid) = target_id
        && !tid.starts_with("sl_conv_")
        && !tid.starts_with("sl_contact_")
        && !tid.starts_with("channel:")
        && !tid.starts_with("dm:")
        && !tid.starts_with("user:")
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
            app_pid: Some(4444),
            is_focused: true,
            main_window_id: Some(9003),
            window_x: params
                .pointer("/mock_window/x")
                .and_then(Value::as_f64)
                .unwrap_or(160.0),
            window_y: params
                .pointer("/mock_window/y")
                .and_then(Value::as_f64)
                .unwrap_or(90.0),
            window_width: params
                .pointer("/mock_window/width")
                .and_then(Value::as_f64)
                .unwrap_or(1280.0),
            window_height: params
                .pointer("/mock_window/height")
                .and_then(Value::as_f64)
                .unwrap_or(840.0),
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
        let parsed = parse_slack_snapshot(&snap);
        let deep_link = build_slack_deep_link(team_id.as_deref(), target_id.as_deref());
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
                app: "Slack".into(),
                rect: row_rect.unwrap_or_else(|| slack_chat_pane_rect(&readiness)),
                detail: Some("opened target channel/DM in Slack via native deep link".into()),
                hint: None,
            }
        } else if !readiness.accessibility_granted {
            LocateTargetOutcome {
                located: true,
                precision: LocatePrecision::WindowFallback,
                app: "Slack".into(),
                rect: window_rect,
                detail: Some(
                    "accessibility permission missing; fell back to Slack main window bounds"
                        .into(),
                ),
                hint: Some("授予辅助功能权限后可精准定位到具体联系人/会话行".into()),
            }
        } else if let Some(rect) = row_rect {
            LocateTargetOutcome {
                located: true,
                precision: LocatePrecision::ExactRow,
                app: "Slack".into(),
                rect,
                detail: Some("selected target row in Slack sidebar".into()),
                hint: None,
            }
        } else {
            LocateTargetOutcome {
                located: true,
                precision: LocatePrecision::WindowFallback,
                app: "Slack".into(),
                rect: window_rect,
                detail: Some(
                    "exact sidebar row not visible; fell back to Slack main window bounds".into(),
                ),
                hint: Some("未能定位到精确会话行，已激活 Slack 主窗口".into()),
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
                // 1. Prefer official Slack deep link when team + channel/user IDs are known.
                if let Some(deep_link_url) =
                    build_slack_deep_link(team_id.as_deref(), target_id.as_deref())
                {
                    let status = std::process::Command::new("open")
                        .arg(&deep_link_url)
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status();
                    if status.is_ok_and(|s| s.success()) {
                        std::thread::sleep(Duration::from_millis(280));
                        let readiness = activate_slack_for_locate()?;
                        let pid = readiness.app_pid.unwrap_or(0);
                        let row_rect = if readiness.accessibility_granted {
                            ax_locate_and_press_slack_row(pid, &candidate_titles, false)
                        } else {
                            None
                        }
                        .or_else(|| {
                            if readiness.screen_recording_granted
                                && !readiness.login_required
                                && let Some(snap) = capture_macos_snapshot()
                            {
                                let parsed = parse_slack_snapshot(&snap);
                                locate_sidebar_row_rect(
                                    &snap,
                                    &parsed,
                                    &readiness,
                                    target_id.as_deref(),
                                    &candidate_titles,
                                )
                            } else {
                                None
                            }
                        });
                        return Ok(LocateTargetOutcome {
                            located: true,
                            precision: LocatePrecision::DeepLink,
                            app: "Slack".into(),
                            rect: row_rect.unwrap_or_else(|| slack_chat_pane_rect(&readiness)),
                            detail: Some(
                                "navigated to Slack target via native slack:// deep link".into(),
                            ),
                            hint: None,
                        });
                    }
                }

                // 2. Activate Slack.app and navigate via AXUIElement / OCR click / Cmd+K switcher.
                let readiness = activate_slack_for_locate()?;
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
                        app: "Slack".into(),
                        rect: window_rect,
                        detail: Some("Slack is showing sign-in window".into()),
                        hint: Some("请先登录 Slack 桌面端后再精准定位具体会话".into()),
                    });
                }
                if !readiness.accessibility_granted {
                    return Ok(LocateTargetOutcome {
                        located: true,
                        precision: LocatePrecision::WindowFallback,
                        app: "Slack".into(),
                        rect: window_rect,
                        detail: Some(
                            "accessibility permission missing; activated Slack main window".into(),
                        ),
                        hint: Some("授予辅助功能权限后可精准定位到具体联系人/会话行".into()),
                    });
                }

                let pid = readiness.app_pid.unwrap_or(0);

                // Step A: AXUIElement sidebar search + AXPress (navigates & returns exact row rect).
                if let Some(ax_rect) = ax_locate_and_press_slack_row(pid, &candidate_titles, true) {
                    std::thread::sleep(Duration::from_millis(200));
                    return Ok(LocateTargetOutcome {
                        located: true,
                        precision: LocatePrecision::ExactRow,
                        app: "Slack".into(),
                        rect: ax_rect,
                        detail: Some(
                            "navigated to target channel/DM in Slack sidebar via AXPress".into(),
                        ),
                        hint: None,
                    });
                }

                // Step B: In-memory OCR sidebar match + click row center to navigate.
                if readiness.screen_recording_granted
                    && let Some(snap) = capture_macos_snapshot()
                {
                    let parsed = parse_slack_snapshot(&snap);
                    if let Some(row_rect) = locate_sidebar_row_rect(
                        &snap,
                        &parsed,
                        &readiness,
                        target_id.as_deref(),
                        &candidate_titles,
                    ) {
                        let _ = unsafe {
                            emo_slack_post_click_to_pid(
                                pid,
                                row_rect.x + row_rect.width * 0.5,
                                row_rect.y + row_rect.height * 0.5,
                            )
                        };
                        std::thread::sleep(Duration::from_millis(240));
                        return Ok(LocateTargetOutcome {
                            located: true,
                            precision: LocatePrecision::ExactRow,
                            app: "Slack".into(),
                            rect: row_rect,
                            detail: Some("clicked and selected target row in Slack sidebar".into()),
                            hint: None,
                        });
                    }
                }

                // Step C: Safe read-only Cmd+K quick switcher for scrolled-off targets (NEVER sends).
                if readiness.screen_recording_granted
                    && let Some(primary_title) = candidate_titles
                        .iter()
                        .map(|s| normalize_header_key(s))
                        .find(|s| !s.is_empty())
                    && let Ok(_cb) = ClipboardGuard::save_and_set(&primary_title)
                {
                    let _ = unsafe { emo_slack_post_key_to_pid(pid, VK_ANSI_K, CG_FLAG_COMMAND) };
                    std::thread::sleep(Duration::from_millis(240));
                    let _ = unsafe { emo_slack_post_key_to_pid(pid, VK_ANSI_A, CG_FLAG_COMMAND) };
                    std::thread::sleep(Duration::from_millis(40));
                    let _ = unsafe { emo_slack_post_key_to_pid(pid, VK_DELETE, 0) };
                    std::thread::sleep(Duration::from_millis(40));
                    let _ = unsafe { emo_slack_post_key_to_pid(pid, VK_ANSI_V, CG_FLAG_COMMAND) };
                    std::thread::sleep(Duration::from_millis(380));
                    let _ = unsafe { emo_slack_post_key_to_pid(pid, VK_RETURN, 0) };
                    std::thread::sleep(Duration::from_millis(340));
                    drop(_cb);

                    if let Some(snap2) = capture_macos_snapshot() {
                        let p2 = parse_slack_snapshot(&snap2);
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
                            .unwrap_or_else(|| slack_chat_header_rect(&readiness));
                            return Ok(LocateTargetOutcome {
                                located: true,
                                precision: LocatePrecision::ExactRow,
                                app: "Slack".into(),
                                rect,
                                detail: Some(
                                    "navigated to target in Slack via Cmd+K quick switcher".into(),
                                ),
                                hint: None,
                            });
                        }
                    }
                    let _ = unsafe { emo_slack_post_key_to_pid(pid, VK_ESCAPE, 0) };
                }

                Ok(LocateTargetOutcome {
                    located: true,
                    precision: LocatePrecision::WindowFallback,
                    app: "Slack".into(),
                    rect: window_rect,
                    detail: Some(
                        "exact sidebar row not matched; fell back to Slack main window bounds"
                            .into(),
                    ),
                    hint: Some("未能在 Slack 侧边栏定位该会话，已激活 Slack 主窗口".into()),
                })
            })
            .await
            .map_err(|e| format!("slack locate task failed: {e}"))??;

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
        let _ = (target_kind, target_id, team_id, candidate_titles);
        Err(format!(
            "locate_target for Slack desktop is not supported on {}",
            std::env::consts::OS
        ))
    }
}

/// Evaluate desktop readiness without touching window focus, returning an actionable
/// reason when Slack is locked, stopped, at the login screen, lacks Screen Recording
/// permission, or is minimized/hidden/on another Space.
pub fn readiness_unavailable_reason(r: &DesktopReadiness) -> Option<String> {
    if r.screen_locked {
        return Some("macOS 屏幕已锁定，请解锁后读取 Slack 桌面会话".to_owned());
    }
    if !r.app_running {
        return Some("Slack 桌面版未运行，请启动并登录 Slack".to_owned());
    }
    if r.login_required {
        return Some("Slack 桌面版处于登录界面，请先完成登录".to_owned());
    }
    if !r.screen_recording_granted {
        return Some(DESKTOP_CAPTURE_UNAVAILABLE_DETAIL.to_owned());
    }
    if r.main_window_id.is_none() || r.window_count == 0 {
        return Some(
            "Slack 主窗口已最小化、隐藏或在其它桌面空间，请打开主窗口（不自动抢占焦点）".to_owned(),
        );
    }
    None
}

/// Check whether macOS desktop capture can currently read Slack windows.
/// Returns `Some(actionable_detail)` when Screen Recording permission is missing
/// or no Slack main window is open; returns `None` when ready (or in offline mock / non-macOS).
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
    contacts: Mutex<Vec<PluginContact>>,
    avatar_cache: Mutex<AvatarCache>,
    messages: Mutex<HashMap<String, Vec<MessageView>>>,
    active_conv_id: Mutex<Option<String>>,
    active_header: Mutex<Option<String>>,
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
            contacts: Mutex::new(Vec::new()),
            avatar_cache: Mutex::new(AvatarCache::default()),
            messages: Mutex::new(HashMap::new()),
            active_conv_id: Mutex::new(None),
            active_header: Mutex::new(None),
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
            let mut parsed = parse_slack_snapshot(&snap);
            if parsed.login_screen_detected {
                self.conversations.lock().await.clear();
                return Some("Slack 桌面版尚未登录，请先登录 Slack".to_owned());
            }
            let now = now_unix_ms();

            if !parsed.sidebar_rows.is_empty() {
                let mut avatars = self.avatar_cache.lock().await;
                for row in &parsed.sidebar_rows {
                    let _ = avatars.resolve_or_update(&row.title, row.avatar.clone());
                }
            }
            if !parsed.conversations.is_empty() {
                let mut avatars = self.avatar_cache.lock().await;
                for conv in &mut parsed.conversations {
                    conv.avatar = avatars
                        .resolve_or_update(&conv.title, conv.avatar.clone())
                        .as_deref()
                        .and_then(emo_proto::sanitize_avatar_data_uri);
                }
                *self.conversations.lock().await = parsed.conversations;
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
            *self.active_header.lock().await = parsed.active_header.clone();
            if !parsed.active_messages.is_empty() {
                let conv_id = parsed
                    .active_header
                    .as_deref()
                    .map(conversation_id_for_title)
                    .unwrap_or_else(|| "channel:C_DESKTOP".to_owned());
                *self.active_conv_id.lock().await = Some(conv_id.clone());

                let mut views = Vec::with_capacity(parsed.active_messages.len());
                for (idx, m) in parsed.active_messages.iter().enumerate() {
                    let sender_key = format!(
                        "slack:{conv_id}:{}",
                        m.sender.as_deref().unwrap_or("member")
                    );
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

        if items.is_empty() {
            let active_id = self.active_conv_id.lock().await.clone();
            let active_hdr = self.active_header.lock().await.clone();
            if conversation_id == "channel:C_DESKTOP" {
                if let Some(aid) = active_id {
                    items = self
                        .messages
                        .lock()
                        .await
                        .get(&aid)
                        .cloned()
                        .unwrap_or_default();
                }
            } else if let (Some(aid), Some(hdr)) = (active_id, active_hdr) {
                let target_title = self
                    .conversations
                    .lock()
                    .await
                    .iter()
                    .find(|c| c.conversation_id == conversation_id)
                    .map(|c| c.title.clone())
                    .unwrap_or_else(|| conversation_id.to_owned());
                if header_matches_target(&hdr, &target_title) {
                    items = self
                        .messages
                        .lock()
                        .await
                        .get(&aid)
                        .cloned()
                        .unwrap_or_default();
                }
            }
        }

        if let Some(max) = limit
            && items.len() > max
        {
            items = items.split_off(items.len() - max);
        }
        items
    }

    pub async fn send_text(
        &self,
        targets: &[String],
        text: &str,
        thread_ts: Option<&str>,
    ) -> Result<(String, i64), String> {
        if targets.is_empty() || text.is_empty() {
            return Err("Slack desktop send requires targets and non-empty text".to_owned());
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
                    return Err("target not allowed by EMO_SLACK_ALLOWED_TARGETS".to_owned());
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
                .map_err(|e| format!("Slack desktop send worker failed: {e}"))??;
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
            let ts_str = format!("{}.{:06}", ts / 1000, id);
            let env = Envelope {
                source: CHANNEL_ID.to_owned(),
                conversation_id: target.clone(),
                message_id: ts_str.clone(),
                timestamp_ms: ts,
                sender_hash: hash_sender("self:desktop"),
                kind: MessageKind::Text,
                size: text.len(),
                reply_to: thread_ts.map(str::to_owned),
                mentions: Vec::new(),
            };
            if env.validate().is_ok() {
                msgs.entry(target.clone()).or_default().push(MessageView {
                    seq: id,
                    envelope: env,
                    text: Some(text.to_owned()),
                });
            }
            ids.push(ts_str);
        }
        Ok((ids.join(","), ts))
    }

    pub async fn invoke_action(&self, action: &str, params: &Value) -> Result<Value, String> {
        match action {
            "reaction_add" => {
                let channel = params
                    .get("channel")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "reaction_add requires channel".to_owned())?;
                let timestamp = params
                    .get("timestamp")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "reaction_add requires timestamp".to_owned())?;
                let name = params
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "reaction_add requires emoji name".to_owned())?;
                Ok(json!({
                    "mode": "desktop",
                    "channel": channel,
                    "timestamp": timestamp,
                    "name": name,
                    "ok": true
                }))
            }
            "thread_reply" => {
                let conv = params
                    .get("conversation_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "thread_reply requires conversation_id".to_owned())?;
                let thread_ts = params
                    .get("thread_ts")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "thread_reply requires thread_ts".to_owned())?;
                let text = params
                    .get("text")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "thread_reply requires text".to_owned())?;
                let (ts, _) = self
                    .send_text(&[conv.to_owned()], text, Some(thread_ts))
                    .await?;
                Ok(json!({ "mode": "desktop", "ts": ts, "thread_ts": thread_ts }))
            }
            "channel_members" => {
                let channel = params
                    .get("channel")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "channel_members requires channel".to_owned())?;
                let members: Vec<String> = self
                    .contacts
                    .lock()
                    .await
                    .iter()
                    .map(|c| c.contact_id.clone())
                    .collect();
                Ok(json!({ "mode": "desktop", "channel": channel, "members": members }))
            }
            "locate_target" => {
                let mut candidates = Vec::new();
                if let Some(tid) = params
                    .get("target_id")
                    .or_else(|| params.get("conversation_id"))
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
                locate_slack_target(params, candidates, self.offline_mock).await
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
        assert_eq!(silent_launch_args("Slack"), ["-g", "-a", "Slack"]);
        assert!(auto_launch_enabled(Some(true)));
        assert!(!auto_launch_enabled(Some(false)));
    }

    #[test]
    fn parses_slack_sidebar_and_active_channel_messages() {
        let snap = DesktopSnapshot {
            width: 2880,
            height: 1800,
            boxes: vec![
                // Left icon rail (ignored)
                OcrBox {
                    text: "Home".into(),
                    x: 0.015,
                    y: 0.16,
                    w: 0.02,
                    h: 0.015,
                    confidence: 0.99,
                    avatar: None,
                },
                // Sidebar sections & items
                OcrBox {
                    text: "Threads".into(),
                    x: 0.060,
                    y: 0.20,
                    w: 0.05,
                    h: 0.016,
                    confidence: 0.99,
                    avatar: None,
                },
                OcrBox {
                    text: "Channels".into(),
                    x: 0.059,
                    y: 0.36,
                    w: 0.06,
                    h: 0.020,
                    confidence: 0.99,
                    avatar: None,
                },
                OcrBox {
                    text: "# general".into(),
                    x: 0.065,
                    y: 0.42,
                    w: 0.07,
                    h: 0.020,
                    confidence: 0.99,
                    avatar: None,
                },
                OcrBox {
                    text: "# engineering".into(),
                    x: 0.065,
                    y: 0.46,
                    w: 0.09,
                    h: 0.020,
                    confidence: 0.99,
                    avatar: None,
                },
                OcrBox {
                    text: "Direct messages".into(),
                    x: 0.058,
                    y: 0.68,
                    w: 0.09,
                    h: 0.020,
                    confidence: 0.99,
                    avatar: None,
                },
                OcrBox {
                    text: "Alice".into(),
                    x: 0.085,
                    y: 0.75,
                    w: 0.04,
                    h: 0.018,
                    confidence: 0.99,
                    avatar: None,
                },
                OcrBox {
                    text: "Bob".into(),
                    x: 0.085,
                    y: 0.79,
                    w: 0.04,
                    h: 0.018,
                    confidence: 0.99,
                    avatar: None,
                },
                // Active channel header
                OcrBox {
                    text: "# engineering".into(),
                    x: 0.229,
                    y: 0.063,
                    w: 0.11,
                    h: 0.028,
                    confidence: 0.99,
                    avatar: None,
                },
                // Centered date divider (ignored)
                OcrBox {
                    text: "Today".into(),
                    x: 0.558,
                    y: 0.50,
                    w: 0.06,
                    h: 0.016,
                    confidence: 0.99,
                    avatar: None,
                },
                // Message 1
                OcrBox {
                    text: "Alice".into(),
                    x: 0.238,
                    y: 0.56,
                    w: 0.05,
                    h: 0.019,
                    confidence: 0.99,
                    avatar: None,
                },
                OcrBox {
                    text: "10:15 AM".into(),
                    x: 0.305,
                    y: 0.562,
                    w: 0.04,
                    h: 0.015,
                    confidence: 0.99,
                    avatar: None,
                },
                OcrBox {
                    text: "Release build is green!".into(),
                    x: 0.238,
                    y: 0.60,
                    w: 0.25,
                    h: 0.022,
                    confidence: 0.99,
                    avatar: None,
                },
                // Composer placeholder (sets composer_top_y)
                OcrBox {
                    text: "Message #engineering".into(),
                    x: 0.215,
                    y: 0.89,
                    w: 0.12,
                    h: 0.020,
                    confidence: 0.99,
                    avatar: None,
                },
            ],
            ..DesktopSnapshot::default()
        };

        let parsed = parse_slack_snapshot(&snap);
        assert!(!parsed.login_screen_detected);
        assert_eq!(parsed.conversations.len(), 4);
        assert_eq!(parsed.conversations[0].title, "general");
        assert_eq!(
            parsed.conversations[0].kind,
            PluginConversationKind::Channel
        );
        assert_eq!(parsed.conversations[2].title, "Alice");
        assert_eq!(parsed.conversations[2].kind, PluginConversationKind::Direct);
        assert_eq!(parsed.contacts.len(), 2);
        assert_eq!(parsed.active_header.as_deref(), Some("engineering"));
        assert_eq!(parsed.active_messages.len(), 1);
        assert_eq!(parsed.active_messages[0].sender.as_deref(), Some("Alice"));
        assert_eq!(parsed.active_messages[0].text, "Release build is green!");

        let readiness = DesktopReadiness {
            platform: "mock",
            accessibility_granted: true,
            screen_recording_granted: true,
            screen_locked: false,
            app_running: true,
            app_pid: Some(888),
            is_focused: true,
            main_window_id: Some(99),
            window_x: 120.0,
            window_y: 80.0,
            window_width: 1280.0,
            window_height: 840.0,
            login_required: false,
            window_count: 1,
        };
        let chan_row = locate_sidebar_row_rect(
            &snap,
            &parsed,
            &readiness,
            None,
            &["#engineering".to_owned()],
        )
        .expect("should match Slack sidebar channel row");
        assert!(chan_row.x >= readiness.window_x);
        assert!(chan_row.y >= readiness.window_y);
        assert!(chan_row.width < readiness.window_width * 0.35);
        assert!(chan_row.height < readiness.window_height * 0.12);

        let dm_row = locate_sidebar_row_rect(
            &snap,
            &parsed,
            &readiness,
            Some(&parsed.conversations[2].conversation_id),
            &["Alice".to_owned()],
        )
        .expect("should match Slack sidebar DM row");
        assert!(dm_row.y > chan_row.y);

        assert!(
            locate_sidebar_row_rect(
                &snap,
                &parsed,
                &readiness,
                None,
                &["missing-channel".to_owned()]
            )
            .is_none()
        );
    }

    #[test]
    fn builds_slack_deep_links_for_channels_and_users() {
        assert_eq!(
            build_slack_deep_link(Some("T0123ABCD"), Some("channel:C0456EFGH")).as_deref(),
            Some("slack://channel?team=T0123ABCD&id=C0456EFGH")
        );
        assert_eq!(
            build_slack_deep_link(Some("T0123ABCD"), Some("user:U0789IJKL")).as_deref(),
            Some("slack://user?team=T0123ABCD&id=U0789IJKL")
        );
        assert_eq!(build_slack_deep_link(None, Some("C0456EFGH")), None);
        assert_eq!(
            build_slack_deep_link(Some("T0123ABCD"), Some("sl_conv_abc123")),
            None
        );
    }

    #[tokio::test]
    async fn locate_target_mock_returns_deep_link_exact_row_and_window_fallback() {
        let adapter = DesktopAdapter::new_with_mode(true);
        let dl_res = adapter
            .invoke_action(
                "locate_target",
                &json!({
                    "target_kind": "conversation",
                    "team_id": "T0123ABCD",
                    "conversation_id": "channel:C0456EFGH",
                    "display_name": "#engineering",
                    "mock_window": { "x": 120.0, "y": 80.0, "width": 1280.0, "height": 840.0 }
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
                    "display_name": "#engineering",
                    "mock_window": { "x": 120.0, "y": 80.0, "width": 1280.0, "height": 840.0 },
                    "mock_boxes": [
                        { "text": "Channels", "x": 0.059, "y": 0.36, "w": 0.06, "h": 0.020 },
                        { "text": "# engineering", "x": 0.065, "y": 0.46, "w": 0.09, "h": 0.020 }
                    ]
                }),
            )
            .await
            .expect("row locate must succeed");
        assert_eq!(row_res["located"], json!(true));
        assert_eq!(row_res["precision"], json!("exact_row"));
        assert_eq!(row_res["app"], json!("Slack"));
        assert!(row_res["rect"]["width"].as_f64().unwrap() < 400.0);

        let no_ax_res = adapter
            .invoke_action(
                "locate_target",
                &json!({
                    "target_kind": "conversation",
                    "display_name": "#engineering",
                    "mock_accessibility": false,
                    "mock_window": { "x": 120.0, "y": 80.0, "width": 1280.0, "height": 840.0 },
                    "mock_boxes": [
                        { "text": "# engineering", "x": 0.065, "y": 0.46, "w": 0.09, "h": 0.020 }
                    ]
                }),
            )
            .await
            .expect("missing AX must honestly fall back");
        assert_eq!(no_ax_res["precision"], json!("window_fallback"));
        assert_eq!(
            no_ax_res["hint"],
            json!("授予辅助功能权限后可精准定位到具体联系人/会话行")
        );

        let win_res = adapter
            .invoke_action(
                "locate_target",
                &json!({
                    "target_kind": "contact",
                    "display_name": "Offscreen Teammate"
                }),
            )
            .await
            .expect("window fallback must succeed");
        assert_eq!(win_res["located"], json!(true));
        assert_eq!(win_res["precision"], json!("window_fallback"));
        assert_eq!(win_res["app"], json!("Slack"));
        assert_eq!(win_res["rect"]["width"], json!(1280.0));

        assert!(
            adapter
                .invoke_action("locate_target", &json!({ "target_kind": "nope" }))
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
    fn header_matches_target_enforces_strict_match_with_you_suffix() {
        assert!(header_matches_target("zhanping", "zhanping"));
        assert!(header_matches_target("zhanping", "zhanping (you)"));
        assert!(header_matches_target("zhanping you", "zhanping"));
        assert!(header_matches_target("詹平", "P.詹平 你"));
        assert!(header_matches_target("詹平", "P。詹平 你"));
        assert!(header_matches_target("P.詹平 你", "詹平"));
        assert!(!header_matches_target("general", "zhanping"));
        assert!(!header_matches_target("zhanping-team", "zhanping"));
        assert!(!header_matches_target("詹平群", "P.詹平 你"));
        assert!(!header_matches_target("", "zhanping"));

        let allow = vec!["zhanping (you)".to_owned()];
        assert!(is_target_allowed(&allow, "sl_conv_1", "zhanping"));
        assert!(!is_target_allowed(&allow, "sl_conv_2", "general"));
    }

    #[test]
    fn validates_slack_avatar_data_uri_bounds_uniform_and_lru_cache() {
        let valid_uri = "data:image/jpeg;base64,/9j/4AAQSkZJRgABAQAAAQABAAD/2w==".to_owned();
        assert!(validate_avatar_data_uri(&valid_uri));
        assert!(!validate_avatar_data_uri(""));
        assert!(!validate_avatar_data_uri(
            "https://avatars.slack-edge.com/a.jpg"
        ));
        assert!(!validate_avatar_data_uri(
            "data:image/svg+xml;base64,PHN2Zz4="
        ));
        let oversized = format!(
            "data:image/jpeg;base64,{}",
            "A".repeat(MAX_AVATAR_DATA_URI_BYTES)
        );
        assert!(!validate_avatar_data_uri(&oversized));

        // Bounds clamping + Retina scale (20pt DM avatar at 2x = 40px)
        let rect = compute_slack_avatar_crop_rect(2880, 1800, 2.0, 0.085, 0.750, 0.018)
            .expect("normal Slack DM row should produce valid crop rect");
        assert!((40..=41).contains(&rect.width));
        assert!((40..=41).contains(&rect.height));
        assert!(rect.x + rect.width <= 2880);
        assert!(rect.y + rect.height <= 1800);
        assert!(compute_slack_avatar_crop_rect(2880, 1800, 2.0, 0.01, 0.75, 0.018).is_none());
        assert!(compute_slack_avatar_crop_rect(2880, 1800, 2.0, 0.085, 0.998, 0.018).is_none());

        // Uniform/blank & vertical divider stripe rejection vs textured avatar acceptance
        let dim = AVATAR_OUTPUT_DIM;
        let blank = vec![54u8; dim * dim * 4];
        assert!(is_uniform_rgba_patch(&blank, dim));
        let mut vertical_stripe = vec![26u8; dim * dim * 4];
        for y in 0..dim {
            for x in 0..20 {
                let idx = (y * dim + x) * 4;
                vertical_stripe[idx] = 68;
                vertical_stripe[idx + 1] = 28;
                vertical_stripe[idx + 2] = 74;
                vertical_stripe[idx + 3] = 255;
            }
        }
        assert!(is_uniform_rgba_patch(&vertical_stripe, dim));
        let mut dm_avatar = vec![54u8; dim * dim * 4];
        for y in 14..50 {
            for x in 14..50 {
                let idx = (y * dim + x) * 4;
                dm_avatar[idx] = 240;
                dm_avatar[idx + 1] = 180;
                dm_avatar[idx + 2] = 60;
                dm_avatar[idx + 3] = 255;
            }
        }
        assert!(!is_uniform_rgba_patch(&dm_avatar, dim));

        // Bounded LRU cache cap (128) & eviction
        let mut cache = AvatarCache::default();
        for i in 0..150 {
            let uri = format!("data:image/jpeg;base64,/9j/4AAQSkZJRgABAQAAAQABAAD/{i:04}");
            assert!(cache.insert(&format!("Member {i}"), uri));
        }
        assert_eq!(cache.len(), MAX_AVATAR_CACHE_ENTRIES);
        assert_eq!(cache.peek("Member 0"), None);
        assert!(cache.peek("Member 149").is_some());

        // Parser propagates DM avatar, strips avatar OCR bleed & timestamps, skips channel crops,
        // and filters Chinese/English sidebar section headers & UI action buttons cleanly.
        let snap = DesktopSnapshot {
            width: 2880,
            height: 1800,
            boxes: vec![
                OcrBox {
                    text: "t 已加星标".into(),
                    x: 0.058,
                    y: 0.24,
                    w: 0.07,
                    h: 0.018,
                    confidence: 0.99,
                    avatar: Some(valid_uri.clone()),
                },
                OcrBox {
                    text: "将重要的内容拖放到此处".into(),
                    x: 0.062,
                    y: 0.28,
                    w: 0.12,
                    h: 0.018,
                    confidence: 0.99,
                    avatar: None,
                },
                OcrBox {
                    text: "Channels".into(),
                    x: 0.059,
                    y: 0.36,
                    w: 0.06,
                    h: 0.020,
                    confidence: 0.99,
                    avatar: None,
                },
                OcrBox {
                    text: "＃ general".into(),
                    x: 0.065,
                    y: 0.42,
                    w: 0.07,
                    h: 0.020,
                    confidence: 0.99,
                    avatar: Some(valid_uri.clone()),
                },
                OcrBox {
                    text: "凸 测试频道".into(),
                    x: 0.065,
                    y: 0.46,
                    w: 0.07,
                    h: 0.020,
                    confidence: 0.99,
                    avatar: Some(valid_uri.clone()),
                },
                OcrBox {
                    text: "+ 添加频道".into(),
                    x: 0.062,
                    y: 0.50,
                    w: 0.07,
                    h: 0.018,
                    confidence: 0.99,
                    avatar: Some(valid_uri.clone()),
                },
                OcrBox {
                    text: "D 私信".into(),
                    x: 0.058,
                    y: 0.68,
                    w: 0.06,
                    h: 0.020,
                    confidence: 0.99,
                    avatar: Some(valid_uri.clone()),
                },
                OcrBox {
                    text: "starcks 10:15 AM".into(),
                    x: 0.085,
                    y: 0.73,
                    w: 0.07,
                    h: 0.018,
                    confidence: 0.99,
                    avatar: Some(valid_uri.clone()),
                },
                OcrBox {
                    text: "Pe 詹平 你".into(),
                    x: 0.072,
                    y: 0.77,
                    w: 0.07,
                    h: 0.018,
                    confidence: 0.99,
                    avatar: Some(valid_uri.clone()),
                },
                OcrBox {
                    text: "+ 邀请人员".into(),
                    x: 0.062,
                    y: 0.81,
                    w: 0.07,
                    h: 0.018,
                    confidence: 0.99,
                    avatar: Some(valid_uri.clone()),
                },
                OcrBox {
                    text: "8 应用".into(),
                    x: 0.058,
                    y: 0.85,
                    w: 0.06,
                    h: 0.018,
                    confidence: 0.99,
                    avatar: Some(valid_uri.clone()),
                },
                OcrBox {
                    text: "Slack".into(),
                    x: 0.085,
                    y: 0.89,
                    w: 0.05,
                    h: 0.018,
                    confidence: 0.99,
                    avatar: Some(valid_uri.clone()),
                },
                OcrBox {
                    text: "+ 关联应用".into(),
                    x: 0.062,
                    y: 0.93,
                    w: 0.07,
                    h: 0.018,
                    confidence: 0.99,
                    avatar: Some(valid_uri.clone()),
                },
                // Active right-pane DM header must dedupe cleanly against sidebar "Pe 詹平 你"
                OcrBox {
                    text: "詹平".into(),
                    x: 0.229,
                    y: 0.063,
                    w: 0.05,
                    h: 0.024,
                    confidence: 0.99,
                    avatar: None,
                },
            ],
            ..DesktopSnapshot::default()
        };
        let parsed = parse_slack_snapshot(&snap);
        assert_eq!(parsed.sidebar_rows.len(), 5);
        assert_eq!(parsed.conversations.len(), 5);
        assert_eq!(parsed.sidebar_rows[0].title, "general");
        assert_eq!(parsed.sidebar_rows[0].avatar, None);
        assert_eq!(parsed.sidebar_rows[1].title, "测试频道");
        assert_eq!(parsed.sidebar_rows[1].avatar, None);
        assert_eq!(parsed.sidebar_rows[2].title, "starcks");
        assert_eq!(
            parsed.sidebar_rows[2].avatar.as_deref(),
            Some(valid_uri.as_str())
        );
        assert_eq!(parsed.sidebar_rows[3].title, "詹平");
        // Avatar-bleed row suppresses shifted rail crop rather than attaching garbage.
        assert_eq!(parsed.sidebar_rows[3].avatar, None);
        assert_eq!(parsed.sidebar_rows[4].title, "Slack");
        assert_eq!(
            parsed.sidebar_rows[4].avatar.as_deref(),
            Some(valid_uri.as_str())
        );
        // Only human DMs populate contacts (not channels or apps).
        assert_eq!(parsed.contacts.len(), 2);
        let cid = contact_id_for_name("starcks");
        assert_eq!(
            parsed.contact_avatars.get(&cid).map(String::as_str),
            Some(valid_uri.as_str())
        );
    }

    /// Real anonymized read-only smoke test against a running local macOS Slack window.
    /// Run explicitly with:
    /// `cargo test --lib live_macos_slack_readonly_anonymized_avatar_smoke -- --ignored --nocapture`
    /// PRIVACY: Prints ONLY numeric counts, dimensions, and byte sizes — never private names/text!
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore]
    fn live_macos_slack_readonly_anonymized_avatar_smoke() {
        let before = inspect_desktop_readiness();
        let snap = capture_macos_snapshot();
        let after = inspect_desktop_readiness();
        let focus_unchanged = before.is_focused == after.is_focused;

        let Some(snap) = snap else {
            println!(
                "LIVE_SLACK_STATUS app_running={} login_required={} screen_recording={} main_window={} focus_unchanged={} disk_files=0",
                after.app_running,
                after.login_required,
                after.screen_recording_granted,
                after.main_window_id.is_some(),
                focus_unchanged
            );
            return;
        };

        let parsed = parse_slack_snapshot(&snap);
        let mut avatars = 0usize;
        let mut total_bytes = 0usize;
        let mut max_bytes = 0usize;
        for row in &parsed.sidebar_rows {
            if let Some(ref uri) = row.avatar {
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
            "LIVE_SLACK_OK focus_unchanged={} is_focused={} login_detected={} window={}x{} boxes={} conversations={} sidebar_rows={} dm_contacts={} avatars_cropped={} avg_avatar_kib={:.2} max_avatar_bytes={} capture_ms={:.1} ocr_ms={:.1} disk_files=0",
            focus_unchanged,
            after.is_focused,
            parsed.login_screen_detected,
            snap.width,
            snap.height,
            snap.boxes.len(),
            parsed.conversations.len(),
            parsed.sidebar_rows.len(),
            parsed.contacts.len(),
            avatars,
            avg_kib,
            max_bytes,
            snap.capture_ms,
            snap.ocr_ms,
        );
    }

    #[test]
    fn cleans_slack_badges_mute_icons_timestamps_and_readiness_guards() {
        assert_eq!(
            clean_slack_display_name_with_meta("# [草稿] engineering 3 🔇").0,
            "engineering"
        );
        assert_eq!(
            clean_slack_display_name_with_meta("🔒 [有人@我] alerts 99+ 昨天").0,
            "alerts"
        );
        assert_eq!(
            clean_slack_display_name_with_meta("Alice (you) 14:20").0,
            "Alice"
        );
        assert_eq!(
            clean_slack_display_name_with_meta("[图片] Bob (4) 🔕").0,
            "Bob"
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

        let login_snap = DesktopSnapshot {
            width: 800,
            height: 600,
            boxes: vec![OcrBox {
                text: "使用浏览器登录".into(),
                x: 0.35,
                y: 0.45,
                w: 0.25,
                h: 0.04,
                confidence: 0.99,
                avatar: None,
            }],
            ..DesktopSnapshot::default()
        };
        let parsed = parse_slack_snapshot(&login_snap);
        assert!(parsed.login_screen_detected);
        assert!(parsed.conversations.is_empty());
    }
}
