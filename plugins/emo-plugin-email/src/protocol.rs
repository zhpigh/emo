use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use emo_proto::{
    AuthChallengeKind, AuthFieldSpec, Envelope, HostToPlugin, MAX_FRAME_BYTES, MessageKind,
    MessageView, PROTOCOL_VERSION, PluginActionSpec, PluginContact, PluginContactKind,
    PluginConversation, PluginConversationKind, PluginToHost,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{Mutex, mpsc, watch};
use zeroize::Zeroizing;

use crate::config::{
    ENV_ADDRESS, ENV_CREDENTIAL, ENV_MODE, EmailConfig, EmailMode, ReconnectBudgetConfig,
};
use crate::contacts_avatar::ContactsAvatarCache;
use crate::discovery::{
    MailEndpoint, ProviderId, SecurityMode, discover_email_with_dns, is_valid_email_address,
};
use crate::imap::{
    archive_message, fetch_recent_mailbox, list_folders, mark_message_read, wait_idle_or_poll,
};
use crate::local_mail::{LocalMailAdapter, LocalMailKind, detect_local_mail, locate_mail_target};
use crate::mime::{
    ParsedEmail, format_rfc5322_message_multi, generate_message_id, parse_raw_email,
};
use crate::smtp::send_message_multi;

pub const PLUGIN_ID: &str = "email";
pub const CHANNEL_ID: &str = "email";
pub const DISPLAY_NAME: &str = "邮件";
const MAX_THREADS: usize = 2_048;
const SEEN_CAPACITY: usize = 4_096;

pub fn capabilities() -> Vec<String> {
    vec![
        "receive_text".to_owned(),
        "send_text".to_owned(),
        "auth_discover".to_owned(),
        "list_conversations".to_owned(),
        "list_contacts".to_owned(),
        "fetch_messages".to_owned(),
    ]
}

pub fn action_specs() -> Vec<PluginActionSpec> {
    vec![
        PluginActionSpec {
            name: "folder_list".to_owned(),
            description: "List IMAP mailbox folders on the personal email account".to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": {}
            }),
            requires_approval: false,
        },
        PluginActionSpec {
            name: "message_mark_read".to_owned(),
            description: "Mark an email message as read (\\Seen) via IMAP UID STORE".to_owned(),
            input_schema: json!({
                "type": "object",
                "required": ["uid"],
                "properties": {
                    "uid": { "type": "integer" },
                    "folder": { "type": "string" }
                }
            }),
            requires_approval: true,
        },
        PluginActionSpec {
            name: "message_archive".to_owned(),
            description:
                "Archive an email message to the Archive folder via IMAP UID COPY + EXPUNGE"
                    .to_owned(),
            input_schema: json!({
                "type": "object",
                "required": ["uid"],
                "properties": {
                    "uid": { "type": "integer" },
                    "folder": { "type": "string" },
                    "archive_folder": { "type": "string" }
                }
            }),
            requires_approval: true,
        },
        PluginActionSpec {
            name: "locate_target".to_owned(),
            description:
                "Bring Mail desktop forward and return screen coordinates for the Mail window"
                    .to_owned(),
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

pub fn hash_value(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    hex::encode(hasher.finalize())
}

pub fn hash_sender(address: &str) -> String {
    format!("sha256:{}", hash_value(&address.to_ascii_lowercase()))
}

pub fn derive_thread_id(parsed: &ParsedEmail) -> String {
    let root = parsed
        .references
        .first()
        .or(parsed.in_reply_to.as_ref())
        .map(String::as_str)
        .unwrap_or(&parsed.message_id);
    format!("thread:{}", &hash_value(root)[..24])
}

pub fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[derive(Clone)]
struct ThreadContext {
    reply_address: Zeroizing<String>,
    participants: Vec<Zeroizing<String>>,
    subject: Zeroizing<String>,
    last_message_id: String,
    references: Vec<String>,
    unread_count: u32,
    last_activity_ms: i64,
}

/// Memory-only bounded thread index (zero disk persistence).
struct ThreadIndex {
    entries: HashMap<String, ThreadContext>,
    order: VecDeque<String>,
    correspondents: HashMap<String, Option<String>>,
    avatar_cache: ContactsAvatarCache,
}

impl ThreadIndex {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            correspondents: HashMap::new(),
            avatar_cache: ContactsAvatarCache::default(),
        }
    }

    fn record(&mut self, thread_id: &str, parsed: &ParsedEmail, is_seen: bool, self_addr: &str) {
        let mut refs = parsed.references.clone();
        if let Some(in_reply) = &parsed.in_reply_to
            && !refs.iter().any(|r| r == in_reply)
        {
            refs.push(in_reply.clone());
        }
        if !refs.iter().any(|r| r == &parsed.message_id) {
            refs.push(parsed.message_id.clone());
        }

        let mut participants = vec![parsed.from.clone()];
        for addr in parsed.to.iter().chain(parsed.cc.iter()) {
            if !participants.iter().any(|p| p.as_str() == addr.as_str()) {
                participants.push(addr.clone());
            }
        }
        for addr in &participants {
            if !addr.as_str().eq_ignore_ascii_case(self_addr)
                && (self.correspondents.len() < MAX_THREADS
                    || self.correspondents.contains_key(addr.as_str()))
            {
                let name_hint = if addr.as_str() == parsed.from.as_str() {
                    parsed.from_name.clone()
                } else {
                    None
                };
                let entry = self
                    .correspondents
                    .entry(addr.as_str().to_owned())
                    .or_insert(None);
                if name_hint.is_some() {
                    *entry = name_hint;
                }
            }
        }

        let prev_unread = self
            .entries
            .get(thread_id)
            .map(|c| c.unread_count)
            .unwrap_or(0);
        let unread_count = if is_seen {
            prev_unread
        } else {
            prev_unread.saturating_add(1)
        };

        let ctx = ThreadContext {
            reply_address: parsed.from.clone(),
            participants,
            subject: parsed.subject.clone(),
            last_message_id: parsed.message_id.clone(),
            references: refs,
            unread_count,
            last_activity_ms: now_unix_ms(),
        };
        if self.entries.insert(thread_id.to_owned(), ctx).is_none() {
            self.order.push_back(thread_id.to_owned());
        }
        if self.order.len() > MAX_THREADS
            && let Some(old) = self.order.pop_front()
        {
            self.entries.remove(&old);
        }
    }

    fn get(&self, thread_id: &str) -> Option<ThreadContext> {
        self.entries.get(thread_id).cloned()
    }

    fn conversations(&mut self, limit: Option<usize>) -> Vec<PluginConversation> {
        let max = limit.unwrap_or(50).min(200);
        let ids: Vec<String> = self.order.iter().rev().take(max).cloned().collect();
        ids.into_iter()
            .filter_map(|id| {
                let ctx = self.entries.get(&id)?.clone();
                let title = if ctx.subject.trim().is_empty() {
                    self.correspondents
                        .get(ctx.reply_address.as_str())
                        .and_then(|n| n.clone())
                        .unwrap_or_else(|| ctx.reply_address.as_str().to_owned())
                } else {
                    ctx.subject.as_str().to_owned()
                };
                let kind = if ctx.participants.len() > 2 {
                    PluginConversationKind::Group
                } else {
                    PluginConversationKind::Direct
                };
                let avatar = self.avatar_cache.lookup(ctx.reply_address.as_str(), false);
                Some(PluginConversation {
                    conversation_id: id,
                    title,
                    kind,
                    unread_count: ctx.unread_count,
                    last_activity_ms: Some(ctx.last_activity_ms),
                    avatar,
                    owner_name: None,
                    owner_avatar: None,
                })
            })
            .collect()
    }

    fn contacts(&mut self, query: Option<&str>, limit: Option<usize>) -> Vec<PluginContact> {
        let max = limit.unwrap_or(100).min(500);
        let needle = query.map(|q| q.trim().to_ascii_lowercase());
        let mut pairs: Vec<(String, Option<String>)> = self
            .correspondents
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        pairs.sort_by(|a, b| a.0.cmp(&b.0));
        pairs
            .into_iter()
            .filter(|(addr, name)| match &needle {
                Some(q) if !q.is_empty() => {
                    addr.to_ascii_lowercase().contains(q)
                        || name
                            .as_deref()
                            .is_some_and(|n| n.to_ascii_lowercase().contains(q))
                }
                _ => true,
            })
            .take(max)
            .map(|(addr, name)| {
                let display = name
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| addr.split('@').next().unwrap_or(&addr).to_owned());
                let avatar = self.avatar_cache.lookup(&addr, false);
                PluginContact {
                    contact_id: format!("mailto:{addr}"),
                    display_name: display,
                    kind: PluginContactKind::Friend,
                    handle: Some(addr),
                    avatar,
                }
            })
            .collect()
    }
}

struct SeenKeys {
    keys: HashSet<(Option<u32>, u32)>,
    order: VecDeque<(Option<u32>, u32)>,
}

impl SeenKeys {
    fn new() -> Self {
        Self {
            keys: HashSet::new(),
            order: VecDeque::new(),
        }
    }

    fn insert(&mut self, key: (Option<u32>, u32)) -> bool {
        if !self.keys.insert(key) {
            return true;
        }
        self.order.push_back(key);
        if self.order.len() > SEEN_CAPACITY
            && let Some(old) = self.order.pop_front()
        {
            self.keys.remove(&old);
        }
        false
    }
}

/// Bounded reconnect budget with exponential backoff.
#[derive(Debug, Clone)]
pub struct ReconnectBudget {
    config: ReconnectBudgetConfig,
    consecutive_failures: u32,
}

impl ReconnectBudget {
    pub fn new(config: ReconnectBudgetConfig) -> Self {
        Self {
            config,
            consecutive_failures: 0,
        }
    }

    pub fn record_success(&mut self) {
        self.consecutive_failures = 0;
    }

    pub fn record_failure(&mut self) -> Option<Duration> {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        if self.consecutive_failures >= self.config.max_attempts {
            return None;
        }
        let exp = 1u32
            .checked_shl(self.consecutive_failures.saturating_sub(1).min(16))
            .unwrap_or(u32::MAX);
        Some(
            self.config
                .initial_backoff
                .saturating_mul(exp)
                .min(self.config.max_backoff),
        )
    }
}

struct SharedState {
    connected: AtomicBool,
    detail: Mutex<String>,
    config: Mutex<Option<EmailConfig>>,
    local_mail: Mutex<Option<Arc<LocalMailAdapter>>>,
    threads: Mutex<ThreadIndex>,
    out_seq: AtomicU64,
    stop_tx: Mutex<Option<watch::Sender<bool>>>,
    poll_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl SharedState {
    fn new() -> Self {
        Self {
            connected: AtomicBool::new(false),
            detail: Mutex::new("disconnected".to_owned()),
            config: Mutex::new(None),
            local_mail: Mutex::new(None),
            threads: Mutex::new(ThreadIndex::new()),
            out_seq: AtomicU64::new(0),
            stop_tx: Mutex::new(None),
            poll_task: Mutex::new(None),
        }
    }
}

async fn emit_frame(tx: &mpsc::Sender<PluginToHost>, frame: PluginToHost) {
    let _ = tx.send(frame).await;
}

async fn run_poll_loop(
    config: EmailConfig,
    out_tx: mpsc::Sender<PluginToHost>,
    state: Arc<SharedState>,
    mut stop: watch::Receiver<bool>,
) {
    let mut last_seen_uid: Option<u32> = None;
    let mut seen = SeenKeys::new();
    let mut budget = ReconnectBudget::new(config.reconnect());
    let mut was_connected = false;

    loop {
        if *stop.borrow() {
            break;
        }

        let poll_res = {
            let res = wait_idle_or_poll(&config, last_seen_uid, &mut stop).await;
            if *stop.borrow() { None } else { Some(res) }
        };
        let Some(poll_res) = poll_res else {
            break;
        };

        match poll_res {
            Ok(outcome) => {
                budget.record_success();
                if !was_connected {
                    was_connected = true;
                    state.connected.store(true, Ordering::SeqCst);
                    let detail = format!("connected ({})", config.provider());
                    *state.detail.lock().await = detail.clone();
                    emit_frame(
                        &out_tx,
                        PluginToHost::Status {
                            request_id: None,
                            connected: true,
                            detail: Some(detail),
                        },
                    )
                    .await;
                }

                for fetched in outcome.messages {
                    if seen.insert((outcome.uidvalidity, fetched.uid)) {
                        continue;
                    }
                    let fallback_id = format!("imap-uid-{}", fetched.uid);
                    if let Some(parsed) = parse_raw_email(&fetched.raw_rfc5322, &fallback_id) {
                        let thread_id = derive_thread_id(&parsed);
                        state.threads.lock().await.record(
                            &thread_id,
                            &parsed,
                            fetched.is_seen,
                            config.address(),
                        );
                        let envelope = Envelope {
                            source: CHANNEL_ID.to_owned(),
                            conversation_id: thread_id,
                            message_id: parsed.message_id.clone(),
                            timestamp_ms: now_unix_ms(),
                            sender_hash: hash_sender(parsed.from.as_str()),
                            kind: MessageKind::Text,
                            size: parsed.text.len(),
                            reply_to: parsed.in_reply_to.clone(),
                            mentions: Vec::new(),
                        };
                        if envelope.validate().is_ok() {
                            let text = parsed.text.as_str().to_owned();
                            let sent = tokio::select! {
                                _ = stop.changed() => {
                                    state.connected.store(false, Ordering::SeqCst);
                                    return;
                                }
                                res = out_tx.send(PluginToHost::Inbound { envelope, text }) => res,
                            };
                            if sent.is_err() {
                                state.connected.store(false, Ordering::SeqCst);
                                return;
                            }
                        }
                    }
                }
                if outcome.highest_uid > 0 {
                    last_seen_uid = Some(outcome.highest_uid);
                }

                if !outcome.supports_idle {
                    tokio::select! {
                        _ = stop.changed() => break,
                        _ = tokio::time::sleep(config.poll_interval()) => {}
                    }
                }
            }
            Err(err) => {
                was_connected = false;
                state.connected.store(false, Ordering::SeqCst);
                match budget.record_failure() {
                    Some(delay) => {
                        let detail = format!("reconnecting: {err}");
                        *state.detail.lock().await = detail.clone();
                        emit_frame(
                            &out_tx,
                            PluginToHost::Status {
                                request_id: None,
                                connected: false,
                                detail: Some(detail),
                            },
                        )
                        .await;
                        tokio::select! {
                            _ = stop.changed() => break,
                            _ = tokio::time::sleep(delay) => {}
                        }
                    }
                    None => {
                        let detail = "reconnect_budget_exhausted".to_owned();
                        *state.detail.lock().await = detail.clone();
                        emit_frame(
                            &out_tx,
                            PluginToHost::Status {
                                request_id: None,
                                connected: false,
                                detail: Some(detail),
                            },
                        )
                        .await;
                        break;
                    }
                }
            }
        }
    }

    state.connected.store(false, Ordering::SeqCst);
}

pub async fn run_protocol<R, W>(reader: R, mut writer: W) -> std::io::Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (out_tx, mut out_rx) = mpsc::channel::<PluginToHost>(256);
    let writer_task = tokio::spawn(async move {
        while let Some(frame) = out_rx.recv().await {
            let Ok(mut line) = serde_json::to_vec(&frame) else {
                continue;
            };
            if line.len() + 1 > MAX_FRAME_BYTES {
                continue;
            }
            line.push(b'\n');
            if writer.write_all(&line).await.is_err() || writer.flush().await.is_err() {
                break;
            }
        }
    });

    let state = Arc::new(SharedState::new());
    let mut auth_draft: BTreeMap<String, String> = BTreeMap::new();
    let mut lines = BufReader::new(reader);
    let mut buf = Vec::new();

    loop {
        buf.clear();
        let n = match read_bounded_line(&mut lines, &mut buf, MAX_FRAME_BYTES).await {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        if n == 0 || buf.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let frame: HostToPlugin = match serde_json::from_slice(&buf) {
            Ok(f) => f,
            Err(_) => continue,
        };

        match frame {
            HostToPlugin::Hello {
                protocol_version, ..
            } => {
                if protocol_version != PROTOCOL_VERSION {
                    emit_frame(&out_tx, PluginToHost::Shutdown { ok: false }).await;
                    break;
                }
                emit_frame(
                    &out_tx,
                    PluginToHost::Hello {
                        protocol_version: PROTOCOL_VERSION,
                        plugin_id: PLUGIN_ID.to_owned(),
                        channel_id: CHANNEL_ID.to_owned(),
                        display_name: DISPLAY_NAME.to_owned(),
                        capabilities: capabilities(),
                        actions: action_specs(),
                    },
                )
                .await;
            }
            HostToPlugin::Connect { config, .. } => {
                stop_poll_task(&state).await;
                *state.local_mail.lock().await = None;
                *state.config.lock().await = None;

                let mode_raw = config
                    .get("mode")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .or_else(|| std::env::var(ENV_MODE).ok())
                    .unwrap_or_default();
                let mode = match EmailMode::parse(&mode_raw) {
                    Ok(m) => m,
                    Err(err) => {
                        state.connected.store(false, Ordering::SeqCst);
                        *state.detail.lock().await = err.clone();
                        emit_frame(
                            &out_tx,
                            PluginToHost::Status {
                                request_id: None,
                                connected: false,
                                detail: Some(err),
                            },
                        )
                        .await;
                        continue;
                    }
                };

                let has_imap_creds = std::env::var(ENV_ADDRESS)
                    .ok()
                    .is_some_and(|v| !v.trim().is_empty())
                    && std::env::var(ENV_CREDENTIAL)
                        .ok()
                        .is_some_and(|v| !v.trim().is_empty());
                let prefer_local = match mode {
                    EmailMode::LocalMail | EmailMode::LarkMail | EmailMode::Outlook => true,
                    EmailMode::ImapSmtp => false,
                    EmailMode::Auto => !has_imap_creds,
                };

                if prefer_local {
                    let probe_override = parse_local_mail_override(&config);
                    let detected = if let Some(over) = probe_override {
                        detect_local_mail(Some(over)).await
                    } else {
                        match mode {
                            EmailMode::LocalMail => {
                                detect_local_mail(Some(Some(LocalMailKind::AppleMail))).await
                            }
                            EmailMode::LarkMail => {
                                detect_local_mail(Some(Some(LocalMailKind::LarkCliMail))).await
                            }
                            EmailMode::Outlook => {
                                detect_local_mail(Some(Some(LocalMailKind::MicrosoftOutlook))).await
                            }
                            _ => detect_local_mail(None).await,
                        }
                    };
                    if let Some(kind) = detected.kind {
                        let offline_mock = probe_override.is_some();
                        let adapter = Arc::new(LocalMailAdapter::new_with_options(
                            kind,
                            offline_mock,
                            detected.accounts,
                        ));
                        *state.local_mail.lock().await = Some(Arc::clone(&adapter));
                        if !offline_mock {
                            let warm_adapter = Arc::clone(&adapter);
                            tokio::spawn(async move {
                                let _ = warm_adapter.list_conversations(Some(20)).await;
                            });
                        }
                        state.connected.store(true, Ordering::SeqCst);
                        let detail = format!("connected ({})", kind.display_name());
                        *state.detail.lock().await = detail.clone();
                        emit_frame(
                            &out_tx,
                            PluginToHost::Status {
                                request_id: None,
                                connected: true,
                                detail: Some(detail),
                            },
                        )
                        .await;
                        continue;
                    }
                }

                match EmailConfig::from_env_and_connect_config(&config) {
                    Ok(cfg) => {
                        *state.config.lock().await = Some(cfg.clone());
                        let (stop_tx, stop_rx) = watch::channel(false);
                        *state.stop_tx.lock().await = Some(stop_tx);
                        let task = tokio::spawn(run_poll_loop(
                            cfg,
                            out_tx.clone(),
                            Arc::clone(&state),
                            stop_rx,
                        ));
                        *state.poll_task.lock().await = Some(task);
                    }
                    Err(err) => {
                        state.connected.store(false, Ordering::SeqCst);
                        *state.detail.lock().await = err.clone();
                        emit_frame(
                            &out_tx,
                            PluginToHost::Status {
                                request_id: None,
                                connected: false,
                                detail: Some(err),
                            },
                        )
                        .await;
                    }
                }
            }
            HostToPlugin::Send {
                request_id,
                conversation_id,
                text,
                reply_to,
            } => {
                let state = Arc::clone(&state);
                let out_tx = out_tx.clone();
                tokio::spawn(async move {
                    let result =
                        handle_send(&state, &conversation_id, &text, reply_to.as_deref()).await;
                    let frame = match result {
                        Ok((msg_id, ts)) => PluginToHost::SendResult {
                            request_id,
                            ok: true,
                            message_id: Some(msg_id),
                            timestamp_ms: Some(ts),
                            error: None,
                        },
                        Err(err) => PluginToHost::SendResult {
                            request_id,
                            ok: false,
                            message_id: None,
                            timestamp_ms: None,
                            error: Some(err),
                        },
                    };
                    emit_frame(&out_tx, frame).await;
                });
            }
            HostToPlugin::Status { request_id } => {
                let connected = state.connected.load(Ordering::SeqCst);
                let detail = state.detail.lock().await.clone();
                emit_frame(
                    &out_tx,
                    PluginToHost::Status {
                        request_id: Some(request_id),
                        connected,
                        detail: Some(detail),
                    },
                )
                .await;
            }
            HostToPlugin::Shutdown { .. } => {
                stop_poll_task(&state).await;
                emit_frame(&out_tx, PluginToHost::Shutdown { ok: true }).await;
                break;
            }
            HostToPlugin::AuthStart { request_id, params } => {
                auth_draft.clear();
                let reply = handle_email_auth(request_id, &params, &mut auth_draft, true).await;
                emit_frame(&out_tx, reply).await;
            }
            HostToPlugin::AuthPoll {
                request_id,
                session_id: _,
                params,
            } => {
                let reply = handle_email_auth(request_id, &params, &mut auth_draft, false).await;
                emit_frame(&out_tx, reply).await;
            }
            HostToPlugin::ListConversations { request_id, limit } => {
                let state = Arc::clone(&state);
                let out_tx = out_tx.clone();
                tokio::spawn(async move {
                    let frame = match handle_list_conversations(&state, limit).await {
                        Ok(conversations) => PluginToHost::Conversations {
                            request_id,
                            conversations,
                            error: None,
                        },
                        Err(err) => PluginToHost::Conversations {
                            request_id,
                            conversations: Vec::new(),
                            error: Some(err),
                        },
                    };
                    emit_frame(&out_tx, frame).await;
                });
            }
            HostToPlugin::ListContacts {
                request_id,
                query,
                limit,
            } => {
                let state = Arc::clone(&state);
                let out_tx = out_tx.clone();
                tokio::spawn(async move {
                    let frame = match handle_list_contacts(&state, query.as_deref(), limit).await {
                        Ok(contacts) => PluginToHost::Contacts {
                            request_id,
                            contacts,
                            error: None,
                        },
                        Err(err) => PluginToHost::Contacts {
                            request_id,
                            contacts: Vec::new(),
                            error: Some(err),
                        },
                    };
                    emit_frame(&out_tx, frame).await;
                });
            }
            HostToPlugin::FetchMessages {
                request_id,
                conversation_id,
                limit,
            } => {
                let state = Arc::clone(&state);
                let out_tx = out_tx.clone();
                tokio::spawn(async move {
                    let frame = match handle_fetch_messages(&state, &conversation_id, limit).await {
                        Ok(messages) => PluginToHost::Messages {
                            request_id,
                            conversation_id,
                            messages,
                            error: None,
                        },
                        Err(err) => PluginToHost::Messages {
                            request_id,
                            conversation_id,
                            messages: Vec::new(),
                            error: Some(err),
                        },
                    };
                    emit_frame(&out_tx, frame).await;
                });
            }
            HostToPlugin::InvokeAction {
                request_id,
                action,
                params,
            } => {
                let state = Arc::clone(&state);
                let out_tx = out_tx.clone();
                tokio::spawn(async move {
                    let frame = match handle_invoke_action(&state, &action, &params).await {
                        Ok(data) => PluginToHost::ActionResult {
                            request_id,
                            ok: true,
                            data: Some(data),
                            error: None,
                        },
                        Err(err) => PluginToHost::ActionResult {
                            request_id,
                            ok: false,
                            data: None,
                            error: Some(err),
                        },
                    };
                    emit_frame(&out_tx, frame).await;
                });
            }
        }
    }

    stop_poll_task(&state).await;
    drop(out_tx);
    let _ = writer_task.await;
    Ok(())
}

fn security_mode_str(mode: SecurityMode) -> &'static str {
    match mode {
        SecurityMode::ImplicitTls => "implicit_tls",
        SecurityMode::StartTls => "starttls",
    }
}

fn parse_local_mail_override(params: &Value) -> Option<Option<LocalMailKind>> {
    if let Some(raw) = params.get("local_mail_detected") {
        if raw.is_null() || raw == &Value::Bool(false) {
            return Some(None);
        }
        if let Some(s) = raw.as_str() {
            return Some(match s {
                "apple_mail" | "local_mail" | "mail_app" => Some(LocalMailKind::AppleMail),
                "lark_mail" | "lark_cli" => Some(LocalMailKind::LarkCliMail),
                "outlook" => Some(LocalMailKind::MicrosoftOutlook),
                _ => None,
            });
        }
    }
    None
}

async fn handle_email_auth(
    request_id: String,
    params: &Value,
    draft: &mut BTreeMap<String, String>,
    allow_local_autodetect: bool,
) -> PluginToHost {
    if let Some(obj) = params.as_object() {
        for (k, v) in obj {
            let val_str = match v {
                Value::String(s) => s.trim().to_string(),
                Value::Number(n) => n.to_string(),
                _ => continue,
            };
            if !val_str.is_empty() {
                draft.insert(k.clone(), val_str);
            }
        }
    }

    let address = draft
        .get("address")
        .or_else(|| draft.get("EMO_EMAIL_ADDRESS"))
        .cloned();
    let explicit_imap = draft
        .get("mode")
        .or_else(|| draft.get(ENV_MODE))
        .is_some_and(|m| m.eq_ignore_ascii_case("imap_smtp") || m.eq_ignore_ascii_case("imap"));

    // Priority 1: Zero-perception local mail reuse (Mail.app / lark-cli mail / Outlook)
    // when no email address or explicit imap_smtp mode was provided.
    if allow_local_autodetect && address.is_none() && !explicit_imap {
        let probe_override = parse_local_mail_override(params);
        let det = detect_local_mail(probe_override).await;
        if let Some(kind) = det.kind {
            let mut secrets = BTreeMap::new();
            secrets.insert(ENV_MODE.to_owned(), kind.as_str().to_owned());
            return PluginToHost::AuthComplete {
                request_id,
                secrets,
                detail: Some(format!(
                    "Auto-detected {} — zero re-login required",
                    kind.display_name()
                )),
            };
        }
    }

    let Some(address) = address else {
        return PluginToHost::AuthChallenge {
            request_id,
            session_id: "email_discover_1".into(),
            kind: AuthChallengeKind::Fields,
            status: Some("needs_input".into()),
            qr_url: None,
            oauth_url: None,
            fields: vec![
                AuthFieldSpec {
                    key: "address".into(),
                    label: "Email Address".into(),
                    secret: false,
                    required: true,
                    default_value: None,
                    placeholder: Some("you@gmail.com".into()),
                },
                AuthFieldSpec {
                    key: "credential".into(),
                    label: "App Password / Authorization Code".into(),
                    secret: true,
                    required: true,
                    default_value: None,
                    placeholder: None,
                },
            ],
            detail: Some(
                "Enter your email address and app password (IMAP/SMTP endpoints auto-discovered for 13 providers)".into(),
            ),
        };
    };

    let explicit_provider = match draft
        .get("provider")
        .or_else(|| draft.get("EMO_EMAIL_PROVIDER"))
    {
        Some(raw) => match ProviderId::from_name(raw) {
            Some(p) => Some(p),
            None => {
                return PluginToHost::AuthError {
                    request_id,
                    error: format!("unknown email provider `{raw}`"),
                    retryable: true,
                };
            }
        },
        None => None,
    };

    let enable_dns = params
        .get("enable_dns")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let discovery = match discover_email_with_dns(&address, explicit_provider, enable_dns).await {
        Ok(d) => d,
        Err(err) => {
            return PluginToHost::AuthError {
                request_id,
                error: err,
                retryable: true,
            };
        }
    };

    let imap_host = draft
        .get("imap_host")
        .or_else(|| draft.get("EMO_EMAIL_IMAP_HOST"))
        .cloned()
        .or_else(|| discovery.profile.imap.as_ref().map(|e| e.host.clone()));
    let imap_port = draft
        .get("imap_port")
        .or_else(|| draft.get("EMO_EMAIL_IMAP_PORT"))
        .and_then(|s| s.parse::<u16>().ok())
        .or_else(|| discovery.profile.imap.as_ref().map(|e| e.port));
    let imap_security = match draft
        .get("imap_security")
        .or_else(|| draft.get("EMO_EMAIL_IMAP_SECURITY"))
    {
        Some(s) => match SecurityMode::parse(s) {
            Ok(m) => Some(m),
            Err(err) => {
                return PluginToHost::AuthError {
                    request_id,
                    error: err,
                    retryable: true,
                };
            }
        },
        None => discovery.profile.imap.as_ref().map(|e| e.security),
    };

    let smtp_host = draft
        .get("smtp_host")
        .or_else(|| draft.get("EMO_EMAIL_SMTP_HOST"))
        .cloned()
        .or_else(|| discovery.profile.smtp.as_ref().map(|e| e.host.clone()));
    let smtp_port = draft
        .get("smtp_port")
        .or_else(|| draft.get("EMO_EMAIL_SMTP_PORT"))
        .and_then(|s| s.parse::<u16>().ok())
        .or_else(|| discovery.profile.smtp.as_ref().map(|e| e.port));
    let smtp_security = match draft
        .get("smtp_security")
        .or_else(|| draft.get("EMO_EMAIL_SMTP_SECURITY"))
    {
        Some(s) => match SecurityMode::parse(s) {
            Ok(m) => Some(m),
            Err(err) => {
                return PluginToHost::AuthError {
                    request_id,
                    error: err,
                    retryable: true,
                };
            }
        },
        None => discovery.profile.smtp.as_ref().map(|e| e.security),
    };

    let credential = draft
        .get("credential")
        .or_else(|| draft.get("EMO_EMAIL_CREDENTIAL"))
        .cloned();

    let mut missing_fields = Vec::new();
    if imap_host.is_none() {
        missing_fields.push(AuthFieldSpec {
            key: "imap_host".into(),
            label: "IMAP Host".into(),
            secret: false,
            required: true,
            default_value: None,
            placeholder: Some("imap.example.com".into()),
        });
        missing_fields.push(AuthFieldSpec {
            key: "imap_port".into(),
            label: "IMAP Port".into(),
            secret: false,
            required: false,
            default_value: Some("993".into()),
            placeholder: Some("993".into()),
        });
        missing_fields.push(AuthFieldSpec {
            key: "imap_security".into(),
            label: "IMAP Security (implicit_tls / starttls)".into(),
            secret: false,
            required: false,
            default_value: Some("implicit_tls".into()),
            placeholder: Some("implicit_tls".into()),
        });
    }
    if smtp_host.is_none() {
        missing_fields.push(AuthFieldSpec {
            key: "smtp_host".into(),
            label: "SMTP Host".into(),
            secret: false,
            required: true,
            default_value: None,
            placeholder: Some("smtp.example.com".into()),
        });
        missing_fields.push(AuthFieldSpec {
            key: "smtp_port".into(),
            label: "SMTP Port".into(),
            secret: false,
            required: false,
            default_value: Some("465".into()),
            placeholder: Some("465".into()),
        });
        missing_fields.push(AuthFieldSpec {
            key: "smtp_security".into(),
            label: "SMTP Security (implicit_tls / starttls)".into(),
            secret: false,
            required: false,
            default_value: Some("implicit_tls".into()),
            placeholder: Some("implicit_tls".into()),
        });
    }
    if credential.is_none() {
        missing_fields.push(AuthFieldSpec {
            key: "credential".into(),
            label: "App Password / Authorization Code".into(),
            secret: true,
            required: true,
            default_value: None,
            placeholder: None,
        });
    }

    if !missing_fields.is_empty() {
        let detail = if let (Some(ih), Some(sh)) = (&imap_host, &smtp_host) {
            format!(
                "Discovered {} ({}) → IMAP {}:{}, SMTP {}:{}",
                discovery.profile.display_name,
                discovery.masked_address,
                ih,
                imap_port.unwrap_or(993),
                sh,
                smtp_port.unwrap_or(465),
            )
        } else {
            format!(
                "Custom domain `{}` ({}) — please enter IMAP/SMTP server settings",
                discovery.domain, discovery.masked_address
            )
        };
        return PluginToHost::AuthChallenge {
            request_id,
            session_id: "email_discover_1".into(),
            kind: AuthChallengeKind::Fields,
            status: Some("needs_input".into()),
            qr_url: None,
            oauth_url: None,
            fields: missing_fields,
            detail: Some(detail),
        };
    }

    let imap_ep = MailEndpoint {
        host: imap_host.unwrap(),
        port: imap_port.unwrap_or(993),
        security: imap_security.unwrap_or(SecurityMode::ImplicitTls),
    };
    let smtp_ep = MailEndpoint {
        host: smtp_host.unwrap(),
        port: smtp_port.unwrap_or(465),
        security: smtp_security.unwrap_or(SecurityMode::ImplicitTls),
    };
    if let Err(err) = imap_ep.validate().and_then(|()| smtp_ep.validate()) {
        return PluginToHost::AuthError {
            request_id,
            error: err,
            retryable: true,
        };
    }

    let mut secrets = BTreeMap::new();
    secrets.insert("EMO_EMAIL_ADDRESS".into(), address);
    secrets.insert("EMO_EMAIL_CREDENTIAL".into(), credential.unwrap());
    secrets.insert(
        "EMO_EMAIL_PROVIDER".into(),
        discovery.provider.as_str().into(),
    );
    secrets.insert("EMO_EMAIL_IMAP_HOST".into(), imap_ep.host.clone());
    secrets.insert("EMO_EMAIL_IMAP_PORT".into(), imap_ep.port.to_string());
    secrets.insert(
        "EMO_EMAIL_IMAP_SECURITY".into(),
        security_mode_str(imap_ep.security).into(),
    );
    secrets.insert("EMO_EMAIL_SMTP_HOST".into(), smtp_ep.host.clone());
    secrets.insert("EMO_EMAIL_SMTP_PORT".into(), smtp_ep.port.to_string());
    secrets.insert(
        "EMO_EMAIL_SMTP_SECURITY".into(),
        security_mode_str(smtp_ep.security).into(),
    );
    if let Some(auth_mode) = draft
        .get("auth_mode")
        .or_else(|| draft.get("EMO_EMAIL_AUTH_MODE"))
    {
        secrets.insert("EMO_EMAIL_AUTH_MODE".into(), auth_mode.clone());
    }
    if let Some(folder) = draft
        .get("folder")
        .or_else(|| draft.get("EMO_EMAIL_FOLDER"))
    {
        secrets.insert("EMO_EMAIL_FOLDER".into(), folder.clone());
    }

    draft.clear();
    PluginToHost::AuthComplete {
        request_id,
        secrets,
        detail: Some(format!(
            "Configured {} ({}) → IMAP {}:{}, SMTP {}:{}",
            discovery.profile.display_name,
            discovery.masked_address,
            imap_ep.host,
            imap_ep.port,
            smtp_ep.host,
            smtp_ep.port,
        )),
    }
}

async fn stop_poll_task(state: &SharedState) {
    if let Some(stop_tx) = state.stop_tx.lock().await.take() {
        let _ = stop_tx.send(true);
    }
    if let Some(mut handle) = state.poll_task.lock().await.take()
        && tokio::time::timeout(Duration::from_millis(400), &mut handle)
            .await
            .is_err()
    {
        handle.abort();
        let _ = handle.await;
    }
    state.connected.store(false, Ordering::SeqCst);
}

async fn hydrate_recent_if_needed(
    state: &SharedState,
    config: &EmailConfig,
    limit: usize,
) -> Result<(), String> {
    let fetched = fetch_recent_mailbox(config, limit).await?;
    let mut threads = state.threads.lock().await;
    for msg in fetched {
        let fallback_id = format!("imap-uid-{}", msg.uid);
        if let Some(parsed) = parse_raw_email(&msg.raw_rfc5322, &fallback_id) {
            let thread_id = derive_thread_id(&parsed);
            threads.record(&thread_id, &parsed, msg.is_seen, config.address());
        }
    }
    Ok(())
}

async fn handle_list_conversations(
    state: &SharedState,
    limit: Option<usize>,
) -> Result<Vec<PluginConversation>, String> {
    if let Some(local) = state.local_mail.lock().await.clone() {
        return Ok(local.list_conversations(limit).await);
    }
    let config = state
        .config
        .lock()
        .await
        .clone()
        .ok_or_else(|| "email plugin is not connected".to_owned())?;
    let existing = state.threads.lock().await.conversations(limit);
    if !existing.is_empty() {
        return Ok(existing);
    }
    let _ = hydrate_recent_if_needed(state, &config, limit.unwrap_or(20)).await;
    Ok(state.threads.lock().await.conversations(limit))
}

async fn handle_list_contacts(
    state: &SharedState,
    query: Option<&str>,
    limit: Option<usize>,
) -> Result<Vec<PluginContact>, String> {
    if let Some(local) = state.local_mail.lock().await.clone() {
        return Ok(local.list_contacts(query, limit).await);
    }
    let config = state
        .config
        .lock()
        .await
        .clone()
        .ok_or_else(|| "email plugin is not connected".to_owned())?;
    let existing = state.threads.lock().await.contacts(query, limit);
    if !existing.is_empty() {
        return Ok(existing);
    }
    let _ = hydrate_recent_if_needed(state, &config, 32).await;
    Ok(state.threads.lock().await.contacts(query, limit))
}

async fn handle_fetch_messages(
    state: &SharedState,
    conversation_id: &str,
    limit: Option<usize>,
) -> Result<Vec<MessageView>, String> {
    if let Some(local) = state.local_mail.lock().await.clone() {
        return Ok(local.fetch_messages(conversation_id, limit).await);
    }
    let config = state
        .config
        .lock()
        .await
        .clone()
        .ok_or_else(|| "email plugin is not connected".to_owned())?;
    let max = limit.unwrap_or(20).min(32);
    let fetched = fetch_recent_mailbox(&config, 32).await?;
    let filter_addr = conversation_id
        .strip_prefix("mailto:")
        .map(|s| s.trim().to_ascii_lowercase());
    let mut out = Vec::new();
    let mut seq = 1u64;

    for msg in fetched {
        let fallback_id = format!("imap-uid-{}", msg.uid);
        let Some(parsed) = parse_raw_email(&msg.raw_rfc5322, &fallback_id) else {
            continue;
        };
        let thread_id = derive_thread_id(&parsed);
        state
            .threads
            .lock()
            .await
            .record(&thread_id, &parsed, msg.is_seen, config.address());

        let matches = if conversation_id.starts_with("thread:") {
            thread_id == conversation_id
        } else if let Some(ref addr) = filter_addr {
            parsed.from.as_str().eq_ignore_ascii_case(addr)
                || parsed
                    .to
                    .iter()
                    .any(|t| t.as_str().eq_ignore_ascii_case(addr))
        } else {
            conversation_id.eq_ignore_ascii_case(config.folder())
                || conversation_id == "folder:INBOX"
        };
        if !matches {
            continue;
        }
        let envelope = Envelope {
            source: CHANNEL_ID.to_owned(),
            conversation_id: thread_id,
            message_id: parsed.message_id.clone(),
            timestamp_ms: now_unix_ms(),
            sender_hash: hash_sender(parsed.from.as_str()),
            kind: MessageKind::Text,
            size: parsed.text.len(),
            reply_to: parsed.in_reply_to.clone(),
            mentions: Vec::new(),
        };
        if envelope.validate().is_ok() {
            out.push(MessageView {
                seq,
                envelope,
                text: Some(parsed.text.as_str().to_owned()),
            });
            seq += 1;
            if out.len() >= max {
                break;
            }
        }
    }
    Ok(out)
}

async fn handle_invoke_action(
    state: &SharedState,
    raw_action: &str,
    params: &Value,
) -> Result<Value, String> {
    let action = raw_action.trim().replace('.', "_");
    if let Some(local) = state.local_mail.lock().await.clone() {
        return local.invoke_action(&action, params).await;
    }
    let config = state
        .config
        .lock()
        .await
        .clone()
        .ok_or_else(|| "email plugin is not connected".to_owned())?;
    match action.as_str() {
        "folder_list" => {
            let folders = list_folders(&config).await?;
            Ok(json!({ "folders": folders }))
        }
        "message_mark_read" => {
            let uid = params
                .get("uid")
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok())
                .filter(|v| *v >= 1)
                .ok_or_else(|| "message_mark_read requires positive integer `uid`".to_owned())?;
            let folder = params
                .get("folder")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(config.folder());
            mark_message_read(&config, folder, uid).await?;
            Ok(json!({ "folder": folder, "uid": uid, "marked_read": true }))
        }
        "message_archive" => {
            let uid = params
                .get("uid")
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok())
                .filter(|v| *v >= 1)
                .ok_or_else(|| "message_archive requires positive integer `uid`".to_owned())?;
            let folder = params
                .get("folder")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(config.folder());
            let archive_folder = params
                .get("archive_folder")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("Archive");
            archive_message(&config, folder, uid, archive_folder).await?;
            Ok(json!({
                "folder": folder,
                "archive_folder": archive_folder,
                "uid": uid,
                "archived": true
            }))
        }
        "locate_target" => locate_mail_target(LocalMailKind::AppleMail, params, false).await,
        other => Err(format!("unknown action `{other}`")),
    }
}

/// Parses single/multi/CC email destinations:
/// - `mailto:a@x.com` or `a@x.com`
/// - `mailto:a@x.com,b@y.com;cc=c@z.com,d@w.com`
/// - `multi:a@x.com,b@y.com`
pub fn parse_email_recipients(raw: &str) -> Result<(Vec<String>, Vec<String>), String> {
    let trimmed = raw
        .trim()
        .strip_prefix("mailto:")
        .or_else(|| raw.trim().strip_prefix("multi:"))
        .unwrap_or(raw.trim());
    let (to_part, cc_part) = match trimmed
        .split_once(";cc=")
        .or_else(|| trimmed.split_once("?cc="))
    {
        Some((t, c)) => (t, Some(c)),
        None => (trimmed, None),
    };
    let mut to = Vec::new();
    for item in to_part.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        if !is_valid_email_address(item) {
            return Err(
                "email destination must be a known thread:<id> or valid mailto:<address[,address][;cc=address]>"
                    .to_owned(),
            );
        }
        to.push(item.to_ascii_lowercase());
    }
    if to.is_empty() || to.len() > 32 {
        return Err("email requires 1..=32 To recipients".to_owned());
    }
    let mut cc = Vec::new();
    if let Some(cc_raw) = cc_part {
        for item in cc_raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            if !is_valid_email_address(item) {
                return Err("email CC recipient address is invalid".to_owned());
            }
            cc.push(item.to_ascii_lowercase());
        }
    }
    Ok((to, cc))
}

async fn handle_send(
    state: &SharedState,
    conversation_id: &str,
    text: &str,
    reply_to: Option<&str>,
) -> Result<(String, i64), String> {
    if let Some(local) = state.local_mail.lock().await.clone() {
        if conversation_id.starts_with("mail:")
            && let Some((addr, subj)) = local.resolve_thread_reply(conversation_id).await
        {
            return local
                .send_text(&[addr], &[], Some(&subj), text, reply_to)
                .await;
        }
        let (to, cc) = parse_email_recipients(conversation_id)?;
        return local.send_text(&to, &cc, None, text, reply_to).await;
    }
    let config = state
        .config
        .lock()
        .await
        .clone()
        .ok_or_else(|| "email plugin is not connected".to_owned())?;

    let (to_addrs, cc_addrs, subject, in_reply_to, references) =
        if conversation_id.starts_with("thread:") {
            let ctx = state
                .threads
                .lock()
                .await
                .get(conversation_id)
                .ok_or_else(|| "unknown email thread conversation_id".to_owned())?;
            let subj = if ctx.subject.is_empty() {
                "Re: (no subject)".to_owned()
            } else if ctx.subject.to_ascii_lowercase().starts_with("re:") {
                ctx.subject.as_str().to_owned()
            } else {
                format!("Re: {}", ctx.subject.as_str())
            };
            let reply_id = reply_to
                .map(str::to_owned)
                .unwrap_or(ctx.last_message_id.clone());
            (
                vec![ctx.reply_address.as_str().to_owned()],
                Vec::new(),
                Zeroizing::new(subj),
                Some(reply_id),
                ctx.references,
            )
        } else {
            let (to, cc) = parse_email_recipients(conversation_id)?;
            (
                to,
                cc,
                Zeroizing::new("Message from emo".to_owned()),
                reply_to.map(str::to_owned),
                Vec::new(),
            )
        };

    let seq = state.out_seq.fetch_add(1, Ordering::Relaxed) + 1;
    let msg_id = generate_message_id(config.address(), seq);
    let rfc5322 = format_rfc5322_message_multi(
        config.address(),
        &to_addrs,
        &cc_addrs,
        subject.as_str(),
        &msg_id,
        in_reply_to.as_deref(),
        &references,
        text,
    )?;

    let mut all_rcpts = to_addrs;
    for addr in cc_addrs {
        if !all_rcpts.contains(&addr) {
            all_rcpts.push(addr);
        }
    }
    send_message_multi(&config, &all_rcpts, &rfc5322).await?;
    Ok((msg_id, now_unix_ms()))
}

async fn read_bounded_line<R: AsyncBufRead + Unpin>(
    reader: &mut BufReader<R>,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> std::io::Result<usize> {
    let mut total = 0usize;
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(total);
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if total + take > max_bytes {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "NDJSON frame exceeds 2 MiB limit",
                ));
            }
            buf.extend_from_slice(&available[..take]);
            reader.consume(take);
            total += take;
            return Ok(total);
        }
        let len = available.len();
        if total + len > max_bytes {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "NDJSON frame exceeds 2 MiB limit",
            ));
        }
        buf.extend_from_slice(available);
        reader.consume(len);
        total += len;
    }
}
