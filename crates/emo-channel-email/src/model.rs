//! In-memory email model. No raw MIME, body, snippet, token, or attachment
//! bytes are retained after normalization.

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

/// Structured email send intent. Preparation fields are used only by the
/// daemon's ephemeral prepare command; delivery references only server-issued
/// opaque handles. `Debug` never prints recipient, subject, or approval data.
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct EmailSendRequest {
    pub from: Option<String>,
    #[serde(default)]
    pub to: Vec<String>,
    #[serde(default)]
    pub cc: Vec<String>,
    #[serde(default)]
    pub bcc: Vec<String>,
    pub subject: Option<String>,
    /// Opaque inbound thread reference (`email:conv:<hash>`).
    #[serde(default)]
    pub thread: Option<String>,
    /// Attachment labels claimed by the caller; delivery binds actual bytes.
    #[serde(default)]
    pub attachments: Vec<String>,
    /// Opaque single-use approval capability, never computed by the caller.
    #[serde(default)]
    pub confirm: Option<String>,
    /// Opaque pending-send reference returned by prepare_email.
    #[serde(default)]
    pub draft: Option<String>,
}

impl std::fmt::Debug for EmailSendRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EmailSendRequest")
            .field("from", &self.from.as_ref().map(|_| "<redacted>"))
            .field(
                "to",
                &self.to.iter().map(|_| "<redacted>").collect::<Vec<_>>(),
            )
            .field(
                "cc",
                &self.cc.iter().map(|_| "<redacted>").collect::<Vec<_>>(),
            )
            .field(
                "bcc",
                &self.bcc.iter().map(|_| "<redacted>").collect::<Vec<_>>(),
            )
            .field("subject", &self.subject.as_ref().map(|_| "<redacted>"))
            .field("thread", &self.thread.as_ref().map(|_| "<opaque>"))
            .field(
                "attachments",
                &self
                    .attachments
                    .iter()
                    .map(|_| "<redacted>")
                    .collect::<Vec<_>>(),
            )
            .field("confirm", &self.confirm.as_ref().map(|_| "<redacted>"))
            .field("draft", &self.draft.as_ref().map(|_| "<opaque>"))
            .finish()
    }
}

impl EmailSendRequest {
    /// All recipients are external to the account: a domain match is never an
    /// authorization decision. Even configured exceptions require approval.
    pub fn external(&self) -> bool {
        !self.to.is_empty() || !self.cc.is_empty() || !self.bcc.is_empty()
    }
}

/// Only a bare addr-spec is accepted. Display names, lists, controls and
/// header delimiters are rejected so one approved string is one recipient.
pub fn is_valid_address(address: &str) -> bool {
    let Some((local, domain)) = address.split_once('@') else {
        return false;
    };
    !local.is_empty()
        && local.len() <= 64
        && !domain.is_empty()
        && domain.len() <= 253
        && !domain.contains('@')
        && local
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b".!#$%&'*+/=?^_`{|}~-".contains(&byte))
        && domain.split('.').all(|label| {
            !label.is_empty()
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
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
    // Message-ID local parts are case-sensitive. Preserve the identifier exactly
    // apart from surrounding whitespace and angle brackets.
    value
        .trim()
        .trim_start_matches('<')
        .trim_end_matches('>')
        .to_owned()
}

pub(crate) fn address_list(value: Option<&str>) -> Vec<String> {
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
            if character.is_control() || matches!(character, '/' | '\\' | ':' | '"' | '\0') {
                '_'
            } else {
                character
            }
        })
        .take(255)
        .collect()
}
