//! Standard Bidirectional Harness-as-Channel Plugin (Channel Plugin Protocol v1).
//!
//! Bridges local AI Harness sessions (`codex`, `claude-code`, `gemini`, `antigravity`,
//! or any generic NDJSON bridge endpoint) onto the emo Universal Conversation Bus.
//!
//! Hard invariants:
//! - Strictly zero message bodies persisted to disk (bounded RAM ring only, wiped via `Zeroizing`).
//! - Loopback-only / local Unix-domain socket bridge connections; never listens publicly or connects off-host.
//! - Speaks frozen Channel Plugin Protocol v1 NDJSON over stdin/stdout.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::{self, BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use emo_proto::{
    Envelope, HostToPlugin, MessageKind, MessageView, PROTOCOL_VERSION, PluginActionSpec,
    PluginContact, PluginContactKind, PluginConversation, PluginConversationKind, PluginToHost,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

const MAX_HISTORY_PER_CONV: usize = 200;
const MAX_TOTAL_HISTORY: usize = 1000;
const BRIDGE_ACK_TIMEOUT: Duration = Duration::from_secs(5);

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
        self.contacts
            .entry(rec.session_id.clone())
            .and_modify(|c| {
                c.display_name = rec.title.clone();
                c.kind = contact_kind;
                c.handle = handle.clone();
            })
            .or_insert_with(|| PluginContact {
                contact_id: rec.session_id.clone(),
                display_name: rec.title.clone(),
                kind: contact_kind,
                handle,
            });

        rec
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
        "harness" => "AI Harness".into(),
        other => other.to_string(),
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

fn discover_bridge_endpoint(mode: HarnessMode) -> Result<Option<BridgeEndpoint>, String> {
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

    // Auto / Local mode: scan local discovery directories for live `*.sock` NDJSON bridges.
    #[cfg(unix)]
    {
        let dirs = discovery_dirs();
        for dir in dirs {
            if let Ok(entries) = std::fs::read_dir(&dir) {
                let mut socks: Vec<PathBuf> = entries
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("sock"))
                    .collect();
                socks.sort();
                if let Some(first) = socks.into_iter().next() {
                    return Ok(Some(BridgeEndpoint::Unix(first)));
                }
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
    if let Ok(home) = std::env::var("HOME")
        && !home.trim().is_empty()
    {
        dirs.push(PathBuf::from(home).join(".emo/harness-bridges"));
    }
    dirs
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
                st.upsert_session(
                    s.session_id,
                    s.title,
                    s.harness.or_else(|| harness.clone()),
                    s.model.or_else(|| model.clone()),
                    s.kind,
                    ts_now,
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
            st.upsert_session(session_id, title, harness, model, kind, ts_now);
        }
        BridgeToPlugin::ContactUpsert {
            contact_id,
            display_name,
            kind,
            handle,
        } => {
            let mut st = state.lock().expect("state lock poisoned");
            st.upsert_contact(PluginContact {
                contact_id,
                display_name,
                kind,
                handle,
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
            let title = params
                .get("title")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| format!("{} · {}", default_display_name(&harness), session_id));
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
            HostToPlugin::Connect { .. } => match discover_bridge_endpoint(mode) {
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
            },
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
        assert_eq!(manifest.actions.len(), 3);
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
}
