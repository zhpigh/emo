use std::collections::HashSet;
use std::sync::Arc;

use async_trait::async_trait;
use emo_core::{SecretBytes, now_unix_ms};
use emo_webhook::{
    AckResponse, ConnectionProfile, ContentScope, RawWebhookRequest, VerifiedRequest,
    WebhookAdapter, WebhookCapability, WebhookEnvelope, WebhookEvent, WebhookReject, opaque_ref,
    verify_hmac_sha256_hex, verify_timestamp,
};
use hmac::{Hmac, Mac};
use sha2::Sha256;

use serde_json::Value;
use url::form_urlencoded;

use crate::config::ENV_VERIFY_TOKEN;
use crate::contacts::ContactRegistry;

const MAX_TEXT_BYTES: usize = 4 * 1024;
const MAX_TEXT_CHARS: usize = 4 * 1024;
const MAX_MESSAGE_ID_BYTES: usize = 256;
const MAX_TIMESTAMP_SKEW_MS: i64 = 5 * 60 * 1_000;
const MAX_ENTRIES: usize = 64;
const MAX_CHANGES_PER_ENTRY: usize = 64;
const MAX_MESSAGES_PER_BATCH: usize = 128;

/// Meta Cloud webhook verification for the owner-operated public gateway.
///
/// The adapter runs behind `emo-webhook`'s private Unix socket. It verifies the
/// original Meta signature again after the gateway forwards the request, then
/// creates one bounded, memory-only event. It never opens a public listener.
///
/// The adapter also records the sender of every accepted message in a
/// memory-only [`ContactRegistry`]. That registry is what lets the AI address
/// the person who actually wrote: the inbound envelope carries an opaque
/// contact reference, and the daemon resolves that reference to the canonical
/// phone number at send time. The registry is shared with the daemon through
/// an `Arc` and is never persisted.
pub struct WhatsAppWebhookAdapter {
    contacts: Arc<ContactRegistry>,
}

impl WhatsAppWebhookAdapter {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            contacts: Arc::new(ContactRegistry::new()),
        })
    }

    /// Build an adapter that records inbound contacts into an existing
    /// registry. The daemon owns the registry so it can resolve a contact
    /// reference to a destination when the owner confirms a send.
    pub fn with_contacts(contacts: Arc<ContactRegistry>) -> Arc<Self> {
        Arc::new(Self { contacts })
    }

    /// The registry this adapter records inbound contacts into.
    pub fn contacts(&self) -> &Arc<ContactRegistry> {
        &self.contacts
    }

    fn app_secret(profile: &ConnectionProfile) -> Result<SecretBytes, WebhookReject> {
        let name = profile
            .signing_secret_env
            .as_ref()
            .ok_or(WebhookReject::Unauthorized)?;
        let value = std::env::var_os(name).ok_or(WebhookReject::Unauthorized)?;
        let value = value
            .into_string()
            .map_err(|_| WebhookReject::Unauthorized)?;
        if value.is_empty() {
            return Err(WebhookReject::Unauthorized);
        }
        Ok(SecretBytes::from_text(value))
    }

    fn verify_challenge(request: &RawWebhookRequest) -> Result<VerifiedRequest, WebhookReject> {
        let query = request
            .target
            .split_once('?')
            .map(|(_, query)| query)
            .ok_or(WebhookReject::BadPayload)?;
        let mut mode = None;
        let mut verify_token = None;
        let mut challenge = None;
        for (key, value) in form_urlencoded::parse(query.as_bytes()) {
            match key.as_ref() {
                "hub.mode" if mode.is_none() => mode = Some(value.into_owned()),
                "hub.verify_token" if verify_token.is_none() => {
                    verify_token = Some(value.into_owned())
                }
                "hub.challenge" if challenge.is_none() => challenge = Some(value.into_owned()),
                _ => return Err(WebhookReject::BadPayload),
            }
        }
        if mode.as_deref() != Some("subscribe") {
            return Err(WebhookReject::BadPayload);
        }
        let expected = std::env::var(ENV_VERIFY_TOKEN).map_err(|_| WebhookReject::Unavailable)?;
        if expected.is_empty() || verify_token.as_deref() != Some(expected.as_str()) {
            return Err(WebhookReject::Unauthorized);
        }
        let challenge = challenge.ok_or(WebhookReject::BadPayload)?;
        if challenge.is_empty() || challenge.len() > 256 || challenge.chars().any(char::is_control)
        {
            return Err(WebhookReject::BadPayload);
        }
        Ok(VerifiedRequest::Challenge {
            response: AckResponse::text(200, challenge),
        })
    }

    fn verify_event(
        request: &RawWebhookRequest,
        profile: &ConnectionProfile,
        contacts: &ContactRegistry,
    ) -> Result<VerifiedRequest, WebhookReject> {
        let secret = Self::app_secret(profile)?;
        let signature = request
            .header("x-hub-signature-256")
            .and_then(|value| value.strip_prefix(b"sha256="))
            .ok_or(WebhookReject::Unauthorized)?;
        verify_hmac_sha256_hex(secret.as_bytes(), request.body.as_bytes(), signature)?;
        if request.body.is_empty() || request.body.len() > 1024 * 1024 {
            return Err(WebhookReject::BadPayload);
        }
        let payload: Value = serde_json::from_slice(request.body.as_bytes())
            .map_err(|_| WebhookReject::BadPayload)?;
        let object = payload
            .get("object")
            .and_then(Value::as_str)
            .ok_or(WebhookReject::BadPayload)?;
        if object != "whatsapp_business_account" {
            return Err(WebhookReject::BadPayload);
        }
        let entries = payload
            .get("entry")
            .and_then(Value::as_array)
            .filter(|entries| !entries.is_empty() && entries.len() <= MAX_ENTRIES)
            .ok_or(WebhookReject::BadPayload)?;
        let received_at = now_unix_ms();
        let event_secret = secret.as_bytes();
        let mut events = Vec::new();
        let mut message_ids = HashSet::new();
        let mut ignored = 0usize;
        for entry in entries {
            let changes = entry
                .get("changes")
                .and_then(Value::as_array)
                .filter(|changes| !changes.is_empty() && changes.len() <= MAX_CHANGES_PER_ENTRY)
                .ok_or(WebhookReject::BadPayload)?;
            for change in changes {
                let field = change
                    .get("field")
                    .and_then(Value::as_str)
                    .filter(|field| bounded_label(field))
                    .ok_or(WebhookReject::BadPayload)?;
                let value = change
                    .get("value")
                    .filter(|value| value.is_object())
                    .ok_or(WebhookReject::BadPayload)?;
                if field != "messages" {
                    // Meta may mix fields in one POST: `messages` alongside
                    // `message_template_status_update`, `account_update`,
                    // `history`, and other subscribed fields. Their official
                    // payload shapes differ, and some of them (for example
                    // `history`) do carry `messaging_product` and
                    // `metadata.phone_number_id` at the top level of the
                    // change value. The reason they are not bound here is
                    // that emo does not process those inbound slices at all,
                    // not that they lack a phone-number identity. Requiring
                    // the keys of every field here would reject the whole
                    // signed batch and drop the valid text in it, and Meta
                    // retries a non-2xx POST for days. Such a change is
                    // therefore checked for structure and count only, then
                    // ignored. Supporting one of these fields later requires
                    // binding that field's own identity then.
                    ignored = count_ignored(events.len(), ignored)?;
                    continue;
                }
                if value.get("messaging_product").and_then(Value::as_str) != Some("whatsapp") {
                    return Err(WebhookReject::BadPayload);
                }
                let metadata = value.get("metadata").ok_or(WebhookReject::BadPayload)?;
                let phone_number_id = metadata
                    .get("phone_number_id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                    .ok_or(WebhookReject::BadPayload)?;
                if profile.platform_identity.as_deref() != Some(phone_number_id) {
                    return Err(WebhookReject::BadPayload);
                }
                // Delivery-status callbacks for emo's own sends and platform
                // error notices arrive on the same `messages` field. After the
                // signature and phone-number binding pass they are counted
                // only: no status, recipient, or error detail is forwarded,
                // logged, serialized, or persisted.
                let statuses = optional_items(value, "statuses")?;
                let errors = optional_items(value, "errors")?;
                let messages = optional_items(value, "messages")?;
                if statuses.is_empty() && errors.is_empty() && messages.is_empty() {
                    return Err(WebhookReject::BadPayload);
                }
                for item in statuses.iter().chain(errors) {
                    if !item.is_object() {
                        return Err(WebhookReject::BadPayload);
                    }
                    ignored = count_ignored(events.len(), ignored)?;
                }
                for message in messages {
                    let kind = message
                        .get("type")
                        .and_then(Value::as_str)
                        .filter(|kind| bounded_label(kind))
                        .ok_or(WebhookReject::BadPayload)?;
                    if kind != "text" {
                        // Media, reactions, interactive replies, and other
                        // non-text types are outside this slice: count only.
                        ignored = count_ignored(events.len(), ignored)?;
                        continue;
                    }
                    if events.len() >= MAX_MESSAGES_PER_BATCH
                        || events.len().saturating_add(ignored) >= MAX_ITEMS_PER_BATCH
                    {
                        return Err(WebhookReject::BadPayload);
                    }
                    let (event, sender) = match parse_text_message(
                        message,
                        event_secret,
                        profile,
                        phone_number_id,
                        received_at,
                    ) {
                        Ok(parsed) => parsed,
                        // A stale timestamp or a repeated message id is a
                        // per-item condition: ignoring it keeps the valid
                        // siblings of the batch. A retry of the same payload
                        // would not fix it, so rejecting the batch would make
                        // Meta retry forever and lose those siblings.
                        Err(WebhookReject::Unauthorized) => {
                            ignored = count_ignored(events.len(), ignored)?;
                            continue;
                        }
                        Err(error) => return Err(error),
                    };
                    if !message_ids.insert(event.envelope.event_id.clone()) {
                        ignored = count_ignored(events.len(), ignored)?;
                        continue;
                    }
                    // Record the sender so the AI can later address this exact
                    // person. The mapping is memory-only and never persisted.
                    // A full registry is not a reason to drop a valid message:
                    // the message is still delivered, only the reply target
                    // cannot be resolved until the registry has room.
                    let _ = contacts.remember(
                        &profile.connection_id,
                        phone_number_id,
                        event
                            .envelope
                            .conversation_ref
                            .as_deref()
                            .unwrap_or_default(),
                        &format!("phone:{sender}"),
                        event.envelope.occurred_at,
                    );
                    events.push(event);
                }
            }
        }
        if events.is_empty() && ignored == 0 {
            return Err(WebhookReject::BadPayload);
        }
        let ack = AckResponse::json(200, "{\"ok\":true}");
        if events.len() == 1 && ignored == 0 {
            Ok(VerifiedRequest::Event {
                event: Box::new(events.pop().expect("one event")),
                ack,
            })
        } else {
            Ok(VerifiedRequest::Events {
                events,
                ignored,
                ack,
            })
        }
    }
}

/// Upper bound on verified items (forwarded text plus ignored metadata-only
/// items) in one signed request.
const MAX_ITEMS_PER_BATCH: usize = 256;

fn optional_items<'a>(value: &'a Value, key: &str) -> Result<&'a [Value], WebhookReject> {
    match value.get(key) {
        None => Ok(&[]),
        Some(Value::Array(items)) if items.len() <= MAX_ITEMS_PER_BATCH => Ok(items.as_slice()),
        Some(_) => Err(WebhookReject::BadPayload),
    }
}

fn count_ignored(events: usize, ignored: usize) -> Result<usize, WebhookReject> {
    let ignored = ignored.checked_add(1).ok_or(WebhookReject::BadPayload)?;
    if events.saturating_add(ignored) > MAX_ITEMS_PER_BATCH {
        return Err(WebhookReject::BadPayload);
    }
    Ok(ignored)
}

/// Platform field and message-type labels are short lowercase identifiers.
/// Anything else is malformed rather than an ignorable unknown type.
fn bounded_label(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
}

fn parse_text_message(
    message: &Value,
    event_secret: &[u8],
    profile: &ConnectionProfile,
    phone_number_id: &str,
    received_at: i64,
) -> Result<(WebhookEvent, String), WebhookReject> {
    let (event, timestamp, sender) =
        parse_text_message_fields(message, event_secret, profile, phone_number_id, received_at)?;
    // A message outside the replay window is dropped per item rather than
    // rejecting the batch. A retried copy of the same payload would only get
    // staler, so rejecting it would make Meta retry forever and discard the
    // valid siblings of the same batch.
    if verify_timestamp(timestamp, now_unix_ms(), MAX_TIMESTAMP_SKEW_MS).is_err() {
        return Err(WebhookReject::Unauthorized);
    }
    Ok((event, sender))
}

/// Structural validation of one text message. Every failure here is malformed
/// structure and rejects the whole signed request.
fn parse_text_message_fields(
    message: &Value,
    event_secret: &[u8],
    profile: &ConnectionProfile,
    phone_number_id: &str,
    received_at: i64,
) -> Result<(WebhookEvent, i64, String), WebhookReject> {
    if message.get("type").and_then(Value::as_str) != Some("text") {
        return Err(WebhookReject::BadPayload);
    }
    let sender = message
        .get("from")
        .and_then(Value::as_str)
        .ok_or(WebhookReject::BadPayload)?;
    if !valid_phone(sender) {
        return Err(WebhookReject::BadPayload);
    }
    let message_id = message
        .get("id")
        .and_then(Value::as_str)
        .ok_or(WebhookReject::BadPayload)?;
    if message_id.is_empty()
        || message_id.len() > MAX_MESSAGE_ID_BYTES
        || message_id.chars().any(char::is_control)
    {
        return Err(WebhookReject::BadPayload);
    }
    let timestamp = message
        .get("timestamp")
        .and_then(Value::as_str)
        .ok_or(WebhookReject::BadPayload)?
        .parse::<i64>()
        .map_err(|_| WebhookReject::BadPayload)?;
    let occurred_at = timestamp
        .checked_mul(1_000)
        .ok_or(WebhookReject::BadPayload)?;
    if timestamp <= 0 {
        return Err(WebhookReject::BadPayload);
    }
    let text = message
        .get("text")
        .and_then(|text| text.get("body"))
        .and_then(Value::as_str)
        .ok_or(WebhookReject::BadPayload)?;
    if text.is_empty() || text.len() > MAX_TEXT_BYTES || text.chars().count() > MAX_TEXT_CHARS {
        return Err(WebhookReject::BadPayload);
    }
    // The contact reference is derived from the Meta `from` field and scoped
    // by connection AND phone-number id. Scoping matters: the same WhatsApp
    // user messaging two connected business accounts must produce two
    // different references, otherwise one account could route a send to a
    // contact learned on the other account.
    let contact_ref = contact_ref(
        event_secret,
        &profile.connection_id,
        phone_number_id,
        sender,
    );
    Ok((
        WebhookEvent {
            envelope: WebhookEnvelope {
                channel: "whatsapp".into(),
                connection_id: profile.connection_id.clone(),
                event_id: opaque_ref(event_secret, "event", message_id),
                event_type: "message.received".into(),
                occurred_at,
                received_at,
                // The conversation ref IS the contact ref: on WhatsApp Cloud a
                // 1:1 chat with the business number is identified by the user
                // who wrote. The AI addresses that exact reference.
                sender_ref: Some(contact_ref.clone()),
                conversation_ref: Some(contact_ref),
                message_ref: Some(opaque_ref(event_secret, "message", message_id)),
                content_scope: ContentScope::MemoryOnly,
                capabilities: vec![WebhookCapability::InboundEvent],
            },
            body: SecretBytes::from_text(text),
        },
        timestamp,
        sender.to_owned(),
    ))
}

/// Stable opaque reference for one WhatsApp contact on one connection.
///
/// The derivation inputs are the Meta app secret, the connection id, the
/// connected phone-number id, and the Meta `from` field. Two different people
/// therefore get two different references, and the same person messaging
/// again gets the SAME reference for as long as those inputs stay the same.
pub fn contact_ref(
    event_secret: &[u8],
    connection_id: &str,
    phone_number_id: &str,
    sender: &str,
) -> String {
    let mut mac =
        Hmac::<Sha256>::new_from_slice(event_secret).expect("HMAC accepts every key length");
    mac.update(b"emo-whatsapp-contact-ref-v1");
    mac.update(&[0]);
    mac.update(connection_id.as_bytes());
    mac.update(&[0]);
    mac.update(phone_number_id.as_bytes());
    mac.update(&[0]);
    mac.update(sender.as_bytes());
    format!("opaque_{}", hex::encode(mac.finalize().into_bytes()))
}

#[async_trait]
impl WebhookAdapter for WhatsAppWebhookAdapter {
    fn implemented_capabilities(&self) -> Vec<WebhookCapability> {
        vec![
            WebhookCapability::Challenge,
            WebhookCapability::InboundEvent,
        ]
    }

    async fn verify(
        &self,
        request: &RawWebhookRequest,
        profile: &ConnectionProfile,
    ) -> Result<VerifiedRequest, WebhookReject> {
        if profile.channel != "whatsapp" {
            return Err(WebhookReject::Unauthorized);
        }
        match request.method.as_str() {
            "GET" => Self::verify_challenge(request),
            "POST" => Self::verify_event(request, profile, &self.contacts),
            _ => Err(WebhookReject::BadPayload),
        }
    }
}

fn valid_phone(value: &str) -> bool {
    (8..=15).contains(&value.len()) && value.bytes().all(|byte| byte.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;
    use hmac::{Hmac, Mac};
    use sha2::Sha256;
    use std::collections::HashMap;
    static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    fn profile() -> ConnectionProfile {
        let mut profile =
            ConnectionProfile::new("wa-main", "whatsapp", "business_account", "cloud_api");
        profile.enabled = true;
        profile.ingress.configured = true;
        profile.permissions = Default::default();
        profile.capabilities.verified = true;
        profile.capabilities.challenge = true;
        profile.capabilities.inbound_event = true;
        profile.signing_secret_env = Some("EMO_TEST_WHATSAPP_APP_SECRET".into());
        profile.platform_identity = Some("123456789".into());
        profile
    }

    fn request(body: &[u8], signature: bool) -> RawWebhookRequest {
        let mut headers = HashMap::new();
        if signature {
            let mut mac = Hmac::<Sha256>::new_from_slice(b"test-app-secret").unwrap();
            mac.update(body);
            headers.insert(
                "x-hub-signature-256".into(),
                SecretBytes::from_text(format!(
                    "sha256={}",
                    hex::encode(mac.finalize().into_bytes())
                )),
            );
        }
        RawWebhookRequest {
            method: "POST".into(),
            target: "/v1/webhooks/whatsapp/wa-main".into(),
            headers,
            body: SecretBytes::new(body.to_vec()),
        }
    }

    fn body() -> Vec<u8> {
        let timestamp = (now_unix_ms() / 1_000).to_string();
        let text = "x".repeat(16);
        format!(
            "{{\"object\":\"whatsapp_business_account\",\"entry\":[{{\"id\":\"waba\",\"changes\":[{{\"value\":{{\"messaging_product\":\"whatsapp\",\"metadata\":{{\"display_phone_number\":\"15550000000\",\"phone_number_id\":\"123456789\"}},\"contacts\":[{{\"profile\":{{\"name\":\"synthetic\"}},\"wa_id\":\"8613812345678\"}}],\"messages\":[{{\"from\":\"8613812345678\",\"id\":\"wamid.SYNTHETIC\",\"timestamp\":\"{timestamp}\",\"type\":\"text\",\"text\":{{\"body\":\"{text}\"}}}}]}},\"field\":\"messages\"}}]}}]}}"
        )
        .into_bytes()
    }

    #[tokio::test]
    async fn accepts_official_text_fixture_with_valid_signature() {
        let _lock = ENV_LOCK.lock().await;
        unsafe { std::env::set_var("EMO_TEST_WHATSAPP_APP_SECRET", "test-app-secret") };
        let result = WhatsAppWebhookAdapter::new()
            .verify(&request(&body(), true), &profile())
            .await
            .unwrap();
        let VerifiedRequest::Event { event, .. } = result else {
            panic!("text fixture must produce an event");
        };
        assert_eq!(event.body.len(), 16);
        assert!(!format!("{event:?}").contains(&"x".repeat(16)));
        unsafe { std::env::remove_var("EMO_TEST_WHATSAPP_APP_SECRET") };
    }

    #[tokio::test]
    async fn accepts_bounded_batches_and_rejects_batch_overflow() {
        let _lock = ENV_LOCK.lock().await;
        unsafe { std::env::set_var("EMO_TEST_WHATSAPP_APP_SECRET", "test-app-secret") };
        let mut payload: Value = serde_json::from_slice(&body()).unwrap();
        let messages = payload["entry"][0]["changes"][0]["value"]["messages"]
            .as_array_mut()
            .unwrap();
        let mut second = messages[0].clone();
        second["id"] = Value::String("wamid.SYNTHETIC_2".into());
        messages.push(second);
        let batch = serde_json::to_vec(&payload).unwrap();
        let result = WhatsAppWebhookAdapter::new()
            .verify(&request(&batch, true), &profile())
            .await
            .unwrap();
        let VerifiedRequest::Events { events, .. } = result else {
            panic!("two text messages must produce a batch");
        };
        assert_eq!(events.len(), 2);

        let mut overflow: Value = serde_json::from_slice(&body()).unwrap();
        let messages = overflow["entry"][0]["changes"][0]["value"]["messages"]
            .as_array_mut()
            .unwrap();
        let message = messages[0].clone();
        messages.extend((0..MAX_MESSAGES_PER_BATCH).map(|index| {
            let mut message = message.clone();
            message["id"] = Value::String(format!("wamid.OVERFLOW_{index}"));
            message
        }));
        let overflow = serde_json::to_vec(&overflow).unwrap();
        assert_eq!(
            WhatsAppWebhookAdapter::new()
                .verify(&request(&overflow, true), &profile())
                .await,
            Err(WebhookReject::BadPayload)
        );
        unsafe { std::env::remove_var("EMO_TEST_WHATSAPP_APP_SECRET") };
    }

    fn statuses_only_body(phone_number_id: &str) -> Vec<u8> {
        let mut payload: Value = serde_json::from_slice(&body()).unwrap();
        let value = &mut payload["entry"][0]["changes"][0]["value"];
        value["metadata"]["phone_number_id"] = Value::String(phone_number_id.into());
        let object = value.as_object_mut().unwrap();
        object.remove("messages");
        object.remove("contacts");
        object.insert(
            "statuses".into(),
            serde_json::json!([{
                "id": "wamid.OUTBOUND_SYNTHETIC",
                "status": "delivered",
                "timestamp": "1",
                "recipient_id": "8613812345678"
            }]),
        );
        serde_json::to_vec(&payload).unwrap()
    }

    #[tokio::test]
    async fn mixed_batch_forwards_text_and_counts_statuses_and_non_text() {
        let _lock = ENV_LOCK.lock().await;
        unsafe { std::env::set_var("EMO_TEST_WHATSAPP_APP_SECRET", "test-app-secret") };
        let mut payload: Value = serde_json::from_slice(&body()).unwrap();
        let value = &mut payload["entry"][0]["changes"][0]["value"];
        let mut image = value["messages"][0].clone();
        image["id"] = Value::String("wamid.IMAGE_SYNTHETIC".into());
        image["type"] = Value::String("image".into());
        image.as_object_mut().unwrap().remove("text");
        image["image"] = serde_json::json!({"id": "media-synthetic", "mime_type": "image/jpeg"});
        value["messages"].as_array_mut().unwrap().push(image);
        value["statuses"] = serde_json::json!([{
            "id": "wamid.OUTBOUND_SYNTHETIC",
            "status": "sent",
            "timestamp": "1",
            "recipient_id": "8613812345678"
        }]);
        let batch = serde_json::to_vec(&payload).unwrap();
        let result = WhatsAppWebhookAdapter::new()
            .verify(&request(&batch, true), &profile())
            .await
            .unwrap();
        let VerifiedRequest::Events {
            events,
            ignored,
            ack,
        } = result
        else {
            panic!("a mixed batch must forward text and count the rest");
        };
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].body.len(), 16);
        // One status and one image message.
        assert_eq!(ignored, 2);
        assert_eq!(ack.status, 200);
        unsafe { std::env::remove_var("EMO_TEST_WHATSAPP_APP_SECRET") };
    }

    #[tokio::test]
    async fn non_messages_field_is_counted_and_its_text_sibling_is_kept() {
        let _lock = ENV_LOCK.lock().await;
        unsafe { std::env::set_var("EMO_TEST_WHATSAPP_APP_SECRET", "test-app-secret") };
        // Meta may mix fields in one POST. The official shape of a
        // non-messages change (for example `message_template_status_update`)
        // carries no `messaging_product` and no `metadata.phone_number_id`,
        // because it is not addressed to one business phone number. It must
        // not discard the valid text in the same batch.
        let mut payload: Value = serde_json::from_slice(&body()).unwrap();
        payload["entry"][0]["changes"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({
                "field": "message_template_status_update",
                "value": {
                    "event": "APPROVED",
                    "message_template_id": "1234567",
                    "message_template_name": "synthetic_template",
                    "message_template_language": "en_US",
                    "reason": "NONE",
                    "message_template_category": "UTILITY"
                }
            }));
        let batch = serde_json::to_vec(&payload).unwrap();
        let result = WhatsAppWebhookAdapter::new()
            .verify(&request(&batch, true), &profile())
            .await
            .unwrap();
        let VerifiedRequest::Events {
            events,
            ignored,
            ack,
        } = result
        else {
            panic!("a non-messages change must be ignored, not reject the batch");
        };
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].body.len(), 16);
        assert_eq!(ignored, 1);
        assert_eq!(ack.status, 200);

        // The identity binding still applies to a `messages` change: a
        // foreign phone number fails the whole request closed.
        let mut foreign: Value = serde_json::from_slice(&batch).unwrap();
        foreign["entry"][0]["changes"][0]["value"]["metadata"]["phone_number_id"] =
            Value::String("987654321".into());
        let foreign = serde_json::to_vec(&foreign).unwrap();
        assert_eq!(
            WhatsAppWebhookAdapter::new()
                .verify(&request(&foreign, true), &profile())
                .await,
            Err(WebhookReject::BadPayload)
        );

        // A forged signature fails closed before any change is inspected.
        assert_eq!(
            WhatsAppWebhookAdapter::new()
                .verify(&request(&batch, false), &profile())
                .await,
            Err(WebhookReject::Unauthorized)
        );
        unsafe { std::env::remove_var("EMO_TEST_WHATSAPP_APP_SECRET") };
    }

    #[tokio::test]
    async fn statuses_only_batch_is_acknowledged_without_events_but_stays_bound() {
        let _lock = ENV_LOCK.lock().await;
        unsafe { std::env::set_var("EMO_TEST_WHATSAPP_APP_SECRET", "test-app-secret") };
        let result = WhatsAppWebhookAdapter::new()
            .verify(&request(&statuses_only_body("123456789"), true), &profile())
            .await
            .unwrap();
        let VerifiedRequest::Events {
            events,
            ignored,
            ack,
        } = result
        else {
            panic!("a statuses-only batch must be acknowledged without events");
        };
        assert!(events.is_empty());
        assert_eq!(ignored, 1);
        assert_eq!(ack.status, 200);
        // Phone-number binding and signature verification still fail closed.
        assert_eq!(
            WhatsAppWebhookAdapter::new()
                .verify(&request(&statuses_only_body("987654321"), true), &profile())
                .await,
            Err(WebhookReject::BadPayload)
        );
        assert_eq!(
            WhatsAppWebhookAdapter::new()
                .verify(
                    &request(&statuses_only_body("123456789"), false),
                    &profile()
                )
                .await,
            Err(WebhookReject::Unauthorized)
        );
        // Malformed statuses shapes and empty changes are structural errors.
        for replacement in [
            serde_json::json!("not-an-array"),
            serde_json::json!([]),
            serde_json::json!(["not-an-object"]),
        ] {
            let mut malformed: Value =
                serde_json::from_slice(&statuses_only_body("123456789")).unwrap();
            malformed["entry"][0]["changes"][0]["value"]["statuses"] = replacement;
            let malformed = serde_json::to_vec(&malformed).unwrap();
            assert_eq!(
                WhatsAppWebhookAdapter::new()
                    .verify(&request(&malformed, true), &profile())
                    .await,
                Err(WebhookReject::BadPayload)
            );
        }
        unsafe { std::env::remove_var("EMO_TEST_WHATSAPP_APP_SECRET") };
    }

    #[tokio::test]
    async fn rejects_missing_or_cross_number_phone_identity() {
        let _lock = ENV_LOCK.lock().await;
        unsafe { std::env::set_var("EMO_TEST_WHATSAPP_APP_SECRET", "test-app-secret") };
        let mut mismatched = profile();
        mismatched.platform_identity = Some("987654321".into());
        assert_eq!(
            WhatsAppWebhookAdapter::new()
                .verify(&request(&body(), true), &mismatched)
                .await,
            Err(WebhookReject::BadPayload)
        );
        let mut missing = profile();
        missing.platform_identity = None;
        assert_eq!(
            WhatsAppWebhookAdapter::new()
                .verify(&request(&body(), true), &missing)
                .await,
            Err(WebhookReject::BadPayload)
        );
        unsafe { std::env::remove_var("EMO_TEST_WHATSAPP_APP_SECRET") };
    }

    #[tokio::test]
    async fn rejects_forged_signature_and_ignores_signed_non_text_event() {
        let _lock = ENV_LOCK.lock().await;
        unsafe { std::env::set_var("EMO_TEST_WHATSAPP_APP_SECRET", "test-app-secret") };
        assert_eq!(
            WhatsAppWebhookAdapter::new()
                .verify(&request(&body(), false), &profile())
                .await,
            Err(WebhookReject::Unauthorized)
        );
        // A signed non-text message is outside this slice: it is counted as
        // ignored metadata and never forwarded, so the request still succeeds.
        let reaction = String::from_utf8(body())
            .unwrap()
            .replace("\"type\":\"text\"", "\"type\":\"reaction\"")
            .into_bytes();
        let result = WhatsAppWebhookAdapter::new()
            .verify(&request(&reaction, true), &profile())
            .await
            .unwrap();
        let VerifiedRequest::Events {
            events,
            ignored,
            ack,
        } = result
        else {
            panic!("a signed non-text message must be ignored, not forwarded");
        };
        assert!(events.is_empty());
        assert_eq!(ignored, 1);
        assert_eq!(ack.status, 200);
        // A malformed type label is structural damage, not an ignorable type.
        let malformed = String::from_utf8(body())
            .unwrap()
            .replace("\"type\":\"text\"", "\"type\":\"Text Message\"")
            .into_bytes();
        assert_eq!(
            WhatsAppWebhookAdapter::new()
                .verify(&request(&malformed, true), &profile())
                .await,
            Err(WebhookReject::BadPayload)
        );
        // A stale timestamp is dropped per item, not by rejecting the batch.
        let stale = String::from_utf8(body())
            .unwrap()
            .replace(&((now_unix_ms() / 1_000).to_string()), "1")
            .into_bytes();
        let stale_result = WhatsAppWebhookAdapter::new()
            .verify(&request(&stale, true), &profile())
            .await
            .unwrap();
        let VerifiedRequest::Events {
            events,
            ignored,
            ack,
        } = stale_result
        else {
            panic!("a stale message must be ignored, not reject the request");
        };
        assert!(events.is_empty());
        assert_eq!(ignored, 1);
        assert_eq!(ack.status, 200);
        unsafe { std::env::remove_var("EMO_TEST_WHATSAPP_APP_SECRET") };
    }

    #[tokio::test]
    async fn stale_and_duplicate_ids_are_isolated_and_keep_valid_siblings() {
        let _lock = ENV_LOCK.lock().await;
        unsafe { std::env::set_var("EMO_TEST_WHATSAPP_APP_SECRET", "test-app-secret") };
        let mut payload: Value = serde_json::from_slice(&body()).unwrap();
        let messages = payload["entry"][0]["changes"][0]["value"]["messages"]
            .as_array_mut()
            .unwrap();
        let mut stale = messages[0].clone();
        stale["id"] = Value::String("wamid.STALE_SYNTHETIC".into());
        stale["timestamp"] = Value::String("1".into());
        let mut duplicate = messages[0].clone();
        duplicate["id"] = Value::String("wamid.SYNTHETIC".into());
        messages.push(stale);
        messages.push(duplicate);
        let batch = serde_json::to_vec(&payload).unwrap();
        let result = WhatsAppWebhookAdapter::new()
            .verify(&request(&batch, true), &profile())
            .await
            .unwrap();
        let VerifiedRequest::Events {
            events,
            ignored,
            ack,
        } = result
        else {
            panic!("a stale or duplicate item must not reject the batch");
        };
        // The valid message survives; the stale and repeated ids are ignored.
        assert_eq!(events.len(), 1);
        assert_eq!(ignored, 2);
        assert_eq!(ack.status, 200);
        unsafe { std::env::remove_var("EMO_TEST_WHATSAPP_APP_SECRET") };
    }

    #[tokio::test]
    async fn rejects_oversized_text_and_reuses_message_id_for_dedup() {
        let _lock = ENV_LOCK.lock().await;
        unsafe { std::env::set_var("EMO_TEST_WHATSAPP_APP_SECRET", "test-app-secret") };
        let oversized = String::from_utf8(body())
            .unwrap()
            .replace(&"x".repeat(16), &"x".repeat(MAX_TEXT_BYTES + 1))
            .into_bytes();
        assert_eq!(
            WhatsAppWebhookAdapter::new()
                .verify(&request(&oversized, true), &profile())
                .await,
            Err(WebhookReject::BadPayload)
        );
        let first = WhatsAppWebhookAdapter::new()
            .verify(&request(&body(), true), &profile())
            .await
            .unwrap();
        let second = WhatsAppWebhookAdapter::new()
            .verify(&request(&body(), true), &profile())
            .await
            .unwrap();
        let (
            VerifiedRequest::Event { event: first, .. },
            VerifiedRequest::Event { event: second, .. },
        ) = (first, second)
        else {
            panic!("fixture must produce events");
        };
        assert_eq!(first.envelope.event_id, second.envelope.event_id);
        let dedup =
            emo_webhook::BoundedDedup::new(emo_webhook::DedupConfig::default(), b"gateway-token");
        let reservation = dedup.reserve("wa-main", &first.envelope.event_id);
        let emo_webhook::DedupReservation::Reserved(token) = reservation else {
            panic!("first event must reserve");
        };
        dedup.commit(token);
        let duplicate = dedup.reserve("wa-main", &second.envelope.event_id);
        assert!(matches!(
            duplicate,
            emo_webhook::DedupReservation::Duplicate
        ));
        unsafe { std::env::remove_var("EMO_TEST_WHATSAPP_APP_SECRET") };
    }

    #[tokio::test]
    async fn challenge_requires_exact_owner_token() {
        let _lock = ENV_LOCK.lock().await;
        unsafe { std::env::set_var(ENV_VERIFY_TOKEN, "verify-token") };
        let request = RawWebhookRequest {
            method: "GET".into(),
            target: "/v1/webhooks/whatsapp/wa-main?hub.mode=subscribe&hub.verify_token=verify-token&hub.challenge=12345".into(),
            headers: HashMap::new(),
            body: SecretBytes::new(Vec::new()),
        };
        let result = WhatsAppWebhookAdapter::new()
            .verify(&request, &profile())
            .await
            .unwrap();
        assert!(matches!(result, VerifiedRequest::Challenge { .. }));
        unsafe { std::env::remove_var(ENV_VERIFY_TOKEN) };
    }
}
