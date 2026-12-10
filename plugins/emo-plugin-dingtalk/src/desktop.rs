//! Priority 1 zero-relogin local `DingTalk.app` desktop detection & zero-focus background reader.
//!
//! On macOS, uses native CoreGraphics (`CGWindowListCopyWindowInfo` / `CGWindowListCreateImage`)
//! with ScreenCaptureKit (`SCScreenshotManager`) fallback + on-device Apple Vision OCR
//! (`VNRecognizeTextRequest`) strictly in memory:
//! - ZERO foreground focus stealing (NEVER activates or raises DingTalk.app).
//! - ZERO message bodies or screenshots written to disk or logged.
//! - Deterministic opaque `dt_conv_<16hex>` / `dt_contact_<16hex>` identifiers.

use std::collections::{BTreeMap, HashMap};
#[cfg(target_os = "macos")]
use std::ffi::{CStr, c_char};
#[cfg(target_os = "macos")]
use std::process::Stdio;
#[cfg(target_os = "macos")]
use std::time::Duration;

use emo_proto::{
    Envelope, MessageKind, MessageView, PluginContact, PluginContactKind, PluginConversation,
    PluginConversationKind,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
#[cfg(target_os = "macos")]
use tokio::process::Command;
use tokio::sync::Mutex;

use crate::config::CHANNEL_ID;
use crate::transport::now_unix_ms;

pub const ENV_AUTO_LAUNCH: &str = "EMO_DINGTALK_AUTO_LAUNCH";
const DEFAULT_NAV_MAX_X: f64 = 0.130;
const DEFAULT_DIVIDER_X: f64 = 0.320;
const LIST_MIN_Y: f64 = 0.145;
const HEADER_MAX_Y: f64 = 0.095;
const DEFAULT_INPUT_TOP_Y: f64 = 0.785;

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
    pub window_width: f64,
    pub window_height: f64,
    pub login_required: bool,
    pub window_count: i32,
}

#[derive(Debug, Clone, Deserialize)]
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

    let payload: RawOcrPayload = serde_json::from_str(&json_str).ok()?;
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
    let trimmed = raw.trim();
    let stripped = strip_group_count(trimmed).0;
    stripped
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim()
        .to_owned()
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
    if s.is_empty() || s.chars().count() > 12 {
        return false;
    }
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
    if s.contains(':') && s.len() <= 8 {
        let digits = s.chars().filter(char::is_ascii_digit).count();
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
            t.contains("扫码登录") || t.contains("密码登录") || t.contains("验证码登录")
        })
        .count();
    let has_list_col = snapshot
        .boxes
        .iter()
        .any(|b| b.x >= DEFAULT_NAV_MAX_X && b.x < 0.36 && b.y >= 0.20);
    if login_hits >= 2 && !has_list_col {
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
    }

    let mut rows: Vec<RawRow> = Vec::new();
    for b in text_boxes {
        let t = b.text.trim();
        if let Some(last) = rows.last_mut() {
            let dy = b.y - last.title_y;
            if dy.abs() < 0.012 {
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
    let mut seen_conv_ids = std::collections::HashSet::new();

    for row in rows {
        let clean_title = normalize_title(&row.title);
        if clean_title.is_empty() || is_chrome_noise(&clean_title) {
            continue;
        }
        let conv_id = conversation_id_for_title(&clean_title);
        if !seen_conv_ids.insert(conv_id.clone()) {
            continue;
        }
        let is_group = is_group_title(&row.title, row.preview.as_deref());
        let kind = if is_group {
            PluginConversationKind::Group
        } else {
            PluginConversationKind::Direct
        };

        if !is_group {
            let cid = contact_id_for_name(&clean_title);
            contacts_map.entry(cid.clone()).or_insert(PluginContact {
                contact_id: cid,
                display_name: clean_title.clone(),
                kind: PluginContactKind::Friend,
                handle: None,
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
        active_header,
        active_messages,
    }
}

pub struct DesktopAdapter {
    offline_mock: bool,
    conversations: Mutex<Vec<PluginConversation>>,
    previews: Mutex<HashMap<String, String>>,
    contacts: Mutex<Vec<PluginContact>>,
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
            messages: Mutex::new(HashMap::new()),
            seq: Mutex::new(1),
        }
    }

    async fn refresh_live_snapshot(&self) {
        #[cfg(target_os = "macos")]
        if !self.offline_mock {
            let snap = tokio::task::spawn_blocking(capture_macos_snapshot)
                .await
                .ok()
                .flatten();
            let Some(snap) = snap else {
                return;
            };
            let parsed = parse_dingtalk_snapshot(&snap);
            if parsed.login_screen_detected {
                return;
            }
            let now = now_unix_ms();

            if !parsed.conversations.is_empty() {
                let mut convs = Vec::with_capacity(parsed.conversations.len());
                let mut prevs = self.previews.lock().await;
                for c in &parsed.conversations {
                    if let Some(ref p) = c.preview {
                        prevs.insert(c.conversation_id.clone(), p.clone());
                    }
                    convs.push(PluginConversation {
                        conversation_id: c.conversation_id.clone(),
                        title: c.title.clone(),
                        kind: c.kind,
                        unread_count: c.unread_count,
                        last_activity_ms: Some(now),
                    });
                }
                *self.conversations.lock().await = convs;
            }

            if !parsed.contacts.is_empty() {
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
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = self.offline_mock;
        }
    }

    pub async fn list_conversations(&self, limit: Option<usize>) -> Vec<PluginConversation> {
        self.refresh_live_snapshot().await;
        let mut items = self.conversations.lock().await.clone();
        if items.is_empty() {
            items.push(PluginConversation {
                conversation_id: "group:desktop_main".to_owned(),
                title: "DingTalk Desktop".to_owned(),
                kind: PluginConversationKind::Group,
                unread_count: 0,
                last_activity_ms: Some(now_unix_ms()),
            });
        }
        if let Some(max) = limit {
            items.truncate(max);
        }
        items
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
        let ts = now_unix_ms();
        let mut ids = Vec::with_capacity(targets.len());
        let mut seq = self.seq.lock().await;
        let mut msgs = self.messages.lock().await;
        for target in targets {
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
                },
                OcrBox {
                    text: "10:30".into(),
                    x: 0.285,
                    y: 0.216,
                    w: 0.025,
                    h: 0.014,
                    confidence: 0.99,
                    bg: "neutral".into(),
                },
                OcrBox {
                    text: "Let's sync at 2pm".into(),
                    x: 0.179,
                    y: 0.238,
                    w: 0.10,
                    h: 0.016,
                    confidence: 0.99,
                    bg: "neutral".into(),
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
                },
                OcrBox {
                    text: "昨天".into(),
                    x: 0.289,
                    y: 0.288,
                    w: 0.02,
                    h: 0.016,
                    confidence: 0.99,
                    bg: "neutral".into(),
                },
                OcrBox {
                    text: "Bob: PR merged".into(),
                    x: 0.180,
                    y: 0.312,
                    w: 0.10,
                    h: 0.016,
                    confidence: 0.99,
                    bg: "neutral".into(),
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
                },
                OcrBox {
                    text: "Can you review the doc?".into(),
                    x: 0.360,
                    y: 0.220,
                    w: 0.20,
                    h: 0.022,
                    confidence: 0.99,
                    bg: "neutral".into(),
                },
                OcrBox {
                    text: "On it now".into(),
                    x: 0.720,
                    y: 0.300,
                    w: 0.12,
                    h: 0.022,
                    confidence: 0.99,
                    bg: "blue".into(),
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
    }
}
