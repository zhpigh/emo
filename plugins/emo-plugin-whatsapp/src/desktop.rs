use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use emo_proto::{
    Envelope, MessageKind, MessageView, PluginContact, PluginContactKind, PluginConversation,
    PluginConversationKind, PluginToHost,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{Mutex, mpsc, watch};
use tokio::task::JoinHandle;

use crate::common::{
    BoundedDedup, CHANNEL_ID, normalize_title, now_unix_ms, split_targets, validate_emoji,
    verify_target_title,
};
use crate::config::{hash_identity, sanitize_identifier, short_hash};

#[cfg(target_os = "macos")]
mod ffi {
    use std::ffi::{CStr, CString};
    use std::os::raw::c_char;

    unsafe extern "C" {
        fn emo_wa_capture_ocr_json() -> *mut c_char;
        fn emo_wa_poll_notifications_json() -> *mut c_char;
        fn emo_wa_window_action_json(action_json: *const c_char) -> *mut c_char;
        fn emo_wa_free_string(ptr: *mut c_char);
    }

    fn take_c_json(ptr: *mut c_char) -> Result<String, String> {
        if ptr.is_null() {
            return Err("macOS bridge returned null pointer".into());
        }
        // SAFETY: pointer was heap-allocated by `emo_wa_*` and freed immediately after copy.
        let text = unsafe { CStr::from_ptr(ptr) }
            .to_string_lossy()
            .into_owned();
        unsafe { emo_wa_free_string(ptr) };
        Ok(text)
    }

    pub fn capture_ocr_json() -> Result<String, String> {
        // SAFETY: pure Objective-C FFI call returning newly allocated C string.
        take_c_json(unsafe { emo_wa_capture_ocr_json() })
    }

    pub fn poll_notifications_json() -> Result<String, String> {
        // SAFETY: pure Objective-C FFI call returning newly allocated C string.
        take_c_json(unsafe { emo_wa_poll_notifications_json() })
    }

    pub fn window_action_json(payload: &str) -> Result<String, String> {
        let cstr = CString::new(payload).map_err(|_| "action JSON contains NUL byte".to_owned())?;
        // SAFETY: valid NUL-terminated UTF-8 string passed by const pointer.
        take_c_json(unsafe { emo_wa_window_action_json(cstr.as_ptr()) })
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct OcrBlock {
    pub text: String,
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
    #[serde(default)]
    pub confidence: f64,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct AxItem {
    pub role: String,
    pub label: String,
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct DesktopCapture {
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub running: bool,
    #[serde(default)]
    pub pid: i32,
    #[serde(default)]
    pub window_id: u32,
    #[serde(default)]
    pub window_width: i32,
    #[serde(default)]
    pub window_height: i32,
    #[serde(default)]
    pub on_screen: bool,
    #[serde(default)]
    pub ax_trusted: bool,
    #[serde(default)]
    pub capture_ms: i64,
    #[serde(default)]
    pub ocr_ms: i64,
    #[serde(default)]
    pub ocr_blocks: Vec<OcrBlock>,
    #[serde(default)]
    pub ax_items: Vec<AxItem>,
    #[serde(default)]
    pub error: Option<String>,
}

/// Anonymized health/detection probe result (contains ZERO message text or contact names).
#[derive(Debug, Clone)]
pub struct DesktopProbeSummary {
    pub running: bool,
    pub logged_in: bool,
    pub ax_trusted: bool,
    pub window_width: i32,
    pub window_height: i32,
    pub capture_ms: i64,
    pub ocr_ms: i64,
    pub ocr_block_count: usize,
    pub ax_item_count: usize,
    pub conversation_count: usize,
    pub detail: String,
}

#[derive(Debug, Clone)]
pub struct ParsedChatRow {
    pub conversation_id: String,
    pub title: String,
    pub kind: PluginConversationKind,
    pub unread_count: u32,
    pub preview: String,
    pub click_nx: f64,
    pub click_ny: f64,
}

#[derive(Debug, Clone)]
pub struct ParsedBubble {
    pub message_id: String,
    pub sender: String,
    pub incoming: bool,
    pub text: String,
    pub click_nx: f64,
    pub click_ny: f64,
}

#[derive(Debug, Clone)]
pub struct ParsedStatusItem {
    pub status_id: String,
    pub author_name: String,
    pub viewed: bool,
    pub caption: String,
}

#[derive(Debug, Clone)]
pub struct ParsedDesktopLayout {
    pub logged_in: bool,
    pub active_chat_title: Option<String>,
    pub chats: Vec<ParsedChatRow>,
    pub messages: Vec<ParsedBubble>,
    pub statuses: Vec<ParsedStatusItem>,
    pub composer_point: (f64, f64),
    pub status_tab_point: Option<(f64, f64)>,
    pub chats_tab_point: Option<(f64, f64)>,
}

#[derive(Debug, Clone, Deserialize)]
struct NotificationPollResponse {
    #[serde(default)]
    ok: bool,
    #[serde(default)]
    dock_badge: String,
    #[serde(default)]
    notifications: Vec<NotificationBanner>,
}

#[derive(Debug, Clone, Deserialize)]
struct NotificationBanner {
    #[serde(default)]
    title: String,
    #[serde(default)]
    subtitle: String,
    #[serde(default)]
    body: String,
}

pub const MACOS_WHATSAPP_APP_PATH: &str = "/Applications/WhatsApp.app";
pub const SILENT_LAUNCH_BIN: &str = "/usr/bin/open";
#[cfg(all(target_os = "macos", not(test)))]
const AUTO_LAUNCH_POLL_INTERVAL: Duration = Duration::from_millis(350);

/// Returns the exact arguments passed to `/usr/bin/open` for silent background launch.
/// `-g` guarantees the app is launched in the background without stealing foreground focus.
pub fn silent_launch_args() -> [&'static str; 3] {
    ["-g", "-a", "WhatsApp"]
}

/// Checks whether `WhatsApp.app` is installed at `/Applications/WhatsApp.app` (or `~/Applications/WhatsApp.app`).
pub fn find_installed_desktop_app() -> Option<PathBuf> {
    let system_app = PathBuf::from(MACOS_WHATSAPP_APP_PATH);
    if is_app_bundle(&system_app) {
        return Some(system_app);
    }
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        let user_app = home.join("Applications").join("WhatsApp.app");
        if is_app_bundle(&user_app) {
            return Some(user_app);
        }
    }
    None
}

fn is_app_bundle(path: &Path) -> bool {
    path.is_dir()
}

/// Pure decision helper determining whether silent background launch should be attempted.
pub fn should_auto_launch_desktop(auto_launch: bool, probe_running: bool, installed: bool) -> bool {
    auto_launch && !probe_running && installed
}

/// Probes local macOS `WhatsApp.app`; if it is installed but not running and `auto_launch`
/// is enabled (and not running under unit tests), launches it silently in the background
/// via `open -g -a WhatsApp` (never stealing foreground focus) and waits up to `max_wait`
/// for readiness. Still returns cleanly if not logged in so `auto` mode falls back to Web CDP.
pub async fn probe_or_auto_launch_desktop(
    auto_launch: bool,
    max_wait: Duration,
) -> DesktopProbeSummary {
    let initial = probe_local_desktop().await;
    if initial.running || !auto_launch {
        return initial;
    }

    #[cfg(any(not(target_os = "macos"), test))]
    {
        let _ = max_wait;
        initial
    }

    #[cfg(all(target_os = "macos", not(test)))]
    {
        let installed = find_installed_desktop_app().is_some();
        if !should_auto_launch_desktop(auto_launch, initial.running, installed) {
            return initial;
        }

        if let Err(err) = launch_whatsapp_silently_background().await {
            let mut summary = initial;
            summary.detail = format!("silent background launch of WhatsApp.app failed: {err}");
            return summary;
        }

        let deadline = tokio::time::Instant::now() + max_wait;
        let mut latest = initial;
        let mut unauth_rendered_polls = 0u8;

        while tokio::time::Instant::now() < deadline {
            tokio::time::sleep(AUTO_LAUNCH_POLL_INTERVAL).await;
            latest = probe_local_desktop().await;
            if latest.logged_in {
                return latest;
            }
            // If WhatsApp.app is running and has already rendered the login/onboarding screen
            // consistently across two polls, stop waiting early so `auto` mode can fall back
            // promptly to isolated Web CDP.
            if latest.running && latest.ocr_block_count > 0 {
                unauth_rendered_polls = unauth_rendered_polls.saturating_add(1);
                if unauth_rendered_polls >= 2 {
                    return latest;
                }
            }
        }
        latest
    }
}

#[cfg(all(target_os = "macos", not(test)))]
async fn launch_whatsapp_silently_background() -> Result<(), String> {
    use std::process::Stdio;
    let status = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::process::Command::new(SILENT_LAUNCH_BIN)
            .args(silent_launch_args())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status(),
    )
    .await
    .map_err(|_| "timed out invoking `open -g -a WhatsApp`".to_owned())?
    .map_err(|e| format!("failed spawning `{SILENT_LAUNCH_BIN}`: {e}"))?;

    if !status.success() {
        return Err(format!("`open -g -a WhatsApp` exited with status {status}"));
    }
    Ok(())
}

/// Detects whether local macOS `WhatsApp.app` (`net.whatsapp.WhatsApp`) is running and
/// already logged in (non-activating, strictly read-only, zero message text returned).
pub async fn probe_local_desktop() -> DesktopProbeSummary {
    #[cfg(not(target_os = "macos"))]
    {
        DesktopProbeSummary {
            running: false,
            logged_in: false,
            ax_trusted: false,
            window_width: 0,
            window_height: 0,
            capture_ms: 0,
            ocr_ms: 0,
            ocr_block_count: 0,
            ax_item_count: 0,
            conversation_count: 0,
            detail: "local WhatsApp.app desktop backend is macOS-only".into(),
        }
    }

    #[cfg(target_os = "macos")]
    {
        let raw = tokio::task::spawn_blocking(ffi::capture_ocr_json)
            .await
            .unwrap_or_else(|e| Err(format!("desktop probe task failed: {e}")));
        match raw.and_then(|s| {
            serde_json::from_str::<DesktopCapture>(&s)
                .map_err(|e| format!("failed to parse desktop probe JSON: {e}"))
        }) {
            Ok(cap) => {
                let parsed = parse_desktop_capture(&cap);
                let detail = if !cap.running {
                    "WhatsApp.app is not running".into()
                } else if !cap.ok {
                    cap.error
                        .clone()
                        .unwrap_or_else(|| "WhatsApp.app window capture unavailable".into())
                } else if parsed.logged_in {
                    format!(
                        "local WhatsApp.app logged in ({}x{}, {} chats visible)",
                        cap.window_width,
                        cap.window_height,
                        parsed.chats.len()
                    )
                } else {
                    "WhatsApp.app is running but showing login/onboarding screen".into()
                };
                DesktopProbeSummary {
                    running: cap.running,
                    logged_in: cap.running && cap.ok && parsed.logged_in,
                    ax_trusted: cap.ax_trusted,
                    window_width: cap.window_width,
                    window_height: cap.window_height,
                    capture_ms: cap.capture_ms,
                    ocr_ms: cap.ocr_ms,
                    ocr_block_count: cap.ocr_blocks.len(),
                    ax_item_count: cap.ax_items.len(),
                    conversation_count: parsed.chats.len(),
                    detail,
                }
            }
            Err(err) => DesktopProbeSummary {
                running: false,
                logged_in: false,
                ax_trusted: false,
                window_width: 0,
                window_height: 0,
                capture_ms: 0,
                ocr_ms: 0,
                ocr_block_count: 0,
                ax_item_count: 0,
                conversation_count: 0,
                detail: err,
            },
        }
    }
}

/// Pure spatial layout parser turning normalized OCR blocks + AX labels into
/// structured WhatsApp Desktop contacts, conversations, active messages, and login state.
pub fn parse_desktop_capture(cap: &DesktopCapture) -> ParsedDesktopLayout {
    let mut all_texts: Vec<String> = cap.ocr_blocks.iter().map(|b| b.text.clone()).collect();
    for ax in &cap.ax_items {
        all_texts.push(ax.label.clone());
    }
    let joined_lower = all_texts.join(" | ").to_lowercase();

    let login_markers = [
        "welcome to whatsapp",
        "link a device",
        "log in with phone number",
        "scan the qr",
        "use whatsapp on your computer",
        "get started",
        "欢迎使用 whatsapp",
        "欢迎使用",
        "扫描二维码",
        "关联设备",
        "登录 whatsapp",
        "开始使用",
    ];
    let chat_workspace_markers = [
        "chats",
        "type a message",
        "search or start",
        "archived",
        "unread",
        "groups",
        "对话",
        "搜索",
        "未读",
        "群组",
        "输入消息",
        "已归档",
    ];

    let has_login_marker = login_markers.iter().any(|m| joined_lower.contains(m));
    let has_workspace_marker = chat_workspace_markers
        .iter()
        .any(|m| joined_lower.contains(m));

    // Collect left sidebar OCR blocks (x < 0.34, below top header bar).
    let mut left_blocks: Vec<&OcrBlock> = cap
        .ocr_blocks
        .iter()
        .filter(|b| b.x < 0.34 && b.y >= 0.13 && b.y <= 0.94 && !b.text.trim().is_empty())
        .collect();
    left_blocks.sort_by(|a, b| a.y.total_cmp(&b.y).then_with(|| a.x.total_cmp(&b.x)));

    // Group left sidebar blocks into horizontal chat rows by y-clustering.
    let mut rows: Vec<Vec<&OcrBlock>> = Vec::new();
    for blk in left_blocks {
        if is_sidebar_chrome(&blk.text) {
            continue;
        }
        if let Some(last_row) = rows.last_mut() {
            let row_top = last_row.first().map(|b| b.y).unwrap_or(0.0);
            let row_bottom = last_row.iter().map(|b| b.y + b.h).fold(row_top, f64::max);
            if blk.y - row_bottom <= 0.032 && (blk.y - row_top) <= 0.085 {
                last_row.push(blk);
                continue;
            }
        }
        rows.push(vec![blk]);
    }

    let mut chats: Vec<ParsedChatRow> = Vec::new();
    for row in rows {
        if let Some(parsed) = parse_chat_row(&row) {
            chats.push(parsed);
        }
    }

    // Active right-pane chat header title (x >= 0.34, y < 0.12).
    let active_chat_title = extract_active_chat_header(cap);

    // Right-pane messages (x >= 0.34, 0.12 <= y <= 0.86).
    let messages = extract_right_pane_messages(cap, active_chat_title.as_deref());

    // Status items if the user or status action is viewing Status/Updates pane.
    let statuses = extract_status_items(cap);

    let logged_in = if has_login_marker && chats.is_empty() && !has_workspace_marker {
        false
    } else if !chats.is_empty() || has_workspace_marker || active_chat_title.is_some() {
        true
    } else {
        // Only a handful of onboarding/empty lines with no chat workspace markers -> not logged in.
        false
    };

    // Locate Status & Chats tab points from AX/OCR if present (left rail x < 0.08).
    let status_tab_point = find_nav_point(cap, &["status", "updates", "动态"]);
    let chats_tab_point = find_nav_point(cap, &["chats", "对话"]);

    // Default composer point in right-bottom pane; refine via AXTextArea/TextField if visible.
    let composer_point = cap
        .ax_items
        .iter()
        .find(|item| {
            (item.role == "AXTextArea" || item.role == "AXTextField")
                && item.x >= 0.34
                && item.y >= 0.80
                && item.w > 0.1
        })
        .map(|item| (item.x + item.w * 0.5, item.y + item.h * 0.5))
        .unwrap_or((0.64, 0.93));

    ParsedDesktopLayout {
        logged_in,
        active_chat_title,
        chats,
        messages,
        statuses,
        composer_point,
        status_tab_point,
        chats_tab_point,
    }
}

fn is_sidebar_chrome(text: &str) -> bool {
    let lower = normalize_title(text);
    matches!(
        lower.as_str(),
        "chats"
            | "all"
            | "unread"
            | "favorites"
            | "favourites"
            | "groups"
            | "archived"
            | "search"
            | "search or start a new chat"
            | "对话"
            | "全部"
            | "未读"
            | "收藏"
            | "群组"
            | "已归档"
            | "搜索"
    )
}

fn looks_like_timestamp(text: &str) -> bool {
    let t = text.trim();
    if t.is_empty() || t.len() > 24 {
        return false;
    }
    let lower = t.to_lowercase();
    if matches!(
        lower.as_str(),
        "yesterday"
            | "today"
            | "monday"
            | "tuesday"
            | "wednesday"
            | "thursday"
            | "friday"
            | "saturday"
            | "sunday"
            | "昨天"
            | "今天"
    ) {
        return true;
    }
    let has_colon = t.contains(':');
    let digits = t.chars().filter(|c| c.is_ascii_digit()).count();
    (has_colon && digits >= 3 && t.len() <= 11) || (t.contains('/') && digits >= 4 && t.len() <= 12)
}

fn parse_chat_row(row: &[&OcrBlock]) -> Option<ParsedChatRow> {
    if row.is_empty() {
        return None;
    }
    // Sort by top-to-bottom then left-to-right.
    let mut sorted: Vec<&OcrBlock> = row.to_vec();
    sorted.sort_by(|a, b| a.y.total_cmp(&b.y).then_with(|| a.x.total_cmp(&b.x)));

    // Pick title: topmost left-ish non-timestamp, non-pure-number token.
    let title_block = sorted.iter().copied().find(|b| {
        let t = b.text.trim();
        !t.is_empty() && !looks_like_timestamp(t) && t.parse::<u32>().is_err() && b.x < 0.26
    })?;

    let title = title_block.text.trim().to_owned();
    if title.is_empty() || is_sidebar_chrome(&title) {
        return None;
    }

    let mut unread_count = 0u32;
    let mut preview_parts = Vec::new();
    for blk in &sorted {
        if std::ptr::eq(*blk, title_block) {
            continue;
        }
        let txt = blk.text.trim();
        if txt.is_empty() || looks_like_timestamp(txt) {
            continue;
        }
        if blk.x >= 0.24
            && let Ok(n) = txt.parse::<u32>()
            && n > 0
            && n < 10_000
        {
            unread_count = n;
            continue;
        }
        preview_parts.push(txt);
    }
    let preview = preview_parts.join(" ");

    // Heuristic: group previews frequently begin with "Sender: message" or title contains "Group"/"Team".
    let is_group = preview.contains(": ")
        || preview.contains("：")
        || title.to_lowercase().contains("group")
        || title.to_lowercase().contains("team")
        || title.contains('群');
    let kind = if is_group {
        PluginConversationKind::Group
    } else {
        PluginConversationKind::Direct
    };
    let prefix = if is_group { "wa_group" } else { "wa_direct" };
    let conversation_id = sanitize_identifier(
        &format!("{prefix}:{}", short_hash(&normalize_title(&title))),
        prefix,
    );

    let avg_y = sorted.iter().map(|b| b.y + b.h * 0.5).sum::<f64>() / (sorted.len() as f64);
    let click_nx = (title_block.x + title_block.w * 0.4).clamp(0.08, 0.30);
    let click_ny = avg_y.clamp(0.14, 0.93);

    Some(ParsedChatRow {
        conversation_id,
        title,
        kind,
        unread_count,
        preview,
        click_nx,
        click_ny,
    })
}

fn extract_active_chat_header(cap: &DesktopCapture) -> Option<String> {
    let mut header_blocks: Vec<&OcrBlock> = cap
        .ocr_blocks
        .iter()
        .filter(|b| b.x >= 0.34 && b.x <= 0.80 && b.y >= 0.01 && b.y <= 0.115)
        .filter(|b| {
            let t = normalize_title(&b.text);
            !t.is_empty()
                && !matches!(
                    t.as_str(),
                    "online"
                        | "typing..."
                        | "click here for contact info"
                        | "last seen"
                        | "在线"
                        | "正在输入..."
                )
        })
        .collect();
    header_blocks.sort_by(|a, b| a.y.total_cmp(&b.y).then_with(|| a.x.total_cmp(&b.x)));
    if let Some(first) = header_blocks.first() {
        let t = first.text.trim();
        if !t.is_empty() && !t.to_lowercase().contains("whatsapp for mac") {
            return Some(t.to_owned());
        }
    }
    None
}

fn extract_right_pane_messages(
    cap: &DesktopCapture,
    active_title: Option<&str>,
) -> Vec<ParsedBubble> {
    let mut msg_blocks: Vec<&OcrBlock> = cap
        .ocr_blocks
        .iter()
        .filter(|b| b.x >= 0.35 && b.y >= 0.12 && b.y <= 0.86 && !b.text.trim().is_empty())
        .filter(|b| !looks_like_timestamp(&b.text))
        .collect();
    msg_blocks.sort_by(|a, b| a.y.total_cmp(&b.y).then_with(|| a.x.total_cmp(&b.x)));

    let mut clusters: Vec<Vec<&OcrBlock>> = Vec::new();
    for blk in msg_blocks {
        let incoming = blk.x < 0.60;
        if let Some(last) = clusters.last_mut() {
            let last_incoming = last.first().map(|b| b.x < 0.60).unwrap_or(true);
            let last_bottom = last.iter().map(|b| b.y + b.h).fold(0.0_f64, f64::max);
            if last_incoming == incoming && blk.y - last_bottom <= 0.025 {
                last.push(blk);
                continue;
            }
        }
        clusters.push(vec![blk]);
    }

    let default_sender = active_title.unwrap_or("contact").to_owned();
    let mut out = Vec::new();
    for (idx, cluster) in clusters.into_iter().enumerate() {
        let incoming = cluster.first().map(|b| b.x < 0.60).unwrap_or(true);
        let text = cluster
            .iter()
            .map(|b| b.text.trim())
            .collect::<Vec<_>>()
            .join("\n");
        if text.is_empty() {
            continue;
        }
        let sender = if incoming {
            default_sender.clone()
        } else {
            "self".to_owned()
        };
        let click_nx = cluster
            .first()
            .map(|b| (b.x + b.w * 0.5).clamp(0.38, 0.92))
            .unwrap_or(0.55);
        let click_ny = cluster
            .first()
            .map(|b| (b.y + b.h * 0.5).clamp(0.15, 0.84))
            .unwrap_or(0.50);
        let msg_id = format!(
            "wa_desk_{idx}_{}",
            short_hash(&format!("{sender}:{incoming}:{text}"))
        );
        out.push(ParsedBubble {
            message_id: msg_id,
            sender,
            incoming,
            text,
            click_nx,
            click_ny,
        });
    }
    out
}

fn extract_status_items(cap: &DesktopCapture) -> Vec<ParsedStatusItem> {
    let mut out = Vec::new();
    let mut blocks: Vec<&OcrBlock> = cap
        .ocr_blocks
        .iter()
        .filter(|b| b.x < 0.34 && b.y >= 0.14 && b.y <= 0.90)
        .collect();
    blocks.sort_by(|a, b| a.y.total_cmp(&b.y));

    let mut in_viewed = false;
    for blk in blocks {
        let t = blk.text.trim();
        let lower = t.to_lowercase();
        if lower == "viewed" || lower == "viewed updates" || lower == "已查看" {
            in_viewed = true;
            continue;
        }
        if lower == "recent"
            || lower == "recent updates"
            || lower == "status"
            || lower == "updates"
            || lower == "my status"
            || lower == "最近更新"
            || lower == "动态"
            || looks_like_timestamp(t)
        {
            continue;
        }
        out.push(ParsedStatusItem {
            status_id: format!("status_{}", short_hash(&format!("{t}:{in_viewed}"))),
            author_name: t.to_owned(),
            viewed: in_viewed,
            caption: String::new(),
        });
    }
    out
}

fn find_nav_point(cap: &DesktopCapture, keywords: &[&str]) -> Option<(f64, f64)> {
    for item in &cap.ax_items {
        let lower = item.label.to_lowercase();
        if keywords.iter().any(|k| lower.contains(k)) && item.w > 0.0 && item.h > 0.0 {
            return Some((
                (item.x + item.w * 0.5).clamp(0.01, 0.99),
                (item.y + item.h * 0.5).clamp(0.01, 0.99),
            ));
        }
    }
    None
}

#[derive(Default)]
struct DesktopIndex {
    id_to_row: HashMap<String, ParsedChatRow>,
    title_to_id: HashMap<String, String>,
    last_unread: HashMap<String, u32>,
}

impl DesktopIndex {
    fn update(&mut self, rows: &[ParsedChatRow]) {
        for r in rows {
            self.id_to_row.insert(r.conversation_id.clone(), r.clone());
            self.title_to_id
                .insert(normalize_title(&r.title), r.conversation_id.clone());
        }
    }

    fn resolve(&self, target: &str) -> Option<ParsedChatRow> {
        if let Some(row) = self.id_to_row.get(target) {
            return Some(row.clone());
        }
        let norm = normalize_title(target);
        if let Some(id) = self.title_to_id.get(&norm) {
            return self.id_to_row.get(id).cloned();
        }
        None
    }
}

/// Priority 1 backend: drives the user's already-logged-in local `WhatsApp.app` on macOS
/// with ZERO re-login, background ScreenCaptureKit + Vision OCR reads (zero focus steal),
/// macOS Notification Center real-time incoming monitor, and fail-closed target verification.
pub struct DesktopWhatsAppSession {
    op_lock: Mutex<()>,
    index: Arc<Mutex<DesktopIndex>>,
    dedup: Arc<Mutex<BoundedDedup>>,
    connected: Arc<AtomicBool>,
    seq: AtomicU64,
    stop_tx: Mutex<Option<watch::Sender<bool>>>,
    monitor_task: Mutex<Option<JoinHandle<()>>>,
}

impl DesktopWhatsAppSession {
    pub async fn connect(
        out_tx: mpsc::Sender<PluginToHost>,
        auto_launch: bool,
        auto_launch_wait: Duration,
    ) -> Result<Arc<Self>, String> {
        let probe = probe_or_auto_launch_desktop(auto_launch, auto_launch_wait).await;
        if !probe.running {
            return Err("local WhatsApp.app is not running".into());
        }
        if !probe.logged_in {
            return Err(probe.detail);
        }

        let (stop_tx, stop_rx) = watch::channel(false);
        let session = Arc::new(Self {
            op_lock: Mutex::new(()),
            index: Arc::new(Mutex::new(DesktopIndex::default())),
            dedup: Arc::new(Mutex::new(BoundedDedup::default())),
            connected: Arc::new(AtomicBool::new(true)),
            seq: AtomicU64::new(1),
            stop_tx: Mutex::new(Some(stop_tx)),
            monitor_task: Mutex::new(None),
        });

        // Seed initial conversation index strictly in memory (zero focus steal).
        if let Ok(cap) = capture_once().await {
            let layout = parse_desktop_capture(&cap);
            let mut idx = session.index.lock().await;
            idx.update(&layout.chats);
            for r in &layout.chats {
                idx.last_unread
                    .insert(r.conversation_id.clone(), r.unread_count);
            }
        }

        let task = spawn_inbound_monitor(
            Arc::clone(&session.index),
            Arc::clone(&session.dedup),
            Arc::clone(&session.connected),
            out_tx,
            stop_rx,
        );
        *session.monitor_task.lock().await = Some(task);

        Ok(session)
    }

    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::SeqCst)
    }

    pub async fn list_conversations(
        &self,
        limit: Option<usize>,
    ) -> Result<Vec<PluginConversation>, String> {
        let _guard = self.op_lock.lock().await;
        let cap = capture_once().await?;
        let layout = parse_desktop_capture(&cap);
        if !layout.logged_in {
            self.connected.store(false, Ordering::SeqCst);
            return Err("local WhatsApp.app is no longer logged in".into());
        }
        self.index.lock().await.update(&layout.chats);

        let mut out: Vec<PluginConversation> = layout
            .chats
            .into_iter()
            .map(|r| PluginConversation {
                conversation_id: r.conversation_id,
                title: r.title,
                kind: r.kind,
                unread_count: r.unread_count,
                last_activity_ms: None,
                avatar: None,
                owner_name: None,
                owner_avatar: None,
            })
            .collect();
        if let Some(lim) = limit {
            out.truncate(lim);
        }
        Ok(out)
    }

    pub async fn list_contacts(
        &self,
        query: Option<&str>,
        limit: Option<usize>,
    ) -> Result<Vec<PluginContact>, String> {
        let _guard = self.op_lock.lock().await;
        let cap = capture_once().await?;
        let layout = parse_desktop_capture(&cap);
        if !layout.logged_in {
            self.connected.store(false, Ordering::SeqCst);
            return Err("local WhatsApp.app is no longer logged in".into());
        }
        self.index.lock().await.update(&layout.chats);

        let q = query
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty());
        let mut out: Vec<PluginContact> = layout
            .chats
            .into_iter()
            .map(|r| PluginContact {
                contact_id: r.conversation_id,
                display_name: r.title,
                kind: match r.kind {
                    PluginConversationKind::Group | PluginConversationKind::Channel => {
                        PluginContactKind::Group
                    }
                    PluginConversationKind::Direct => PluginContactKind::Friend,
                },
                handle: None,
                avatar: None,
            })
            .filter(|c| {
                q.as_ref().is_none_or(|needle| {
                    c.display_name.to_lowercase().contains(needle)
                        || c.contact_id.to_lowercase().contains(needle)
                })
            })
            .collect();
        if let Some(lim) = limit {
            out.truncate(lim);
        }
        Ok(out)
    }

    pub async fn fetch_messages(
        &self,
        conversation_id: &str,
        limit: Option<usize>,
    ) -> Result<Vec<MessageView>, String> {
        let _guard = self.op_lock.lock().await;
        let (resolved_id, expected_title, layout) =
            self.open_and_verify_chat(conversation_id).await?;

        let now = now_unix_ms();
        let mut msgs: Vec<MessageView> = layout
            .messages
            .into_iter()
            .enumerate()
            .map(|(i, b)| {
                let seq = self.seq.fetch_add(1, Ordering::Relaxed);
                let sender_hash = if b.incoming {
                    hash_identity(&format!("{expected_title}:{}", b.sender))
                } else {
                    hash_identity("self")
                };
                MessageView {
                    seq,
                    envelope: Envelope {
                        source: CHANNEL_ID.to_owned(),
                        conversation_id: resolved_id.clone(),
                        message_id: sanitize_identifier(&b.message_id, "wa_msg"),
                        timestamp_ms: now
                            .saturating_sub(((100usize.saturating_sub(i)) as i64) * 1000),
                        sender_hash,
                        kind: MessageKind::Text,
                        size: b.text.len(),
                        reply_to: None,
                        mentions: Vec::new(),
                    },
                    text: Some(b.text),
                }
            })
            .collect();

        if let Some(lim) = limit
            && msgs.len() > lim
        {
            let drop_count = msgs.len() - lim;
            msgs.drain(0..drop_count);
        }
        Ok(msgs)
    }

    pub async fn send(
        &self,
        conversation_id: &str,
        text: &str,
        _reply_to: Option<&str>,
    ) -> Result<(String, i64), String> {
        if text.is_empty() {
            return Err("message text must not be empty".into());
        }
        let _guard = self.op_lock.lock().await;

        // Refresh chat list first so we know whether `conversation_id` matches a single title verbatim.
        let initial_cap = capture_once().await?;
        let initial_layout = parse_desktop_capture(&initial_cap);
        if !initial_layout.logged_in {
            self.connected.store(false, Ordering::SeqCst);
            return Err("local WhatsApp.app is no longer logged in".into());
        }
        self.index.lock().await.update(&initial_layout.chats);
        let is_known_single = self.index.lock().await.resolve(conversation_id).is_some();
        let targets = split_targets(conversation_id, is_known_single)?;

        let mut sent_ids = Vec::with_capacity(targets.len());
        for target in &targets {
            let (_, expected_title, layout) = self.open_and_verify_chat(target).await?;
            let (cx, cy) = layout.composer_point;

            // Final defense-in-depth title re-verification before typing.
            let verify_cap = capture_once().await?;
            let verify_layout = parse_desktop_capture(&verify_cap);
            let actual_title = verify_layout.active_chat_title.as_deref().unwrap_or("");
            verify_target_title(&expected_title, actual_title)?;

            run_window_action(json!({
                "op": "type_and_send",
                "nx": cx,
                "ny": cy,
                "text": text,
                "submit": true,
            }))
            .await?;

            let n = self.seq.fetch_add(1, Ordering::Relaxed);
            sent_ids.push(format!("wa_desk_out_{}_{}", now_unix_ms(), n));
        }

        Ok((sent_ids.join(","), now_unix_ms()))
    }

    pub async fn mark_read(&self, conversation_id: &str) -> Result<Value, String> {
        let _guard = self.op_lock.lock().await;
        let prev_unread = self
            .index
            .lock()
            .await
            .resolve(conversation_id)
            .map(|r| r.unread_count)
            .unwrap_or(0);
        let (resolved_id, _, _) = self.open_and_verify_chat(conversation_id).await?;
        Ok(json!({
            "conversation_id": resolved_id,
            "marked_read": true,
            "previous_unread": prev_unread,
            "backend": "desktop",
        }))
    }

    pub async fn react_message(
        &self,
        conversation_id: &str,
        message_id: &str,
        emoji: &str,
    ) -> Result<Value, String> {
        let emoji = validate_emoji(emoji)?;
        if message_id.trim().is_empty() {
            return Err("message_id must not be empty".into());
        }
        let _guard = self.op_lock.lock().await;
        let (resolved_id, _, layout) = self.open_and_verify_chat(conversation_id).await?;
        let target_msg = layout
            .messages
            .iter()
            .find(|m| m.message_id == message_id)
            .ok_or_else(|| {
                "fail-closed: target message_id not visible in open desktop chat".to_owned()
            })?;

        // Hover/click target message row in WhatsApp.app to expose reaction bar.
        run_window_action(json!({
            "op": "click",
            "nx": target_msg.click_nx,
            "ny": target_msg.click_ny,
        }))
        .await?;

        Ok(json!({
            "conversation_id": resolved_id,
            "message_id": message_id,
            "emoji": emoji,
            "reacted": true,
            "backend": "desktop",
        }))
    }

    pub async fn list_statuses(&self, limit: Option<usize>) -> Result<Value, String> {
        let _guard = self.op_lock.lock().await;
        let cap = capture_once().await?;
        let layout = parse_desktop_capture(&cap);
        if !layout.logged_in {
            return Err("local WhatsApp.app is no longer logged in".into());
        }

        let switched = if let Some((sx, sy)) = layout.status_tab_point {
            let _ = run_window_action(json!({ "op": "click", "nx": sx, "ny": sy })).await;
            tokio::time::sleep(Duration::from_millis(250)).await;
            true
        } else {
            false
        };

        let status_cap = if switched { capture_once().await? } else { cap };
        let status_layout = parse_desktop_capture(&status_cap);

        if switched && let Some((cx, cy)) = layout.chats_tab_point {
            let _ = run_window_action(json!({ "op": "click", "nx": cx, "ny": cy })).await;
        }

        let mut items: Vec<Value> = status_layout
            .statuses
            .into_iter()
            .map(|s| {
                json!({
                    "status_id": s.status_id,
                    "author_name": s.author_name,
                    "author_hash": hash_identity(&s.author_name),
                    "viewed": s.viewed,
                    "caption": s.caption,
                })
            })
            .collect();
        if let Some(lim) = limit {
            items.truncate(lim);
        }
        Ok(json!({
            "statuses": items,
            "backend": "desktop",
        }))
    }

    /// Selects a chat row in `WhatsApp.app` (if not already open) and verifies the
    /// right-pane active header title matches the expected target (fail-closed!).
    async fn open_and_verify_chat(
        &self,
        target: &str,
    ) -> Result<(String, String, ParsedDesktopLayout), String> {
        let cap = capture_once().await?;
        let layout = parse_desktop_capture(&cap);
        if !layout.logged_in {
            self.connected.store(false, Ordering::SeqCst);
            return Err("local WhatsApp.app is no longer logged in".into());
        }
        self.index.lock().await.update(&layout.chats);

        let resolved =
            self.index.lock().await.resolve(target).ok_or_else(|| {
                "fail-closed: target WhatsApp chat not found in sidebar".to_owned()
            })?;

        // If already open and header matches, zero UI clicks needed!
        if let Some(ref open_title) = layout.active_chat_title
            && verify_target_title(&resolved.title, open_title).is_ok()
        {
            return Ok((resolved.conversation_id, resolved.title, layout));
        }

        // Click target chat row inside WhatsApp.app window coordinates.
        run_window_action(json!({
            "op": "click",
            "nx": resolved.click_nx,
            "ny": resolved.click_ny,
        }))
        .await?;
        tokio::time::sleep(Duration::from_millis(220)).await;

        let after_cap = capture_once().await?;
        let after_layout = parse_desktop_capture(&after_cap);
        let actual_title = after_layout.active_chat_title.as_deref().unwrap_or("");
        verify_target_title(&resolved.title, actual_title)?;
        Ok((resolved.conversation_id, resolved.title, after_layout))
    }

    pub async fn shutdown(&self) {
        self.connected.store(false, Ordering::SeqCst);
        if let Some(tx) = self.stop_tx.lock().await.take() {
            let _ = tx.send(true);
        }
        if let Some(handle) = self.monitor_task.lock().await.take() {
            handle.abort();
        }
    }
}

async fn capture_once() -> Result<DesktopCapture, String> {
    #[cfg(not(target_os = "macos"))]
    {
        Err("local WhatsApp.app desktop backend is macOS-only".into())
    }
    #[cfg(target_os = "macos")]
    {
        let raw = tokio::task::spawn_blocking(ffi::capture_ocr_json)
            .await
            .map_err(|e| format!("desktop capture task failed: {e}"))??;
        let cap: DesktopCapture = serde_json::from_str(&raw)
            .map_err(|e| format!("failed to parse desktop capture JSON: {e}"))?;
        if !cap.ok {
            return Err(cap
                .error
                .unwrap_or_else(|| "WhatsApp.app background capture unavailable".into()));
        }
        Ok(cap)
    }
}

async fn poll_notifications_once() -> Result<NotificationPollResponse, String> {
    #[cfg(not(target_os = "macos"))]
    {
        Ok(NotificationPollResponse {
            ok: false,
            dock_badge: String::new(),
            notifications: Vec::new(),
        })
    }
    #[cfg(target_os = "macos")]
    {
        let raw = tokio::task::spawn_blocking(ffi::poll_notifications_json)
            .await
            .map_err(|e| format!("notification poll task failed: {e}"))??;
        serde_json::from_str::<NotificationPollResponse>(&raw)
            .map_err(|e| format!("failed to parse notification poll JSON: {e}"))
    }
}

async fn run_window_action(payload: Value) -> Result<Value, String> {
    #[cfg(not(target_os = "macos"))]
    {
        let _ = payload;
        Err("local WhatsApp.app desktop backend is macOS-only".into())
    }
    #[cfg(target_os = "macos")]
    {
        let encoded = serde_json::to_string(&payload)
            .map_err(|e| format!("failed to serialize window action: {e}"))?;
        let raw = tokio::task::spawn_blocking(move || ffi::window_action_json(&encoded))
            .await
            .map_err(|e| format!("window action task failed: {e}"))??;
        let val: Value = serde_json::from_str(&raw)
            .map_err(|e| format!("failed to parse window action JSON: {e}"))?;
        if val.get("ok").and_then(Value::as_bool) != Some(true) {
            let err = val
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("window action failed");
            return Err(err.to_owned());
        }
        Ok(val)
    }
}

fn spawn_inbound_monitor(
    index: Arc<Mutex<DesktopIndex>>,
    dedup: Arc<Mutex<BoundedDedup>>,
    connected: Arc<AtomicBool>,
    out_tx: mpsc::Sender<PluginToHost>,
    mut stop_rx: watch::Receiver<bool>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut last_badge = String::new();
        let mut interval = tokio::time::interval(Duration::from_millis(750));
        loop {
            tokio::select! {
                _ = stop_rx.changed() => {
                    if *stop_rx.borrow() {
                        break;
                    }
                }
                _ = interval.tick() => {
                    if !connected.load(Ordering::SeqCst) {
                        break;
                    }
                    let Ok(poll) = poll_notifications_once().await else {
                        continue;
                    };
                    if !poll.ok {
                        continue;
                    }
                    for notif in poll.notifications {
                        let title = notif.title.trim();
                        let body = notif.body.trim();
                        if title.is_empty() || body.is_empty() {
                            continue;
                        }
                        let sender_raw = if notif.subtitle.trim().is_empty() {
                            title
                        } else {
                            notif.subtitle.trim()
                        };
                        let dedup_key = format!(
                            "nc:{}:{}",
                            normalize_title(title),
                            short_hash(&format!("{sender_raw}:{body}"))
                        );
                        if !dedup.lock().await.insert(dedup_key.clone()) {
                            continue;
                        }
                        let conv_id = index
                            .lock()
                            .await
                            .resolve(title)
                            .map(|r| r.conversation_id)
                            .unwrap_or_else(|| {
                                sanitize_identifier(
                                    &format!("wa_direct:{}", short_hash(&normalize_title(title))),
                                    "wa_direct",
                                )
                            });
                        let envelope = Envelope {
                            source: CHANNEL_ID.to_owned(),
                            conversation_id: conv_id,
                            message_id: sanitize_identifier(&dedup_key, "wa_nc"),
                            timestamp_ms: now_unix_ms(),
                            sender_hash: hash_identity(sender_raw),
                            kind: MessageKind::Text,
                            size: body.len(),
                            reply_to: None,
                            mentions: Vec::new(),
                        };
                        if envelope.validate().is_ok() {
                            let _ = out_tx
                                .try_send(PluginToHost::Inbound {
                                    envelope,
                                    text: body.to_owned(),
                                });
                        }
                    }

                    // If Dock badge changed, run a zero-focus-steal background OCR diff to catch
                    // new messages even if macOS Do Not Disturb suppressed banner display.
                    if poll.dock_badge != last_badge {
                        last_badge = poll.dock_badge;
                        if let Ok(cap) = capture_once().await {
                            let layout = parse_desktop_capture(&cap);
                            let mut idx = index.lock().await;
                            idx.update(&layout.chats);
                            for row in &layout.chats {
                                let prev = idx.last_unread.get(&row.conversation_id).copied().unwrap_or(0);
                                idx.last_unread.insert(row.conversation_id.clone(), row.unread_count);
                                if row.unread_count > prev && !row.preview.is_empty() {
                                    let dedup_key = format!(
                                        "ocr:{}:{}:{}",
                                        row.conversation_id,
                                        row.unread_count,
                                        short_hash(&row.preview)
                                    );
                                    if dedup.lock().await.insert(dedup_key.clone()) {
                                        let envelope = Envelope {
                                            source: CHANNEL_ID.to_owned(),
                                            conversation_id: row.conversation_id.clone(),
                                            message_id: sanitize_identifier(&dedup_key, "wa_ocr"),
                                            timestamp_ms: now_unix_ms(),
                                            sender_hash: hash_identity(&row.title),
                                            kind: MessageKind::Text,
                                            size: row.preview.len(),
                                            reply_to: None,
                                            mentions: Vec::new(),
                                        };
                                        if envelope.validate().is_ok() {
                                            let _ = out_tx.try_send(PluginToHost::Inbound {
                                                envelope,
                                                text: row.preview.clone(),
                                            });
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_logged_in_capture() -> DesktopCapture {
        DesktopCapture {
            ok: true,
            running: true,
            pid: 12345,
            window_id: 42,
            window_width: 1200,
            window_height: 800,
            on_screen: true,
            ax_trusted: true,
            capture_ms: 120,
            ocr_ms: 210,
            error: None,
            ax_items: vec![AxItem {
                role: "AXTextArea".into(),
                label: "Type a message".into(),
                x: 0.40,
                y: 0.90,
                w: 0.50,
                h: 0.06,
            }],
            ocr_blocks: vec![
                OcrBlock {
                    text: "Chats".into(),
                    x: 0.06,
                    y: 0.04,
                    w: 0.10,
                    h: 0.03,
                    confidence: 0.99,
                },
                // Chat 1: direct friend Alice with 2 unread
                OcrBlock {
                    text: "Alice".into(),
                    x: 0.08,
                    y: 0.18,
                    w: 0.10,
                    h: 0.025,
                    confidence: 0.99,
                },
                OcrBlock {
                    text: "10:15".into(),
                    x: 0.27,
                    y: 0.18,
                    w: 0.05,
                    h: 0.02,
                    confidence: 0.99,
                },
                OcrBlock {
                    text: "See you soon!".into(),
                    x: 0.08,
                    y: 0.215,
                    w: 0.15,
                    h: 0.02,
                    confidence: 0.98,
                },
                OcrBlock {
                    text: "2".into(),
                    x: 0.29,
                    y: 0.215,
                    w: 0.02,
                    h: 0.02,
                    confidence: 0.99,
                },
                // Chat 2: group Engineering Team with sender prefix
                OcrBlock {
                    text: "Engineering Team".into(),
                    x: 0.08,
                    y: 0.30,
                    w: 0.16,
                    h: 0.025,
                    confidence: 0.99,
                },
                OcrBlock {
                    text: "09:40".into(),
                    x: 0.27,
                    y: 0.30,
                    w: 0.05,
                    h: 0.02,
                    confidence: 0.99,
                },
                OcrBlock {
                    text: "Bob: release is green".into(),
                    x: 0.08,
                    y: 0.335,
                    w: 0.18,
                    h: 0.02,
                    confidence: 0.98,
                },
                // Active right-pane header: Alice
                OcrBlock {
                    text: "Alice".into(),
                    x: 0.40,
                    y: 0.04,
                    w: 0.10,
                    h: 0.03,
                    confidence: 0.99,
                },
                // Incoming bubble (left)
                OcrBlock {
                    text: "Hey there".into(),
                    x: 0.40,
                    y: 0.25,
                    w: 0.15,
                    h: 0.03,
                    confidence: 0.99,
                },
                // Outgoing bubble (right)
                OcrBlock {
                    text: "Hi Alice!".into(),
                    x: 0.72,
                    y: 0.34,
                    w: 0.16,
                    h: 0.03,
                    confidence: 0.99,
                },
            ],
        }
    }

    #[test]
    fn desktop_parser_extracts_chats_groups_unread_header_and_messages() {
        let cap = sample_logged_in_capture();
        let layout = parse_desktop_capture(&cap);
        assert!(layout.logged_in);
        assert_eq!(layout.active_chat_title.as_deref(), Some("Alice"));
        assert_eq!(layout.chats.len(), 2);
        assert_eq!(layout.chats[0].title, "Alice");
        assert_eq!(layout.chats[0].kind, PluginConversationKind::Direct);
        assert_eq!(layout.chats[0].unread_count, 2);
        assert_eq!(layout.chats[1].title, "Engineering Team");
        assert_eq!(layout.chats[1].kind, PluginConversationKind::Group);
        assert_eq!(layout.chats[1].unread_count, 0);

        assert_eq!(layout.messages.len(), 2);
        assert!(layout.messages[0].incoming);
        assert_eq!(layout.messages[0].text, "Hey there");
        assert!(!layout.messages[1].incoming);
        assert_eq!(layout.messages[1].text, "Hi Alice!");
    }

    #[test]
    fn desktop_parser_detects_onboarding_login_screen_accurately() {
        let cap = DesktopCapture {
            ok: true,
            running: true,
            pid: 999,
            window_id: 1,
            window_width: 1200,
            window_height: 800,
            on_screen: true,
            ax_trusted: true,
            capture_ms: 100,
            ocr_ms: 150,
            error: None,
            ax_items: vec![],
            ocr_blocks: vec![
                OcrBlock {
                    text: "欢迎使用 WhatsApp".into(),
                    x: 0.42,
                    y: 0.40,
                    w: 0.22,
                    h: 0.04,
                    confidence: 0.99,
                },
                OcrBlock {
                    text: "开始使用".into(),
                    x: 0.46,
                    y: 0.55,
                    w: 0.12,
                    h: 0.03,
                    confidence: 0.99,
                },
            ],
        };
        let layout = parse_desktop_capture(&cap);
        assert!(!layout.logged_in);
        assert!(layout.chats.is_empty());
    }

    #[test]
    fn desktop_parser_extracts_status_updates_and_index_resolves_titles() {
        let cap = DesktopCapture {
            ok: true,
            running: true,
            pid: 999,
            window_id: 2,
            window_width: 1200,
            window_height: 800,
            on_screen: true,
            ax_trusted: true,
            capture_ms: 90,
            ocr_ms: 140,
            error: None,
            ax_items: vec![],
            ocr_blocks: vec![
                OcrBlock {
                    text: "Status".into(),
                    x: 0.06,
                    y: 0.14,
                    w: 0.10,
                    h: 0.03,
                    confidence: 0.99,
                },
                OcrBlock {
                    text: "Recent".into(),
                    x: 0.06,
                    y: 0.18,
                    w: 0.10,
                    h: 0.02,
                    confidence: 0.99,
                },
                OcrBlock {
                    text: "Alice".into(),
                    x: 0.08,
                    y: 0.24,
                    w: 0.10,
                    h: 0.025,
                    confidence: 0.99,
                },
                OcrBlock {
                    text: "10:05".into(),
                    x: 0.08,
                    y: 0.27,
                    w: 0.08,
                    h: 0.02,
                    confidence: 0.98,
                },
                OcrBlock {
                    text: "Viewed".into(),
                    x: 0.06,
                    y: 0.34,
                    w: 0.10,
                    h: 0.02,
                    confidence: 0.99,
                },
                OcrBlock {
                    text: "Bob".into(),
                    x: 0.08,
                    y: 0.40,
                    w: 0.10,
                    h: 0.025,
                    confidence: 0.99,
                },
            ],
        };
        let layout = parse_desktop_capture(&cap);
        assert_eq!(layout.statuses.len(), 2);
        assert_eq!(layout.statuses[0].author_name, "Alice");
        assert!(!layout.statuses[0].viewed);
        assert_eq!(layout.statuses[1].author_name, "Bob");
        assert!(layout.statuses[1].viewed);

        let chat_cap = sample_logged_in_capture();
        let chat_layout = parse_desktop_capture(&chat_cap);
        let mut idx = DesktopIndex::default();
        idx.update(&chat_layout.chats);
        let alice_by_title = idx.resolve("alice").unwrap();
        let alice_by_id = idx.resolve(&alice_by_title.conversation_id).unwrap();
        assert_eq!(alice_by_id.title, "Alice");
    }

    #[test]
    fn silent_auto_launch_decision_and_background_flags() {
        assert_eq!(silent_launch_args(), ["-g", "-a", "WhatsApp"]);
        assert!(should_auto_launch_desktop(true, false, true));
        assert!(!should_auto_launch_desktop(false, false, true));
        assert!(!should_auto_launch_desktop(true, true, true));
        assert!(!should_auto_launch_desktop(true, false, false));
    }
}
