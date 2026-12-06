use std::sync::Arc;

use async_trait::async_trait;
use emo_core::{MessageKind, SecretBytes, now_unix_ms};
use emo_webhook::{
    AckResponse, ConnectionProfile, ContentScope, RawWebhookRequest, VerifiedRequest,
    WebhookAdapter, WebhookCapability, WebhookEnvelope, WebhookEvent, WebhookRegistry,
    WebhookReject, opaque_ref, verify_hmac_sha256_hex, verify_timestamp,
};
use serde_json::{Map, Value, json};
use subtle::ConstantTimeEq;
use zeroize::{Zeroize, Zeroizing};

use crate::channel::InstagramChannel;
use crate::config::{InstagramConfig, InstagramInboundConfig, MAX_EVENTS_PER_REQUEST};

const ACK: &str = "{\"received\":true}";
const MAX_UPDATES_PER_REQUEST: usize = 1_024;
const MAX_TEXT_CHARS: usize = 1_000;
const MAX_TEXT_BYTES: usize = 16 * 1024;
const MAX_METADATA_BYTES: usize = 4_096;
const MAX_ATTACHMENTS: usize = 16;

/// Register the explicitly enabled Instagram callback profile and adapter with
/// the existing private Unix-socket webhook service. This does not create a
/// listener or any public endpoint.
pub fn register_webhook(
    registry: &mut WebhookRegistry,
    channel: &Arc<InstagramChannel>,
) -> Result<(), emo_core::EmoError> {
    let inbound = channel.config.inbound().ok_or_else(|| {
        emo_core::EmoError::InvalidInput("Instagram inbound is not enabled".into())
    })?;
    let mut profile =
        ConnectionProfile::new("instagram", "instagram", "professional_account", "meta_app");
    profile.enabled = true;
    profile.ingress.configured = inbound.ingress_configured();
    // This manifest describes operations implemented by the adapter, not a
    // live Meta authorization check. No scopes are claimed, and local readiness
    // still cannot prove account linkage, permissions, gateway reachability,
    // or delivery.
    profile.capabilities.verified = true;
    profile.capabilities.challenge = true;
    profile.capabilities.inbound_event = true;
    profile.capabilities.attachment_receive = inbound.attachment_receive_authorized();
    profile.signing_secret_env = Some(crate::config::ENV_APP_SECRET.into());
    registry.register_profile(profile)?;
    registry.register_adapter(
        "instagram",
        Arc::new(InstagramWebhookAdapter::new(
            channel.config.clone(),
            Arc::clone(&channel.inbound_state),
        )),
    )
}

pub(crate) struct InstagramWebhookAdapter {
    config: InstagramConfig,
    state: Arc<crate::inbound::InstagramInboundState>,
}

struct ReplyCandidate {
    event_type: String,
    message_ref: String,
    recipient_id: Zeroizing<String>,
    message_id: Zeroizing<String>,
}

/// Keep parsed provider JSON in memory only and overwrite every borrowed
/// string when the request has been normalized or rejected.
struct ZeroizingValue(Value);

impl Drop for ZeroizingValue {
    fn drop(&mut self) {
        zeroize_value(&mut self.0);
    }
}

fn zeroize_value(value: &mut Value) {
    match value {
        Value::String(value) => value.zeroize(),
        Value::Array(values) => values.iter_mut().for_each(zeroize_value),
        Value::Object(values) => {
            for (mut key, mut value) in std::mem::take(values) {
                key.zeroize();
                zeroize_value(&mut value);
            }
        }
        _ => {}
    }
}

struct NormalizedUpdate {
    event: WebhookEvent,
    reply: Option<ReplyCandidate>,
}

impl InstagramWebhookAdapter {
    fn new(config: InstagramConfig, state: Arc<crate::inbound::InstagramInboundState>) -> Self {
        Self { config, state }
    }

    fn inbound(&self) -> Result<&InstagramInboundConfig, WebhookReject> {
        self.config.inbound().ok_or(WebhookReject::Unavailable)
    }

    fn verify_challenge(
        &self,
        request: &RawWebhookRequest,
    ) -> Result<VerifiedRequest, WebhookReject> {
        if request.method != "GET" {
            return Err(WebhookReject::BadPayload);
        }
        // The request target is already zeroizing storage. Parse the query
        // in place instead of formatting the target into a URL: a parsed URL
        // keeps its query components in ordinary, non-zeroizing allocations.
        let target = request.target.as_str();
        let target = target.split('#').next().unwrap_or(target);
        let Some((_, query)) = target.split_once('?') else {
            return Err(WebhookReject::Unauthorized);
        };
        let mut mode: Option<Zeroizing<String>> = None;
        let mut verify_token: Option<Zeroizing<String>> = None;
        let mut challenge: Option<Zeroizing<String>> = None;
        for pair in query.split('&') {
            if pair.is_empty() {
                continue;
            }
            let (raw_key, raw_value) = pair.split_once('=').unwrap_or((pair, ""));
            let key = decode_query_component(raw_key)?;
            match key.as_str() {
                "hub.mode" if mode.is_none() => mode = Some(decode_query_component(raw_value)?),
                "hub.verify_token" if verify_token.is_none() => {
                    verify_token = Some(decode_query_component(raw_value)?);
                }
                "hub.challenge" if challenge.is_none() => {
                    challenge = Some(decode_query_component(raw_value)?);
                }
                "hub.mode" | "hub.verify_token" | "hub.challenge" => {
                    return Err(WebhookReject::BadPayload);
                }
                _ => {}
            }
        }
        if mode.as_ref().map(|mode| mode.as_str()) != Some("subscribe") {
            return Err(WebhookReject::Unauthorized);
        }
        let supplied = verify_token.ok_or(WebhookReject::Unauthorized)?;
        let expected = self.inbound()?.verify_token().as_bytes();
        if !constant_time_equal(expected, supplied.as_bytes()) {
            return Err(WebhookReject::Unauthorized);
        }
        let challenge = challenge.ok_or(WebhookReject::BadPayload)?;
        if challenge.is_empty() || challenge.len() > 256 || challenge.chars().any(char::is_control)
        {
            return Err(WebhookReject::BadPayload);
        }
        Ok(VerifiedRequest::Challenge {
            response: AckResponse::text(200, challenge.to_string()),
        })
    }

    fn verify_post(&self, request: &RawWebhookRequest) -> Result<VerifiedRequest, WebhookReject> {
        let inbound = self.inbound()?;
        if request.method != "POST" {
            return Err(WebhookReject::BadPayload);
        }
        if request.body.len() > inbound.max_body_bytes() {
            return Err(WebhookReject::BadPayload);
        }
        let content_type = request
            .header("content-type")
            .ok_or(WebhookReject::BadPayload)?;
        let content_type =
            std::str::from_utf8(content_type).map_err(|_| WebhookReject::BadPayload)?;
        if content_type
            .split(';')
            .next()
            .is_none_or(|value| !value.trim().eq_ignore_ascii_case("application/json"))
        {
            return Err(WebhookReject::BadPayload);
        }
        let signature = request
            .header("x-hub-signature-256")
            .ok_or(WebhookReject::Unauthorized)?;
        let signature = signature
            .strip_prefix(b"sha256=")
            .ok_or(WebhookReject::Unauthorized)?;
        verify_hmac_sha256_hex(
            inbound.app_secret().as_bytes(),
            request.body.as_bytes(),
            signature,
        )?;
        let root = ZeroizingValue(
            serde_json::from_slice(request.body.as_bytes())
                .map_err(|_| WebhookReject::BadPayload)?,
        );
        let root = &root.0;
        if root.get("object").and_then(Value::as_str) != Some("instagram") {
            return Err(WebhookReject::BadPayload);
        }
        let entries = root
            .get("entry")
            .and_then(Value::as_array)
            .filter(|entries| !entries.is_empty() && entries.len() <= MAX_EVENTS_PER_REQUEST)
            .ok_or(WebhookReject::BadPayload)?;
        let now = now_unix_ms();
        let max_skew = inbound
            .max_timestamp_skew()
            .as_millis()
            .min(i64::MAX as u128) as i64;
        let mut events = Vec::new();
        let mut staged_replies = Vec::new();
        let mut update_count = 0usize;
        let mut request_index = 0usize;
        for entry in entries {
            let account_id = entry
                .get("id")
                .and_then(Value::as_str)
                .ok_or(WebhookReject::BadPayload)?;
            if !inbound.allows_account(account_id) {
                return Err(WebhookReject::Unauthorized);
            }
            let entry_time = optional_timestamp(entry.get("time"))?
                .filter(|timestamp| *timestamp >= 0)
                .ok_or(WebhookReject::BadPayload)?;
            verify_timestamp(entry_time, now, max_skew)?;
            let messaging = entry
                .get("messaging")
                .and_then(Value::as_array)
                .ok_or(WebhookReject::BadPayload)?;
            update_count = update_count
                .checked_add(messaging.len())
                .ok_or(WebhookReject::BadPayload)?;
            if update_count > MAX_UPDATES_PER_REQUEST {
                return Err(WebhookReject::BadPayload);
            }
            for update in messaging {
                let normalized = self.normalize_update(
                    update,
                    account_id,
                    entry_time,
                    now,
                    max_skew,
                    request_index,
                )?;
                request_index = request_index
                    .checked_add(1)
                    .ok_or(WebhookReject::BadPayload)?;
                let Some(normalized) = normalized else {
                    continue;
                };
                if let Some(staged) = normalized.reply {
                    staged_replies.push(staged);
                }
                events.push(normalized.event);
                if events.len() > MAX_EVENTS_PER_REQUEST {
                    return Err(WebhookReject::BadPayload);
                }
            }
        }
        if events.is_empty() {
            return Ok(VerifiedRequest::Ignored {
                ack: AckResponse::json(200, ACK),
            });
        }
        // Stage raw reply candidates only after every account, timestamp, and
        // event in the request passed validation. The channel removes each item
        // as it enters its bounded queue and commits it after daemon acceptance.
        for candidate in staged_replies {
            self.state.stage_reply(
                &candidate.event_type,
                &candidate.message_ref,
                candidate.recipient_id.as_str(),
                candidate.message_id.as_str(),
            );
        }
        Ok(VerifiedRequest::Events {
            events,
            ack: AckResponse::json(200, ACK),
        })
    }

    fn normalize_update(
        &self,
        update: &Value,
        account_id: &str,
        entry_time: i64,
        received_at: i64,
        max_skew: i64,
        request_index: usize,
    ) -> Result<Option<NormalizedUpdate>, WebhookReject> {
        let update = update.as_object().ok_or(WebhookReject::BadPayload)?;
        let update_time = update_timestamp(update, entry_time, received_at, max_skew)?;
        let sender = required_id(update, "sender")?;
        let recipient = required_id(update, "recipient")?;
        if recipient != account_id {
            return Err(WebhookReject::Unauthorized);
        }
        let secret = self.inbound()?.app_secret().as_bytes();
        let sender_ref = opaque_ref(secret, "sender", &sender);
        let conversation_ref =
            opaque_ref(secret, "conversation", &format!("{account_id}:{sender}"));
        let recognized_count = ["message", "read", "postback", "referral", "reaction"]
            .iter()
            .filter(|key| update.contains_key(**key))
            .count();
        if recognized_count > 1 {
            return Err(WebhookReject::BadPayload);
        }

        let (
            event_type,
            raw_event_id,
            timestamp,
            kind,
            body,
            reply_mid,
            attachments,
            capabilities,
            staged,
        ) = if let Some(message) = update.get("message") {
            let message = message.as_object().ok_or(WebhookReject::BadPayload)?;
            let echo = optional_bool(message.get("is_echo"))?.unwrap_or(false);
            let unsupported = optional_bool(message.get("is_unsupported"))?.unwrap_or(false);
            let deleted = optional_bool(message.get("is_deleted"))?.unwrap_or(false);
            let mid = optional_message_id(message.get("mid"))?;
            let timestamp = match message.get("timestamp") {
                Some(value) => optional_timestamp(Some(value))?.ok_or(WebhookReject::BadPayload)?,
                None => update_time,
            };
            verify_timestamp(timestamp, received_at, max_skew)?;
            if echo || unsupported {
                return Ok(None);
            }
            let message_ref = mid.as_deref().map(|mid| opaque_ref(secret, "message", mid));
            if deleted {
                let mid = mid.ok_or(WebhookReject::BadPayload)?;
                (
                    "message.deleted",
                    Some(mid),
                    timestamp,
                    MessageKind::Unsupported,
                    SecretBytes::new(Vec::new()),
                    None,
                    Vec::new(),
                    vec![WebhookCapability::InboundEvent],
                    None,
                )
            } else {
                let text = optional_platform_text(message.get("text"), true)?
                    .filter(|text| !text.is_empty());
                let quick_reply = message
                    .get("quick_reply")
                    .map(normalize_quick_reply)
                    .transpose()?;
                let referral = message
                    .get("referral")
                    .map(|value| normalize_referral(value, true))
                    .transpose()?
                    .filter(|referral| !referral.is_empty());
                let admin_text =
                    optional_bounded_text(message.get("admin_text"), MAX_METADATA_BYTES, true)?;
                let handoff_reason =
                    optional_bounded_text(message.get("handoff_reason"), 128, false)?;
                let handoff = admin_text.is_some() || handoff_reason.is_some();
                let attachment_values = match message.get("attachments") {
                    None => None,
                    Some(value) => Some(value.as_array().ok_or(WebhookReject::BadPayload)?),
                };
                // Validate attachment shape even when metadata receive is disabled.
                // Default-off suppresses opaque metadata, not malformed input.
                let normalized_attachments = match attachment_values {
                    Some(values) if !values.is_empty() => {
                        normalize_attachments(secret, mid.as_deref(), values)?
                    }
                    _ => Vec::new(),
                };
                let attachments = if self.inbound()?.attachment_receive_authorized() {
                    normalized_attachments
                } else {
                    Vec::new()
                };
                let (reply_mid, story_id) = normalize_reply_to(message.get("reply_to"), secret)?;
                let mut metadata = Map::new();
                if let Some(story_id) = story_id {
                    metadata.insert("story_id".into(), Value::String(story_id));
                }
                if let Some(quick_reply) = quick_reply {
                    metadata.insert("quick_reply".into(), Value::Object(quick_reply));
                }
                if let Some(referral) = referral {
                    metadata.insert("referral".into(), Value::Object(referral));
                }
                if handoff {
                    let mut value = Map::new();
                    if let Some(admin_text) = admin_text {
                        value.insert("admin_text".into(), Value::String(admin_text));
                    }
                    if let Some(reason) = handoff_reason {
                        value.insert("handoff_reason".into(), Value::String(reason));
                    }
                    metadata.insert("handoff".into(), Value::Object(value));
                }
                let has_attachment_input =
                    attachment_values.is_some_and(|values| !values.is_empty());
                if has_attachment_input
                    && !self.inbound()?.attachment_receive_authorized()
                    && text.is_none()
                    && metadata.is_empty()
                {
                    return Ok(None);
                }
                let deliverable = text.is_some() || !attachments.is_empty() || !metadata.is_empty();
                if !deliverable {
                    if mid.is_none() {
                        return Ok(None);
                    }
                    (
                        "message.unsupported",
                        mid,
                        timestamp,
                        MessageKind::Unsupported,
                        SecretBytes::new(Vec::new()),
                        None,
                        Vec::new(),
                        vec![WebhookCapability::InboundEvent],
                        None,
                    )
                } else {
                    let event_type = if !metadata.contains_key("handoff") {
                        if metadata.contains_key("quick_reply") {
                            "message.quick_reply"
                        } else if text.is_some() {
                            "message.text"
                        } else if metadata.contains_key("story_id") {
                            "message.story_reply"
                        } else if !attachments.is_empty() {
                            "message.attachment"
                        } else if metadata.contains_key("referral") {
                            "message.referral"
                        } else {
                            "message.unsupported"
                        }
                    } else {
                        "message.handoff"
                    };
                    let kind = if text.is_some()
                        || metadata.contains_key("quick_reply")
                        || metadata.contains_key("handoff")
                    {
                        MessageKind::Text
                    } else if attachments
                        .first()
                        .and_then(|attachment| attachment.file_type.as_deref())
                        .is_some_and(|file_type| file_type.starts_with("image/"))
                    {
                        MessageKind::Image
                    } else if !attachments.is_empty() || metadata.contains_key("referral") {
                        MessageKind::File
                    } else {
                        MessageKind::Unsupported
                    };
                    let body = message_body(text, metadata)?;
                    let staged = mid.as_ref().map(|mid| ReplyCandidate {
                        event_type: event_type.into(),
                        message_ref: message_ref
                            .clone()
                            .unwrap_or_else(|| opaque_ref(secret, "message", mid)),
                        recipient_id: Zeroizing::new(sender.clone()),
                        message_id: Zeroizing::new(mid.clone()),
                    });
                    let mut capabilities = vec![WebhookCapability::InboundEvent];
                    if !attachments.is_empty() {
                        capabilities.push(WebhookCapability::AttachmentReceive);
                    }
                    (
                        event_type,
                        mid,
                        timestamp,
                        kind,
                        body,
                        reply_mid,
                        attachments,
                        capabilities,
                        staged,
                    )
                }
            }
        } else if let Some(read) = update.get("read") {
            let read = read.as_object().ok_or(WebhookReject::BadPayload)?;
            let mid = required_message_id(read.get("mid"))?;
            let message_ref = opaque_ref(secret, "message", &mid);
            let timestamp = update_time;
            (
                "message.read",
                Some(mid),
                timestamp,
                MessageKind::Unsupported,
                json_body(json!({ "message_ref": message_ref }))?,
                None,
                Vec::new(),
                vec![WebhookCapability::InboundEvent],
                None,
            )
        } else if let Some(postback) = update.get("postback") {
            let postback = postback.as_object().ok_or(WebhookReject::BadPayload)?;
            let payload = required_platform_text(postback.get("payload"), false)?;
            let title = optional_platform_text(postback.get("title"), true)?;
            let mid = optional_message_id(postback.get("mid"))?;
            let mut value = Map::new();
            value.insert("payload".into(), Value::String(payload));
            if let Some(title) = title {
                value.insert("title".into(), Value::String(title));
            }
            if let Some(mid) = &mid {
                value.insert(
                    "message_ref".into(),
                    Value::String(opaque_ref(secret, "message", mid)),
                );
            }
            let timestamp = update_time;
            (
                "message.postback",
                mid,
                timestamp,
                MessageKind::Text,
                json_body(Value::Object(value))?,
                None,
                Vec::new(),
                vec![WebhookCapability::InboundEvent],
                None,
            )
        } else if let Some(referral) = update.get("referral") {
            let mut referral = normalize_referral(referral, false)?;
            if referral.is_empty() {
                return Ok(None);
            }
            let mid = referral
                .remove("mid")
                .and_then(|value| value.as_str().map(str::to_owned));
            if let Some(mid) = &mid {
                referral.insert(
                    "message_ref".into(),
                    Value::String(opaque_ref(secret, "message", mid)),
                );
            }
            let timestamp = update_time;
            (
                "message.referral",
                mid,
                timestamp,
                MessageKind::Unsupported,
                json_body(Value::Object(referral))?,
                None,
                Vec::new(),
                vec![WebhookCapability::InboundEvent],
                None,
            )
        } else if let Some(reaction) = update.get("reaction") {
            let reaction = reaction.as_object().ok_or(WebhookReject::BadPayload)?;
            let mid = required_message_id(reaction.get("mid"))?;
            let action = required_bounded_text(reaction.get("action"), 32, false)?;
            if action != "react" && action != "unreact" {
                return Err(WebhookReject::BadPayload);
            }
            let reaction_name = optional_bounded_text(reaction.get("reaction"), 128, false)?;
            let emoji = optional_bounded_text(reaction.get("emoji"), 64, false)?;
            let mut value = Map::new();
            value.insert(
                "message_ref".into(),
                Value::String(opaque_ref(secret, "message", &mid)),
            );
            value.insert("action".into(), Value::String(action));
            if let Some(reaction_name) = reaction_name {
                value.insert("reaction".into(), Value::String(reaction_name));
            }
            if let Some(emoji) = emoji {
                value.insert("emoji".into(), Value::String(emoji));
            }
            let timestamp = update_time;
            (
                "message.reaction",
                Some(mid),
                timestamp,
                MessageKind::Unsupported,
                json_body(Value::Object(value))?,
                None,
                Vec::new(),
                vec![WebhookCapability::InboundEvent],
                None,
            )
        } else {
            return Ok(None);
        };

        let fallback_id = format!(
            "body:{request_index}:{}",
            emo_core::hash_bytes(body.as_bytes())
        );
        let event_material = raw_event_id.as_deref().unwrap_or(&fallback_id);
        let event_id = opaque_ref(
            secret,
            "event",
            &format!("{account_id}:{event_type}:{timestamp}:{event_material}"),
        );
        let message_ref = raw_event_id
            .as_deref()
            .map(|message_id| opaque_ref(secret, "message", message_id));
        let envelope = WebhookEnvelope {
            channel: "instagram".into(),
            connection_id: "instagram".into(),
            event_id,
            event_type: event_type.into(),
            occurred_at: timestamp,
            received_at,
            sender_ref: Some(sender_ref),
            conversation_ref: Some(conversation_ref),
            message_ref,
            content_scope: ContentScope::MemoryOnly,
            capabilities,
        };
        let mut event = WebhookEvent::new(envelope, body);
        event.kind = kind;
        event.reply_to = reply_mid;
        event.attachments = attachments;
        event.validate().map_err(|_| WebhookReject::BadPayload)?;
        Ok(Some(NormalizedUpdate {
            event,
            reply: staged,
        }))
    }
}

#[async_trait]
impl WebhookAdapter for InstagramWebhookAdapter {
    fn implemented_capabilities(&self) -> Vec<WebhookCapability> {
        let mut capabilities = vec![
            WebhookCapability::Challenge,
            WebhookCapability::InboundEvent,
        ];
        if self
            .config
            .inbound()
            .is_some_and(InstagramInboundConfig::attachment_receive_authorized)
        {
            capabilities.push(WebhookCapability::AttachmentReceive);
        }
        capabilities
    }

    fn request_body_limit(&self) -> Option<usize> {
        self.config
            .inbound()
            .map(InstagramInboundConfig::max_body_bytes)
    }

    fn dedup_config(&self) -> Option<emo_webhook::DedupConfig> {
        self.config
            .inbound()
            .map(|inbound| emo_webhook::DedupConfig {
                capacity: inbound.dedup_capacity(),
                ttl: inbound.dedup_ttl(),
            })
    }

    async fn verify(
        &self,
        request: &RawWebhookRequest,
        profile: &ConnectionProfile,
    ) -> Result<VerifiedRequest, WebhookReject> {
        if profile.channel != "instagram"
            || profile.connection_id != "instagram"
            || !profile.enabled
            || profile.signing_secret_env.as_deref() != Some(crate::config::ENV_APP_SECRET)
        {
            return Err(WebhookReject::Unauthorized);
        }
        match request.method.as_str() {
            "GET" => self.verify_challenge(request),
            "POST" => self.verify_post(request),
            _ => Err(WebhookReject::BadPayload),
        }
    }
}

fn required_id(update: &Map<String, Value>, key: &str) -> Result<String, WebhookReject> {
    let value = update
        .get(key)
        .and_then(Value::as_object)
        .and_then(|value| value.get("id"))
        .and_then(Value::as_str)
        .ok_or(WebhookReject::BadPayload)?;
    validate_identifier(value, 128)?;
    Ok(value.to_owned())
}

fn validate_identifier(value: &str, max_bytes: usize) -> Result<(), WebhookReject> {
    if crate::identifier::is_valid_identifier(value, max_bytes) {
        Ok(())
    } else {
        Err(WebhookReject::BadPayload)
    }
}

fn required_message_id(value: Option<&Value>) -> Result<String, WebhookReject> {
    let value = value
        .and_then(Value::as_str)
        .ok_or(WebhookReject::BadPayload)?;
    if value.is_empty()
        || value.len() > 512
        || value
            .bytes()
            .any(|byte| byte.is_ascii_control() || byte.is_ascii_whitespace())
    {
        return Err(WebhookReject::BadPayload);
    }
    Ok(value.to_owned())
}

fn optional_message_id(value: Option<&Value>) -> Result<Option<String>, WebhookReject> {
    value
        .map(|value| required_message_id(Some(value)))
        .transpose()
}

fn required_platform_text(
    value: Option<&Value>,
    allow_empty: bool,
) -> Result<String, WebhookReject> {
    let value = required_bounded_text(value, MAX_TEXT_BYTES, allow_empty)?;
    if value.chars().count() > MAX_TEXT_CHARS {
        return Err(WebhookReject::BadPayload);
    }
    Ok(value)
}

fn optional_platform_text(
    value: Option<&Value>,
    allow_empty: bool,
) -> Result<Option<String>, WebhookReject> {
    value
        .map(|value| required_platform_text(Some(value), allow_empty))
        .transpose()
}

fn required_bounded_text(
    value: Option<&Value>,
    max_bytes: usize,
    allow_empty: bool,
) -> Result<String, WebhookReject> {
    let value = value
        .and_then(Value::as_str)
        .ok_or(WebhookReject::BadPayload)?;
    if (!allow_empty && value.is_empty())
        || value.len() > max_bytes
        || value
            .chars()
            .any(|character| character.is_control() && !matches!(character, '\n' | '\r' | '\t'))
    {
        return Err(WebhookReject::BadPayload);
    }
    Ok(value.to_owned())
}

fn optional_bounded_text(
    value: Option<&Value>,
    max_bytes: usize,
    allow_empty: bool,
) -> Result<Option<String>, WebhookReject> {
    value
        .map(|value| required_bounded_text(Some(value), max_bytes, allow_empty))
        .transpose()
}

fn optional_timestamp(value: Option<&Value>) -> Result<Option<i64>, WebhookReject> {
    value
        .map(|value| {
            value
                .as_i64()
                .filter(|timestamp| *timestamp >= 0)
                .ok_or(WebhookReject::BadPayload)
        })
        .transpose()
}

fn optional_bool(value: Option<&Value>) -> Result<Option<bool>, WebhookReject> {
    value
        .map(|value| value.as_bool().ok_or(WebhookReject::BadPayload))
        .transpose()
}

fn update_timestamp(
    update: &Map<String, Value>,
    entry_time: i64,
    received_at: i64,
    max_skew: i64,
) -> Result<i64, WebhookReject> {
    let timestamp = optional_timestamp(update.get("timestamp"))?.unwrap_or(entry_time);
    verify_timestamp(timestamp, received_at, max_skew)?;
    Ok(timestamp)
}

fn normalize_reply_to(
    value: Option<&Value>,
    secret: &[u8],
) -> Result<(Option<String>, Option<String>), WebhookReject> {
    let Some(value) = value else {
        return Ok((None, None));
    };
    let value = value.as_object().ok_or(WebhookReject::BadPayload)?;
    let mid = optional_message_id(value.get("mid"))?;
    let story = match value.get("story") {
        None => None,
        Some(value) => {
            let story = value.as_object().ok_or(WebhookReject::BadPayload)?;
            let story_id = optional_bounded_text(story.get("id"), 512, false)?;
            if story.get("url").is_some_and(|url| {
                optional_bounded_text(Some(url), MAX_METADATA_BYTES, false).is_err()
            }) {
                return Err(WebhookReject::BadPayload);
            }
            story_id
        }
    };
    if mid.is_some() && story.is_some() {
        return Err(WebhookReject::BadPayload);
    }
    if mid.is_none() && story.is_none() {
        return Err(WebhookReject::BadPayload);
    }
    Ok((mid.map(|mid| opaque_ref(secret, "message", &mid)), story))
}

fn normalize_quick_reply(value: &Value) -> Result<Map<String, Value>, WebhookReject> {
    let value = value.as_object().ok_or(WebhookReject::BadPayload)?;
    let payload = required_platform_text(value.get("payload"), false)?;
    Ok(Map::from_iter([(
        "payload".to_owned(),
        Value::String(payload),
    )]))
}

fn normalize_referral(value: &Value, nested: bool) -> Result<Map<String, Value>, WebhookReject> {
    let value = value.as_object().ok_or(WebhookReject::BadPayload)?;
    let mut normalized = Map::new();
    for field in ["mid", "ref", "ad_id", "source", "type"] {
        if let Some(value) = optional_bounded_text(value.get(field), MAX_METADATA_BYTES, false)? {
            normalized.insert(field.to_owned(), Value::String(value));
        }
    }
    if let Some(product) = value.get("product") {
        let product = product.as_object().ok_or(WebhookReject::BadPayload)?;
        if let Some(id) = optional_bounded_text(product.get("id"), 512, false)? {
            normalized.insert("product".into(), json!({ "id": id }));
        }
    }
    if let Some(context) = value.get("ads_context_data") {
        let context = context.as_object().ok_or(WebhookReject::BadPayload)?;
        let mut context_value = Map::new();
        if let Some(value) =
            optional_bounded_text(context.get("ad_title"), MAX_METADATA_BYTES, false)?
        {
            context_value.insert("ad_title".into(), Value::String(value));
        }
        // Clicked media URLs can carry signed access capabilities. Validate
        // their shape, but never copy them into normalized event metadata.
        for field in ["photo_url", "video_url"] {
            let _ = optional_bounded_text(context.get(field), MAX_METADATA_BYTES, false)?;
        }
        if !context_value.is_empty() {
            normalized.insert("ads_context_data".into(), Value::Object(context_value));
        }
    }
    if nested {
        normalized.remove("mid");
    }
    Ok(normalized)
}

fn message_body(
    text: Option<String>,
    metadata: Map<String, Value>,
) -> Result<SecretBytes, WebhookReject> {
    if metadata.is_empty() {
        return Ok(text.map_or_else(|| SecretBytes::new(Vec::new()), SecretBytes::from_text));
    }
    let mut value = metadata;
    if let Some(text) = text {
        value.insert("text".into(), Value::String(text));
    }
    json_body(Value::Object(value))
}

fn json_body(value: Value) -> Result<SecretBytes, WebhookReject> {
    let value = ZeroizingValue(value);
    let bytes = serde_json::to_vec(&value.0).map_err(|_| WebhookReject::BadPayload)?;
    if bytes.len() > MAX_METADATA_BYTES {
        return Err(WebhookReject::BadPayload);
    }
    Ok(SecretBytes::new(bytes))
}

fn normalize_attachments(
    secret: &[u8],
    message_id: Option<&str>,
    values: &[Value],
) -> Result<Vec<emo_core::AttachmentRef>, WebhookReject> {
    if values.is_empty() || values.len() > MAX_ATTACHMENTS {
        return Err(WebhookReject::BadPayload);
    }
    let message_id = message_id.ok_or(WebhookReject::BadPayload)?;
    values
        .iter()
        .enumerate()
        .map(|(index, value)| {
            let value = value.as_object().ok_or(WebhookReject::BadPayload)?;
            let attachment_type = value
                .get("type")
                .and_then(Value::as_str)
                .ok_or(WebhookReject::BadPayload)?;
            if !value.get("payload").is_some_and(Value::is_object) {
                return Err(WebhookReject::BadPayload);
            }
            let file_type = match attachment_type {
                "image" => "image/*",
                "video" => "video/*",
                "audio" => "audio/*",
                "file" => "application/octet-stream",
                "share" => "application/x-instagram-share",
                "story_mention" => "application/x-instagram-story-mention",
                "ig_reel" | "reel" => "application/x-instagram-reel",
                _ => return Err(WebhookReject::BadPayload),
            };
            Ok(emo_core::AttachmentRef {
                file_key: opaque_ref(
                    secret,
                    "attachment",
                    &format!("{message_id}:{attachment_type}:{index}"),
                ),
                file_name: None,
                message_id: opaque_ref(secret, "message", message_id),
                file_type: Some(file_type.into()),
            })
        })
        .collect()
}

fn constant_time_equal(expected: &[u8], supplied: &[u8]) -> bool {
    expected.len() == supplied.len() && bool::from(expected.ct_eq(supplied))
}

/// Percent-decode one query component into zeroizing storage. The decoded
/// bytes never live in an ordinary, non-zeroizing buffer, so a provider verify
/// token cannot survive in freed memory.
fn decode_query_component(raw: &str) -> Result<Zeroizing<String>, WebhookReject> {
    let bytes = raw.as_bytes();
    let mut decoded = Zeroizing::new(Vec::with_capacity(bytes.len()));
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' => {
                let high = bytes
                    .get(index + 1)
                    .copied()
                    .and_then(hex_digit)
                    .ok_or(WebhookReject::BadPayload)?;
                let low = bytes
                    .get(index + 2)
                    .copied()
                    .and_then(hex_digit)
                    .ok_or(WebhookReject::BadPayload)?;
                decoded.push((high << 4) | low);
                index += 3;
            }
            b'+' => {
                decoded.push(b' ');
                index += 1;
            }
            byte => {
                decoded.push(byte);
                index += 1;
            }
        }
    }
    let decoded = std::mem::take(&mut *decoded);
    match String::from_utf8(decoded) {
        Ok(text) => Ok(Zeroizing::new(text)),
        Err(error) => {
            let mut bytes = error.into_bytes();
            bytes.zeroize();
            Err(WebhookReject::BadPayload)
        }
    }
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::InstagramInboundConfig;

    fn adapter() -> InstagramWebhookAdapter {
        let inbound = InstagramInboundConfig::new(
            "fixture-secret",
            "fixture-verify",
            vec!["account-1".into()],
        )
        .unwrap();
        let config = InstagramConfig::new("page-1", "fixture-token", vec!["igsid-1".into()], true)
            .unwrap()
            .with_inbound(inbound);
        InstagramWebhookAdapter::new(
            config,
            Arc::new(crate::inbound::InstagramInboundState::new(
                4,
                std::time::Duration::from_secs(60),
            )),
        )
    }

    fn adapter_with_attachments() -> InstagramWebhookAdapter {
        let inbound = InstagramInboundConfig::new(
            "fixture-secret",
            "fixture-verify",
            vec!["account-1".into()],
        )
        .unwrap()
        .with_attachment_receive_authorized(true);
        let config = InstagramConfig::new("page-1", "fixture-token", vec!["igsid-1".into()], true)
            .unwrap()
            .with_inbound(inbound);
        InstagramWebhookAdapter::new(
            config,
            Arc::new(crate::inbound::InstagramInboundState::new(
                4,
                std::time::Duration::from_secs(60),
            )),
        )
    }

    fn profile() -> ConnectionProfile {
        let mut profile =
            ConnectionProfile::new("instagram", "instagram", "professional_account", "meta_app");
        profile.enabled = true;
        profile.signing_secret_env = Some(crate::config::ENV_APP_SECRET.into());
        profile
    }

    /// The configured allowlist and the inbound webhook must accept exactly the
    /// same identifiers. An identifier that can arrive inbound but cannot be
    /// configured - or the other way round - makes a conversation unreachable.
    #[test]
    fn configuration_and_inbound_normalization_share_one_identifier_grammar() {
        use crate::config::normalize_recipient_id;
        use crate::identifier::MAX_IDENTIFIER_BYTES;

        for value in [
            "17841400000000001",
            "igsid-abc_1",
            "igsid.with.dots",
            "a",
            "",
            ".",
            "..",
            "igsid with space",
            "igsid/../other",
            "igsid\u{0}",
            "IGSID\u{00e9}",
        ] {
            assert_eq!(
                normalize_recipient_id(value).is_ok(),
                validate_identifier(value, MAX_IDENTIFIER_BYTES).is_ok(),
                "the configured and inbound identifier grammars disagree for {value:?}"
            );
        }
    }

    fn request(
        method: &str,
        target: &str,
        body: &[u8],
        signature: Option<String>,
    ) -> RawWebhookRequest {
        let mut headers = std::collections::HashMap::new();
        headers.insert(
            "content-type".into(),
            SecretBytes::from_text("application/json"),
        );
        if let Some(signature) = signature {
            headers.insert(
                "x-hub-signature-256".into(),
                SecretBytes::from_text(signature),
            );
        }
        RawWebhookRequest {
            method: method.into(),
            target: zeroize::Zeroizing::new(target.to_owned()),
            headers,
            body: SecretBytes::new(body.to_vec()),
        }
    }

    fn signature(body: &[u8]) -> String {
        use hmac::{Hmac, Mac};

        let mut mac = Hmac::<sha2::Sha256>::new_from_slice(b"fixture-secret").unwrap();
        mac.update(body);
        format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
    }

    fn signed_body(message: Value) -> Vec<u8> {
        serde_json::to_vec(&json!({
            "object": "instagram",
            "entry": [{
                "id": "account-1",
                "time": now_unix_ms(),
                "messaging": [{
                    "sender": { "id": "igsid-1" },
                    "recipient": { "id": "account-1" },
                    "timestamp": now_unix_ms(),
                    "message": message
                }]
            }]
        }))
        .unwrap()
    }

    async fn verify_message(adapter: &InstagramWebhookAdapter, message: Value) -> VerifiedRequest {
        let body = signed_body(message);
        adapter
            .verify(
                &request(
                    "POST",
                    "/v1/webhooks/instagram/instagram",
                    &body,
                    Some(signature(&body)),
                ),
                &profile(),
            )
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn verifies_raw_body_signature_and_normalizes_text_without_raw_ids() {
        let body = signed_body(json!({ "mid": "mid.fixture", "text": "synthetic" }));
        let result = adapter()
            .verify(
                &request(
                    "POST",
                    "/v1/webhooks/instagram/instagram",
                    &body,
                    Some(signature(&body)),
                ),
                &profile(),
            )
            .await
            .unwrap();
        let VerifiedRequest::Events { events, .. } = result else {
            panic!("expected normalized event");
        };
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].envelope.event_type, "message.text");
        assert!(
            events[0]
                .envelope
                .message_ref
                .as_ref()
                .unwrap()
                .starts_with("opaque_")
        );
        assert_eq!(events[0].body.as_bytes(), b"synthetic");
        assert!(!format!("{:?}", events[0]).contains("synthetic"));
        assert!(!format!("{:?}", events[0]).contains("igsid-1"));
    }

    #[test]
    fn identical_midless_updates_in_one_request_have_distinct_dedupe_ids() {
        let adapter = adapter();
        let update = json!({
            "sender": { "id": "igsid-1" },
            "recipient": { "id": "account-1" },
            "message": { "admin_text": "synthetic admin context" }
        });
        let first = adapter
            .normalize_update(
                &update,
                "account-1",
                now_unix_ms(),
                now_unix_ms(),
                300_000,
                0,
            )
            .unwrap()
            .unwrap();
        let second = adapter
            .normalize_update(
                &update,
                "account-1",
                now_unix_ms(),
                now_unix_ms(),
                300_000,
                1,
            )
            .unwrap()
            .unwrap();
        assert_ne!(
            first.event.envelope.event_id,
            second.event.envelope.event_id
        );
    }

    #[tokio::test]
    async fn multiline_text_is_preserved_but_unsafe_controls_are_rejected() {
        let VerifiedRequest::Events { events, .. } = verify_message(
            &adapter(),
            json!({ "mid": "mid.multiline", "text": "first line\nsecond\tline\r\n" }),
        )
        .await
        else {
            panic!("expected multiline text event");
        };
        assert_eq!(events[0].body.as_bytes(), b"first line\nsecond\tline\r\n");
        let invalid = signed_body(json!({ "mid": "mid.control", "text": "unsafe\u{0000}control" }));
        assert_eq!(
            adapter()
                .verify(
                    &request(
                        "POST",
                        "/v1/webhooks/instagram/instagram",
                        &invalid,
                        Some(signature(&invalid)),
                    ),
                    &profile(),
                )
                .await
                .unwrap_err(),
            WebhookReject::BadPayload
        );
    }

    #[tokio::test]
    async fn malformed_optional_flags_and_timestamps_reject_the_whole_request() {
        for message in [
            json!({ "mid": "mid.bad-echo", "is_echo": "true", "text": "synthetic" }),
            json!({ "mid": "mid.bad-deleted", "is_deleted": 1 }),
            json!({ "mid": "mid.bad-time", "timestamp": "not-a-time", "text": "synthetic" }),
        ] {
            let body = signed_body(message);
            assert_eq!(
                adapter()
                    .verify(
                        &request(
                            "POST",
                            "/v1/webhooks/instagram/instagram",
                            &body,
                            Some(signature(&body)),
                        ),
                        &profile(),
                    )
                    .await
                    .unwrap_err(),
                WebhookReject::BadPayload
            );
        }
    }

    #[tokio::test]
    async fn rejects_message_text_over_platform_character_limit() {
        let body = signed_body(json!({
            "mid": "mid.long-text",
            "text": "é".repeat(MAX_TEXT_CHARS + 1)
        }));
        assert_eq!(
            adapter()
                .verify(
                    &request(
                        "POST",
                        "/v1/webhooks/instagram/instagram",
                        &body,
                        Some(signature(&body)),
                    ),
                    &profile(),
                )
                .await
                .unwrap_err(),
            WebhookReject::BadPayload
        );
    }

    #[tokio::test]
    async fn rejects_missing_and_invalid_signatures_and_wrong_accounts() {
        let now = now_unix_ms();
        let body = serde_json::to_vec(&json!({
            "object": "instagram",
            "entry": [{ "id": "account-1", "time": now, "messaging": [] }]
        }))
        .unwrap();
        assert_eq!(
            adapter()
                .verify(
                    &request("POST", "/v1/webhooks/instagram/instagram", &body, None),
                    &profile(),
                )
                .await
                .unwrap_err(),
            WebhookReject::Unauthorized
        );
        assert_eq!(
            adapter()
                .verify(
                    &request(
                        "POST",
                        "/v1/webhooks/instagram/instagram",
                        &body,
                        Some("sha256=00".into()),
                    ),
                    &profile(),
                )
                .await
                .unwrap_err(),
            WebhookReject::Unauthorized
        );
        let wrong = serde_json::to_vec(&json!({
            "object": "instagram",
            "entry": [{ "id": "other", "time": now, "messaging": [] }]
        }))
        .unwrap();
        assert_eq!(
            adapter()
                .verify(
                    &request(
                        "POST",
                        "/v1/webhooks/instagram/instagram",
                        &wrong,
                        Some(signature(&wrong)),
                    ),
                    &profile(),
                )
                .await
                .unwrap_err(),
            WebhookReject::Unauthorized
        );
    }

    #[tokio::test]
    async fn challenge_verification_is_exact_and_constant_time_helper_is_length_safe() {
        let target = "/v1/webhooks/instagram/instagram?hub.mode=subscribe&hub.verify_token=fixture-verify&hub.challenge=fixture-challenge";
        let result = adapter()
            .verify(&request("GET", target, b"", None), &profile())
            .await
            .unwrap();
        let VerifiedRequest::Challenge { response } = result else {
            panic!("expected challenge");
        };
        assert_eq!(response.body.as_bytes(), b"fixture-challenge");
        assert!(constant_time_equal(b"abc", b"abc"));
        assert!(!constant_time_equal(b"abc", b"abd"));
        assert!(!constant_time_equal(b"abc", b"ab"));

        for invalid in [
            "/v1/webhooks/instagram/instagram?hub.mode=subscribe&hub.verify_token=wrong&hub.challenge=fixture-challenge",
            "/v1/webhooks/instagram/instagram?hub.mode=unsubscribe&hub.verify_token=fixture-verify&hub.challenge=fixture-challenge",
            "/v1/webhooks/instagram/instagram?hub.mode=subscribe&hub.verify_token=fixture-verify&hub.verify_token=fixture-verify&hub.challenge=fixture-challenge",
            "/v1/webhooks/instagram/instagram?hub.mode=subscribe&hub.verify_token=fixture-verify",
        ] {
            assert!(matches!(
                adapter()
                    .verify(&request("GET", invalid, b"", None), &profile())
                    .await,
                Err(WebhookReject::Unauthorized | WebhookReject::BadPayload)
            ));
        }
    }

    #[tokio::test]
    async fn challenge_query_components_are_decoded_without_leaking_the_token() {
        let inbound = InstagramInboundConfig::new(
            "fixture-secret",
            "fixture+verify",
            vec!["account-1".into()],
        )
        .unwrap();
        let config = InstagramConfig::new("page-1", "fixture-token", vec!["igsid-1".into()], true)
            .unwrap()
            .with_inbound(inbound);
        let adapter = InstagramWebhookAdapter::new(
            config,
            Arc::new(crate::inbound::InstagramInboundState::new(
                4,
                std::time::Duration::from_secs(60),
            )),
        );

        // The verify token is percent-encoded on the wire and the challenge is
        // encoded too; both are decoded before the comparison.
        let target = "/v1/webhooks/instagram/instagram?hub.mode=subscribe&hub.verify_token=fixture%2Bverify&hub.challenge=fixture%2Dchallenge";
        let VerifiedRequest::Challenge { response } = adapter
            .verify(&request("GET", target, b"", None), &profile())
            .await
            .unwrap()
        else {
            panic!("expected challenge");
        };
        assert_eq!(response.body.as_bytes(), b"fixture-challenge");

        // A `+` decodes to a space, so the unencoded form must not match.
        assert_eq!(
            adapter
                .verify(
                    &request(
                        "GET",
                        "/v1/webhooks/instagram/instagram?hub.mode=subscribe&hub.verify_token=fixture+verify&hub.challenge=fixture-challenge",
                        b"",
                        None,
                    ),
                    &profile(),
                )
                .await
                .unwrap_err(),
            WebhookReject::Unauthorized
        );

        // A malformed percent escape is a bad payload, not an authorization
        // failure.
        assert_eq!(
            adapter
                .verify(
                    &request(
                        "GET",
                        "/v1/webhooks/instagram/instagram?hub.mode=subscribe&hub.verify_token=fixture%2Bverify&hub.challenge=%zz",
                        b"",
                        None,
                    ),
                    &profile(),
                )
                .await
                .unwrap_err(),
            WebhookReject::BadPayload
        );

        // A target without a query string carries no verifiable challenge.
        assert_eq!(
            adapter
                .verify(
                    &request("GET", "/v1/webhooks/instagram/instagram", b"", None,),
                    &profile(),
                )
                .await
                .unwrap_err(),
            WebhookReject::Unauthorized
        );
    }

    #[tokio::test]
    async fn content_type_body_and_structural_limits_fail_closed() {
        let body = signed_body(json!({ "mid": "mid.limit", "text": "synthetic" }));
        let wrong_type = RawWebhookRequest {
            headers: std::collections::HashMap::from([(
                "content-type".into(),
                SecretBytes::from_text("text/plain"),
            )]),
            ..request(
                "POST",
                "/v1/webhooks/instagram/instagram",
                &body,
                Some(signature(&body)),
            )
        };
        assert_eq!(
            adapter().verify(&wrong_type, &profile()).await.unwrap_err(),
            WebhookReject::BadPayload
        );

        let oversized = vec![b'x'; crate::config::DEFAULT_MAX_BODY_BYTES + 1];
        assert_eq!(
            adapter()
                .verify(
                    &request(
                        "POST",
                        "/v1/webhooks/instagram/instagram",
                        &oversized,
                        Some(signature(&oversized)),
                    ),
                    &profile(),
                )
                .await
                .unwrap_err(),
            WebhookReject::BadPayload
        );
        assert_eq!(
            adapter()
                .verify(
                    &request(
                        "POST",
                        "/v1/webhooks/instagram/instagram",
                        b"not-json",
                        Some(signature(b"not-json")),
                    ),
                    &profile(),
                )
                .await
                .unwrap_err(),
            WebhookReject::BadPayload
        );

        let mut too_many_entries = json!({
            "object": "instagram",
            "entry": (0..=MAX_EVENTS_PER_REQUEST)
                .map(|_| json!({ "id": "account-1", "time": now_unix_ms(), "messaging": [] }))
                .collect::<Vec<_>>()
        });
        let entry_body = serde_json::to_vec(&too_many_entries).unwrap();
        assert_eq!(
            adapter()
                .verify(
                    &request(
                        "POST",
                        "/v1/webhooks/instagram/instagram",
                        &entry_body,
                        Some(signature(&entry_body)),
                    ),
                    &profile(),
                )
                .await
                .unwrap_err(),
            WebhookReject::BadPayload
        );

        let update = json!({
            "sender": { "id": "igsid-1" },
            "recipient": { "id": "account-1" },
            "timestamp": now_unix_ms(),
            "message": { "mid": "mid.limit", "text": "synthetic" }
        });
        too_many_entries["entry"][0]["messaging"] =
            Value::Array((0..1_025).map(|_| update.clone()).collect());
        let update_body = serde_json::to_vec(&too_many_entries).unwrap();
        assert_eq!(
            adapter()
                .verify(
                    &request(
                        "POST",
                        "/v1/webhooks/instagram/instagram",
                        &update_body,
                        Some(signature(&update_body)),
                    ),
                    &profile(),
                )
                .await
                .unwrap_err(),
            WebhookReject::BadPayload
        );
    }

    #[tokio::test]
    async fn echoes_and_unsupported_messages_are_acknowledged_without_events() {
        for message in [
            json!({ "mid": "mid.echo", "is_echo": true, "text": "synthetic" }),
            json!({ "mid": "mid.unsupported", "is_unsupported": true }),
        ] {
            assert!(matches!(
                verify_message(&adapter(), message).await,
                VerifiedRequest::Ignored { .. }
            ));
        }
    }

    #[tokio::test]
    async fn attachment_metadata_is_default_off_and_opt_in_preserves_reply_and_types() {
        let message = json!({
            "mid": "mid.attachment",
            "attachments": [{ "type": "image", "payload": { "url": "https://example.invalid/fixture" } }],
            "reply_to": { "mid": "mid.parent" }
        });
        assert!(matches!(
            verify_message(&adapter(), message.clone()).await,
            VerifiedRequest::Ignored { .. }
        ));
        let malformed = signed_body(json!({
            "mid": "mid.malformed-attachment",
            "attachments": [{ "type": "image", "payload": null }]
        }));
        assert_eq!(
            adapter()
                .verify(
                    &request(
                        "POST",
                        "/v1/webhooks/instagram/instagram",
                        &malformed,
                        Some(signature(&malformed)),
                    ),
                    &profile(),
                )
                .await
                .unwrap_err(),
            WebhookReject::BadPayload
        );
        let VerifiedRequest::Events { events, .. } =
            verify_message(&adapter_with_attachments(), message).await
        else {
            panic!("expected attachment event");
        };
        assert_eq!(events[0].envelope.event_type, "message.attachment");
        assert_eq!(events[0].kind, MessageKind::Image);
        assert_eq!(events[0].attachments.len(), 1);
        assert!(events[0].reply_to.as_ref().unwrap().starts_with("opaque_"));
        assert!(!format!("{:?}", events[0]).contains("example.invalid"));
    }

    #[tokio::test]
    async fn text_and_attachment_metadata_are_both_preserved_when_authorized() {
        let message = json!({
            "mid": "mid.mixed",
            "text": "synthetic",
            "attachments": [{ "type": "file", "payload": {} }]
        });
        let VerifiedRequest::Events { events, .. } =
            verify_message(&adapter_with_attachments(), message).await
        else {
            panic!("expected mixed event");
        };
        assert_eq!(events[0].envelope.event_type, "message.text");
        assert_eq!(events[0].body.as_bytes(), b"synthetic");
        assert_eq!(events[0].attachments.len(), 1);
    }

    #[tokio::test]
    async fn quick_reply_referral_handoff_and_story_reply_are_memory_only_metadata() {
        let message = json!({
            "mid": "mid.context",
            "text": "synthetic",
            "quick_reply": { "payload": "fixture-payload" },
            "referral": { "ref": "fixture-ref", "source": "ADS" },
            "admin_text": "fixture-admin",
            "handoff_reason": "human_requested",
            "reply_to": { "story": { "id": "story-1", "url": "https://example.invalid/story" } }
        });
        let VerifiedRequest::Events { events, .. } = verify_message(&adapter(), message).await
        else {
            panic!("expected context event");
        };
        assert_eq!(events[0].envelope.event_type, "message.handoff");
        assert!(events[0].reply_to.is_none());
        let body = std::str::from_utf8(events[0].body.as_bytes()).unwrap();
        assert!(body.contains("fixture-payload"));
        assert!(body.contains("fixture-ref"));
        assert!(body.contains("fixture-admin"));
        assert!(body.contains("human_requested"));
        assert!(body.contains("story-1"));
        assert!(!body.contains("example.invalid"));
        assert!(!format!("{:?}", events[0]).contains("fixture-admin"));
    }

    #[tokio::test]
    async fn reaction_and_unreact_preserve_documented_fields() {
        for (action, reaction, emoji) in
            [("react", Some("love"), Some("❤️")), ("unreact", None, None)]
        {
            let now = now_unix_ms();
            let mut value = json!({
                "action": action,
                "mid": "mid.reaction"
            });
            if let Some(reaction) = reaction {
                value["reaction"] = json!(reaction);
            }
            if let Some(emoji) = emoji {
                value["emoji"] = json!(emoji);
            }
            let body = serde_json::to_vec(&json!({
                "object": "instagram",
                "entry": [{
                    "id": "account-1",
                    "time": now,
                    "messaging": [{
                        "sender": { "id": "igsid-1" },
                        "recipient": { "id": "account-1" },
                        "timestamp": now,
                        "reaction": value
                    }]
                }]
            }))
            .unwrap();
            let VerifiedRequest::Events { events, .. } = adapter()
                .verify(
                    &request(
                        "POST",
                        "/v1/webhooks/instagram/instagram",
                        &body,
                        Some(signature(&body)),
                    ),
                    &profile(),
                )
                .await
                .unwrap()
            else {
                panic!("expected reaction event");
            };
            assert_eq!(events[0].envelope.event_type, "message.reaction");
            let body = std::str::from_utf8(events[0].body.as_bytes()).unwrap();
            assert!(body.contains(action));
            assert!(body.contains("message_ref"));
            assert!(!body.contains("mid.reaction"));
        }
    }

    #[tokio::test]
    async fn documented_non_text_events_are_normalized_without_provider_identifiers() {
        let now = now_unix_ms();
        for (update, event_type, expected_body) in [
            (
                json!({ "read": { "mid": "mid.read" } }),
                "message.read",
                "message_ref",
            ),
            (
                json!({ "message": { "mid": "mid.deleted", "is_deleted": true } }),
                "message.deleted",
                "",
            ),
            (
                json!({
                    "postback": {
                        "mid": "mid.postback",
                        "payload": "fixture-payload",
                        "title": "fixture-title"
                    }
                }),
                "message.postback",
                "fixture-payload",
            ),
            (
                json!({
                    "referral": { "mid": "mid.referral", "ref": "fixture-ref", "source": "ADS" }
                }),
                "message.referral",
                "fixture-ref",
            ),
            (
                json!({
                    "message": {
                        "mid": "mid.story",
                        "reply_to": { "story": { "id": "story-1", "url": "https://example.invalid/story" } }
                    }
                }),
                "message.story_reply",
                "story-1",
            ),
        ] {
            let mut update = update;
            update["sender"] = json!({ "id": "igsid-1" });
            update["recipient"] = json!({ "id": "account-1" });
            update["timestamp"] = json!(now);
            let body = serde_json::to_vec(&json!({
                "object": "instagram",
                "entry": [{
                    "id": "account-1",
                    "time": now,
                    "messaging": [update]
                }]
            }))
            .unwrap();
            let VerifiedRequest::Events { events, .. } = adapter()
                .verify(
                    &request(
                        "POST",
                        "/v1/webhooks/instagram/instagram",
                        &body,
                        Some(signature(&body)),
                    ),
                    &profile(),
                )
                .await
                .unwrap()
            else {
                panic!("expected normalized event");
            };
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].envelope.event_type, event_type);
            let normalized = std::str::from_utf8(events[0].body.as_bytes()).unwrap();
            if expected_body.is_empty() {
                assert!(normalized.is_empty());
            } else {
                assert!(normalized.contains(expected_body));
            }
            for raw in [
                "account-1",
                "igsid-1",
                "mid.read",
                "mid.deleted",
                "mid.postback",
                "mid.referral",
                "mid.story",
                "example.invalid",
            ] {
                assert!(!normalized.contains(raw));
                assert!(!format!("{:?}", events[0]).contains(raw));
            }
        }
    }

    #[tokio::test]
    async fn malformed_late_event_rejects_the_whole_batch_before_reply_staging() {
        let adapter = adapter();
        let now = now_unix_ms();
        let body = serde_json::to_vec(&json!({
            "object": "instagram",
            "entry": [{
                "id": "account-1",
                "time": now,
                "messaging": [
                    {
                        "sender": { "id": "igsid-1" },
                        "recipient": { "id": "account-1" },
                        "timestamp": now,
                        "message": { "mid": "mid.valid", "text": "synthetic" }
                    },
                    {
                        "sender": { "id": "igsid-1" },
                        "recipient": { "id": "account-1" },
                        "timestamp": now,
                        "message": { "mid": "mid.invalid", "text": 7 }
                    }
                ]
            }]
        }))
        .unwrap();
        assert_eq!(
            adapter
                .verify(
                    &request(
                        "POST",
                        "/v1/webhooks/instagram/instagram",
                        &body,
                        Some(signature(&body)),
                    ),
                    &profile(),
                )
                .await
                .unwrap_err(),
            WebhookReject::BadPayload
        );
        let message_ref = opaque_ref(b"fixture-secret", "message", "mid.valid");
        assert!(
            adapter
                .state
                .take_pending_reply(Some("message.text"), &message_ref)
                .is_none()
        );
    }
}
