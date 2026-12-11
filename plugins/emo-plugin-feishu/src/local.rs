//! Priority 1 zero-relogin local Feishu reuse:
//! 1. Authenticated official `lark-cli` on the host (`im`, `contact`, `docs`, `calendar`)
//! 2. Signed-in local `Feishu.app` / `Lark.app` desktop client
//!
//! Strictly in-memory with bounded timeouts, zero disk persistence, and zero shell interpolation.

use std::collections::{HashMap, HashSet, VecDeque};
#[cfg(target_os = "macos")]
use std::ffi::{CStr, CString, c_char};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
#[cfg(target_os = "macos")]
use std::time::Instant;

use emo_proto::{
    Envelope, MessageKind, MessageView, PluginContact, PluginContactKind, PluginConversation,
    PluginConversationKind,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::process::Command;
use tokio::sync::Mutex;

use crate::avatar::{AvatarCache, extract_avatar_url};
use crate::config::CHANNEL_ID;
use crate::content::{normalize_feishu_content, resolve_feishu_sender_label};
use crate::transport::now_unix_ms;

const CLI_PROBE_TIMEOUT: Duration = Duration::from_secs(4);
const CLI_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_SEEN_IDS: usize = 2_048;
pub const ENV_AUTO_LAUNCH: &str = "EMO_FEISHU_AUTO_LAUNCH";
pub const ENV_POLL_MS: &str = "EMO_FEISHU_POLL_MS";
pub const DEFAULT_LOCAL_POLL_MS: u64 = 10_000;
const FEISHU_SIDEBAR_MIN_X: f64 = 0.055;
const FEISHU_DEFAULT_DIVIDER_X: f64 = 0.310;
const FEISHU_SIDEBAR_MIN_Y: f64 = 0.075;

#[cfg(target_os = "macos")]
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
struct EmoFeishuReadinessC {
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
    window_count: i32,
    app_variant: i32,
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn emo_feishu_inspect_readiness(out: *mut EmoFeishuReadinessC);
    fn emo_feishu_capture_and_ocr(
        window_id: u32,
        fast_mode: i32,
        out_json: *mut *mut c_char,
        out_capture_ms: *mut f64,
        out_ocr_ms: *mut f64,
        out_width: *mut i32,
        out_height: *mut i32,
        out_used_sck: *mut i32,
    ) -> i32;
    fn emo_feishu_free_string(ptr: *mut c_char);
    fn emo_feishu_activate_app(pid: i32) -> i32;
    fn emo_feishu_post_click_to_pid(pid: i32, screen_x: f64, screen_y: f64) -> i32;
    fn emo_feishu_ax_locate_row(
        pid: i32,
        query: *const c_char,
        press: i32,
        out_x: *mut f64,
        out_y: *mut f64,
        out_w: *mut f64,
        out_h: *mut f64,
    ) -> i32;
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

#[derive(Debug, Clone, Default)]
pub struct FeishuDesktopReadiness {
    pub platform: &'static str,
    pub accessibility_granted: bool,
    pub screen_recording_granted: bool,
    pub screen_locked: bool,
    pub app_running: bool,
    pub app_pid: Option<i32>,
    pub main_window_id: Option<u32>,
    pub window_x: f64,
    pub window_y: f64,
    pub window_width: f64,
    pub window_height: f64,
    pub app_name: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct FeishuOcrBox {
    pub text: String,
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
    #[serde(default)]
    pub confidence: f32,
}

#[cfg(target_os = "macos")]
#[derive(Debug, Default, Deserialize)]
struct RawFeishuOcrPayload {
    #[serde(default)]
    boxes: Vec<FeishuOcrBox>,
}

#[derive(Clone, Default)]
pub struct FeishuDesktopSnapshot {
    pub width: i32,
    pub height: i32,
    pub boxes: Vec<FeishuOcrBox>,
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

/// Build an official Feishu / Lark desktop deep link for `oc_*` (chat) or `ou_*` (user) IDs.
pub fn build_feishu_deep_link(target_id: Option<&str>, prefer_lark_scheme: bool) -> Option<String> {
    let raw = target_id?.trim();
    if raw.is_empty() {
        return None;
    }
    let clean = raw
        .strip_prefix("chat:")
        .or_else(|| raw.strip_prefix("group:"))
        .or_else(|| raw.strip_prefix("dm:"))
        .or_else(|| raw.strip_prefix("user:"))
        .or_else(|| raw.strip_prefix("open_id:"))
        .unwrap_or(raw)
        .trim();
    if clean.len() < 4
        || clean.len() > 128
        || !clean
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return None;
    }
    let scheme = if prefer_lark_scheme { "lark" } else { "feishu" };
    if clean.starts_with("oc_") {
        Some(format!(
            "{scheme}://applink.feishu.cn/client/chat/open?openChatId={clean}"
        ))
    } else if clean.starts_with("ou_") {
        Some(format!(
            "{scheme}://applink.feishu.cn/client/chat/open?openId={clean}"
        ))
    } else {
        None
    }
}

fn feishu_chat_pane_rect(readiness: &FeishuDesktopReadiness) -> ScreenRect {
    let pane_x = readiness.window_x + FEISHU_DEFAULT_DIVIDER_X * readiness.window_width;
    let pane_w = ((1.0 - FEISHU_DEFAULT_DIVIDER_X) * readiness.window_width).max(16.0);
    ScreenRect {
        x: pane_x.round(),
        y: readiness.window_y.round(),
        width: pane_w.round(),
        height: readiness.window_height.round().max(16.0),
    }
}

fn normalize_locate_label(raw: &str) -> String {
    let trimmed = raw.trim();
    let mut base = trimmed;
    for (open, close) in [('(', ')'), ('（', '）')] {
        if let Some(without_close) = base.strip_suffix(close)
            && let Some(pos) = without_close.rfind(open)
        {
            let inside = without_close[pos + open.len_utf8()..].trim();
            if !inside.is_empty() && inside.len() <= 5 && inside.chars().all(|c| c.is_ascii_digit())
            {
                let prefix = without_close[..pos].trim();
                if !prefix.is_empty() {
                    base = prefix;
                    break;
                }
            }
        }
    }
    base.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn is_feishu_sidebar_chrome(raw: &str) -> bool {
    let s = raw.trim();
    if s.is_empty() {
        return true;
    }
    matches!(
        s,
        "消息"
            | "搜索"
            | "全部"
            | "未读"
            | "@我"
            | "置顶"
            | "单聊"
            | "群聊"
            | "文档"
            | "云文档"
            | "日历"
            | "通讯录"
            | "工作台"
            | "会议"
            | "更多"
            | "Messenger"
            | "Search"
            | "All"
            | "Unread"
            | "Docs"
            | "Calendar"
            | "Contacts"
            | "Workplace"
            | "Feishu"
            | "Lark"
            | "飞书"
    )
}

fn locate_label_matches(observed: &str, candidate: &str) -> bool {
    let obs = normalize_locate_label(observed).to_lowercase();
    let cand = normalize_locate_label(candidate).to_lowercase();
    if obs.is_empty() || cand.is_empty() {
        return false;
    }
    if obs == cand {
        return true;
    }
    if cand.chars().count() >= 2 && (obs.contains(&cand) || cand.contains(&obs)) {
        return true;
    }
    false
}

/// Isolate a target conversation, contact, or group row inside a captured Feishu/Lark
/// desktop sidebar OCR snapshot and convert normalized bounds to screen coordinates.
pub fn locate_sidebar_row_rect(
    snapshot: &FeishuDesktopSnapshot,
    readiness: &FeishuDesktopReadiness,
    candidate_titles: &[String],
) -> Option<ScreenRect> {
    if readiness.window_width <= 0.0 || readiness.window_height <= 0.0 {
        return None;
    }
    if candidate_titles.iter().all(|c| c.trim().is_empty()) {
        return None;
    }

    let divider_x = FEISHU_DEFAULT_DIVIDER_X;
    let col_x = FEISHU_SIDEBAR_MIN_X;
    let col_w = (divider_x - col_x).clamp(0.16, 0.36);

    let matched = snapshot.boxes.iter().find(|b| {
        b.x >= FEISHU_SIDEBAR_MIN_X
            && b.x < divider_x
            && b.y >= FEISHU_SIDEBAR_MIN_Y
            && b.y < 0.985
            && !is_feishu_sidebar_chrome(&b.text)
            && candidate_titles
                .iter()
                .any(|cand| locate_label_matches(&b.text, cand))
    })?;

    let row_h = (matched.h * 2.5).clamp(0.052, 0.100);
    let top = (matched.y - row_h * 0.20).clamp(FEISHU_SIDEBAR_MIN_Y, 0.94);
    let height = row_h.min((0.985 - top).max(0.045));

    Some(ScreenRect {
        x: (readiness.window_x + col_x * readiness.window_width).round(),
        y: (readiness.window_y + top * readiness.window_height).round(),
        width: (col_w * readiness.window_width).round().max(16.0),
        height: (height * readiness.window_height).round().max(16.0),
    })
}

#[cfg(target_os = "macos")]
fn inspect_feishu_desktop_readiness() -> FeishuDesktopReadiness {
    let mut c = EmoFeishuReadinessC::default();
    unsafe { emo_feishu_inspect_readiness(&mut c) };
    let app_name = match c.app_variant {
        2 => "Lark".to_owned(),
        1 => "Feishu".to_owned(),
        _ => {
            if is_macos_app_installed("Lark") && !is_macos_app_installed("Feishu") {
                "Lark".to_owned()
            } else {
                "Feishu".to_owned()
            }
        }
    };
    FeishuDesktopReadiness {
        platform: "macos",
        accessibility_granted: c.accessibility_granted != 0,
        screen_recording_granted: c.screen_recording_granted != 0,
        screen_locked: c.screen_locked != 0,
        app_running: c.app_running != 0,
        app_pid: (c.app_pid > 0).then_some(c.app_pid),
        main_window_id: (c.main_window_id > 0).then_some(c.main_window_id),
        window_x: c.main_x,
        window_y: c.main_y,
        window_width: c.main_w,
        window_height: c.main_h,
        app_name,
    }
}

#[cfg(target_os = "macos")]
fn capture_feishu_snapshot(window_id: u32) -> Option<FeishuDesktopSnapshot> {
    let mut json_ptr: *mut c_char = std::ptr::null_mut();
    let mut cap_ms = 0.0f64;
    let mut ocr_ms = 0.0f64;
    let mut width = 0i32;
    let mut height = 0i32;
    let mut used_sck = 0i32;

    let rc = unsafe {
        emo_feishu_capture_and_ocr(
            window_id,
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
            unsafe { emo_feishu_free_string(json_ptr) };
        }
        return None;
    }
    let json_str = unsafe { CStr::from_ptr(json_ptr).to_string_lossy().into_owned() };
    unsafe { emo_feishu_free_string(json_ptr) };

    let payload: RawFeishuOcrPayload = serde_json::from_str(&json_str).ok()?;
    Some(FeishuDesktopSnapshot {
        width,
        height,
        boxes: payload.boxes,
    })
}

/// Explicitly bring Feishu/Lark forward ONLY during user-initiated `locate_target`.
#[cfg(target_os = "macos")]
fn activate_feishu_for_locate() -> Result<FeishuDesktopReadiness, String> {
    let initial = inspect_feishu_desktop_readiness();
    if initial.screen_locked {
        return Err("macOS screen is locked; unlock the host before locating Feishu/Lark".into());
    }

    let app_name = if initial.app_running {
        initial.app_name.clone()
    } else if is_macos_app_installed("Feishu") {
        "Feishu".to_owned()
    } else if is_macos_app_installed("Lark") {
        "Lark".to_owned()
    } else {
        return Err("Feishu/Lark desktop app is not running or installed".into());
    };

    let _ = std::process::Command::new("open")
        .args(["-a", &app_name])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();

    let pid = initial.app_pid.unwrap_or(0);
    let _ = unsafe { emo_feishu_activate_app(pid) };

    let deadline = Instant::now() + Duration::from_millis(2500);
    loop {
        let cur = inspect_feishu_desktop_readiness();
        if cur.app_running
            && cur.main_window_id.is_some()
            && cur.window_width > 0.0
            && cur.window_height > 0.0
        {
            return Ok(cur);
        }
        if Instant::now() >= deadline {
            if !cur.app_running {
                return Err("Feishu/Lark desktop app is not running".into());
            }
            return Err("Feishu/Lark main window not found".into());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(target_os = "macos")]
fn ax_locate_feishu_row(pid: i32, candidate_titles: &[String], press: bool) -> Option<ScreenRect> {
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
            emo_feishu_ax_locate_row(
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
            break;
        }
    }
    None
}

/// Locate a target in Feishu/Lark desktop via native deep link (`lark://` / `feishu://`)
/// for `oc_*` / `ou_*` IDs, or via AXUIElement / OCR sidebar selection with honest
/// main-window fallback.
pub async fn locate_feishu_target(
    params: &Value,
    mut candidate_titles: Vec<String>,
    offline_mock: bool,
) -> Result<Value, String> {
    let (target_kind, target_id, display_name) = parse_locate_params(params)?;
    if let Some(ref name) = display_name {
        candidate_titles.push(name.clone());
    }
    if let Some(ref tid) = target_id
        && !tid.starts_with("oc_")
        && !tid.starts_with("ou_")
        && !tid.starts_with("user:")
    {
        candidate_titles.push(tid.clone());
    }

    if offline_mock || params.get("mock_window").is_some() {
        let app_name = params
            .get("mock_app")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("Feishu")
            .to_owned();
        let prefer_lark = app_name.eq_ignore_ascii_case("lark");
        let readiness = FeishuDesktopReadiness {
            platform: "mock",
            accessibility_granted: params
                .get("mock_accessibility")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            screen_recording_granted: true,
            screen_locked: false,
            app_running: true,
            app_pid: Some(4242),
            main_window_id: Some(9001),
            window_x: params
                .pointer("/mock_window/x")
                .and_then(Value::as_f64)
                .unwrap_or(100.0),
            window_y: params
                .pointer("/mock_window/y")
                .and_then(Value::as_f64)
                .unwrap_or(80.0),
            window_width: params
                .pointer("/mock_window/width")
                .and_then(Value::as_f64)
                .unwrap_or(1200.0),
            window_height: params
                .pointer("/mock_window/height")
                .and_then(Value::as_f64)
                .unwrap_or(800.0),
            app_name: app_name.clone(),
        };
        let window_rect = ScreenRect {
            x: readiness.window_x.round(),
            y: readiness.window_y.round(),
            width: readiness.window_width.round().max(16.0),
            height: readiness.window_height.round().max(16.0),
        };
        let mock_boxes: Vec<FeishuOcrBox> = params
            .get("mock_boxes")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();
        let snap = FeishuDesktopSnapshot {
            width: readiness.window_width as i32,
            height: readiness.window_height as i32,
            boxes: mock_boxes,
        };
        let deep_link = build_feishu_deep_link(target_id.as_deref(), prefer_lark);
        let row_rect = locate_sidebar_row_rect(&snap, &readiness, &candidate_titles);
        let outcome = if deep_link.is_some() {
            LocateTargetOutcome {
                located: true,
                precision: LocatePrecision::DeepLink,
                app: app_name,
                rect: row_rect.unwrap_or_else(|| feishu_chat_pane_rect(&readiness)),
                detail: Some("opened target chat in Feishu/Lark via native deep link".into()),
                hint: None,
            }
        } else if !readiness.accessibility_granted {
            LocateTargetOutcome {
                located: true,
                precision: LocatePrecision::WindowFallback,
                app: app_name,
                rect: window_rect,
                detail: Some(
                    "accessibility permission missing; fell back to Feishu/Lark main window bounds"
                        .into(),
                ),
                hint: Some("授予辅助功能权限后可精准定位到具体联系人/会话行".into()),
            }
        } else if let Some(rect) = row_rect {
            LocateTargetOutcome {
                located: true,
                precision: LocatePrecision::ExactRow,
                app: app_name,
                rect,
                detail: Some("selected target row in Feishu/Lark sidebar".into()),
                hint: None,
            }
        } else {
            LocateTargetOutcome {
                located: true,
                precision: LocatePrecision::WindowFallback,
                app: app_name,
                rect: window_rect,
                detail: Some(
                    "exact sidebar row not visible; fell back to Feishu/Lark main window bounds"
                        .into(),
                ),
                hint: Some("未能定位到精确会话行，已激活 Feishu/Lark 主窗口".into()),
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
                let initial = inspect_feishu_desktop_readiness();
                if initial.screen_locked {
                    return Err(
                        "macOS screen is locked; unlock the host before locating Feishu/Lark"
                            .into(),
                    );
                }
                let prefer_lark = initial.app_name.eq_ignore_ascii_case("lark")
                    || (is_macos_app_installed("Lark") && !is_macos_app_installed("Feishu"));

                // 1. Prefer native Feishu/Lark deep link for `oc_*` / `ou_*` IDs.
                if let Some(deep_link_url) =
                    build_feishu_deep_link(target_id.as_deref(), prefer_lark)
                {
                    let status = std::process::Command::new("open")
                        .arg(&deep_link_url)
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status();
                    if status.is_ok_and(|s| s.success()) {
                        std::thread::sleep(Duration::from_millis(280));
                        let readiness = activate_feishu_for_locate()?;
                        let pid = readiness.app_pid.unwrap_or(0);
                        let row_rect = if readiness.accessibility_granted {
                            ax_locate_feishu_row(pid, &candidate_titles, false)
                        } else {
                            None
                        }
                        .or_else(|| {
                            if readiness.screen_recording_granted
                                && let Some(win_id) = readiness.main_window_id
                                && let Some(snap) = capture_feishu_snapshot(win_id)
                            {
                                locate_sidebar_row_rect(&snap, &readiness, &candidate_titles)
                            } else {
                                None
                            }
                        });
                        let rect = row_rect.unwrap_or_else(|| feishu_chat_pane_rect(&readiness));
                        return Ok(LocateTargetOutcome {
                            located: true,
                            precision: LocatePrecision::DeepLink,
                            app: readiness.app_name,
                            rect,
                            detail: Some(
                                "navigated directly to target chat in Feishu/Lark via native deep link"
                                    .into(),
                            ),
                            hint: None,
                        });
                    }
                }

                // 2. Fallback to activating app and selecting sidebar row via AX / OCR.
                let readiness = activate_feishu_for_locate()?;
                let window_rect = ScreenRect {
                    x: readiness.window_x.round(),
                    y: readiness.window_y.round(),
                    width: readiness.window_width.round().max(16.0),
                    height: readiness.window_height.round().max(16.0),
                };
                if !readiness.accessibility_granted {
                    return Ok(LocateTargetOutcome {
                        located: true,
                        precision: LocatePrecision::WindowFallback,
                        app: readiness.app_name,
                        rect: window_rect,
                        detail: Some(
                            "accessibility permission missing; activated Feishu/Lark main window"
                                .into(),
                        ),
                        hint: Some("授予辅助功能权限后可精准定位到具体联系人/会话行".into()),
                    });
                }

                let pid = readiness.app_pid.unwrap_or(0);
                if let Some(ax_rect) = ax_locate_feishu_row(pid, &candidate_titles, true) {
                    std::thread::sleep(Duration::from_millis(180));
                    return Ok(LocateTargetOutcome {
                        located: true,
                        precision: LocatePrecision::ExactRow,
                        app: readiness.app_name,
                        rect: ax_rect,
                        detail: Some("selected target row in Feishu/Lark sidebar via AX".into()),
                        hint: None,
                    });
                }

                if readiness.screen_recording_granted
                    && let Some(win_id) = readiness.main_window_id
                    && let Some(snap) = capture_feishu_snapshot(win_id)
                    && let Some(row_rect) =
                        locate_sidebar_row_rect(&snap, &readiness, &candidate_titles)
                {
                    let _ = unsafe {
                        emo_feishu_post_click_to_pid(
                            pid,
                            row_rect.x + row_rect.width * 0.5,
                            row_rect.y + row_rect.height * 0.5,
                        )
                    };
                    std::thread::sleep(Duration::from_millis(200));
                    return Ok(LocateTargetOutcome {
                        located: true,
                        precision: LocatePrecision::ExactRow,
                        app: readiness.app_name,
                        rect: row_rect,
                        detail: Some(
                            "selected target row in Feishu/Lark sidebar via OCR + click".into(),
                        ),
                        hint: None,
                    });
                }

                Ok(LocateTargetOutcome {
                    located: true,
                    precision: LocatePrecision::WindowFallback,
                    app: readiness.app_name,
                    rect: window_rect,
                    detail: Some(
                        "exact sidebar row not visible; fell back to Feishu/Lark main window bounds"
                            .into(),
                    ),
                    hint: Some("当前侧边栏未见该会话行，已激活 Feishu/Lark 主窗口".into()),
                })
            })
            .await
            .map_err(|e| format!("feishu locate task failed: {e}"))??;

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
            "locate_target for Feishu/Lark desktop is not supported on {}",
            std::env::consts::OS
        ))
    }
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
async fn silent_background_launch(app_name: &str) -> bool {
    let fut = Command::new("open")
        .args(silent_launch_args(app_name))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    if !matches!(
        tokio::time::timeout(CLI_PROBE_TIMEOUT, fut).await,
        Ok(Ok(st)) if st.success()
    ) {
        return false;
    }
    tokio::time::sleep(Duration::from_millis(600)).await;
    is_macos_process_running(app_name).await
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalFeishuKind {
    LarkCli,
    DesktopApp,
}

impl LocalFeishuKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LarkCli => "local_cli",
            Self::DesktopApp => "desktop",
        }
    }

    pub const fn display_name(self) -> &'static str {
        match self {
            Self::LarkCli => "lark-cli",
            Self::DesktopApp => "Feishu/Lark Desktop",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalFeishuDetection {
    pub kind: Option<LocalFeishuKind>,
    pub detail: String,
}

/// Auto-detects authenticated `lark-cli` first, then running `Feishu.app` / `Lark.app`.
/// When `probe_override` is `Some(...)`, skips host OS probes for hermetic tests.
pub async fn detect_local_feishu(
    probe_override: Option<Option<LocalFeishuKind>>,
) -> LocalFeishuDetection {
    if let Some(over) = probe_override {
        return match over {
            Some(kind) => LocalFeishuDetection {
                kind: Some(kind),
                detail: format!("detected {} (override)", kind.display_name()),
            },
            None => LocalFeishuDetection {
                kind: None,
                detail: "no local Feishu CLI or desktop detected (override)".to_owned(),
            },
        };
    }

    if probe_lark_cli_authenticated().await {
        return LocalFeishuDetection {
            kind: Some(LocalFeishuKind::LarkCli),
            detail: "detected authenticated official lark-cli".to_owned(),
        };
    }

    #[cfg(target_os = "macos")]
    {
        for app in ["Feishu", "Lark"] {
            if is_macos_process_running(app).await {
                return LocalFeishuDetection {
                    kind: Some(LocalFeishuKind::DesktopApp),
                    detail: format!("detected running local {app}.app"),
                };
            }
        }
        if auto_launch_enabled(None) {
            for app in ["Feishu", "Lark"] {
                if is_macos_app_installed(app) && silent_background_launch(app).await {
                    return LocalFeishuDetection {
                        kind: Some(LocalFeishuKind::DesktopApp),
                        detail: format!(
                            "silently launched local {app}.app in background (open -g -a)"
                        ),
                    };
                }
            }
        }
    }

    LocalFeishuDetection {
        kind: None,
        detail: "no authenticated lark-cli or running Feishu/Lark desktop found".to_owned(),
    }
}

/// Build a deduplicated `PATH` ensuring standard macOS/Unix user and Homebrew
/// binary directories (`/opt/homebrew/bin`, `/usr/local/bin`, `$HOME/.local/bin`,
/// `$HOME/.emo/bin`) are present alongside existing `PATH` entries.
pub fn augmented_path() -> OsString {
    let existing = std::env::var_os("PATH");
    let home = std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    augmented_path_from(existing.as_deref(), home.as_deref())
}

pub fn augmented_path_from(existing_path: Option<&OsStr>, home_dir: Option<&Path>) -> OsString {
    #[cfg(unix)]
    {
        let mut dirs: Vec<PathBuf> = Vec::new();
        let mut seen: HashSet<PathBuf> = HashSet::new();
        let mut push_unique = |dir: PathBuf| {
            if !dir.as_os_str().is_empty() && seen.insert(dir.clone()) {
                dirs.push(dir);
            }
        };

        let mut had_existing = false;
        if let Some(raw) = existing_path {
            for dir in std::env::split_paths(raw) {
                if !dir.as_os_str().is_empty() {
                    had_existing = true;
                    push_unique(dir);
                }
            }
        }

        push_unique(PathBuf::from("/opt/homebrew/bin"));
        push_unique(PathBuf::from("/usr/local/bin"));
        if let Some(home) = home_dir {
            push_unique(home.join(".local").join("bin"));
            push_unique(home.join(".emo").join("bin"));
        }
        if !had_existing {
            for sys_dir in ["/usr/bin", "/bin", "/usr/sbin", "/sbin"] {
                push_unique(PathBuf::from(sys_dir));
            }
        }

        std::env::join_paths(dirs).unwrap_or_else(|_| existing_path.unwrap_or_default().to_owned())
    }
    #[cfg(not(unix))]
    {
        let _ = home_dir;
        existing_path.unwrap_or_default().to_owned()
    }
}

fn resolve_lark_cli(path_env: &OsStr) -> PathBuf {
    for dir in std::env::split_paths(path_env) {
        let candidate = dir.join("lark-cli");
        if candidate.is_file() {
            return candidate;
        }
    }
    PathBuf::from("lark-cli")
}

async fn probe_lark_cli_authenticated() -> bool {
    let path_env = augmented_path();
    let bin = resolve_lark_cli(&path_env);
    let fut = Command::new(&bin)
        .args(["auth", "status", "--json"])
        .env("PATH", &path_env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output();
    match tokio::time::timeout(CLI_PROBE_TIMEOUT, fut).await {
        Ok(Ok(out)) if out.status.success() => parse_lark_auth_available(&out.stdout),
        _ => false,
    }
}

/// Checks `lark-cli auth status --json` output for an available user or bot identity.
pub fn parse_lark_auth_available(raw: &[u8]) -> bool {
    let Ok(val) = serde_json::from_slice::<Value>(raw) else {
        return !raw.is_empty();
    };
    let user_ok = val
        .pointer("/identities/user/available")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let bot_ok = val
        .pointer("/identities/bot/available")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if val.get("identities").is_some() {
        user_ok || bot_ok
    } else {
        true
    }
}

#[cfg(target_os = "macos")]
async fn is_macos_process_running(name: &str) -> bool {
    let fut = Command::new("pgrep")
        .arg("-x")
        .arg(name)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    matches!(
        tokio::time::timeout(Duration::from_secs(2), fut).await,
        Ok(Ok(st)) if st.success()
    )
}

async fn run_lark_cli(args: &[&str]) -> Result<Value, String> {
    let path_env = augmented_path();
    let bin = resolve_lark_cli(&path_env);
    let out = tokio::time::timeout(
        CLI_TIMEOUT,
        Command::new(&bin)
            .args(args)
            .env("PATH", &path_env)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output(),
    )
    .await
    .map_err(|_| "lark-cli command timed out".to_owned())?
    .map_err(|_| "failed to spawn lark-cli".to_owned())?;
    if !out.status.success() {
        return Err("lark-cli exited with non-zero status".to_owned());
    }
    let val: Value = serde_json::from_slice(&out.stdout)
        .map_err(|_| "lark-cli returned non-JSON output".to_owned())?;
    if val.get("ok").and_then(Value::as_bool) == Some(false) {
        return Err("lark-cli returned ok=false".to_owned());
    }
    Ok(val)
}

/// Convert civil date/time components to Unix ms (Howard Hinnant algorithm).
fn ymd_hm_to_unix_ms(year: i64, month: u32, day: u32, hour: i64, minute: i64, second: i64) -> i64 {
    if !(1970..=3000).contains(&year) || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return now_unix_ms();
    }
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = month as u64;
    let d = day as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe as i64 - 719_468;
    let secs = days
        .saturating_mul(86_400)
        .saturating_add(hour.clamp(0, 23) * 3600)
        .saturating_add(minute.clamp(0, 59) * 60)
        .saturating_add(second.clamp(0, 59));
    secs.saturating_mul(1_000)
}

/// Parse `create_time` from `lark-cli` (supports Unix ms, Unix s, `"YYYY-MM-DD HH:MM"`, and ISO-8601).
pub fn parse_lark_timestamp_ms(val: Option<&Value>) -> i64 {
    let Some(v) = val else {
        return now_unix_ms();
    };
    if let Some(n) = v.as_i64() {
        return if n > 10_000_000_000 { n } else { n * 1_000 };
    }
    let Some(raw) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
        return now_unix_ms();
    };
    if let Ok(n) = raw.parse::<i64>() {
        return if n > 10_000_000_000 { n } else { n * 1_000 };
    }
    // Format: "2026-12-10 18:45" or "2026-12-10T18:45:12Z"
    let normalized = raw.replace('T', " ");
    let mut parts = normalized.split_whitespace();
    if let (Some(date_part), Some(time_part)) = (parts.next(), parts.next()) {
        let mut d_it = date_part.split('-');
        let clean_time = time_part
            .trim_end_matches('Z')
            .split('+')
            .next()
            .unwrap_or(time_part);
        let mut t_it = clean_time.split(':');
        if let (Some(y), Some(mo), Some(dy), Some(hr), Some(mi)) = (
            d_it.next().and_then(|s| s.parse::<i64>().ok()),
            d_it.next().and_then(|s| s.parse::<u32>().ok()),
            d_it.next().and_then(|s| s.parse::<u32>().ok()),
            t_it.next().and_then(|s| s.parse::<i64>().ok()),
            t_it.next().and_then(|s| s.parse::<i64>().ok()),
        ) {
            let sc = t_it
                .next()
                .and_then(|s| s.split('.').next())
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(0);
            return ymd_hm_to_unix_ms(y, mo, dy, hr, mi, sc);
        }
    }
    now_unix_ms()
}

/// Extract readable text from a `lark-cli` message item (`content` or `body.content`).
pub fn extract_lark_message_text(item: &Value) -> String {
    let raw = item
        .get("content")
        .or_else(|| item.pointer("/body/content"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let msg_type = item
        .get("msg_type")
        .or_else(|| item.get("message_type"))
        .and_then(Value::as_str);
    normalize_feishu_content(raw, msg_type)
}

const MAX_USER_PROFILE_CACHE: usize = 500;
const MAX_BATCH_USER_LOOKUPS: usize = 40;

#[derive(Debug, Clone, Default)]
pub struct CachedUserProfile {
    pub name: Option<String>,
    pub avatar_url: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ParsedLarkChat {
    pub conversation: PluginConversation,
    pub avatar_url: Option<String>,
    pub owner_id: Option<String>,
    pub p2p_target_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ParsedLarkContact {
    pub contact: PluginContact,
    pub open_id: String,
    pub avatar_url: Option<String>,
    pub p2p_chat_id: Option<String>,
}

/// Parse `lark-cli im +chat-list` JSON into detailed entries including `avatar`, `owner_id`, and `p2p_target_id`.
pub fn parse_lark_chat_list_detailed(
    val: &Value,
    p2p_names: &HashMap<String, String>,
    max: usize,
) -> Vec<ParsedLarkChat> {
    let items = val
        .pointer("/data/chats")
        .or_else(|| val.pointer("/data/items"))
        .or_else(|| val.get("chats"))
        .or_else(|| val.get("items"))
        .and_then(Value::as_array);
    let Some(items) = items else {
        return Vec::new();
    };
    items
        .iter()
        .take(max)
        .filter_map(|item| {
            let id = item.get("chat_id").and_then(Value::as_str)?.trim();
            if id.is_empty() {
                return None;
            }
            let chat_mode = item
                .get("chat_mode")
                .or_else(|| item.get("chat_type"))
                .and_then(Value::as_str)
                .unwrap_or("group");
            let kind = match chat_mode {
                "p2p" | "single" | "direct" => PluginConversationKind::Direct,
                _ => PluginConversationKind::Group,
            };
            let title = item
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .or_else(|| p2p_names.get(id).cloned())
                .unwrap_or_else(|| id.to_owned());
            let last_activity_ms = item
                .get("last_message_create_time")
                .or_else(|| item.get("update_time"))
                .map(|v| parse_lark_timestamp_ms(Some(v)));
            let avatar_url = extract_avatar_url(item);
            let owner_id = item
                .get("owner_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let p2p_target_id = item
                .get("p2p_target_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            Some(ParsedLarkChat {
                conversation: PluginConversation {
                    conversation_id: id.to_owned(),
                    title,
                    kind,
                    unread_count: 0,
                    last_activity_ms,
                    avatar: None,
                    owner_name: None,
                    owner_avatar: None,
                },
                avatar_url,
                owner_id,
                p2p_target_id,
            })
        })
        .collect()
}

/// Parse `lark-cli im +chat-list` JSON into `PluginConversation` entries.
pub fn parse_lark_chat_list(
    val: &Value,
    p2p_names: &HashMap<String, String>,
    max: usize,
) -> Vec<PluginConversation> {
    parse_lark_chat_list_detailed(val, p2p_names, max)
        .into_iter()
        .map(|entry| entry.conversation)
        .collect()
}

/// Parse `lark-cli contact +search-user` JSON into detailed contact entries with `open_id` and `avatar_url`.
pub fn parse_lark_contact_list_detailed(val: &Value, max: usize) -> Vec<ParsedLarkContact> {
    let items = val
        .pointer("/data/users")
        .or_else(|| val.pointer("/data/items"))
        .or_else(|| val.get("users"))
        .or_else(|| val.get("items"))
        .and_then(Value::as_array);
    let Some(items) = items else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for u in items.iter().take(max) {
        let Some(id) = u
            .get("open_id")
            .or_else(|| u.get("user_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let name = u
            .get("localized_name")
            .or_else(|| u.get("name"))
            .or_else(|| u.get("en_name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(id);
        let handle = u
            .get("enterprise_email")
            .or_else(|| u.get("email"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let p2p_chat_id = u
            .get("p2p_chat_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let avatar_url = extract_avatar_url(u);
        out.push(ParsedLarkContact {
            contact: PluginContact {
                contact_id: format!("user:{id}"),
                display_name: name.to_owned(),
                kind: PluginContactKind::Friend,
                handle,
                avatar: None,
            },
            open_id: id.to_owned(),
            avatar_url,
            p2p_chat_id,
        });
    }
    out
}

/// Parse `lark-cli contact +search-user` JSON into `PluginContact` entries and `(p2p_chat_id, name)` pairs.
pub fn parse_lark_contact_list(
    val: &Value,
    max: usize,
) -> (Vec<PluginContact>, Vec<(String, String)>) {
    let detailed = parse_lark_contact_list_detailed(val, max);
    let mut contacts = Vec::with_capacity(detailed.len());
    let mut p2p_pairs = Vec::new();
    for item in detailed {
        if let Some(p2p) = item.p2p_chat_id {
            p2p_pairs.push((p2p, item.contact.display_name.clone()));
        }
        contacts.push(item.contact);
    }
    (contacts, p2p_pairs)
}

/// Parse `lark-cli im +chat-messages-list` JSON into chronological `MessageView` items.
pub fn parse_lark_messages(val: &Value, conversation_id: &str, max: usize) -> Vec<MessageView> {
    parse_lark_messages_with_profiles(val, conversation_id, max, &HashMap::new(), None)
}

/// Parse `lark-cli im +chat-messages-list` JSON with resolved user display names
/// and the local user's `open_id` so sender labels never leak raw `sha256:...` hashes.
pub fn parse_lark_messages_with_profiles(
    val: &Value,
    conversation_id: &str,
    max: usize,
    known_names: &HashMap<String, String>,
    self_open_id: Option<&str>,
) -> Vec<MessageView> {
    let items = val
        .pointer("/data/messages")
        .or_else(|| val.pointer("/data/items"))
        .or_else(|| val.get("messages"))
        .or_else(|| val.get("items"))
        .and_then(Value::as_array);
    let Some(items) = items else {
        return Vec::new();
    };
    let mut views = Vec::new();
    // lark-cli returns descending (newest-first) by default; take latest `max` then reverse to chronological order.
    let latest: Vec<&Value> = items.iter().take(max).collect();
    for (idx, item) in latest.into_iter().rev().enumerate() {
        if item.get("deleted").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let msg_id = item
            .get("message_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("cli_msg");
        let text = extract_lark_message_text(item);
        if text.is_empty() {
            continue;
        }
        let sender_label =
            resolve_feishu_sender_label(item.get("sender"), known_names, self_open_id);
        let chat_id = item
            .get("chat_id")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(conversation_id);
        let reply_to = item
            .get("parent_id")
            .or_else(|| item.get("root_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let ts_ms = parse_lark_timestamp_ms(item.get("create_time"));
        let env = Envelope {
            source: CHANNEL_ID.to_owned(),
            conversation_id: chat_id.to_owned(),
            message_id: msg_id.to_owned(),
            timestamp_ms: ts_ms,
            sender_hash: sender_label,
            kind: MessageKind::Text,
            size: text.len(),
            reply_to,
            mentions: Vec::new(),
        };
        if env.validate().is_ok() {
            views.push(MessageView {
                seq: (idx + 1) as u64,
                envelope: env,
                text: Some(text),
            });
        }
    }
    views
}

struct SeenMessageRing {
    set: HashSet<String>,
    order: VecDeque<String>,
    seeded: bool,
}

impl SeenMessageRing {
    fn new() -> Self {
        Self {
            set: HashSet::new(),
            order: VecDeque::new(),
            seeded: false,
        }
    }

    fn record(&mut self, msg_id: &str) -> bool {
        if !self.set.insert(msg_id.to_owned()) {
            return false;
        }
        self.order.push_back(msg_id.to_owned());
        while self.order.len() > MAX_SEEN_IDS {
            if let Some(old) = self.order.pop_front() {
                self.set.remove(&old);
            }
        }
        true
    }
}

pub struct LocalFeishuAdapter {
    kind: LocalFeishuKind,
    offline_mock: bool,
    conversations: Mutex<Vec<PluginConversation>>,
    contacts: Mutex<Vec<PluginContact>>,
    p2p_names: Mutex<HashMap<String, String>>,
    user_profiles: Mutex<HashMap<String, CachedUserProfile>>,
    self_open_id: Mutex<Option<String>>,
    self_profile_loaded: Mutex<bool>,
    avatar_cache: AvatarCache,
    messages: Mutex<HashMap<String, Vec<MessageView>>>,
    seen: Mutex<SeenMessageRing>,
    seq: Mutex<u64>,
}

impl LocalFeishuAdapter {
    pub fn new(kind: LocalFeishuKind, offline_mock: bool) -> Self {
        Self {
            kind,
            offline_mock,
            conversations: Mutex::new(Vec::new()),
            contacts: Mutex::new(Vec::new()),
            p2p_names: Mutex::new(HashMap::new()),
            user_profiles: Mutex::new(HashMap::new()),
            self_open_id: Mutex::new(None),
            self_profile_loaded: Mutex::new(false),
            avatar_cache: AvatarCache::new(offline_mock),
            messages: Mutex::new(HashMap::new()),
            seen: Mutex::new(SeenMessageRing::new()),
            seq: Mutex::new(1),
        }
    }

    async fn upsert_user_profile(
        &self,
        open_id: &str,
        name: Option<String>,
        avatar_url: Option<String>,
    ) {
        let clean_id = open_id.trim();
        if clean_id.is_empty() {
            return;
        }
        let mut guard = self.user_profiles.lock().await;
        if guard.len() >= MAX_USER_PROFILE_CACHE
            && !guard.contains_key(clean_id)
            && let Some(evict) = guard.keys().next().cloned()
        {
            guard.remove(&evict);
        }
        let slot = guard.entry(clean_id.to_owned()).or_default();
        if let Some(n) = name.filter(|s| !s.trim().is_empty()) {
            slot.name = Some(n);
        }
        if let Some(a) = avatar_url.filter(|s| !s.trim().is_empty()) {
            slot.avatar_url = Some(a);
        }
    }

    async fn ensure_self_profile(&self) {
        if !self.is_live_cli() {
            return;
        }
        {
            let mut loaded = self.self_profile_loaded.lock().await;
            if *loaded {
                return;
            }
            *loaded = true;
        }
        if let Ok(val) = run_lark_cli(&[
            "api",
            "GET",
            "/open-apis/authen/v1/user_info",
            "--as",
            "user",
        ])
        .await
        {
            let data = val.get("data").unwrap_or(&val);
            if let Some(open_id) = data
                .get("open_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let name = data
                    .get("name")
                    .or_else(|| data.get("en_name"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let avatar_url = extract_avatar_url(data);
                *self.self_open_id.lock().await = Some(open_id.to_owned());
                self.upsert_user_profile(open_id, name, avatar_url).await;
            }
        }
    }

    /// Bounded single-call batch user resolution via `lark-cli contact +search-user --user-ids`.
    /// Never makes per-user serial API loops.
    async fn resolve_missing_user_profiles(&self, open_ids: &[String]) {
        if !self.is_live_cli() || open_ids.is_empty() {
            return;
        }
        let missing: Vec<String> = {
            let profiles = self.user_profiles.lock().await;
            let mut seen = HashSet::new();
            open_ids
                .iter()
                .map(|s| s.trim())
                .filter(|s| {
                    s.starts_with("ou_")
                        && !profiles.contains_key(*s)
                        && seen.insert((*s).to_owned())
                })
                .take(MAX_BATCH_USER_LOOKUPS)
                .map(str::to_owned)
                .collect()
        };
        if missing.is_empty() {
            return;
        }
        let csv = missing.join(",");
        if let Ok(val) = run_lark_cli(&[
            "contact",
            "+search-user",
            "--as",
            "user",
            "--user-ids",
            &csv,
            "--json",
        ])
        .await
        {
            let detailed = parse_lark_contact_list_detailed(&val, MAX_BATCH_USER_LOOKUPS);
            let mut p2p_updates = Vec::new();
            for item in detailed {
                if let Some(p2p) = item.p2p_chat_id {
                    p2p_updates.push((p2p, item.contact.display_name.clone()));
                }
                self.upsert_user_profile(
                    &item.open_id,
                    Some(item.contact.display_name),
                    item.avatar_url,
                )
                .await;
            }
            if !p2p_updates.is_empty() {
                let mut map = self.p2p_names.lock().await;
                for (cid, name) in p2p_updates {
                    map.insert(cid, name);
                }
            }
        }
        // Record negative placeholders for unresolved IDs so repeated calls don't re-query them.
        let mut profiles = self.user_profiles.lock().await;
        for id in missing {
            profiles.entry(id).or_default();
        }
    }

    pub fn kind(&self) -> LocalFeishuKind {
        self.kind
    }

    pub fn is_live_cli(&self) -> bool {
        self.kind == LocalFeishuKind::LarkCli && !self.offline_mock
    }

    pub async fn list_conversations(
        &self,
        limit: Option<usize>,
    ) -> Result<Vec<PluginConversation>, String> {
        let max = limit.unwrap_or(50).clamp(1, 100);
        if self.is_live_cli() {
            let page_size = max.to_string();
            // Primary: user identity with both p2p and group chats sorted by recent activity.
            let res = run_lark_cli(&[
                "im",
                "+chat-list",
                "--as",
                "user",
                "--types",
                "p2p,group",
                "--sort",
                "active_time",
                "--page-size",
                &page_size,
                "--json",
            ])
            .await;
            let val = match res {
                Ok(v) => Ok(v),
                Err(_) => {
                    // Graceful fallback if user lacks p2p scope: list groups only.
                    run_lark_cli(&["im", "+chat-list", "--page-size", &page_size, "--json"]).await
                }
            };
            if let Ok(val) = val {
                let names = self.p2p_names.lock().await.clone();
                let mut detailed = parse_lark_chat_list_detailed(&val, &names, max);

                // Resolve group owner_ids + p2p_target_ids in a single bounded batch.
                self.ensure_self_profile().await;
                let mut needed_ids = Vec::new();
                for item in &detailed {
                    if item.conversation.kind != PluginConversationKind::Direct
                        && let Some(ref oid) = item.owner_id
                    {
                        needed_ids.push(oid.clone());
                    }
                    if item.conversation.kind == PluginConversationKind::Direct
                        && let Some(ref pid) = item.p2p_target_id
                    {
                        needed_ids.push(pid.clone());
                    }
                }
                self.resolve_missing_user_profiles(&needed_ids).await;

                // Collect avatar URLs to download concurrently (bounded LRU, <= 24 KiB, 2s timeout).
                let profiles = self.user_profiles.lock().await.clone();
                let mut urls_to_fetch = Vec::new();
                for item in &mut detailed {
                    if item.conversation.kind == PluginConversationKind::Direct
                        && let Some(ref pid) = item.p2p_target_id
                        && let Some(prof) = profiles.get(pid)
                    {
                        if item.conversation.title == item.conversation.conversation_id
                            && let Some(ref name) = prof.name
                        {
                            item.conversation.title = name.clone();
                        }
                        if item.avatar_url.is_none()
                            && let Some(ref u) = prof.avatar_url
                        {
                            item.avatar_url = Some(u.clone());
                        }
                    }
                    if item.conversation.kind != PluginConversationKind::Direct
                        && let Some(ref oid) = item.owner_id
                        && let Some(prof) = profiles.get(oid)
                    {
                        if let Some(ref name) = prof.name {
                            item.conversation.owner_name = Some(name.clone());
                        }
                        if let Some(ref u) = prof.avatar_url {
                            urls_to_fetch.push(u.clone());
                        }
                    }
                    if let Some(ref u) = item.avatar_url {
                        urls_to_fetch.push(u.clone());
                    }
                }

                let fetched_uris = self.avatar_cache.fetch_many(urls_to_fetch).await;
                let mut convs = Vec::with_capacity(detailed.len());
                for mut item in detailed {
                    if let Some(ref u) = item.avatar_url
                        && let Some(uri) = fetched_uris.get(u)
                    {
                        item.conversation.avatar = Some(uri.clone());
                    }
                    if item.conversation.kind != PluginConversationKind::Direct
                        && let Some(ref oid) = item.owner_id
                        && let Some(prof) = profiles.get(oid)
                        && let Some(ref ou) = prof.avatar_url
                        && let Some(uri) = fetched_uris.get(ou)
                    {
                        item.conversation.owner_avatar = Some(uri.clone());
                    }
                    convs.push(item.conversation);
                }

                if !convs.is_empty() {
                    *self.conversations.lock().await = convs.clone();
                }
                return Ok(convs);
            }
        }
        let mut items = self.conversations.lock().await.clone();
        items.truncate(max);
        Ok(items)
    }

    pub async fn list_contacts(
        &self,
        query: Option<&str>,
        limit: Option<usize>,
    ) -> Result<Vec<PluginContact>, String> {
        let max = limit.unwrap_or(30).clamp(1, 200);
        let needle = query.map(|q| q.trim().to_ascii_lowercase());
        if self.is_live_cli() {
            let page_size = max.min(30).to_string();
            let cli_res = if let Some(q) = query.map(str::trim).filter(|s| !s.is_empty()) {
                run_lark_cli(&[
                    "contact",
                    "+search-user",
                    "--as",
                    "user",
                    "--query",
                    q,
                    "--page-size",
                    &page_size,
                    "--json",
                ])
                .await
            } else {
                run_lark_cli(&[
                    "contact",
                    "+search-user",
                    "--as",
                    "user",
                    "--has-chatted",
                    "--page-size",
                    &page_size,
                    "--json",
                ])
                .await
            };

            if let Ok(val) = cli_res {
                self.ensure_self_profile().await;
                let detailed = parse_lark_contact_list_detailed(&val, max);
                let mut urls_to_fetch = Vec::new();
                let mut p2p_pairs = Vec::new();
                for item in &detailed {
                    if let Some(ref p2p) = item.p2p_chat_id {
                        p2p_pairs.push((p2p.clone(), item.contact.display_name.clone()));
                    }
                    self.upsert_user_profile(
                        &item.open_id,
                        Some(item.contact.display_name.clone()),
                        item.avatar_url.clone(),
                    )
                    .await;
                    if let Some(ref u) = item.avatar_url {
                        urls_to_fetch.push(u.clone());
                    }
                }
                let profiles = self.user_profiles.lock().await.clone();
                for item in &detailed {
                    if item.avatar_url.is_none()
                        && let Some(prof) = profiles.get(&item.open_id)
                        && let Some(ref u) = prof.avatar_url
                    {
                        urls_to_fetch.push(u.clone());
                    }
                }
                if !p2p_pairs.is_empty() {
                    let mut map = self.p2p_names.lock().await;
                    for (chat_id, name) in p2p_pairs {
                        map.insert(chat_id, name);
                    }
                }
                let fetched_uris = self.avatar_cache.fetch_many(urls_to_fetch).await;
                let mut contacts = Vec::with_capacity(detailed.len());
                for mut item in detailed {
                    let url_opt = item.avatar_url.as_ref().or_else(|| {
                        profiles
                            .get(&item.open_id)
                            .and_then(|p| p.avatar_url.as_ref())
                    });
                    if let Some(u) = url_opt
                        && let Some(uri) = fetched_uris.get(u)
                    {
                        item.contact.avatar = Some(uri.clone());
                    }
                    contacts.push(item.contact);
                }
                if query.map(str::trim).is_none_or(str::is_empty) && !contacts.is_empty() {
                    *self.contacts.lock().await = contacts.clone();
                }
                return Ok(contacts);
            }
        }

        let mut items: Vec<PluginContact> = self
            .contacts
            .lock()
            .await
            .iter()
            .filter(|c| match &needle {
                Some(q) if !q.is_empty() => {
                    c.display_name.to_ascii_lowercase().contains(q)
                        || c.handle
                            .as_deref()
                            .is_some_and(|h| h.to_ascii_lowercase().contains(q))
                }
                _ => true,
            })
            .cloned()
            .collect();
        items.truncate(max);
        Ok(items)
    }

    pub async fn fetch_messages(
        &self,
        conversation_id: &str,
        limit: Option<usize>,
    ) -> Result<Vec<MessageView>, String> {
        let max = limit.unwrap_or(20).clamp(1, 50);
        if self.is_live_cli() {
            let page_size = max.to_string();
            let trimmed = conversation_id.trim();
            let cli_res = if let Some(user_id) = trimmed
                .strip_prefix("user:")
                .or_else(|| trimmed.starts_with("ou_").then_some(trimmed))
            {
                run_lark_cli(&[
                    "im",
                    "+chat-messages-list",
                    "--as",
                    "user",
                    "--user-id",
                    user_id,
                    "--no-reactions",
                    "--page-size",
                    &page_size,
                    "--json",
                ])
                .await
            } else {
                let chat_id = trimmed.strip_prefix("chat:").unwrap_or(trimmed);
                run_lark_cli(&[
                    "im",
                    "+chat-messages-list",
                    "--as",
                    "user",
                    "--chat-id",
                    chat_id,
                    "--no-reactions",
                    "--page-size",
                    &page_size,
                    "--json",
                ])
                .await
            };

            if let Ok(val) = cli_res {
                self.ensure_self_profile().await;
                let sender_ids: Vec<String> = val
                    .pointer("/data/messages")
                    .or_else(|| val.pointer("/data/items"))
                    .or_else(|| val.get("messages"))
                    .or_else(|| val.get("items"))
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .take(max)
                    .filter_map(|item| {
                        item.pointer("/sender/id")
                            .or_else(|| item.pointer("/sender/open_id"))
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| s.starts_with("ou_"))
                            .map(str::to_owned)
                    })
                    .collect();
                self.resolve_missing_user_profiles(&sender_ids).await;
                let known_names: HashMap<String, String> = self
                    .user_profiles
                    .lock()
                    .await
                    .iter()
                    .filter_map(|(id, prof)| prof.name.as_ref().map(|n| (id.clone(), n.clone())))
                    .collect();
                let self_id = self.self_open_id.lock().await.clone();
                let views = parse_lark_messages_with_profiles(
                    &val,
                    conversation_id,
                    max,
                    &known_names,
                    self_id.as_deref(),
                );
                return Ok(views);
            }
        }

        let mut items = self
            .messages
            .lock()
            .await
            .get(conversation_id)
            .cloned()
            .unwrap_or_default();
        if items.len() > max {
            items = items.split_off(items.len() - max);
        }
        Ok(items)
    }

    /// Poll top active `lark-cli` chats for genuinely new unseen messages.
    /// First poll seeds the baseline without re-emitting historical messages.
    pub async fn poll_new_inbound(&self) -> Vec<(Envelope, String)> {
        if !self.is_live_cli() {
            return Vec::new();
        }
        let Ok(chats) = self.list_conversations(Some(5)).await else {
            return Vec::new();
        };
        let mut newly_arrived = Vec::new();
        let was_seeded = self.seen.lock().await.seeded;

        for chat in chats.iter().take(3) {
            let Ok(views) = self.fetch_messages(&chat.conversation_id, Some(5)).await else {
                continue;
            };
            let mut seen = self.seen.lock().await;
            for v in views {
                if seen.record(&v.envelope.message_id)
                    && was_seeded
                    && let Some(text) = v.text
                {
                    newly_arrived.push((v.envelope, text));
                }
            }
        }
        if !was_seeded {
            self.seen.lock().await.seeded = true;
            return Vec::new();
        }
        newly_arrived
    }

    pub async fn send_text(
        &self,
        targets: &[String],
        text: &str,
        reply_to: Option<&str>,
    ) -> Result<(String, i64), String> {
        if targets.is_empty() || text.is_empty() {
            return Err("feishu local send requires targets and non-empty text".to_owned());
        }
        let ts = now_unix_ms();
        let mut ids = Vec::with_capacity(targets.len());
        for target in targets {
            let mut sent_msg_id: Option<String> = None;
            if self.is_live_cli() {
                let val = if let Some(reply_id) = reply_to.filter(|s| !s.trim().is_empty()) {
                    run_lark_cli(&[
                        "im",
                        "+messages-reply",
                        "--as",
                        "user",
                        "--message-id",
                        reply_id,
                        "--text",
                        text,
                        "--json",
                    ])
                    .await?
                } else if let Some(user_id) = target
                    .strip_prefix("user:")
                    .or_else(|| target.starts_with("ou_").then_some(target.as_str()))
                {
                    run_lark_cli(&[
                        "im",
                        "+messages-send",
                        "--as",
                        "user",
                        "--user-id",
                        user_id,
                        "--text",
                        text,
                        "--json",
                    ])
                    .await?
                } else {
                    let chat_id = target.strip_prefix("chat:").unwrap_or(target.as_str());
                    run_lark_cli(&[
                        "im",
                        "+messages-send",
                        "--as",
                        "user",
                        "--chat-id",
                        chat_id,
                        "--text",
                        text,
                        "--json",
                    ])
                    .await?
                };
                sent_msg_id = val
                    .pointer("/data/message_id")
                    .or_else(|| val.get("message_id"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
            }
            let mut seq = self.seq.lock().await;
            let id = *seq;
            *seq += 1;
            let msg_id = sent_msg_id.unwrap_or_else(|| format!("om_local_{id}"));
            let env = Envelope {
                source: CHANNEL_ID.to_owned(),
                conversation_id: target.clone(),
                message_id: msg_id.clone(),
                timestamp_ms: ts,
                sender_hash: "self".to_owned(),
                kind: MessageKind::Text,
                size: text.len(),
                reply_to: reply_to.map(str::to_owned),
                mentions: Vec::new(),
            };
            if env.validate().is_ok() {
                self.messages
                    .lock()
                    .await
                    .entry(target.clone())
                    .or_default()
                    .push(MessageView {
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
            "doc_read" => {
                let doc_id = params
                    .get("document_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| "doc_read requires document_id".to_owned())?;
                if self.is_live_cli()
                    && let Ok(val) = run_lark_cli(&[
                        "docs",
                        "+fetch",
                        "--as",
                        "user",
                        "--doc",
                        doc_id,
                        "--doc-format",
                        "markdown",
                        "--json",
                    ])
                    .await
                {
                    return Ok(val);
                }
                Ok(json!({
                    "mode": self.kind.as_str(),
                    "document_id": doc_id,
                    "content": ""
                }))
            }
            "doc_create" => {
                let title = params
                    .get("title")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| "doc_create requires title".to_owned())?;
                if self.is_live_cli() {
                    let mut args = vec!["docs", "+create", "--as", "user", "--title", title];
                    let parent_token = params
                        .get("folder_token")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    if let Some(pt) = parent_token {
                        args.push("--parent-token");
                        args.push(pt);
                    }
                    args.push("--json");
                    if let Ok(val) = run_lark_cli(&args).await {
                        return Ok(val);
                    }
                }
                Ok(json!({
                    "mode": self.kind.as_str(),
                    "document_id": format!("doxcn_local_{}", now_unix_ms()),
                    "title": title
                }))
            }
            "calendar_list" => {
                if self.is_live_cli() {
                    let mut args = vec!["calendar", "+agenda", "--as", "user"];
                    let cal_id = params
                        .get("calendar_id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    if let Some(cid) = cal_id {
                        args.push("--calendar-id");
                        args.push(cid);
                    }
                    args.push("--json");
                    if let Ok(val) = run_lark_cli(&args).await {
                        return Ok(val);
                    }
                }
                Ok(json!({
                    "mode": self.kind.as_str(),
                    "calendars": []
                }))
            }
            "locate_target" => {
                let mut candidates = Vec::new();
                let mut resolved_params = params.clone();
                let input_tid = params
                    .get("target_id")
                    .or_else(|| params.get("conversation_id"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if let Some(tid) = input_tid {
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
                    if let Some(name) = self.p2p_names.lock().await.get(tid) {
                        candidates.push(name.clone());
                    }
                } else if let Some(dname) = params
                    .get("display_name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let needle = dname.to_lowercase();
                    let matched_id = self
                        .conversations
                        .lock()
                        .await
                        .iter()
                        .find(|c| c.title.trim().to_lowercase() == needle)
                        .map(|c| c.conversation_id.clone());
                    let matched_id = match matched_id {
                        Some(id) => Some(id),
                        None => self
                            .contacts
                            .lock()
                            .await
                            .iter()
                            .find(|c| c.display_name.trim().to_lowercase() == needle)
                            .map(|c| c.contact_id.clone()),
                    };
                    if let Some(id) = matched_id
                        && let Some(obj) = resolved_params.as_object_mut()
                    {
                        obj.insert("target_id".into(), json!(id));
                    }
                }
                locate_feishu_target(&resolved_params, candidates, self.offline_mock).await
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
        assert_eq!(silent_launch_args("Feishu"), ["-g", "-a", "Feishu"]);
        assert_eq!(silent_launch_args("Lark"), ["-g", "-a", "Lark"]);
        assert!(auto_launch_enabled(Some(true)));
        assert!(!auto_launch_enabled(Some(false)));
    }

    #[test]
    fn parses_lark_cli_auth_status_json() {
        let valid = br#"{"identities":{"user":{"available":true,"status":"valid"},"bot":{"available":false}}}"#;
        let invalid = br#"{"identities":{"user":{"available":false},"bot":{"available":false}}}"#;
        assert!(parse_lark_auth_available(valid));
        assert!(!parse_lark_auth_available(invalid));
    }

    #[test]
    fn parses_lark_cli_chat_list_contacts_and_messages() {
        let contacts_json = json!({
            "ok": true,
            "data": {
                "users": [
                    {
                        "open_id": "ou_123",
                        "localized_name": "Alice",
                        "enterprise_email": "alice@corp.example",
                        "p2p_chat_id": "oc_p2p_1"
                    }
                ]
            }
        });
        let (contacts, p2p_pairs) = parse_lark_contact_list(&contacts_json, 20);
        assert_eq!(contacts.len(), 1);
        assert_eq!(contacts[0].contact_id, "user:ou_123");
        assert_eq!(contacts[0].handle.as_deref(), Some("alice@corp.example"));
        let p2p_map: HashMap<String, String> = p2p_pairs.into_iter().collect();

        let chats_json = json!({
            "ok": true,
            "data": {
                "chats": [
                    { "chat_id": "oc_p2p_1", "chat_mode": "p2p", "name": "" },
                    { "chat_id": "oc_grp_1", "chat_mode": "group", "name": "Engineering" }
                ]
            }
        });
        let convs = parse_lark_chat_list(&chats_json, &p2p_map, 10);
        assert_eq!(convs.len(), 2);
        assert_eq!(convs[0].title, "Alice");
        assert_eq!(convs[0].kind, PluginConversationKind::Direct);
        assert_eq!(convs[1].title, "Engineering");
        assert_eq!(convs[1].kind, PluginConversationKind::Group);

        let msgs_json = json!({
            "ok": true,
            "data": {
                "messages": [
                    {
                        "message_id": "om_2",
                        "chat_id": "oc_grp_1",
                        "content": "Second message",
                        "create_time": "2026-12-10 18:45",
                        "deleted": false,
                        "sender": { "id": "ou_123" }
                    },
                    {
                        "message_id": "om_1",
                        "chat_id": "oc_grp_1",
                        "content": "{\"text\":\"First message\"}",
                        "create_time": "1733800000000",
                        "deleted": false,
                        "sender": { "id": "ou_456" }
                    }
                ]
            }
        });
        let views = parse_lark_messages(&msgs_json, "oc_grp_1", 10);
        assert_eq!(views.len(), 2);
        // Reversed into chronological order
        assert_eq!(views[0].envelope.message_id, "om_1");
        assert_eq!(views[0].text.as_deref(), Some("First message"));
        assert_eq!(views[1].envelope.message_id, "om_2");
        assert_eq!(views[1].text.as_deref(), Some("Second message"));
        assert!(views[1].envelope.timestamp_ms > views[0].envelope.timestamp_ms);
    }

    #[test]
    fn locate_sidebar_row_rect_matches_feishu_row_and_falls_back_on_miss() {
        let readiness = FeishuDesktopReadiness {
            platform: "mock",
            accessibility_granted: true,
            screen_recording_granted: true,
            screen_locked: false,
            app_running: true,
            app_pid: Some(1234),
            main_window_id: Some(42),
            window_x: 100.0,
            window_y: 50.0,
            window_width: 1200.0,
            window_height: 800.0,
            app_name: "Feishu".into(),
        };
        let snap = FeishuDesktopSnapshot {
            width: 2400,
            height: 1600,
            boxes: vec![
                FeishuOcrBox {
                    text: "消息".into(),
                    x: 0.02,
                    y: 0.12,
                    w: 0.03,
                    h: 0.02,
                    confidence: 0.99,
                },
                FeishuOcrBox {
                    text: "Core Engineering (12)".into(),
                    x: 0.09,
                    y: 0.24,
                    w: 0.14,
                    h: 0.022,
                    confidence: 0.98,
                },
            ],
        };
        let rect = locate_sidebar_row_rect(&snap, &readiness, &["Core Engineering".to_owned()])
            .expect("should isolate Feishu sidebar row");
        assert!(rect.x >= readiness.window_x);
        assert!(rect.y >= readiness.window_y);
        assert!(rect.width < readiness.window_width * 0.45);
        assert!(rect.height < readiness.window_height * 0.15);

        assert!(locate_sidebar_row_rect(&snap, &readiness, &["Nonexistent".to_owned()]).is_none());
    }

    #[test]
    fn builds_feishu_and_lark_deep_links_for_chat_and_user_ids() {
        assert_eq!(
            build_feishu_deep_link(Some("oc_abc123"), true).as_deref(),
            Some("lark://applink.feishu.cn/client/chat/open?openChatId=oc_abc123")
        );
        assert_eq!(
            build_feishu_deep_link(Some("user:ou_xyz789"), false).as_deref(),
            Some("feishu://applink.feishu.cn/client/chat/open?openId=ou_xyz789")
        );
        assert_eq!(build_feishu_deep_link(Some("plain-name"), true), None);
        assert_eq!(build_feishu_deep_link(Some("oc_bad space"), true), None);
    }

    #[tokio::test]
    async fn locate_target_mock_returns_deep_link_exact_row_and_window_fallback() {
        let adapter = LocalFeishuAdapter::new(LocalFeishuKind::DesktopApp, true);
        let dl_res = adapter
            .invoke_action(
                "locate_target",
                &json!({
                    "target_kind": "conversation",
                    "conversation_id": "oc_123456",
                    "display_name": "Alice",
                    "mock_app": "Lark",
                    "mock_window": { "x": 200.0, "y": 100.0, "width": 1000.0, "height": 700.0 },
                    "mock_boxes": [
                        { "text": "Alice", "x": 0.10, "y": 0.22, "w": 0.08, "h": 0.022 }
                    ]
                }),
            )
            .await
            .expect("deep_link locate must succeed");
        assert_eq!(dl_res["located"], json!(true));
        assert_eq!(dl_res["precision"], json!("deep_link"));
        assert_eq!(dl_res["app"], json!("Lark"));
        assert!(dl_res["rect"]["width"].as_f64().unwrap() < 400.0);

        let row_res = adapter
            .invoke_action(
                "locate_target",
                &json!({
                    "target_kind": "conversation",
                    "display_name": "Alice",
                    "mock_app": "Feishu",
                    "mock_window": { "x": 200.0, "y": 100.0, "width": 1000.0, "height": 700.0 },
                    "mock_boxes": [
                        { "text": "Alice", "x": 0.10, "y": 0.22, "w": 0.08, "h": 0.022 }
                    ]
                }),
            )
            .await
            .expect("exact_row locate must succeed");
        assert_eq!(row_res["precision"], json!("exact_row"));

        let win_res = adapter
            .invoke_action(
                "locate_target",
                &json!({
                    "target_kind": "contact",
                    "display_name": "Offscreen Person"
                }),
            )
            .await
            .expect("window_fallback must succeed");
        assert_eq!(win_res["located"], json!(true));
        assert_eq!(win_res["precision"], json!("window_fallback"));
        assert_eq!(win_res["app"], json!("Feishu"));
        assert_eq!(win_res["rect"]["width"], json!(1200.0));

        assert!(
            adapter
                .invoke_action("locate_target", &json!({ "target_kind": "invalid" }))
                .await
                .is_err()
        );
        assert!(
            adapter
                .invoke_action("locate_target", &json!({ "target_kind": "conversation" }))
                .await
                .is_err()
        );
    }

    #[cfg(unix)]
    #[test]
    fn augmented_path_preserves_existing_and_includes_homebrew() {
        let home = Path::new("/Users/tester");
        let existing = OsStr::new("/usr/bin:/bin:/opt/homebrew/bin");
        let augmented = augmented_path_from(Some(existing), Some(home));
        let dirs: Vec<PathBuf> = std::env::split_paths(&augmented).collect();

        assert_eq!(dirs[0], PathBuf::from("/usr/bin"));
        assert_eq!(dirs[1], PathBuf::from("/bin"));
        assert!(dirs.contains(&PathBuf::from("/opt/homebrew/bin")));
        assert!(dirs.contains(&PathBuf::from("/usr/local/bin")));
        assert!(dirs.contains(&PathBuf::from("/Users/tester/.local/bin")));
        assert!(dirs.contains(&PathBuf::from("/Users/tester/.emo/bin")));
        assert_eq!(
            dirs.iter()
                .filter(|d| *d == Path::new("/opt/homebrew/bin"))
                .count(),
            1
        );
    }
}
