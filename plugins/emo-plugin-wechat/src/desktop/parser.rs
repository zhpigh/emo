//! Layout-aware parser for WeChat desktop 3-column UI OCR snapshots.
//!
//! Calibrated against WeChat 4.2.1 (`xwechat_mac` Qt6) geometry:
//! - Left sidebar icons:      `x < 0.068`
//! - Middle list column:      `0.068 <= x < divider_x` (~0.320)
//!   - Search bar:            `y < 0.075`
//!   - Conversation/Contact rows: `y >= 0.075`, title around `x ~ 0.12`,
//!     timestamp around `x ~ 0.27..0.31`, avatar unread badge around `x ~ 0.085..0.128`
//! - Right active chat pane:  `x >= divider_x`
//!   - Chat header title:     `y < 0.085`
//!   - Message viewport:      `0.085 <= y < input_top_y` (~0.780)
//!   - Input composer:        `y >= input_top_y`

use std::collections::BTreeSet;

use emo_proto::{PluginContactKind, PluginConversationKind};

use crate::desktop::avatar::sanitize_avatar_data_uri;
use crate::desktop::{
    BubbleBg, DesktopReadiness, DesktopSnapshot, MomentsPost, OcrBox, ParsedChatPane,
    ParsedContact, ParsedConversation, ParsedMessage, ParsedWindow, ScreenRect,
    contact_id_for_name, conversation_id_for_title, extract_leading_title_unread,
    header_matches_target, normalize_title, short_content_hash, strip_group_count_suffix,
    strip_title_decorations,
};

const SIDEBAR_MAX_X: f64 = 0.068;
const DEFAULT_DIVIDER_X: f64 = 0.320;
const HEADER_MAX_Y: f64 = 0.085;
const SEARCH_BAR_MAX_Y: f64 = 0.075;
const DEFAULT_INPUT_TOP_Y: f64 = 0.780;

/// Parse a full in-memory WeChat window OCR snapshot into structured
/// conversations, contacts, and active chat messages.
pub fn parse_window_snapshot(snapshot: &DesktopSnapshot) -> ParsedWindow {
    if is_login_screen(snapshot) {
        return ParsedWindow {
            login_screen_detected: true,
            ..Default::default()
        };
    }

    let divider_x = infer_column_divider(&snapshot.boxes);
    let input_top_y = infer_input_top_y(&snapshot.boxes, divider_x);

    let conversations = parse_conversation_list(&snapshot.boxes, &snapshot.red_badge_ys, divider_x);
    let active_chat = parse_active_chat_pane(&snapshot.boxes, divider_x, input_top_y);
    let contacts = derive_contacts(&snapshot.boxes, &conversations, divider_x);

    ParsedWindow {
        login_screen_detected: false,
        conversations,
        contacts,
        active_chat,
    }
}

/// Locate a target conversation, contact, or group row inside a captured WeChat
/// desktop sidebar snapshot and convert its normalized bounds to screen coordinates
/// relative to `readiness`'s window frame.
///
/// Returns `Some(ScreenRect)` when an exact sidebar row match is isolated; returns
/// `None` so callers can gracefully fall back to the full WeChat window rectangle.
pub fn locate_sidebar_row_rect(
    snapshot: &DesktopSnapshot,
    parsed: &ParsedWindow,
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

    let divider_x = infer_column_divider(&snapshot.boxes);
    let col_x = SIDEBAR_MAX_X;
    let col_w = (divider_x - SIDEBAR_MAX_X).clamp(0.14, 0.42);

    // Estimate vertical row pitch from parsed conversations (fallback to WeChat 4.2.1 default ~0.095).
    let row_step = estimate_row_pitch(&parsed.conversations);

    // 1. Match parsed conversation rows (by opaque conversation_id or normalized title).
    let matched_conv = parsed.conversations.iter().find(|conv| {
        if let Some(tid) = target_id
            && conv.conversation_id == tid
        {
            return true;
        }
        candidate_titles.iter().any(|cand| {
            !cand.trim().is_empty()
                && (header_matches_target(&conv.title, cand)
                    || normalize_title(&conv.title).eq_ignore_ascii_case(&normalize_title(cand)))
        })
    });

    if let Some(conv) = matched_conv {
        let top = (conv.row_y - row_step * 0.16).clamp(SEARCH_BAR_MAX_Y, 0.94);
        let height = (row_step * 0.90).clamp(0.055, (0.985 - top).max(0.055));
        return Some(normalized_to_screen_rect(
            readiness, col_x, top, col_w, height,
        ));
    }

    // 2. Match visible sidebar contact/group OCR rows (e.g. when Contacts tab or search list is visible).
    if !candidate_titles.is_empty() {
        let matched_box = snapshot.boxes.iter().find(|b| {
            b.x >= SIDEBAR_MAX_X
                && b.x < divider_x
                && b.y >= SEARCH_BAR_MAX_Y
                && b.y < 0.985
                && !is_chrome_noise(&b.text)
                && !is_section_header_only(&b.text)
                && candidate_titles.iter().any(|cand| {
                    !cand.trim().is_empty()
                        && (header_matches_target(&b.text, cand)
                            || normalize_title(&b.text)
                                .eq_ignore_ascii_case(&normalize_title(cand)))
                })
        });

        if let Some(b) = matched_box {
            let row_h = (b.h * 2.4).clamp(0.055, 0.105);
            let top = (b.y - row_h * 0.22).clamp(SEARCH_BAR_MAX_Y, 0.94);
            let height = row_h.min((0.985 - top).max(0.045));
            return Some(normalized_to_screen_rect(
                readiness, col_x, top, col_w, height,
            ));
        }
    }

    None
}

fn estimate_row_pitch(conversations: &[ParsedConversation]) -> f64 {
    if conversations.len() < 2 {
        return 0.095;
    }
    let mut diffs: Vec<f64> = conversations
        .windows(2)
        .map(|w| (w[1].row_y - w[0].row_y).abs())
        .filter(|&d| (0.045..=0.16).contains(&d))
        .collect();
    if diffs.is_empty() {
        return 0.095;
    }
    diffs.sort_by(f64::total_cmp);
    diffs[diffs.len() / 2].clamp(0.062, 0.115)
}

fn normalized_to_screen_rect(
    readiness: &DesktopReadiness,
    nx: f64,
    ny: f64,
    nw: f64,
    nh: f64,
) -> ScreenRect {
    ScreenRect {
        x: (readiness.window_x + nx * readiness.window_width).round(),
        y: (readiness.window_y + ny * readiness.window_height).round(),
        width: (nw * readiness.window_width).round().max(16.0),
        height: (nh * readiness.window_height).round().max(16.0),
    }
}

/// Extract ONLY the active chat header title from a full or header-ROI snapshot.
pub fn extract_header_title(boxes: &[OcrBox]) -> Option<String> {
    let divider_x = infer_column_divider(boxes);
    let mut header_boxes: Vec<&OcrBox> = boxes
        .iter()
        .filter(|b| b.x >= divider_x - 0.01 && b.x < 0.88 && b.y < HEADER_MAX_Y)
        .filter(|b| !is_chrome_noise(&b.text))
        .collect();
    if header_boxes.is_empty() {
        // Fallback for tightly cropped ROI snapshots where header may sit slightly lower.
        header_boxes = boxes
            .iter()
            .filter(|b| b.x >= 0.30 && b.x < 0.88 && b.y < 0.10)
            .filter(|b| !is_chrome_noise(&b.text))
            .collect();
    }
    if header_boxes.is_empty() {
        return None;
    }
    header_boxes.sort_by(|a, b| a.x.total_cmp(&b.x));
    let joined = header_boxes
        .iter()
        .map(|b| b.text.trim())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if joined.is_empty() {
        None
    } else {
        Some(joined)
    }
}

/// Detect whether the captured WeChat window is showing the QR / lock login screen.
pub fn is_login_screen(snapshot: &DesktopSnapshot) -> bool {
    let aspect_portrait = snapshot.width > 0
        && snapshot.height > 0
        && (snapshot.width as f64) < (snapshot.height as f64) * 0.92;

    let mut login_hits = 0usize;
    for b in &snapshot.boxes {
        let t = b.text.trim();
        let lower = t.to_ascii_lowercase();
        if t.contains("扫码登录")
            || t.contains("扫码")
            || t.contains("微信登录")
            || t.contains("使用微信扫一扫")
            || t.contains("二维码已失效")
            || t.contains("请刷新二维码")
            || t.contains("切换账号")
            || t.contains("进入微信")
            || t.contains("请在手机上确认")
            || lower.contains("scan to log in")
            || lower.contains("scan qr")
            || lower.contains("log in to wechat")
            || lower.contains("log in")
            || lower.contains("switch account")
        {
            login_hits += 1;
        }
    }

    if aspect_portrait && login_hits >= 1 {
        return true;
    }
    // Even on a wider window, strong login text with no 3-column chat layout means login screen.
    let has_right_pane = snapshot
        .boxes
        .iter()
        .any(|b| b.x >= 0.40 && b.y >= HEADER_MAX_Y);
    login_hits >= 2 && !has_right_pane
}

/// Infer the normalized X divider between the middle list column and the right chat pane.
fn infer_column_divider(boxes: &[OcrBox]) -> f64 {
    // Look for right-pane header box (y < 0.085, x in 0.28..0.46)
    let header_min_x = boxes
        .iter()
        .filter(|b| b.y < HEADER_MAX_Y && b.x >= 0.28 && b.x <= 0.46 && !is_chrome_noise(&b.text))
        .map(|b| b.x)
        .reduce(f64::min);

    // Look for middle-column right-aligned timestamps (x in 0.22..0.38, y >= 0.08)
    let ts_max_right = boxes
        .iter()
        .filter(|b| b.y >= 0.08 && b.x >= 0.22 && b.x <= 0.36 && looks_like_time_label(&b.text))
        .map(|b| b.x + b.w)
        .reduce(f64::max);

    match (ts_max_right, header_min_x) {
        (Some(ts_r), Some(hdr_x)) if hdr_x > ts_r && hdr_x - ts_r < 0.12 => {
            ((ts_r + hdr_x) * 0.5).clamp(0.25, 0.42)
        }
        (Some(ts_r), _) => (ts_r + 0.015).clamp(0.26, 0.42),
        (_, Some(hdr_x)) => (hdr_x - 0.012).clamp(0.26, 0.42),
        _ => DEFAULT_DIVIDER_X,
    }
}

/// Infer top Y coordinate of the right-pane input composer.
fn infer_input_top_y(boxes: &[OcrBox], divider_x: f64) -> f64 {
    // WeChat displays "发送" / "Send" button near bottom-right (y > 0.85, x > 0.85).
    // The input composer sits ~0.16..0.22 above the bottom edge.
    let has_send_btn = boxes.iter().any(|b| {
        b.x >= 0.84
            && b.y >= 0.84
            && matches!(b.text.trim(), "发送" | "Send" | "发送(S)" | "Send(S)")
    });
    if has_send_btn {
        // Check if any right-pane message boxes sit below 0.74; keep composer boundary safe.
        let send_y = boxes
            .iter()
            .filter(|b| b.x >= 0.84 && b.y >= 0.84 && b.x > divider_x)
            .map(|b| b.y)
            .reduce(f64::min)
            .unwrap_or(0.93);
        (send_y - 0.155).clamp(0.70, 0.82)
    } else {
        DEFAULT_INPUT_TOP_Y
    }
}

fn parse_conversation_list(
    boxes: &[OcrBox],
    red_badge_ys: &[f64],
    divider_x: f64,
) -> Vec<ParsedConversation> {
    let mut mid: Vec<&OcrBox> = boxes
        .iter()
        .filter(|b| {
            b.x >= SIDEBAR_MAX_X
                && b.x < divider_x
                && b.y >= SEARCH_BAR_MAX_Y
                && b.y < 0.985
                && !b.text.trim().is_empty()
        })
        .collect();

    if mid.is_empty() {
        return Vec::new();
    }

    // Separate right-aligned timestamps, numeric unread badges on avatar strip, and text lines.
    let ts_min_x = divider_x - 0.075;
    let mut timestamps: Vec<&OcrBox> = Vec::new();
    let mut ocr_badges: Vec<(f64, u32)> = Vec::new();
    let mut text_boxes: Vec<&OcrBox> = Vec::new();

    for b in mid.drain(..) {
        let trimmed = b.text.trim();
        if b.x >= ts_min_x && looks_like_time_label(trimmed) {
            timestamps.push(b);
        } else if b.x < 0.122
            && (b.bg == BubbleBg::Red || trimmed.chars().all(|c| c.is_ascii_digit() || c == '+'))
            && let Some(n) = parse_badge_number(trimmed)
        {
            ocr_badges.push((b.y + b.h * 0.5, n));
        } else if !is_chrome_noise(trimmed) {
            text_boxes.push(b);
        }
    }

    text_boxes.sort_by(|a, b| a.y.total_cmp(&b.y).then_with(|| a.x.total_cmp(&b.x)));

    // Group vertical lines into conversation rows.
    // In WeChat 4.2.1:
    //   title line at y_i (x ~ 0.124), optional preview line at y_i + 0.030..0.044,
    //   next conversation title at y_i + ~0.105 (or ~0.068 in compact mode).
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
        let txt = b.text.trim();
        if txt.is_empty() {
            continue;
        }
        // Check if this box belongs as a preview/continuation of the previous row.
        let attach_as_preview = if let Some(last) = rows.last() {
            let dy = b.y - last.title_y;
            let same_line_title =
                dy.abs() < 0.014 && last.preview.is_none() && !looks_like_time_label(txt);
            let same_line_time =
                dy.abs() < 0.014 && last.preview.is_none() && looks_like_time_label(txt);
            let preview_line = (0.014..=0.052).contains(&dy) && last.preview.is_none();
            let preview_continuation = (0.014..=0.058).contains(&dy)
                && last.preview.is_some()
                && b.x > 0.145
                && !timestamps.iter().any(|ts| (ts.y - b.y).abs() < 0.018);
            if same_line_title {
                Some(0u8)
            } else if same_line_time {
                Some(3u8)
            } else if preview_line {
                Some(1u8)
            } else if preview_continuation {
                Some(2u8)
            } else {
                None
            }
        } else {
            None
        };

        match attach_as_preview {
            Some(0) => {
                if let Some(last) = rows.last_mut() {
                    last.title.push(' ');
                    last.title.push_str(txt);
                }
            }
            Some(1) => {
                if let Some(last) = rows.last_mut() {
                    last.preview = Some(txt.to_string());
                }
            }
            Some(2) => {
                if let Some(last) = rows.last_mut()
                    && let Some(ref mut prev) = last.preview
                {
                    prev.push(' ');
                    prev.push_str(txt);
                }
            }
            Some(3) => {
                if let Some(last) = rows.last_mut()
                    && last.time_label.is_none()
                {
                    last.time_label = Some(txt.to_string());
                }
            }
            _ => {
                rows.push(RawRow {
                    title: txt.to_string(),
                    title_y: b.y,
                    preview: None,
                    time_label: None,
                    unread: 0,
                    avatar: sanitize_avatar_data_uri(b.avatar.clone()),
                });
            }
        }
    }

    // Attach timestamps and unread badges to nearest matching row.
    for ts in timestamps {
        if let Some(row) = rows.iter_mut().min_by(|a, b| {
            (a.title_y - ts.y)
                .abs()
                .total_cmp(&(b.title_y - ts.y).abs())
        }) && (row.title_y - ts.y).abs() <= 0.032
            && row.time_label.is_none()
        {
            row.time_label = Some(ts.text.trim().to_string());
        }
    }

    for (badge_y, count) in ocr_badges {
        if let Some(row) = rows.iter_mut().min_by(|a, b| {
            (a.title_y - badge_y)
                .abs()
                .total_cmp(&(b.title_y - badge_y).abs())
        }) && (row.title_y - badge_y).abs() <= 0.048
        {
            row.unread = row.unread.max(count);
        }
    }

    for &badge_y in red_badge_ys {
        if let Some(row) = rows.iter_mut().min_by(|a, b| {
            (a.title_y - badge_y)
                .abs()
                .total_cmp(&(b.title_y - badge_y).abs())
        }) && (row.title_y - badge_y).abs() <= 0.048
        {
            row.unread = row.unread.max(1);
        }
    }

    let mut out = Vec::with_capacity(rows.len());
    let mut seen_ids = BTreeSet::new();
    for mut row in rows {
        if let Some(ref prev) = row.preview
            && let Some(n) = extract_bracket_unread_count(prev)
        {
            row.unread = row.unread.max(n);
        }
        if let Some(n) = extract_leading_title_unread(&row.title) {
            row.unread = row.unread.max(n);
        }
        let (title_no_time, inline_time) = strip_trailing_time_label(&row.title);
        if row.time_label.is_none() {
            row.time_label = inline_time;
        }
        let title_no_badges = strip_title_decorations(&title_no_time);
        let (clean_title_raw, group_count) = strip_group_count_suffix(&title_no_badges);
        let clean_title = normalize_title(&clean_title_raw);
        if clean_title.is_empty()
            || is_chrome_noise(&clean_title)
            || is_section_header_only(&clean_title)
        {
            continue;
        }
        let kind = classify_conversation_kind(&clean_title, group_count, row.preview.as_deref());
        let conversation_id = conversation_id_for_title(&clean_title);
        if !seen_ids.insert(conversation_id.clone()) {
            continue;
        }
        out.push(ParsedConversation {
            conversation_id,
            title: clean_title,
            kind,
            unread_count: row.unread,
            preview: row.preview,
            time_label: row.time_label,
            row_y: row.title_y,
            avatar: row.avatar,
        });
    }

    out
}

fn parse_active_chat_pane(boxes: &[OcrBox], divider_x: f64, input_top_y: f64) -> ParsedChatPane {
    let header_raw = extract_header_title(boxes);
    let (header_title, group_member_count) = match &header_raw {
        Some(raw) => {
            let (clean, count) = strip_group_count_suffix(raw);
            (Some(clean), count)
        }
        None => (None, None),
    };

    let right_mid_x = (divider_x + 1.0) * 0.5;
    let mut msg_boxes: Vec<&OcrBox> = boxes
        .iter()
        .filter(|b| {
            b.x >= divider_x
                && b.y >= HEADER_MAX_Y
                && b.y < input_top_y
                && !b.text.trim().is_empty()
                && !is_chrome_noise(&b.text)
        })
        .collect();

    msg_boxes.sort_by(|a, b| a.y.total_cmp(&b.y).then_with(|| a.x.total_cmp(&b.x)));

    // Estimate incoming bubble left edge from non-green, non-timestamp left-side lines.
    let incoming_xs: Vec<f64> = msg_boxes
        .iter()
        .filter(|b| {
            b.bg != BubbleBg::Green && b.x < right_mid_x && !is_centered_timestamp(b, right_mid_x)
        })
        .map(|b| b.x)
        .collect();
    let incoming_bubble_x = median_f64(&incoming_xs).unwrap_or(divider_x + 0.084);

    let mut current_time: Option<String> = None;
    let mut pending_sender: Option<(String, f64)> = None;
    let mut messages: Vec<ParsedMessage> = Vec::new();
    let chat_key = header_title.as_deref().unwrap_or("active");

    for (idx, b) in msg_boxes.iter().enumerate() {
        let txt = b.text.trim();
        if is_centered_timestamp(b, right_mid_x) {
            current_time = Some(txt.to_string());
            pending_sender = None;
            continue;
        }

        let is_outgoing = b.bg == BubbleBg::Green
            || (b.x > right_mid_x - 0.02 && (b.x + b.w) > 0.82 && b.w < 0.55);

        // Detect group sender label sitting slightly left of incoming bubble text and
        // immediately above the next incoming box.
        if !is_outgoing
            && b.x < incoming_bubble_x - 0.006
            && b.w < 0.24
            && txt.chars().count() <= 24
            && let Some(next) = msg_boxes.get(idx + 1)
        {
            let dy = next.y - b.y;
            if (0.015..=0.058).contains(&dy) && next.x >= b.x + 0.005 {
                pending_sender = Some((txt.to_string(), b.y));
                continue;
            }
        }

        // Merge with previous message if same direction and tight vertical line spacing.
        let can_merge = if let Some(last) = messages.last() {
            let dy = b.y - last.y;
            let same_dir = last.outgoing == is_outgoing;
            let no_new_sender = pending_sender.is_none();
            same_dir && no_new_sender && (0.0..=0.044).contains(&dy)
        } else {
            false
        };

        if can_merge && let Some(last) = messages.last_mut() {
            last.text.push('\n');
            last.text.push_str(txt);
            last.y = b.y;
            // Recompute deterministic message_id from merged body.
            let dir_tag = if last.outgoing { "out" } else { "in" };
            last.message_id = format!(
                "wx_msg_{}",
                short_content_hash(&[
                    chat_key,
                    dir_tag,
                    last.sender.as_deref().unwrap_or(""),
                    &last.text,
                ])
            );
            continue;
        }

        let sender = if is_outgoing {
            pending_sender = None;
            Some("self".to_string())
        } else {
            match pending_sender.take() {
                Some((name, sy)) if (b.y - sy) <= 0.065 => Some(name),
                _ => header_title.clone(),
            }
        };

        let dir_tag = if is_outgoing { "out" } else { "in" };
        let msg_id = format!(
            "wx_msg_{}",
            short_content_hash(&[chat_key, dir_tag, sender.as_deref().unwrap_or(""), txt])
        );

        messages.push(ParsedMessage {
            message_id: msg_id,
            outgoing: is_outgoing,
            sender,
            text: txt.to_string(),
            time_label: current_time.clone(),
            y: b.y,
        });
    }

    ParsedChatPane {
        header_raw,
        header_title,
        group_member_count,
        messages,
    }
}

fn derive_contacts(
    boxes: &[OcrBox],
    conversations: &[ParsedConversation],
    divider_x: f64,
) -> Vec<ParsedContact> {
    let mut contacts = Vec::new();
    let mut seen = BTreeSet::new();

    // 1. Derive contacts from observed conversations (direct friends + groups).
    for conv in conversations {
        let kind = match conv.kind {
            PluginConversationKind::Direct => PluginContactKind::Friend,
            PluginConversationKind::Group => PluginContactKind::Group,
            PluginConversationKind::Channel => PluginContactKind::Other,
        };
        let contact_id = contact_id_for_name(&conv.title, kind);
        if seen.insert(contact_id.clone()) {
            contacts.push(ParsedContact {
                contact_id,
                display_name: conv.title.clone(),
                kind,
                handle: None,
                avatar: conv.avatar.clone(),
            });
        }
    }

    // 2. If the middle column appears to be showing the Contacts tab (alphabetical
    // section headers like A..Z or "群聊" / "联系人"), parse contact rows directly.
    let mid_boxes: Vec<&OcrBox> = boxes
        .iter()
        .filter(|b| {
            b.x >= SIDEBAR_MAX_X
                && b.x < divider_x
                && b.y >= SEARCH_BAR_MAX_Y
                && !b.text.trim().is_empty()
        })
        .collect();
    let looks_like_contacts_tab = mid_boxes.iter().any(|b| {
        matches!(
            b.text.trim(),
            "新的朋友"
                | "通讯录管理"
                | "群聊"
                | "企业微信联系人"
                | "星标朋友"
                | "New Friends"
                | "Group Chats"
        )
    });

    if looks_like_contacts_tab {
        let mut sorted = mid_boxes;
        sorted.sort_by(|a, b| a.y.total_cmp(&b.y));
        let mut current_kind = PluginContactKind::Friend;
        for b in sorted {
            let t = b.text.trim();
            if matches!(t, "群聊" | "Group Chats") {
                current_kind = PluginContactKind::Group;
                continue;
            }
            if is_section_header_only(t) || is_chrome_noise(t) {
                continue;
            }
            let (clean, group_cnt) = strip_group_count_suffix(t);
            let kind = if group_cnt.is_some() {
                PluginContactKind::Group
            } else {
                current_kind
            };
            let contact_id = contact_id_for_name(&clean, kind);
            if seen.insert(contact_id.clone()) {
                contacts.push(ParsedContact {
                    contact_id,
                    display_name: clean,
                    kind,
                    handle: None,
                    avatar: sanitize_avatar_data_uri(b.avatar.clone()),
                });
            }
        }
    }

    contacts
}

/// Parse an in-memory Moments (`朋友圈`) window OCR snapshot into posts.
pub fn parse_moments_feed(snapshot: &DesktopSnapshot, limit: usize) -> Vec<MomentsPost> {
    let mut boxes: Vec<&OcrBox> = snapshot
        .boxes
        .iter()
        .filter(|b| b.y >= 0.08 && b.x >= 0.12 && !b.text.trim().is_empty())
        .filter(|b| !is_chrome_noise(&b.text))
        .collect();
    boxes.sort_by(|a, b| a.y.total_cmp(&b.y).then_with(|| a.x.total_cmp(&b.x)));

    let mut posts: Vec<MomentsPost> = Vec::new();
    let mut cur_author: Option<String> = None;
    let mut cur_lines: Vec<String> = Vec::new();
    let mut cur_time: Option<String> = None;
    let mut last_y = -1.0f64;

    let flush = |posts: &mut Vec<MomentsPost>,
                 author: &mut Option<String>,
                 lines: &mut Vec<String>,
                 time: &mut Option<String>| {
        if let Some(a) = author.take() {
            let text = lines.join("\n").trim().to_string();
            lines.clear();
            let t = time.take();
            if !text.is_empty() || t.is_some() {
                let post_id = format!(
                    "wx_moment_{}",
                    short_content_hash(&[&a, &text, t.as_deref().unwrap_or("")])
                );
                posts.push(MomentsPost {
                    post_id,
                    author: a,
                    text,
                    time_label: t,
                    liked: false,
                });
            }
        }
    };

    for b in boxes {
        let txt = b.text.trim();
        let big_gap = last_y >= 0.0 && (b.y - last_y) > 0.085;
        if big_gap {
            flush(&mut posts, &mut cur_author, &mut cur_lines, &mut cur_time);
        }

        if looks_like_moments_time(txt) {
            cur_time = Some(txt.to_string());
            flush(&mut posts, &mut cur_author, &mut cur_lines, &mut cur_time);
        } else if cur_author.is_none() {
            cur_author = Some(txt.to_string());
        } else {
            cur_lines.push(txt.to_string());
        }
        last_y = b.y;
    }
    flush(&mut posts, &mut cur_author, &mut cur_lines, &mut cur_time);
    posts.truncate(limit);
    posts
}

fn classify_conversation_kind(
    title: &str,
    group_member_count: Option<u32>,
    preview: Option<&str>,
) -> PluginConversationKind {
    if matches!(
        title,
        "订阅号消息"
            | "服务通知"
            | "微信团队"
            | "公众号"
            | "Subscription Accounts"
            | "Service Notifications"
    ) {
        return PluginConversationKind::Channel;
    }
    if group_member_count.is_some() || title.contains("群") {
        return PluginConversationKind::Group;
    }
    if let Some(prev) = preview {
        // Group message previews typically show `SenderName: message` or `[N条] SenderName: ...`
        let body = strip_bracket_prefix(prev);
        if let Some((prefix, rest)) = body.split_once(':').or_else(|| body.split_once('：')) {
            let p = prefix.trim();
            if !p.is_empty()
                && p.chars().count() <= 18
                && !p.contains(' ')
                && !rest.trim().is_empty()
                && !matches!(p, "http" | "https" | "[草稿]" | "草稿" | "[有人@我]")
            {
                return PluginConversationKind::Group;
            }
        }
    }
    PluginConversationKind::Direct
}

fn strip_bracket_prefix(s: &str) -> &str {
    let trimmed = s.trim();
    if trimmed.starts_with('[')
        && let Some(end) = trimmed.find(']')
    {
        return trimmed[end + 1..].trim();
    }
    trimmed
}

fn extract_bracket_unread_count(preview: &str) -> Option<u32> {
    let trimmed = preview.trim();
    let rest = trimmed.strip_prefix('[')?;
    let end = rest.find(']')?;
    let inside = &rest[..end];
    let digits: String = inside.chars().take_while(|c| c.is_ascii_digit()).collect();
    if !digits.is_empty() && (inside.contains('条') || inside.to_ascii_lowercase().contains("msg"))
    {
        digits.parse::<u32>().ok()
    } else {
        None
    }
}

fn parse_badge_number(s: &str) -> Option<u32> {
    let trimmed = s.trim().trim_end_matches('+');
    if trimmed.is_empty() || trimmed.len() > 3 || !trimmed.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    trimmed.parse::<u32>().ok().filter(|&n| n > 0)
}

fn looks_like_time_label(s: &str) -> bool {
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
    if stripped_ampm.contains(':') {
        let parts: Vec<&str> = stripped_ampm.split(':').collect();
        if parts.len() == 2
            && !parts[0].is_empty()
            && parts[0].len() <= 2
            && parts[1].len() == 2
            && parts[0].chars().all(|c| c.is_ascii_digit())
            && parts[1].chars().all(|c| c.is_ascii_digit())
        {
            return true;
        }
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
    // Date formats like 2026/12/10 or 12/10 or 26/12/10
    t.contains('/') && t.chars().all(|c| c.is_ascii_digit() || c == '/')
}

/// Strip a trailing OCR-merged timestamp token (e.g. `"Alice 14:20"` or `"研发群 昨天"`)
/// from a sidebar title so display names stay clean without timestamp noise.
fn strip_trailing_time_label(raw: &str) -> (String, Option<String>) {
    let trimmed = raw.trim();
    if let Some((head, tail)) = trimmed.rsplit_once(' ') {
        let h = head.trim();
        let t = tail.trim();
        // Check two-token timestamps first (e.g. "Alice 上午 10:30" or "Alice 10:30 AM").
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

fn looks_like_moments_time(s: &str) -> bool {
    let t = s.trim();
    t.ends_with("分钟前")
        || t.ends_with("小时前")
        || t.ends_with("天前")
        || t == "刚刚"
        || t == "昨天"
        || t.ends_with("mins ago")
        || t.ends_with("hours ago")
}

fn is_centered_timestamp(b: &OcrBox, right_mid_x: f64) -> bool {
    let center = b.x + b.w * 0.5;
    if (center - right_mid_x).abs() > 0.085 || b.w > 0.24 {
        return false;
    }
    let t = b.text.trim();
    looks_like_time_label(t)
        || t.contains("昨天 ")
        || t.contains("星期")
        || (t.contains('月') && t.contains('日'))
        || (t.contains(':') && t.len() <= 20)
}

fn is_chrome_noise(s: &str) -> bool {
    let t = s.trim();
    t.is_empty()
        || matches!(
            t,
            "搜索" | "Search" | "+" | "..." | "···" | "发送" | "Send" | "×" | "—" | "•"
        )
}

fn is_section_header_only(s: &str) -> bool {
    let t = s.trim();
    (t.len() == 1 && (t.as_bytes()[0].is_ascii_uppercase() || t == "#"))
        || matches!(
            t,
            "新的朋友" | "通讯录管理" | "星标朋友" | "企业微信联系人" | "New Friends" | "Contacts"
        )
}

fn median_f64(values: &[f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let mut v = values.to_vec();
    v.sort_by(f64::total_cmp);
    Some(v[v.len() / 2])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_box(text: &str, x: f64, y: f64, w: f64, h: f64, bg: BubbleBg) -> OcrBox {
        OcrBox {
            text: text.into(),
            x,
            y,
            w,
            h,
            confidence: 0.99,
            bg,
            avatar: None,
        }
    }

    #[test]
    fn parses_three_column_wechat_layout_with_groups_unread_and_bubbles() {
        let snapshot = DesktopSnapshot {
            width: 1888,
            height: 1236,
            capture_ms: 12.0,
            ocr_ms: 180.0,
            used_sck: false,
            is_focused: false,
            red_badge_ys: vec![0.170],
            boxes: vec![
                // Search bar
                mk_box("搜索", 0.103, 0.038, 0.025, 0.020, BubbleBg::Neutral),
                // Row 1: Direct friend Alice with unread red dot
                mk_box("Alice", 0.124, 0.164, 0.080, 0.027, BubbleBg::Neutral),
                mk_box(
                    "Are you free?",
                    0.124,
                    0.200,
                    0.110,
                    0.020,
                    BubbleBg::Neutral,
                ),
                mk_box("14:23", 0.276, 0.168, 0.031, 0.014, BubbleBg::Neutral),
                // Row 2: Group chat with [3条] unread prefix
                mk_box("Engineering", 0.125, 0.268, 0.095, 0.027, BubbleBg::Neutral),
                mk_box(
                    "[3条] Bob: Shipped v2!",
                    0.125,
                    0.303,
                    0.154,
                    0.023,
                    BubbleBg::Neutral,
                ),
                mk_box("14:20", 0.276, 0.273, 0.031, 0.014, BubbleBg::Neutral),
                // Right pane header (group with count)
                mk_box(
                    "Engineering (12)",
                    0.334,
                    0.033,
                    0.180,
                    0.024,
                    BubbleBg::Neutral,
                ),
                // Centered timestamp
                mk_box("14:20", 0.638, 0.145, 0.038, 0.020, BubbleBg::Neutral),
                // Group sender label + multi-line incoming message
                mk_box("Bob", 0.391, 0.210, 0.032, 0.020, BubbleBg::Neutral),
                mk_box("Shipped v2!", 0.404, 0.245, 0.150, 0.027, BubbleBg::Neutral),
                mk_box(
                    "Please verify.",
                    0.404,
                    0.275,
                    0.140,
                    0.027,
                    BubbleBg::Neutral,
                ),
                // Outgoing green bubble on right
                mk_box("On it!", 0.840, 0.360, 0.070, 0.027, BubbleBg::Green),
                // Send button in composer
                mk_box("发送", 0.936, 0.933, 0.025, 0.022, BubbleBg::Neutral),
            ],
        };

        let parsed = parse_window_snapshot(&snapshot);
        assert!(!parsed.login_screen_detected);
        assert_eq!(parsed.conversations.len(), 2);

        assert_eq!(parsed.conversations[0].title, "Alice");
        assert_eq!(parsed.conversations[0].kind, PluginConversationKind::Direct);
        assert_eq!(parsed.conversations[0].unread_count, 1);
        assert_eq!(
            parsed.conversations[0].preview.as_deref(),
            Some("Are you free?")
        );

        assert_eq!(parsed.conversations[1].title, "Engineering");
        assert_eq!(parsed.conversations[1].kind, PluginConversationKind::Group);
        assert_eq!(parsed.conversations[1].unread_count, 3);

        assert_eq!(
            parsed.active_chat.header_title.as_deref(),
            Some("Engineering")
        );
        assert_eq!(parsed.active_chat.group_member_count, Some(12));
        assert_eq!(parsed.active_chat.messages.len(), 2);

        assert!(!parsed.active_chat.messages[0].outgoing);
        assert_eq!(
            parsed.active_chat.messages[0].sender.as_deref(),
            Some("Bob")
        );
        assert_eq!(
            parsed.active_chat.messages[0].text,
            "Shipped v2!\nPlease verify."
        );

        assert!(parsed.active_chat.messages[1].outgoing);
        assert_eq!(parsed.active_chat.messages[1].text, "On it!");

        assert_eq!(parsed.contacts.len(), 2);
        assert_eq!(parsed.contacts[0].kind, PluginContactKind::Friend);
        assert_eq!(parsed.contacts[1].kind, PluginContactKind::Group);
    }

    #[test]
    fn detects_login_qr_screen() {
        let snapshot = DesktopSnapshot {
            width: 560,
            height: 760,
            boxes: vec![
                mk_box("扫码登录微信", 0.25, 0.72, 0.50, 0.05, BubbleBg::Neutral),
                mk_box("切换账号", 0.35, 0.85, 0.30, 0.04, BubbleBg::Neutral),
            ],
            ..Default::default()
        };
        let parsed = parse_window_snapshot(&snapshot);
        assert!(parsed.login_screen_detected);
        assert!(parsed.conversations.is_empty());
    }

    #[test]
    fn parses_moments_feed_in_memory() {
        let snapshot = DesktopSnapshot {
            width: 1100,
            height: 1500,
            boxes: vec![
                mk_box("Alice", 0.20, 0.15, 0.12, 0.025, BubbleBg::Neutral),
                mk_box(
                    "Great sunrise today!",
                    0.20,
                    0.19,
                    0.40,
                    0.025,
                    BubbleBg::Neutral,
                ),
                mk_box("5分钟前", 0.20, 0.24, 0.10, 0.02, BubbleBg::Neutral),
                mk_box("Bob", 0.20, 0.40, 0.10, 0.025, BubbleBg::Neutral),
                mk_box(
                    "Building emo v2",
                    0.20,
                    0.44,
                    0.35,
                    0.025,
                    BubbleBg::Neutral,
                ),
                mk_box("1小时前", 0.20, 0.49, 0.10, 0.02, BubbleBg::Neutral),
            ],
            ..Default::default()
        };
        let posts = parse_moments_feed(&snapshot, 10);
        assert_eq!(posts.len(), 2);
        assert_eq!(posts[0].author, "Alice");
        assert_eq!(posts[0].text, "Great sunrise today!");
        assert_eq!(posts[1].author, "Bob");
    }

    #[test]
    fn propagates_valid_avatars_and_strips_inline_timestamp_noise() {
        let valid_avatar = "data:image/jpeg;base64,/9j/4AAQSkZJRgABAQAAAQABAAD/AAAA".to_owned();
        let mut title_box = mk_box("Alice 14:20", 0.124, 0.120, 0.15, 0.024, BubbleBg::Neutral);
        title_box.avatar = Some(valid_avatar.clone());

        let mut bad_avatar_box =
            mk_box("研发群 昨天", 0.124, 0.230, 0.15, 0.024, BubbleBg::Neutral);
        bad_avatar_box.avatar = Some("https://evil.example/a.jpg".into());

        let snapshot = DesktopSnapshot {
            width: 1888,
            height: 1236,
            boxes: vec![
                title_box,
                mk_box("Hello!", 0.124, 0.154, 0.12, 0.020, BubbleBg::Neutral),
                bad_avatar_box,
                mk_box("Bob: ship it", 0.124, 0.264, 0.12, 0.020, BubbleBg::Neutral),
            ],
            ..Default::default()
        };

        let parsed = parse_window_snapshot(&snapshot);
        assert_eq!(parsed.conversations.len(), 2);
        assert_eq!(parsed.conversations[0].title, "Alice");
        assert_eq!(parsed.conversations[0].time_label.as_deref(), Some("14:20"));
        assert_eq!(
            parsed.conversations[0].avatar.as_deref(),
            Some(valid_avatar.as_str())
        );
        assert_eq!(parsed.conversations[1].title, "研发群");
        assert_eq!(parsed.conversations[1].time_label.as_deref(), Some("昨天"));
        assert_eq!(parsed.conversations[1].avatar, None);
        assert_eq!(
            parsed.contacts[0].avatar.as_deref(),
            Some(valid_avatar.as_str())
        );
    }
}
