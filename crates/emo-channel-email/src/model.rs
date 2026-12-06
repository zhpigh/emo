//! In-memory email model. No raw MIME, body, snippet, token, or attachment
//! bytes are retained after normalization.

use base64::Engine as _;
use emo_core::{AttachmentRef, EmoError, EmoResult, MessageKind, SecretBytes, hash_bytes};
use zeroize::Zeroizing;

const MAX_MIME_DEPTH: usize = 8;
const MAX_MIME_PARTS: usize = 256;
const MAX_REFERENCE_IDS: usize = 32;
const MAX_REFERENCE_BYTES: usize = 4 * 1024;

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
    /// Bounded, validated parent Message-ID chain retained for RFC replies.
    #[serde(default)]
    pub references: Vec<String>,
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
/// opaque draft handles. The legacy `confirm` field is rejected and never
/// represents an owner approval. `Debug` never prints recipient or subject data.
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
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
    /// Legacy compatibility field; any caller-supplied value is rejected.
    /// No per-message approval capability is issued to a Harness.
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
    /// authorization decision; every recipient must be allowlisted.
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

/// Unambiguous identity for one account/folder transport space. Length prefixes
/// keep delimiters inside account ids or folder names from aliasing another pair.
pub(crate) fn transport_space_key(account_id: &str, folder: &str) -> String {
    let folder = crate::config::canonical_folder_name(folder);
    format!(
        "{}:{}:{}:{}",
        account_id.len(),
        account_id,
        folder.len(),
        folder
    )
}

/// Unambiguous identity for one IMAP transport copy.
pub(crate) fn transport_copy_key(
    account_id: &str,
    folder: &str,
    uidvalidity: u64,
    uid: u64,
) -> String {
    format!(
        "{}:{}:{}",
        transport_space_key(account_id, folder),
        uidvalidity,
        uid
    )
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
    let (headers, _) = parse_headers_and_body(source)?;
    let get = |name: &str| -> Option<String> { header_value(&headers, name).map(str::to_owned) };
    let rfc_message_id = get("message-id");
    // Public message references identify a transport copy, not just the RFC
    // message. Copies can share Message-ID while occupying distinct UID slots.
    let message_key = transport_copy_key(account_id, &raw.folder, uidvalidity, raw.uid);
    let thread_message_key = rfc_message_id
        .as_deref()
        .map(normalize_message_id)
        .unwrap_or_else(|| message_key.clone());
    let message_id = format!("email:msg:{}", &hash_bytes(message_key.as_bytes())[..24]);
    let references = reference_chain(get("references").as_deref());
    let thread_message_key = references
        .first()
        .cloned()
        .or_else(|| first_message_id(get("in-reply-to").as_deref()))
        .unwrap_or(thread_message_key);
    let thread_key = format!(
        "{}:{}",
        transport_space_key(account_id, &raw.folder),
        thread_message_key
    );
    let thread_id = format!("email:conv:{}", &hash_bytes(thread_key.as_bytes())[..24]);
    let from = get("from");
    let to = address_list(get("to").as_deref());
    let cc = address_list(get("cc").as_deref());
    let reply_to = address_list(get("reply-to").as_deref());
    let subject = get("subject");

    let mut mime = MimeBody::new(max_bytes);
    parse_mime_part(source, max_bytes, 0, &mut mime)?;
    if mime.attachment_names.len() > 64 {
        return Err(EmoError::MessageTooLarge {
            size: mime.attachment_names.len(),
            limit: 64,
        });
    }
    let trimmed_len = mime.text.trim_end_matches(['\r', '\n']).len();
    mime.text.truncate(trimmed_len);
    if mime.text.len() > max_bytes {
        return Err(EmoError::MessageTooLarge {
            size: mime.text.len(),
            limit: max_bytes,
        });
    }
    let has_attachments = !mime.attachment_names.is_empty();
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
        mime.text.len(),
        None,
        Vec::new(),
    );
    let attachments = mime
        .attachment_names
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
        folder: crate::config::canonical_folder_name(&raw.folder).to_owned(),
        uidvalidity,
        uid: raw.uid,
        rfc_message_id,
        references,
        thread_id,
        from,
        to,
        cc,
        reply_to,
        subject,
        has_attachments,
        attachment_names: mime.attachment_names,
        identity_hint: identity_hint.map(str::to_owned),
    };
    let mut text = std::mem::take(&mut mime.text);
    let text = std::mem::take(&mut *text);
    Ok((
        envelope,
        SecretBytes::from_zeroizing(Zeroizing::new(text.into_bytes())),
        attachments,
        metadata,
    ))
}

struct MimeBody {
    text: Zeroizing<String>,
    attachment_names: Vec<String>,
}

impl MimeBody {
    /// Reserve the full body budget once: growing a `Zeroizing<String>` would
    /// otherwise leave an unzeroized copy in the reallocated buffer.
    fn new(max_bytes: usize) -> Self {
        Self {
            text: Zeroizing::new(String::with_capacity(max_bytes)),
            attachment_names: Vec::new(),
        }
    }
}

fn parse_headers_and_body(source: &str) -> EmoResult<(Vec<(String, String)>, &str)> {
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
    Ok((headers, body))
}

fn header_value<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

fn main_media_type(value: &str) -> String {
    value
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
}

fn header_parameter<'a>(value: &'a str, wanted: &str) -> Option<&'a str> {
    for parameter in split_header_parameters(value).into_iter().skip(1) {
        let Some((name, value)) = parameter.split_once('=') else {
            continue;
        };
        if name.trim().eq_ignore_ascii_case(wanted) {
            return Some(unquote_parameter(value.trim()));
        }
    }
    None
}

fn split_header_parameters(value: &str) -> Vec<&str> {
    let mut parameters = Vec::new();
    let mut start = 0;
    let mut quoted = false;
    let mut escaped = false;
    for (index, character) in value.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if quoted && character == '\\' {
            escaped = true;
            continue;
        }
        if character == '"' {
            quoted = !quoted;
        } else if character == ';' && !quoted {
            parameters.push(&value[start..index]);
            start = index + 1;
        }
    }
    parameters.push(&value[start..]);
    parameters
}

fn unquote_parameter(value: &str) -> &str {
    value
        .strip_prefix('"')
        .and_then(|value| value.strip_suffix('"'))
        .unwrap_or(value)
}

fn parse_mime_part(
    source: &str,
    max_bytes: usize,
    depth: usize,
    body: &mut MimeBody,
) -> EmoResult<()> {
    if depth > MAX_MIME_DEPTH {
        return Err(EmoError::InvalidInput(
            "email MIME nesting is too deep".into(),
        ));
    }
    let (headers, content) = parse_headers_and_body(source)?;
    let content_type = header_value(&headers, "content-type").unwrap_or("text/plain");
    let media_type = main_media_type(content_type);
    let disposition = header_value(&headers, "content-disposition").unwrap_or_default();
    let disposition_type = main_media_type(disposition);
    let filename = header_parameter(disposition, "filename")
        .or_else(|| header_parameter(content_type, "name"));
    let is_attachment = disposition_type.eq_ignore_ascii_case("attachment")
        || (!media_type.starts_with("multipart/") && filename.is_some());
    if is_attachment {
        body.attachment_names
            .push(sanitize_name(filename.unwrap_or("attachment")));
        return Ok(());
    }
    if media_type.starts_with("multipart/") {
        let boundary = header_parameter(content_type, "boundary")
            .filter(|boundary| !boundary.is_empty() && boundary.len() <= 255)
            .ok_or_else(|| EmoError::InvalidInput("email MIME boundary is missing".into()))?;
        let parts = split_multipart(content, boundary)?;
        if parts.len() > MAX_MIME_PARTS {
            return Err(EmoError::MessageTooLarge {
                size: parts.len(),
                limit: MAX_MIME_PARTS,
            });
        }
        for part in parts {
            parse_mime_part(part, max_bytes, depth + 1, body)?;
        }
        return Ok(());
    }
    if media_type.eq_ignore_ascii_case("text/plain") {
        let transfer_encoding = header_value(&headers, "content-transfer-encoding")
            .unwrap_or("7bit")
            .trim();
        let mut decoded = decode_transfer_encoding(content, transfer_encoding, max_bytes)?;
        let bytes = std::mem::take(&mut *decoded);
        let text = match String::from_utf8(bytes) {
            Ok(text) => Zeroizing::new(text),
            Err(error) => {
                drop(Zeroizing::new(error.into_bytes()));
                return Err(EmoError::InvalidInput(
                    "email text body is not UTF-8".into(),
                ));
            }
        };
        if !text.is_empty() {
            let separator = if body.text.is_empty() { 0 } else { 1 };
            let total = body
                .text
                .len()
                .saturating_add(separator)
                .saturating_add(text.len());
            if total > max_bytes {
                return Err(EmoError::MessageTooLarge {
                    size: total,
                    limit: max_bytes,
                });
            }
            if separator == 1 {
                body.text.push('\n');
            }
            body.text.push_str(&text);
        }
    }
    Ok(())
}

fn split_multipart<'a>(body: &'a str, boundary: &str) -> EmoResult<Vec<&'a str>> {
    let delimiter = format!("--{boundary}");
    let closing = format!("{delimiter}--");
    let mut parts = Vec::new();
    let mut start = 0;
    let mut offset = 0;
    let mut opened = false;
    let mut closed = false;
    for line in body.split_inclusive('\n') {
        let marker = line.trim_end_matches(['\r', '\n']).trim_end();
        offset += line.len();
        if marker == delimiter {
            if opened {
                parts.push(&body[start..offset - line.len()]);
            }
            opened = true;
            start = offset;
        } else if marker == closing {
            if !opened {
                return Err(EmoError::InvalidInput(
                    "email MIME closes an unknown multipart boundary".into(),
                ));
            }
            parts.push(&body[start..offset - line.len()]);
            closed = true;
            break;
        }
    }
    if !opened || !closed {
        return Err(EmoError::InvalidInput(
            "email MIME multipart boundary is incomplete".into(),
        ));
    }
    Ok(parts)
}

fn decode_transfer_encoding(
    content: &str,
    transfer_encoding: &str,
    max_bytes: usize,
) -> EmoResult<Zeroizing<Vec<u8>>> {
    let decoded = match transfer_encoding.to_ascii_lowercase().as_str() {
        "7bit" | "8bit" | "binary" | "" => Zeroizing::new(content.as_bytes().to_vec()),
        "base64" => {
            // Preallocate so collecting the compact form never reallocates and
            // leaves encoded plaintext in a freed buffer.
            let mut compact = Zeroizing::new(String::with_capacity(content.len()));
            for character in content.chars() {
                if !character.is_ascii_whitespace() {
                    compact.push(character);
                }
            }
            Zeroizing::new(
                base64::engine::general_purpose::STANDARD
                    .decode(compact.as_bytes())
                    .map_err(|_| EmoError::InvalidInput("email base64 body is invalid".into()))?,
            )
        }
        "quoted-printable" => decode_quoted_printable(content.as_bytes(), max_bytes)?,
        _ => {
            return Err(EmoError::InvalidInput(
                "email content-transfer-encoding is unsupported".into(),
            ));
        }
    };
    if decoded.len() > max_bytes {
        return Err(EmoError::MessageTooLarge {
            size: decoded.len(),
            limit: max_bytes,
        });
    }
    Ok(decoded)
}

fn decode_quoted_printable(input: &[u8], max_bytes: usize) -> EmoResult<Zeroizing<Vec<u8>>> {
    let mut output = Zeroizing::new(Vec::with_capacity(input.len()));
    let mut index = 0;
    while index < input.len() {
        if input[index] != b'=' {
            output.push(input[index]);
            index += 1;
        } else if index + 1 < input.len() && input[index + 1] == b'\n' {
            index += 2;
        } else if index + 2 < input.len() && input[index + 1] == b'\r' && input[index + 2] == b'\n'
        {
            index += 3;
        } else {
            let high = hex_value(input.get(index + 1).copied()).ok_or_else(|| {
                EmoError::InvalidInput("email quoted-printable body is invalid".into())
            })?;
            let low = hex_value(input.get(index + 2).copied()).ok_or_else(|| {
                EmoError::InvalidInput("email quoted-printable body is invalid".into())
            })?;
            output.push((high << 4) | low);
            index += 3;
        }
        if output.len() > max_bytes {
            return Err(EmoError::MessageTooLarge {
                size: output.len(),
                limit: max_bytes,
            });
        }
    }
    Ok(output)
}

fn hex_value(byte: Option<u8>) -> Option<u8> {
    match byte? {
        b'0'..=b'9' => Some(byte? - b'0'),
        b'a'..=b'f' => Some(byte? - b'a' + 10),
        b'A'..=b'F' => Some(byte? - b'A' + 10),
        _ => None,
    }
}

fn reference_chain(value: Option<&str>) -> Vec<String> {
    let Some(value) = value else {
        return Vec::new();
    };
    let mut references = Vec::new();
    let mut bytes = 0_usize;
    let mut offset = 0;
    while let Some(relative_start) = value[offset..].find('<') {
        let start = offset + relative_start + 1;
        let Some(relative_end) = value[start..].find('>') else {
            break;
        };
        let end = start + relative_end;
        let candidate = &value[start..end];
        let valid = !candidate.is_empty()
            && candidate.len() <= 512
            && candidate
                .bytes()
                .all(|byte| byte.is_ascii_graphic() && byte != b'<' && byte != b'>');
        if valid && references.len() < MAX_REFERENCE_IDS {
            bytes = bytes.saturating_add(candidate.len().saturating_add(1));
            if bytes <= MAX_REFERENCE_BYTES {
                references.push(candidate.to_owned());
            }
        }
        offset = end + 1;
    }
    references
}

fn first_message_id(value: Option<&str>) -> Option<String> {
    reference_chain(value).into_iter().next()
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
            split_address_list(value)
                .into_iter()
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

fn split_address_list(value: &str) -> Vec<&str> {
    let mut addresses = Vec::new();
    let mut start = 0;
    let mut quoted = false;
    let mut escaped = false;
    for (index, character) in value.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if quoted && character == '\\' {
            escaped = true;
        } else if character == '"' {
            quoted = !quoted;
        } else if character == ',' && !quoted {
            addresses.push(&value[start..index]);
            start = index + 1;
        }
    }
    // An unterminated quoted display name is ambiguous, not a new recipient.
    if !quoted {
        addresses.push(&value[start..]);
    }
    addresses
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
