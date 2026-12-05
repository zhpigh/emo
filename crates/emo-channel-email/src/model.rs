//! In-memory email model. No raw MIME, body, snippet, token, or attachment
//! bytes are retained after normalization.

use std::fmt::Write as _;

use emo_core::{AttachmentRef, EmoError, EmoResult, MessageKind, SecretBytes, hash_bytes};

/// Bounded raw envelope supplied by an IMAP transport. `raw` is consumed
/// during normalization and never cloned into an `Envelope`.
#[derive(Clone, PartialEq, Eq)]
pub struct RawEnvelope {
    pub folder: String,
    pub uid: u64,
    pub raw: SecretBytes,
}

impl std::fmt::Debug for RawEnvelope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RawEnvelope")
            .field("folder", &self.folder)
            .field("uid", &self.uid)
            .field("raw", &"<redacted>")
            .finish()
    }
}

/// Metadata-only view exposed to Harnesses as `MessageView.email`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct EmailMessageMetadata {
    pub account_id: String,
    pub folder: String,
    pub uidvalidity: u64,
    pub uid: u64,
    pub rfc_message_id: Option<String>,
    pub thread_id: String,
    pub from: Option<String>,
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub reply_to: Vec<String>,
    pub subject: Option<String>,
    pub has_attachments: bool,
    pub attachment_names: Vec<String>,
    pub identity_hint: Option<String>,
}

/// Structured email send request, carried as namespaced IPC metadata.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct EmailSendRequest {
    pub from: Option<String>,
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub bcc: Vec<String>,
    pub subject: Option<String>,
    /// Thread reference (`email:conv:<hash>`) for replies; covered by the
    /// confirmation digest so a Harness cannot swap the reply target.
    #[serde(default)]
    pub thread: Option<String>,
    /// Attachment names and hashes, in `name:sha256` form. The bytes are
    /// never present in the request.
    #[serde(default)]
    pub attachments: Vec<String>,
    pub confirm: Option<String>,
}

impl EmailSendRequest {
    /// Every destination is external unless the owner explicitly configured it
    /// as an account exception, so confirmation fails closed by default.
    pub fn external(&self) -> bool {
        true
    }
}

/// An address is treated as internal only when it is explicitly configured as
/// an external-send exception for an account. Nothing is implied by domain.
pub fn is_valid_address(address: &str) -> bool {
    let trimmed = address.trim();
    !trimmed.is_empty()
        && !trimmed.contains(['\n', '\r', ' ', '<', '>'])
        && trimmed.split_once('@').is_some_and(|(local, domain)| {
            !local.is_empty() && !domain.is_empty() && !domain.contains('@')
        })
}

/// Stable digest for an explicit external-send confirmation. In production the
/// daemon adds a short-lived timestamp before hashing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmationDigest {
    pub token: String,
}

impl ConfirmationDigest {
    pub fn compute(request: &EmailSendRequest, body: &SecretBytes, expires_at_ms: i64) -> Self {
        let mut material = String::new();
        let _ = writeln!(
            material,
            "expires_at_ms={expires_at_ms}\nfrom={}\nsubject={}",
            request
                .from
                .as_deref()
                .unwrap_or("<default>")
                .to_ascii_lowercase(),
            request.subject.as_deref().unwrap_or("").trim()
        );
        for field in [
            ("to", &request.to),
            ("cc", &request.cc),
            ("bcc", &request.bcc),
        ] {
            let mut values: Vec<String> = field
                .1
                .iter()
                .map(|address| address.trim().to_ascii_lowercase())
                .collect();
            values.sort();
            let _ = writeln!(material, "{}={}", field.0, values.join(","));
        }
        let _ = writeln!(material, "body_hash={}", hash_bytes(body.as_bytes()));
        let _ = writeln!(
            material,
            "thread={}",
            request.thread.as_deref().unwrap_or("<new>")
        );
        let mut attachments = request.attachments.clone();
        attachments.sort();
        for attachment in &attachments {
            let _ = writeln!(material, "attachment={}", sanitize_name(attachment));
        }
        Self {
            token: format!("email-send:{}", &hash_bytes(material.as_bytes())[..32]),
        }
    }
}

/// Normalize one raw envelope. Oversize and malformed messages fail closed;
/// only decoded plain-text body bytes are returned as `SecretBytes`.
#[allow(clippy::too_many_arguments)]
pub fn parse_raw_envelope(
    raw: &RawEnvelope,
    account_id: &str,
    uidvalidity: u64,
    max_bytes: usize,
    identity_hint: Option<&str>,
) -> EmoResult<(
    emo_core::Envelope,
    SecretBytes,
    Vec<AttachmentRef>,
    EmailMessageMetadata,
)> {
    if raw.raw.len() > max_bytes {
        return Err(EmoError::MessageTooLarge {
            size: raw.raw.len(),
            limit: max_bytes,
        });
    }
    let source = std::str::from_utf8(raw.raw.as_bytes())
        .map_err(|_| EmoError::InvalidInput("email MIME is not UTF-8".into()))?;
    let (headers_block, body) = source
        .split_once("\r\n\r\n")
        .or_else(|| source.split_once("\n\n"))
        .ok_or_else(|| EmoError::InvalidInput("email MIME has no header/body boundary".into()))?;

    let mut headers: Vec<(String, String)> = Vec::new();
    let mut current_key: Option<String> = None;
    for line in headers_block.split('\n') {
        let line = line.trim_end_matches('\r');
        if line.starts_with(' ') || line.starts_with('\t') {
            if let Some(key) = current_key.clone()
                && let Some((_, value)) = headers.iter_mut().rev().find(|(name, _)| *name == key)
            {
                value.push(' ');
                value.push_str(line.trim());
            }
            continue;
        }
        let Some((key, value)) = line.split_once(':') else {
            return Err(EmoError::InvalidInput("malformed email header line".into()));
        };
        let key = key.trim().to_ascii_lowercase();
        let value = value.trim().to_owned();
        current_key = Some(key.clone());
        headers.push((key, value));
    }

    let get = |name: &str| -> Option<String> {
        headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.clone())
    };
    let rfc_message_id = get("message-id");
    let message_key = rfc_message_id
        .as_deref()
        .map(normalize_message_id)
        .unwrap_or_else(|| format!("{account_id}/{}/{}/{}", raw.folder, uidvalidity, raw.uid));
    let message_id = format!("email:msg:{}", &hash_bytes(message_key.as_bytes())[..24]);
    let thread_key = format!(
        "{}/{}/{}",
        account_id,
        raw.folder,
        get("references")
            .as_deref()
            .and_then(|value| value.split('<').nth(1))
            .and_then(|value| value.split('>').next())
            .map(normalize_message_id)
            .unwrap_or(message_key.clone())
    );
    let thread_id = format!("email:conv:{}", &hash_bytes(thread_key.as_bytes())[..24]);
    let from = get("from");
    let to = address_list(get("to").as_deref());
    let cc = address_list(get("cc").as_deref());
    let reply_to = address_list(get("reply-to").as_deref());
    let subject = get("subject");
    let has_attachments = headers.iter().any(|(key, value)| {
        key.eq_ignore_ascii_case("content-disposition")
            && value.to_ascii_lowercase().contains("attachment")
    });
    let attachment_names: Vec<String> = headers
        .iter()
        .filter(|(key, _)| key.eq_ignore_ascii_case("x-emo-attachment-name"))
        .map(|(_, value)| sanitize_name(value))
        .filter(|name| !name.is_empty())
        .collect();
    if attachment_names.len() > 64 {
        return Err(EmoError::MessageTooLarge {
            size: attachment_names.len(),
            limit: 64,
        });
    }

    let text = body.trim_end_matches(['\r', '\n']).to_owned();
    if text.len() > max_bytes {
        return Err(EmoError::MessageTooLarge {
            size: text.len(),
            limit: max_bytes,
        });
    }
    let kind = if has_attachments {
        MessageKind::File
    } else {
        MessageKind::Text
    };
    let sender = from.as_deref().unwrap_or("");
    let envelope = emo_core::Envelope::new(
        "email",
        thread_id.clone(),
        message_id.clone(),
        sender,
        kind,
        text.len(),
        None,
        Vec::new(),
    );
    let attachments = attachment_names
        .iter()
        .map(|name| AttachmentRef {
            file_key: format!("email:{message_id}:{name}"),
            file_name: Some(name.clone()),
            message_id: message_id.clone(),
            file_type: None,
        })
        .collect();
    let metadata = EmailMessageMetadata {
        account_id: account_id.to_owned(),
        folder: raw.folder.clone(),
        uidvalidity,
        uid: raw.uid,
        rfc_message_id,
        thread_id,
        from,
        to,
        cc,
        reply_to,
        subject,
        has_attachments,
        attachment_names,
        identity_hint: identity_hint.map(str::to_owned),
    };
    Ok((
        envelope,
        SecretBytes::from_text(text),
        attachments,
        metadata,
    ))
}

fn normalize_message_id(value: &str) -> String {
    value
        .trim()
        .trim_start_matches('<')
        .trim_end_matches('>')
        .to_ascii_lowercase()
}

fn address_list(value: Option<&str>) -> Vec<String> {
    value
        .map(|value| {
            value
                .split(',')
                .map(str::trim)
                .filter(|address| !address.is_empty())
                .map(|address| {
                    address
                        .rsplit_once('<')
                        .and_then(|(_, rest)| rest.split_once('>'))
                        .map(|(address, _)| address.trim())
                        .unwrap_or(address)
                        .to_owned()
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Attachment names are untrusted metadata. Strip path separators and control
/// characters so they can never construct a local path or steer a Harness.
pub fn sanitize_name(value: &str) -> String {
    value
        .chars()
        .map(|character| {
            if character.is_control() || matches!(character, '/' | '\\' | ':' | '\0') {
                '_'
            } else {
                character
            }
        })
        .take(255)
        .collect()
}
