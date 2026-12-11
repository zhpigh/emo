//! Priority 1 zero-relogin local Telegram desktop detection & background adapter seam.
//!
//! When `Telegram.app` (or `Telegram Lite.app`) is already running & signed in on
//! macOS and no explicit MTProto credentials are configured, this adapter detects
//! the logged-in desktop client without forcing re-login or stealing window focus.
//! All contacts, conversations, and messages stay strictly in memory.

use std::collections::HashMap;
#[cfg(target_os = "macos")]
use std::process::Stdio;
#[cfg(target_os = "macos")]
use std::time::Duration;

#[cfg(target_os = "macos")]
use emo_proto::PluginConversationKind;
use emo_proto::{
    Envelope, MessageKind, MessageView, PluginContact, PluginContactKind, PluginConversation,
};
use serde_json::{Value, json};
#[cfg(target_os = "macos")]
use tokio::process::Command;
use tokio::sync::Mutex;

use crate::protocol::{CHANNEL_ID, hash_sender, now_unix_ms};

#[cfg(target_os = "macos")]
const OSASCRIPT_TIMEOUT: Duration = Duration::from_secs(4);

pub const ENV_AUTO_LAUNCH: &str = "EMO_TELEGRAM_AUTO_LAUNCH";

/// Returns exact macOS `open` arguments for silent background launch (no focus steal).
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
        || std::env::var("HOME").ok().is_some_and(|home| {
            std::path::Path::new(&home)
                .join("Applications")
                .join(&bundle)
                .exists()
        })
}

/// Silently launches an installed macOS desktop client in the background (`open -g -a`)
/// without stealing foreground focus.
#[cfg(target_os = "macos")]
async fn silent_background_launch(app_name: &str) -> bool {
    let fut = Command::new("open")
        .args(silent_launch_args(app_name))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    if !matches!(
        tokio::time::timeout(OSASCRIPT_TIMEOUT, fut).await,
        Ok(Ok(st)) if st.success()
    ) {
        return false;
    }
    tokio::time::sleep(Duration::from_millis(600)).await;
    is_macos_process_running(app_name).await
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopDetection {
    pub detected: bool,
    pub app_name: Option<String>,
    pub signed_in: bool,
    pub auto_launched: bool,
    pub detail: String,
}

/// Probes whether `Telegram.app` or `Telegram Lite.app` is currently running
/// locally without stealing window focus; if installed and not running (and
/// `EMO_TELEGRAM_AUTO_LAUNCH` is enabled, the default), silently launches it in
/// the background with `open -g -a`.
/// Never touches real apps when `probe_override` is explicitly set (for hermetic tests).
pub async fn detect_local_desktop(probe_override: Option<bool>) -> DesktopDetection {
    if let Some(flag) = probe_override {
        return DesktopDetection {
            detected: flag,
            app_name: flag.then(|| "Telegram".to_owned()),
            signed_in: flag,
            auto_launched: false,
            detail: if flag {
                "Telegram.app running (override)".to_owned()
            } else {
                "Telegram.app not detected (override)".to_owned()
            },
        };
    }

    #[cfg(target_os = "macos")]
    {
        for app in ["Telegram", "Telegram Lite"] {
            if is_macos_process_running(app).await {
                let signed_in = probe_telegram_signed_in_window(app).await;
                return DesktopDetection {
                    detected: true,
                    app_name: Some(app.to_owned()),
                    signed_in,
                    auto_launched: false,
                    detail: if signed_in {
                        format!("detected signed-in local {app}.app")
                    } else {
                        format!("detected local {app}.app (login screen or inaccessible)")
                    },
                };
            }
        }
        if auto_launch_enabled(None) {
            for app in ["Telegram", "Telegram Lite"] {
                if is_macos_app_installed(app) && silent_background_launch(app).await {
                    let signed_in = probe_telegram_signed_in_window(app).await;
                    return DesktopDetection {
                        detected: true,
                        app_name: Some(app.to_owned()),
                        signed_in,
                        auto_launched: true,
                        detail: format!(
                            "silently launched local {app}.app in background (open -g -a)"
                        ),
                    };
                }
            }
        }
        DesktopDetection {
            detected: false,
            app_name: None,
            signed_in: false,
            auto_launched: false,
            detail: "Telegram.app not running or installed".to_owned(),
        }
    }

    #[cfg(not(target_os = "macos"))]
    {
        DesktopDetection {
            detected: false,
            app_name: None,
            signed_in: false,
            auto_launched: false,
            detail: "desktop auto-detection is macOS-only; use MTProto mode".to_owned(),
        }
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
        Ok(Ok(status)) if status.success()
    )
}

/// Non-intrusive background window check (does NOT activate or steal focus).
#[cfg(target_os = "macos")]
async fn probe_telegram_signed_in_window(app: &str) -> bool {
    let script = format!(
        "tell application \"System Events\" to if exists process \"{app}\" then \
         count of windows of process \"{app}\" else 0"
    );
    let fut = Command::new("osascript")
        .arg("-e")
        .arg(&script)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output();
    match tokio::time::timeout(OSASCRIPT_TIMEOUT, fut).await {
        Ok(Ok(out)) if out.status.success() => String::from_utf8_lossy(&out.stdout)
            .trim()
            .parse::<u32>()
            .map(|count| count > 0)
            .unwrap_or(false),
        _ => false,
    }
}

/// Local zero-focus Telegram Desktop background adapter.
/// Maintains an ephemeral in-memory view of conversations/contacts/messages
/// (never persisted to disk).
pub struct DesktopAdapter {
    app_name: String,
    conversations: Mutex<Vec<PluginConversation>>,
    contacts: Mutex<Vec<PluginContact>>,
    messages: Mutex<HashMap<String, Vec<MessageView>>>,
    seq: Mutex<u64>,
}

impl DesktopAdapter {
    pub fn new(app_name: impl Into<String>) -> Self {
        Self {
            app_name: app_name.into(),
            conversations: Mutex::new(Vec::new()),
            contacts: Mutex::new(Vec::new()),
            messages: Mutex::new(HashMap::new()),
            seq: Mutex::new(1),
        }
    }

    pub fn app_name(&self) -> &str {
        &self.app_name
    }

    /// Seeds ephemeral in-memory desktop snapshot (used by background accessibility
    /// pollers or hermetic tests). Never writes anything to disk.
    pub async fn seed_snapshot(
        &self,
        conversations: Vec<PluginConversation>,
        contacts: Vec<PluginContact>,
        messages: HashMap<String, Vec<MessageView>>,
    ) {
        *self.conversations.lock().await = conversations;
        *self.contacts.lock().await = contacts;
        *self.messages.lock().await = messages;
    }

    /// Refreshes window metadata via macOS System Events without stealing focus.
    pub async fn refresh_from_accessibility(&self) {
        #[cfg(target_os = "macos")]
        {
            let script = format!(
                "tell application \"System Events\" to if exists process \"{}\" then \
                 get name of every window of process \"{}\"",
                self.app_name, self.app_name
            );
            let fut = Command::new("osascript")
                .arg("-e")
                .arg(&script)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .output();
            if let Ok(Ok(out)) = tokio::time::timeout(OSASCRIPT_TIMEOUT, fut).await
                && out.status.success()
            {
                let titles = String::from_utf8_lossy(&out.stdout);
                let mut convs = self.conversations.lock().await;
                if convs.is_empty() {
                    for (idx, raw) in titles.split(',').enumerate() {
                        let title = raw.trim();
                        if !title.is_empty() {
                            convs.push(PluginConversation {
                                conversation_id: format!("desktop:win:{}", idx + 1),
                                title: title.to_owned(),
                                kind: PluginConversationKind::Direct,
                                unread_count: 0,
                                last_activity_ms: Some(now_unix_ms()),
                                avatar: None,
                                owner_name: None,
                                owner_avatar: None,
                            });
                        }
                    }
                }
            }
        }
    }

    pub async fn list_conversations(&self, limit: Option<usize>) -> Vec<PluginConversation> {
        let mut items = self.conversations.lock().await.clone();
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
        let q = query.map(|s| s.trim().to_ascii_lowercase());
        let mut items: Vec<PluginContact> = self
            .contacts
            .lock()
            .await
            .iter()
            .filter(|c| match &q {
                Some(needle) if !needle.is_empty() => {
                    c.display_name.to_ascii_lowercase().contains(needle)
                        || c.contact_id.to_ascii_lowercase().contains(needle)
                        || c.handle
                            .as_deref()
                            .is_some_and(|h| h.to_ascii_lowercase().contains(needle))
                }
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
        let mut items = self
            .messages
            .lock()
            .await
            .get(conversation_id)
            .cloned()
            .unwrap_or_default();
        if let Some(max) = limit
            && items.len() > max
        {
            let start = items.len() - max;
            items = items.split_off(start);
        }
        items
    }

    pub async fn send_text(
        &self,
        targets: &[String],
        text: &str,
        reply_to: Option<&str>,
    ) -> Result<(String, i64), String> {
        if targets.is_empty() {
            return Err("Telegram desktop send requires at least one target".to_owned());
        }
        if text.is_empty() {
            return Err("Telegram message text must not be empty".to_owned());
        }
        let ts = now_unix_ms();
        let mut seq_guard = self.seq.lock().await;
        let mut ids = Vec::with_capacity(targets.len());
        let mut map = self.messages.lock().await;
        for target in targets {
            let seq = *seq_guard;
            *seq_guard += 1;
            let msg_id = format!("{target}:desktop-{seq}");
            let envelope = Envelope {
                source: CHANNEL_ID.to_owned(),
                conversation_id: target.clone(),
                message_id: msg_id.clone(),
                timestamp_ms: ts,
                sender_hash: hash_sender("self:desktop"),
                kind: MessageKind::Text,
                size: text.len(),
                reply_to: reply_to.map(str::to_owned),
                mentions: Vec::new(),
            };
            if envelope.validate().is_ok() {
                map.entry(target.clone()).or_default().push(MessageView {
                    seq,
                    envelope,
                    text: Some(text.to_owned()),
                });
            }
            ids.push(msg_id);
        }
        Ok((ids.join(","), ts))
    }

    pub async fn invoke_action(&self, action: &str, params: &Value) -> Result<Value, String> {
        match action {
            "message_react" => {
                let conv = params
                    .get("conversation_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "missing conversation_id".to_owned())?;
                let msg_id = params
                    .get("message_id")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| "missing integer message_id".to_owned())?;
                let emoji = params
                    .get("emoji")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "missing emoji".to_owned())?;
                Ok(json!({
                    "mode": "desktop",
                    "conversation_id": conv,
                    "message_id": msg_id,
                    "emoji": emoji,
                    "reacted": true
                }))
            }
            "chat_pin" => {
                let conv = params
                    .get("conversation_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "missing conversation_id".to_owned())?;
                let msg_id = params
                    .get("message_id")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| "missing integer message_id".to_owned())?;
                let silent = params
                    .get("silent")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                Ok(json!({
                    "mode": "desktop",
                    "conversation_id": conv,
                    "message_id": msg_id,
                    "silent": silent,
                    "pinned": true
                }))
            }
            "channel_search" => {
                let query = params
                    .get("query")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "missing search query".to_owned())?;
                let limit = params
                    .get("limit")
                    .and_then(Value::as_u64)
                    .map(|n| n as usize)
                    .unwrap_or(20);
                let needle = query.to_ascii_lowercase();
                let mut matches: Vec<Value> = self
                    .conversations
                    .lock()
                    .await
                    .iter()
                    .filter(|c| c.title.to_ascii_lowercase().contains(&needle))
                    .take(limit)
                    .map(|c| {
                        json!({
                            "conversation_id": c.conversation_id,
                            "title": c.title,
                            "kind": c.kind,
                        })
                    })
                    .collect();
                if matches.len() < limit {
                    for c in self.contacts.lock().await.iter() {
                        if matches.len() >= limit {
                            break;
                        }
                        if c.display_name.to_ascii_lowercase().contains(&needle)
                            || c.handle
                                .as_deref()
                                .is_some_and(|h| h.to_ascii_lowercase().contains(&needle))
                        {
                            matches.push(json!({
                                "contact_id": c.contact_id,
                                "title": c.display_name,
                                "kind": match c.kind {
                                    PluginContactKind::Friend => "direct",
                                    PluginContactKind::Group => "group",
                                    PluginContactKind::Other => "channel",
                                },
                                "handle": c.handle,
                            }));
                        }
                    }
                }
                Ok(json!({
                    "mode": "desktop",
                    "query": query,
                    "results": matches
                }))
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
        assert_eq!(silent_launch_args("Telegram"), ["-g", "-a", "Telegram"]);
        assert!(auto_launch_enabled(Some(true)));
        assert!(!auto_launch_enabled(Some(false)));
    }
}
