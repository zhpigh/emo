//! Zero-perception local email client reuse (macOS Mail.app, authenticated
//! `lark-cli mail` for Feishu Mail, and Microsoft Outlook desktop).
//!
//! Strictly read-only / in-memory with bounded timeouts and zero password prompts.
//! Never writes message bodies to disk or logs.

use std::collections::HashMap;
use std::process::Stdio;
use std::time::Duration;

use emo_proto::{
    Envelope, MessageKind, MessageView, PluginContact, PluginContactKind, PluginConversation,
    PluginConversationKind,
};
use serde_json::{Value, json};
use tokio::process::Command;
use tokio::sync::Mutex;

use crate::protocol::{CHANNEL_ID, hash_sender, now_unix_ms};

const CMD_TIMEOUT: Duration = Duration::from_secs(4);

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
async fn probe_apple_mail_accounts() -> Option<Vec<String>> {
    let running = matches!(
        tokio::time::timeout(
            Duration::from_secs(2),
            Command::new("pgrep")
                .arg("-x")
                .arg("Mail")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status(),
        )
        .await,
        Ok(Ok(st)) if st.success()
    );
    if !running
        && !(auto_launch_enabled(None)
            && is_macos_app_installed("Mail")
            && silent_background_launch("Mail").await)
    {
        return None;
    }
    let script = "var m = Application('Mail'); JSON.stringify(m.accounts().map(function(a){ return a.emailAddresses(); }).flat());";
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

async fn probe_lark_cli_mail() -> bool {
    let fut = Command::new("lark-cli")
        .args(["mail", "+folder-list"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    matches!(
        tokio::time::timeout(CMD_TIMEOUT, fut).await,
        Ok(Ok(st)) if st.success()
    )
}

#[cfg(target_os = "macos")]
async fn probe_outlook_accounts() -> Option<Vec<String>> {
    let running = matches!(
        tokio::time::timeout(
            Duration::from_secs(2),
            Command::new("pgrep")
                .arg("-x")
                .arg("Microsoft Outlook")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status(),
        )
        .await,
        Ok(Ok(st)) if st.success()
    );
    if !running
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

/// Ephemeral in-memory local mail adapter (Mail.app / lark-cli mail / Outlook).
pub struct LocalMailAdapter {
    kind: LocalMailKind,
    conversations: Mutex<Vec<PluginConversation>>,
    contacts: Mutex<Vec<PluginContact>>,
    messages: Mutex<HashMap<String, Vec<MessageView>>>,
    folders: Mutex<Vec<String>>,
    seq: Mutex<u64>,
}

impl LocalMailAdapter {
    pub fn new(kind: LocalMailKind) -> Self {
        Self {
            kind,
            conversations: Mutex::new(Vec::new()),
            contacts: Mutex::new(Vec::new()),
            messages: Mutex::new(HashMap::new()),
            folders: Mutex::new(vec![
                "INBOX".to_owned(),
                "Sent".to_owned(),
                "Archive".to_owned(),
            ]),
            seq: Mutex::new(1),
        }
    }

    pub fn kind(&self) -> LocalMailKind {
        self.kind
    }

    pub async fn list_conversations(&self, limit: Option<usize>) -> Vec<PluginConversation> {
        let mut items = self.conversations.lock().await.clone();
        if items.is_empty() {
            items.push(PluginConversation {
                conversation_id: "folder:INBOX".to_owned(),
                title: format!("{} INBOX", self.kind.display_name()),
                kind: PluginConversationKind::Direct,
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
        let needle = query.map(|q| q.trim().to_ascii_lowercase());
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
            items = items.split_off(items.len() - max);
        }
        items
    }

    pub async fn send_text(
        &self,
        to: &[String],
        cc: &[String],
        text: &str,
        reply_to: Option<&str>,
    ) -> Result<(String, i64), String> {
        if to.is_empty() || text.is_empty() {
            return Err("local mail send requires recipients and non-empty body".to_owned());
        }
        let mut seq = self.seq.lock().await;
        let id = *seq;
        *seq += 1;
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
            self.messages
                .lock()
                .await
                .entry(conv)
                .or_default()
                .push(MessageView {
                    seq: id,
                    envelope,
                    text: Some(text.to_owned()),
                });
        }
        let mut contacts = self.contacts.lock().await;
        for addr in to.iter().chain(cc.iter()) {
            let cid = format!("mailto:{addr}");
            if !contacts.iter().any(|c| c.contact_id == cid) {
                contacts.push(PluginContact {
                    contact_id: cid,
                    display_name: addr.split('@').next().unwrap_or(addr).to_owned(),
                    kind: PluginContactKind::Friend,
                    handle: Some(addr.clone()),
                });
            }
        }
        Ok((msg_id, ts))
    }

    pub async fn invoke_action(&self, action: &str, params: &Value) -> Result<Value, String> {
        match action {
            "folder_list" => Ok(json!({
                "mode": self.kind.as_str(),
                "folders": self.folders.lock().await.clone()
            })),
            "message_mark_read" => {
                let uid = params
                    .get("uid")
                    .and_then(Value::as_u64)
                    .filter(|v| *v >= 1)
                    .ok_or_else(|| {
                        "message_mark_read requires positive integer `uid`".to_owned()
                    })?;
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
}
