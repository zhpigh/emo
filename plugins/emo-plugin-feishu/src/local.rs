//! Priority 1 zero-relogin local Feishu reuse:
//! 1. Authenticated official `lark-cli` on the host (`im`, `contact`, `docs`, `calendar`)
//! 2. Signed-in local `Feishu.app` / `Lark.app` desktop client
//!
//! Strictly in-memory with bounded timeouts, zero disk persistence, and zero shell interpolation.

use std::collections::{HashMap, HashSet, VecDeque};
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

const CLI_PROBE_TIMEOUT: Duration = Duration::from_secs(4);
const CLI_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_SEEN_IDS: usize = 2_048;
pub const ENV_AUTO_LAUNCH: &str = "EMO_FEISHU_AUTO_LAUNCH";
pub const ENV_POLL_MS: &str = "EMO_FEISHU_POLL_MS";
pub const DEFAULT_LOCAL_POLL_MS: u64 = 10_000;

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

async fn probe_lark_cli_authenticated() -> bool {
    let fut = Command::new("lark-cli")
        .args(["auth", "status", "--json"])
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
    let val: Value = serde_json::from_slice(&out.stdout)
        .map_err(|_| "lark-cli returned non-JSON output".to_owned())?;
    if val.get("ok").and_then(Value::as_bool) == Some(false) {
        return Err("lark-cli returned ok=false".to_owned());
    }
    Ok(val)
}

fn hash_sender(raw: &str) -> String {
    let mut h = Sha256::new();
    h.update(raw.as_bytes());
    format!("sha256:{}", hex::encode(h.finalize()))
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
    if raw.is_empty() {
        return String::new();
    }
    if raw.starts_with('{')
        && let Ok(parsed) = serde_json::from_str::<Value>(raw)
    {
        if let Some(txt) = parsed.get("text").and_then(Value::as_str) {
            return txt.trim().to_owned();
        }
        if let Some(title) = parsed.get("title").and_then(Value::as_str)
            && !title.trim().is_empty()
        {
            return title.trim().to_owned();
        }
    }
    raw.to_owned()
}

/// Parse `lark-cli im +chat-list` JSON into `PluginConversation` entries.
pub fn parse_lark_chat_list(
    val: &Value,
    p2p_names: &HashMap<String, String>,
    max: usize,
) -> Vec<PluginConversation> {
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
            Some(PluginConversation {
                conversation_id: id.to_owned(),
                title,
                kind,
                unread_count: 0,
                last_activity_ms,
            })
        })
        .collect()
}

/// Parse `lark-cli contact +search-user` JSON into `PluginContact` entries and `(p2p_chat_id, name)` pairs.
pub fn parse_lark_contact_list(
    val: &Value,
    max: usize,
) -> (Vec<PluginContact>, Vec<(String, String)>) {
    let items = val
        .pointer("/data/users")
        .or_else(|| val.pointer("/data/items"))
        .or_else(|| val.get("users"))
        .or_else(|| val.get("items"))
        .and_then(Value::as_array);
    let Some(items) = items else {
        return (Vec::new(), Vec::new());
    };
    let mut contacts = Vec::new();
    let mut p2p_pairs = Vec::new();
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
        if let Some(p2p) = u
            .get("p2p_chat_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            p2p_pairs.push((p2p.to_owned(), name.to_owned()));
        }
        contacts.push(PluginContact {
            contact_id: format!("user:{id}"),
            display_name: name.to_owned(),
            kind: PluginContactKind::Friend,
            handle,
        });
    }
    (contacts, p2p_pairs)
}

/// Parse `lark-cli im +chat-messages-list` JSON into chronological `MessageView` items.
pub fn parse_lark_messages(val: &Value, conversation_id: &str, max: usize) -> Vec<MessageView> {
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
        let sender = item
            .pointer("/sender/id")
            .or_else(|| item.pointer("/sender/open_id"))
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("unknown");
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
            sender_hash: hash_sender(sender),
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
            messages: Mutex::new(HashMap::new()),
            seen: Mutex::new(SeenMessageRing::new()),
            seq: Mutex::new(1),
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
                let convs = parse_lark_chat_list(&val, &names, max);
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
                let (contacts, p2p_pairs) = parse_lark_contact_list(&val, max);
                if !p2p_pairs.is_empty() {
                    let mut map = self.p2p_names.lock().await;
                    for (chat_id, name) in p2p_pairs {
                        map.insert(chat_id, name);
                    }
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
                let views = parse_lark_messages(&val, conversation_id, max);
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
}
