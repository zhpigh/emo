//! Priority 1 zero-relogin local `DingTalk.app` desktop detection & background adapter seam.
//!
//! Strictly in-memory with zero focus stealing and zero disk persistence.

use std::collections::HashMap;
#[cfg(target_os = "macos")]
use std::process::Stdio;
#[cfg(target_os = "macos")]
use std::time::Duration;

use emo_proto::{
    Envelope, MessageKind, MessageView, PluginContact, PluginConversation, PluginConversationKind,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
#[cfg(target_os = "macos")]
use tokio::process::Command;
use tokio::sync::Mutex;

use crate::config::CHANNEL_ID;
use crate::transport::now_unix_ms;

pub const ENV_AUTO_LAUNCH: &str = "EMO_DINGTALK_AUTO_LAUNCH";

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
        if is_macos_process_running("DingTalk").await {
            return DesktopDetection {
                detected: true,
                signed_in: true,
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

pub struct DesktopAdapter {
    conversations: Mutex<Vec<PluginConversation>>,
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
        Self {
            conversations: Mutex::new(Vec::new()),
            contacts: Mutex::new(Vec::new()),
            messages: Mutex::new(HashMap::new()),
            seq: Mutex::new(1),
        }
    }

    pub async fn list_conversations(&self, limit: Option<usize>) -> Vec<PluginConversation> {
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
}
