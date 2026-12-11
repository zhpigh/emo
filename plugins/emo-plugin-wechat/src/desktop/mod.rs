//! Personal WeChat Desktop backend (zero-focus, zero-disk-persistence).
//!
//! Architecture:
//! - macOS (`macos.rs`): CoreGraphics/ScreenCaptureKit window-scoped in-memory
//!   capture + Apple Vision on-device OCR + pixel badge/bubble sampling +
//!   Notification Center observation + PID-scoped targeted send with fail-closed
//!   header verification.
//! - Windows (`windows.rs`): Trait seam ready for Windows UI Automation (UIA).
//! - Mock (`mock.rs`): Deterministic in-memory desktop simulator for automated
//!   conformance tests without requiring a running WeChat client.
//!
//! Privacy & safety invariants:
//! - NEVER persists captured images, OCR text, friend names, or message bodies
//!   to disk.
//! - NEVER logs private contact names or message contents.
//! - Uses opaque hashed `conversation_id` (`wx_conv_<16hex>`) in `Envelope` so
//!   even daemon metadata stores (`emo-store`) never persist private friend names.

use std::fmt;

use emo_proto::{PluginContactKind, PluginConversationKind};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub mod avatar;
#[cfg(target_os = "macos")]
pub mod macos;
pub mod mock;
pub mod parser;
pub mod service;
#[cfg(target_os = "windows")]
pub mod windows;

pub const MAX_TARGETS_PER_SEND: usize = 20;
pub const WINDOW_CLOSED_DETAIL: &str =
    "微信在后台运行但主窗口已关闭，请打开微信窗口（无需重新扫码）";

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DesktopError {
    #[error("WeChat desktop app is not running")]
    WeChatNotRunning,
    #[error("WeChat desktop requires login (scan desktop QR code)")]
    LoginRequired,
    #[error("macOS screen is locked; unlock the host before accessing WeChat desktop")]
    ScreenLocked,
    #[error("required OS permissions are missing: {0}")]
    PermissionsMissing(String),
    #[error("微信在后台运行但主窗口已关闭，请打开微信窗口（无需重新扫码）")]
    WindowNotFound,
    #[error("in-memory window capture failed: {0}")]
    CaptureFailed(String),
    #[error("on-device OCR failed: {0}")]
    OcrFailed(String),
    #[error("target header verification failed before send (fail-closed abort)")]
    TargetVerificationFailed,
    #[error("unknown conversation or contact reference")]
    UnknownTarget,
    #[error("target is not permitted by configured allowlist")]
    TargetNotAllowed,
    #[error("invalid input: {0}")]
    InvalidInput(String),
    #[error("desktop input delivery failed: {0}")]
    InputFailed(String),
    #[error("unsupported desktop platform: {0}")]
    UnsupportedPlatform(String),
    #[error("action unavailable: {0}")]
    ActionUnavailable(String),
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct DesktopReadiness {
    pub platform: &'static str,
    pub accessibility_granted: bool,
    pub screen_recording_granted: bool,
    pub screen_locked: bool,
    pub wechat_installed: bool,
    pub wechat_running: bool,
    pub wechat_pid: Option<i32>,
    pub is_focused: bool,
    pub main_window_id: Option<u32>,
    pub window_x: f64,
    pub window_y: f64,
    pub window_width: f64,
    pub window_height: f64,
    pub login_required: bool,
    pub moments_window_id: Option<u32>,
    pub wechat_window_count: i32,
}

impl DesktopReadiness {
    pub fn is_ready_for_read(&self) -> bool {
        !self.screen_locked
            && self.screen_recording_granted
            && self.wechat_running
            && self.main_window_id.is_some()
            && !self.login_required
    }

    pub fn is_ready_for_send(&self) -> bool {
        self.is_ready_for_read() && self.accessibility_granted
    }

    pub fn status_detail(&self) -> String {
        if self.screen_locked {
            return "screen_locked: unlock host to use WeChat desktop".into();
        }
        if !self.screen_recording_granted || !self.accessibility_granted {
            return format!(
                "permissions_missing: accessibility={}, screen_recording={}",
                self.accessibility_granted, self.screen_recording_granted
            );
        }
        if !self.wechat_running {
            return "wechat_not_running: launch WeChat desktop and sign in".into();
        }
        if self.login_required {
            return "login_required: scan QR code in WeChat desktop".into();
        }
        if self.main_window_id.is_none() {
            return WINDOW_CLOSED_DETAIL.into();
        }
        format!(
            "connected (desktop:{}, pid={}, focused={}, windows={})",
            self.platform,
            self.wechat_pid.unwrap_or_default(),
            self.is_focused,
            self.wechat_window_count
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BubbleBg {
    Green,
    Red,
    #[default]
    Neutral,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct OcrBox {
    pub text: String,
    /// Normalized top-left X in [0.0, 1.0].
    pub x: f64,
    /// Normalized top-left Y in [0.0, 1.0].
    pub y: f64,
    /// Normalized width in [0.0, 1.0].
    pub w: f64,
    /// Normalized height in [0.0, 1.0].
    pub h: f64,
    #[serde(default)]
    pub confidence: f32,
    #[serde(default)]
    pub bg: BubbleBg,
    /// Ephemeral in-memory cropped avatar (`data:image/jpeg;base64,...`, <= 16 KiB).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar: Option<String>,
}

/// Redacted Debug impl: never logs OCR text content or avatar payloads.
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

#[derive(Debug, Clone, Copy, Default)]
pub struct CaptureOptions {
    pub fast_ocr: bool,
    /// Optional normalized ROI `(x, y, w, h)` in `[0, 1]`. `None` captures full window.
    pub roi: Option<(f64, f64, f64, f64)>,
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
    /// Normalized Y centers of WeChat red unread badges in the conversation list column.
    pub red_badge_ys: Vec<f64>,
}

impl fmt::Debug for DesktopSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DesktopSnapshot")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("capture_ms", &self.capture_ms)
            .field("ocr_ms", &self.ocr_ms)
            .field("used_sck", &self.used_sck)
            .field("is_focused", &self.is_focused)
            .field("box_count", &self.boxes.len())
            .field("red_badges", &self.red_badge_ys.len())
            .finish()
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct FrameFingerprint {
    pub full_hash: u64,
    pub conv_list_hash: u64,
    pub chat_pane_hash: u64,
    pub unread_badge_count: u32,
    pub width: i32,
    pub height: i32,
    pub capture_ms: f64,
    pub used_sck: bool,
}

#[derive(Clone, PartialEq, Eq)]
pub struct DesktopNotification {
    pub title: String,
    pub body: String,
    pub timestamp_ms: i64,
}

impl fmt::Debug for DesktopNotification {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DesktopNotification")
            .field("title_len", &self.title.len())
            .field("body_len", &self.body.len())
            .field("timestamp_ms", &self.timestamp_ms)
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MomentsPost {
    pub post_id: String,
    pub author: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_label: Option<String>,
    #[serde(default)]
    pub liked: bool,
}

impl fmt::Debug for MomentsPost {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MomentsPost")
            .field("post_id", &self.post_id)
            .field("author_len", &self.author.len())
            .field("text_len", &self.text.len())
            .field("liked", &self.liked)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MomentsBrowseResult {
    pub window_open: bool,
    pub posts: Vec<MomentsPost>,
    pub capture_ms: u64,
    pub ocr_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MomentsActionOutcome {
    pub post_id: String,
    pub liked: bool,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MiniProgramOutcome {
    pub opened: bool,
    pub target_hash: String,
    pub detail: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocateTargetKind {
    Conversation,
    Contact,
    GroupOwner,
}

impl LocateTargetKind {
    pub fn parse(raw: &str) -> Result<Self, DesktopError> {
        match raw.trim() {
            "conversation" => Ok(Self::Conversation),
            "contact" => Ok(Self::Contact),
            "group_owner" => Ok(Self::GroupOwner),
            other => Err(DesktopError::InvalidInput(format!(
                "invalid target_kind `{other}` (expected conversation|contact|group_owner)"
            ))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocatePrecision {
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

#[derive(Clone, PartialEq)]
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

impl fmt::Debug for ParsedConversation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ParsedConversation")
            .field("conversation_id", &self.conversation_id)
            .field("title_len", &self.title.len())
            .field("kind", &self.kind)
            .field("unread_count", &self.unread_count)
            .field("has_preview", &self.preview.is_some())
            .field("has_avatar", &self.avatar.is_some())
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct ParsedContact {
    pub contact_id: String,
    pub display_name: String,
    pub kind: PluginContactKind,
    pub handle: Option<String>,
    pub avatar: Option<String>,
}

impl fmt::Debug for ParsedContact {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ParsedContact")
            .field("contact_id", &self.contact_id)
            .field("name_len", &self.display_name.len())
            .field("kind", &self.kind)
            .field("has_avatar", &self.avatar.is_some())
            .finish()
    }
}

#[derive(Clone, PartialEq)]
pub struct ParsedMessage {
    pub message_id: String,
    pub outgoing: bool,
    pub sender: Option<String>,
    pub text: String,
    pub time_label: Option<String>,
    pub y: f64,
}

impl fmt::Debug for ParsedMessage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ParsedMessage")
            .field("message_id", &self.message_id)
            .field("outgoing", &self.outgoing)
            .field("has_sender", &self.sender.is_some())
            .field("text_len", &self.text.len())
            .finish()
    }
}

#[derive(Clone, Default)]
pub struct ParsedChatPane {
    pub header_raw: Option<String>,
    pub header_title: Option<String>,
    pub group_member_count: Option<u32>,
    pub messages: Vec<ParsedMessage>,
}

impl fmt::Debug for ParsedChatPane {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ParsedChatPane")
            .field("has_header", &self.header_title.is_some())
            .field("group_member_count", &self.group_member_count)
            .field("message_count", &self.messages.len())
            .finish()
    }
}

#[derive(Clone, Default)]
pub struct ParsedWindow {
    pub login_screen_detected: bool,
    pub conversations: Vec<ParsedConversation>,
    pub contacts: Vec<ParsedContact>,
    pub active_chat: ParsedChatPane,
}

/// Platform abstraction for personal WeChat desktop access.
///
/// Implementations exist for macOS (CoreGraphics/ScreenCaptureKit + Apple Vision),
/// Windows (UI Automation seam), and an in-memory mock for deterministic tests.
pub trait WeChatDesktopBackend: Send + Sync {
    /// Inspect running state, OS permissions, lock state, and focus state.
    /// NEVER steals window focus.
    fn inspect_readiness(&self) -> DesktopReadiness;

    /// Silently launch an installed WeChat desktop client in the background
    /// (e.g. `open -g -a WeChat` on macOS) and wait up to a bounded timeout for
    /// window/process readiness without stealing foreground focus.
    fn ensure_background_launched(&self) -> Result<DesktopReadiness, DesktopError> {
        Ok(self.inspect_readiness())
    }

    /// Capture WeChat window in memory (zero disk write, zero focus steal) and run OCR.
    fn capture_snapshot(&self, opts: CaptureOptions) -> Result<DesktopSnapshot, DesktopError>;

    /// Fast in-memory pixel fingerprint without running Vision OCR.
    fn capture_frame_fingerprint(&self) -> Result<FrameFingerprint, DesktopError>;

    /// Poll OS Notification Center for WeChat notifications in memory.
    fn poll_notifications(&self) -> Vec<DesktopNotification>;

    /// Fast header-only OCR read for fail-closed target verification before Send.
    fn read_active_chat_header(&self) -> Result<Option<String>, DesktopError>;

    /// Search/select a target conversation in WeChat desktop via window-scoped input,
    /// then read back the resulting active chat header title.
    fn select_conversation(&self, target_title: &str) -> Result<Option<String>, DesktopError>;

    /// Deliver `text` to the currently verified active chat window, restoring clipboard.
    fn deliver_text_to_active_chat(&self, text: &str) -> Result<(), DesktopError>;

    /// Extension action: read-only Moments feed capture strictly in memory.
    fn browse_moments(&self, limit: usize) -> Result<MomentsBrowseResult, DesktopError>;

    /// Extension action (approval-gated): like a Moments post.
    fn like_moments_post(
        &self,
        post_id: &str,
        author: Option<&str>,
    ) -> Result<MomentsActionOutcome, DesktopError>;

    /// Extension action (approval-gated): open a WeChat MiniProgram.
    fn open_miniprogram(
        &self,
        name: &str,
        app_id: Option<&str>,
    ) -> Result<MiniProgramOutcome, DesktopError>;

    /// Optional backend-provided contacts supplement (e.g. from Contacts pane or mock directory).
    fn list_extra_contacts(&self) -> Vec<ParsedContact> {
        Vec::new()
    }

    /// Explicitly launch (if closed) and activate/raise the WeChat desktop window
    /// so the user can visually inspect it. MUST ONLY be invoked by user-initiated
    /// `locate_target` — NEVER during background polling, reading, or silent auto-launch.
    fn activate_for_locate(&self) -> Result<DesktopReadiness, DesktopError> {
        Ok(self.inspect_readiness())
    }

    /// Attempt AXUIElement sidebar row lookup and selection (`AXPress`/`AXSelected`) on macOS.
    fn ax_locate_and_select_row(&self, _candidate_titles: &[String]) -> Option<ScreenRect> {
        None
    }

    /// Click the center of a matched sidebar row to navigate WeChat to that conversation.
    fn click_sidebar_row(&self, _rect: ScreenRect) -> Result<(), DesktopError> {
        Ok(())
    }

    /// Send Escape to dismiss an unsuccessful search popover without sending any message.
    fn dismiss_search_escape(&self) {}
}

/// Normalize a WeChat conversation title for stable ID hashing, deduplication, and
/// header matching: strips unread badges, status prefixes (`[草稿]`, `[有人@我]`, `[图片]`,
/// etc.), mute/pin icons, trailing timestamps, and trailing group member count `(N)` / `（N）`.
pub fn normalize_title(raw: &str) -> String {
    let mut s = strip_title_decorations(raw);
    s = strip_trailing_title_time(&s);
    s = strip_group_count_suffix(&s).0;
    s = strip_title_decorations(&s);
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim()
        .to_string()
}

/// Strip leading unread count badges, bracketed status tags (`[草稿]`, `[有人@我]`, `[图片]`,
/// `[3条]`, etc.), and mute/pin icons from a conversation title.
pub fn strip_title_decorations(raw: &str) -> String {
    const ICONS: &[char] = &['🔇', '🔕', '📌', '🔔', '💬', '•', '·', '●', '○'];
    let mut s = raw.trim().trim_matches(ICONS).trim().to_owned();

    loop {
        let before = s.clone();
        s = s.trim().trim_matches(ICONS).trim().to_owned();

        // Strip leading bracketed status/badge tags like `[草稿]`, `[有人@我]`, `[图片]`, `[3条]`
        if s.starts_with('[')
            && let Some(end) = s.find(']')
        {
            let tag = &s[1..end];
            if is_wechat_title_badge_tag(tag) {
                let rest = s[end + 1..].trim();
                if !rest.is_empty() {
                    s = rest.to_owned();
                }
            }
        }

        // Strip trailing bracketed status tags like `研发群 [免打扰]`
        if s.ends_with(']')
            && let Some(start) = s.rfind('[')
        {
            let tag = &s[start + 1..s.len() - 1];
            if is_wechat_title_badge_tag(tag) {
                let head = s[..start].trim();
                if !head.is_empty() {
                    s = head.to_owned();
                }
            }
        }

        // Strip leading OCR-merged numeric unread badge (e.g. "3 张三", "99+ 研发群")
        if let Some((head, tail)) = s.split_once(' ') {
            let h = head.trim();
            let t = tail.trim();
            if !t.is_empty() && is_unread_badge_token(h) {
                s = t.to_owned();
            }
        }

        if s == before {
            break;
        }
    }
    s
}

/// Extract an OCR-merged leading unread badge count from a title (e.g. `"99+ 研发群"` -> `Some(99)`).
pub fn extract_leading_title_unread(raw: &str) -> Option<u32> {
    let trimmed = raw.trim();
    if let Some((head, tail)) = trimmed.split_once(' ')
        && !tail.trim().is_empty()
        && is_unread_badge_token(head.trim())
    {
        return head.trim().trim_end_matches('+').parse::<u32>().ok();
    }
    if let Some(rest) = trimmed.strip_prefix('[')
        && let Some(end) = rest.find(']')
    {
        let inside = &rest[..end];
        let digits: String = inside.chars().take_while(|c| c.is_ascii_digit()).collect();
        if !digits.is_empty()
            && (inside.contains('条') || inside.to_ascii_lowercase().contains("msg"))
        {
            return digits.parse::<u32>().ok();
        }
    }
    None
}

fn is_unread_badge_token(token: &str) -> bool {
    let num = token.trim_end_matches('+');
    !num.is_empty()
        && num.len() <= 3
        && num.chars().all(|c| c.is_ascii_digit())
        && num.parse::<u32>().is_ok_and(|n| n > 0)
}

fn is_wechat_title_badge_tag(tag: &str) -> bool {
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
            | "动画表情"
            | "表情"
            | "链接"
            | "位置"
            | "红包"
            | "转账"
            | "置顶"
            | "免打扰"
            | "消息免打扰"
            | "语音通话"
            | "视频通话"
            | "聊天记录"
            | "小程序"
            | "名片"
    ) || matches!(
        lower.as_str(),
        "draft"
            | "mentioned"
            | "image"
            | "photo"
            | "voice"
            | "video"
            | "file"
            | "sticker"
            | "muted"
    ) {
        return true;
    }
    let digits: String = t.chars().take_while(|c| c.is_ascii_digit()).collect();
    !digits.is_empty()
        && (t.ends_with('条')
            || t.len() == digits.len()
            || lower.ends_with("msg")
            || lower.ends_with("msgs"))
}

fn strip_trailing_title_time(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some((head, tail)) = trimmed.rsplit_once(' ') {
        let h = head.trim();
        let t = tail.trim();
        // Check two-token timestamps first (e.g. "Alice 上午 10:30" or "Alice 10:30 AM")
        // so the meridiem prefix isn't left dangling behind.
        if let Some((h2, mid)) = h.rsplit_once(' ') {
            let combined = format!("{} {}", mid.trim(), t);
            if !h2.trim().is_empty() && looks_like_title_time(&combined) {
                return h2.trim().to_owned();
            }
        }
        if !h.is_empty() && looks_like_title_time(t) {
            return h.to_owned();
        }
    }
    trimmed.to_owned()
}

fn looks_like_title_time(s: &str) -> bool {
    let t = s.trim();
    if t.is_empty() || t.len() > 24 {
        return false;
    }
    let stripped_meridiem = t
        .strip_prefix("上午")
        .or_else(|| t.strip_prefix("下午"))
        .or_else(|| t.strip_prefix("凌晨"))
        .or_else(|| t.strip_prefix("晚上"))
        .unwrap_or(t)
        .trim();
    let stripped_ampm = stripped_meridiem
        .strip_suffix("AM")
        .or_else(|| stripped_meridiem.strip_suffix("PM"))
        .or_else(|| stripped_meridiem.strip_suffix("am"))
        .or_else(|| stripped_meridiem.strip_suffix("pm"))
        .unwrap_or(stripped_meridiem)
        .trim();
    if let Some((hh, mm)) = stripped_ampm.split_once(':')
        && !hh.is_empty()
        && hh.len() <= 2
        && mm.len() == 2
        && hh.chars().all(|c| c.is_ascii_digit())
        && mm.chars().all(|c| c.is_ascii_digit())
    {
        return true;
    }
    if matches!(
        t,
        "刚刚"
            | "今天"
            | "昨天"
            | "前天"
            | "Today"
            | "Yesterday"
            | "Monday"
            | "Tuesday"
            | "Wednesday"
            | "Thursday"
            | "Friday"
            | "Saturday"
            | "Sunday"
    ) {
        return true;
    }
    if t.starts_with("星期") || (t.starts_with("周") && t.chars().count() == 2) {
        return true;
    }
    if t.contains('月') && t.ends_with('日') && t.chars().any(|c| c.is_ascii_digit()) {
        return true;
    }
    t.contains('/') && t.chars().all(|c| c.is_ascii_digit() || c == '/')
}

/// Strips trailing group member count suffix `(N)` or `（N）` if present.
/// Returns `(clean_title, Some(member_count))` when detected.
pub fn strip_group_count_suffix(raw: &str) -> (String, Option<u32>) {
    let s = raw.trim();
    for (open, close) in [('(', ')'), ('（', '）')] {
        if let Some(without_close) = s.strip_suffix(close)
            && let Some(pos) = without_close.rfind(open)
        {
            let inside = without_close[pos + open.len_utf8()..].trim();
            if !inside.is_empty()
                && inside.len() <= 5
                && inside.chars().all(|c| c.is_ascii_digit())
                && let Ok(count) = inside.parse::<u32>()
                && count >= 2
            {
                let prefix = without_close[..pos].trim();
                if !prefix.is_empty() {
                    return (prefix.to_string(), Some(count));
                }
            }
        }
    }
    (s.to_string(), None)
}

/// Deterministic opaque conversation identifier safe for `emo-store` metadata.
/// Private friend/group titles NEVER appear in `conversation_id`.
pub fn conversation_id_for_title(title: &str) -> String {
    let norm = normalize_title(title).to_lowercase();
    let digest = Sha256::digest(format!("wx_conv_v1:{norm}").as_bytes());
    format!("wx_conv_{}", hex::encode(&digest[..8]))
}

/// Deterministic opaque contact identifier safe for references.
pub fn contact_id_for_name(name: &str, kind: PluginContactKind) -> String {
    let tag = match kind {
        PluginContactKind::Friend => "f",
        PluginContactKind::Group => "g",
        PluginContactKind::Other => "o",
    };
    let norm = normalize_title(name).to_lowercase();
    let digest = Sha256::digest(format!("wx_contact_v1:{tag}:{norm}").as_bytes());
    format!("wx_contact_{tag}_{}", hex::encode(&digest[..8]))
}

/// Metadata-only sender hash (`sha256:<hex>`).
pub fn sender_hash(sender_key: &str) -> String {
    let digest = Sha256::digest(sender_key.as_bytes());
    format!("sha256:{}", hex::encode(digest))
}

/// Deterministic content fingerprint used strictly in memory for deduplication.
pub fn short_content_hash(parts: &[&str]) -> String {
    let mut hasher = Sha256::new();
    for p in parts {
        hasher.update(p.as_bytes());
        hasher.update([0x1f]);
    }
    hex::encode(&hasher.finalize()[..10])
}

/// Strict fail-closed match between an OCR-observed active chat header and the intended target title.
///
/// Matches exact normalized titles (case-insensitive, trailing group count stripped).
/// Also tolerates ellipsis truncation in long WeChat headers ONLY when the observed
/// prefix is >= 6 Unicode chars and matches the start of the target title.
pub fn header_matches_target(observed_header: &str, target_title: &str) -> bool {
    let obs = normalize_title(observed_header).to_lowercase();
    let tgt = normalize_title(target_title).to_lowercase();
    if obs.is_empty() || tgt.is_empty() {
        return false;
    }
    if obs == tgt {
        return true;
    }
    // WeChat truncates long titles with `...` or `…` in narrow windows.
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

/// Parse single, comma/semicolon-separated, or JSON-array target specifications from `conversation_id`.
pub fn parse_send_targets(raw: &str) -> Result<Vec<String>, DesktopError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(DesktopError::InvalidInput(
            "conversation_id must not be empty".into(),
        ));
    }

    let items: Vec<String> = if trimmed.starts_with('[') {
        let parsed: Vec<String> = serde_json::from_str(trimmed).map_err(|_| {
            DesktopError::InvalidInput("invalid JSON array in conversation_id".into())
        })?;
        parsed
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    } else if trimmed.contains(',') || trimmed.contains(';') {
        trimmed
            .split([',', ';'])
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    } else {
        vec![trimmed.to_string()]
    };

    if items.is_empty() {
        return Err(DesktopError::InvalidInput(
            "no send targets specified".into(),
        ));
    }
    if items.len() > MAX_TARGETS_PER_SEND {
        return Err(DesktopError::InvalidInput(format!(
            "too many send targets (max {MAX_TARGETS_PER_SEND})"
        )));
    }
    for item in &items {
        if item.bytes().any(|b| b < 0x20 || b == 0x7f) {
            return Err(DesktopError::InvalidInput(
                "send target contains control characters".into(),
            ));
        }
    }
    Ok(items)
}

pub fn now_unix_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_group_count_handles_ascii_and_cjk_parens() {
        assert_eq!(
            strip_group_count_suffix("Core Team (12)"),
            ("Core Team".into(), Some(12))
        );
        assert_eq!(
            strip_group_count_suffix("研发群（8）"),
            ("研发群".into(), Some(8))
        );
        assert_eq!(
            strip_group_count_suffix("Alice (Work)"),
            ("Alice (Work)".into(), None)
        );
        assert_eq!(
            strip_group_count_suffix("Bob (1)"),
            ("Bob (1)".into(), None)
        );
    }

    #[test]
    fn header_matching_is_strict_and_fail_closed() {
        assert!(header_matches_target("Alice", "Alice"));
        assert!(header_matches_target("Core Team (14)", "Core Team"));
        assert!(header_matches_target("研发讨论群（23）", "研发讨论群"));
        assert!(header_matches_target(
            "Very Long Project Group...",
            "Very Long Project Group Name 2026"
        ));
        // Must fail closed on mismatch or short ambiguous prefix
        assert!(!header_matches_target("Bob", "Alice"));
        assert!(!header_matches_target("Al...", "Alice"));
        assert!(!header_matches_target("", "Alice"));
    }

    #[test]
    fn conversation_id_is_opaque_and_deterministic() {
        let id1 = conversation_id_for_title("Secret Friend Name");
        let id2 = conversation_id_for_title("  Secret Friend Name (5) ");
        assert_eq!(id1, id2);
        assert!(id1.starts_with("wx_conv_"));
        assert!(!id1.contains("Secret"));
        assert!(!id1.contains("Friend"));
    }

    #[test]
    fn parse_send_targets_handles_single_csv_and_json_array() {
        assert_eq!(parse_send_targets("Alice").unwrap(), vec!["Alice"]);
        assert_eq!(
            parse_send_targets("Alice, Bob ; Team Group").unwrap(),
            vec!["Alice", "Bob", "Team Group"]
        );
        assert_eq!(
            parse_send_targets(r#"["wx_conv_1","Team Group"]"#).unwrap(),
            vec!["wx_conv_1", "Team Group"]
        );
        assert!(parse_send_targets("").is_err());
        assert!(parse_send_targets("[]").is_err());
    }

    #[test]
    fn normalize_title_strips_badges_status_tags_mute_icons_and_timestamps() {
        assert_eq!(normalize_title("[草稿] 研发群 (12) 14:20"), "研发群");
        assert_eq!(normalize_title("[有人@我] 研发群 (12) 🔇"), "研发群");
        assert_eq!(normalize_title("99+ 研发群 昨天"), "研发群");
        assert_eq!(normalize_title("[图片] Alice 上午 10:30"), "Alice");
        assert_eq!(normalize_title("3 Bob 🔕"), "Bob");
        assert_eq!(
            conversation_id_for_title("[有人@我] 研发群 (12) 14:20"),
            conversation_id_for_title("研发群")
        );
        assert_eq!(extract_leading_title_unread("99+ 研发群"), Some(99));
        assert_eq!(extract_leading_title_unread("[3条] 产品群"), Some(3));
    }
}
