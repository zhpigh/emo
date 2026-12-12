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
    enclosing_app_bundle, encode_avatar_data_uri, extract_app_icon_data_uri,
    find_installed_app_bundle, sanitize_avatar_data_uri,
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
    fn emo_harness_pid_cwd(pid: i32, out_buf: *mut c_char, out_cap: usize) -> i32;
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
    app_bundle_path: Option<PathBuf>,
    short_id: Option<String>,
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
    app_bundle_path: Option<PathBuf>,
    short_id: Option<String>,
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
        let resolved_harness = harness
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| self.sessions.get(&session_id).map(|s| s.harness.clone()))
            .unwrap_or_else(|| "harness".into());
        let normalized_title = title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|t| normalize_session_title(t, &resolved_harness));
        let entry = self
            .sessions
            .entry(session_id.clone())
            .or_insert_with(|| SessionRecord {
                session_id: session_id.clone(),
                title: normalized_title
                    .clone()
                    .unwrap_or_else(|| normalize_session_title(&session_id, &resolved_harness)),
                harness: resolved_harness.clone(),
                model: model.clone().unwrap_or_default(),
                kind: kind.unwrap_or(PluginConversationKind::Direct),
                unread_count: 0,
                last_activity_ms: now_ms,
                interrupted_count: 0,
                origin,
                pid,
                host_app: host_app.clone(),
                app_bundle_path: None,
                short_id: None,
            });
        if let Some(h) = harness
            && !h.trim().is_empty()
        {
            entry.harness = h;
        }
        if let Some(t) = normalized_title {
            entry.title = t;
        } else {
            entry.title = normalize_session_title(&entry.title, &entry.harness);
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
        let avatar = harness_session_avatar_uri(
            &rec.harness,
            rec.host_app.as_deref(),
            rec.app_bundle_path.as_deref(),
        );
        self.contacts
            .entry(rec.session_id.clone())
            .and_modify(|c| {
                c.display_name = rec.title.clone();
                c.kind = contact_kind;
                c.handle = handle.clone();
                if avatar.is_some() {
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
                d.session_id.clone(),
                Some(d.title),
                Some(d.harness),
                (!d.model.is_empty()).then_some(d.model),
                Some(PluginConversationKind::Direct),
                now_ms,
                SessionOrigin::DiscoveredLocal,
                d.pid,
                d.host_app,
            );
            if let Some(rec) = self.sessions.get_mut(&d.session_id) {
                rec.short_id = d.short_id;
                if d.app_bundle_path.is_some() {
                    rec.app_bundle_path = d.app_bundle_path;
                    let refreshed_avatar = harness_session_avatar_uri(
                        &rec.harness,
                        rec.host_app.as_deref(),
                        rec.app_bundle_path.as_deref(),
                    );
                    if let Some(contact) = self.contacts.get_mut(&d.session_id)
                        && refreshed_avatar.is_some()
                    {
                        contact.avatar = refreshed_avatar;
                    }
                }
            }
        }
    }

    fn resolved_display_titles(&self) -> HashMap<String, String> {
        let mut entries: Vec<TitleDisambigItem> = self
            .sessions
            .values()
            .map(|s| TitleDisambigItem {
                session_id: s.session_id.clone(),
                title: normalize_session_title(&s.title, &s.harness),
                harness: s.harness.clone(),
                pid: s.pid,
                short_id: s.short_id.clone(),
            })
            .collect();
        disambiguate_title_items(&mut entries);
        entries
            .into_iter()
            .map(|e| (e.session_id, e.title))
            .collect()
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
                let resolved = self.resolved_display_titles();
                if let Some(rec) = self.sessions.values().find(|s| {
                    s.title.to_ascii_lowercase() == needle
                        || resolved
                            .get(&s.session_id)
                            .is_some_and(|t| t.to_ascii_lowercase() == needle)
                        || normalize_session_title(name, &s.harness).eq_ignore_ascii_case(&s.title)
                }) {
                    return Some(rec.clone());
                }
                if let Some(rec) = self.sessions.values().find(|s| {
                    let norm_needle =
                        normalize_session_title(name, &s.harness).to_ascii_lowercase();
                    s.title.to_ascii_lowercase().contains(&needle)
                        || s.title.to_ascii_lowercase().contains(&norm_needle)
                        || resolved
                            .get(&s.session_id)
                            .is_some_and(|t| t.to_ascii_lowercase().contains(&needle))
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
        let resolved_titles = self.resolved_display_titles();
        let mut out: Vec<PluginConversation> = self
            .sessions
            .values()
            .map(|s| PluginConversation {
                conversation_id: s.session_id.clone(),
                title: resolved_titles
                    .get(&s.session_id)
                    .cloned()
                    .unwrap_or_else(|| s.title.clone()),
                kind: s.kind,
                unread_count: s.unread_count,
                last_activity_ms: Some(s.last_activity_ms),
                avatar: harness_session_avatar_uri(
                    &s.harness,
                    s.host_app.as_deref(),
                    s.app_bundle_path.as_deref(),
                ),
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
        let resolved_titles = self.resolved_display_titles();
        let q_low = query.map(|q| q.trim().to_ascii_lowercase());
        let mut out: Vec<PluginContact> = self
            .contacts
            .values()
            .map(|c| {
                let mut cloned = c.clone();
                if let Some(resolved) = resolved_titles.get(&c.contact_id) {
                    cloned.display_name = resolved.clone();
                }
                cloned
            })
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
        "chatgpt" => "ChatGPT".into(),
        "gemini" => "Gemini".into(),
        "antigravity" => "Antigravity".into(),
        "workbuddy" => "WorkBuddy".into(),
        "qoder" => "Qoder CN".into(),
        "zcode" => "Z Code".into(),
        "deepseek-harness" => "DeepSeek Harness".into(),
        "opencode" => "OpenCode".into(),
        "orca" => "Orca".into(),
        "cursor" => "Cursor".into(),
        "windsurf" => "Windsurf".into(),
        "trae" => "Trae".into(),
        "doubao" => "豆包".into(),
        "qianwen" => "通义千问".into(),
        "grok" => "Grok".into(),
        "harness" => "AI Harness".into(),
        other => other.to_string(),
    }
}

fn harness_candidate_apps(family: &str) -> &'static [&'static str] {
    match family {
        "antigravity" => &["Antigravity.app"],
        "claude-code" => &["Claude.app"],
        "chatgpt" => &["ChatGPT.app"],
        "codex" => &["Codex.app", "ChatGPT.app"],
        "gemini" => &["Gemini.app"],
        "workbuddy" => &["WorkBuddy.app", "CodeBuddy.app"],
        "qoder" => &["Qoder CN.app", "Qoder.app"],
        "zcode" => &["Z Code.app", "ZCode.app"],
        "deepseek-harness" => &["DeepSeek Harness.app", "DeepSeek.app"],
        "opencode" => &["OpenCode.app"],
        "cursor" => &["Cursor.app"],
        "windsurf" => &["Windsurf.app"],
        "trae" => &["Trae.app"],
        "orca" => &["Orca.app"],
        "doubao" => &["DoubaoWork.app", "Doubao.app"],
        "qianwen" => &["Qianwen.app"],
        "grok" => &["Grok Bot.app", "Grok.app"],
        _ => &[],
    }
}

/// Resolve the best in-memory avatar URI for a local AI Harness session or catalog entry:
/// 1. Real installed macOS `.app` icon for the harness family (RAM-only PNG <= 32 KiB)
/// 2. Real installed macOS `.app` icon for the process's enclosing `*.app` bundle
/// 3. Real installed macOS `.app` icon for the detected host app (e.g. `Orca.app`)
/// 4. Clean flat-2D Swiss SVG fallback (CLI-only harnesses or non-macOS hosts)
fn harness_session_avatar_uri(
    harness: &str,
    host_app: Option<&str>,
    app_bundle_path: Option<&Path>,
) -> Option<String> {
    let family = resolve_harness_family(harness, host_app);

    let candidates: Vec<String> = harness_candidate_apps(family)
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
    if let Some(bundle) = find_installed_app_bundle(&candidates)
        && let Some(uri) = extract_app_icon_data_uri(&bundle)
    {
        return Some(uri);
    }

    if let Some(bundle) = app_bundle_path
        && let Some(uri) = extract_app_icon_data_uri(bundle)
    {
        return Some(uri);
    }

    if let Some(host) = host_app.map(str::trim).filter(|s| !s.is_empty()) {
        let host_candidates = vec![format!("{host}.app"), host.to_owned()];
        if let Some(bundle) = find_installed_app_bundle(&host_candidates)
            && let Some(uri) = extract_app_icon_data_uri(&bundle)
        {
            return Some(uri);
        }
    }

    harness_family_svg_avatar_uri(family)
}

fn harness_family_avatar_uri(harness: &str, host_app: Option<&str>) -> Option<String> {
    harness_session_avatar_uri(harness, host_app, None)
}

/// Minimalist flat-2D Swiss geometric SVG avatar (< 1 KiB) per AI Harness family,
/// used as a clean fallback when no installed macOS `.app` bundle exists (CLI-only / Linux / Windows).
fn harness_family_svg_avatar_uri(family: &str) -> Option<String> {
    let svg: &'static str = match family {
        // Antigravity: cobalt circle + ascending geometric delta & orbital dot
        "antigravity" => {
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64"><circle cx="32" cy="32" r="32" fill="#2563EB"/><path d="M32 16L48 45H39.5L32 31L24.5 45H16L32 16Z" fill="#FFFFFF"/><circle cx="32" cy="43" r="3.5" fill="#93C5FD"/></svg>"##
        }
        // Codex / ChatGPT: obsidian circle + flat geometric terminal chevron & bar
        "codex" | "chatgpt" => {
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64"><circle cx="32" cy="32" r="32" fill="#18181B"/><path d="M19 22L31 32L19 42" fill="none" stroke="#FFFFFF" stroke-width="5" stroke-linecap="round" stroke-linejoin="round"/><line x1="34" y1="42" x2="46" y2="42" stroke="#34D399" stroke-width="5" stroke-linecap="round"/></svg>"##
        }
        // Claude Code: terracotta circle + crisp 8-point Swiss sunburst spark
        "claude-code" => {
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64"><circle cx="32" cy="32" r="32" fill="#C86A4B"/><g stroke="#FFFFFF" stroke-width="4.4" stroke-linecap="round"><line x1="32" y1="15" x2="32" y2="49"/><line x1="15" y1="32" x2="49" y2="32"/><line x1="20" y1="20" x2="44" y2="44"/><line x1="44" y1="20" x2="20" y2="44"/></g><circle cx="32" cy="32" r="4.5" fill="#C86A4B"/></svg>"##
        }
        // Gemini: official 4-point sapphire sparkle star
        "gemini" => {
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64"><rect width="64" height="64" rx="16" fill="#1A73E8"/><path d="M32 12C34.4 24.2 39.8 29.6 52 32C39.8 34.4 34.4 39.8 32 52C29.6 39.8 24.2 34.4 12 32C24.2 29.6 29.6 24.2 32 12Z" fill="#FFFFFF"/></svg>"##
        }
        // OpenCode: sleek charcoal squircle + geometric code brackets
        "opencode" => {
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64"><rect width="64" height="64" rx="16" fill="#18181B"/><path d="M25 22L15 32L25 42M39 22L49 32L39 42" fill="none" stroke="#FFFFFF" stroke-width="4.5" stroke-linecap="round" stroke-linejoin="round"/></svg>"##
        }
        // Z Code: bold indigo squircle + geometric Z glyph
        "zcode" => {
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64"><rect width="64" height="64" rx="16" fill="#4F46E5"/><path d="M20 20H44L20 44H44" fill="none" stroke="#FFFFFF" stroke-width="5" stroke-linecap="round" stroke-linejoin="round"/></svg>"##
        }
        // DeepSeek Harness: deep cobalt squircle + stylized wave
        "deepseek-harness" => {
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64"><rect width="64" height="64" rx="16" fill="#3B5BDB"/><path d="M16 36C20 24 31 19 44 23C40 28 38 35 46 39C37 45 22 45 16 36Z" fill="#FFFFFF"/></svg>"##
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
    if h.contains("chatgpt") {
        return "chatgpt";
    }
    if h.contains("claude") {
        return "claude-code";
    }
    if h.contains("gemini") {
        return "gemini";
    }
    if h.contains("workbuddy") || h.contains("codebuddy") {
        return "workbuddy";
    }
    if h.contains("qoder") {
        return "qoder";
    }
    if h.contains("zcode") || h.contains("z-code") || h.contains("z code") {
        return "zcode";
    }
    if h.contains("deepseek") {
        return "deepseek-harness";
    }
    if h.contains("opencode") {
        return "opencode";
    }
    if h.contains("cursor") {
        return "cursor";
    }
    if h.contains("windsurf") {
        return "windsurf";
    }
    if h.contains("trae") {
        return "trae";
    }
    if h.contains("orca") {
        return "orca";
    }
    if h.contains("doubao") || h.contains("豆包") {
        return "doubao";
    }
    if h.contains("qianwen") || h.contains("千问") {
        return "qianwen";
    }
    if h.contains("grok") {
        return "grok";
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
        if a.contains("claude") {
            return "claude-code";
        }
        if a.contains("chatgpt") {
            return "chatgpt";
        }
        if a.contains("workbuddy") || a.contains("codebuddy") {
            return "workbuddy";
        }
        if a.contains("qoder") {
            return "qoder";
        }
        if a.contains("z code") || a.contains("zcode") {
            return "zcode";
        }
        if a.contains("deepseek") {
            return "deepseek-harness";
        }
        if a.contains("opencode") {
            return "opencode";
        }
    }
    "harness"
}

fn harness_aliases(harness: &str) -> &'static [&'static str] {
    match resolve_harness_family(harness, None) {
        "antigravity" => &["antigravity", "agy"],
        "codex" => &["codex", "codex-cli"],
        "chatgpt" => &["chatgpt"],
        "claude-code" => &["claude code", "claude-code", "claude_code", "claude"],
        "gemini" => &["gemini", "gemini-cli"],
        "workbuddy" => &["workbuddy", "codebuddy"],
        "qoder" => &["qoder", "qoder cn"],
        "zcode" => &["zcode", "z code", "z-code"],
        "deepseek-harness" => &["deepseek harness", "deepseek-harness", "deepseek"],
        "opencode" => &["opencode"],
        "orca" => &["orca"],
        "cursor" => &["cursor", "cursor-agent"],
        "windsurf" => &["windsurf"],
        "trae" => &["trae"],
        "doubao" => &["doubao", "doubaowork", "豆包"],
        "qianwen" => &["qianwen", "通义千问"],
        "grok" => &["grok", "grok bot"],
        _ => &["ai harness", "harness"],
    }
}

fn harness_name_matches(segment: &str, harness: &str) -> bool {
    let seg = segment.trim().to_ascii_lowercase();
    if seg.is_empty() {
        return false;
    }
    if seg == harness.trim().to_ascii_lowercase()
        || seg == default_display_name(harness).to_ascii_lowercase()
    {
        return true;
    }
    harness_aliases(harness).iter().any(|alias| *alias == seg)
}

fn is_known_harness_label(segment: &str) -> bool {
    matches!(
        segment.trim().to_ascii_lowercase().as_str(),
        "antigravity"
            | "agy"
            | "codex"
            | "codex-cli"
            | "claude"
            | "claude code"
            | "claude-code"
            | "claude_code"
            | "gemini"
            | "gemini-cli"
            | "orca"
            | "cursor"
            | "cursor-agent"
            | "ai harness"
            | "harness"
    )
}

fn split_leading_title_segment(input: &str) -> Option<(&str, &str)> {
    const SEPARATORS: &[&str] = &[" · ", "·", " — ", " - ", ": ", " | ", " / "];
    let mut best: Option<(usize, usize)> = None;
    for sep in SEPARATORS {
        if let Some(pos) = input.find(sep)
            && pos > 0
            && best.is_none_or(|(best_pos, _)| pos < best_pos)
        {
            best = Some((pos, sep.len()));
        }
    }
    best.map(|(pos, sep_len)| (input[..pos].trim(), input[pos + sep_len..].trim()))
}

fn is_bare_short_id_token(s: &str) -> bool {
    let trimmed = s.trim();
    if let Some(rest) = trimmed.strip_prefix('#') {
        !rest.is_empty()
            && rest.len() <= 12
            && rest
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    } else {
        false
    }
}

/// Normalize a session display title so it NEVER repeats `<Harness> · <Harness>...`
/// and leads directly with the meaningful project/workspace/session title (since the
/// brand SVG avatar already identifies Antigravity/Codex/Claude/Gemini/Orca).
fn normalize_session_title(raw: &str, harness: &str) -> String {
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut cur = collapsed.trim().to_owned();
    if cur.is_empty() {
        return default_display_name(harness);
    }

    let is_generic_harness = resolve_harness_family(harness, None) == "harness";
    for _ in 0..4 {
        let Some((head, rest)) = split_leading_title_segment(&cur) else {
            break;
        };
        if rest.is_empty() {
            cur = head.to_owned();
            break;
        }
        let head_matches_own = harness_name_matches(head, harness);
        let rest_starts_with_same_head = {
            let head_low = head.to_ascii_lowercase();
            let rest_low = rest.to_ascii_lowercase();
            rest_low == head_low
                || rest_low.starts_with(&format!("{head_low} "))
                || rest_low.starts_with(&format!("{head_low}·"))
                || rest_low.starts_with(&format!("{head_low}-"))
                || rest_low.starts_with(&format!("{head_low}:"))
        };
        let duplicate_known_prefix = is_known_harness_label(head) && rest_starts_with_same_head;
        let generic_known_prefix =
            is_generic_harness && is_known_harness_label(head) && !is_known_harness_label(rest);

        if head_matches_own || duplicate_known_prefix || generic_known_prefix {
            if is_bare_short_id_token(rest) {
                let label = if head_matches_own {
                    default_display_name(harness)
                } else {
                    head.to_owned()
                };
                return format!("{label} {rest}");
            }
            cur = rest.to_owned();
        } else {
            break;
        }
    }

    if cur.is_empty() {
        default_display_name(harness)
    } else {
        cur
    }
}

fn is_safe_workspace_component(seg: &str) -> bool {
    let s = seg.trim();
    (1..=40).contains(&s.len())
        && !s.starts_with('.')
        && !s.chars().any(char::is_control)
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b' '))
}

fn is_generic_container_dir(seg: &str) -> bool {
    matches!(
        seg.to_ascii_lowercase().as_str(),
        "users"
            | "home"
            | "workspaces"
            | "worktrees"
            | "projects"
            | "repos"
            | "repositories"
            | "src"
            | "code"
            | "dev"
            | "desktop"
            | "documents"
            | "downloads"
            | "orca"
            | "bots"
            | "tmp"
            | "private"
            | "var"
            | "opt"
            | "library"
            | "applications"
            | "system"
            | "volumes"
    )
}

fn is_generic_leaf_dir(seg: &str) -> bool {
    matches!(
        seg.to_ascii_lowercase().as_str(),
        "main"
            | "master"
            | "trunk"
            | "app"
            | "src"
            | "core"
            | "web"
            | "server"
            | "client"
            | "api"
            | "frontend"
            | "backend"
            | "ui"
            | "cli"
            | "docs"
            | "packages"
    )
}

/// Convert a local filesystem path into a concise, privacy-safe workspace label
/// (e.g. `~/orca/workspaces/emo/penguin` -> `"emo · penguin"`, `~/.orca/bots/emo` -> `"emo · Bot"`,
/// `~` -> `"Home"`, `/Users/dev/projects/myapp` -> `"myapp"`).
/// Never exposes full paths, usernames, hidden directories, or system paths.
fn workspace_label_from_path(path: &Path) -> Option<String> {
    let raw = path.to_str()?.trim().trim_end_matches('/');
    if raw.is_empty() || raw == "/" {
        return None;
    }

    let comps: Vec<&str> = raw.split('/').filter(|s| !s.is_empty()).collect();
    if comps.is_empty() {
        return None;
    }

    // Check explicit $HOME match or `/Users/<name>` / `/home/<name>` home root.
    if let Ok(home) = std::env::var("HOME") {
        let home_trim = home.trim().trim_end_matches('/');
        if !home_trim.is_empty() && raw == home_trim {
            return Some("Home".to_owned());
        }
    }
    if comps.len() == 2 && matches!(comps[0], "Users" | "home") {
        return Some("Home".to_owned());
    }

    // Reject system / temp top-level paths that aren't user project workspaces.
    if matches!(
        comps[0],
        "System" | "Applications" | "Library" | "usr" | "bin" | "sbin" | "etc" | "var" | "tmp"
    ) || (comps.len() >= 2 && comps[0] == "private" && matches!(comps[1], "tmp" | "var" | "etc"))
    {
        return None;
    }

    let leaf = comps[comps.len() - 1];
    if !is_safe_workspace_component(leaf) {
        return None;
    }

    let parent = comps.len().checked_sub(2).map(|i| comps[i]);
    let grand = comps.len().checked_sub(3).map(|i| comps[i]);

    // `.../.orca/bots/<name>` or `.../bots/<name>` -> `<name> · Bot`
    if let Some(p) = parent
        && p.eq_ignore_ascii_case("bots")
    {
        return Some(format!("{leaf} · Bot"));
    }

    // `.../workspaces/<repo>/<worktree>` or `.../worktrees/<repo>/<worktree>` -> `<repo> · <worktree>`
    if let (Some(g), Some(p)) = (grand, parent)
        && matches!(
            g.to_ascii_lowercase().as_str(),
            "workspaces" | "worktrees" | ".worktrees"
        )
        && is_safe_workspace_component(p)
        && !is_generic_container_dir(p)
    {
        return Some(format!("{p} · {leaf}"));
    }

    // `.../<repo>/.worktrees/<worktree>` or `.../<repo>/worktrees/<worktree>` -> `<repo> · <worktree>`
    if let (Some(g), Some(p)) = (grand, parent)
        && matches!(p.to_ascii_lowercase().as_str(), "worktrees" | ".worktrees")
        && is_safe_workspace_component(g)
        && !is_generic_container_dir(g)
    {
        return Some(format!("{g} · {leaf}"));
    }

    // If leaf itself is generic (`main`, `src`, `app`, `web`), qualify with its parent repo name.
    if is_generic_leaf_dir(leaf)
        && let Some(p) = parent
        && is_safe_workspace_component(p)
        && !is_generic_container_dir(p)
        && !(comps.len() == 3 && matches!(comps[0], "Users" | "home"))
    {
        return Some(format!("{p} · {leaf}"));
    }

    Some(leaf.to_owned())
}

fn extract_safe_workspace_path(args: &str) -> Option<String> {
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
            if !trimmed.is_empty() && !trimmed.starts_with('-') {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

/// Extract ONLY a safe, concise workspace label from workspace flags (`--cwd`, `-C`, `--workspace`, `--dir`).
/// Never exposes full paths, prompts, or user arguments.
fn extract_safe_workspace_label(args: &str) -> Option<String> {
    let raw = extract_safe_workspace_path(args)?;
    workspace_label_from_path(Path::new(&raw))
}

/// Extract ONLY a concise, safe alphanumeric session short-id from metadata flags
/// (such as `agy-sessions/<hash>`, `--session-id`, `--session`, `--resume`).
/// Never extracts prompts or arbitrary text.
fn extract_safe_session_short_id(args: &str) -> Option<String> {
    if let Some(idx) = args.find("agy-sessions/") {
        let tail = &args[idx + "agy-sessions/".len()..];
        let seg = tail
            .split(['/', ' ', '\t', '"', '\''])
            .next()
            .unwrap_or("")
            .trim();
        if seg.len() >= 4 && seg.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Some(seg[..seg.len().min(4)].to_ascii_lowercase());
        }
    }

    let tokens: Vec<&str> = args.split_whitespace().collect();
    for (idx, tok) in tokens.iter().enumerate() {
        let candidate = tok
            .strip_prefix("--session-id=")
            .or_else(|| tok.strip_prefix("--session="))
            .or_else(|| tok.strip_prefix("--resume="))
            .or_else(|| {
                if matches!(*tok, "--session-id" | "--session" | "--resume") {
                    tokens.get(idx + 1).copied()
                } else {
                    None
                }
            });
        if let Some(raw) = candidate {
            let clean = raw.trim_matches(['"', '\'']);
            if (4..=64).contains(&clean.len())
                && !clean.starts_with('-')
                && clean
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            {
                let compact: String = clean
                    .chars()
                    .filter(|c| c.is_ascii_alphanumeric())
                    .take(4)
                    .collect();
                if compact.len() >= 4 {
                    return Some(compact.to_ascii_lowercase());
                }
            }
        }
    }
    None
}

/// Strictly read-only OS metadata lookup for a live process's current working directory.
#[cfg(target_os = "macos")]
fn read_process_cwd(pid: i32) -> Option<PathBuf> {
    if pid <= 0 {
        return None;
    }
    let mut buf = vec![0u8; 4096];
    let len = unsafe { emo_harness_pid_cwd(pid, buf.as_mut_ptr().cast::<c_char>(), buf.len()) };
    if len <= 0 {
        return None;
    }
    let slice = &buf[..len as usize];
    let raw = std::str::from_utf8(slice).ok()?.trim();
    if raw.is_empty() || raw == "/" {
        return None;
    }
    Some(PathBuf::from(raw))
}

#[cfg(target_os = "linux")]
fn read_process_cwd(pid: i32) -> Option<PathBuf> {
    if pid <= 0 {
        return None;
    }
    std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn read_process_cwd(_pid: i32) -> Option<PathBuf> {
    None
}

#[cfg(any(unix, test))]
fn clean_bridge_session_title(harness: &str, stem: &str) -> String {
    let disp = default_display_name(harness);
    let slug = sanitize_slug(stem);
    let mut cur = slug.as_str();
    let harness_us = harness.replace('-', "_");
    for _ in 0..3 {
        let low = cur.to_ascii_lowercase();
        let next = if low.starts_with(&harness.to_ascii_lowercase()) {
            &cur[harness.len()..]
        } else if low.starts_with(&harness_us.to_ascii_lowercase()) {
            &cur[harness_us.len()..]
        } else {
            break;
        };
        let trimmed = next.trim_matches(['-', '_', '.']);
        if trimmed == cur {
            break;
        }
        cur = trimmed;
    }
    if cur.is_empty()
        || cur.eq_ignore_ascii_case("bridge")
        || cur.eq_ignore_ascii_case("sock")
        || cur.eq_ignore_ascii_case("socket")
        || cur.eq_ignore_ascii_case("ipc")
        || harness_name_matches(cur, harness)
    {
        disp
    } else {
        cur.to_owned()
    }
}

struct TitleDisambigItem {
    session_id: String,
    title: String,
    harness: String,
    pid: Option<i32>,
    short_id: Option<String>,
}

fn fallback_short_id(session_id: &str, pid: Option<i32>) -> String {
    if let Some(p) = pid {
        return format!("{}", p % 10_000);
    }
    let tail: String = session_id
        .chars()
        .rev()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(4)
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    if tail.is_empty() {
        "1".to_owned()
    } else {
        tail.to_ascii_lowercase()
    }
}

/// Two-stage collision disambiguator:
/// 1. If colliding sessions come from DIFFERENT harnesses, append ` · <Harness>`.
/// 2. If sessions STILL collide (same title & same harness), append concise `#<short_id>`.
fn disambiguate_title_items(items: &mut [TitleDisambigItem]) {
    // Stage 1: append harness suffix only when different harnesses share a title.
    let mut groups: HashMap<String, Vec<usize>> = HashMap::new();
    for (idx, item) in items.iter().enumerate() {
        groups
            .entry(item.title.to_ascii_lowercase())
            .or_default()
            .push(idx);
    }
    for indices in groups.values() {
        if indices.len() <= 1 {
            continue;
        }
        let distinct_harnesses: HashSet<&str> = indices
            .iter()
            .map(|&i| resolve_harness_family(&items[i].harness, None))
            .collect();
        if distinct_harnesses.len() > 1 {
            for &i in indices {
                let disp = default_display_name(&items[i].harness);
                if !items[i]
                    .title
                    .to_ascii_lowercase()
                    .contains(&disp.to_ascii_lowercase())
                {
                    items[i].title = format!("{} · {}", items[i].title, disp);
                }
            }
        }
    }

    // Stage 2: append concise `#<short_id>` for any remaining collisions.
    let mut groups2: HashMap<String, Vec<usize>> = HashMap::new();
    for (idx, item) in items.iter().enumerate() {
        groups2
            .entry(item.title.to_ascii_lowercase())
            .or_default()
            .push(idx);
    }
    for indices in groups2.values() {
        if indices.len() <= 1 {
            continue;
        }
        let mut used: HashSet<String> = HashSet::new();
        for (ord, &i) in indices.iter().enumerate() {
            let primary = items[i]
                .short_id
                .clone()
                .unwrap_or_else(|| fallback_short_id(&items[i].session_id, items[i].pid));
            let mut candidate = format!("{} #{primary}", items[i].title);
            if !used.insert(candidate.to_ascii_lowercase()) {
                if let Some(pid) = items[i].pid {
                    candidate = format!("{} #{pid}", items[i].title);
                }
                if !used.insert(candidate.to_ascii_lowercase()) {
                    candidate = format!("{} #{primary}-{}", items[i].title, ord + 1);
                    used.insert(candidate.to_ascii_lowercase());
                }
            }
            items[i].title = candidate;
        }
    }
}

fn disambiguate_discovered_sessions(sessions: &mut [DiscoveredSession]) {
    let mut items: Vec<TitleDisambigItem> = sessions
        .iter()
        .map(|s| TitleDisambigItem {
            session_id: s.session_id.clone(),
            title: s.title.clone(),
            harness: s.harness.clone(),
            pid: s.pid,
            short_id: s.short_id.clone(),
        })
        .collect();
    disambiguate_title_items(&mut items);
    for (session, item) in sessions.iter_mut().zip(items) {
        session.title = item.title;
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

#[cfg(any(unix, test))]
fn extract_comm_from_args(args: &str) -> String {
    let trimmed = args.trim();
    if let Some(marker_idx) = trimmed.find(".app/Contents/MacOS/") {
        let after_marker = &trimmed[marker_idx + ".app/Contents/MacOS/".len()..];
        let exe_end = after_marker
            .find(" -")
            .map(|rel| marker_idx + ".app/Contents/MacOS/".len() + rel)
            .unwrap_or(trimmed.len());
        return trimmed[..exe_end].trim().to_owned();
    }
    trimmed
        .split_whitespace()
        .next()
        .unwrap_or(trimmed)
        .to_owned()
}

/// Parse `ps -eo pid=,ppid=,args=` cleanly without space-splitting executable paths
/// (macOS `.app` helpers like `Antigravity Helper (Renderer)` contain spaces in `comm`).
#[cfg(any(unix, test))]
fn parse_ps_args_output(raw: &str) -> Vec<PsProcess> {
    let mut out = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut iter = trimmed.splitn(3, char::is_whitespace);
        let Some(pid_s) = iter.next() else {
            continue;
        };
        let Some(rest_after_pid) = trimmed.strip_prefix(pid_s).map(str::trim_start) else {
            continue;
        };
        let Some(ppid_s) = rest_after_pid.split_whitespace().next() else {
            continue;
        };
        let Some(args) = rest_after_pid.strip_prefix(ppid_s).map(str::trim_start) else {
            continue;
        };
        if args.is_empty() {
            continue;
        }
        let Ok(pid) = pid_s.parse::<i32>() else {
            continue;
        };
        let Ok(ppid) = ppid_s.parse::<i32>() else {
            continue;
        };
        let comm = extract_comm_from_args(args);
        out.push(PsProcess {
            pid,
            ppid,
            comm,
            args: args.to_owned(),
        });
    }
    out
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

    // Never classify emo itself, build tools, shells, inspectors, or Electron/Chromium
    // helper/renderer/GPU/utility/sidecar sub-processes as AI Harness sessions.
    if comm_base.starts_with("emo-")
        || comm_base.starts_with("terminal-host")
        || comm_base.contains("helper")
        || matches!(
            comm_base.as_str(),
            "emo"
                | "ps"
                | "pgrep"
                | "grep"
                | "rg"
                | "cargo"
                | "rustc"
                | "sh"
                | "zsh"
                | "bash"
                | "orca-provider-exec"
                | "orca-sidecar"
                | "orca-menu-bar"
                | "chrome_crashpad_handler"
        )
        || args_low.contains("emo-plugin-harness")
        || args_low.contains("emo-daemon")
        || args_low.contains("--type=renderer")
        || args_low.contains("--type=gpu-process")
        || args_low.contains("--type=utility")
        || args_low.contains("--type=zygote")
        || args_low.contains("--type=ppapi")
        || args_low.contains("--type=broker")
        || args_low.contains("--type=crashpad-handler")
        || args_low.contains("--type=extensionhost")
        || args_low.contains("helper.app")
        || args_low.contains("helper (")
        || args_low.contains("chrome_crashpad_handler")
        || args_low.contains("sidecar_sdk")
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

    // 6. ChatGPT desktop
    if args_low.contains("/chatgpt.app/contents/macos/") || comm_base == "chatgpt" {
        return Some("chatgpt");
    }

    // 7. Claude desktop
    if args_low.contains("/claude.app/contents/macos/") {
        return Some("claude-code");
    }

    // 8. WorkBuddy / CodeBuddy
    if args_low.contains("/workbuddy.app/contents/macos/")
        || args_low.contains("/codebuddy.app/contents/macos/")
        || matches!(comm_base.as_str(), "workbuddy" | "codebuddy")
    {
        return Some("workbuddy");
    }

    // 9. Qoder / Qoder CN
    if args_low.contains("/qoder cn.app/contents/macos/")
        || args_low.contains("/qoder.app/contents/macos/")
        || matches!(comm_base.as_str(), "qoder" | "qoder cn")
    {
        return Some("qoder");
    }

    // 10. Z Code
    if args_low.contains("/z code.app/contents/macos/")
        || args_low.contains("/zcode.app/contents/macos/")
        || matches!(comm_base.as_str(), "zcode" | "z-code")
        || matches!(first_tok.as_deref(), Some("zcode" | "z-code"))
    {
        return Some("zcode");
    }

    // 11. DeepSeek Harness
    if args_low.contains("/deepseek harness.app/contents/macos/")
        || args_low.contains("/deepseek.app/contents/macos/")
        || comm_base == "deepseek-harness"
    {
        return Some("deepseek-harness");
    }

    // 12. OpenCode CLI / App
    if args_low.contains("/opencode.app/contents/macos/")
        || comm_base == "opencode"
        || matches!(first_tok.as_deref(), Some("opencode"))
        || (matches!(comm_base.as_str(), "node" | "bun" | "deno")
            && (matches!(second_tok.as_deref(), Some("opencode"))
                || args_low.contains("/bin/opencode")))
    {
        return Some("opencode");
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

fn extract_enclosing_app_from_cmdline(cmdline: &str) -> Option<PathBuf> {
    // Handle macOS `.app` paths with spaces (e.g. `/Applications/Qoder CN.app/Contents/MacOS/Qoder CN`)
    let low = cmdline.to_ascii_lowercase();
    let mut search_from = 0usize;
    while let Some(rel) = low[search_from..].find(".app/") {
        let app_end = search_from + rel + 4;
        // Walk backwards to the start of the path (beginning of string, quote, or ` /` boundary).
        let prefix = &cmdline[..app_end];
        let start = if let Some(idx) = prefix.rfind(" /") {
            idx + 1
        } else if let Some(idx) = prefix.rfind("\"/") {
            idx + 1
        } else if let Some(idx) = prefix.rfind("'/") {
            idx + 1
        } else if prefix.starts_with('/') {
            0
        } else {
            search_from = app_end;
            continue;
        };
        let candidate = PathBuf::from(&cmdline[start..app_end]);
        if let Some(bundle) = enclosing_app_bundle(&candidate) {
            return Some(bundle);
        }
        search_from = app_end;
    }
    None
}

fn infer_enclosing_app_bundle(pid: i32, by_pid: &HashMap<i32, &PsProcess>) -> Option<PathBuf> {
    let mut cur = pid;
    for _ in 0..16 {
        let proc_entry = by_pid.get(&cur)?;
        if let Some(bundle) = extract_enclosing_app_from_cmdline(&proc_entry.args)
            .or_else(|| extract_enclosing_app_from_cmdline(&proc_entry.comm))
        {
            return Some(bundle);
        }
        if proc_entry.ppid <= 1 || proc_entry.ppid == cur {
            break;
        }
        cur = proc_entry.ppid;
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

#[cfg(unix)]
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
            app_bundle_path: None,
            short_id: None,
        });
    }

    // 2. Discover running local Harness processes (pure metadata from `ps` or test mock).
    let proc_disabled = std::env::var("EMO_HARNESS_DISABLE_PROC_DISCOVERY")
        .ok()
        .is_some_and(|v| matches!(v.trim(), "1" | "true" | "yes"));
    if !proc_disabled {
        let (procs, is_mock_ps) = if let Ok(mock) = std::env::var("EMO_HARNESS_MOCK_PS") {
            (parse_ps_output(&mock), true)
        } else {
            #[cfg(unix)]
            {
                let parsed = Command::new("ps")
                    .args(["-eo", "pid=,ppid=,args="])
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .output()
                    .ok()
                    .filter(|o| o.status.success())
                    .map(|o| parse_ps_args_output(&String::from_utf8_lossy(&o.stdout)))
                    .unwrap_or_default();
                (parsed, false)
            }
            #[cfg(not(unix))]
            {
                (Vec::new(), false)
            }
        };

        if !procs.is_empty() {
            let self_pid = std::process::id() as i32;
            let by_pid: HashMap<i32, &PsProcess> = procs.iter().map(|p| (p.pid, p)).collect();
            let mut matched_harnesses: HashMap<i32, &'static str> = HashMap::new();
            for p in &procs {
                if p.pid == self_pid || p.pid <= 0 {
                    continue;
                }
                if let Some(harness) = classify_harness_process(&p.comm, &p.args) {
                    matched_harnesses.insert(p.pid, harness);
                }
            }

            for p in &procs {
                let Some(&harness) = matched_harnesses.get(&p.pid) else {
                    continue;
                };
                if channel_filter != "harness" && harness != channel_filter {
                    continue;
                }
                // Skip internal child sub-processes whose ancestor is already classified as the
                // exact same harness (e.g. `Antigravity.app` -> child `language_server` hub).
                let mut has_same_harness_ancestor = false;
                let mut cur_ppid = p.ppid;
                for _ in 0..16 {
                    if cur_ppid <= 1 || cur_ppid == p.pid {
                        break;
                    }
                    if matched_harnesses.get(&cur_ppid).copied() == Some(harness) {
                        has_same_harness_ancestor = true;
                        break;
                    }
                    let Some(parent) = by_pid.get(&cur_ppid) else {
                        break;
                    };
                    if parent.ppid == cur_ppid {
                        break;
                    }
                    cur_ppid = parent.ppid;
                }
                if has_same_harness_ancestor {
                    continue;
                }

                let session_id = format!("local:{harness}:pid-{}", p.pid);
                if !seen_ids.insert(session_id.clone()) {
                    continue;
                }
                let model =
                    extract_safe_model_arg(&p.args).unwrap_or_else(|| default_model.to_owned());
                let host_app = infer_host_app(p.pid, &by_pid);
                let app_bundle_path = infer_enclosing_app_bundle(p.pid, &by_pid);
                let workspace = extract_safe_workspace_label(&p.args).or_else(|| {
                    if is_mock_ps {
                        None
                    } else {
                        read_process_cwd(p.pid).and_then(|cwd| workspace_label_from_path(&cwd))
                    }
                });
                let short_id = extract_safe_session_short_id(&p.args);
                let raw_title = match (&workspace, &host_app) {
                    (Some(ws), _) => ws.clone(),
                    (None, Some(app)) if !harness_name_matches(app, harness) => app.clone(),
                    (None, _) => default_display_name(harness),
                };
                let title = normalize_session_title(&raw_title, harness);
                out.push(DiscoveredSession {
                    session_id,
                    title,
                    harness: harness.to_owned(),
                    model,
                    pid: Some(p.pid),
                    host_app,
                    app_bundle_path,
                    short_id,
                });
            }
        }
    }

    out.sort_by(|a, b| a.session_id.cmp(&b.session_id));
    disambiguate_discovered_sessions(&mut out);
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
/// `"Codex · cerith (pid 555)"` -> `"cerith"`, `"emo · penguin"` -> `"penguin"`,
/// `"emo · penguin · Codex"` -> `"penguin"`, or `"emo · Bot"` -> `"emo"`.
fn extract_workspace_hint(title: Option<&str>) -> Option<String> {
    let raw = title?.trim();
    if raw.is_empty() {
        return None;
    }
    let segments: Vec<&str> = raw
        .split('·')
        .flat_map(|part| part.split(" - "))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    for seg in segments.into_iter().rev() {
        let without_pid = seg.split("(pid").next().unwrap_or(seg).trim();
        let without_hash = without_pid
            .rsplit_once(" #")
            .filter(|(_, tail)| is_bare_short_id_token(&format!("#{tail}")))
            .map(|(head, _)| head.trim())
            .unwrap_or(without_pid);
        let base = without_hash
            .rsplit('/')
            .next()
            .unwrap_or(without_hash)
            .trim();
        if base.len() >= 2
            && !is_bare_short_id_token(base)
            && !matches!(
                base.to_ascii_lowercase().as_str(),
                "orca"
                    | "terminal"
                    | "iterm2"
                    | "ghostty"
                    | "wezterm"
                    | "warp"
                    | "alacritty"
                    | "kitty"
                    | "cursor"
                    | "vscode"
                    | "visual studio code"
                    | "codex"
                    | "claude"
                    | "claude code"
                    | "claude-code"
                    | "gemini"
                    | "antigravity"
                    | "ai harness"
                    | "harness"
                    | "bot"
                    | "home"
                    | "desktop"
                    | "bridge"
                    | "live"
            )
        {
            return Some(base.to_owned());
        }
    }
    None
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
        PluginActionSpec {
            name: "harness.catalog".into(),
            description: "List installed and running local AI Harnesses with their real in-memory app icons".into(),
            input_schema: json!({
                "type": "object",
                "properties": {}
            }),
            requires_approval: false,
        },
    ]
}

fn cli_binary_installed(binary_names: &[&str]) -> bool {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(path_env) = std::env::var_os("PATH") {
        dirs.extend(std::env::split_paths(&path_env));
    }
    for extra in ["/opt/homebrew/bin", "/usr/local/bin"] {
        let p = PathBuf::from(extra);
        if !dirs.contains(&p) {
            dirs.push(p);
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        let h = PathBuf::from(home);
        for rel in [".local/bin", ".opencode/bin", ".cargo/bin"] {
            let p = h.join(rel);
            if !dirs.contains(&p) {
                dirs.push(p);
            }
        }
    }
    for name in binary_names {
        for dir in &dirs {
            let cand = dir.join(name);
            if cand.is_file() {
                return true;
            }
        }
    }
    false
}

/// Strictly in-memory catalog of installed and running local AI Harnesses with real OS app icons.
fn build_harness_catalog(state: &Arc<Mutex<HarnessState>>) -> Value {
    struct CatalogDef {
        id: &'static str,
        display_name: &'static str,
        cli_bins: &'static [&'static str],
    }

    const CATALOG_DEFS: &[CatalogDef] = &[
        CatalogDef {
            id: "antigravity",
            display_name: "Antigravity",
            cli_bins: &["antigravity", "agy"],
        },
        CatalogDef {
            id: "claude-code",
            display_name: "Claude",
            cli_bins: &["claude", "claude-code"],
        },
        CatalogDef {
            id: "chatgpt",
            display_name: "ChatGPT",
            cli_bins: &[],
        },
        CatalogDef {
            id: "codex",
            display_name: "Codex",
            cli_bins: &["codex", "codex-cli"],
        },
        CatalogDef {
            id: "gemini",
            display_name: "Gemini",
            cli_bins: &["gemini", "gemini-cli"],
        },
        CatalogDef {
            id: "workbuddy",
            display_name: "WorkBuddy",
            cli_bins: &["workbuddy", "codebuddy"],
        },
        CatalogDef {
            id: "qoder",
            display_name: "Qoder CN",
            cli_bins: &["qoder"],
        },
        CatalogDef {
            id: "zcode",
            display_name: "Z Code",
            cli_bins: &["zcode", "z-code"],
        },
        CatalogDef {
            id: "deepseek-harness",
            display_name: "DeepSeek Harness",
            cli_bins: &["deepseek-harness"],
        },
        CatalogDef {
            id: "opencode",
            display_name: "OpenCode",
            cli_bins: &["opencode"],
        },
        CatalogDef {
            id: "cursor",
            display_name: "Cursor",
            cli_bins: &["cursor", "cursor-agent"],
        },
        CatalogDef {
            id: "orca",
            display_name: "Orca",
            cli_bins: &["orca"],
        },
        CatalogDef {
            id: "windsurf",
            display_name: "Windsurf",
            cli_bins: &["windsurf"],
        },
        CatalogDef {
            id: "trae",
            display_name: "Trae",
            cli_bins: &["trae"],
        },
        CatalogDef {
            id: "doubao",
            display_name: "豆包",
            cli_bins: &[],
        },
        CatalogDef {
            id: "qianwen",
            display_name: "通义千问",
            cli_bins: &[],
        },
        CatalogDef {
            id: "grok",
            display_name: "Grok",
            cli_bins: &[],
        },
    ];

    let running_families: HashSet<String> = {
        let guard = state.lock().expect("state lock poisoned");
        guard
            .sessions
            .values()
            .map(|s| resolve_harness_family(&s.harness, s.host_app.as_deref()).to_owned())
            .collect()
    };

    let mut entries = Vec::new();
    for def in CATALOG_DEFS {
        let app_candidates: Vec<String> = harness_candidate_apps(def.id)
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        let found_bundle = find_installed_app_bundle(&app_candidates);
        let cli_present = !def.cli_bins.is_empty() && cli_binary_installed(def.cli_bins);
        let running = running_families.contains(def.id);
        let installed = found_bundle.is_some() || cli_present || running;

        let app_name = found_bundle
            .as_ref()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .map(ToOwned::to_owned);

        let icon = found_bundle
            .as_deref()
            .and_then(extract_app_icon_data_uri)
            .or_else(|| harness_family_svg_avatar_uri(def.id));

        let mut obj = serde_json::Map::new();
        obj.insert("id".into(), json!(def.id));
        obj.insert("display_name".into(), json!(def.display_name));
        obj.insert("installed".into(), json!(installed));
        obj.insert("running".into(), json!(running));
        obj.insert("has_app_bundle".into(), json!(found_bundle.is_some()));
        if let Some(an) = app_name {
            obj.insert("app_name".into(), json!(an));
        }
        if let Some(ic) = icon {
            obj.insert("icon".into(), json!(ic));
        }
        entries.push(Value::Object(obj));
    }

    json!({ "harnesses": entries })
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
            let cwd_label = params
                .get("cwd")
                .and_then(Value::as_str)
                .and_then(|p| workspace_label_from_path(Path::new(p.trim())));
            let title = params
                .get("title")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|t| normalize_session_title(t, &harness))
                .unwrap_or_else(|| match cwd_label {
                    Some(ws) => normalize_session_title(&ws, &harness),
                    None => normalize_session_title(&session_id, &harness),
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
                if matches!(norm, "harness.catalog" | "harness_catalog") {
                    refresh_local(false, &mut last_discovery, &state);
                    let data = build_harness_catalog(&state);
                    let _ = emit_frame(
                        &stdout,
                        &PluginToHost::ActionResult {
                            request_id,
                            ok: true,
                            data: Some(data),
                            error: None,
                        },
                    );
                    continue;
                }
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
        assert_eq!(manifest.actions.len(), 5);
        assert!(
            manifest
                .actions
                .iter()
                .any(|a| a.name == "locate_target" && !a.requires_approval)
        );
        assert!(
            manifest
                .actions
                .iter()
                .any(|a| a.name == "harness.catalog" && !a.requires_approval)
        );
        assert!(!manifest.host_apps.is_empty());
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
                    app_bundle_path: None,
                    short_id: None,
                },
                DiscoveredSession {
                    session_id: "local:gemini:pid-222".into(),
                    title: "Gemini · Terminal (pid 222)".into(),
                    harness: "gemini".into(),
                    model: String::new(),
                    pid: Some(222),
                    host_app: Some("Terminal".into()),
                    app_bundle_path: None,
                    short_id: None,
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
                app_bundle_path: None,
                short_id: None,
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
                app_bundle_path: None,
                short_id: None,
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
            "chatgpt",
            "claude-code",
            "gemini",
            "workbuddy",
            "qoder",
            "zcode",
            "deepseek-harness",
            "opencode",
            "orca",
            "cursor",
            "harness",
        ] {
            let uri = harness_family_svg_avatar_uri(family)
                .unwrap_or_else(|| panic!("missing SVG fallback avatar for `{family}`"));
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

            // Runtime avatar URI (real macOS .app PNG when installed, SVG fallback otherwise)
            let live_uri = harness_family_avatar_uri(family, None)
                .unwrap_or_else(|| panic!("missing live avatar for `{family}`"));
            assert_eq!(
                sanitize_avatar_data_uri(&live_uri).as_deref(),
                Some(live_uri.as_str()),
                "live avatar for `{family}` failed proto sanitizer"
            );
        }

        // Catalog returns sanitized icons for all defined harnesses strictly in RAM
        let state = Arc::new(Mutex::new(HarnessState::default()));
        let catalog = build_harness_catalog(&state);
        let items = catalog["harnesses"].as_array().expect("harnesses array");
        assert!(items.len() >= 10);
        for item in items {
            let id = item["id"].as_str().unwrap_or("");
            let icon = item["icon"].as_str().unwrap_or("");
            assert!(
                sanitize_avatar_data_uri(icon).is_some(),
                "catalog icon for `{id}` must be valid sanitized data URI"
            );
        }

        // Process classification for desktop & CLI AI harnesses
        assert_eq!(
            classify_harness_process(
                "ChatGPT",
                "/Applications/ChatGPT.app/Contents/MacOS/ChatGPT"
            ),
            Some("chatgpt")
        );
        assert_eq!(
            classify_harness_process("Claude", "/Applications/Claude.app/Contents/MacOS/Claude"),
            Some("claude-code")
        );
        assert_eq!(
            classify_harness_process(
                "WorkBuddy",
                "/Applications/WorkBuddy.app/Contents/MacOS/WorkBuddy"
            ),
            Some("workbuddy")
        );
        assert_eq!(
            classify_harness_process(
                "Qoder CN",
                "/Applications/Qoder CN.app/Contents/MacOS/Qoder CN"
            ),
            Some("qoder")
        );
        assert_eq!(
            classify_harness_process(
                "DeepSeek Harness",
                "/Applications/DeepSeek Harness.app/Contents/MacOS/DeepSeek Harness"
            ),
            Some("deepseek-harness")
        );
        assert_eq!(
            classify_harness_process("opencode", "/Users/dev/.opencode/bin/opencode"),
            Some("opencode")
        );
        assert_eq!(
            classify_harness_process("zcode", "/Applications/Z Code.app/Contents/MacOS/Z Code"),
            Some("zcode")
        );

        // Workspace extraction & clean titles (leading with meaningful names, no duplicate prefix)
        assert_eq!(
            extract_safe_workspace_label("codex --cwd /Users/dev/emo/fulmar --model gpt-5.4")
                .as_deref(),
            Some("fulmar")
        );
        assert_eq!(clean_bridge_session_title("gemini", "gemini-live"), "live");
        assert_eq!(clean_bridge_session_title("codex", "codex-bridge"), "Codex");
        assert_eq!(
            clean_bridge_session_title("antigravity", "antigravity-antigravity"),
            "Antigravity"
        );
        assert_eq!(
            clean_bridge_session_title("antigravity", "antigravity-emo-home"),
            "emo-home"
        );
    }

    #[test]
    fn normalize_session_title_strips_duplicate_and_leading_harness_prefixes() {
        assert_eq!(
            normalize_session_title("Antigravity · Antigravity", "antigravity"),
            "Antigravity"
        );
        assert_eq!(
            normalize_session_title("Antigravity · Antigravity #4821", "antigravity"),
            "Antigravity #4821"
        );
        assert_eq!(
            normalize_session_title("Antigravity · Antigravity · emo · Home", "antigravity"),
            "emo · Home"
        );
        assert_eq!(
            normalize_session_title("Antigravity · emo · Home", "antigravity"),
            "emo · Home"
        );
        assert_eq!(
            normalize_session_title("Antigravity - Antigravity", "antigravity"),
            "Antigravity"
        );
        assert_eq!(
            normalize_session_title("Codex · Release v0.3.0", "codex"),
            "Release v0.3.0"
        );
        assert_eq!(
            normalize_session_title("Claude Code · Claude Code · mgo · Fix CI", "claude-code"),
            "mgo · Fix CI"
        );
        assert_eq!(
            normalize_session_title("Antigravity · #1234", "antigravity"),
            "Antigravity #1234"
        );
        // Generic harness channel still strips duplicate prefixes.
        assert_eq!(
            normalize_session_title("Antigravity · Antigravity", "harness"),
            "Antigravity"
        );
        assert_eq!(
            normalize_session_title("Antigravity · Antigravity · emo", "harness"),
            "emo"
        );
        // Preserves host-app + different harness suffix cleanly (idempotent).
        assert_eq!(
            normalize_session_title("Orca · Codex", "codex"),
            "Orca · Codex"
        );
        assert_eq!(
            normalize_session_title("emo · penguin · Antigravity", "antigravity"),
            "emo · penguin · Antigravity"
        );
        // Already clean titles remain unchanged.
        assert_eq!(
            normalize_session_title("Release v0.3.0", "antigravity"),
            "Release v0.3.0"
        );
    }

    #[test]
    fn workspace_label_and_session_short_id_extract_meaningful_metadata_only() {
        assert_eq!(
            workspace_label_from_path(Path::new("/Users/dev/orca/workspaces/emo/penguin"))
                .as_deref(),
            Some("emo · penguin")
        );
        assert_eq!(
            workspace_label_from_path(Path::new("/Users/dev/orca/workspaces/mgo/wreckfish"))
                .as_deref(),
            Some("mgo · wreckfish")
        );
        assert_eq!(
            workspace_label_from_path(Path::new("/Users/dev/.orca/bots/emo")).as_deref(),
            Some("emo · Bot")
        );
        assert_eq!(
            workspace_label_from_path(Path::new("/Users/dev/emo/.worktrees/fix-ci")).as_deref(),
            Some("emo · fix-ci")
        );
        assert_eq!(
            workspace_label_from_path(Path::new("/Users/dev/projects/my-app")).as_deref(),
            Some("my-app")
        );
        assert_eq!(
            workspace_label_from_path(Path::new("/Users/dev/emo/main")).as_deref(),
            Some("emo · main")
        );
        assert_eq!(
            workspace_label_from_path(Path::new("/Users/dev")).as_deref(),
            Some("Home")
        );
        assert_eq!(workspace_label_from_path(Path::new("/")), None);
        assert_eq!(workspace_label_from_path(Path::new("/tmp/scratch")), None);

        assert_eq!(
            extract_safe_session_short_id(
                "/Users/dev/.local/bin/agy acp --app-data-dir /Users/dev/Library/Application Support/orca/agy-sessions/7915c08c477b450733fde699f7951ab1"
            )
            .as_deref(),
            Some("7915")
        );
        assert_eq!(
            extract_safe_session_short_id("claude --session-id abcd1234 -p \"secret prompt\"")
                .as_deref(),
            Some("abcd")
        );

        assert_eq!(
            extract_workspace_hint(Some("emo · penguin")).as_deref(),
            Some("penguin")
        );
        assert_eq!(
            extract_workspace_hint(Some("emo · penguin · Codex")).as_deref(),
            Some("penguin")
        );
        assert_eq!(
            extract_workspace_hint(Some("emo · penguin #7915")).as_deref(),
            Some("penguin")
        );
        assert_eq!(
            extract_workspace_hint(Some("emo · Bot")).as_deref(),
            Some("emo")
        );
        assert_eq!(extract_workspace_hint(Some("Antigravity")), None);
    }

    #[test]
    fn ps_args_parser_filters_electron_helpers_and_handles_spaces_in_app_paths() {
        let macos_ps = "\
83234 1 /Applications/Antigravity.app/Contents/MacOS/Antigravity
83240 83234 /Applications/Antigravity.app/Contents/Frameworks/Antigravity Helper.app/Contents/MacOS/Antigravity Helper --type=gpu-process --user-data-dir=/tmp/x
83242 83234 /Applications/Antigravity.app/Contents/Frameworks/Antigravity Helper.app/Contents/MacOS/Antigravity Helper --type=utility --service-sandbox-type=network
96724 83234 /Applications/Antigravity.app/Contents/Frameworks/Antigravity Helper (Renderer).app/Contents/MacOS/Antigravity Helper (Renderer) --type=renderer
83613 83234 /Applications/Antigravity.app/Contents/Resources/bin/language_server --standalone --override_ide_name antigravity
83767 83613 /Applications/Antigravity.app/Contents/Frameworks/Antigravity Helper.app/Contents/MacOS/Antigravity Helper --import=/tmp/sidecar_sdk/register_loader.js
13759 72410 /Applications/Orca.app/Contents/MacOS/orca-provider-exec --cli-input-fd7 -- --dangerously-skip-permissions
13760 13759 /Users/dev/.local/bin/agy acp --dangerously-skip-permissions --app-data-dir /Users/dev/Library/Application Support/orca/agy-sessions/7915c08c477b450733fde699f7951ab1
";
        let parsed = parse_ps_args_output(macos_ps);
        let classified: Vec<(i32, &'static str)> = parsed
            .iter()
            .filter_map(|p| classify_harness_process(&p.comm, &p.args).map(|h| (p.pid, h)))
            .collect();
        // Helpers (83240, 83242, 96724, 83767) and orca-provider-exec (13759) must be excluded.
        assert_eq!(
            classified,
            vec![
                (83234, "antigravity"),
                (83613, "antigravity"),
                (13760, "antigravity"),
            ]
        );
    }

    #[test]
    fn collision_disambiguation_uses_harness_suffix_then_short_id_and_syncs_state() {
        let mut sessions = vec![
            // Distinct workspaces: stay clean with zero prefix/suffix.
            DiscoveredSession {
                session_id: "local:antigravity:pid-101".into(),
                title: "emo · char".into(),
                harness: "antigravity".into(),
                model: String::new(),
                pid: Some(101),
                host_app: Some("Orca".into()),
                app_bundle_path: None,
                short_id: Some("aaaa".into()),
            },
            // Same workspace, different harnesses: disambiguate via concise harness suffix.
            DiscoveredSession {
                session_id: "local:antigravity:pid-201".into(),
                title: "emo · penguin".into(),
                harness: "antigravity".into(),
                model: String::new(),
                pid: Some(201),
                host_app: Some("Orca".into()),
                app_bundle_path: None,
                short_id: Some("bbbb".into()),
            },
            DiscoveredSession {
                session_id: "local:codex:pid-202".into(),
                title: "emo · penguin".into(),
                harness: "codex".into(),
                model: String::new(),
                pid: Some(202),
                host_app: Some("Orca".into()),
                app_bundle_path: None,
                short_id: None,
            },
            // Same workspace, SAME harness: disambiguate via concise short id.
            DiscoveredSession {
                session_id: "local:antigravity:pid-301".into(),
                title: "mgo · Bot".into(),
                harness: "antigravity".into(),
                model: String::new(),
                pid: Some(301),
                host_app: Some("Orca".into()),
                app_bundle_path: None,
                short_id: Some("7915".into()),
            },
            DiscoveredSession {
                session_id: "local:antigravity:pid-302".into(),
                title: "mgo · Bot".into(),
                harness: "antigravity".into(),
                model: String::new(),
                pid: Some(302),
                host_app: Some("Orca".into()),
                app_bundle_path: None,
                short_id: Some("a20e".into()),
            },
        ];

        disambiguate_discovered_sessions(&mut sessions);
        let titles: Vec<&str> = sessions.iter().map(|s| s.title.as_str()).collect();
        assert_eq!(
            titles,
            vec![
                "emo · char",
                "emo · penguin · Antigravity",
                "emo · penguin · Codex",
                "mgo · Bot #7915",
                "mgo · Bot #a20e",
            ]
        );
        let unique: HashSet<&str> = titles.iter().copied().collect();
        assert_eq!(unique.len(), titles.len());

        // Also verify HarnessState normalizes duplicate bridge titles & disambiguates collisions.
        let mut st = HarnessState::default();
        st.upsert_session(
            "s1".into(),
            Some("Antigravity · Antigravity".into()),
            Some("antigravity".into()),
            None,
            None,
            100,
        );
        st.upsert_session(
            "s2".into(),
            Some("Antigravity · Antigravity".into()),
            Some("antigravity".into()),
            None,
            None,
            200,
        );
        let convs = st.list_conversations(None);
        let contacts = st.list_contacts(None, None);
        assert_eq!(convs.len(), 2);
        assert_ne!(convs[0].title, convs[1].title);
        for c in &convs {
            assert!(
                !c.title
                    .to_ascii_lowercase()
                    .starts_with("antigravity · antigravity"),
                "duplicate prefix leaked: {}",
                c.title
            );
        }
        let conv_titles: HashSet<&str> = convs.iter().map(|c| c.title.as_str()).collect();
        let contact_titles: HashSet<&str> =
            contacts.iter().map(|c| c.display_name.as_str()).collect();
        assert_eq!(conv_titles, contact_titles);
    }
}
