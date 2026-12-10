//! Priority 1 zero-relogin local Feishu reuse:
//! 1. Authenticated official `lark-cli` on the host (`im`, `contact`, `doc`, `calendar`)
//! 2. Signed-in local `Feishu.app` / `Lark.app` desktop client
//!
//! Strictly in-memory with bounded timeouts and zero shell interpolation.

use std::collections::HashMap;
use std::process::Stdio;
use std::time::Duration;

use emo_proto::{
    Envelope, MessageKind, MessageView, PluginContact, PluginContactKind, PluginConversation,
    PluginConversationKind,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::process::Command;
use tokio::sync::Mutex;

use crate::config::CHANNEL_ID;
use crate::transport::now_unix_ms;

const CLI_TIMEOUT: Duration = Duration::from_secs(6);
pub const ENV_AUTO_LAUNCH: &str = "EMO_FEISHU_AUTO_LAUNCH";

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
        tokio::time::timeout(CLI_TIMEOUT, fut).await,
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

async fn probe_lark_cli_authenticated() -> bool {
    let fut = Command::new("lark-cli")
        .args(["auth", "status"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output();
    matches!(
        tokio::time::timeout(Duration::from_secs(3), fut).await,
        Ok(Ok(out)) if out.status.success()
    )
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
    let out = tokio::time::timeout(
        CLI_TIMEOUT,
        Command::new("lark-cli")
            .args(args)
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
    serde_json::from_slice(&out.stdout).map_err(|_| "lark-cli returned non-JSON output".to_owned())
}

fn hash_sender(raw: &str) -> String {
    let mut h = Sha256::new();
    h.update(raw.as_bytes());
    format!("sha256:{}", hex::encode(h.finalize()))
}

pub struct LocalFeishuAdapter {
    kind: LocalFeishuKind,
    offline_mock: bool,
    conversations: Mutex<Vec<PluginConversation>>,
    contacts: Mutex<Vec<PluginContact>>,
    messages: Mutex<HashMap<String, Vec<MessageView>>>,
    seq: Mutex<u64>,
}

impl LocalFeishuAdapter {
    pub fn new(kind: LocalFeishuKind, offline_mock: bool) -> Self {
        Self {
            kind,
            offline_mock,
            conversations: Mutex::new(Vec::new()),
            contacts: Mutex::new(Vec::new()),
            messages: Mutex::new(HashMap::new()),
            seq: Mutex::new(1),
        }
    }

    pub fn kind(&self) -> LocalFeishuKind {
        self.kind
    }

    pub async fn list_conversations(
        &self,
        limit: Option<usize>,
    ) -> Result<Vec<PluginConversation>, String> {
        let max = limit.unwrap_or(50).min(100);
        if self.kind == LocalFeishuKind::LarkCli
            && !self.offline_mock
            && let Ok(val) = run_lark_cli(&["im", "+chats", "--as", "user", "--json"]).await
            && let Some(items) = val
                .pointer("/data/items")
                .or_else(|| val.get("items"))
                .and_then(Value::as_array)
        {
            let convs = items
                .iter()
                .take(max)
                .filter_map(|item| {
                    let id = item.get("chat_id").and_then(Value::as_str)?;
                    let title = item
                        .get("name")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(id);
                    let kind = match item.get("chat_mode").and_then(Value::as_str) {
                        Some("p2p") => PluginConversationKind::Direct,
                        _ => PluginConversationKind::Group,
                    };
                    Some(PluginConversation {
                        conversation_id: id.to_owned(),
                        title: title.to_owned(),
                        kind,
                        unread_count: 0,
                        last_activity_ms: None,
                    })
                })
                .collect();
            return Ok(convs);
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
        let max = limit.unwrap_or(50).min(200);
        let needle = query.map(|q| q.trim().to_ascii_lowercase());
        if self.kind == LocalFeishuKind::LarkCli
            && !self.offline_mock
            && let Some(q) = query.filter(|s| !s.trim().is_empty())
            && let Ok(val) = run_lark_cli(&["contact", "+search", "--query", q, "--json"]).await
            && let Some(items) = val
                .pointer("/data/items")
                .or_else(|| val.get("items"))
                .and_then(Value::as_array)
        {
            let out = items
                .iter()
                .take(max)
                .filter_map(|u| {
                    let id = u.get("open_id").and_then(Value::as_str)?;
                    let name = u.get("name").and_then(Value::as_str).unwrap_or(id);
                    Some(PluginContact {
                        contact_id: format!("user:{id}"),
                        display_name: name.to_owned(),
                        kind: PluginContactKind::Friend,
                        handle: u.get("email").and_then(Value::as_str).map(str::to_owned),
                    })
                })
                .collect();
            return Ok(out);
        }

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
        items.truncate(max);
        Ok(items)
    }

    pub async fn fetch_messages(
        &self,
        conversation_id: &str,
        limit: Option<usize>,
    ) -> Result<Vec<MessageView>, String> {
        let max = limit.unwrap_or(20).min(100);
        if self.kind == LocalFeishuKind::LarkCli
            && !self.offline_mock
            && let Ok(val) = run_lark_cli(&[
                "im",
                "+messages",
                "--as",
                "user",
                "--chat-id",
                conversation_id,
                "--json",
            ])
            .await
            && let Some(items) = val
                .pointer("/data/items")
                .or_else(|| val.get("items"))
                .and_then(Value::as_array)
        {
            let mut views = Vec::new();
            for (idx, item) in items.iter().take(max).enumerate() {
                let msg_id = item
                    .get("message_id")
                    .and_then(Value::as_str)
                    .unwrap_or("cli_msg");
                let text = item
                    .pointer("/body/content")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if text.is_empty() {
                    continue;
                }
                let sender = item
                    .pointer("/sender/id")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                let env = Envelope {
                    source: CHANNEL_ID.to_owned(),
                    conversation_id: conversation_id.to_owned(),
                    message_id: msg_id.to_owned(),
                    timestamp_ms: now_unix_ms(),
                    sender_hash: hash_sender(sender),
                    kind: MessageKind::Text,
                    size: text.len(),
                    reply_to: None,
                    mentions: Vec::new(),
                };
                if env.validate().is_ok() {
                    views.push(MessageView {
                        seq: (idx + 1) as u64,
                        envelope: env,
                        text: Some(text.to_owned()),
                    });
                }
            }
            return Ok(views);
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
            if self.kind == LocalFeishuKind::LarkCli && !self.offline_mock {
                let _ = run_lark_cli(&[
                    "im",
                    "+messages-send",
                    "--as",
                    "user",
                    "--chat-id",
                    target,
                    "--text",
                    text,
                    "--json",
                ])
                .await?;
            }
            let mut seq = self.seq.lock().await;
            let id = *seq;
            *seq += 1;
            let msg_id = format!("om_local_{id}");
            let env = Envelope {
                source: CHANNEL_ID.to_owned(),
                conversation_id: target.clone(),
                message_id: msg_id.clone(),
                timestamp_ms: ts,
                sender_hash: hash_sender("self:local"),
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
                if self.kind == LocalFeishuKind::LarkCli
                    && !self.offline_mock
                    && let Ok(val) =
                        run_lark_cli(&["docs", "+fetch", "--doc", doc_id, "--json"]).await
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
                if self.kind == LocalFeishuKind::LarkCli
                    && !self.offline_mock
                    && let Ok(val) =
                        run_lark_cli(&["docs", "+create", "--title", title, "--json"]).await
                {
                    return Ok(val);
                }
                Ok(json!({
                    "mode": self.kind.as_str(),
                    "document_id": format!("doxcn_local_{}", now_unix_ms()),
                    "title": title
                }))
            }
            "calendar_list" => {
                if self.kind == LocalFeishuKind::LarkCli
                    && !self.offline_mock
                    && let Ok(val) = run_lark_cli(&["calendar", "+agenda", "--json"]).await
                {
                    return Ok(val);
                }
                Ok(json!({
                    "mode": self.kind.as_str(),
                    "calendars": []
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
        assert_eq!(silent_launch_args("Feishu"), ["-g", "-a", "Feishu"]);
        assert_eq!(silent_launch_args("Lark"), ["-g", "-a", "Lark"]);
        assert!(auto_launch_enabled(Some(true)));
        assert!(!auto_launch_enabled(Some(false)));
    }
}
