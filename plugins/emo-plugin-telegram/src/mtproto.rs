//! Official open-source Telegram Personal Account MTProto User API client
//! powered by `grammers-client` + `grammers-mtsender` + `grammers-tl-types`.
//!
//! Supports:
//! - QR login (`auth.exportLoginToken` -> `tg://login?token=...`, DC migration)
//! - Phone + login code + 2FA SRP password login
//! - Zero-message-body auth-key-only persistence (`AuthKeySession`)
//! - Full personal account parity: `ListContacts`, `ListConversations`,
//!   `FetchMessages`, real-time `Inbound` updates, single/multi/group `Send`,
//!   and extension actions (`message_react`, `chat_pin`, `channel_search`).

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Arc;

use base64::Engine as _;
use emo_proto::{
    AuthChallengeKind, AuthFieldSpec, Envelope, MessageKind, MessageView, PluginContact,
    PluginContactKind, PluginConversation, PluginConversationKind, PluginToHost,
};
use grammers_client::Client;
use grammers_client::client::{LoginToken, PasswordToken, SignInError};
use grammers_client::message::{InputMessage, InputReactions};
use grammers_client::peer::Peer;
use grammers_client::update::Update;
use grammers_mtsender::{SenderPool, UpdatesConfiguration};
use grammers_session::Session as _;
use grammers_session::types::{PeerId, PeerKind, PeerRef};
use grammers_session::updates::UpdatesLike;
use grammers_tl_types as tl;
use serde_json::{Value, json};
use tokio::sync::{Mutex, mpsc, watch};
use tokio::task::JoinHandle;
use zeroize::Zeroizing;

use crate::config::{
    ENV_API_HASH, ENV_API_ID, ENV_MODE, ENV_SESSION, MAX_TEXT_CHARS, TelegramConfig,
};
use crate::protocol::{CHANNEL_ID, MAX_MESSAGE_BYTES, TelegramTarget, hash_sender, now_unix_ms};
use crate::session::AuthKeySession;

/// Formats a `tg://login?token=...` QR login URI from raw MTProto login token bytes.
pub fn format_qr_login_url(token: &[u8]) -> String {
    let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(token);
    format!("tg://login?token={encoded}")
}

/// Converts a Telegram `PeerId` into our stable `conversation_id` string.
pub fn peer_id_to_conversation_id(peer_id: PeerId) -> String {
    let signed = peer_id.bot_api_dialog_id_unchecked();
    match peer_id.kind() {
        PeerKind::Chat => format!("group:{signed}"),
        PeerKind::Channel => format!("channel:{signed}"),
        _ => format!("user:{signed}"),
    }
}

/// Parses a `TelegramTarget` into a `PeerId` (for numeric targets).
pub fn target_to_peer_id(target: &TelegramTarget) -> Option<PeerId> {
    match target {
        TelegramTarget::User(id) => PeerId::user(*id),
        TelegramTarget::Group(id) => {
            if *id < 0 {
                PeerId::from_bot_api_dialog_id(*id)
            } else {
                PeerId::chat(*id)
            }
        }
        TelegramTarget::Channel(id) => {
            if *id < 0 {
                PeerId::from_bot_api_dialog_id(*id)
            } else {
                PeerId::channel(*id)
            }
        }
        TelegramTarget::Chat { chat_id, .. } => PeerId::from_bot_api_dialog_id(*chat_id),
        TelegramTarget::Username(_) => None,
    }
}

pub struct MtprotoClient {
    client: Client,
    session: Arc<AuthKeySession>,
    session_file: Option<PathBuf>,
    runner_task: Mutex<Option<JoinHandle<()>>>,
    updates_rx: Mutex<Option<mpsc::Receiver<UpdatesLike>>>,
    peer_cache: Mutex<HashMap<String, PeerRef>>,
}

impl MtprotoClient {
    pub fn connect_from_config(config: &TelegramConfig) -> Result<Self, String> {
        let api_id = config
            .api_id()
            .ok_or_else(|| format!("missing {ENV_API_ID} for Telegram MTProto"))?;
        if config.api_hash().is_none() {
            return Err(format!("missing {ENV_API_HASH} for Telegram MTProto"));
        }

        let session = if let Some(blob) = config.session_blob() {
            Arc::new(AuthKeySession::from_base64(blob)?)
        } else if let Some(path) = config.session_file()
            && path.exists()
        {
            Arc::new(AuthKeySession::load_from_file(path)?)
        } else {
            Arc::new(AuthKeySession::new())
        };

        let pool = SenderPool::new(Arc::clone(&session), api_id);
        let client = Client::new(pool.handle);
        let runner = pool.runner;
        let updates_rx = pool.updates;
        let runner_task = tokio::spawn(async move {
            runner.run().await;
        });

        Ok(Self {
            client,
            session,
            session_file: config.session_file().cloned(),
            runner_task: Mutex::new(Some(runner_task)),
            updates_rx: Mutex::new(Some(updates_rx)),
            peer_cache: Mutex::new(HashMap::new()),
        })
    }

    pub async fn is_authorized(&self) -> Result<bool, String> {
        self.client
            .is_authorized()
            .await
            .map_err(|_| "Telegram MTProto authorization check failed".to_owned())
    }

    pub async fn disconnect(&self) {
        self.client.disconnect();
        if let Some(handle) = self.runner_task.lock().await.take() {
            handle.abort();
            let _ = handle.await;
        }
    }

    fn persist_session_if_configured(&self) {
        if let Some(path) = &self.session_file {
            let _ = self.session.save_to_file_0600(path);
        }
    }

    async fn resolve_target(&self, target: &TelegramTarget) -> Result<PeerRef, String> {
        let canonical = target.canonical_id();
        if let Some(cached) = self.peer_cache.lock().await.get(&canonical).copied() {
            return Ok(cached);
        }
        if let TelegramTarget::Username(uname) = target {
            let clean = uname.trim_start_matches('@');
            let peer = self
                .client
                .resolve_username(clean)
                .await
                .map_err(|_| "Telegram username lookup failed".to_owned())?
                .ok_or_else(|| format!("Telegram user/channel `@{clean}` not found"))?;
            let pref = peer
                .to_ref()
                .await
                .map_err(|_| "failed to resolve Telegram peer ref".to_owned())?
                .ok_or_else(|| "Telegram peer access hash unavailable".to_owned())?;
            self.peer_cache.lock().await.insert(canonical, pref);
            return Ok(pref);
        }

        if let Some(pid) = target_to_peer_id(target) {
            if let Ok(Some(info)) = self.session.peer(pid).await
                && let Some(auth) = info.auth()
            {
                let pref = PeerRef { id: pid, auth };
                self.peer_cache.lock().await.insert(canonical, pref);
                return Ok(pref);
            }
            // Refresh dialog cache once to populate access hashes in RAM.
            let _ = self.list_conversations(Some(100)).await;
            if let Some(cached) = self.peer_cache.lock().await.get(&canonical).copied() {
                return Ok(cached);
            }
            if let Ok(Some(info)) = self.session.peer(pid).await
                && let Some(auth) = info.auth()
            {
                let pref = PeerRef { id: pid, auth };
                self.peer_cache.lock().await.insert(canonical, pref);
                return Ok(pref);
            }
        }
        Err(format!(
            "Telegram target `{canonical}` not found in dialogs/contacts"
        ))
    }

    pub async fn list_conversations(
        &self,
        limit: Option<usize>,
    ) -> Result<Vec<PluginConversation>, String> {
        let max = limit.unwrap_or(50).min(200);
        let mut dialogs = self.client.iter_dialogs();
        let mut out = Vec::new();
        let mut cache = self.peer_cache.lock().await;

        while out.len() < max {
            let Some(dialog) = dialogs
                .next()
                .await
                .map_err(|_| "Telegram GetDialogs failed".to_owned())?
            else {
                break;
            };
            let peer = dialog.peer();
            let pref = dialog.peer_ref();
            let conv_id = peer_id_to_conversation_id(peer.id());
            cache.insert(conv_id.clone(), pref);
            // Also index by legacy `chat:<signed>` alias for seamless compatibility.
            cache.insert(
                format!("chat:{}", peer.id().bot_api_dialog_id_unchecked()),
                pref,
            );

            let kind = match peer {
                Peer::User(_) => PluginConversationKind::Direct,
                Peer::Group(_) => PluginConversationKind::Group,
                Peer::Channel(_) | Peer::Community(_) => PluginConversationKind::Channel,
            };
            let unread_count = match &dialog.raw {
                tl::enums::Dialog::Dialog(d) => u32::try_from(d.unread_count.max(0)).unwrap_or(0),
                _ => 0,
            };
            let last_activity_ms = dialog
                .last_message
                .as_ref()
                .map(|m| m.date().as_millisecond());
            let title = peer
                .name()
                .filter(|s| !s.trim().is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| conv_id.clone());

            out.push(PluginConversation {
                conversation_id: conv_id,
                title,
                kind,
                unread_count,
                last_activity_ms,
                avatar: None,
                owner_name: None,
                owner_avatar: None,
            });
        }
        self.persist_session_if_configured();
        Ok(out)
    }

    pub async fn list_contacts(
        &self,
        query: Option<&str>,
        limit: Option<usize>,
    ) -> Result<Vec<PluginContact>, String> {
        let max = limit.unwrap_or(100).min(500);
        let needle = query.map(|q| q.trim().to_ascii_lowercase());
        let mut out = Vec::new();
        let mut seen = std::collections::HashSet::new();

        // 1. Personal contacts via official MTProto `contacts.getContacts`.
        if let Ok(tl::enums::contacts::Contacts::Contacts(c)) = self
            .client
            .invoke(&tl::functions::contacts::GetContacts { hash: 0 })
            .await
        {
            for user in c.users {
                if let tl::enums::User::User(u) = user {
                    if u.deleted || u.bot {
                        continue;
                    }
                    let cid = format!("user:{}", u.id);
                    if !seen.insert(cid.clone()) {
                        continue;
                    }
                    let mut name = u.first_name.clone().unwrap_or_default();
                    if let Some(last) = &u.last_name
                        && !last.is_empty()
                    {
                        if !name.is_empty() {
                            name.push(' ');
                        }
                        name.push_str(last);
                    }
                    if name.trim().is_empty() {
                        name = cid.clone();
                    }
                    let handle = u.username.map(|un| format!("@{un}"));
                    if matches_contact_query(&name, &cid, handle.as_deref(), needle.as_deref()) {
                        out.push(PluginContact {
                            contact_id: cid,
                            display_name: name,
                            kind: PluginContactKind::Friend,
                            handle,
                            avatar: None,
                        });
                    }
                    if out.len() >= max {
                        return Ok(out);
                    }
                }
            }
        }

        // 2. Groups, supergroups, and channels from personal dialogs.
        let mut dialogs = self.client.iter_dialogs();
        while out.len() < max {
            let Ok(Some(dialog)) = dialogs.next().await else {
                break;
            };
            let peer = dialog.peer();
            let cid = peer_id_to_conversation_id(peer.id());
            if !seen.insert(cid.clone()) {
                continue;
            }
            let kind = match peer {
                Peer::User(_) => PluginContactKind::Friend,
                Peer::Group(_) => PluginContactKind::Group,
                Peer::Channel(_) | Peer::Community(_) => PluginContactKind::Other,
            };
            let name = peer
                .name()
                .filter(|s| !s.trim().is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| cid.clone());
            let handle = peer.username().map(|u| format!("@{u}"));
            if matches_contact_query(&name, &cid, handle.as_deref(), needle.as_deref()) {
                out.push(PluginContact {
                    contact_id: cid,
                    display_name: name,
                    kind,
                    handle,
                    avatar: None,
                });
            }
        }

        Ok(out)
    }

    pub async fn fetch_messages(
        &self,
        conversation_id: &str,
        limit: Option<usize>,
    ) -> Result<Vec<MessageView>, String> {
        let target = TelegramTarget::parse_single(conversation_id)?;
        let peer = self.resolve_target(&target).await?;
        let max = limit.unwrap_or(30).min(100);
        let mut iter = self.client.iter_messages(peer);
        let mut views = Vec::new();
        let mut seq = 1u64;

        while views.len() < max {
            let Some(msg) = iter
                .next()
                .await
                .map_err(|_| "Telegram GetHistory failed".to_owned())?
            else {
                break;
            };
            let text = msg.text();
            if text.is_empty() || text.len() > MAX_MESSAGE_BYTES {
                continue;
            }
            let sender_key = msg
                .sender_id()
                .map(|p| p.bot_api_dialog_id_unchecked().to_string())
                .unwrap_or_else(|| "unknown".to_owned());
            let reply_to = msg.reply_header().and_then(|hdr| match hdr {
                tl::enums::MessageReplyHeader::Header(h) => h
                    .reply_to_msg_id
                    .map(|id| format!("{conversation_id}:{id}")),
                tl::enums::MessageReplyHeader::MessageReplyStoryHeader(_) => None,
            });
            let envelope = Envelope {
                source: CHANNEL_ID.to_owned(),
                conversation_id: conversation_id.to_owned(),
                message_id: format!("{conversation_id}:{}", msg.id()),
                timestamp_ms: msg.date().as_millisecond(),
                sender_hash: hash_sender(&sender_key),
                kind: MessageKind::Text,
                size: text.len(),
                reply_to,
                mentions: Vec::new(),
            };
            if envelope.validate().is_ok() {
                views.push(MessageView {
                    seq,
                    envelope,
                    text: Some(text.to_owned()),
                });
                seq += 1;
            }
        }
        views.reverse();
        Ok(views)
    }

    pub async fn send_text(
        &self,
        targets: &[TelegramTarget],
        text: &str,
        reply_to: Option<i32>,
    ) -> Result<(String, i64), String> {
        if targets.is_empty() {
            return Err("Telegram send requires at least one target".to_owned());
        }
        if text.is_empty() || text.chars().count() > MAX_TEXT_CHARS {
            return Err("Telegram text must contain 1..=4096 Unicode characters".to_owned());
        }
        let mut sent_refs = Vec::with_capacity(targets.len());
        let mut last_ts = now_unix_ms();
        for target in targets {
            let peer = self.resolve_target(target).await?;
            let mut input = InputMessage::from(text);
            let effective_reply = reply_to.or_else(|| match target {
                TelegramTarget::Chat {
                    message_thread_id: Some(topic),
                    ..
                } => i32::try_from(*topic).ok(),
                _ => None,
            });
            if let Some(reply_id) = effective_reply {
                input = input.reply_to(Some(reply_id));
            }
            let sent = self
                .client
                .send_message(peer, input)
                .await
                .map_err(|_| "Telegram MTProto send_message failed".to_owned())?;
            last_ts = sent.date().as_millisecond();
            sent_refs.push(format!("{}:{}", target.canonical_id(), sent.id()));
        }
        Ok((sent_refs.join(","), last_ts))
    }

    pub async fn invoke_action(&self, action: &str, params: &Value) -> Result<Value, String> {
        match action {
            "message_react" => {
                let conv = params
                    .get("conversation_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "missing conversation_id".to_owned())?;
                let msg_id = params
                    .get("message_id")
                    .and_then(Value::as_i64)
                    .and_then(|v| i32::try_from(v).ok())
                    .filter(|v| *v > 0)
                    .ok_or_else(|| "missing positive message_id".to_owned())?;
                let emoji = params
                    .get("emoji")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| "missing emoji".to_owned())?;
                let target = TelegramTarget::parse_single(conv)?;
                let peer = self.resolve_target(&target).await?;
                self.client
                    .send_reactions(peer, msg_id, InputReactions::emoticon(emoji))
                    .await
                    .map_err(|_| "Telegram send_reactions failed".to_owned())?;
                Ok(json!({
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
                    .ok_or_else(|| "missing conversation_id".to_owned())?;
                let msg_id = params
                    .get("message_id")
                    .and_then(Value::as_i64)
                    .and_then(|v| i32::try_from(v).ok())
                    .filter(|v| *v > 0)
                    .ok_or_else(|| "missing positive message_id".to_owned())?;
                let target = TelegramTarget::parse_single(conv)?;
                let peer = self.resolve_target(&target).await?;
                self.client
                    .pin_message(peer, msg_id)
                    .await
                    .map_err(|_| "Telegram pin_message failed".to_owned())?;
                Ok(json!({
                    "conversation_id": conv,
                    "message_id": msg_id,
                    "pinned": true
                }))
            }
            "channel_search" => {
                let query = params
                    .get("query")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "missing query".to_owned())?;
                let limit = params
                    .get("limit")
                    .and_then(Value::as_u64)
                    .map(|n| n.clamp(1, 50) as i32)
                    .unwrap_or(20);

                if let Some(conv) = params
                    .get("conversation_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    let target = TelegramTarget::parse_single(conv)?;
                    let peer = self.resolve_target(&target).await?;
                    let mut search = self.client.search_messages(peer).query(query);
                    let mut items = Vec::new();
                    while items.len() < limit as usize {
                        let Some(msg) = search
                            .next()
                            .await
                            .map_err(|_| "Telegram search_messages failed".to_owned())?
                        else {
                            break;
                        };
                        items.push(json!({
                            "conversation_id": conv,
                            "message_id": msg.id(),
                            "timestamp_ms": msg.date().as_millisecond(),
                            "size": msg.text().len(),
                        }));
                    }
                    return Ok(json!({ "query": query, "results": items }));
                }

                let tl::enums::contacts::Found::Found(found) = self
                    .client
                    .invoke(&tl::functions::contacts::Search {
                        q: query.to_owned(),
                        limit,
                        bots: false,
                        broadcasts: false,
                    })
                    .await
                    .map_err(|_| "Telegram contacts.Search failed".to_owned())?;
                let mut results = Vec::new();
                for chat in found.chats {
                    match chat {
                        tl::enums::Chat::Channel(ch) => {
                            results.push(json!({
                                "conversation_id": format!("channel:-100{}", ch.id),
                                "title": ch.title,
                                "username": ch.username,
                                "kind": if ch.broadcast { "channel" } else { "group" }
                            }));
                        }
                        tl::enums::Chat::Chat(ch) => {
                            results.push(json!({
                                "conversation_id": format!("group:-{}", ch.id),
                                "title": ch.title,
                                "kind": "group"
                            }));
                        }
                        _ => {}
                    }
                }
                for user in found.users {
                    if let tl::enums::User::User(u) = user {
                        results.push(json!({
                            "conversation_id": format!("user:{}", u.id),
                            "title": u.first_name.unwrap_or_default(),
                            "username": u.username,
                            "kind": "direct"
                        }));
                    }
                }
                Ok(json!({ "query": query, "results": results }))
            }
            other => Err(format!("unknown action `{other}`")),
        }
    }

    pub async fn run_update_stream(
        self: Arc<Self>,
        out_tx: mpsc::Sender<PluginToHost>,
        mut stop: watch::Receiver<bool>,
    ) -> Result<(), String> {
        let Some(rx) = self.updates_rx.lock().await.take() else {
            return Err("Telegram update receiver already consumed".to_owned());
        };
        let mut stream = self
            .client
            .stream_updates(rx, UpdatesConfiguration { catch_up: false })
            .await
            .map_err(|_| "failed to start Telegram MTProto update stream".to_owned())?;

        loop {
            let next_res = tokio::select! {
                _ = stop.changed() => break,
                res = stream.next() => res,
            };
            match next_res {
                Ok(Update::NewMessage(msg)) => {
                    if msg.outgoing() {
                        continue;
                    }
                    let text = msg.text();
                    if text.is_empty() || text.len() > MAX_MESSAGE_BYTES {
                        continue;
                    }
                    let conv_id = peer_id_to_conversation_id(msg.peer_id());
                    let sender_key = msg
                        .sender_id()
                        .map(|p| p.bot_api_dialog_id_unchecked().to_string())
                        .unwrap_or_else(|| "unknown".to_owned());
                    let reply_to = msg.reply_header().and_then(|hdr| match hdr {
                        tl::enums::MessageReplyHeader::Header(h) => {
                            h.reply_to_msg_id.map(|id| format!("{conv_id}:{id}"))
                        }
                        tl::enums::MessageReplyHeader::MessageReplyStoryHeader(_) => None,
                    });
                    let envelope = Envelope {
                        source: CHANNEL_ID.to_owned(),
                        conversation_id: conv_id.clone(),
                        message_id: format!("{conv_id}:{}", msg.id()),
                        timestamp_ms: msg.date().as_millisecond(),
                        sender_hash: hash_sender(&sender_key),
                        kind: MessageKind::Text,
                        size: text.len(),
                        reply_to,
                        mentions: Vec::new(),
                    };
                    if envelope.validate().is_ok()
                        && out_tx
                            .send(PluginToHost::Inbound {
                                envelope,
                                text: text.to_owned(),
                            })
                            .await
                            .is_err()
                    {
                        break;
                    }
                }
                Ok(_) => {}
                Err(_) => return Err("Telegram MTProto update stream interrupted".to_owned()),
            }
        }
        Ok(())
    }
}

/// Interactive personal MTProto auth session (supports both QR login and Phone + Code + 2FA).
pub enum MtprotoAuthFlow {
    AwaitingPhoneCode {
        client: MtprotoClient,
        api_id: i32,
        api_hash: Zeroizing<String>,
        login_token: LoginToken,
    },
    AwaitingPassword {
        client: MtprotoClient,
        api_id: i32,
        api_hash: Zeroizing<String>,
        password_token: Option<PasswordToken>,
    },
    QrPending {
        client: MtprotoClient,
        api_id: i32,
        api_hash: Zeroizing<String>,
    },
}

impl MtprotoAuthFlow {
    pub async fn start_qr(
        request_id: String,
        session_id: String,
        api_id: i32,
        api_hash: Zeroizing<String>,
    ) -> (Option<Self>, PluginToHost) {
        let cfg = TelegramConfig::new_mtproto(api_id, api_hash.as_str());
        let client = match MtprotoClient::connect_from_config(&cfg) {
            Ok(c) => c,
            Err(e) => {
                return (
                    None,
                    PluginToHost::AuthError {
                        request_id,
                        error: e,
                        retryable: true,
                    },
                );
            }
        };

        let export = client
            .client
            .invoke(&tl::functions::auth::ExportLoginToken {
                api_id,
                api_hash: api_hash.as_str().to_owned(),
                except_ids: Vec::new(),
            })
            .await;

        match export {
            Ok(tl::enums::auth::LoginToken::Token(tok)) => {
                let qr_url = format_qr_login_url(&tok.token);
                (
                    Some(Self::QrPending {
                        client,
                        api_id,
                        api_hash,
                    }),
                    PluginToHost::AuthChallenge {
                        request_id,
                        session_id,
                        kind: AuthChallengeKind::Qr,
                        status: Some("scan_qr".to_owned()),
                        qr_url: Some(qr_url),
                        oauth_url: None,
                        fields: Vec::new(),
                        detail: Some(
                            "Scan this QR code in Telegram Desktop/Mobile (Settings → Devices → Link Desktop Device)"
                                .to_owned(),
                        ),
                    },
                )
            }
            Ok(tl::enums::auth::LoginToken::Success(_)) => {
                let frame = finish_mtproto_auth(request_id, &client, api_id, &api_hash).await;
                (None, frame)
            }
            Ok(tl::enums::auth::LoginToken::MigrateTo(mig)) => {
                let _ = client.session.set_home_dc_id(mig.dc_id).await;
                match client
                    .client
                    .invoke(&tl::functions::auth::ImportLoginToken { token: mig.token })
                    .await
                {
                    Ok(tl::enums::auth::LoginToken::Success(_)) => {
                        let frame =
                            finish_mtproto_auth(request_id, &client, api_id, &api_hash).await;
                        (None, frame)
                    }
                    _ => {
                        client.disconnect().await;
                        (
                            None,
                            PluginToHost::AuthError {
                                request_id,
                                error: "Telegram QR login DC migration failed".to_owned(),
                                retryable: true,
                            },
                        )
                    }
                }
            }
            Err(_) => {
                client.disconnect().await;
                (
                    None,
                    PluginToHost::AuthError {
                        request_id,
                        error: "Telegram MTProto ExportLoginToken failed".to_owned(),
                        retryable: true,
                    },
                )
            }
        }
    }

    pub async fn start_phone(
        request_id: String,
        session_id: String,
        api_id: i32,
        api_hash: Zeroizing<String>,
        phone: &str,
    ) -> (Option<Self>, PluginToHost) {
        let cfg = TelegramConfig::new_mtproto(api_id, api_hash.as_str());
        let client = match MtprotoClient::connect_from_config(&cfg) {
            Ok(c) => c,
            Err(e) => {
                return (
                    None,
                    PluginToHost::AuthError {
                        request_id,
                        error: e,
                        retryable: true,
                    },
                );
            }
        };

        match client
            .client
            .request_login_code(phone, api_hash.as_str())
            .await
        {
            Ok(login_token) => (
                Some(Self::AwaitingPhoneCode {
                    client,
                    api_id,
                    api_hash,
                    login_token,
                }),
                PluginToHost::AuthChallenge {
                    request_id,
                    session_id,
                    kind: AuthChallengeKind::Fields,
                    status: Some("awaiting_code".to_owned()),
                    qr_url: None,
                    oauth_url: None,
                    fields: vec![AuthFieldSpec {
                        key: "code".to_owned(),
                        label: "Telegram Login Code".to_owned(),
                        secret: true,
                        required: true,
                        default_value: None,
                        placeholder: Some("12345".to_owned()),
                    }],
                    detail: Some(
                        "Enter the login code sent to your personal Telegram app".to_owned(),
                    ),
                },
            ),
            Err(_) => {
                client.disconnect().await;
                (
                    None,
                    PluginToHost::AuthError {
                        request_id,
                        error: "Telegram request_login_code failed".to_owned(),
                        retryable: true,
                    },
                )
            }
        }
    }

    pub async fn poll(
        self,
        request_id: String,
        session_id: String,
        params: &Value,
    ) -> (Option<Self>, PluginToHost) {
        match self {
            Self::QrPending {
                client,
                api_id,
                api_hash,
            } => {
                let res = client
                    .client
                    .invoke(&tl::functions::auth::ExportLoginToken {
                        api_id,
                        api_hash: api_hash.as_str().to_owned(),
                        except_ids: Vec::new(),
                    })
                    .await;
                match res {
                    Ok(tl::enums::auth::LoginToken::Success(_)) => {
                        let frame =
                            finish_mtproto_auth(request_id, &client, api_id, &api_hash).await;
                        (None, frame)
                    }
                    Ok(tl::enums::auth::LoginToken::MigrateTo(mig)) => {
                        let _ = client.session.set_home_dc_id(mig.dc_id).await;
                        match client
                            .client
                            .invoke(&tl::functions::auth::ImportLoginToken { token: mig.token })
                            .await
                        {
                            Ok(tl::enums::auth::LoginToken::Success(_)) => {
                                let frame =
                                    finish_mtproto_auth(request_id, &client, api_id, &api_hash)
                                        .await;
                                (None, frame)
                            }
                            _ => (
                                Some(Self::QrPending {
                                    client,
                                    api_id,
                                    api_hash,
                                }),
                                PluginToHost::AuthError {
                                    request_id,
                                    error: "QR login migration pending".to_owned(),
                                    retryable: true,
                                },
                            ),
                        }
                    }
                    Ok(tl::enums::auth::LoginToken::Token(tok)) => {
                        let qr_url = format_qr_login_url(&tok.token);
                        (
                            Some(Self::QrPending {
                                client,
                                api_id,
                                api_hash,
                            }),
                            PluginToHost::AuthChallenge {
                                request_id,
                                session_id,
                                kind: AuthChallengeKind::Qr,
                                status: Some("pending".to_owned()),
                                qr_url: Some(qr_url),
                                oauth_url: None,
                                fields: Vec::new(),
                                detail: Some("Waiting for QR confirmation on Telegram".to_owned()),
                            },
                        )
                    }
                    Err(err) if err.is("SESSION_PASSWORD_NEEDED") => (
                        Some(Self::AwaitingPassword {
                            client,
                            api_id,
                            api_hash,
                            password_token: None,
                        }),
                        PluginToHost::AuthChallenge {
                            request_id,
                            session_id,
                            kind: AuthChallengeKind::Fields,
                            status: Some("awaiting_2fa".to_owned()),
                            qr_url: None,
                            oauth_url: None,
                            fields: vec![AuthFieldSpec {
                                key: "password".to_owned(),
                                label: "Telegram 2FA Cloud Password".to_owned(),
                                secret: true,
                                required: true,
                                default_value: None,
                                placeholder: None,
                            }],
                            detail: Some(
                                "Account has 2FA enabled; enter your cloud password".to_owned(),
                            ),
                        },
                    ),
                    Err(_) => {
                        client.disconnect().await;
                        (
                            None,
                            PluginToHost::AuthError {
                                request_id,
                                error: "Telegram QR poll failed".to_owned(),
                                retryable: true,
                            },
                        )
                    }
                }
            }
            Self::AwaitingPhoneCode {
                client,
                api_id,
                api_hash,
                login_token,
            } => {
                let Some(code) = params
                    .get("code")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    return (
                        Some(Self::AwaitingPhoneCode {
                            client,
                            api_id,
                            api_hash,
                            login_token,
                        }),
                        PluginToHost::AuthChallenge {
                            request_id,
                            session_id,
                            kind: AuthChallengeKind::Fields,
                            status: Some("awaiting_code".to_owned()),
                            qr_url: None,
                            oauth_url: None,
                            fields: vec![AuthFieldSpec {
                                key: "code".to_owned(),
                                label: "Telegram Login Code".to_owned(),
                                secret: true,
                                required: true,
                                default_value: None,
                                placeholder: Some("12345".to_owned()),
                            }],
                            detail: Some("Enter the Telegram login code".to_owned()),
                        },
                    );
                };

                match client.client.sign_in(&login_token, code).await {
                    Ok(_) => {
                        let frame =
                            finish_mtproto_auth(request_id, &client, api_id, &api_hash).await;
                        (None, frame)
                    }
                    Err(SignInError::PasswordRequired(pw_tok)) => {
                        let hint = pw_tok.hint().unwrap_or("none").to_owned();
                        (
                            Some(Self::AwaitingPassword {
                                client,
                                api_id,
                                api_hash,
                                password_token: Some(pw_tok),
                            }),
                            PluginToHost::AuthChallenge {
                                request_id,
                                session_id,
                                kind: AuthChallengeKind::Fields,
                                status: Some("awaiting_2fa".to_owned()),
                                qr_url: None,
                                oauth_url: None,
                                fields: vec![AuthFieldSpec {
                                    key: "password".to_owned(),
                                    label: format!("Telegram 2FA Password (hint: {hint})"),
                                    secret: true,
                                    required: true,
                                    default_value: None,
                                    placeholder: None,
                                }],
                                detail: Some(
                                    "Two-factor authentication password required".to_owned(),
                                ),
                            },
                        )
                    }
                    Err(SignInError::InvalidCode) => (
                        Some(Self::AwaitingPhoneCode {
                            client,
                            api_id,
                            api_hash,
                            login_token,
                        }),
                        PluginToHost::AuthError {
                            request_id,
                            error: "invalid Telegram login code".to_owned(),
                            retryable: true,
                        },
                    ),
                    Err(_) => {
                        client.disconnect().await;
                        (
                            None,
                            PluginToHost::AuthError {
                                request_id,
                                error: "Telegram MTProto sign_in failed".to_owned(),
                                retryable: false,
                            },
                        )
                    }
                }
            }
            Self::AwaitingPassword {
                client,
                api_id,
                api_hash,
                password_token,
            } => {
                let Some(password) = params
                    .get("password")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                else {
                    return (
                        Some(Self::AwaitingPassword {
                            client,
                            api_id,
                            api_hash,
                            password_token,
                        }),
                        PluginToHost::AuthChallenge {
                            request_id,
                            session_id,
                            kind: AuthChallengeKind::Fields,
                            status: Some("awaiting_2fa".to_owned()),
                            qr_url: None,
                            oauth_url: None,
                            fields: vec![AuthFieldSpec {
                                key: "password".to_owned(),
                                label: "Telegram 2FA Cloud Password".to_owned(),
                                secret: true,
                                required: true,
                                default_value: None,
                                placeholder: None,
                            }],
                            detail: Some("Enter your Telegram 2FA password".to_owned()),
                        },
                    );
                };

                let pw_tok = match password_token {
                    Some(tok) => tok,
                    None => match client
                        .client
                        .invoke(&tl::functions::account::GetPassword {})
                        .await
                    {
                        Ok(pw) => PasswordToken::new(pw.into()),
                        Err(_) => {
                            client.disconnect().await;
                            return (
                                None,
                                PluginToHost::AuthError {
                                    request_id,
                                    error: "failed to retrieve 2FA parameters".to_owned(),
                                    retryable: true,
                                },
                            );
                        }
                    },
                };

                match client
                    .client
                    .check_password(pw_tok, password.as_bytes())
                    .await
                {
                    Ok(_) => {
                        let frame =
                            finish_mtproto_auth(request_id, &client, api_id, &api_hash).await;
                        (None, frame)
                    }
                    Err(SignInError::InvalidPassword(next_tok)) => (
                        Some(Self::AwaitingPassword {
                            client,
                            api_id,
                            api_hash,
                            password_token: Some(next_tok),
                        }),
                        PluginToHost::AuthError {
                            request_id,
                            error: "invalid Telegram 2FA password".to_owned(),
                            retryable: true,
                        },
                    ),
                    Err(_) => {
                        client.disconnect().await;
                        (
                            None,
                            PluginToHost::AuthError {
                                request_id,
                                error: "Telegram 2FA verification failed".to_owned(),
                                retryable: false,
                            },
                        )
                    }
                }
            }
        }
    }
}

async fn finish_mtproto_auth(
    request_id: String,
    client: &MtprotoClient,
    api_id: i32,
    api_hash: &Zeroizing<String>,
) -> PluginToHost {
    let exported = client.session.export_base64();
    client.persist_session_if_configured();
    client.disconnect().await;
    match exported {
        Ok(session_b64) => {
            let mut secrets = BTreeMap::new();
            secrets.insert(ENV_MODE.to_owned(), "mtproto".to_owned());
            secrets.insert(ENV_API_ID.to_owned(), api_id.to_string());
            secrets.insert(ENV_API_HASH.to_owned(), api_hash.as_str().to_owned());
            secrets.insert(ENV_SESSION.to_owned(), session_b64.as_str().to_owned());
            PluginToHost::AuthComplete {
                request_id,
                secrets,
                detail: Some(
                    "Authenticated personal Telegram MTProto session (auth key only; zero message bodies stored)"
                        .to_owned(),
                ),
            }
        }
        Err(err) => PluginToHost::AuthError {
            request_id,
            error: err,
            retryable: false,
        },
    }
}

fn matches_contact_query(
    name: &str,
    contact_id: &str,
    handle: Option<&str>,
    needle: Option<&str>,
) -> bool {
    match needle {
        Some(q) if !q.is_empty() => {
            name.to_ascii_lowercase().contains(q)
                || contact_id.to_ascii_lowercase().contains(q)
                || handle.is_some_and(|h| h.to_ascii_lowercase().contains(q))
        }
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_qr_login_url_as_base64url_nopad() {
        let url = format_qr_login_url(b"hello-tg-token");
        assert_eq!(url, "tg://login?token=aGVsbG8tdGctdG9rZW4");
    }

    #[test]
    fn maps_peer_ids_to_typed_conversation_ids() {
        assert_eq!(
            peer_id_to_conversation_id(PeerId::user_unchecked(42)),
            "user:42"
        );
        assert_eq!(
            peer_id_to_conversation_id(PeerId::chat_unchecked(777)),
            "group:-777"
        );
        assert_eq!(
            peer_id_to_conversation_id(PeerId::channel_unchecked(123456)),
            "channel:-1000000123456"
        );
    }
}
