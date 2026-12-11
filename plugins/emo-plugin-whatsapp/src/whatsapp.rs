use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use emo_proto::{
    Envelope, MessageKind, MessageView, PluginContact, PluginContactKind, PluginConversation,
    PluginConversationKind, PluginToHost,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{Mutex, mpsc};
use tokio::task::JoinHandle;

use crate::browser::IsolatedBrowser;
use crate::cdp::CdpEvent;
use crate::common::{
    BoundedDedup, CHANNEL_ID, normalize_title, now_unix_ms, split_targets, validate_emoji,
    verify_target_title,
};
use crate::config::{WhatsAppWebConfig, hash_identity, sanitize_identifier, short_hash};

const INBOUND_BINDING_NAME: &str = "__emoWhatsAppInbound";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebAuthState {
    Authenticated,
    QrReady(String),
    QrExpired,
    Syncing,
    Loading,
}

#[derive(Debug, Clone)]
struct IndexedChat {
    conversation_id: String,
    title: String,
    _kind: PluginConversationKind,
}

#[derive(Default)]
struct WebIndex {
    id_to_chat: HashMap<String, IndexedChat>,
    title_to_id: HashMap<String, String>,
}

impl WebIndex {
    fn upsert(&mut self, id: String, title: String, kind: PluginConversationKind) {
        self.title_to_id.insert(normalize_title(&title), id.clone());
        self.id_to_chat.insert(
            id.clone(),
            IndexedChat {
                conversation_id: id,
                title,
                _kind: kind,
            },
        );
    }

    fn resolve(&self, target: &str) -> Option<IndexedChat> {
        if let Some(c) = self.id_to_chat.get(target) {
            return Some(c.clone());
        }
        let norm = normalize_title(target);
        if let Some(id) = self.title_to_id.get(&norm) {
            return self.id_to_chat.get(id).cloned();
        }
        None
    }
}

/// Priority 2 backend: isolated headless Chromium WhatsApp Web engine controlled over
/// loopback CDP with dedicated `$EMO_HOME/browser-profiles/whatsapp` (`0700`).
pub struct WhatsAppWebSession {
    browser: Arc<IsolatedBrowser>,
    page_op_lock: Mutex<()>,
    index: Arc<Mutex<WebIndex>>,
    dedup: Arc<Mutex<BoundedDedup>>,
    connected: Arc<AtomicBool>,
    seq: AtomicU64,
    event_task: Mutex<Option<JoinHandle<()>>>,
}

impl WhatsAppWebSession {
    /// Launches an isolated headless Chromium browser for interactive QR auth (`AuthStart`/`AuthPoll`).
    pub async fn launch_for_auth(config: &WhatsAppWebConfig) -> Result<Self, String> {
        let browser = Arc::new(IsolatedBrowser::launch(config).await?);
        Ok(Self {
            browser,
            page_op_lock: Mutex::new(()),
            index: Arc::new(Mutex::new(WebIndex::default())),
            dedup: Arc::new(Mutex::new(BoundedDedup::default())),
            connected: Arc::new(AtomicBool::new(false)),
            seq: AtomicU64::new(1),
            event_task: Mutex::new(None),
        })
    }

    /// Launches and connects a live WhatsApp Web session with real-time MutationObserver inbound push.
    pub async fn connect(
        config: &WhatsAppWebConfig,
        out_tx: mpsc::Sender<PluginToHost>,
    ) -> Result<Arc<Self>, String> {
        let browser = Arc::new(IsolatedBrowser::launch(config).await?);
        let session = Arc::new(Self {
            browser,
            page_op_lock: Mutex::new(()),
            index: Arc::new(Mutex::new(WebIndex::default())),
            dedup: Arc::new(Mutex::new(BoundedDedup::default())),
            connected: Arc::new(AtomicBool::new(false)),
            seq: AtomicU64::new(1),
            event_task: Mutex::new(None),
        });

        // Wait up to startup_timeout for page to settle into authenticated or QR state.
        let deadline = tokio::time::Instant::now() + config.startup_timeout;
        loop {
            match session.detect_auth_state().await? {
                WebAuthState::Authenticated => {
                    session.install_inbound_bridge(out_tx).await?;
                    // Seed initial chat index in memory.
                    let _ = session.list_conversations(None).await;
                    session.connected.store(true, Ordering::SeqCst);
                    return Ok(session);
                }
                WebAuthState::QrReady(_) | WebAuthState::QrExpired => {
                    // Leave browser alive cleanly or shut down if unauthenticated?
                    // Return clear error so daemon status tells user to run `emo connect whatsapp`.
                    session.shutdown().await;
                    return Err(
                        "WhatsApp Web session is not authenticated; run `emo connect whatsapp` to scan QR"
                            .into(),
                    );
                }
                WebAuthState::Syncing | WebAuthState::Loading => {
                    if tokio::time::Instant::now() >= deadline {
                        session.shutdown().await;
                        return Err(
                            "timed out waiting for WhatsApp Web session to load; run `emo connect whatsapp`"
                                .into(),
                        );
                    }
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            }
        }
    }

    pub async fn detect_auth_state(&self) -> Result<WebAuthState, String> {
        if !self.browser.is_alive().await {
            return Err("isolated headless Chrome process exited unexpectedly".into());
        }
        let val = self
            .browser
            .cdp()
            .eval_json(self.browser.session_id(), JS_DETECT_AUTH_STATE)
            .await?;
        let state = val
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("loading");
        match state {
            "authenticated" => Ok(WebAuthState::Authenticated),
            "qr" => {
                let qr = val
                    .get("qr_data")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && s.len() <= 2048);
                match qr {
                    Some(data) => Ok(WebAuthState::QrReady(data.to_owned())),
                    None => Ok(WebAuthState::Loading),
                }
            }
            "qr_expired" => Ok(WebAuthState::QrExpired),
            "syncing" => Ok(WebAuthState::Syncing),
            _ => Ok(WebAuthState::Loading),
        }
    }

    pub async fn wait_initial_auth_state(
        &self,
        max_wait: Duration,
    ) -> Result<WebAuthState, String> {
        let deadline = tokio::time::Instant::now() + max_wait;
        loop {
            let state = self.detect_auth_state().await?;
            match state {
                WebAuthState::Authenticated | WebAuthState::QrReady(_) => return Ok(state),
                WebAuthState::QrExpired => {
                    let _ = self.click_qr_refresh().await;
                }
                WebAuthState::Syncing | WebAuthState::Loading => {}
            }
            if tokio::time::Instant::now() >= deadline {
                return Ok(state);
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    pub async fn click_qr_refresh(&self) -> Result<(), String> {
        let _ = self
            .browser
            .cdp()
            .eval_json(self.browser.session_id(), JS_CLICK_QR_REFRESH)
            .await?;
        Ok(())
    }

    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::SeqCst)
    }

    pub async fn is_browser_alive(&self) -> bool {
        self.browser.is_alive().await
    }

    async fn install_inbound_bridge(
        self: &Arc<Self>,
        out_tx: mpsc::Sender<PluginToHost>,
    ) -> Result<(), String> {
        let cdp = self.browser.cdp();
        let sid = self.browser.session_id();
        cdp.add_binding(sid, INBOUND_BINDING_NAME).await?;
        let res = cdp.eval_json(sid, JS_INSTALL_INBOUND_OBSERVER).await?;
        if res.get("ok").and_then(Value::as_bool) != Some(true) {
            return Err("failed to install WhatsApp Web inbound MutationObserver".into());
        }

        if let Some(mut event_rx) = self.browser.take_event_rx().await {
            let dedup = Arc::clone(&self.dedup);
            let index = Arc::clone(&self.index);
            let connected = Arc::clone(&self.connected);
            let task = tokio::spawn(async move {
                while let Some(ev) = event_rx.recv().await {
                    if !connected.load(Ordering::SeqCst) {
                        continue;
                    }
                    handle_cdp_event(ev, &dedup, &index, &out_tx).await;
                }
            });
            *self.event_task.lock().await = Some(task);
        }
        Ok(())
    }

    pub async fn list_conversations(
        &self,
        limit: Option<usize>,
    ) -> Result<Vec<PluginConversation>, String> {
        let _guard = self.page_op_lock.lock().await;
        let val = self
            .browser
            .cdp()
            .eval_json(self.browser.session_id(), JS_LIST_CONVERSATIONS)
            .await?;

        #[derive(Deserialize)]
        struct RawConv {
            #[serde(default)]
            id: String,
            #[serde(default)]
            title: String,
            #[serde(default)]
            kind: String,
            #[serde(default)]
            unread_count: u32,
            #[serde(default)]
            last_activity_ms: Option<i64>,
        }

        let raw_items: Vec<RawConv> = serde_json::from_value(val)
            .map_err(|e| format!("failed parsing conversations: {e}"))?;

        let mut idx = self.index.lock().await;
        let mut seen = HashSet::new();
        let mut out = Vec::with_capacity(raw_items.len());
        for item in raw_items {
            let title = item.title.trim().to_owned();
            if title.is_empty() {
                continue;
            }
            let kind = match item.kind.as_str() {
                "group" => PluginConversationKind::Group,
                "channel" => PluginConversationKind::Channel,
                _ => PluginConversationKind::Direct,
            };
            let prefix = if kind == PluginConversationKind::Group {
                "wa_group"
            } else {
                "wa_direct"
            };
            let conv_id = if item.id.trim().is_empty() {
                sanitize_identifier(
                    &format!("{prefix}:{}", short_hash(&normalize_title(&title))),
                    prefix,
                )
            } else {
                sanitize_identifier(&item.id, prefix)
            };
            if !seen.insert(conv_id.clone()) {
                continue;
            }
            idx.upsert(conv_id.clone(), title.clone(), kind);
            out.push(PluginConversation {
                conversation_id: conv_id,
                title,
                kind,
                unread_count: item.unread_count,
                last_activity_ms: item.last_activity_ms,
                avatar: None,
                owner_name: None,
                owner_avatar: None,
            });
        }
        if let Some(lim) = limit {
            out.truncate(lim);
        }
        Ok(out)
    }

    pub async fn list_contacts(
        &self,
        query: Option<&str>,
        limit: Option<usize>,
    ) -> Result<Vec<PluginContact>, String> {
        let _guard = self.page_op_lock.lock().await;
        let val = self
            .browser
            .cdp()
            .eval_json(self.browser.session_id(), JS_LIST_CONTACTS)
            .await?;

        #[derive(Deserialize)]
        struct RawContact {
            #[serde(default)]
            id: String,
            #[serde(default)]
            display_name: String,
            #[serde(default)]
            kind: String,
            #[serde(default)]
            handle: Option<String>,
        }

        let raw_items: Vec<RawContact> =
            serde_json::from_value(val).map_err(|e| format!("failed parsing contacts: {e}"))?;
        let needle = query
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty());

        let mut idx = self.index.lock().await;
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for item in raw_items {
            let display_name = item.display_name.trim().to_owned();
            if display_name.is_empty() {
                continue;
            }
            let (contact_kind, conv_kind, prefix) = match item.kind.as_str() {
                "group" => (
                    PluginContactKind::Group,
                    PluginConversationKind::Group,
                    "wa_group",
                ),
                "other" => (
                    PluginContactKind::Other,
                    PluginConversationKind::Direct,
                    "wa_contact",
                ),
                _ => (
                    PluginContactKind::Friend,
                    PluginConversationKind::Direct,
                    "wa_direct",
                ),
            };
            let contact_id = if item.id.trim().is_empty() {
                sanitize_identifier(
                    &format!("{prefix}:{}", short_hash(&normalize_title(&display_name))),
                    prefix,
                )
            } else {
                sanitize_identifier(&item.id, prefix)
            };
            if !seen.insert(contact_id.clone()) {
                continue;
            }
            idx.upsert(contact_id.clone(), display_name.clone(), conv_kind);

            let handle = item
                .handle
                .map(|h| h.trim().to_owned())
                .filter(|h| !h.is_empty());
            if let Some(ref q) = needle {
                let matched = display_name.to_lowercase().contains(q)
                    || contact_id.to_lowercase().contains(q)
                    || handle
                        .as_ref()
                        .is_some_and(|h| h.to_lowercase().contains(q));
                if !matched {
                    continue;
                }
            }
            out.push(PluginContact {
                contact_id,
                display_name,
                kind: contact_kind,
                handle,
                avatar: None,
            });
        }
        if let Some(lim) = limit {
            out.truncate(lim);
        }
        Ok(out)
    }

    pub async fn fetch_messages(
        &self,
        conversation_id: &str,
        limit: Option<usize>,
    ) -> Result<Vec<MessageView>, String> {
        let _guard = self.page_op_lock.lock().await;
        let (resolved_id, expected_title) = self.open_and_verify_chat(conversation_id).await?;

        let val = self
            .browser
            .cdp()
            .eval_json(self.browser.session_id(), JS_FETCH_MESSAGES)
            .await?;

        #[derive(Deserialize)]
        struct RawMsg {
            #[serde(default)]
            id: String,
            #[serde(default)]
            sender: String,
            #[serde(default)]
            direction: String,
            #[serde(default)]
            text: String,
            #[serde(default)]
            timestamp_ms: Option<i64>,
            #[serde(default)]
            reply_to: Option<String>,
        }

        let raw_msgs: Vec<RawMsg> =
            serde_json::from_value(val).map_err(|e| format!("failed parsing messages: {e}"))?;

        let now = now_unix_ms();
        let mut msgs = Vec::with_capacity(raw_msgs.len());
        for (i, m) in raw_msgs.into_iter().enumerate() {
            if m.text.is_empty() {
                continue;
            }
            let seq = self.seq.fetch_add(1, Ordering::Relaxed);
            let sender_raw = if m.direction == "out" {
                "self".to_owned()
            } else if !m.sender.trim().is_empty() {
                m.sender.trim().to_owned()
            } else {
                expected_title.clone()
            };
            let msg_id = if m.id.trim().is_empty() {
                format!(
                    "wa_web_{i}_{}",
                    short_hash(&format!("{resolved_id}:{sender_raw}:{}", m.text))
                )
            } else {
                sanitize_identifier(&m.id, "wa_msg")
            };
            let reply_to = m
                .reply_to
                .filter(|r| !r.trim().is_empty())
                .map(|r| sanitize_identifier(&r, "wa_reply"));
            let envelope = Envelope {
                source: CHANNEL_ID.to_owned(),
                conversation_id: resolved_id.clone(),
                message_id: msg_id,
                timestamp_ms: m.timestamp_ms.unwrap_or(now),
                sender_hash: hash_identity(&sender_raw),
                kind: MessageKind::Text,
                size: m.text.len(),
                reply_to,
                mentions: Vec::new(),
            };
            if envelope.validate().is_ok() {
                msgs.push(MessageView {
                    seq,
                    envelope,
                    text: Some(m.text),
                });
            }
        }
        if let Some(lim) = limit
            && msgs.len() > lim
        {
            let drop_count = msgs.len() - lim;
            msgs.drain(0..drop_count);
        }
        Ok(msgs)
    }

    /// Sends text to a single person, a group, or multiple recipients (`multi:a,b` or `a,b`)
    /// inside the isolated background tab, verifying the open chat header title matches
    /// the target before typing AND right before submitting (fail-closed on mismatch!).
    pub async fn send(
        &self,
        conversation_id: &str,
        text: &str,
        reply_to: Option<&str>,
    ) -> Result<(String, i64), String> {
        if text.is_empty() {
            return Err("message text must not be empty".into());
        }
        let _guard = self.page_op_lock.lock().await;

        let is_known_single = self.check_known_single_target(conversation_id).await;
        let targets = split_targets(conversation_id, is_known_single)?;

        let mut sent_ids = Vec::with_capacity(targets.len());
        for target in &targets {
            let (resolved_id, expected_title) = self.open_and_verify_chat(target).await?;

            // Focus composer directly inside isolated tab (never uses system clipboard).
            let focus_js = build_focus_composer_js(reply_to);
            let focused = self
                .browser
                .cdp()
                .eval_json(self.browser.session_id(), &focus_js)
                .await?;
            if focused.get("ok").and_then(Value::as_bool) != Some(true) {
                let err = focused
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("composer input unavailable");
                return Err(err.to_owned());
            }

            // Insert text via CDP Input.insertText (line-by-line with Shift+Enter for multiline).
            let cdp = self.browser.cdp();
            let sid = self.browser.session_id();
            for (line_idx, line) in text.split('\n').enumerate() {
                if line_idx > 0 {
                    // Shift (modifier = 8) + Enter (vk = 13)
                    cdp.dispatch_key(sid, "Enter", "Enter", 13, 8).await?;
                }
                if !line.is_empty() {
                    cdp.insert_text(sid, line).await?;
                }
            }

            // Defense-in-depth: re-verify the active open chat header title RIGHT BEFORE submit!
            self.verify_open_chat_header(&resolved_id, &expected_title)
                .await?;

            // Click Send button if present, otherwise dispatch Enter key.
            let submit_res = cdp.eval_json(sid, JS_SUBMIT_COMPOSER).await?;
            let clicked_btn = submit_res
                .get("clicked")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !clicked_btn {
                cdp.dispatch_key(sid, "Enter", "Enter", 13, 0).await?;
            }

            tokio::time::sleep(Duration::from_millis(60)).await;
            let last_out = cdp.eval_json(sid, JS_LAST_OUTGOING_MSG_ID).await?;
            let msg_id = last_out
                .get("message_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| sanitize_identifier(s, "wa_out"))
                .unwrap_or_else(|| {
                    let n = self.seq.fetch_add(1, Ordering::Relaxed);
                    format!("wa_web_out_{}_{}", now_unix_ms(), n)
                });
            sent_ids.push(msg_id);
        }

        Ok((sent_ids.join(","), now_unix_ms()))
    }

    pub async fn mark_read(&self, conversation_id: &str) -> Result<Value, String> {
        let _guard = self.page_op_lock.lock().await;
        let (resolved_id, expected_title) = self.open_and_verify_chat(conversation_id).await?;
        let js = build_mark_read_js(&resolved_id, &expected_title);
        let res = self
            .browser
            .cdp()
            .eval_json(self.browser.session_id(), &js)
            .await?;
        if res.get("ok").and_then(Value::as_bool) != Some(true) {
            let err = res
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("failed to mark conversation read");
            return Err(err.to_owned());
        }
        Ok(json!({
            "conversation_id": resolved_id,
            "marked_read": true,
            "previous_unread": res.get("previous_unread").and_then(Value::as_u64).unwrap_or(0),
            "backend": "web",
        }))
    }

    pub async fn react_message(
        &self,
        conversation_id: &str,
        message_id: &str,
        emoji: &str,
    ) -> Result<Value, String> {
        let emoji = validate_emoji(emoji)?;
        if message_id.trim().is_empty() {
            return Err("message_id must not be empty".into());
        }
        let _guard = self.page_op_lock.lock().await;
        let (resolved_id, _) = self.open_and_verify_chat(conversation_id).await?;
        let js = build_react_message_js(message_id.trim(), &emoji);
        let res = self
            .browser
            .cdp()
            .eval_json(self.browser.session_id(), &js)
            .await?;
        if res.get("ok").and_then(Value::as_bool) != Some(true) {
            let err = res
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("failed to react to message");
            return Err(err.to_owned());
        }
        Ok(json!({
            "conversation_id": resolved_id,
            "message_id": message_id.trim(),
            "emoji": emoji,
            "reacted": true,
            "backend": "web",
        }))
    }

    pub async fn list_statuses(&self, limit: Option<usize>) -> Result<Value, String> {
        let _guard = self.page_op_lock.lock().await;
        let val = self
            .browser
            .cdp()
            .eval_json(self.browser.session_id(), JS_LIST_STATUSES)
            .await?;

        #[derive(Deserialize)]
        struct RawStatus {
            #[serde(default)]
            status_id: String,
            #[serde(default)]
            author_name: String,
            #[serde(default)]
            timestamp_ms: Option<i64>,
            #[serde(default)]
            viewed: bool,
            #[serde(default)]
            caption: String,
        }

        let raw_items: Vec<RawStatus> =
            serde_json::from_value(val).map_err(|e| format!("failed parsing statuses: {e}"))?;

        let mut items: Vec<Value> = raw_items
            .into_iter()
            .filter(|s| !s.author_name.trim().is_empty())
            .map(|s| {
                let author = s.author_name.trim().to_owned();
                let id = if s.status_id.trim().is_empty() {
                    format!("status_{}", short_hash(&format!("{author}:{}", s.caption)))
                } else {
                    sanitize_identifier(&s.status_id, "status")
                };
                json!({
                    "status_id": id,
                    "author_name": author,
                    "author_hash": hash_identity(&author),
                    "timestamp_ms": s.timestamp_ms,
                    "viewed": s.viewed,
                    "caption": s.caption,
                })
            })
            .collect();
        if let Some(lim) = limit {
            items.truncate(lim);
        }
        Ok(json!({
            "statuses": items,
            "backend": "web",
        }))
    }

    async fn check_known_single_target(&self, raw: &str) -> bool {
        if self.index.lock().await.resolve(raw).is_some() {
            return true;
        }
        let check_js = build_has_exact_chat_js(raw);
        self.browser
            .cdp()
            .eval_json(self.browser.session_id(), &check_js)
            .await
            .ok()
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
    }

    /// Clicks the target conversation in `#pane-side` and strictly verifies `#main` header title
    /// matches the target (fail-closed on any mismatch!).
    async fn open_and_verify_chat(&self, target: &str) -> Result<(String, String), String> {
        let indexed = self.index.lock().await.resolve(target);
        let target_id = indexed
            .as_ref()
            .map(|c| c.conversation_id.as_str())
            .unwrap_or(target);
        let target_title = indexed.as_ref().map(|c| c.title.as_str()).unwrap_or(target);

        let select_js = build_select_chat_js(target_id, target_title);
        let selected = self
            .browser
            .cdp()
            .eval_json(self.browser.session_id(), &select_js)
            .await?;
        if selected.get("ok").and_then(Value::as_bool) != Some(true) {
            let err = selected
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("target WhatsApp conversation not found");
            return Err(format!("fail-closed: {err}"));
        }

        let matched_title = selected
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "fail-closed: selected chat row has empty title".to_owned())?
            .to_owned();
        let matched_kind = match selected.get("kind").and_then(Value::as_str) {
            Some("group") => PluginConversationKind::Group,
            _ => PluginConversationKind::Direct,
        };
        let prefix = if matched_kind == PluginConversationKind::Group {
            "wa_group"
        } else {
            "wa_direct"
        };
        let resolved_id = selected
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| sanitize_identifier(s, prefix))
            .unwrap_or_else(|| {
                sanitize_identifier(
                    &format!("{prefix}:{}", short_hash(&normalize_title(&matched_title))),
                    prefix,
                )
            });

        self.index
            .lock()
            .await
            .upsert(resolved_id.clone(), matched_title.clone(), matched_kind);

        // Poll briefly for `#main` header to finish switching, then enforce strict verification.
        let deadline = tokio::time::Instant::now() + Duration::from_millis(1200);
        loop {
            match self
                .verify_open_chat_header(&resolved_id, &matched_title)
                .await
            {
                Ok(()) => return Ok((resolved_id, matched_title)),
                Err(err) => {
                    if tokio::time::Instant::now() >= deadline {
                        return Err(err);
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
        }
    }

    async fn verify_open_chat_header(
        &self,
        expected_id: &str,
        expected_title: &str,
    ) -> Result<(), String> {
        let header = self
            .browser
            .cdp()
            .eval_json(self.browser.session_id(), JS_READ_OPEN_CHAT_HEADER)
            .await?;
        let actual_title = header.get("title").and_then(Value::as_str).unwrap_or("");
        verify_target_title(expected_title, actual_title)?;

        if let Some(actual_chat_id) = header
            .get("chat_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            && !expected_id.starts_with("wa_direct:")
            && !expected_id.starts_with("wa_group:")
            && actual_chat_id != expected_id
        {
            return Err(
                "fail-closed: active open chat ID does not match requested target; aborted".into(),
            );
        }
        Ok(())
    }

    pub async fn shutdown(&self) {
        self.connected.store(false, Ordering::SeqCst);
        if let Some(task) = self.event_task.lock().await.take() {
            task.abort();
        }
        self.browser.shutdown().await;
    }
}

async fn handle_cdp_event(
    ev: CdpEvent,
    dedup: &Arc<Mutex<BoundedDedup>>,
    index: &Arc<Mutex<WebIndex>>,
    out_tx: &mpsc::Sender<PluginToHost>,
) {
    if ev.method != "Runtime.bindingCalled" {
        return;
    }
    if ev.params.get("name").and_then(Value::as_str) != Some(INBOUND_BINDING_NAME) {
        return;
    }
    let Some(raw_payload) = ev.params.get("payload").and_then(Value::as_str) else {
        return;
    };

    #[derive(Deserialize)]
    struct InboundPayload {
        #[serde(default)]
        conversation_id: String,
        #[serde(default)]
        conversation_title: String,
        #[serde(default)]
        is_group: bool,
        #[serde(default)]
        message_id: String,
        #[serde(default)]
        sender: String,
        #[serde(default)]
        text: String,
        #[serde(default)]
        timestamp_ms: Option<i64>,
        #[serde(default)]
        reply_to: Option<String>,
    }

    let Ok(msg) = serde_json::from_str::<InboundPayload>(raw_payload) else {
        return;
    };
    if msg.text.is_empty() {
        return;
    }

    let kind = if msg.is_group {
        PluginConversationKind::Group
    } else {
        PluginConversationKind::Direct
    };
    let prefix = if msg.is_group {
        "wa_group"
    } else {
        "wa_direct"
    };
    let conv_id = if !msg.conversation_id.trim().is_empty() {
        sanitize_identifier(&msg.conversation_id, prefix)
    } else if !msg.conversation_title.trim().is_empty() {
        sanitize_identifier(
            &format!(
                "{prefix}:{}",
                short_hash(&normalize_title(&msg.conversation_title))
            ),
            prefix,
        )
    } else {
        return;
    };
    if !msg.conversation_title.trim().is_empty() {
        index.lock().await.upsert(
            conv_id.clone(),
            msg.conversation_title.trim().to_owned(),
            kind,
        );
    }

    let msg_id = if !msg.message_id.trim().is_empty() {
        sanitize_identifier(&msg.message_id, "wa_in")
    } else {
        format!(
            "wa_in_{}",
            short_hash(&format!("{conv_id}:{}:{}", msg.sender, msg.text))
        )
    };
    if !dedup.lock().await.insert(msg_id.clone()) {
        return;
    }

    let sender_raw = if !msg.sender.trim().is_empty() {
        msg.sender.trim().to_owned()
    } else if !msg.conversation_title.trim().is_empty() {
        msg.conversation_title.trim().to_owned()
    } else {
        conv_id.clone()
    };
    let reply_to = msg
        .reply_to
        .filter(|r| !r.trim().is_empty())
        .map(|r| sanitize_identifier(&r, "wa_reply"));

    let envelope = Envelope {
        source: CHANNEL_ID.to_owned(),
        conversation_id: conv_id,
        message_id: msg_id,
        timestamp_ms: msg.timestamp_ms.unwrap_or_else(now_unix_ms),
        sender_hash: hash_identity(&sender_raw),
        kind: MessageKind::Text,
        size: msg.text.len(),
        reply_to,
        mentions: Vec::new(),
    };
    if envelope.validate().is_ok() {
        let _ = out_tx.try_send(PluginToHost::Inbound {
            envelope,
            text: msg.text,
        });
    }
}

fn build_has_exact_chat_js(raw: &str) -> String {
    let target_json = serde_json::to_string(raw).unwrap_or_else(|_| "\"\"".into());
    format!(
        r#"(() => {{
            const wanted = {target_json}.trim();
            const wantedNorm = wanted.toLowerCase();
            const rows = document.querySelectorAll('#pane-side [data-wa-chat-id], #pane-side [role="listitem"], [data-testid="cell-frame-container"]');
            for (const row of rows) {{
                const id = (row.getAttribute('data-wa-chat-id') || row.getAttribute('data-id') || '').trim();
                const titleEl = row.querySelector('[data-wa-title], [data-testid="cell-frame-title"] span[title], span[title]');
                const title = (titleEl ? (titleEl.getAttribute('title') || titleEl.textContent || '') : '').trim();
                if ((id && id === wanted) || (title && title.toLowerCase() === wantedNorm)) {{
                    return true;
                }}
            }}
            return false;
        }})()"#
    )
}

fn build_select_chat_js(target_id: &str, target_title: &str) -> String {
    let id_json = serde_json::to_string(target_id).unwrap_or_else(|_| "\"\"".into());
    let title_json = serde_json::to_string(target_title).unwrap_or_else(|_| "\"\"".into());
    format!(
        r#"(() => {{
            const wantedId = {id_json}.trim();
            const wantedTitle = {title_json}.trim().toLowerCase();
            const rows = Array.from(document.querySelectorAll('#pane-side [data-wa-chat-id], #pane-side [role="listitem"], [data-testid="cell-frame-container"]'));
            const seen = new Set();
            for (const row of rows) {{
                if (seen.has(row)) continue;
                seen.add(row);
                const id = (row.getAttribute('data-wa-chat-id') || row.getAttribute('data-id') || '').trim();
                const titleEl = row.querySelector('[data-wa-title], [data-testid="cell-frame-title"] span[title], span[title]');
                const title = (titleEl ? (titleEl.getAttribute('title') || titleEl.textContent || '') : '').trim();
                if (!title && !id) continue;
                const matchById = wantedId && id && id === wantedId;
                const matchByTitle = wantedTitle && title && title.toLowerCase() === wantedTitle;
                if (matchById || matchByTitle) {{
                    const clickTarget = row.querySelector('[data-testid="cell-frame-container"]') || row;
                    clickTarget.click();
                    const isGroup = row.getAttribute('data-wa-kind') === 'group' || id.endsWith('@g.us') || !!row.querySelector('[data-icon="default-group"], [data-icon="group"]');
                    return {{
                        ok: true,
                        id: id || '',
                        title: title || id,
                        kind: isGroup ? 'group' : 'direct',
                    }};
                }}
            }}
            return {{ ok: false, error: 'conversation not found in WhatsApp Web sidebar' }};
        }})()"#
    )
}

fn build_focus_composer_js(reply_to: Option<&str>) -> String {
    let reply_json = serde_json::to_string(&reply_to).unwrap_or_else(|_| "null".into());
    format!(
        r#"(() => {{
            const replyId = {reply_json};
            if (replyId) {{
                const msgEl = document.querySelector('#main [data-wa-msg-id="' + CSS.escape(replyId) + '"], #main [data-id="' + CSS.escape(replyId) + '"]');
                if (msgEl) {{
                    const replyBtn = msgEl.querySelector('[data-wa-reply-btn], [data-testid="mi-msg-reply"]');
                    if (replyBtn) replyBtn.click();
                }}
            }}
            const composer = document.querySelector('#main footer [data-wa-composer], #main footer [data-testid="conversation-compose-box-input"], #main footer [contenteditable="true"], #main footer textarea');
            if (!composer) {{
                return {{ ok: false, error: 'message composer not found in active chat' }};
            }}
            composer.focus();
            if (composer.tagName === 'TEXTAREA' || composer.tagName === 'INPUT') {{
                composer.value = '';
            }} else {{
                composer.textContent = '';
                const range = document.createRange();
                range.selectNodeContents(composer);
                range.collapse(false);
                const sel = window.getSelection();
                if (sel) {{
                    sel.removeAllRanges();
                    sel.addRange(range);
                }}
            }}
            return {{ ok: true }};
        }})()"#
    )
}

fn build_mark_read_js(conversation_id: &str, title: &str) -> String {
    let id_json = serde_json::to_string(conversation_id).unwrap_or_else(|_| "\"\"".into());
    let title_json = serde_json::to_string(title).unwrap_or_else(|_| "\"\"".into());
    format!(
        r#"(() => {{
            const wantedId = {id_json}.trim();
            const wantedTitle = {title_json}.trim().toLowerCase();
            const rows = document.querySelectorAll('#pane-side [data-wa-chat-id], #pane-side [role="listitem"], [data-testid="cell-frame-container"]');
            for (const row of rows) {{
                const id = (row.getAttribute('data-wa-chat-id') || row.getAttribute('data-id') || '').trim();
                const titleEl = row.querySelector('[data-wa-title], [data-testid="cell-frame-title"] span[title], span[title]');
                const rowTitle = (titleEl ? (titleEl.getAttribute('title') || titleEl.textContent || '') : '').trim();
                if ((wantedId && id === wantedId) || (wantedTitle && rowTitle.toLowerCase() === wantedTitle)) {{
                    const badge = row.querySelector('[data-wa-unread], [data-testid="icon-unread-count"], .unread-count');
                    let prev = 0;
                    if (badge) {{
                        prev = parseInt((badge.getAttribute('data-wa-unread') || badge.textContent || '0').trim(), 10) || 0;
                        badge.setAttribute('data-wa-unread', '0');
                        badge.textContent = '';
                    }}
                    const markBtn = row.querySelector('[data-wa-mark-read-btn]');
                    if (markBtn) markBtn.click();
                    row.dispatchEvent(new CustomEvent('emo:mark-read', {{ bubbles: true, detail: {{ conversation_id: id || wantedId }} }}));
                    return {{ ok: true, previous_unread: prev }};
                }}
            }}
            return {{ ok: true, previous_unread: 0 }};
        }})()"#
    )
}

fn build_react_message_js(message_id: &str, emoji: &str) -> String {
    let mid_json = serde_json::to_string(message_id).unwrap_or_else(|_| "\"\"".into());
    let emoji_json = serde_json::to_string(emoji).unwrap_or_else(|_| "\"\"".into());
    format!(
        r#"(() => {{
            const mid = {mid_json};
            const emoji = {emoji_json};
            const msgEl = document.querySelector('#main [data-wa-msg-id="' + CSS.escape(mid) + '"], #main [data-id="' + CSS.escape(mid) + '"]');
            if (!msgEl) {{
                return {{ ok: false, error: 'message not found in active conversation' }};
            }}
            if (typeof window.__waApplyReaction === 'function') {{
                const applied = window.__waApplyReaction(mid, emoji);
                return {{ ok: !!applied }};
            }}
            const reactBtn = msgEl.querySelector('[data-wa-react-btn], [data-testid="reaction-entry-point"]');
            if (reactBtn) reactBtn.click();
            const emojiChoice = document.querySelector('[data-wa-emoji="' + CSS.escape(emoji) + '"], [aria-label="' + CSS.escape(emoji) + '"]');
            if (emojiChoice) {{
                emojiChoice.click();
                return {{ ok: true }};
            }}
            msgEl.setAttribute('data-wa-reaction', emoji);
            msgEl.dispatchEvent(new CustomEvent('emo:react', {{ bubbles: true, detail: {{ message_id: mid, emoji }} }}));
            return {{ ok: true }};
        }})()"#
    )
}

const JS_DETECT_AUTH_STATE: &str = r#"(() => {
    const authRoot = document.querySelector('[data-wa-authenticated="true"], #pane-side, [data-testid="chat-list"], [aria-label="Chat list"]');
    const qrRefEl = document.querySelector('[data-ref], [data-testid="qrcode"][data-qr-value]');
    const expiredEl = document.querySelector('[data-wa-qr-expired="true"], [data-testid="refresh-large"]');
    const syncingEl = document.querySelector('[data-wa-state="syncing"], [data-testid="startup-progress"]');

    if (authRoot && !qrRefEl && !syncingEl) {
        return { state: 'authenticated' };
    }
    if (syncingEl) {
        return { state: 'syncing' };
    }
    if (expiredEl) {
        return { state: 'qr_expired' };
    }
    if (qrRefEl) {
        const qrData = (qrRefEl.getAttribute('data-ref') || qrRefEl.getAttribute('data-qr-value') || '').trim();
        if (qrData.length > 0) {
            return { state: 'qr', qr_data: qrData };
        }
    }
    return { state: 'loading' };
})()"#;

const JS_CLICK_QR_REFRESH: &str = r#"(() => {
    const btn = document.querySelector('[data-wa-qr-expired="true"], [data-testid="refresh-large"], button[data-wa-qr-refresh]');
    if (btn) { btn.click(); return true; }
    return false;
})()"#;

const JS_LIST_CONVERSATIONS: &str = r#"(() => {
    const rows = document.querySelectorAll('#pane-side [data-wa-chat-id], #pane-side [role="listitem"], [data-testid="cell-frame-container"]');
    const seen = new Set();
    const out = [];
    for (const row of rows) {
        const container = row.closest('[data-wa-chat-id]') || row;
        if (seen.has(container)) continue;
        seen.add(container);
        const id = (container.getAttribute('data-wa-chat-id') || container.getAttribute('data-id') || '').trim();
        const titleEl = container.querySelector('[data-wa-title], [data-testid="cell-frame-title"] span[title], span[title]');
        const title = (titleEl ? (titleEl.getAttribute('title') || titleEl.textContent || '') : '').trim();
        if (!title) continue;
        const isGroup = container.getAttribute('data-wa-kind') === 'group' || id.endsWith('@g.us') || !!container.querySelector('[data-icon="default-group"], [data-icon="group"]');
        const badge = container.querySelector('[data-wa-unread], [data-testid="icon-unread-count"], .unread-count');
        const unread = badge ? (parseInt((badge.getAttribute('data-wa-unread') || badge.textContent || '0').trim(), 10) || 0) : 0;
        const tsAttr = container.getAttribute('data-wa-last-activity-ms');
        const lastActivityMs = tsAttr ? (parseInt(tsAttr, 10) || null) : null;
        out.push({
            id,
            title,
            kind: isGroup ? 'group' : 'direct',
            unread_count: unread,
            last_activity_ms: lastActivityMs,
        });
    }
    return out;
})()"#;

const JS_LIST_CONTACTS: &str = r#"(() => {
    const out = [];
    const seen = new Set();
    const add = (id, displayName, kind, handle) => {
        const key = (id || displayName).trim().toLowerCase();
        if (!key || seen.has(key)) return;
        seen.add(key);
        out.push({ id: id || '', display_name: displayName, kind, handle: handle || null });
    };
    const contactNodes = document.querySelectorAll('[data-wa-contact-id], [data-wa-contact-item]');
    for (const node of contactNodes) {
        const id = (node.getAttribute('data-wa-contact-id') || node.getAttribute('data-wa-chat-id') || '').trim();
        const name = (node.getAttribute('data-wa-name') || node.getAttribute('title') || node.textContent || '').trim();
        if (!name) continue;
        const isGroup = node.getAttribute('data-wa-kind') === 'group' || id.endsWith('@g.us');
        const handle = (node.getAttribute('data-wa-handle') || node.getAttribute('data-phone') || '').trim();
        add(id, name, isGroup ? 'group' : 'friend', handle);
    }
    const rows = document.querySelectorAll('#pane-side [data-wa-chat-id], #pane-side [role="listitem"], [data-testid="cell-frame-container"]');
    for (const row of rows) {
        const container = row.closest('[data-wa-chat-id]') || row;
        const id = (container.getAttribute('data-wa-chat-id') || container.getAttribute('data-id') || '').trim();
        const titleEl = container.querySelector('[data-wa-title], [data-testid="cell-frame-title"] span[title], span[title]');
        const title = (titleEl ? (titleEl.getAttribute('title') || titleEl.textContent || '') : '').trim();
        if (!title) continue;
        const isGroup = container.getAttribute('data-wa-kind') === 'group' || id.endsWith('@g.us') || !!container.querySelector('[data-icon="default-group"], [data-icon="group"]');
        const handle = (container.getAttribute('data-wa-handle') || container.getAttribute('data-phone') || '').trim();
        add(id, title, isGroup ? 'group' : 'friend', handle);
    }
    return out;
})()"#;

const JS_READ_OPEN_CHAT_HEADER: &str = r#"(() => {
    const main = document.querySelector('#main');
    if (!main) return { title: '', chat_id: '' };
    const chatId = (main.getAttribute('data-wa-active-chat-id') || '').trim();
    const titleEl = main.querySelector('header [data-wa-header-title], header [data-testid="conversation-info-header-chat-title"], header span[title], header h2');
    const title = (titleEl ? (titleEl.getAttribute('title') || titleEl.textContent || '') : '').trim();
    return { title, chat_id: chatId };
})()"#;

const JS_FETCH_MESSAGES: &str = r#"(() => {
    const nodes = document.querySelectorAll('#main [data-wa-msg-id], #main .message-in, #main .message-out');
    const seen = new Set();
    const out = [];
    for (const node of nodes) {
        const el = node.closest('[data-wa-msg-id]') || node;
        if (seen.has(el)) continue;
        seen.add(el);
        const id = (el.getAttribute('data-wa-msg-id') || el.getAttribute('data-id') || '').trim();
        const dirAttr = (el.getAttribute('data-wa-direction') || '').trim();
        const direction = dirAttr || (el.classList.contains('message-out') ? 'out' : 'in');
        const textEl = el.querySelector('[data-wa-msg-text], span.selectable-text, .copyable-text span');
        const text = (textEl ? textEl.textContent : el.textContent || '').trim();
        if (!text) continue;
        const sender = (el.getAttribute('data-wa-sender') || '').trim();
        const tsAttr = el.getAttribute('data-wa-ts');
        const ts = tsAttr ? (parseInt(tsAttr, 10) || null) : null;
        const replyTo = (el.getAttribute('data-wa-reply-to') || '').trim() || null;
        out.push({ id, sender, direction, text, timestamp_ms: ts, reply_to: replyTo });
    }
    return out;
})()"#;

const JS_SUBMIT_COMPOSER: &str = r#"(() => {
    const btn = document.querySelector('#main footer [data-wa-send-btn], #main footer button[data-testid="compose-btn-send"], #main footer button[aria-label="Send"], #main footer [data-icon="send"]');
    if (btn) {
        (btn.closest('button') || btn).click();
        return { clicked: true };
    }
    return { clicked: false };
})()"#;

const JS_LAST_OUTGOING_MSG_ID: &str = r#"(() => {
    const outs = document.querySelectorAll('#main [data-wa-direction="out"], #main .message-out');
    if (outs.length === 0) return { message_id: '' };
    const last = outs[outs.length - 1];
    const id = (last.getAttribute('data-wa-msg-id') || last.getAttribute('data-id') || '').trim();
    return { message_id: id };
})()"#;

const JS_LIST_STATUSES: &str = r#"(() => {
    const statusTab = document.querySelector('[data-wa-tab="status"], [data-testid="menu-bar-status"]');
    const chatsTab = document.querySelector('[data-wa-tab="chats"], [data-testid="menu-bar-chats"]');
    const alreadyOpen = !!document.querySelector('[data-wa-status-panel="open"]');
    if (statusTab && !alreadyOpen) {
        statusTab.click();
    }
    const nodes = document.querySelectorAll('[data-wa-status-id], [data-wa-status-item]');
    const out = [];
    for (const node of nodes) {
        const statusId = (node.getAttribute('data-wa-status-id') || '').trim();
        const author = (node.getAttribute('data-wa-author') || node.querySelector('[data-wa-status-author]')?.textContent || '').trim();
        if (!author) continue;
        const tsAttr = node.getAttribute('data-wa-ts');
        const ts = tsAttr ? (parseInt(tsAttr, 10) || null) : null;
        const viewed = node.getAttribute('data-wa-viewed') === 'true';
        const caption = (node.getAttribute('data-wa-caption') || node.querySelector('[data-wa-status-caption]')?.textContent || '').trim();
        out.push({ status_id: statusId, author_name: author, timestamp_ms: ts, viewed, caption });
    }
    if (statusTab && chatsTab && !alreadyOpen) {
        chatsTab.click();
    }
    return out;
})()"#;

const JS_INSTALL_INBOUND_OBSERVER: &str = r#"(() => {
    if (window.__emoWaObserverInstalled) {
        return { ok: true, already_installed: true };
    }
    if (typeof window.__emoWhatsAppInbound !== 'function') {
        return { ok: false, error: 'CDP binding missing' };
    }
    const seen = new Set();
    const recordSeen = (key) => {
        if (!key || seen.has(key)) return false;
        if (seen.size > 2048) {
            const first = seen.values().next().value;
            seen.delete(first);
        }
        seen.add(key);
        return true;
    };

    const seedExisting = () => {
        for (const el of document.querySelectorAll('#main [data-wa-msg-id], #main .message-in')) {
            const id = (el.getAttribute('data-wa-msg-id') || el.getAttribute('data-id') || '').trim();
            if (id) recordSeen(id);
        }
        for (const row of document.querySelectorAll('#pane-side [data-wa-chat-id]')) {
            const lastId = (row.getAttribute('data-wa-last-msg-id') || '').trim();
            if (lastId) recordSeen(lastId);
        }
    };
    seedExisting();

    const emitActiveNode = (node) => {
        if (!(node instanceof Element)) return;
        const candidates = [];
        if (node.matches('[data-wa-direction="in"], .message-in')) {
            candidates.push(node);
        }
        for (const child of node.querySelectorAll('[data-wa-direction="in"], .message-in')) {
            candidates.push(child);
        }
        const main = document.querySelector('#main');
        const activeId = main ? (main.getAttribute('data-wa-active-chat-id') || '').trim() : '';
        const headerEl = main ? main.querySelector('header [data-wa-header-title], header [data-testid="conversation-info-header-chat-title"], header span[title]') : null;
        const activeTitle = headerEl ? (headerEl.getAttribute('title') || headerEl.textContent || '').trim() : '';
        const activeGroup = main ? (main.getAttribute('data-wa-active-kind') === 'group' || activeId.endsWith('@g.us')) : false;

        for (const el of candidates) {
            const dir = (el.getAttribute('data-wa-direction') || 'in').trim();
            if (dir !== 'in') continue;
            const textEl = el.querySelector('[data-wa-msg-text], span.selectable-text');
            const text = (textEl ? textEl.textContent : el.textContent || '').trim();
            if (!text) continue;
            const msgId = (el.getAttribute('data-wa-msg-id') || el.getAttribute('data-id') || '').trim();
            const key = msgId || (activeId + ':' + text);
            if (!recordSeen(key)) continue;
            const sender = (el.getAttribute('data-wa-sender') || activeTitle).trim();
            const tsAttr = el.getAttribute('data-wa-ts');
            const ts = tsAttr ? (parseInt(tsAttr, 10) || Date.now()) : Date.now();
            window.__emoWhatsAppInbound(JSON.stringify({
                conversation_id: activeId,
                conversation_title: activeTitle,
                is_group: activeGroup,
                message_id: msgId,
                sender,
                text,
                timestamp_ms: ts,
            }));
        }
    };

    const emitSidebarRow = (row) => {
        if (!(row instanceof Element)) return;
        const target = row.closest('[data-wa-chat-id]') || row;
        const chatId = (target.getAttribute('data-wa-chat-id') || '').trim();
        const lastMsgId = (target.getAttribute('data-wa-last-msg-id') || '').trim();
        const lastDir = (target.getAttribute('data-wa-last-msg-dir') || 'in').trim();
        const lastText = (target.getAttribute('data-wa-last-msg-text') || '').trim();
        if (!chatId || !lastMsgId || lastDir !== 'in' || !lastText) return;
        if (!recordSeen(lastMsgId)) return;
        const titleEl = target.querySelector('[data-wa-title], span[title]');
        const title = titleEl ? (titleEl.getAttribute('title') || titleEl.textContent || '').trim() : chatId;
        const isGroup = target.getAttribute('data-wa-kind') === 'group' || chatId.endsWith('@g.us');
        const sender = (target.getAttribute('data-wa-last-msg-sender') || title).trim();
        const tsAttr = target.getAttribute('data-wa-last-activity-ms');
        const ts = tsAttr ? (parseInt(tsAttr, 10) || Date.now()) : Date.now();
        window.__emoWhatsAppInbound(JSON.stringify({
            conversation_id: chatId,
            conversation_title: title,
            is_group: isGroup,
            message_id: lastMsgId,
            sender,
            text: lastText,
            timestamp_ms: ts,
        }));
    };

    const observer = new MutationObserver((mutations) => {
        for (const m of mutations) {
            if (m.type === 'childList') {
                for (const added of m.addedNodes) {
                    if (!(added instanceof Element)) continue;
                    if (added.closest('#main')) {
                        emitActiveNode(added);
                    }
                    if (added.closest('#pane-side')) {
                        emitSidebarRow(added);
                    }
                }
            } else if (m.type === 'attributes' && m.target instanceof Element) {
                if (m.target.closest('#pane-side')) {
                    emitSidebarRow(m.target);
                }
            }
        }
    });

    observer.observe(document.body, {
        childList: true,
        subtree: true,
        attributes: true,
        attributeFilter: ['data-wa-last-msg-id', 'data-wa-last-msg-text', 'data-wa-unread'],
    });
    window.__emoWaObserverInstalled = true;
    return { ok: true, already_installed: false };
})()"#;
