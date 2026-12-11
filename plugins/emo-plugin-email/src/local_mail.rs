//! Zero-perception local email client reuse (macOS Mail.app, authenticated
//! `lark-cli mail` for Feishu Mail, and Microsoft Outlook desktop).
//!
//! Strictly in-memory with bounded timeouts, zero focus stealing (NEVER calls
//! `activate`), and zero password prompts. Never writes message bodies to disk
//! or logs.

use std::collections::HashMap;
#[cfg(unix)]
use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use emo_proto::{
    Envelope, MessageKind, MessageView, PluginContact, PluginContactKind, PluginConversation,
    PluginConversationKind,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::process::Command;
use tokio::sync::Mutex;
use zeroize::Zeroizing;

use crate::contacts_avatar::ContactsAvatarCache;
use crate::discovery::is_valid_email_address;
use crate::mime::{
    clean_email_body, decode_html_entities, decode_rfc2047_header, parse_sender_display_and_email,
    strip_invisible_email_chars,
};
use crate::protocol::{CHANNEL_ID, hash_sender, hash_value, now_unix_ms};

const CMD_TIMEOUT: Duration = Duration::from_secs(8);
const READ_TIMEOUT: Duration = Duration::from_secs(12);
const CACHE_TTL_MS: i64 = 30_000;
const MAX_CACHED_THREADS: usize = 32;
#[cfg(target_os = "macos")]
const MAX_BATCH_APPLE_MAIL_BODIES: usize = 8;
const FIELD_SEP: char = '\x1f';
const RECORD_SEP: char = '\x1e';

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalMailKind {
    AppleMail,
    LarkCliMail,
    MicrosoftOutlook,
}

impl LocalMailKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AppleMail => "local_mail",
            Self::LarkCliMail => "lark_mail",
            Self::MicrosoftOutlook => "outlook",
        }
    }

    pub const fn display_name(self) -> &'static str {
        match self {
            Self::AppleMail => "Apple Mail.app",
            Self::LarkCliMail => "Feishu Mail (lark-cli)",
            Self::MicrosoftOutlook => "Microsoft Outlook",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalMailDetection {
    pub kind: Option<LocalMailKind>,
    pub accounts: Vec<String>,
    pub detail: String,
}

/// Auto-detects already-configured local mail clients in priority order:
/// 1. Configured macOS Apple `Mail.app`
/// 2. Authenticated `lark-cli mail` (Feishu Mail)
/// 3. Configured Microsoft `Outlook.app` desktop
///
/// When `probe_override` is `Some(...)`, skips host OS probes for hermetic tests.
pub async fn detect_local_mail(
    probe_override: Option<Option<LocalMailKind>>,
) -> LocalMailDetection {
    if let Some(over) = probe_override {
        return match over {
            Some(kind) => LocalMailDetection {
                kind: Some(kind),
                accounts: vec!["local@account".to_owned()],
                detail: format!("detected {} (override)", kind.display_name()),
            },
            None => LocalMailDetection {
                kind: None,
                accounts: Vec::new(),
                detail: "no local mail client detected (override)".to_owned(),
            },
        };
    }

    #[cfg(target_os = "macos")]
    {
        if let Some(accounts) = probe_apple_mail_accounts().await
            && !accounts.is_empty()
        {
            return LocalMailDetection {
                kind: Some(LocalMailKind::AppleMail),
                accounts,
                detail: "detected configured macOS Mail.app account(s)".to_owned(),
            };
        }
    }

    if probe_lark_cli_mail().await {
        return LocalMailDetection {
            kind: Some(LocalMailKind::LarkCliMail),
            accounts: vec!["feishu-mail".to_owned()],
            detail: "detected authenticated lark-cli mail".to_owned(),
        };
    }

    #[cfg(target_os = "macos")]
    {
        if let Some(accounts) = probe_outlook_accounts().await
            && !accounts.is_empty()
        {
            return LocalMailDetection {
                kind: Some(LocalMailKind::MicrosoftOutlook),
                accounts,
                detail: "detected configured Microsoft Outlook account(s)".to_owned(),
            };
        }
    }

    LocalMailDetection {
        kind: None,
        accounts: Vec::new(),
        detail: "no configured local mail client detected".to_owned(),
    }
}

pub const ENV_AUTO_LAUNCH: &str = "EMO_EMAIL_AUTO_LAUNCH";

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
    ExactMessage,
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
pub struct MailLocateHint {
    pub native_id: Option<String>,
    pub rfc_message_id: Option<String>,
    pub subject: Option<String>,
    pub sender_email: Option<String>,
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

/// Normalize an RFC-822 Message-ID or `message://` URI to the bare `<id@host>` form.
pub fn normalize_rfc_message_id(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let stripped = trimmed
        .strip_prefix("message://")
        .unwrap_or(trimmed)
        .replace("%3C", "<")
        .replace("%3c", "<")
        .replace("%3E", ">")
        .replace("%3e", ">")
        .replace("%40", "@");
    let inner = stripped.trim().trim_matches(['<', '>']).trim();
    if inner.contains('@')
        && inner.len() >= 3
        && inner.len() <= 256
        && !inner.chars().any(char::is_whitespace)
    {
        Some(inner.to_owned())
    } else {
        None
    }
}

/// Build an Apple Mail `message://` deep-link URL for an RFC-822 Message-ID.
pub fn build_apple_mail_message_url(rfc_id: &str) -> Option<String> {
    let bare = normalize_rfc_message_id(rfc_id)?;
    Some(format!("message://%3C{bare}%3E"))
}

/// Parse delimiter-encoded result from `build_apple_mail_locate_message_script`:
/// `"exact_message|l,t,r,b"` or `"window_fallback|l,t,r,b"`.
pub fn parse_apple_mail_locate_result(raw: &str) -> Option<(LocatePrecision, ScreenRect)> {
    let trimmed = raw.trim();
    let (kind, bounds_str) = trimmed.split_once('|')?;
    let rect = parse_applescript_bounds(bounds_str)?;
    let precision = match kind.trim() {
        "exact_message" => LocatePrecision::ExactMessage,
        "window_fallback" => LocatePrecision::WindowFallback,
        _ => return None,
    };
    Some((precision, rect))
}

/// Parse AppleScript `bounds of window` (`left, top, right, bottom`) into `ScreenRect`.
pub fn parse_applescript_bounds(raw: &str) -> Option<ScreenRect> {
    let parts: Vec<f64> = raw
        .split(',')
        .map(|s| s.trim().parse::<f64>().ok())
        .collect::<Option<Vec<f64>>>()?;
    if parts.len() != 4 {
        return None;
    }
    let (left, top, right, bottom) = (parts[0], parts[1], parts[2], parts[3]);
    let width = right - left;
    let height = bottom - top;
    if width <= 0.0 || height <= 0.0 {
        return None;
    }
    Some(ScreenRect {
        x: left.round(),
        y: top.round(),
        width: width.round().max(16.0),
        height: height.round().max(16.0),
    })
}

/// Build the strictly NON-ACTIVATING AppleScript used to query `Mail.app` front window bounds.
#[cfg(any(target_os = "macos", test))]
pub fn build_apple_mail_window_bounds_script() -> &'static str {
    r#"tell application "Mail"
    if (count of windows) = 0 then return ""
    set b to bounds of front window
    return ((item 1 of b) as text) & "," & ((item 2 of b) as text) & "," & ((item 3 of b) as text) & "," & ((item 4 of b) as text)
end tell"#
}

#[cfg(target_os = "macos")]
async fn query_mail_app_window_bounds(app_name: &str) -> Option<ScreenRect> {
    let script = if app_name == "Mail" {
        build_apple_mail_window_bounds_script().to_owned()
    } else {
        format!(
            r#"tell application "{app_name}"
    if (count of windows) = 0 then return ""
    set b to bounds of front window
    return ((item 1 of b) as text) & "," & ((item 2 of b) as text) & "," & ((item 3 of b) as text) & "," & ((item 4 of b) as text)
end tell"#
        )
    };
    let out = tokio::time::timeout(
        CMD_TIMEOUT,
        Command::new("osascript")
            .args(["-e", &script])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    if !out.status.success() {
        return None;
    }
    let raw = String::from_utf8_lossy(&out.stdout);
    parse_applescript_bounds(&raw)
}

/// Explicitly bring Mail.app (or configured desktop mail app) forward ONLY during
/// user-initiated `locate_target`, then query its window bounds via the non-activating query.
#[cfg(target_os = "macos")]
async fn activate_mail_app_for_locate(app_name: &str) -> Result<ScreenRect, String> {
    if !is_macos_process_running(app_name).await && !is_macos_app_installed(app_name) {
        return Err(format!("{app_name}.app is not running or installed"));
    }

    // Explicitly bring the app forward ONLY on user-initiated `locate_target`.
    let _ = tokio::time::timeout(
        CMD_TIMEOUT,
        Command::new("open")
            .args(["-a", app_name])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status(),
    )
    .await;

    let activate_script = format!(r#"tell application "{app_name}" to activate"#);
    let _ = tokio::time::timeout(
        CMD_TIMEOUT,
        Command::new("osascript")
            .args(["-e", &activate_script])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status(),
    )
    .await;

    let deadline = tokio::time::Instant::now() + Duration::from_millis(2500);
    loop {
        if let Some(rect) = query_mail_app_window_bounds(app_name).await {
            return Ok(rect);
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!("{app_name} main window not found"));
        }
        tokio::time::sleep(Duration::from_millis(120)).await;
    }
}

/// Build the AppleScript used ONLY on explicit user-initiated `locate_target` to select and
/// open an exact email message in Apple `Mail.app` by numeric ID, RFC-822 Message-ID, subject,
/// or sender, then return `"exact_message|l,t,r,b"` or `"window_fallback|l,t,r,b"`.
#[cfg(any(target_os = "macos", test))]
pub fn build_apple_mail_locate_message_script() -> &'static str {
    r#"on run argv
    set targetNativeId to ""
    set targetRfcId to ""
    set targetSubj to ""
    set targetSender to ""
    if (count of argv) >= 1 then set targetNativeId to item 1 of argv
    if (count of argv) >= 2 then set targetRfcId to item 2 of argv
    if (count of argv) >= 3 then set targetSubj to item 3 of argv
    if (count of argv) >= 4 then set targetSender to item 4 of argv

    tell application "Mail"
        set foundMsg to missing value

        if targetNativeId is not "" then
            try
                set nid to targetNativeId as integer
                set hits to (messages of inbox whose id is nid)
                if (count of hits) > 0 then set foundMsg to item 1 of hits
            end try
            if foundMsg is missing value then
                try
                    set nid to targetNativeId as integer
                    set hits to (messages of sent mailbox whose id is nid)
                    if (count of hits) > 0 then set foundMsg to item 1 of hits
                end try
            end if
        end if

        if foundMsg is missing value and targetRfcId is not "" then
            try
                set hits to (messages of inbox whose message id is targetRfcId)
                if (count of hits) > 0 then set foundMsg to item 1 of hits
            end try
            if foundMsg is missing value then
                try
                    set hits to (messages of sent mailbox whose message id is targetRfcId)
                    if (count of hits) > 0 then set foundMsg to item 1 of hits
                end try
            end if
        end if

        if foundMsg is missing value and (targetSubj is not "" or targetSender is not "") then
            set foundMsg to my findInMailbox(inbox, targetSubj, targetSender, 60)
        end if
        if foundMsg is missing value and (targetSubj is not "" or targetSender is not "") then
            try
                set foundMsg to my findInMailbox(sent mailbox, targetSubj, targetSender, 30)
            end try
        end if

        activate

        if foundMsg is not missing value then
            try
                if (count of message viewers) > 0 then
                    set mv to front message viewer
                    set selected mailboxes of mv to {mailbox of foundMsg}
                    set selected messages of mv to {foundMsg}
                end if
            end try
            try
                open foundMsg
            end try
            delay 0.25
            if (count of windows) > 0 then
                set b to bounds of front window
                return "exact_message|" & ((item 1 of b) as text) & "," & ((item 2 of b) as text) & "," & ((item 3 of b) as text) & "," & ((item 4 of b) as text)
            end if
        end if

        delay 0.15
        if (count of windows) > 0 then
            set b to bounds of front window
            return "window_fallback|" & ((item 1 of b) as text) & "," & ((item 2 of b) as text) & "," & ((item 3 of b) as text) & "," & ((item 4 of b) as text)
        end if
        return ""
    end tell
end run

on findInMailbox(mb, subjNeedle, senderNeedle, maxScan)
    tell application "Mail"
        set totalCnt to count of messages of mb
        if totalCnt = 0 then return missing value
        set n to maxScan
        if totalCnt < n then set n to totalCnt
        set subjList to subject of messages 1 thru n of mb
        set sndrList to sender of messages 1 thru n of mb
        if subjNeedle is not "" then
            repeat with i from 1 to n
                set s to ""
                try
                    set s to (item i of subjList) as text
                end try
                if s contains subjNeedle then
                    return message i of mb
                end if
            end repeat
        end if
        if senderNeedle is not "" then
            repeat with i from 1 to n
                set snd to ""
                try
                    set snd to (item i of sndrList) as text
                end try
                if snd contains senderNeedle then
                    return message i of mb
                end if
            end repeat
        end if
    end tell
    return missing value
end findInMailbox"#
}

#[cfg(target_os = "macos")]
async fn locate_apple_mail_message(
    hint: &MailLocateHint,
) -> Result<(LocatePrecision, ScreenRect), String> {
    if !is_macos_process_running("Mail").await && !is_macos_app_installed("Mail") {
        return Err("Mail.app is not running or installed".into());
    }

    let native_id = hint.native_id.as_deref().unwrap_or("");
    let rfc_id = hint.rfc_message_id.as_deref().unwrap_or("");
    let subject = hint.subject.as_deref().unwrap_or("");
    let sender = hint.sender_email.as_deref().unwrap_or("");

    let out = tokio::time::timeout(
        READ_TIMEOUT,
        Command::new("osascript")
            .arg("-e")
            .arg(build_apple_mail_locate_message_script())
            .arg("--")
            .arg(native_id)
            .arg(rfc_id)
            .arg(subject)
            .arg(sender)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output(),
    )
    .await
    .map_err(|_| "Mail.app locate AppleScript timed out".to_owned())?
    .map_err(|e| format!("failed to spawn osascript for Mail.app locate: {e}"))?;

    if out.status.success() {
        let raw = String::from_utf8_lossy(&out.stdout);
        if let Some((precision, rect)) = parse_apple_mail_locate_result(&raw) {
            if precision == LocatePrecision::ExactMessage {
                return Ok((precision, rect));
            }
            // If AppleScript fell back to main window AND we have an RFC-822 Message-ID,
            // try opening the native `message://` URL directly as a second precision path.
            if let Some(url) = build_apple_mail_message_url(rfc_id) {
                let opened = tokio::time::timeout(
                    CMD_TIMEOUT,
                    Command::new("open")
                        .arg(&url)
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status(),
                )
                .await;
                if matches!(opened, Ok(Ok(s)) if s.success()) {
                    tokio::time::sleep(Duration::from_millis(260)).await;
                    if let Some(msg_rect) = query_mail_app_window_bounds("Mail").await {
                        return Ok((LocatePrecision::ExactMessage, msg_rect));
                    }
                }
            }
            return Ok((precision, rect));
        }
    }

    // Fallback: activate Mail.app and query front window bounds.
    let rect = activate_mail_app_for_locate("Mail").await?;
    Ok((LocatePrecision::WindowFallback, rect))
}

/// Locate the Mail target, explicitly selecting/opening the exact message in Apple Mail.app
/// when possible and falling back honestly to the Mail main window.
pub async fn locate_mail_target(
    kind: LocalMailKind,
    params: &Value,
    offline_mock: bool,
) -> Result<Value, String> {
    locate_mail_target_with_hint(kind, params, MailLocateHint::default(), offline_mock).await
}

/// Locate the Mail target using optional resolved thread/message hints from `LocalMailAdapter`.
pub async fn locate_mail_target_with_hint(
    kind: LocalMailKind,
    params: &Value,
    mut hint: MailLocateHint,
    offline_mock: bool,
) -> Result<Value, String> {
    let (target_kind, target_id, display_name) = parse_locate_params(params)?;
    let default_app = match kind {
        LocalMailKind::AppleMail | LocalMailKind::LarkCliMail => "Mail",
        LocalMailKind::MicrosoftOutlook => "Microsoft Outlook",
    };

    if hint.rfc_message_id.is_none() {
        hint.rfc_message_id = params
            .get("message_id")
            .and_then(Value::as_str)
            .and_then(normalize_rfc_message_id)
            .or_else(|| target_id.as_deref().and_then(normalize_rfc_message_id));
    }
    if hint.native_id.is_none()
        && let Some(ref tid) = target_id
        && tid.chars().all(|c| c.is_ascii_digit())
    {
        hint.native_id = Some(tid.clone());
    }
    if hint.sender_email.is_none()
        && let Some(ref tid) = target_id
    {
        let clean = tid.strip_prefix("mailto:").unwrap_or(tid).trim();
        if is_valid_email_address(&clean.to_ascii_lowercase()) {
            hint.sender_email = Some(clean.to_ascii_lowercase());
        }
    }
    if hint.subject.is_none() {
        hint.subject = params
            .get("subject")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(normalize_mail_subject)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                display_name
                    .as_deref()
                    .filter(|n| !is_valid_email_address(&n.to_ascii_lowercase()))
                    .map(normalize_mail_subject)
                    .filter(|s| !s.is_empty())
            });
    }

    if offline_mock || params.get("mock_window").is_some() {
        let app_name = params
            .get("mock_app")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(default_app)
            .to_owned();
        let rect = ScreenRect {
            x: params
                .pointer("/mock_window/x")
                .and_then(Value::as_f64)
                .unwrap_or(140.0)
                .round(),
            y: params
                .pointer("/mock_window/y")
                .and_then(Value::as_f64)
                .unwrap_or(72.0)
                .round(),
            width: params
                .pointer("/mock_window/width")
                .and_then(Value::as_f64)
                .unwrap_or(1180.0)
                .round()
                .max(16.0),
            height: params
                .pointer("/mock_window/height")
                .and_then(Value::as_f64)
                .unwrap_or(780.0)
                .round()
                .max(16.0),
        };
        let force_fallback = params
            .get("mock_not_found")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let has_message_key = hint.native_id.is_some()
            || hint.rfc_message_id.is_some()
            || hint.subject.is_some()
            || hint.sender_email.is_some();
        let outcome = if !force_fallback && has_message_key && app_name == "Mail" {
            LocateTargetOutcome {
                located: true,
                precision: LocatePrecision::ExactMessage,
                app: app_name,
                rect,
                detail: Some("selected and opened exact email message in Apple Mail.app".into()),
                hint: None,
            }
        } else {
            LocateTargetOutcome {
                located: true,
                precision: LocatePrecision::WindowFallback,
                app: app_name,
                rect,
                detail: Some("fell back to Mail desktop main window bounds".into()),
                hint: Some("未在 Mail.app 中匹配到精确邮件，已定位至主窗口".into()),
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
        let (precision, rect) = if default_app == "Mail" {
            locate_apple_mail_message(&hint).await?
        } else {
            let rect = activate_mail_app_for_locate(default_app).await?;
            (LocatePrecision::WindowFallback, rect)
        };
        let (detail, user_hint) = match precision {
            LocatePrecision::ExactMessage => (
                Some(format!(
                    "selected and opened exact email message in {default_app}"
                )),
                None,
            ),
            LocatePrecision::WindowFallback => (
                Some(format!(
                    "exact email message not matched; fell back to {default_app} main window bounds"
                )),
                Some("未在 Mail.app 中匹配到精确邮件，已定位至 Mail 主窗口".into()),
            ),
        };
        let outcome = LocateTargetOutcome {
            located: true,
            precision,
            app: default_app.to_owned(),
            rect,
            detail,
            hint: user_hint,
        };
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
        let _ = (target_kind, default_app, hint);
        Err(format!(
            "locate_target for Mail desktop is not supported on {}",
            std::env::consts::OS
        ))
    }
}

/// Returns exact macOS `open` arguments for silent background launch (`open -g -a`).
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
    std::path::Path::new("/System/Applications")
        .join(&bundle)
        .exists()
        || std::path::Path::new("/Applications").join(&bundle).exists()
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
        tokio::time::timeout(CMD_TIMEOUT, fut).await,
        Ok(Ok(st)) if st.success()
    ) {
        return false;
    }
    tokio::time::sleep(Duration::from_millis(600)).await;
    true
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
async fn ensure_apple_mail_running() -> bool {
    if is_macos_process_running("Mail").await {
        return true;
    }
    auto_launch_enabled(None)
        && is_macos_app_installed("Mail")
        && silent_background_launch("Mail").await
}

#[cfg(target_os = "macos")]
async fn probe_apple_mail_accounts() -> Option<Vec<String>> {
    if !ensure_apple_mail_running().await {
        return None;
    }
    // Non-activating JXA probe: reads account email addresses without opening windows or touching mailboxes.
    let script = concat!(
        "var m = Application('Mail');",
        "var out = [];",
        "var n = m.accounts.length;",
        "for (var i = 0; i < n; i++) {",
        "  try {",
        "    var addrs = m.accounts[i].emailAddresses();",
        "    for (var j = 0; j < addrs.length; j++) { if (addrs[j]) out.push(String(addrs[j])); }",
        "  } catch(e) {}",
        "}",
        "JSON.stringify(out);"
    );
    let out = tokio::time::timeout(
        CMD_TIMEOUT,
        Command::new("osascript")
            .args(["-l", "JavaScript", "-e", script])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    if !out.status.success() {
        return None;
    }
    serde_json::from_slice::<Vec<String>>(&out.stdout).ok()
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

async fn probe_lark_cli_mail() -> bool {
    let path_env = augmented_path();
    let bin = resolve_lark_cli(&path_env);
    let fut = Command::new(&bin)
        .args([
            "mail", "+triage", "--as", "user", "--max", "1", "--format", "json",
        ])
        .env("PATH", &path_env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output();
    match tokio::time::timeout(CMD_TIMEOUT, fut).await {
        Ok(Ok(out)) if out.status.success() => serde_json::from_slice::<Value>(&out.stdout)
            .ok()
            .and_then(|v| v.get("ok").and_then(Value::as_bool))
            .unwrap_or(true),
        _ => false,
    }
}

#[cfg(target_os = "macos")]
async fn probe_outlook_accounts() -> Option<Vec<String>> {
    if !is_macos_process_running("Microsoft Outlook").await
        && !(auto_launch_enabled(None)
            && is_macos_app_installed("Microsoft Outlook")
            && silent_background_launch("Microsoft Outlook").await)
    {
        return None;
    }
    let script = "var o = Application('Microsoft Outlook'); JSON.stringify(o.exchangeAccounts().map(function(a){ return a.emailAddress(); }));";
    let out = tokio::time::timeout(
        CMD_TIMEOUT,
        Command::new("osascript")
            .args(["-l", "JavaScript", "-e", script])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    if !out.status.success() {
        return None;
    }
    serde_json::from_slice::<Vec<String>>(&out.stdout).ok()
}

/// Raw message header record extracted strictly into RAM from Mail.app / lark-cli mail.
#[derive(Clone)]
pub struct LocalMailHeader {
    pub native_id: String,
    pub subject: Zeroizing<String>,
    pub sender_raw: Zeroizing<String>,
    pub sender_name: String,
    pub sender_email: Option<String>,
    pub is_read: bool,
    pub timestamp_ms: i64,
    pub mailbox: String,
}

#[derive(Clone)]
struct LocalThreadMeta {
    conversation_id: String,
    subject: Zeroizing<String>,
    reply_address: Option<Zeroizing<String>>,
    native_ids: Vec<String>,
    unread_count: u32,
    last_activity_ms: i64,
}

/// Parse an RFC 5322 `From:` / Mail.app `sender` header such as
/// `"Alice Smith <alice@example.com>"`, `"\"Zhang, San\" <zs@corp.cn>"`,
/// `"=?UTF-8?B?5byg5LiJ?= <zs@corp.cn>"`, or `"bob@example.com"` into
/// `(clean_display_name, Option<lowercase_email>)`.
pub fn parse_sender_header(raw: &str) -> (String, Option<String>) {
    parse_sender_display_and_email(raw)
}

/// Decode RFC 2047, strip invisible chars / HTML entities, and strip common
/// reply/forward prefixes for thread grouping in memory.
pub fn normalize_mail_subject(raw: &str) -> String {
    let decoded = decode_html_entities(&decode_rfc2047_header(raw));
    let cleaned = strip_invisible_email_chars(&decoded);
    let mut s = cleaned.trim();
    loop {
        let lower = s.to_ascii_lowercase();
        let next = if lower.starts_with("re:") {
            Some(s[3..].trim_start())
        } else if lower.starts_with("fwd:") {
            Some(s[4..].trim_start())
        } else if lower.starts_with("fw:") {
            Some(s[3..].trim_start())
        } else if let Some(rest) = s.strip_prefix("回复:").or_else(|| s.strip_prefix("回复："))
        {
            Some(rest.trim_start())
        } else {
            s.strip_prefix("转发:")
                .or_else(|| s.strip_prefix("转发："))
                .map(str::trim_start)
        };
        match next {
            Some(n) if n.len() < s.len() => s = n,
            _ => break,
        }
    }
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Convert civil date `(year, month 1..=12, day 1..=31)` + `secs_since_midnight` to Unix ms.
/// Uses Howard Hinnant's civil-from-days algorithm (locale-independent, no extra crates).
pub fn ymd_secs_to_unix_ms(year: i64, month: u32, day: u32, secs_since_midnight: i64) -> i64 {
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
    let days_since_epoch = era * 146_097 + doe as i64 - 719_468;
    let secs = days_since_epoch
        .saturating_mul(86_400)
        .saturating_add(secs_since_midnight.clamp(0, 86_399));
    secs.saturating_mul(1_000)
}

/// Parse delimiter-encoded records emitted by our non-activating Mail.app AppleScript:
/// Each record is `id \x1f subject \x1f sender \x1f read_bool \x1f year-month-day-secs`
/// separated by `\x1e`.
pub fn parse_apple_mail_headers(raw: &str, mailbox: &str) -> Vec<LocalMailHeader> {
    let mut out = Vec::new();
    for rec in raw.split(RECORD_SEP) {
        let trimmed = rec.trim();
        if trimmed.is_empty() {
            continue;
        }
        let parts: Vec<&str> = trimmed.split(FIELD_SEP).collect();
        if parts.len() < 5 {
            continue;
        }
        let id = parts[0].trim();
        if id.is_empty() || !id.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let subject = parts[1].trim();
        let sender_raw = parts[2].trim();
        let is_read = parts[3].trim().eq_ignore_ascii_case("true");
        let ts_ms = parse_applescript_ymds(parts[4].trim()).unwrap_or_else(now_unix_ms);
        let (sender_name, sender_email) = parse_sender_header(sender_raw);
        out.push(LocalMailHeader {
            native_id: id.to_owned(),
            subject: Zeroizing::new(subject.to_owned()),
            sender_raw: Zeroizing::new(sender_raw.to_owned()),
            sender_name,
            sender_email,
            is_read,
            timestamp_ms: ts_ms,
            mailbox: mailbox.to_owned(),
        });
    }
    out
}

fn parse_applescript_ymds(raw: &str) -> Option<i64> {
    let mut it = raw.split('-');
    let y: i64 = it.next()?.trim().parse().ok()?;
    let m: u32 = it.next()?.trim().parse().ok()?;
    let d: u32 = it.next()?.trim().parse().ok()?;
    let s: i64 = it.next()?.trim().parse().ok()?;
    Some(ymd_secs_to_unix_ms(y, m, d, s))
}

/// Parse `lark-cli mail +triage --as user --json` output into `LocalMailHeader` entries.
pub fn parse_lark_mail_triage(val: &Value) -> Vec<LocalMailHeader> {
    let items = val
        .pointer("/data/items")
        .or_else(|| val.pointer("/data/messages"))
        .or_else(|| val.get("items"))
        .or_else(|| val.get("messages"))
        .and_then(Value::as_array);
    let Some(items) = items else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in items {
        let native_id = item
            .get("message_id")
            .or_else(|| item.get("thread_id"))
            .or_else(|| item.get("id"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if native_id.is_empty() {
            continue;
        }
        let subject = item
            .get("subject")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let sender_raw = item
            .get("from")
            .and_then(|f| {
                f.as_str().map(str::to_owned).or_else(|| {
                    let addr = f.get("mail_address").and_then(Value::as_str).unwrap_or("");
                    let name = f.get("name").and_then(Value::as_str).unwrap_or("");
                    if !name.is_empty() && !addr.is_empty() {
                        Some(format!("{name} <{addr}>"))
                    } else if !addr.is_empty() {
                        Some(addr.to_owned())
                    } else {
                        None
                    }
                })
            })
            .unwrap_or_default();
        let (sender_name, sender_email) = parse_sender_header(&sender_raw);
        let is_read = item
            .get("is_read")
            .or_else(|| item.get("read"))
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let ts_ms = item
            .get("internal_date")
            .or_else(|| item.get("timestamp_ms"))
            .and_then(Value::as_i64)
            .unwrap_or_else(now_unix_ms);
        out.push(LocalMailHeader {
            native_id: native_id.to_owned(),
            subject: Zeroizing::new(subject.to_owned()),
            sender_raw: Zeroizing::new(sender_raw),
            sender_name,
            sender_email,
            is_read,
            timestamp_ms: ts_ms,
            mailbox: "INBOX".to_owned(),
        });
    }
    out
}

/// Build the non-activating AppleScript used to fetch recent inbox message headers from `Mail.app`.
/// Uses bulk property queries (`id of messages 1 thru n of inbox`) for speed and passes `limit` via `argv`.
#[cfg(any(target_os = "macos", test))]
pub fn build_apple_mail_inbox_script() -> &'static str {
    r#"on run argv
    set maxCount to 20
    if (count of argv) >= 1 then
        try
            set maxCount to (item 1 of argv) as integer
        end try
    end if
    if maxCount < 1 then set maxCount to 1
    if maxCount > 40 then set maxCount to 40
    set fSep to character id 31
    set rSep to character id 30
    tell application "Mail"
        set totalCnt to count of messages of inbox
        if totalCnt = 0 then return ""
        set n to maxCount
        if totalCnt < n then set n to totalCnt
        set idList to id of messages 1 thru n of inbox
        set subjList to subject of messages 1 thru n of inbox
        set sndrList to sender of messages 1 thru n of inbox
        set readList to read status of messages 1 thru n of inbox
        set dateList to date received of messages 1 thru n of inbox
    end tell
    set outList to {}
    repeat with i from 1 to n
        set msgId to (item i of idList) as text
        set subj to ""
        try
            set subj to (item i of subjList) as text
        end try
        set sndr to ""
        try
            set sndr to (item i of sndrList) as text
        end try
        set isReadText to (item i of readList) as text
        set d to item i of dateList
        set y to (year of d) as integer
        set mo to (month of d) as integer
        set dy to (day of d) as integer
        set tm to (time of d) as integer
        set dtStr to (y as text) & "-" & (mo as text) & "-" & (dy as text) & "-" & (tm as text)
        set cleanSubj to my sanitizeField(subj)
        set cleanSndr to my sanitizeField(sndr)
        set end of outList to msgId & fSep & cleanSubj & fSep & cleanSndr & fSep & isReadText & fSep & dtStr
    end repeat
    set AppleScript's text item delimiters to rSep
    set joined to outList as text
    set AppleScript's text item delimiters to ""
    return joined
end run

on sanitizeField(txt)
    set s to txt as text
    set badChars to {character id 30, character id 31, return, linefeed}
    repeat with ch in badChars
        set AppleScript's text item delimiters to (contents of ch)
        set parts to text items of s
        set AppleScript's text item delimiters to " "
        set s to parts as text
    end repeat
    set AppleScript's text item delimiters to ""
    return s
end sanitizeField"#
}

/// Build the non-activating AppleScript used to fetch multiple messages' bodies in ONE
/// bounded invocation (passing numeric Mail.app IDs via `argv`, separated by `\x1e`).
#[cfg(any(target_os = "macos", test))]
pub fn build_apple_mail_fetch_bodies_script() -> &'static str {
    r#"on run argv
    if (count of argv) < 1 then return ""
    set fSep to character id 31
    set rSep to character id 30
    set outList to {}
    tell application "Mail"
        repeat with argId in argv
            try
                set targetId to (contents of argId) as integer
                set matchedMsgs to (messages of inbox whose id is targetId)
                if (count of matchedMsgs) > 0 then
                    set m to item 1 of matchedMsgs
                    set msgId to (id of m) as text
                    set subj to ""
                    try
                        set subj to (subject of m) as text
                    end try
                    set sndr to ""
                    try
                        set sndr to (sender of m) as text
                    end try
                    set rfcId to ""
                    try
                        set rfcId to (message id of m) as text
                    end try
                    set d to date received of m
                    set y to (year of d) as integer
                    set mo to (month of d) as integer
                    set dy to (day of d) as integer
                    set tm to (time of d) as integer
                    set dtStr to (y as text) & "-" & (mo as text) & "-" & (dy as text) & "-" & (tm as text)
                    set bodyTxt to ""
                    try
                        set bodyTxt to (content of m) as text
                    end try
                    set cleanBody to my stripRecordSep(bodyTxt)
                    set end of outList to msgId & fSep & rfcId & fSep & sndr & fSep & dtStr & fSep & subj & fSep & cleanBody
                end if
            end try
        end repeat
    end tell
    set AppleScript's text item delimiters to rSep
    set joined to outList as text
    set AppleScript's text item delimiters to ""
    return joined
end run

on stripRecordSep(txt)
    set s to txt as text
    set AppleScript's text item delimiters to (character id 30)
    set parts to text items of s
    set AppleScript's text item delimiters to " "
    set s to parts as text
    set AppleScript's text item delimiters to ""
    return s
end stripRecordSep"#
}

/// Build the non-activating AppleScript used to fetch a single message's body & metadata by numeric Mail.app `id`.
#[cfg(any(target_os = "macos", test))]
pub fn build_apple_mail_fetch_body_script() -> &'static str {
    r#"on run argv
    if (count of argv) < 1 then return ""
    set targetId to (item 1 of argv) as integer
    set fSep to character id 31
    tell application "Mail"
        set matchedMsgs to (messages of inbox whose id is targetId)
        if (count of matchedMsgs) = 0 then return ""
        set m to item 1 of matchedMsgs
        set msgId to (id of m) as text
        set subj to ""
        try
            set subj to (subject of m) as text
        end try
        set sndr to ""
        try
            set sndr to (sender of m) as text
        end try
        set rfcId to ""
        try
            set rfcId to (message id of m) as text
        end try
        set d to date received of m
        set y to (year of d) as integer
        set mo to (month of d) as integer
        set dy to (day of d) as integer
        set tm to (time of d) as integer
        set dtStr to (y as text) & "-" & (mo as text) & "-" & (dy as text) & "-" & (tm as text)
        set bodyTxt to ""
        try
            set bodyTxt to (content of m) as text
        end try
    end tell
    return msgId & fSep & rfcId & fSep & sndr & fSep & dtStr & fSep & subj & fSep & bodyTxt
end run"#
}

/// Build the non-activating AppleScript used to send an approved outbound email via `Mail.app`
/// (`visible:false`, NEVER calls `activate`, all fields passed via `argv`).
#[cfg(any(target_os = "macos", test))]
pub fn build_apple_mail_send_script() -> &'static str {
    r#"on run argv
    if (count of argv) < 3 then error "missing send arguments"
    set theSubject to item 1 of argv
    set theBody to item 2 of argv
    set toCsv to item 3 of argv
    set ccCsv to ""
    if (count of argv) >= 4 then set ccCsv to item 4 of argv
    set AppleScript's text item delimiters to ","
    set toList to text items of toCsv
    set ccList to {}
    if ccCsv is not "" then set ccList to text items of ccCsv
    set AppleScript's text item delimiters to ""
    tell application "Mail"
        set newMsg to make new outgoing message with properties {subject:theSubject, content:theBody, visible:false}
        tell newMsg
            repeat with addr in toList
                if (addr as text) is not "" then
                    make new to recipient at end of to recipients with properties {address:(addr as text)}
                end if
            end repeat
            repeat with addr in ccList
                if (addr as text) is not "" then
                    make new cc recipient at end of cc recipients with properties {address:(addr as text)}
                end if
            end repeat
        end tell
        send newMsg
    end tell
    return "sent"
end run"#
}

#[cfg(target_os = "macos")]
async fn query_apple_mail_inbox_headers(limit: usize) -> Result<Vec<LocalMailHeader>, String> {
    if !ensure_apple_mail_running().await {
        return Err("Mail.app is not running".to_owned());
    }
    let count_arg = limit.clamp(1, 40).to_string();
    let out = tokio::time::timeout(
        READ_TIMEOUT,
        Command::new("osascript")
            .arg("-e")
            .arg(build_apple_mail_inbox_script())
            .arg("--")
            .arg(&count_arg)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output(),
    )
    .await
    .map_err(|_| "Mail.app inbox query timed out".to_owned())?
    .map_err(|_| "failed to spawn osascript for Mail.app".to_owned())?;
    if !out.status.success() {
        return Err("Mail.app inbox query failed".to_owned());
    }
    let raw = String::from_utf8_lossy(&out.stdout);
    Ok(parse_apple_mail_headers(&raw, "INBOX"))
}

#[cfg(target_os = "macos")]
async fn query_apple_mail_mailboxes() -> Result<Vec<String>, String> {
    if !ensure_apple_mail_running().await {
        return Err("Mail.app is not running".to_owned());
    }
    let script = r#"tell application "Mail"
    set namesList to {}
    repeat with acc in accounts
        repeat with mb in mailboxes of acc
            set end of namesList to (name of mb) as text
        end repeat
    end repeat
    set AppleScript's text item delimiters to (character id 31)
    set joined to namesList as text
    set AppleScript's text item delimiters to ""
    return joined
end tell"#;
    let out = tokio::time::timeout(
        CMD_TIMEOUT,
        Command::new("osascript")
            .args(["-e", script])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output(),
    )
    .await
    .map_err(|_| "Mail.app mailbox query timed out".to_owned())?
    .map_err(|_| "failed to spawn osascript for Mail.app mailboxes".to_owned())?;
    if !out.status.success() {
        return Err("Mail.app mailbox query failed".to_owned());
    }
    let raw = String::from_utf8_lossy(&out.stdout);
    let mut seen = HashSet::new();
    let mut folders = Vec::new();
    for part in raw.split(FIELD_SEP) {
        let name = part.trim();
        if !name.is_empty() && seen.insert(name.to_owned()) {
            folders.push(name.to_owned());
        }
    }
    Ok(folders)
}

#[cfg(target_os = "macos")]
async fn query_apple_mail_bodies(
    native_ids: &[String],
    conversation_id: &str,
) -> Result<Vec<MessageView>, String> {
    let valid_ids: Vec<&str> = native_ids
        .iter()
        .map(String::as_str)
        .filter(|id| !id.is_empty() && id.chars().all(|c| c.is_ascii_digit()))
        .take(MAX_BATCH_APPLE_MAIL_BODIES)
        .collect();
    if valid_ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut cmd = Command::new("osascript");
    cmd.arg("-e")
        .arg(build_apple_mail_fetch_bodies_script())
        .arg("--");
    for id in &valid_ids {
        cmd.arg(id);
    }
    let out = tokio::time::timeout(
        READ_TIMEOUT,
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output(),
    )
    .await
    .map_err(|_| "Mail.app batched message body fetch timed out".to_owned())?
    .map_err(|_| "failed to spawn osascript for Mail.app batched body fetch".to_owned())?;
    if !out.status.success() {
        return Ok(Vec::new());
    }
    let raw = String::from_utf8_lossy(&out.stdout);
    Ok(parse_apple_mail_body_records(&raw, conversation_id))
}

/// Parse batched records emitted by `build_apple_mail_fetch_bodies_script` strictly in memory.
pub fn parse_apple_mail_body_records(raw: &str, conversation_id: &str) -> Vec<MessageView> {
    let mut out = Vec::new();
    for rec in raw.split(RECORD_SEP) {
        if rec.trim().is_empty() {
            continue;
        }
        let seq = (out.len() + 1) as u64;
        if let Some(view) = parse_apple_mail_body_record(rec, conversation_id, seq) {
            out.push(view);
        }
    }
    out
}

/// Parse single-message record emitted by `build_apple_mail_fetch_body_script` strictly in memory.
pub fn parse_apple_mail_body_record(
    raw: &str,
    conversation_id: &str,
    seq: u64,
) -> Option<MessageView> {
    let mut parts = raw.splitn(6, FIELD_SEP);
    let numeric_id = parts.next()?.trim();
    if numeric_id.is_empty() {
        return None;
    }
    let rfc_id = parts.next()?.trim();
    let sender_raw = parts.next()?.trim();
    let dt_str = parts.next()?.trim();
    let _subject = parts.next()?.trim();
    let raw_body = parts.next().unwrap_or("");
    let cleaned_body = clean_email_body(raw_body);

    let (sender_name, sender_email) = parse_sender_header(sender_raw);
    let sender_label = {
        let raw_lbl = if !sender_name.is_empty() {
            sender_name
        } else if let Some(email) = sender_email {
            email
        } else {
            "邮件发件人".to_owned()
        };
        let mut s = raw_lbl;
        while s.len() > 120 {
            s.pop();
        }
        if s.trim().is_empty() {
            "邮件发件人".to_owned()
        } else {
            s
        }
    };
    let timestamp_ms = parse_applescript_ymds(dt_str).unwrap_or_else(now_unix_ms);
    let message_id = if !rfc_id.is_empty() && rfc_id.len() <= 200 {
        rfc_id.to_owned()
    } else {
        format!("apple-mail-{numeric_id}")
    };
    let text_owned = cleaned_body;
    let envelope = Envelope {
        source: CHANNEL_ID.to_owned(),
        conversation_id: conversation_id.to_owned(),
        message_id,
        timestamp_ms,
        sender_hash: sender_label,
        kind: MessageKind::Text,
        size: text_owned.len(),
        reply_to: None,
        mentions: Vec::new(),
    };
    envelope.validate().ok()?;
    Some(MessageView {
        seq,
        envelope,
        text: Some(text_owned),
    })
}

async fn run_lark_mail_cli(args: &[&str]) -> Result<Value, String> {
    let path_env = augmented_path();
    let bin = resolve_lark_cli(&path_env);
    let out = tokio::time::timeout(
        READ_TIMEOUT,
        Command::new(&bin)
            .args(args)
            .env("PATH", &path_env)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output(),
    )
    .await
    .map_err(|_| "lark-cli mail command timed out".to_owned())?
    .map_err(|_| "failed to spawn lark-cli mail".to_owned())?;
    if !out.status.success() {
        return Err("lark-cli mail exited with non-zero status".to_owned());
    }
    serde_json::from_slice(&out.stdout)
        .map_err(|_| "lark-cli mail returned non-JSON output".to_owned())
}

#[derive(Default)]
struct LocalMailState {
    conversations: Vec<PluginConversation>,
    contacts: Vec<PluginContact>,
    threads: HashMap<String, LocalThreadMeta>,
    messages: HashMap<String, Vec<MessageView>>,
    messages_cached_at: HashMap<String, i64>,
    folders: Vec<String>,
    avatar_cache: ContactsAvatarCache,
    last_refresh_ms: i64,
    seq: u64,
}

impl LocalMailState {
    fn new() -> Self {
        Self {
            folders: vec!["INBOX".to_owned(), "Sent".to_owned(), "Archive".to_owned()],
            seq: 1,
            ..Self::default()
        }
    }

    fn ingest_headers(
        &mut self,
        headers: Vec<LocalMailHeader>,
        account_emails: &[String],
        offline_mock: bool,
    ) {
        let mut thread_order: Vec<String> = Vec::new();
        let mut threads_map: HashMap<String, LocalThreadMeta> = HashMap::new();
        let mut contact_map: HashMap<String, PluginContact> = HashMap::new();

        for acc in account_emails {
            let lower = acc.trim().to_ascii_lowercase();
            if is_valid_email_address(&lower) {
                let display = lower.split('@').next().unwrap_or(&lower).to_owned();
                let avatar = self.avatar_cache.lookup(&lower, offline_mock);
                contact_map.entry(lower.clone()).or_insert(PluginContact {
                    contact_id: format!("mailto:{lower}"),
                    display_name: display,
                    kind: PluginContactKind::Other,
                    handle: Some(lower),
                    avatar,
                });
            }
        }

        for h in headers {
            if let Some(ref email) = h.sender_email {
                let avatar = self.avatar_cache.lookup(email, offline_mock);
                contact_map.entry(email.clone()).or_insert(PluginContact {
                    contact_id: format!("mailto:{email}"),
                    display_name: h.sender_name.clone(),
                    kind: PluginContactKind::Friend,
                    handle: Some(email.clone()),
                    avatar,
                });
            }

            let norm_subj = normalize_mail_subject(h.subject.as_str());
            let key_seed = if !norm_subj.is_empty() {
                format!("subj:{}", norm_subj.to_lowercase())
            } else if let Some(ref email) = h.sender_email {
                format!("sender:{email}")
            } else {
                format!("id:{}", h.native_id)
            };
            let conv_id = format!("mail:{}", &hash_value(&key_seed)[..20]);

            let entry = threads_map.entry(conv_id.clone()).or_insert_with(|| {
                thread_order.push(conv_id.clone());
                LocalThreadMeta {
                    conversation_id: conv_id.clone(),
                    subject: Zeroizing::new(if norm_subj.is_empty() {
                        h.sender_name.clone()
                    } else {
                        norm_subj.clone()
                    }),
                    reply_address: h.sender_email.clone().map(Zeroizing::new),
                    native_ids: Vec::new(),
                    unread_count: 0,
                    last_activity_ms: h.timestamp_ms,
                }
            });
            if !entry.native_ids.contains(&h.native_id) {
                entry.native_ids.push(h.native_id.clone());
            }
            if !h.is_read {
                entry.unread_count = entry.unread_count.saturating_add(1);
            }
            if h.timestamp_ms > entry.last_activity_ms {
                entry.last_activity_ms = h.timestamp_ms;
            }
            if entry.reply_address.is_none()
                && let Some(email) = h.sender_email
            {
                entry.reply_address = Some(Zeroizing::new(email));
            }
        }

        let mut convs = Vec::with_capacity(thread_order.len());
        for id in &thread_order {
            if let Some(meta) = threads_map.get(id) {
                let avatar = meta
                    .reply_address
                    .as_deref()
                    .and_then(|addr| self.avatar_cache.lookup(addr, offline_mock));
                convs.push(PluginConversation {
                    conversation_id: meta.conversation_id.clone(),
                    title: meta.subject.as_str().to_owned(),
                    kind: PluginConversationKind::Direct,
                    unread_count: meta.unread_count,
                    last_activity_ms: Some(meta.last_activity_ms),
                    avatar,
                    owner_name: None,
                    owner_avatar: None,
                });
            }
        }

        let mut contacts: Vec<PluginContact> = contact_map.into_values().collect();
        contacts.sort_by(|a, b| a.contact_id.cmp(&b.contact_id));

        if !convs.is_empty() {
            self.conversations = convs;
            self.threads = threads_map;
        }
        if !contacts.is_empty() {
            self.contacts = contacts;
        }
        self.last_refresh_ms = now_unix_ms();
    }
}

/// Ephemeral in-memory local mail adapter (Mail.app / lark-cli mail / Outlook).
pub struct LocalMailAdapter {
    kind: LocalMailKind,
    offline_mock: bool,
    accounts: Vec<String>,
    state: Mutex<LocalMailState>,
}

impl LocalMailAdapter {
    pub fn new(kind: LocalMailKind) -> Self {
        Self::new_with_options(kind, false, Vec::new())
    }

    pub fn new_with_options(
        kind: LocalMailKind,
        offline_mock: bool,
        accounts: Vec<String>,
    ) -> Self {
        Self {
            kind,
            offline_mock,
            accounts,
            state: Mutex::new(LocalMailState::new()),
        }
    }

    pub fn kind(&self) -> LocalMailKind {
        self.kind
    }

    async fn refresh_if_stale(&self, limit: usize) {
        if self.offline_mock {
            return;
        }
        let is_fresh = {
            let st = self.state.lock().await;
            !st.conversations.is_empty()
                && now_unix_ms().saturating_sub(st.last_refresh_ms) < CACHE_TTL_MS
        };
        if is_fresh {
            return;
        }

        match self.kind {
            LocalMailKind::AppleMail => {
                #[cfg(target_os = "macos")]
                {
                    if let Ok(headers) = query_apple_mail_inbox_headers(limit.clamp(1, 20)).await {
                        let mut st = self.state.lock().await;
                        st.ingest_headers(headers, &self.accounts, self.offline_mock);
                    }
                }
                #[cfg(not(target_os = "macos"))]
                {
                    let _ = limit;
                }
            }
            LocalMailKind::LarkCliMail => {
                let lim = limit.clamp(1, 50).to_string();
                if let Ok(val) = run_lark_mail_cli(&[
                    "mail", "+triage", "--as", "user", "--max", &lim, "--format", "json",
                ])
                .await
                {
                    let headers = parse_lark_mail_triage(&val);
                    let mut st = self.state.lock().await;
                    st.ingest_headers(headers, &self.accounts, self.offline_mock);
                }
            }
            LocalMailKind::MicrosoftOutlook => {}
        }
    }

    pub async fn list_conversations(&self, limit: Option<usize>) -> Vec<PluginConversation> {
        let max = limit.unwrap_or(25).clamp(1, 100);
        self.refresh_if_stale(max).await;

        let mut items = self.state.lock().await.conversations.clone();
        if items.is_empty() {
            items.push(PluginConversation {
                conversation_id: "folder:INBOX".to_owned(),
                title: format!("{} INBOX", self.kind.display_name()),
                kind: PluginConversationKind::Direct,
                unread_count: 0,
                last_activity_ms: Some(now_unix_ms()),
                avatar: None,
                owner_name: None,
                owner_avatar: None,
            });
        }
        items.truncate(max);
        items
    }

    pub async fn list_contacts(
        &self,
        query: Option<&str>,
        limit: Option<usize>,
    ) -> Vec<PluginContact> {
        let max = limit.unwrap_or(50).clamp(1, 200);
        self.refresh_if_stale(25).await;

        let needle = query.map(|q| q.trim().to_ascii_lowercase());
        let mut items: Vec<PluginContact> = self
            .state
            .lock()
            .await
            .contacts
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
        items
    }

    pub async fn fetch_messages(
        &self,
        conversation_id: &str,
        limit: Option<usize>,
    ) -> Vec<MessageView> {
        let max = limit.unwrap_or(10).clamp(1, 30);

        if !self.offline_mock {
            self.refresh_if_stale(25).await;

            // Return bounded RAM cache when fresh so repeated thread views stay snappy (0 disk I/O).
            {
                let st = self.state.lock().await;
                if let Some(&cached_at) = st.messages_cached_at.get(conversation_id)
                    && now_unix_ms().saturating_sub(cached_at) < CACHE_TTL_MS
                    && let Some(cached) = st.messages.get(conversation_id)
                    && !cached.is_empty()
                {
                    let mut out = cached.clone();
                    if out.len() > max {
                        out = out.split_off(out.len() - max);
                    }
                    return out;
                }
            }

            match self.kind {
                LocalMailKind::AppleMail => {
                    #[cfg(target_os = "macos")]
                    {
                        let target_ids: Vec<String> = {
                            let st = self.state.lock().await;
                            if let Some(meta) = st.threads.get(conversation_id) {
                                meta.native_ids
                                    .iter()
                                    .take(max.min(MAX_BATCH_APPLE_MAIL_BODIES))
                                    .cloned()
                                    .collect()
                            } else if let Some(num) = conversation_id.strip_prefix("mail:msg:") {
                                vec![num.to_owned()]
                            } else if let Some(addr) = conversation_id.strip_prefix("mailto:") {
                                st.threads
                                    .values()
                                    .filter(|t| {
                                        t.reply_address
                                            .as_ref()
                                            .is_some_and(|r| r.as_str().eq_ignore_ascii_case(addr))
                                    })
                                    .flat_map(|t| t.native_ids.iter().cloned())
                                    .take(max.min(MAX_BATCH_APPLE_MAIL_BODIES))
                                    .collect()
                            } else if conversation_id.eq_ignore_ascii_case("folder:INBOX")
                                || conversation_id.eq_ignore_ascii_case("INBOX")
                            {
                                st.conversations
                                    .iter()
                                    .filter_map(|c| st.threads.get(&c.conversation_id))
                                    .filter_map(|t| t.native_ids.first().cloned())
                                    .take(max.min(5))
                                    .collect()
                            } else {
                                Vec::new()
                            }
                        };

                        if !target_ids.is_empty()
                            && let Ok(fetched) =
                                query_apple_mail_bodies(&target_ids, conversation_id).await
                            && !fetched.is_empty()
                        {
                            self.cache_thread_messages(conversation_id, &fetched).await;
                            return fetched;
                        }
                    }
                }
                LocalMailKind::LarkCliMail => {
                    let target_ids: Vec<String> = {
                        let st = self.state.lock().await;
                        if let Some(meta) = st.threads.get(conversation_id) {
                            meta.native_ids.iter().take(max).cloned().collect()
                        } else {
                            vec![conversation_id.to_owned()]
                        }
                    };
                    let mut fetched = Vec::new();
                    for (idx, nid) in target_ids.iter().take(max.min(5)).enumerate() {
                        if let Ok(val) = run_lark_mail_cli(&[
                            "mail",
                            "+message",
                            "--as",
                            "user",
                            "--message-id",
                            nid,
                            "--json",
                        ])
                        .await
                        {
                            let raw_body = val
                                .pointer("/data/body_plain_text")
                                .or_else(|| val.pointer("/data/body"))
                                .or_else(|| val.pointer("/data/body_html"))
                                .or_else(|| val.get("body_plain_text"))
                                .or_else(|| val.get("body_html"))
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            let body = clean_email_body(raw_body);
                            if !body.is_empty() {
                                let sender_raw = val
                                    .pointer("/data/from/name")
                                    .and_then(Value::as_str)
                                    .filter(|s| !s.trim().is_empty())
                                    .or_else(|| {
                                        val.pointer("/data/from/mail_address")
                                            .and_then(Value::as_str)
                                    })
                                    .unwrap_or("邮件发件人");
                                let (sender_name, sender_email) = parse_sender_header(sender_raw);
                                let mut sender_label = if !sender_name.is_empty() {
                                    sender_name
                                } else {
                                    sender_email.unwrap_or_else(|| "邮件发件人".to_owned())
                                };
                                while sender_label.len() > 120 {
                                    sender_label.pop();
                                }
                                let env = Envelope {
                                    source: CHANNEL_ID.to_owned(),
                                    conversation_id: conversation_id.to_owned(),
                                    message_id: nid.clone(),
                                    timestamp_ms: now_unix_ms(),
                                    sender_hash: sender_label,
                                    kind: MessageKind::Text,
                                    size: body.len(),
                                    reply_to: None,
                                    mentions: Vec::new(),
                                };
                                if env.validate().is_ok() {
                                    fetched.push(MessageView {
                                        seq: (idx + 1) as u64,
                                        envelope: env,
                                        text: Some(body),
                                    });
                                }
                            }
                        }
                    }
                    if !fetched.is_empty() {
                        self.cache_thread_messages(conversation_id, &fetched).await;
                        return fetched;
                    }
                }
                LocalMailKind::MicrosoftOutlook => {}
            }
        }

        let mut items = self
            .state
            .lock()
            .await
            .messages
            .get(conversation_id)
            .cloned()
            .unwrap_or_default();
        if items.len() > max {
            items = items.split_off(items.len() - max);
        }
        items
    }

    async fn cache_thread_messages(&self, conversation_id: &str, messages: &[MessageView]) {
        let mut st = self.state.lock().await;
        if st.messages.len() >= MAX_CACHED_THREADS
            && !st.messages.contains_key(conversation_id)
            && let Some(oldest_key) = st
                .messages_cached_at
                .iter()
                .min_by_key(|(_, ts)| **ts)
                .map(|(k, _)| k.clone())
        {
            st.messages.remove(&oldest_key);
            st.messages_cached_at.remove(&oldest_key);
        }
        st.messages
            .insert(conversation_id.to_owned(), messages.to_vec());
        st.messages_cached_at
            .insert(conversation_id.to_owned(), now_unix_ms());
    }

    /// Resolve a `mail:<thread_hash>` conversation ID from the in-memory index into `(to, subject)`.
    pub async fn resolve_thread_reply(&self, conversation_id: &str) -> Option<(String, String)> {
        let st = self.state.lock().await;
        let meta = st.threads.get(conversation_id)?;
        let addr = meta.reply_address.as_ref()?.as_str().to_owned();
        let subj = if meta.subject.is_empty() {
            "Re: (no subject)".to_owned()
        } else if meta.subject.to_ascii_lowercase().starts_with("re:") {
            meta.subject.as_str().to_owned()
        } else {
            format!("Re: {}", meta.subject.as_str())
        };
        Some((addr, subj))
    }

    pub async fn send_text(
        &self,
        to: &[String],
        cc: &[String],
        subject: Option<&str>,
        text: &str,
        reply_to: Option<&str>,
    ) -> Result<(String, i64), String> {
        if to.is_empty() || text.is_empty() {
            return Err("local mail send requires recipients and non-empty body".to_owned());
        }
        let subj = subject
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Message from emo");

        if !self.offline_mock {
            match self.kind {
                LocalMailKind::AppleMail => {
                    #[cfg(target_os = "macos")]
                    {
                        if !ensure_apple_mail_running().await {
                            return Err("Mail.app is not running".to_owned());
                        }
                        let to_csv = to.join(",");
                        let cc_csv = cc.join(",");
                        let out = tokio::time::timeout(
                            READ_TIMEOUT,
                            Command::new("osascript")
                                .arg("-e")
                                .arg(build_apple_mail_send_script())
                                .arg("--")
                                .arg(subj)
                                .arg(text)
                                .arg(&to_csv)
                                .arg(&cc_csv)
                                .stdin(Stdio::null())
                                .stdout(Stdio::piped())
                                .stderr(Stdio::null())
                                .output(),
                        )
                        .await
                        .map_err(|_| "Mail.app send timed out".to_owned())?
                        .map_err(|_| "failed to spawn osascript for Mail.app send".to_owned())?;
                        if !out.status.success() {
                            return Err("Mail.app AppleScript send failed".to_owned());
                        }
                    }
                }
                LocalMailKind::LarkCliMail => {
                    let to_csv = to.join(",");
                    let mut args = vec![
                        "mail",
                        "+send",
                        "--as",
                        "user",
                        "--to",
                        &to_csv,
                        "--subject",
                        subj,
                        "--body",
                        text,
                        "--plain-text",
                        "--confirm-send",
                        "--json",
                    ];
                    let cc_csv = cc.join(",");
                    if !cc_csv.is_empty() {
                        args.push("--cc");
                        args.push(&cc_csv);
                    }
                    let _ = run_lark_mail_cli(&args).await?;
                }
                LocalMailKind::MicrosoftOutlook => {}
            }
        }

        let mut st = self.state.lock().await;
        let id = st.seq;
        st.seq += 1;
        let ts = now_unix_ms();
        let msg_id = format!("local-{}-{id}", self.kind.as_str());
        let conv = format!("mailto:{}", to.join(","));
        let envelope = Envelope {
            source: CHANNEL_ID.to_owned(),
            conversation_id: conv.clone(),
            message_id: msg_id.clone(),
            timestamp_ms: ts,
            sender_hash: hash_sender(self.kind.as_str()),
            kind: MessageKind::Text,
            size: text.len(),
            reply_to: reply_to.map(str::to_owned),
            mentions: Vec::new(),
        };
        if envelope.validate().is_ok() {
            st.messages.entry(conv).or_default().push(MessageView {
                seq: id,
                envelope,
                text: Some(text.to_owned()),
            });
        }
        for addr in to.iter().chain(cc.iter()) {
            let cid = format!("mailto:{addr}");
            if !st.contacts.iter().any(|c| c.contact_id == cid) {
                let avatar = st.avatar_cache.lookup(addr, self.offline_mock);
                st.contacts.push(PluginContact {
                    contact_id: cid,
                    display_name: addr.split('@').next().unwrap_or(addr).to_owned(),
                    kind: PluginContactKind::Friend,
                    handle: Some(addr.clone()),
                    avatar,
                });
            }
        }
        Ok((msg_id, ts))
    }

    pub async fn invoke_action(&self, action: &str, params: &Value) -> Result<Value, String> {
        match action {
            "folder_list" => {
                #[cfg(target_os = "macos")]
                if self.kind == LocalMailKind::AppleMail
                    && !self.offline_mock
                    && let Ok(folders) = query_apple_mail_mailboxes().await
                    && !folders.is_empty()
                {
                    self.state.lock().await.folders = folders;
                }
                Ok(json!({
                    "mode": self.kind.as_str(),
                    "folders": self.state.lock().await.folders.clone()
                }))
            }
            "message_mark_read" => {
                let uid = params
                    .get("uid")
                    .and_then(Value::as_u64)
                    .filter(|v| *v >= 1)
                    .ok_or_else(|| {
                        "message_mark_read requires positive integer `uid`".to_owned()
                    })?;
                #[cfg(target_os = "macos")]
                if self.kind == LocalMailKind::AppleMail && !self.offline_mock {
                    let script = r#"on run argv
                        set targetId to (item 1 of argv) as integer
                        tell application "Mail"
                            set matchedMsgs to (messages of inbox whose id is targetId)
                            if (count of matchedMsgs) > 0 then
                                set read status of (item 1 of matchedMsgs) to true
                            end if
                        end tell
                    end run"#;
                    let uid_str = uid.to_string();
                    let _ = tokio::time::timeout(
                        CMD_TIMEOUT,
                        Command::new("osascript")
                            .args(["-e", script, "--", &uid_str])
                            .stdin(Stdio::null())
                            .stdout(Stdio::null())
                            .stderr(Stdio::null())
                            .status(),
                    )
                    .await;
                }
                Ok(json!({
                    "mode": self.kind.as_str(),
                    "uid": uid,
                    "marked_read": true
                }))
            }
            "message_archive" => {
                let uid = params
                    .get("uid")
                    .and_then(Value::as_u64)
                    .filter(|v| *v >= 1)
                    .ok_or_else(|| "message_archive requires positive integer `uid`".to_owned())?;
                let archive_folder = params
                    .get("archive_folder")
                    .and_then(Value::as_str)
                    .unwrap_or("Archive");
                Ok(json!({
                    "mode": self.kind.as_str(),
                    "uid": uid,
                    "archive_folder": archive_folder,
                    "archived": true
                }))
            }
            "locate_target" => {
                if !self.offline_mock && self.state.lock().await.threads.is_empty() {
                    self.refresh_if_stale(30).await;
                }
                let hint = {
                    let st = self.state.lock().await;
                    let tid = params
                        .get("target_id")
                        .or_else(|| params.get("conversation_id"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    let dname = params
                        .get("display_name")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty());

                    let matched_thread = tid.and_then(|id| st.threads.get(id)).or_else(|| {
                        let needle = dname.map(|n| normalize_mail_subject(n).to_lowercase())?;
                        st.threads.values().find(|t| {
                            let subj = normalize_mail_subject(t.subject.as_str()).to_lowercase();
                            !needle.is_empty() && (subj == needle || subj.contains(&needle))
                        })
                    });

                    if let Some(meta) = matched_thread {
                        MailLocateHint {
                            native_id: meta.native_ids.first().cloned(),
                            rfc_message_id: None,
                            subject: Some(meta.subject.as_str().to_owned()),
                            sender_email: meta
                                .reply_address
                                .as_ref()
                                .map(|a| a.as_str().to_owned()),
                        }
                    } else {
                        let sender_email = tid
                            .and_then(|id| {
                                st.contacts
                                    .iter()
                                    .find(|c| c.contact_id == id || c.handle.as_deref() == Some(id))
                                    .and_then(|c| c.handle.clone())
                            })
                            .or_else(|| {
                                let needle = dname?.to_lowercase();
                                st.contacts
                                    .iter()
                                    .find(|c| c.display_name.to_lowercase() == needle)
                                    .and_then(|c| c.handle.clone())
                            });
                        MailLocateHint {
                            native_id: None,
                            rfc_message_id: None,
                            subject: None,
                            sender_email,
                        }
                    }
                };
                locate_mail_target_with_hint(self.kind, params, hint, self.offline_mock).await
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
        assert_eq!(silent_launch_args("Mail"), ["-g", "-a", "Mail"]);
        assert_eq!(
            silent_launch_args("Microsoft Outlook"),
            ["-g", "-a", "Microsoft Outlook"]
        );
        assert!(auto_launch_enabled(Some(true)));
        assert!(!auto_launch_enabled(Some(false)));
    }

    #[test]
    fn parses_rfc5322_sender_headers() {
        assert_eq!(
            parse_sender_header("Alice Smith <Alice@Example.COM>"),
            (
                "Alice Smith".to_owned(),
                Some("alice@example.com".to_owned())
            )
        );
        assert_eq!(
            parse_sender_header("\"Zhang, San\" <zs@corp.cn>"),
            ("Zhang, San".to_owned(), Some("zs@corp.cn".to_owned()))
        );
        assert_eq!(
            parse_sender_header("bob@example.com"),
            ("bob".to_owned(), Some("bob@example.com".to_owned()))
        );
    }

    #[test]
    fn normalizes_reply_and_forward_subjects() {
        assert_eq!(normalize_mail_subject("Re: Fwd: Q4 Roadmap"), "Q4 Roadmap");
        assert_eq!(normalize_mail_subject("回复：项目同步"), "项目同步");
        assert_eq!(
            normalize_mail_subject("转发: Re: Weekly Sync"),
            "Weekly Sync"
        );
    }

    #[test]
    fn parses_apple_mail_headers_and_body_records() {
        let raw = format!(
            "101{f}Re: Design Review{f}Alice <alice@example.com>{f}false{f}2026-12-10-36000{r}\
             102{f}Design Review{f}Bob <bob@example.com>{f}true{f}2026-12-10-32400",
            f = FIELD_SEP,
            r = RECORD_SEP
        );
        let headers = parse_apple_mail_headers(&raw, "INBOX");
        assert_eq!(headers.len(), 2);
        assert_eq!(headers[0].native_id, "101");
        assert!(!headers[0].is_read);
        assert_eq!(
            headers[0].sender_email.as_deref(),
            Some("alice@example.com")
        );
        assert!(headers[0].timestamp_ms > headers[1].timestamp_ms);

        let mut st = LocalMailState::new();
        st.ingest_headers(headers, &["me@example.com".to_owned()], true);
        // Same normalized subject collapses into 1 thread with 1 unread message
        assert_eq!(st.conversations.len(), 1);
        assert_eq!(st.conversations[0].unread_count, 1);
        assert_eq!(st.contacts.len(), 3);

        let body_raw = format!(
            "101{f}<msg-101@example.com>{f}Alice <alice@example.com>{f}2026-12-10-36000{f}Re: Design Review{f}Looks great!",
            f = FIELD_SEP
        );
        let view = parse_apple_mail_body_record(&body_raw, &st.conversations[0].conversation_id, 1)
            .expect("valid body record");
        assert_eq!(view.text.as_deref(), Some("Looks great!"));
        assert_eq!(view.envelope.message_id, "<msg-101@example.com>");
        assert_eq!(view.envelope.sender_hash, "Alice");
        assert_eq!(st.conversations[0].owner_name, None);
        assert!(
            st.contacts
                .iter()
                .any(|c| c.display_name == "Alice"
                    && c.handle.as_deref() == Some("alice@example.com"))
        );

        let batched_raw = format!(
            "101{f}<m1@example.com>{f}Alice <alice@example.com>{f}2026-12-10-36000{f}Design Review{f}\u{fffc} \n<p>First&nbsp;msg</p>{r}\
             102{f}<m2@example.com>{f}Bob <bob@example.com>{f}2026-12-10-32400{f}Design Review{f}<style>.a{{}}</style>Second\u{2028}line",
            f = FIELD_SEP,
            r = RECORD_SEP
        );
        let views =
            parse_apple_mail_body_records(&batched_raw, &st.conversations[0].conversation_id);
        assert_eq!(views.len(), 2);
        assert_eq!(views[0].text.as_deref(), Some("First msg"));
        assert_eq!(views[1].text.as_deref(), Some("Second\nline"));
    }

    #[test]
    fn applescripts_never_activate_mail_app() {
        for script in [
            build_apple_mail_inbox_script(),
            build_apple_mail_fetch_body_script(),
            build_apple_mail_fetch_bodies_script(),
            build_apple_mail_send_script(),
            build_apple_mail_window_bounds_script(),
        ] {
            assert!(
                !script.to_ascii_lowercase().contains("activate"),
                "Mail.app read/send/bounds script must NEVER steal focus via activate"
            );
        }
    }

    #[test]
    fn parses_applescript_window_bounds_to_screen_rect() {
        let rect = parse_applescript_bounds("120, 64, 1320, 864").expect("valid bounds");
        assert_eq!(
            rect,
            ScreenRect {
                x: 120.0,
                y: 64.0,
                width: 1200.0,
                height: 800.0,
            }
        );
        assert!(parse_applescript_bounds("").is_none());
        assert!(parse_applescript_bounds("500, 200, 100, 100").is_none());
    }

    #[test]
    fn parses_mail_locate_helpers_and_message_urls() {
        assert_eq!(
            normalize_rfc_message_id("message://%3Cabc123@example.com%3E").as_deref(),
            Some("abc123@example.com")
        );
        assert_eq!(
            build_apple_mail_message_url("<abc123@example.com>").as_deref(),
            Some("message://%3Cabc123@example.com%3E")
        );
        let (prec, rect) =
            parse_apple_mail_locate_result("exact_message|120, 64, 1020, 764").expect("exact");
        assert_eq!(prec, LocatePrecision::ExactMessage);
        assert_eq!(rect.width, 900.0);
        assert_eq!(rect.height, 700.0);
    }

    #[tokio::test]
    async fn locate_target_mock_returns_exact_message_and_window_fallback_and_validates_params() {
        let adapter = LocalMailAdapter::new_with_options(LocalMailKind::AppleMail, true, vec![]);
        let res = adapter
            .invoke_action(
                "locate_target",
                &json!({
                    "target_kind": "conversation",
                    "conversation_id": "mail:abc123",
                    "display_name": "Weekly Sync",
                    "mock_window": { "x": 160.0, "y": 80.0, "width": 1100.0, "height": 740.0 }
                }),
            )
            .await
            .expect("mock mail locate must succeed");
        assert_eq!(res["located"], json!(true));
        assert_eq!(res["precision"], json!("exact_message"));
        assert_eq!(res["app"], json!("Mail"));
        assert_eq!(res["rect"]["x"], json!(160.0));
        assert_eq!(res["rect"]["width"], json!(1100.0));

        let fb = adapter
            .invoke_action(
                "locate_target",
                &json!({
                    "target_kind": "conversation",
                    "display_name": "Missing",
                    "mock_not_found": true,
                    "mock_window": { "x": 160.0, "y": 80.0, "width": 1100.0, "height": 740.0 }
                }),
            )
            .await
            .expect("mock mail fallback must succeed");
        assert_eq!(fb["precision"], json!("window_fallback"));
        assert!(fb["hint"].as_str().is_some());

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

    #[test]
    fn parses_lark_mail_triage_json() {
        let payload = json!({
            "ok": true,
            "data": {
                "items": [
                    {
                        "message_id": "lm_1",
                        "subject": "Quarterly Update",
                        "from": { "name": "Carol", "mail_address": "carol@lark.example" },
                        "is_read": false,
                        "internal_date": 1733800000000_i64
                    }
                ]
            }
        });
        let headers = parse_lark_mail_triage(&payload);
        assert_eq!(headers.len(), 1);
        assert_eq!(headers[0].native_id, "lm_1");
        assert_eq!(
            headers[0].sender_email.as_deref(),
            Some("carol@lark.example")
        );
        assert!(!headers[0].is_read);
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
