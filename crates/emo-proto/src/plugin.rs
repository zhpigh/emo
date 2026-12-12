use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{Envelope, MessageView, PROTOCOL_VERSION, ProtoError};

/// Manifest stored in `<plugin-dir>/plugin.json`.
/// Never contains credential values — only environment variable names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginManifest {
    pub manifest_version: u32,
    pub id: String,
    pub channel_id: String,
    pub display_name: String,
    pub version: String,
    pub protocol_version: u32,
    pub entrypoint: String,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub required_env: Vec<String>,
    #[serde(default)]
    pub optional_env: Vec<String>,
    #[serde(default)]
    pub actions: Vec<PluginActionSpec>,
    /// Optional declarative list of host desktop `.app` bundle names/paths (e.g. `["Lark.app", "Feishu.app"]`)
    /// declared by the plugin itself so the host can resolve the real OS app icon strictly in RAM
    /// without hardcoding channel names in core.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub host_apps: Vec<String>,
}

impl PluginManifest {
    pub fn validate(&self) -> Result<(), ProtoError> {
        if self.manifest_version != 1 {
            return Err(ProtoError::InvalidManifest(format!(
                "unsupported manifest_version: {}",
                self.manifest_version
            )));
        }
        if self.protocol_version != PROTOCOL_VERSION {
            return Err(ProtoError::UnsupportedProtocolVersion {
                expected: PROTOCOL_VERSION,
                got: self.protocol_version,
            });
        }
        validate_slug("id", &self.id)?;
        validate_slug("channel_id", &self.channel_id)?;
        if self.display_name.trim().is_empty() {
            return Err(ProtoError::InvalidManifest(
                "display_name must not be empty".into(),
            ));
        }
        if self.version.trim().is_empty() {
            return Err(ProtoError::InvalidManifest(
                "version must not be empty".into(),
            ));
        }
        validate_entrypoint(&self.entrypoint)?;
        if !self.capabilities.iter().any(|c| c == "receive_text") {
            return Err(ProtoError::InvalidManifest(
                "channel plugin must declare receive_text capability".into(),
            ));
        }
        for env_name in self.required_env.iter().chain(self.optional_env.iter()) {
            validate_env_var_name(env_name)?;
        }
        for action in &self.actions {
            validate_action_name("action.name", &action.name)?;
        }
        if self.host_apps.len() > 16 {
            return Err(ProtoError::InvalidManifest(
                "host_apps must not exceed 16 entries".into(),
            ));
        }
        for app in &self.host_apps {
            validate_host_app_entry(app)?;
        }
        Ok(())
    }
}

fn validate_host_app_entry(value: &str) -> Result<(), ProtoError> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.len() > 256 {
        return Err(ProtoError::InvalidManifest(
            "host_apps entry length must be 1..=256".into(),
        ));
    }
    if trimmed.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(ProtoError::InvalidManifest(
            "host_apps entry must not contain control characters".into(),
        ));
    }
    if trimmed.contains("..") || trimmed.contains('\\') {
        return Err(ProtoError::InvalidManifest(
            "host_apps entry must not contain path traversal".into(),
        ));
    }
    Ok(())
}

pub fn validate_action_name(field: &str, value: &str) -> Result<(), ProtoError> {
    let bytes = value.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 {
        return Err(ProtoError::InvalidManifest(format!(
            "{field} length must be 1..=64"
        )));
    }
    if bytes.iter().any(|&b| b < 0x20 || b == 0x7f) {
        return Err(ProtoError::InvalidManifest(format!(
            "{field} must not contain control characters"
        )));
    }
    if !matches!(bytes[0], b'a'..=b'z' | b'0'..=b'9') {
        return Err(ProtoError::InvalidManifest(format!(
            "{field} must start with [a-z0-9]"
        )));
    }
    if bytes.last() == Some(&b'.') {
        return Err(ProtoError::InvalidManifest(format!(
            "{field} must not end with '.'"
        )));
    }
    if value.contains("..") {
        return Err(ProtoError::InvalidManifest(format!(
            "{field} must not contain '..'"
        )));
    }
    if !bytes
        .iter()
        .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'.' | b'-' | b'_'))
    {
        return Err(ProtoError::InvalidManifest(format!(
            "{field} contains invalid characters (allowed: [a-z0-9._-])"
        )));
    }
    Ok(())
}

fn validate_slug(field: &str, value: &str) -> Result<(), ProtoError> {
    let bytes = value.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 {
        return Err(ProtoError::InvalidManifest(format!(
            "{field} length must be 1..=64"
        )));
    }
    if !matches!(bytes[0], b'a'..=b'z' | b'0'..=b'9') {
        return Err(ProtoError::InvalidManifest(format!(
            "{field} must start with [a-z0-9]"
        )));
    }
    if !bytes
        .iter()
        .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_'))
    {
        return Err(ProtoError::InvalidManifest(format!(
            "{field} contains invalid characters"
        )));
    }
    Ok(())
}

fn validate_entrypoint(entrypoint: &str) -> Result<(), ProtoError> {
    if entrypoint.is_empty() || entrypoint.starts_with('/') || entrypoint.starts_with('\\') {
        return Err(ProtoError::InvalidManifest(
            "entrypoint must be a relative path".into(),
        ));
    }
    if entrypoint == "plugin.json" || entrypoint == "enabled" {
        return Err(ProtoError::InvalidManifest(
            "entrypoint cannot target reserved manifest files".into(),
        ));
    }
    for segment in entrypoint.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." || segment.contains('\\') {
            return Err(ProtoError::InvalidManifest(format!(
                "invalid entrypoint path segment: {segment:?}"
            )));
        }
    }
    Ok(())
}

fn validate_env_var_name(name: &str) -> Result<(), ProtoError> {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > 128 {
        return Err(ProtoError::InvalidManifest(format!(
            "invalid env var name: {name}"
        )));
    }
    if !matches!(bytes[0], b'A'..=b'Z' | b'_') {
        return Err(ProtoError::InvalidManifest(format!(
            "env var name must start with [A-Z_]: {name}"
        )));
    }
    if !bytes
        .iter()
        .all(|b| matches!(b, b'A'..=b'Z' | b'0'..=b'9' | b'_'))
    {
        return Err(ProtoError::InvalidManifest(format!(
            "env var name must be uppercase ASCII [A-Z0-9_]: {name}"
        )));
    }
    Ok(())
}

/// Summary of an installed plugin returned by management commands.
/// Never carries secret values — only env var names and `configured` state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginInfo {
    pub id: String,
    pub channel_id: String,
    pub display_name: String,
    pub version: String,
    pub enabled: bool,
    pub connected: bool,
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub required_env: Vec<String>,
    #[serde(default)]
    pub optional_env: Vec<String>,
    #[serde(default)]
    pub configured: bool,
    #[serde(default)]
    pub configured_keys: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(default)]
    pub actions: Vec<PluginActionSpec>,
    /// Strictly in-memory sanitized `data:image/...;base64,...` icon (<= 32 KiB) resolved
    /// from the plugin's real installed desktop app or live runtime status. Never persisted to disk.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
}

/// Plugin-declared platform-unique extension action (two-layer plugin capability model).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginActionSpec {
    pub name: String,
    pub description: String,
    #[serde(default)]
    pub input_schema: Value,
    #[serde(default)]
    pub requires_approval: bool,
}

/// Write-only secret configuration summary for a plugin.
/// Never contains secret values — only key names and boolean `configured`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginSecretStatus {
    pub plugin_id: String,
    pub configured: bool,
    pub configured_keys: Vec<String>,
}

/// Conversation kind reported by a channel plugin's live conversation list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginConversationKind {
    Direct,
    Group,
    Channel,
}

/// Metadata-only conversation entry returned on-demand by a channel plugin.
/// Never persisted to disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginConversation {
    pub conversation_id: String,
    pub title: String,
    pub kind: PluginConversationKind,
    #[serde(default)]
    pub unread_count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_activity_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_avatar: Option<String>,
}

/// Contact kind reported by a channel plugin's live contact/group directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginContactKind {
    Friend,
    Group,
    Other,
}

/// In-memory contact or group entry returned on-demand by a channel plugin.
/// Never persisted to disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginContact {
    pub contact_id: String,
    pub display_name: String,
    pub kind: PluginContactKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handle: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar: Option<String>,
}

/// Kind of interactive auth challenge emitted by a channel plugin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthChallengeKind {
    Qr,
    Fields,
    OauthUrl,
}

/// Generic input field description emitted by a plugin during `AuthChallenge`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthFieldSpec {
    pub key: String,
    pub label: String,
    #[serde(default)]
    pub secret: bool,
    #[serde(default)]
    pub required: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_value: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<String>,
}

/// Frozen Channel Plugin Protocol v1: host -> plugin NDJSON frame over stdin.
/// All new interactive auth frames are optional and backward-compatible.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HostToPlugin {
    Hello {
        protocol_version: u32,
        host_version: String,
    },
    Connect {
        channel_id: String,
        #[serde(default)]
        config: Value,
    },
    Send {
        request_id: String,
        conversation_id: String,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reply_to: Option<String>,
    },
    Status {
        request_id: String,
    },
    Shutdown {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    AuthStart {
        request_id: String,
        #[serde(default)]
        params: Value,
    },
    AuthPoll {
        request_id: String,
        session_id: String,
        #[serde(default)]
        params: Value,
    },
    ListConversations {
        request_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<usize>,
    },
    ListContacts {
        request_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        query: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<usize>,
    },
    FetchMessages {
        request_id: String,
        conversation_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<usize>,
    },
    InvokeAction {
        request_id: String,
        action: String,
        #[serde(default)]
        params: Value,
    },
}

/// Frozen Channel Plugin Protocol v1: plugin -> host NDJSON frame over stdout.
/// All new interactive auth frames are optional and backward-compatible.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PluginToHost {
    Hello {
        protocol_version: u32,
        plugin_id: String,
        channel_id: String,
        display_name: String,
        capabilities: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        actions: Vec<PluginActionSpec>,
    },
    Inbound {
        envelope: Envelope,
        text: String,
    },
    SendResult {
        request_id: String,
        ok: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timestamp_ms: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    Status {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        connected: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
    Shutdown {
        ok: bool,
    },
    AuthChallenge {
        request_id: String,
        session_id: String,
        kind: AuthChallengeKind,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        qr_url: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        oauth_url: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        fields: Vec<AuthFieldSpec>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
    AuthComplete {
        request_id: String,
        #[serde(default)]
        secrets: BTreeMap<String, String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
    AuthError {
        request_id: String,
        error: String,
        #[serde(default)]
        retryable: bool,
    },
    Conversations {
        request_id: String,
        #[serde(default)]
        conversations: Vec<PluginConversation>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    Contacts {
        request_id: String,
        #[serde(default)]
        contacts: Vec<PluginContact>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    Messages {
        request_id: String,
        conversation_id: String,
        #[serde(default)]
        messages: Vec<MessageView>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    ActionResult {
        request_id: String,
        ok: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        data: Option<Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// Optional strictly in-memory runtime channel icon override (`data:image/...;base64,...`, <= 32 KiB).
    ChannelIcon {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        icon: Option<String>,
    },
}
