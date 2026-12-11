//! Standard Bidirectional Harness-as-Channel Plugin (Channel Plugin Protocol v1).
//!
//! Bridges local AI Harness sessions (`codex`, `claude-code`, `gemini`, `antigravity`,
//! or any generic NDJSON bridge endpoint) onto the emo Universal Conversation Bus.
//!
//! Hard invariants:
//! - Strictly zero message bodies persisted to disk (bounded RAM ring only, wiped via `Zeroizing`).
//! - Loopback-only / local Unix-domain socket bridge connections; never listens publicly or connects off-host.
//! - Speaks frozen Channel Plugin Protocol v1 NDJSON over stdin/stdout.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
#[cfg(target_os = "macos")]
use std::ffi::CString;
#[cfg(target_os = "macos")]
use std::ffi::c_char;
use std::io::{self, BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use emo_proto::{
    Envelope, HostToPlugin, MessageKind, MessageView, PROTOCOL_VERSION, PluginActionSpec,
    PluginContact, PluginContactKind, PluginConversation, PluginConversationKind, PluginToHost,
    encode_avatar_data_uri, sanitize_avatar_data_uri,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

const MAX_HISTORY_PER_CONV: usize = 200;
const MAX_TOTAL_HISTORY: usize = 1000;
const BRIDGE_ACK_TIMEOUT: Duration = Duration::from_secs(5);
const DISCOVERY_TTL: Duration = Duration::from_millis(1500);

#[cfg(target_os = "macos")]
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
struct EmoHarnessWindowC {
    found: i32,
    exact_match: i32,
    accessibility_granted: i32,
    screen_locked: i32,
    app_pid: i32,
    window_id: u32,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn emo_harness_find_and_raise_window(
        app_name: *const c_char,
        pid: i32,
        title_hint: *const c_char,
        workspace_hint: *const c_char,
        do_raise: i32,
        out: *mut EmoHarnessWindowC,
    );
    fn emo_harness_activate_app(app_name: *const c_char, pid: i32) -> i32;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum LocateTargetKind {
    Conversation,
    Contact,
    GroupOwner,
}

impl LocateTargetKind {
    fn parse(raw: &str) -> Result<Self, String> {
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
enum LocatePrecision {
    ExactWindow,
    WindowFallback,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
struct ScreenRect {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionOrigin {
    Manual,
    Bridge,
    DiscoveredLocal,
}

#[derive(Debug, Clone)]
struct DiscoveredSession {
    session_id: String,
    title: String,
    harness: String,
    model: String,
    pid: Option<i32>,
    host_app: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HarnessMode {
    Auto,
    Local,
    Bridge,
}

impl HarnessMode {
    fn from_env() -> Self {
        match std::env::var("EMO_HARNESS_MODE")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "bridge" => Self::Bridge,
            "local" => Self::Local,
            _ => Self::Auto,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum BridgeEndpoint {
    #[cfg(unix)]
    Unix(PathBuf),
    LoopbackTcp(SocketAddr),
}

#[derive(Debug, Clone)]
struct RamMessage {
    seq: u64,
    envelope: Envelope,
    text: Zeroizing<String>,
}

impl RamMessage {
    fn to_view(&self) -> MessageView {
        MessageView {
            seq: self.seq,
            envelope: self.envelope.clone(),
            text: Some(self.text.to_string()),
        }
    }
}

#[derive(Debug, Clone)]
struct SessionRecord {
    session_id: String,
    title: String,
    harness: String,
    model: String,
    kind: PluginConversationKind,
    unread_count: u32,
    last_activity_ms: i64,
    interrupted_count: u32,
    origin: SessionOrigin,
    pid: Option<i32>,
    host_app: Option<String>,
}

#[derive(Default)]
struct HarnessState {
    sessions: BTreeMap<String, SessionRecord>,
    contacts: BTreeMap<String, PluginContact>,
    /// Bounded RAM-only message ring keyed by `conversation_id`. Never written to disk.
    history: BTreeMap<String, VecDeque<RamMessage>>,
    total_history: usize,
    /// Tracks FIFO order of `(conversation_id, seq)` for global RAM cap eviction.
    history_order: VecDeque<(String, u64)>,
}

impl HarnessState {
    fn upsert_session(
        &mut self,
        session_id: String,
        title: Option<String>,
        harness: Option<String>,
        model: Option<String>,
        kind: Option<PluginConversationKind>,
        now_ms: i64,
    ) -> SessionRecord {
        self.upsert_session_with_meta(
            session_id,
            title,
            harness,
            model,
            kind,
            now_ms,
            SessionOrigin::Manual,
            None,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn upsert_session_with_meta(
        &mut self,
        session_id: String,
        title: Option<String>,
        harness: Option<String>,
        model: Option<String>,
        kind: Option<PluginConversationKind>,
        now_ms: i64,
        origin: SessionOrigin,
        pid: Option<i32>,
        host_app: Option<String>,
    ) -> SessionRecord {
        let entry = self
            .sessions
            .entry(session_id.clone())
            .or_insert_with(|| SessionRecord {
                session_id: session_id.clone(),
                title: title.clone().unwrap_or_else(|| session_id.clone()),
                harness: harness.clone().unwrap_or_else(|| "harness".into()),
                model: model.clone().unwrap_or_default(),
                kind: kind.unwrap_or(PluginConversationKind::Direct),
                unread_count: 0,
                last_activity_ms: now_ms,
                interrupted_count: 0,
                origin,
                pid,
                host_app: host_app.clone(),
            });
        if let Some(t) = title
            && !t.trim().is_empty()
        {
            entry.title = t;
        }
        if let Some(h) = harness
            && !h.trim().is_empty()
        {
            entry.harness = h;
        }
        if let Some(m) = model
            && !m.trim().is_empty()
        {
            entry.model = m;
        }
        if let Some(k) = kind {
            entry.kind = k;
        }
        if pid.is_some() {
            entry.pid = pid;
        }
        if host_app.is_some() {
            entry.host_app = host_app;
        }
        if origin == SessionOrigin::Bridge {
            entry.origin = SessionOrigin::Bridge;
        }
        entry.last_activity_ms = entry.last_activity_ms.max(now_ms);
        let rec = entry.clone();

        // Keep contacts directory synchronized with active Harness sessions.
        let handle = if rec.model.is_empty() {
            Some(rec.harness.clone())
        } else {
            Some(format!("{}/{}", rec.harness, rec.model))
        };
        let contact_kind = match rec.kind {
            PluginConversationKind::Group | PluginConversationKind::Channel => {
                PluginContactKind::Group
            }
            PluginConversationKind::Direct => PluginContactKind::Friend,
        };
        let avatar = harness_family_avatar_uri(&rec.harness, rec.host_app.as_deref());
        self.contacts
            .entry(rec.session_id.clone())
            .and_modify(|c| {
                c.display_name = rec.title.clone();
                c.kind = contact_kind;
                c.handle = handle.clone();
                if c.avatar.is_none() {
                    c.avatar = avatar.clone();
                }
            })
            .or_insert_with(|| PluginContact {
                contact_id: rec.session_id.clone(),
                display_name: rec.title.clone(),
                kind: contact_kind,
                handle,
                avatar,
            });

        rec
    }

    fn sync_discovered_local(&mut self, discovered: Vec<DiscoveredSession>, now_ms: i64) {
        let fresh_ids: HashSet<String> = discovered.iter().map(|d| d.session_id.clone()).collect();
        let stale_ids: Vec<String> = self
            .sessions
            .iter()
            .filter(|(id, rec)| {
                rec.origin == SessionOrigin::DiscoveredLocal && !fresh_ids.contains(*id)
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in stale_ids {
            self.sessions.remove(&id);
            self.contacts.remove(&id);
        }
        for d in discovered {
            // Never overwrite an active bridged or manually spawned session with the same id.
            if self
                .sessions
                .get(&d.session_id)
                .is_some_and(|existing| existing.origin != SessionOrigin::DiscoveredLocal)
            {
                continue;
            }
            self.upsert_session_with_meta(
                d.session_id,
                Some(d.title),
                Some(d.harness),
                (!d.model.is_empty()).then_some(d.model),
                Some(PluginConversationKind::Direct),
                now_ms,
                SessionOrigin::DiscoveredLocal,
                d.pid,
                d.host_app,
            );
        }
    }

    fn find_session_for_locate(
        &self,
        target_id: Option<&str>,
        display_name: Option<&str>,
    ) -> Option<SessionRecord> {
        if let Some(tid) = target_id
            && let Some(rec) = self.sessions.get(tid)
        {
            return Some(rec.clone());
        }
        if let Some(name) = display_name {
            let needle = name.trim().to_ascii_lowercase();
            if !needle.is_empty() {
                if let Some(rec) = self
                    .sessions
                    .values()
                    .find(|s| s.title.to_ascii_lowercase() == needle)
                {
                    return Some(rec.clone());
                }
                if let Some(rec) = self.sessions.values().find(|s| {
                    s.title.to_ascii_lowercase().contains(&needle)
                        || s.harness.to_ascii_lowercase() == needle
                }) {
                    return Some(rec.clone());
                }
            }
        }
        None
    }

    fn upsert_contact(&mut self, contact: PluginContact) {
        self.contacts.insert(contact.contact_id.clone(), contact);
    }

    fn push_message(&mut self, seq: u64, envelope: Envelope, text: String) {
        let conv_id = envelope.conversation_id.clone();
        let queue = self.history.entry(conv_id.clone()).or_default();
        queue.push_back(RamMessage {
            seq,
            envelope,
            text: Zeroizing::new(text),
        });
        self.history_order.push_back((conv_id.clone(), seq));
        self.total_history += 1;

        while queue.len() > MAX_HISTORY_PER_CONV {
            queue.pop_front();
            self.total_history = self.total_history.saturating_sub(1);
        }

        while self.total_history > MAX_TOTAL_HISTORY {
            let Some((old_conv, old_seq)) = self.history_order.pop_front() else {
                break;
            };
            if let Some(q) = self.history.get_mut(&old_conv)
                && q.front().is_some_and(|m| m.seq == old_seq)
            {
                q.pop_front();
                self.total_history = self.total_history.saturating_sub(1);
            }
        }
    }

    fn list_conversations(&self, limit: Option<usize>) -> Vec<PluginConversation> {
        let mut out: Vec<PluginConversation> = self
            .sessions
            .values()
            .map(|s| PluginConversation {
                conversation_id: s.session_id.clone(),
                title: s.title.clone(),
                kind: s.kind,
                unread_count: s.unread_count,
                last_activity_ms: Some(s.last_activity_ms),
                avatar: harness_family_avatar_uri(&s.harness, s.host_app.as_deref()),
                owner_name: None,
                owner_avatar: None,
            })
            .collect();
        out.sort_by(|a, b| {
            b.last_activity_ms
                .unwrap_or(0)
                .cmp(&a.last_activity_ms.unwrap_or(0))
                .then_with(|| a.conversation_id.cmp(&b.conversation_id))
        });
        if let Some(lim) = limit {
            out.truncate(lim);
        }
        out
    }

    fn list_contacts(&self, query: Option<&str>, limit: Option<usize>) -> Vec<PluginContact> {
        let q_low = query.map(|q| q.trim().to_ascii_lowercase());
        let mut out: Vec<PluginContact> = self
            .contacts
            .values()
            .filter(|c| match q_low.as_deref() {
                Some(q) if !q.is_empty() => {
                    c.display_name.to_ascii_lowercase().contains(q)
                        || c.contact_id.to_ascii_lowercase().contains(q)
                        || c.handle
                            .as_deref()
                            .is_some_and(|h| h.to_ascii_lowercase().contains(q))
                }
                _ => true,
            })
            .cloned()
            .collect();
        if let Some(lim) = limit {
            out.truncate(lim);
        }
        out
    }

    fn fetch_messages(&self, conversation_id: &str, limit: Option<usize>) -> Vec<MessageView> {
        let Some(queue) = self.history.get(conversation_id) else {
            return Vec::new();
        };
        let mut views: Vec<MessageView> = queue.iter().map(RamMessage::to_view).collect();
        if let Some(lim) = limit
            && views.len() > lim
        {
            views = views.split_off(views.len() - lim);
        }
        views
    }
}

/// Frames sent from `emo-plugin-harness` -> external Harness bridge.
#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum PluginToBridge {
    Hello {
        protocol_version: u32,
        plugin_id: String,
        channel_id: String,
    },
    Send {
        request_id: String,
        conversation_id: String,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reply_to: Option<String>,
    },
    Action {
        request_id: String,
        action: String,
        params: Value,
    },
}

/// Frames received from external Harness bridge -> `emo-plugin-harness`.
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum BridgeToPlugin {
    Hello {
        #[serde(default)]
        harness: Option<String>,
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        sessions: Vec<BridgeSessionInfo>,
        #[serde(default)]
        contacts: Vec<PluginContact>,
    },
    SessionUpsert {
        session_id: String,
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        harness: Option<String>,
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        kind: Option<PluginConversationKind>,
    },
    ContactUpsert {
        contact_id: String,
        display_name: String,
        #[serde(default = "default_contact_kind")]
        kind: PluginContactKind,
        #[serde(default)]
        handle: Option<String>,
        #[serde(default)]
        avatar: Option<String>,
    },
    Inbound {
        conversation_id: String,
        #[serde(default)]
        sender: Option<String>,
        text: String,
        #[serde(default)]
        message_id: Option<String>,
        #[serde(default)]
        timestamp_ms: Option<i64>,
        #[serde(default)]
        reply_to: Option<String>,
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        harness: Option<String>,
        #[serde(default)]
        model: Option<String>,
    },
    SendAck {
        request_id: String,
        ok: bool,
        #[serde(default)]
        message_id: Option<String>,
        #[serde(default)]
        timestamp_ms: Option<i64>,
        #[serde(default)]
        error: Option<String>,
    },
    ActionResult {
        request_id: String,
        ok: bool,
        #[serde(default)]
        data: Option<Value>,
        #[serde(default)]
        error: Option<String>,
    },
}

#[derive(Debug, Deserialize)]
struct BridgeSessionInfo {
    session_id: String,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    harness: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    kind: Option<PluginConversationKind>,
}

fn default_contact_kind() -> PluginContactKind {
    PluginContactKind::Friend
}

#[derive(Debug)]
struct BridgeSendAck {
    ok: bool,
    message_id: Option<String>,
    timestamp_ms: Option<i64>,
    error: Option<String>,
}

#[derive(Debug)]
struct BridgeActionReply {
    ok: bool,
    data: Option<Value>,
    error: Option<String>,
}

struct BridgeClient {
    tx: Mutex<Option<mpsc::Sender<String>>>,
    connected: Arc<AtomicBool>,
    pending_sends: Arc<Mutex<HashMap<String, mpsc::Sender<BridgeSendAck>>>>,
    pending_actions: Arc<Mutex<HashMap<String, mpsc::Sender<BridgeActionReply>>>>,
}

impl BridgeClient {
    fn new() -> Self {
        Self {
            tx: Mutex::new(None),
            connected: Arc::new(AtomicBool::new(false)),
            pending_sends: Arc::new(Mutex::new(HashMap::new())),
            pending_actions: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Relaxed)
    }

    fn send_frame(&self, frame: &PluginToBridge) -> Result<(), String> {
        let mut line = serde_json::to_string(frame).map_err(|e| e.to_string())?;
        line.push('\n');
        let guard = self.tx.lock().expect("bridge tx lock poisoned");
        let Some(tx) = guard.as_ref() else {
            return Err("harness bridge not connected".into());
        };
        tx.send(line)
            .map_err(|_| "harness bridge channel closed".to_string())
    }

    fn send_message(
        &self,
        request_id: &str,
        conversation_id: &str,
        text: &str,
        reply_to: Option<String>,
    ) -> Result<BridgeSendAck, String> {
        let (ack_tx, ack_rx) = mpsc::channel();
        self.pending_sends
            .lock()
            .expect("pending_sends lock poisoned")
            .insert(request_id.to_string(), ack_tx);

        if let Err(err) = self.send_frame(&PluginToBridge::Send {
            request_id: request_id.to_string(),
            conversation_id: conversation_id.to_string(),
            text: text.to_string(),
            reply_to,
        }) {
            self.pending_sends
                .lock()
                .expect("pending_sends lock poisoned")
                .remove(request_id);
            return Err(err);
        }

        match ack_rx.recv_timeout(BRIDGE_ACK_TIMEOUT) {
            Ok(ack) => Ok(ack),
            Err(_) => {
                self.pending_sends
                    .lock()
                    .expect("pending_sends lock poisoned")
                    .remove(request_id);
                Err("timed out waiting for harness bridge send_ack".into())
            }
        }
    }

    fn invoke_action(
        &self,
        request_id: &str,
        action: &str,
        params: Value,
    ) -> Result<BridgeActionReply, String> {
        let (rep_tx, rep_rx) = mpsc::channel();
        self.pending_actions
            .lock()
            .expect("pending_actions lock poisoned")
            .insert(request_id.to_string(), rep_tx);

        if let Err(err) = self.send_frame(&PluginToBridge::Action {
            request_id: request_id.to_string(),
            action: action.to_string(),
            params,
        }) {
            self.pending_actions
                .lock()
                .expect("pending_actions lock poisoned")
                .remove(request_id);
            return Err(err);
        }

        match rep_rx.recv_timeout(BRIDGE_ACK_TIMEOUT) {
            Ok(rep) => Ok(rep),
            Err(_) => {
                self.pending_actions
                    .lock()
                    .expect("pending_actions lock poisoned")
                    .remove(request_id);
                Err("timed out waiting for harness bridge action_result".into())
            }
        }
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn hash_sender(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "harness-session".to_string();
    }
    if trimmed.len() <= 64 && !trimmed.chars().any(char::is_control) {
        return trimmed.to_string();
    }
    let mut hasher = Sha256::new();
    hasher.update(trimmed.as_bytes());
    format!("sha256:{}", hex::encode(hasher.finalize()))
}

fn infer_slug_from_argv() -> Option<String> {
    std::env::args()
        .next()
        .and_then(|arg| {
            Path::new(&arg)
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.strip_prefix("emo-plugin-"))
                .map(ToOwned::to_owned)
        })
        .filter(|s| !s.is_empty())
}

fn resolve_identity() -> (String, String, String) {
    let channel_id = std::env::var("EMO_HARNESS_CHANNEL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(infer_slug_from_argv)
        .unwrap_or_else(|| "harness".to_string());

    let plugin_id = std::env::var("EMO_HARNESS_PLUGIN_ID")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| channel_id.clone());

    let display_name = std::env::var("EMO_HARNESS_DISPLAY_NAME")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| default_display_name(&channel_id));

    (plugin_id, channel_id, display_name)
}

fn default_display_name(slug: &str) -> String {
    match slug {
        "codex" => "Codex".into(),
        "claude-code" => "Claude Code".into(),
        "gemini" => "Gemini".into(),
        "antigravity" => "Antigravity".into(),
        "orca" => "Orca".into(),
        "cursor" => "Cursor".into(),
        "harness" => "AI Harness".into(),
        other => other.to_string(),
    }
}

/// Minimalist flat-2D Swiss geometric SVG avatar (< 1 KiB) per AI Harness family,
/// encoded as a validated `data:image/svg+xml;base64,...` URI strictly in RAM.
fn harness_family_avatar_uri(harness: &str, host_app: Option<&str>) -> Option<String> {
    let family = resolve_harness_family(harness, host_app);
    let svg: &'static str = match family {
        // Antigravity: cobalt circle + ascending geometric delta & orbital dot
        "antigravity" => {
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64"><circle cx="32" cy="32" r="32" fill="#2563EB"/><path d="M32 16L48 45H39.5L32 31L24.5 45H16L32 16Z" fill="#FFFFFF"/><circle cx="32" cy="43" r="3.5" fill="#93C5FD"/></svg>"##
        }
        // Codex: obsidian circle + flat geometric terminal chevron & bar
        "codex" => {
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64"><circle cx="32" cy="32" r="32" fill="#18181B"/><path d="M19 22L31 32L19 42" fill="none" stroke="#FFFFFF" stroke-width="5" stroke-linecap="round" stroke-linejoin="round"/><line x1="34" y1="42" x2="46" y2="42" stroke="#34D399" stroke-width="5" stroke-linecap="round"/></svg>"##
        }
        // Claude Code: terracotta circle + crisp 8-point Swiss sunburst spark
        "claude-code" => {
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64"><circle cx="32" cy="32" r="32" fill="#C86A4B"/><g stroke="#FFFFFF" stroke-width="4.4" stroke-linecap="round"><line x1="32" y1="15" x2="32" y2="49"/><line x1="15" y1="32" x2="49" y2="32"/><line x1="20" y1="20" x2="44" y2="44"/><line x1="44" y1="20" x2="20" y2="44"/></g><circle cx="32" cy="32" r="4.5" fill="#C86A4B"/></svg>"##
        }
        // Gemini: sapphire circle + crisp flat 4-point star
        "gemini" => {
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64"><circle cx="32" cy="32" r="32" fill="#3B82F6"/><path d="M32 13C34.2 24.4 39.6 29.8 51 32C39.6 34.2 34.2 39.6 32 51C29.8 39.6 24.4 34.2 13 32C24.4 29.8 29.8 24.4 32 13Z" fill="#FFFFFF"/></svg>"##
        }
        // Orca: deep teal circle + flat dual geometric interlock waves
        "orca" => {
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64"><circle cx="32" cy="32" r="32" fill="#0D9488"/><path d="M17 37C17 26.5 24 19 35 19C41.5 19 46 22 47 26.5C41.5 26 37 29 35.5 34C34 39 29.5 44 21 44C18.5 44 17 41 17 37Z" fill="#FFFFFF"/><circle cx="39" cy="39" r="5" fill="#99F6E4"/></svg>"##
        }
        // Cursor: slate graphite circle + clean geometric cursor arrow
        "cursor" => {
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64"><circle cx="32" cy="32" r="32" fill="#27272A"/><polygon points="22,16 46,32 33,35 28,48" fill="#FFFFFF"/></svg>"##
        }
        // Generic AI Harness: cool slate circle + geometric diamond node
        _ => {
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64"><circle cx="32" cy="32" r="32" fill="#475569"/><rect x="21" y="21" width="22" height="22" rx="5" fill="none" stroke="#FFFFFF" stroke-width="4"/><circle cx="32" cy="32" r="4.5" fill="#FFFFFF"/></svg>"##
        }
    };
    encode_avatar_data_uri("image/svg+xml", svg.as_bytes())
}

fn resolve_harness_family(harness: &str, host_app: Option<&str>) -> &'static str {
    let h = harness.trim().to_ascii_lowercase();
    if h.contains("antigravity") || h == "agy" {
        return "antigravity";
    }
    if h.contains("codex") {
        return "codex";
    }
    if h.contains("claude") {
        return "claude-code";
    }
    if h.contains("gemini") {
        return "gemini";
    }
    if h.contains("cursor") {
        return "cursor";
    }
    if h.contains("orca") {
        return "orca";
    }
    if let Some(app) = host_app {
        let a = app.trim().to_ascii_lowercase();
        if a.contains("orca") {
            return "orca";
        }
        if a.contains("cursor") {
            return "cursor";
        }
        if a.contains("antigravity") {
            return "antigravity";
        }
    }
    "harness"
}

/// Extract ONLY a safe directory basename from workspace flags (`--cwd`, `-C`, `--workspace`, `--dir`).
/// Never exposes full paths, prompts, or user arguments.
fn extract_safe_workspace_basename(args: &str) -> Option<String> {
    let tokens: Vec<&str> = args.split_whitespace().collect();
    for (idx, tok) in tokens.iter().enumerate() {
        let raw_path = tok
            .strip_prefix("--cwd=")
            .or_else(|| tok.strip_prefix("--workspace="))
            .or_else(|| tok.strip_prefix("--workspace-dir="))
            .or_else(|| tok.strip_prefix("--dir="))
            .or_else(|| {
                if matches!(
                    *tok,
                    "--cwd" | "-C" | "--workspace" | "--workspace-dir" | "--dir"
                ) {
                    tokens.get(idx + 1).copied()
                } else {
                    None
                }
            });
        if let Some(p) = raw_path {
            let trimmed = p.trim_matches(['"', '\'']).trim_end_matches('/');
            let base = Path::new(trimmed)
                .file_name()
                .and_then(|n| n.to_str())
                .map(str::trim)
                .unwrap_or("");
            if (2..=40).contains(&base.len())
                && !base.starts_with('.')
                && base
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
            {
                return Some(base.to_owned());
            }
        }
    }
    None
}

fn clean_bridge_session_title(harness: &str, stem: &str) -> String {
    let disp = default_display_name(harness);
    let slug = sanitize_slug(stem);
    let trimmed_suffix = slug
        .strip_prefix(harness)
        .or_else(|| slug.strip_prefix(&harness.replace('-', "_")))
        .unwrap_or(&slug)
        .trim_matches(['-', '_', '.']);
    if trimmed_suffix.is_empty()
        || trimmed_suffix.eq_ignore_ascii_case("bridge")
        || trimmed_suffix.eq_ignore_ascii_case("sock")
    {
        disp
    } else {
        format!("{disp} · {trimmed_suffix}")
    }
}

fn parse_loopback_bridge_addr(raw: &str) -> Result<SocketAddr, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("empty bridge address".into());
    }
    let addrs: Vec<SocketAddr> = trimmed
        .to_socket_addrs()
        .map_err(|e| format!("invalid bridge address `{trimmed}`: {e}"))?
        .collect();
    if addrs.is_empty() {
        return Err(format!("could not resolve bridge address `{trimmed}`"));
    }
    for addr in &addrs {
        if !addr.ip().is_loopback() {
            return Err(format!(
                "refusing non-loopback bridge address `{addr}` (only 127.0.0.1 / ::1 permitted)"
            ));
        }
    }
    Ok(addrs[0])
}

fn discover_bridge_endpoint(
    mode: HarnessMode,
    channel_id: &str,
) -> Result<Option<BridgeEndpoint>, String> {
    #[cfg(unix)]
    if let Ok(sock) = std::env::var("EMO_HARNESS_BRIDGE_SOCK")
        && !sock.trim().is_empty()
    {
        return Ok(Some(BridgeEndpoint::Unix(PathBuf::from(sock.trim()))));
    }
    if let Ok(addr) = std::env::var("EMO_HARNESS_BRIDGE_ADDR")
        && !addr.trim().is_empty()
    {
        return Ok(Some(BridgeEndpoint::LoopbackTcp(
            parse_loopback_bridge_addr(&addr)?,
        )));
    }

    if mode == HarnessMode::Bridge {
        return Err(
            "EMO_HARNESS_MODE=bridge requires EMO_HARNESS_BRIDGE_SOCK or EMO_HARNESS_BRIDGE_ADDR"
                .into(),
        );
    }

    if mode == HarnessMode::Local {
        return Ok(None);
    }

    // Auto mode: scan local discovery directories for a live, connectable `*.sock` NDJSON bridge.
    #[cfg(not(unix))]
    let _ = channel_id;
    #[cfg(unix)]
    {
        use std::os::unix::net::UnixStream;
        let mut candidates = discover_socket_paths();
        // Prefer a socket whose filename matches the configured channel slug when scoped.
        if channel_id != "harness" {
            candidates.sort_by_key(|p| {
                let stem = p
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if classify_harness_from_socket_stem(&stem) == channel_id {
                    0u8
                } else {
                    1u8
                }
            });
        }
        for sock in candidates {
            if UnixStream::connect(&sock).is_ok() {
                return Ok(Some(BridgeEndpoint::Unix(sock)));
            }
        }
    }

    Ok(None)
}

#[cfg(unix)]
fn discovery_dirs() -> Vec<PathBuf> {
    if let Ok(raw) = std::env::var("EMO_HARNESS_DISCOVERY_DIRS")
        && !raw.trim().is_empty()
    {
        return raw
            .split(':')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .collect();
    }
    let mut dirs = Vec::new();
    if let Ok(emo_home) = std::env::var("EMO_HOME")
        && !emo_home.trim().is_empty()
    {
        dirs.push(PathBuf::from(emo_home.trim()).join("run/harness"));
    }
    if let Ok(home) = std::env::var("HOME")
        && !home.trim().is_empty()
    {
        let h = PathBuf::from(home.trim());
        let run_harness = h.join(".emo/run/harness");
        if !dirs.contains(&run_harness) {
            dirs.push(run_harness);
        }
        let legacy = h.join(".emo/harness-bridges");
        if !dirs.contains(&legacy) {
            dirs.push(legacy);
        }
    }
    dirs
}

#[cfg(unix)]
fn discover_socket_paths() -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    let mut socks = Vec::new();
    for dir in discovery_dirs() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut dir_socks: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("sock"))
            .collect();
        dir_socks.sort();
        for p in dir_socks {
            if seen.insert(p.clone()) {
                socks.push(p);
            }
        }
    }
    socks
}

#[derive(Debug, Clone)]
struct PsProcess {
    pid: i32,
    ppid: i32,
    comm: String,
    args: String,
}

fn parse_ps_output(raw: &str) -> Vec<PsProcess> {
    let mut out = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let Some(pid_s) = parts.next() else {
            continue;
        };
        let Some(ppid_s) = parts.next() else {
            continue;
        };
        let Ok(pid) = pid_s.parse::<i32>() else {
            continue;
        };
        let Ok(ppid) = ppid_s.parse::<i32>() else {
            continue;
        };
        let Some(comm) = parts.next() else {
            continue;
        };
        let rest: Vec<&str> = parts.collect();
        let args = if rest.is_empty() {
            comm.to_owned()
        } else {
            rest.join(" ")
        };
        out.push(PsProcess {
            pid,
            ppid,
            comm: comm.to_owned(),
            args,
        });
    }
    out
}

fn basename_lower(path_like: &str) -> String {
    let cleaned = path_like.trim_matches(['"', '\'']);
    Path::new(cleaned)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(cleaned)
        .to_ascii_lowercase()
}

fn classify_harness_process(comm: &str, args: &str) -> Option<&'static str> {
    let comm_base = basename_lower(comm);
    let args_low = args.to_ascii_lowercase();

    // Never classify emo itself, build tools, shells, or inspectors as AI Harness sessions.
    if comm_base.starts_with("emo-")
        || matches!(
            comm_base.as_str(),
            "emo" | "ps" | "pgrep" | "grep" | "rg" | "cargo" | "rustc" | "sh" | "zsh" | "bash"
        )
        || args_low.contains("emo-plugin-harness")
        || args_low.contains("emo-daemon")
    {
        return None;
    }

    let first_tok = args.split_whitespace().next().map(basename_lower);
    let second_tok = args.split_whitespace().nth(1).map(basename_lower);

    // 1. Codex
    if matches!(comm_base.as_str(), "codex" | "codex-cli")
        || matches!(first_tok.as_deref(), Some("codex" | "codex-cli"))
        || (matches!(comm_base.as_str(), "node" | "bun" | "deno")
            && (matches!(second_tok.as_deref(), Some("codex" | "codex-cli"))
                || args_low.contains("@openai/codex")
                || args_low.contains("/bin/codex")))
    {
        return Some("codex");
    }

    // 2. Claude Code
    if matches!(comm_base.as_str(), "claude" | "claude-code")
        || matches!(first_tok.as_deref(), Some("claude" | "claude-code"))
        || (matches!(comm_base.as_str(), "node" | "bun" | "deno")
            && (matches!(second_tok.as_deref(), Some("claude" | "claude-code"))
                || args_low.contains("@anthropic-ai/claude-code")
                || args_low.contains("/claude-code")
                || args_low.contains("/bin/claude")))
    {
        return Some("claude-code");
    }

    // 3. Gemini CLI
    if matches!(comm_base.as_str(), "gemini" | "gemini-cli")
        || matches!(first_tok.as_deref(), Some("gemini" | "gemini-cli"))
        || (matches!(comm_base.as_str(), "node" | "bun" | "deno")
            && (matches!(second_tok.as_deref(), Some("gemini" | "gemini-cli"))
                || args_low.contains("@google/gemini-cli")
                || args_low.contains("/gemini-cli")
                || args_low.contains("/bin/gemini")))
    {
        return Some("gemini");
    }

    // 4. Antigravity / Orca agy runtime
    if matches!(comm_base.as_str(), "antigravity" | "agy")
        || matches!(first_tok.as_deref(), Some("antigravity" | "agy"))
        || (comm_base.starts_with("language_server")
            && (args_low.contains("antigravity") || args_low.contains("agy-sessions")))
        || (matches!(comm_base.as_str(), "node" | "bun" | "deno")
            && (args_low.contains("antigravity") || args_low.contains("agy-sessions")))
    {
        return Some("antigravity");
    }

    // 5. Cursor Agent CLI
    if matches!(comm_base.as_str(), "cursor-agent" | "agent") && args_low.contains("cursor") {
        return Some("cursor");
    }

    None
}

/// Extract ONLY a safe model slug from `--model <slug>` or `-m <slug>`.
/// Never extracts prompts, file paths, or arbitrary CLI arguments.
fn extract_safe_model_arg(args: &str) -> Option<String> {
    let tokens: Vec<&str> = args.split_whitespace().collect();
    for (idx, tok) in tokens.iter().enumerate() {
        let candidate = if let Some(val) = tok.strip_prefix("--model=") {
            Some(val)
        } else if matches!(*tok, "--model" | "-m") {
            tokens.get(idx + 1).copied()
        } else {
            None
        };
        if let Some(raw) = candidate {
            if raw.contains('"') || raw.contains('\'') {
                continue;
            }
            if (2..=64).contains(&raw.len())
                && !raw.starts_with('-')
                && raw.bytes().all(|b| {
                    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':' | b'/')
                })
            {
                return Some(raw.to_owned());
            }
        }
    }
    None
}

fn match_known_host_app(text: &str) -> Option<&'static str> {
    let low = text.to_ascii_lowercase();
    if low.contains("orca.app") || basename_lower(text) == "orca" {
        return Some("Orca");
    }
    if low.contains("antigravity.app") || basename_lower(text) == "antigravity" {
        return Some("Antigravity");
    }
    if low.contains("cursor.app") || basename_lower(text) == "cursor" {
        return Some("Cursor");
    }
    if low.contains("visual studio code.app")
        || low.contains("code helper")
        || basename_lower(text) == "code"
    {
        return Some("Visual Studio Code");
    }
    if low.contains("iterm2.app") || low.contains("iterm.app") || basename_lower(text) == "iterm2" {
        return Some("iTerm2");
    }
    if low.contains("ghostty.app") || basename_lower(text) == "ghostty" {
        return Some("Ghostty");
    }
    if low.contains("wezterm.app") || basename_lower(text) == "wezterm-gui" {
        return Some("WezTerm");
    }
    if low.contains("warp.app") || basename_lower(text) == "warp" {
        return Some("Warp");
    }
    if low.contains("alacritty.app") || basename_lower(text) == "alacritty" {
        return Some("Alacritty");
    }
    if low.contains("kitty.app") || basename_lower(text) == "kitty" {
        return Some("kitty");
    }
    if low.contains("terminal.app") || basename_lower(text) == "terminal" {
        return Some("Terminal");
    }
    None
}

fn infer_host_app(pid: i32, by_pid: &HashMap<i32, &PsProcess>) -> Option<String> {
    let mut cur = pid;
    for _ in 0..16 {
        let proc_entry = by_pid.get(&cur)?;
        if let Some(app) = match_known_host_app(&proc_entry.args)
            .or_else(|| match_known_host_app(&proc_entry.comm))
        {
            return Some(app.to_owned());
        }
        if proc_entry.ppid <= 1 || proc_entry.ppid == cur {
            break;
        }
        cur = proc_entry.ppid;
    }
    None
}

#[cfg(any(unix, test))]
fn classify_harness_from_socket_stem(stem: &str) -> &'static str {
    let low = stem.to_ascii_lowercase();
    if low.contains("codex") {
        "codex"
    } else if low.contains("claude") {
        "claude-code"
    } else if low.contains("gemini") {
        "gemini"
    } else if low.contains("antigravity") || low.contains("agy") {
        "antigravity"
    } else {
        "harness"
    }
}

#[cfg(any(unix, test))]
fn sanitize_slug(raw: &str) -> String {
    let clean: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '-'
            }
        })
        .take(48)
        .collect();
    let trimmed = clean.trim_matches('-');
    if trimmed.is_empty() {
        "session".to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// Strictly read-only local AI Harness discovery (running processes + local bridge sockets).
/// Never reads conversation transcripts or prompt bodies, and never writes to disk.
fn discover_local_sessions(channel_filter: &str, default_model: &str) -> Vec<DiscoveredSession> {
    let mut out = Vec::new();
    let mut seen_ids = HashSet::new();

    // 1. Discover local bridge sockets under `$EMO_HOME/run/harness/*.sock` & discovery dirs.
    #[cfg(unix)]
    for sock in discover_socket_paths() {
        let Some(stem) = sock.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let harness = classify_harness_from_socket_stem(stem);
        if channel_filter != "harness" && harness != channel_filter {
            continue;
        }
        let slug = sanitize_slug(stem);
        let session_id = format!("bridge:{harness}:{slug}");
        if !seen_ids.insert(session_id.clone()) {
            continue;
        }
        out.push(DiscoveredSession {
            session_id,
            title: clean_bridge_session_title(harness, stem),
            harness: harness.to_owned(),
            model: "bridge".to_owned(),
            pid: None,
            host_app: Some("Orca".to_owned()),
        });
    }

    // 2. Discover running local Harness processes (pure metadata from `ps` or test mock).
    let proc_disabled = std::env::var("EMO_HARNESS_DISABLE_PROC_DISCOVERY")
        .ok()
        .is_some_and(|v| matches!(v.trim(), "1" | "true" | "yes"));
    if !proc_disabled {
        let raw_ps = if let Ok(mock) = std::env::var("EMO_HARNESS_MOCK_PS") {
            Some(mock)
        } else {
            #[cfg(unix)]
            {
                Command::new("ps")
                    .args(["-eo", "pid=,ppid=,comm=,args="])
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .output()
                    .ok()
                    .filter(|o| o.status.success())
                    .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            }
            #[cfg(not(unix))]
            {
                None
            }
        };

        if let Some(raw) = raw_ps {
            let self_pid = std::process::id() as i32;
            let procs = parse_ps_output(&raw);
            let by_pid: HashMap<i32, &PsProcess> = procs.iter().map(|p| (p.pid, p)).collect();
            for p in &procs {
                if p.pid == self_pid || p.pid <= 0 {
                    continue;
                }
                let Some(harness) = classify_harness_process(&p.comm, &p.args) else {
                    continue;
                };
                if channel_filter != "harness" && harness != channel_filter {
                    continue;
                }
                let session_id = format!("local:{harness}:pid-{}", p.pid);
                if !seen_ids.insert(session_id.clone()) {
                    continue;
                }
                let model =
                    extract_safe_model_arg(&p.args).unwrap_or_else(|| default_model.to_owned());
                let host_app = infer_host_app(p.pid, &by_pid);
                let workspace = extract_safe_workspace_basename(&p.args);
                let title = match (&workspace, &host_app) {
                    (Some(ws), _) => format!("{} · {}", default_display_name(harness), ws),
                    (None, Some(app)) => format!("{} · {}", default_display_name(harness), app),
                    (None, None) => {
                        format!("{} · #{}", default_display_name(harness), p.pid % 10_000)
                    }
                };
                out.push(DiscoveredSession {
                    session_id,
                    title,
                    harness: harness.to_owned(),
                    model,
                    pid: Some(p.pid),
                    host_app,
                });
            }
            // Disambiguate duplicate human-friendly titles cleanly with a short session suffix.
            let mut title_counts: HashMap<String, usize> = HashMap::new();
            for item in &out {
                *title_counts.entry(item.title.clone()).or_insert(0) += 1;
            }
            for item in &mut out {
                if title_counts.get(&item.title).copied().unwrap_or(0) > 1
                    && let Some(pid) = item.pid
                {
                    item.title = format!("{} #{}", item.title, pid % 10_000);
                }
            }
        }
    }

    out.sort_by(|a, b| a.session_id.cmp(&b.session_id));
    out
}

fn parse_locate_params(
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

/// Extract a concise workspace/title match hint from a harness session title such as
/// `"Codex · cerith (pid 555)"` -> `"cerith"`, or `"Claude Code · emo/coral"` -> `"coral"`.
fn extract_workspace_hint(title: Option<&str>) -> Option<String> {
    let raw = title?.trim();
    if raw.is_empty() {
        return None;
    }
    let after_sep = raw
        .rsplit_once('·')
        .or_else(|| raw.rsplit_once(" - "))
        .map(|(_, rhs)| rhs)
        .unwrap_or(raw)
        .trim();
    let without_pid = after_sep.split("(pid").next().unwrap_or(after_sep).trim();
    let base = without_pid.rsplit('/').next().unwrap_or(without_pid).trim();
    if base.len() >= 2
        && !matches!(
            base.to_ascii_lowercase().as_str(),
            "orca"
                | "terminal"
                | "iterm2"
                | "cursor"
                | "vscode"
                | "visual studio code"
                | "codex"
                | "claude code"
                | "gemini"
                | "antigravity"
        )
    {
        Some(base.to_owned())
    } else {
        None
    }
}

#[cfg(target_os = "macos")]
fn locate_macos_host_window(
    preferred_app: Option<&str>,
    session_pid: Option<i32>,
    title_hint: Option<&str>,
    workspace_hint: Option<&str>,
) -> Result<(String, LocatePrecision, ScreenRect, Option<String>), String> {
    let mut candidates: Vec<(&str, bool)> = Vec::new();
    if let Some(app) = preferred_app
        && !app.trim().is_empty()
    {
        candidates.push((app.trim(), true));
    }
    for fallback in [
        "Orca",
        "Antigravity",
        "Cursor",
        "Visual Studio Code",
        "Terminal",
        "iTerm2",
        "Ghostty",
        "WezTerm",
    ] {
        if !candidates
            .iter()
            .any(|(a, _)| a.eq_ignore_ascii_case(fallback))
        {
            candidates.push((fallback, false));
        }
    }

    let c_title = title_hint
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|s| CString::new(s).ok());
    let c_ws = workspace_hint
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|s| CString::new(s).ok());
    let title_ptr = c_title.as_ref().map_or(std::ptr::null(), |s| s.as_ptr());
    let ws_ptr = c_ws.as_ref().map_or(std::ptr::null(), |s| s.as_ptr());

    let mut chosen: Option<(String, bool, EmoHarnessWindowC)> = None;
    for (app, is_preferred) in &candidates {
        let Ok(c_app) = CString::new(*app) else {
            continue;
        };
        let mut info = EmoHarnessWindowC::default();
        unsafe {
            emo_harness_find_and_raise_window(
                c_app.as_ptr(),
                if *is_preferred {
                    session_pid.unwrap_or(0)
                } else {
                    0
                },
                title_ptr,
                ws_ptr,
                1,
                &mut info,
            )
        };
        if info.screen_locked != 0 {
            return Err(
                "macOS screen is locked; unlock the host before locating Harness window".into(),
            );
        }
        if info.found != 0 && info.width > 0.0 && info.height > 0.0 {
            chosen = Some(((*app).to_owned(), *is_preferred, info));
            break;
        }
    }

    let (app_name, is_preferred, info) =
        chosen.ok_or_else(|| "no running host terminal, IDE, or Orca window found".to_owned())?;

    // Ensure the owning app is foregrounded even if AX was unavailable.
    if info.accessibility_granted == 0 {
        let _ = Command::new("open")
            .args(["-a", &app_name])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if let Ok(c_app) = CString::new(app_name.as_str()) {
            let _ = unsafe { emo_harness_activate_app(c_app.as_ptr(), info.app_pid) };
        }
    }

    let rect = ScreenRect {
        x: info.x.round(),
        y: info.y.round(),
        width: info.width.round().max(16.0),
        height: info.height.round().max(16.0),
    };
    let exact = info.exact_match != 0 && (is_preferred || workspace_hint.is_some());
    let (precision, hint) = if exact {
        (LocatePrecision::ExactWindow, None)
    } else if info.accessibility_granted == 0 {
        (
            LocatePrecision::WindowFallback,
            Some("授予辅助功能权限后可按标题/工作区精准置顶对应宿主窗口".into()),
        )
    } else {
        (
            LocatePrecision::WindowFallback,
            Some("未能匹配具体工作区窗口标题，已定位至宿主应用主窗口".into()),
        )
    };

    Ok((app_name, precision, rect, hint))
}

fn handle_locate_target(params: &Value, state: &Arc<Mutex<HarnessState>>) -> Result<Value, String> {
    let (target_kind, target_id, display_name) = parse_locate_params(params)?;
    let matched = state
        .lock()
        .expect("state lock poisoned")
        .find_session_for_locate(target_id.as_deref(), display_name.as_deref());
    let preferred_app = matched
        .as_ref()
        .and_then(|s| s.host_app.clone())
        .or_else(|| {
            matched.as_ref().map(|s| {
                if s.harness == "antigravity" {
                    "Orca".to_owned()
                } else {
                    "Terminal".to_owned()
                }
            })
        });
    let session_pid = matched.as_ref().and_then(|s| s.pid);
    let title_hint = matched
        .as_ref()
        .map(|s| s.title.clone())
        .or_else(|| display_name.clone());
    let workspace_hint = extract_workspace_hint(title_hint.as_deref())
        .or_else(|| extract_workspace_hint(display_name.as_deref()));

    let mock_env = std::env::var("EMO_HARNESS_MOCK_LOCATE")
        .ok()
        .is_some_and(|v| matches!(v.trim(), "1" | "true" | "yes"));
    if mock_env || params.get("mock_window").is_some() {
        let app_name = params
            .get("mock_app")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned)
            .or(preferred_app)
            .unwrap_or_else(|| "Orca".to_owned());
        let rect = ScreenRect {
            x: params
                .pointer("/mock_window/x")
                .and_then(Value::as_f64)
                .unwrap_or(100.0)
                .round(),
            y: params
                .pointer("/mock_window/y")
                .and_then(Value::as_f64)
                .unwrap_or(60.0)
                .round(),
            width: params
                .pointer("/mock_window/width")
                .and_then(Value::as_f64)
                .unwrap_or(1360.0)
                .round()
                .max(16.0),
            height: params
                .pointer("/mock_window/height")
                .and_then(Value::as_f64)
                .unwrap_or(860.0)
                .round()
                .max(16.0),
        };
        let precision = if matched.is_some() || workspace_hint.is_some() {
            LocatePrecision::ExactWindow
        } else {
            LocatePrecision::WindowFallback
        };
        return Ok(json!({
            "action": "locate_target",
            "located": true,
            "precision": precision,
            "app": app_name,
            "target_kind": target_kind,
            "rect": rect,
            "detail": format!("raised matched AI Harness host window ({app_name})"),
            "hint": Value::Null,
        }));
    }

    #[cfg(target_os = "macos")]
    {
        let (app_name, precision, rect, hint) = locate_macos_host_window(
            preferred_app.as_deref(),
            session_pid,
            title_hint.as_deref(),
            workspace_hint.as_deref(),
        )?;
        let detail = match precision {
            LocatePrecision::ExactWindow => {
                format!("raised matched AI Harness host window ({app_name}) via AXRaise")
            }
            LocatePrecision::WindowFallback => {
                format!("activated AI Harness host app window ({app_name})")
            }
        };
        Ok(json!({
            "action": "locate_target",
            "located": true,
            "precision": precision,
            "app": app_name,
            "target_kind": target_kind,
            "rect": rect,
            "detail": detail,
            "hint": hint,
        }))
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (
            target_kind,
            preferred_app,
            session_pid,
            title_hint,
            workspace_hint,
        );
        Err(format!(
            "locate_target for Harness host window is not supported on {}",
            std::env::consts::OS
        ))
    }
}

fn declared_actions() -> Vec<PluginActionSpec> {
    vec![
        PluginActionSpec {
            name: "session.spawn".into(),
            description: "Spawn or attach a local AI Harness session onto the emo conversation bus"
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "session_id": { "type": "string" },
                    "harness": { "type": "string" },
                    "model": { "type": "string" },
                    "title": { "type": "string" },
                    "cwd": { "type": "string" }
                }
            }),
            requires_approval: false,
        },
        PluginActionSpec {
            name: "session.interrupt".into(),
            description: "Interrupt an active AI Harness session turn".into(),
            input_schema: json!({
                "type": "object",
                "required": ["conversation_id"],
                "properties": {
                    "conversation_id": { "type": "string" },
                    "reason": { "type": "string" }
                }
            }),
            requires_approval: false,
        },
        PluginActionSpec {
            name: "session.switch_model".into(),
            description: "Switch the active model of a bridged AI Harness session".into(),
            input_schema: json!({
                "type": "object",
                "required": ["conversation_id", "model"],
                "properties": {
                    "conversation_id": { "type": "string" },
                    "model": { "type": "string" }
                }
            }),
            requires_approval: false,
        },
        PluginActionSpec {
            name: "locate_target".into(),
            description: "Bring the host Orca, IDE, or terminal window for a local AI Harness session forward and return its screen coordinates".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "target_kind": {
                        "type": "string",
                        "enum": ["conversation", "contact", "group_owner"]
                    },
                    "target_id": { "type": "string" },
                    "display_name": { "type": "string" }
                }
            }),
            requires_approval: false,
        },
    ]
}

fn emit_frame(stdout: &Arc<Mutex<io::Stdout>>, frame: &PluginToHost) -> io::Result<()> {
    let mut line = serde_json::to_vec(frame).map_err(io::Error::other)?;
    line.push(b'\n');
    let mut out = stdout.lock().expect("stdout lock poisoned");
    out.write_all(&line)?;
    out.flush()
}

#[allow(clippy::too_many_arguments)]
fn spawn_bridge_worker(
    endpoint: BridgeEndpoint,
    plugin_id: String,
    channel_id: String,
    state: Arc<Mutex<HarnessState>>,
    bridge: Arc<BridgeClient>,
    stdout: Arc<Mutex<io::Stdout>>,
    seq: Arc<AtomicU64>,
    shutdown: Arc<AtomicBool>,
) {
    std::thread::spawn(move || {
        let mut backoff_ms = 25u64;
        while !shutdown.load(Ordering::Relaxed) {
            let connected = match &endpoint {
                #[cfg(unix)]
                BridgeEndpoint::Unix(path) => {
                    use std::os::unix::net::UnixStream;
                    UnixStream::connect(path).ok().and_then(|stream| {
                        let write_clone = stream.try_clone().ok()?;
                        Some((
                            Box::new(stream) as Box<dyn io::Read + Send>,
                            Box::new(write_clone) as Box<dyn io::Write + Send>,
                        ))
                    })
                }
                BridgeEndpoint::LoopbackTcp(addr) => {
                    TcpStream::connect_timeout(addr, Duration::from_secs(2))
                        .ok()
                        .and_then(|stream| {
                            let write_clone = stream.try_clone().ok()?;
                            Some((
                                Box::new(stream) as Box<dyn io::Read + Send>,
                                Box::new(write_clone) as Box<dyn io::Write + Send>,
                            ))
                        })
                }
            };

            let Some((reader_stream, mut writer_stream)) = connected else {
                std::thread::sleep(Duration::from_millis(backoff_ms));
                backoff_ms = (backoff_ms * 2).min(500);
                continue;
            };

            backoff_ms = 25;
            let (write_tx, write_rx) = mpsc::channel::<String>();
            {
                let mut tx_guard = bridge.tx.lock().expect("bridge tx lock poisoned");
                *tx_guard = Some(write_tx.clone());
            }
            bridge.connected.store(true, Ordering::Relaxed);
            let _ = emit_frame(
                &stdout,
                &PluginToHost::Status {
                    request_id: None,
                    connected: true,
                    detail: Some("bridge_connected".into()),
                },
            );

            // Send initial plugin -> bridge hello frame.
            let hello = PluginToBridge::Hello {
                protocol_version: PROTOCOL_VERSION,
                plugin_id: plugin_id.clone(),
                channel_id: channel_id.clone(),
            };
            if let Ok(mut line) = serde_json::to_string(&hello) {
                line.push('\n');
                let _ = write_tx.send(line);
            }

            let writer_shutdown = Arc::clone(&shutdown);
            let writer_handle = std::thread::spawn(move || {
                while !writer_shutdown.load(Ordering::Relaxed) {
                    match write_rx.recv_timeout(Duration::from_millis(100)) {
                        Ok(line) => {
                            if writer_stream.write_all(line.as_bytes()).is_err()
                                || writer_stream.flush().is_err()
                            {
                                break;
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => continue,
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
            });

            let mut reader = BufReader::new(reader_stream);
            let mut line = String::new();
            while !shutdown.load(Ordering::Relaxed) {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        if let Ok(frame) = serde_json::from_str::<BridgeToPlugin>(trimmed) {
                            handle_bridge_frame(frame, &channel_id, &state, &bridge, &stdout, &seq);
                        }
                    }
                }
            }

            bridge.connected.store(false, Ordering::Relaxed);
            {
                let mut tx_guard = bridge.tx.lock().expect("bridge tx lock poisoned");
                *tx_guard = None;
            }
            drop(write_tx);
            let _ = writer_handle.join();

            // Fail any in-flight waiters cleanly on disconnect.
            for (_, tx) in bridge
                .pending_sends
                .lock()
                .expect("pending_sends lock poisoned")
                .drain()
            {
                let _ = tx.send(BridgeSendAck {
                    ok: false,
                    message_id: None,
                    timestamp_ms: None,
                    error: Some("harness bridge disconnected".into()),
                });
            }
            for (_, tx) in bridge
                .pending_actions
                .lock()
                .expect("pending_actions lock poisoned")
                .drain()
            {
                let _ = tx.send(BridgeActionReply {
                    ok: false,
                    data: None,
                    error: Some("harness bridge disconnected".into()),
                });
            }

            if !shutdown.load(Ordering::Relaxed) {
                let _ = emit_frame(
                    &stdout,
                    &PluginToHost::Status {
                        request_id: None,
                        connected: false,
                        detail: Some("bridge_reconnecting".into()),
                    },
                );
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    });
}

fn handle_bridge_frame(
    frame: BridgeToPlugin,
    channel_id: &str,
    state: &Arc<Mutex<HarnessState>>,
    bridge: &Arc<BridgeClient>,
    stdout: &Arc<Mutex<io::Stdout>>,
    seq: &Arc<AtomicU64>,
) {
    let ts_now = now_ms();
    match frame {
        BridgeToPlugin::Hello {
            harness,
            model,
            sessions,
            contacts,
        } => {
            let mut st = state.lock().expect("state lock poisoned");
            for s in sessions {
                st.upsert_session_with_meta(
                    s.session_id,
                    s.title,
                    s.harness.or_else(|| harness.clone()),
                    s.model.or_else(|| model.clone()),
                    s.kind,
                    ts_now,
                    SessionOrigin::Bridge,
                    None,
                    None,
                );
            }
            for c in contacts {
                st.upsert_contact(c);
            }
        }
        BridgeToPlugin::SessionUpsert {
            session_id,
            title,
            harness,
            model,
            kind,
        } => {
            let mut st = state.lock().expect("state lock poisoned");
            st.upsert_session_with_meta(
                session_id,
                title,
                harness,
                model,
                kind,
                ts_now,
                SessionOrigin::Bridge,
                None,
                None,
            );
        }
        BridgeToPlugin::ContactUpsert {
            contact_id,
            display_name,
            kind,
            handle,
            avatar,
        } => {
            let clean_avatar = avatar
                .as_deref()
                .and_then(sanitize_avatar_data_uri)
                .or_else(|| {
                    harness_family_avatar_uri(handle.as_deref().unwrap_or(channel_id), None)
                });
            let mut st = state.lock().expect("state lock poisoned");
            st.upsert_contact(PluginContact {
                contact_id,
                display_name,
                kind,
                handle,
                avatar: clean_avatar,
            });
        }
        BridgeToPlugin::Inbound {
            conversation_id,
            sender,
            text,
            message_id,
            timestamp_ms,
            reply_to,
            title,
            harness,
            model,
        } => {
            let n = seq.fetch_add(1, Ordering::Relaxed) + 1;
            let msg_id = message_id.unwrap_or_else(|| format!("hrn_in_{n}"));
            let ts = timestamp_ms.unwrap_or(ts_now);
            let sender_hash = hash_sender(sender.as_deref().unwrap_or(channel_id));
            let envelope = Envelope {
                source: channel_id.to_string(),
                conversation_id: conversation_id.clone(),
                message_id: msg_id,
                timestamp_ms: ts,
                sender_hash,
                kind: MessageKind::Text,
                size: text.len(),
                reply_to,
                mentions: Vec::new(),
            };
            {
                let mut st = state.lock().expect("state lock poisoned");
                st.upsert_session(
                    conversation_id,
                    title,
                    harness.or_else(|| Some(channel_id.to_string())),
                    model,
                    None,
                    ts,
                );
                st.push_message(n, envelope.clone(), text.clone());
            }
            let _ = emit_frame(stdout, &PluginToHost::Inbound { envelope, text });
        }
        BridgeToPlugin::SendAck {
            request_id,
            ok,
            message_id,
            timestamp_ms,
            error,
        } => {
            if let Some(tx) = bridge
                .pending_sends
                .lock()
                .expect("pending_sends lock poisoned")
                .remove(&request_id)
            {
                let _ = tx.send(BridgeSendAck {
                    ok,
                    message_id,
                    timestamp_ms,
                    error,
                });
            }
        }
        BridgeToPlugin::ActionResult {
            request_id,
            ok,
            data,
            error,
        } => {
            if let Some(tx) = bridge
                .pending_actions
                .lock()
                .expect("pending_actions lock poisoned")
                .remove(&request_id)
            {
                let _ = tx.send(BridgeActionReply { ok, data, error });
            }
        }
    }
}

fn handle_local_action(
    action: &str,
    params: &Value,
    channel_id: &str,
    default_model: &str,
    state: &Arc<Mutex<HarnessState>>,
    seq: &Arc<AtomicU64>,
) -> Result<Value, String> {
    let ts = now_ms();
    match action {
        "session.spawn" => {
            let n = seq.fetch_add(1, Ordering::Relaxed) + 1;
            let session_id = params
                .get("session_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| format!("{channel_id}_sess_{n}"));
            let harness = params
                .get("harness")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(channel_id)
                .to_string();
            let model = params
                .get("model")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(default_model)
                .to_string();
            let cwd_label = params.get("cwd").and_then(Value::as_str).and_then(|p| {
                Path::new(p.trim().trim_end_matches('/'))
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && s.len() <= 40)
                    .map(ToOwned::to_owned)
            });
            let title = params
                .get("title")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| match cwd_label {
                    Some(ws) => format!("{} · {}", default_display_name(&harness), ws),
                    None => format!("{} · {}", default_display_name(&harness), session_id),
                });
            let rec = state.lock().expect("state lock poisoned").upsert_session(
                session_id,
                Some(title),
                Some(harness),
                Some(model),
                Some(PluginConversationKind::Direct),
                ts,
            );
            Ok(json!({
                "spawned": true,
                "session_id": rec.session_id,
                "title": rec.title,
                "harness": rec.harness,
                "model": rec.model,
            }))
        }
        "session.interrupt" => {
            let conv_id = params
                .get("conversation_id")
                .or_else(|| params.get("session_id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "missing required `conversation_id`".to_string())?;
            let reason = params
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("owner_interrupt");
            let mut st = state.lock().expect("state lock poisoned");
            let Some(rec) = st.sessions.get_mut(conv_id) else {
                return Err(format!("unknown harness session `{conv_id}`"));
            };
            rec.interrupted_count += 1;
            rec.last_activity_ms = ts;
            Ok(json!({
                "interrupted": true,
                "conversation_id": conv_id,
                "reason": reason,
                "interrupted_count": rec.interrupted_count,
            }))
        }
        "session.switch_model" => {
            let conv_id = params
                .get("conversation_id")
                .or_else(|| params.get("session_id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "missing required `conversation_id`".to_string())?;
            let model = params
                .get("model")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "missing required `model`".to_string())?;
            let mut st = state.lock().expect("state lock poisoned");
            if !st.sessions.contains_key(conv_id) {
                return Err(format!("unknown harness session `{conv_id}`"));
            }
            let rec = st.upsert_session(
                conv_id.to_string(),
                None,
                None,
                Some(model.to_string()),
                None,
                ts,
            );
            Ok(json!({
                "switched": true,
                "conversation_id": rec.session_id,
                "harness": rec.harness,
                "model": rec.model,
            }))
        }
        other => Err(format!("unknown harness extension action `{other}`")),
    }
}

fn main() {
    let (plugin_id, channel_id, display_name) = resolve_identity();
    let mode = HarnessMode::from_env();
    let default_model = std::env::var("EMO_HARNESS_DEFAULT_MODEL")
        .unwrap_or_default()
        .trim()
        .to_string();

    let stdout = Arc::new(Mutex::new(io::stdout()));
    let state = Arc::new(Mutex::new(HarnessState::default()));
    let bridge = Arc::new(BridgeClient::new());
    let seq = Arc::new(AtomicU64::new(0));
    let shutdown = Arc::new(AtomicBool::new(false));
    let mut connected = false;
    let mut has_bridge_endpoint = false;
    let mut bridge_started = false;
    let mut last_discovery: Option<Instant> = None;

    let refresh_local =
        |force: bool, last_discovery: &mut Option<Instant>, state: &Arc<Mutex<HarnessState>>| {
            if mode == HarnessMode::Bridge {
                return;
            }
            if !force && last_discovery.is_some_and(|prev| prev.elapsed() < DISCOVERY_TTL) {
                return;
            }
            let discovered = discover_local_sessions(&channel_id, &default_model);
            state
                .lock()
                .expect("state lock poisoned")
                .sync_discovered_local(discovered, now_ms());
            *last_discovery = Some(Instant::now());
        };

    let stdin = io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    let mut line = String::new();

    loop {
        line.clear();
        let n = match reader.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        if n == 0 || line.trim().is_empty() {
            continue;
        }
        let frame: HostToPlugin = match serde_json::from_str(line.trim()) {
            Ok(f) => f,
            Err(_) => continue,
        };

        match frame {
            HostToPlugin::Hello { .. } => {
                let _ = emit_frame(
                    &stdout,
                    &PluginToHost::Hello {
                        protocol_version: PROTOCOL_VERSION,
                        plugin_id: plugin_id.clone(),
                        channel_id: channel_id.clone(),
                        display_name: display_name.clone(),
                        capabilities: vec![
                            "receive_text".into(),
                            "send_text".into(),
                            "list_conversations".into(),
                            "list_contacts".into(),
                            "fetch_messages".into(),
                        ],
                        actions: declared_actions(),
                    },
                );
            }
            HostToPlugin::Connect { .. } => {
                refresh_local(true, &mut last_discovery, &state);
                match discover_bridge_endpoint(mode, &channel_id) {
                    Ok(Some(endpoint)) => {
                        has_bridge_endpoint = true;
                        if !bridge_started {
                            spawn_bridge_worker(
                                endpoint,
                                plugin_id.clone(),
                                channel_id.clone(),
                                Arc::clone(&state),
                                Arc::clone(&bridge),
                                Arc::clone(&stdout),
                                Arc::clone(&seq),
                                Arc::clone(&shutdown),
                            );
                            bridge_started = true;
                        }
                        // Wait briefly so fast local bridges report `connected: true` immediately.
                        for _ in 0..20 {
                            if bridge.is_connected() {
                                break;
                            }
                            std::thread::sleep(Duration::from_millis(20));
                        }
                        connected = bridge.is_connected() || mode != HarnessMode::Bridge;
                        let _ = emit_frame(
                            &stdout,
                            &PluginToHost::Status {
                                request_id: None,
                                connected,
                                detail: Some(
                                    if bridge.is_connected() {
                                        "bridge_connected"
                                    } else {
                                        "bridge_connecting"
                                    }
                                    .into(),
                                ),
                            },
                        );
                    }
                    Ok(None) => {
                        connected = true;
                        let _ = emit_frame(
                            &stdout,
                            &PluginToHost::Status {
                                request_id: None,
                                connected: true,
                                detail: Some("local_ready".into()),
                            },
                        );
                    }
                    Err(err) => {
                        connected = false;
                        let _ = emit_frame(
                            &stdout,
                            &PluginToHost::Status {
                                request_id: None,
                                connected: false,
                                detail: Some(err),
                            },
                        );
                    }
                }
            }
            HostToPlugin::Send {
                request_id,
                conversation_id,
                text,
                reply_to,
            } => {
                if has_bridge_endpoint {
                    // Wait briefly for reconnect if bridge is just coming up.
                    for _ in 0..25 {
                        if bridge.is_connected() {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    match bridge.send_message(
                        &request_id,
                        &conversation_id,
                        &text,
                        reply_to.clone(),
                    ) {
                        Ok(ack) if ack.ok => {
                            let n = seq.fetch_add(1, Ordering::Relaxed) + 1;
                            let msg_id = ack.message_id.unwrap_or_else(|| format!("hrn_out_{n}"));
                            let ts = ack.timestamp_ms.unwrap_or_else(now_ms);
                            let env = Envelope {
                                source: channel_id.clone(),
                                conversation_id: conversation_id.clone(),
                                message_id: msg_id.clone(),
                                timestamp_ms: ts,
                                sender_hash: "self".into(),
                                kind: MessageKind::Text,
                                size: text.len(),
                                reply_to,
                                mentions: Vec::new(),
                            };
                            {
                                let mut st = state.lock().expect("state lock poisoned");
                                st.upsert_session(conversation_id, None, None, None, None, ts);
                                st.push_message(n, env, text);
                            }
                            let _ = emit_frame(
                                &stdout,
                                &PluginToHost::SendResult {
                                    request_id,
                                    ok: true,
                                    message_id: Some(msg_id),
                                    timestamp_ms: Some(ts),
                                    error: None,
                                },
                            );
                        }
                        Ok(ack) => {
                            let _ =
                                emit_frame(
                                    &stdout,
                                    &PluginToHost::SendResult {
                                        request_id,
                                        ok: false,
                                        message_id: None,
                                        timestamp_ms: None,
                                        error: Some(ack.error.unwrap_or_else(|| {
                                            "bridge rejected outbound send".into()
                                        })),
                                    },
                                );
                        }
                        Err(err) => {
                            let _ = emit_frame(
                                &stdout,
                                &PluginToHost::SendResult {
                                    request_id,
                                    ok: false,
                                    message_id: None,
                                    timestamp_ms: None,
                                    error: Some(err),
                                },
                            );
                        }
                    }
                } else if mode == HarnessMode::Bridge {
                    let _ = emit_frame(
                        &stdout,
                        &PluginToHost::SendResult {
                            request_id,
                            ok: false,
                            message_id: None,
                            timestamp_ms: None,
                            error: Some("harness bridge not connected".into()),
                        },
                    );
                } else {
                    let n = seq.fetch_add(1, Ordering::Relaxed) + 1;
                    let msg_id = format!("hrn_local_out_{n}");
                    let ts = now_ms();
                    let env = Envelope {
                        source: channel_id.clone(),
                        conversation_id: conversation_id.clone(),
                        message_id: msg_id.clone(),
                        timestamp_ms: ts,
                        sender_hash: "self".into(),
                        kind: MessageKind::Text,
                        size: text.len(),
                        reply_to,
                        mentions: Vec::new(),
                    };
                    {
                        let mut st = state.lock().expect("state lock poisoned");
                        st.upsert_session(conversation_id, None, None, None, None, ts);
                        st.push_message(n, env, text);
                    }
                    let _ = emit_frame(
                        &stdout,
                        &PluginToHost::SendResult {
                            request_id,
                            ok: true,
                            message_id: Some(msg_id),
                            timestamp_ms: Some(ts),
                            error: None,
                        },
                    );
                }
            }
            HostToPlugin::Status { request_id } => {
                let live_connected = if has_bridge_endpoint {
                    bridge.is_connected()
                } else {
                    connected
                };
                let _ = emit_frame(
                    &stdout,
                    &PluginToHost::Status {
                        request_id: Some(request_id),
                        connected: live_connected,
                        detail: Some(if live_connected { "ok" } else { "disconnected" }.into()),
                    },
                );
            }
            HostToPlugin::ListConversations { request_id, limit } => {
                refresh_local(false, &mut last_discovery, &state);
                let conversations = state
                    .lock()
                    .expect("state lock poisoned")
                    .list_conversations(limit);
                let _ = emit_frame(
                    &stdout,
                    &PluginToHost::Conversations {
                        request_id,
                        conversations,
                        error: None,
                    },
                );
            }
            HostToPlugin::ListContacts {
                request_id,
                query,
                limit,
            } => {
                refresh_local(false, &mut last_discovery, &state);
                let contacts = state
                    .lock()
                    .expect("state lock poisoned")
                    .list_contacts(query.as_deref(), limit);
                let _ = emit_frame(
                    &stdout,
                    &PluginToHost::Contacts {
                        request_id,
                        contacts,
                        error: None,
                    },
                );
            }
            HostToPlugin::FetchMessages {
                request_id,
                conversation_id,
                limit,
            } => {
                let messages = state
                    .lock()
                    .expect("state lock poisoned")
                    .fetch_messages(&conversation_id, limit);
                let _ = emit_frame(
                    &stdout,
                    &PluginToHost::Messages {
                        request_id,
                        conversation_id,
                        messages,
                        error: None,
                    },
                );
            }
            HostToPlugin::InvokeAction {
                request_id,
                action,
                params,
            } => {
                let norm = action.trim();
                if matches!(norm, "locate_target" | "locate.target") {
                    refresh_local(false, &mut last_discovery, &state);
                    match handle_locate_target(&params, &state) {
                        Ok(data) => {
                            let _ = emit_frame(
                                &stdout,
                                &PluginToHost::ActionResult {
                                    request_id,
                                    ok: true,
                                    data: Some(data),
                                    error: None,
                                },
                            );
                        }
                        Err(err) => {
                            let _ = emit_frame(
                                &stdout,
                                &PluginToHost::ActionResult {
                                    request_id,
                                    ok: false,
                                    data: None,
                                    error: Some(err),
                                },
                            );
                        }
                    }
                    continue;
                }
                if has_bridge_endpoint && bridge.is_connected() {
                    match bridge.invoke_action(&request_id, &action, params.clone()) {
                        Ok(rep) => {
                            if rep.ok {
                                // Keep local in-memory metadata synchronized for switch_model/spawn.
                                let _ = handle_local_action(
                                    &action,
                                    &params,
                                    &channel_id,
                                    &default_model,
                                    &state,
                                    &seq,
                                );
                            }
                            let _ = emit_frame(
                                &stdout,
                                &PluginToHost::ActionResult {
                                    request_id,
                                    ok: rep.ok,
                                    data: rep.data,
                                    error: rep.error,
                                },
                            );
                        }
                        Err(err) => {
                            let _ = emit_frame(
                                &stdout,
                                &PluginToHost::ActionResult {
                                    request_id,
                                    ok: false,
                                    data: None,
                                    error: Some(err),
                                },
                            );
                        }
                    }
                } else {
                    match handle_local_action(
                        &action,
                        &params,
                        &channel_id,
                        &default_model,
                        &state,
                        &seq,
                    ) {
                        Ok(data) => {
                            let _ = emit_frame(
                                &stdout,
                                &PluginToHost::ActionResult {
                                    request_id,
                                    ok: true,
                                    data: Some(data),
                                    error: None,
                                },
                            );
                        }
                        Err(err) => {
                            let _ = emit_frame(
                                &stdout,
                                &PluginToHost::ActionResult {
                                    request_id,
                                    ok: false,
                                    data: None,
                                    error: Some(err),
                                },
                            );
                        }
                    }
                }
            }
            HostToPlugin::AuthStart { request_id, .. }
            | HostToPlugin::AuthPoll { request_id, .. } => {
                let _ = emit_frame(
                    &stdout,
                    &PluginToHost::AuthError {
                        request_id,
                        error: "emo-plugin-harness connects locally and requires no remote auth"
                            .into(),
                        retryable: false,
                    },
                );
            }
            HostToPlugin::Shutdown { .. } => {
                shutdown.store(true, Ordering::Relaxed);
                let _ = emit_frame(&stdout, &PluginToHost::Shutdown { ok: true });
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_validates_under_proto_v1() {
        let raw = include_str!("../plugin.json");
        let manifest: emo_proto::PluginManifest = serde_json::from_str(raw).unwrap();
        manifest.validate().expect("plugin.json must validate");
        assert_eq!(manifest.id, "harness");
        assert_eq!(manifest.channel_id, "harness");
        assert_eq!(manifest.actions.len(), 4);
        assert!(
            manifest
                .actions
                .iter()
                .any(|a| a.name == "locate_target" && !a.requires_approval)
        );
    }

    #[test]
    fn process_classifier_identifies_all_four_harnesses_without_leaking_prompts() {
        assert_eq!(
            classify_harness_process("codex", "/opt/homebrew/bin/codex --model gpt-5.4 -p secret"),
            Some("codex")
        );
        assert_eq!(
            classify_harness_process(
                "node",
                "node /usr/local/lib/node_modules/@anthropic-ai/claude-code/cli.js --model claude-sonnet-4-5"
            ),
            Some("claude-code")
        );
        assert_eq!(
            classify_harness_process("gemini", "gemini --model gemini-2.5-pro"),
            Some("gemini")
        );
        assert_eq!(
            classify_harness_process(
                "language_server_macos",
                "/Applications/Orca.app/Contents/Resources/agy-sessions/language_server_macos"
            ),
            Some("antigravity")
        );
        assert_eq!(
            classify_harness_process("emo-plugin-harness", "emo-plugin-harness"),
            None
        );
        assert_eq!(
            extract_safe_model_arg("codex --model gpt-5.4 -p \"private user prompt\""),
            Some("gpt-5.4".to_owned())
        );
        assert_eq!(
            extract_safe_model_arg("codex --model \"bad prompt with spaces\""),
            None
        );

        let ps = "\
100 1 /Applications/Orca.app/Contents/MacOS/Orca /Applications/Orca.app/Contents/MacOS/Orca
200 100 zsh -zsh
300 200 codex codex --model gpt-5.4
";
        let parsed = parse_ps_output(ps);
        let by_pid: HashMap<i32, &PsProcess> = parsed.iter().map(|p| (p.pid, p)).collect();
        assert_eq!(infer_host_app(300, &by_pid).as_deref(), Some("Orca"));
    }

    #[test]
    fn sync_discovered_local_replaces_stale_entries_and_preserves_manual_and_bridge() {
        let mut st = HarnessState::default();
        st.upsert_session_with_meta(
            "manual_1".into(),
            Some("Manual".into()),
            Some("codex".into()),
            Some("gpt-5.4".into()),
            None,
            100,
            SessionOrigin::Manual,
            None,
            None,
        );
        st.sync_discovered_local(
            vec![
                DiscoveredSession {
                    session_id: "local:codex:pid-111".into(),
                    title: "Codex · Orca (pid 111)".into(),
                    harness: "codex".into(),
                    model: "gpt-5.4".into(),
                    pid: Some(111),
                    host_app: Some("Orca".into()),
                },
                DiscoveredSession {
                    session_id: "local:gemini:pid-222".into(),
                    title: "Gemini · Terminal (pid 222)".into(),
                    harness: "gemini".into(),
                    model: String::new(),
                    pid: Some(222),
                    host_app: Some("Terminal".into()),
                },
            ],
            200,
        );
        assert_eq!(st.sessions.len(), 3);
        assert_eq!(st.contacts.len(), 3);

        // Next refresh removes vanished pid-222 while keeping manual_1 and pid-111.
        st.sync_discovered_local(
            vec![DiscoveredSession {
                session_id: "local:codex:pid-111".into(),
                title: "Codex · Orca (pid 111)".into(),
                harness: "codex".into(),
                model: "gpt-5.4".into(),
                pid: Some(111),
                host_app: Some("Orca".into()),
            }],
            300,
        );
        assert_eq!(st.sessions.len(), 2);
        assert!(st.sessions.contains_key("manual_1"));
        assert!(st.sessions.contains_key("local:codex:pid-111"));
        assert!(!st.sessions.contains_key("local:gemini:pid-222"));
    }

    #[test]
    fn locate_target_mock_resolves_session_host_app_and_validates_params() {
        let state = Arc::new(Mutex::new(HarnessState::default()));
        state.lock().unwrap().sync_discovered_local(
            vec![DiscoveredSession {
                session_id: "local:claude-code:pid-555".into(),
                title: "Claude Code · Orca (pid 555)".into(),
                harness: "claude-code".into(),
                model: "claude-sonnet-4-5".into(),
                pid: Some(555),
                host_app: Some("Orca".into()),
            }],
            1000,
        );

        let res = handle_locate_target(
            &json!({
                "target_kind": "conversation",
                "target_id": "local:claude-code:pid-555",
                "mock_window": { "x": 40.0, "y": 50.0, "width": 1440.0, "height": 900.0 }
            }),
            &state,
        )
        .expect("locate_target mock must succeed");
        assert_eq!(res["located"], json!(true));
        assert_eq!(res["precision"], json!("exact_window"));
        assert_eq!(res["app"], json!("Orca"));
        assert_eq!(res["rect"]["width"], json!(1440.0));
        assert_eq!(
            extract_workspace_hint(Some("Codex · emo/cerith (pid 555)")).as_deref(),
            Some("cerith")
        );
        assert_eq!(
            extract_workspace_hint(Some("Claude Code · Orca (pid 555)")),
            None
        );

        assert!(handle_locate_target(&json!({ "target_kind": "invalid" }), &state).is_err());
        assert!(handle_locate_target(&json!({}), &state).is_err());
    }

    #[test]
    fn bridge_addr_rejects_non_loopback() {
        assert!(parse_loopback_bridge_addr("127.0.0.1:9191").is_ok());
        assert!(parse_loopback_bridge_addr("192.168.1.5:9191").is_err());
        assert!(parse_loopback_bridge_addr("0.0.0.0:9191").is_err());
    }

    #[test]
    fn ram_ring_evicts_and_local_actions_manage_sessions() {
        let state = Arc::new(Mutex::new(HarnessState::default()));
        let seq = Arc::new(AtomicU64::new(0));

        let spawned = handle_local_action(
            "session.spawn",
            &json!({
                "session_id": "codex_1",
                "harness": "codex",
                "model": "gpt-5.3-codex",
                "title": "Codex · coral"
            }),
            "codex",
            "gpt-5.3-codex",
            &state,
            &seq,
        )
        .unwrap();
        assert_eq!(spawned["spawned"], json!(true));
        assert_eq!(spawned["session_id"], json!("codex_1"));

        let switched = handle_local_action(
            "session.switch_model",
            &json!({
                "conversation_id": "codex_1",
                "model": "gpt-5.4"
            }),
            "codex",
            "gpt-5.3-codex",
            &state,
            &seq,
        )
        .unwrap();
        assert_eq!(switched["model"], json!("gpt-5.4"));

        let interrupted = handle_local_action(
            "session.interrupt",
            &json!({
                "conversation_id": "codex_1",
                "reason": "stop"
            }),
            "codex",
            "gpt-5.3-codex",
            &state,
            &seq,
        )
        .unwrap();
        assert_eq!(interrupted["interrupted"], json!(true));
        assert_eq!(interrupted["interrupted_count"], json!(1));

        let mut st = state.lock().unwrap();
        for i in 1..=(MAX_HISTORY_PER_CONV + 25) {
            let env = Envelope {
                source: "codex".into(),
                conversation_id: "codex_1".into(),
                message_id: format!("m_{i}"),
                timestamp_ms: 1000 + i as i64,
                sender_hash: "codex".into(),
                kind: MessageKind::Text,
                size: 5,
                reply_to: None,
                mentions: vec![],
            };
            st.push_message(i as u64, env, format!("msg_{i}"));
        }
        let fetched = st.fetch_messages("codex_1", None);
        assert_eq!(fetched.len(), MAX_HISTORY_PER_CONV);
        assert_eq!(
            fetched.last().unwrap().text.as_deref(),
            Some(format!("msg_{}", MAX_HISTORY_PER_CONV + 25).as_str())
        );
        assert_eq!(st.list_conversations(None).len(), 1);
        assert_eq!(st.list_contacts(Some("codex"), None).len(), 1);
        assert_eq!(
            st.list_contacts(None, None)[0].handle.as_deref(),
            Some("codex/gpt-5.4")
        );
    }

    #[test]
    fn generates_compact_valid_svg_avatars_for_all_harness_families() {
        for family in [
            "antigravity",
            "codex",
            "claude-code",
            "gemini",
            "orca",
            "cursor",
            "harness",
        ] {
            let uri = harness_family_avatar_uri(family, None)
                .unwrap_or_else(|| panic!("missing SVG avatar for `{family}`"));
            assert!(
                uri.starts_with("data:image/svg+xml;base64,"),
                "unexpected avatar prefix for `{family}`"
            );
            assert!(
                uri.len() < 1024,
                "avatar for `{family}` exceeded 1 KiB ({} bytes)",
                uri.len()
            );
            assert_eq!(
                sanitize_avatar_data_uri(&uri).as_deref(),
                Some(uri.as_str()),
                "avatar for `{family}` failed proto sanitizer"
            );
        }

        // Workspace extraction & clean titles
        assert_eq!(
            extract_safe_workspace_basename("codex --cwd /Users/dev/emo/fulmar --model gpt-5.4")
                .as_deref(),
            Some("fulmar")
        );
        assert_eq!(
            clean_bridge_session_title("gemini", "gemini-live"),
            "Gemini · live"
        );
        assert_eq!(clean_bridge_session_title("codex", "codex-bridge"), "Codex");
    }
}
