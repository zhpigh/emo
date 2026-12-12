//! Account-scoped Downstream Engine, Role Profile (Bot / Agent), Cross-Channel Entity,
//! and 4-Layer Structured Cognitive Memory Vault persistence.
//!
//! Hard privacy invariants:
//! - Raw chat message bodies, chat transcripts, avatars, and plaintext API keys NEVER touch disk.
//! - Cognitive memories hold strictly bounded (`<= 280` chars) distilled facts with deterministic
//!   `fact_key` conflict-overwrite and optional `expires_at_ms` automatic decay.
//! - Entities marked `incognito = true` reject all memory writes and always yield zero memories.
//! - Every table carries `account_id` (default `'local'`) for strict multi-account isolation and
//!   future Google-login E2EE vault merge & sync.

use std::collections::{BTreeMap, BTreeSet};

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use hkdf::Hkdf;
use rand::RngCore;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::{FactStore, StoreError, StoreResult};

/// Default local-first account ID before optional cloud/Google login.
pub const DEFAULT_ACCOUNT_ID: &str = "local";

/// Built-in zero-friction default Bot ID.
pub const DEFAULT_BOT_ID: &str = "default-emo-bot";

/// Built-in zero-friction default Bot display name.
pub const DEFAULT_BOT_NAME: &str = "emo 助理";

/// Default mission for the zero-friction built-in Bot.
pub const DEFAULT_BOT_MISSION: &str =
    "默认通用助理，协助处理日常跨渠道沟通、待办跟进与个人偏好记忆";

/// Strict upper bound (Unicode scalar values) on a cognitive memory distillation.
pub const MAX_FACT_SUMMARY_CHARS: usize = 280;

/// Strict upper bound (Unicode scalar values) on a role mission description.
pub const MAX_MISSION_CHARS: usize = 280;

/// Strict upper bound (Unicode scalar values) on a normalized `fact_key`.
pub const MAX_FACT_KEY_CHARS: usize = 96;

const VAULT_E2EE_VERSION: u32 = 1;
const VAULT_HKDF_INFO: &[u8] = b"emo-cognitive-vault-e2ee-v1";

/// Allowlisted columns for `downstream_engines`.
pub const DOWNSTREAM_ENGINE_COLUMNS: &[&str] = &[
    "account_id",
    "id",
    "name",
    "kind",
    "provider",
    "command_or_endpoint",
    "model_override",
    "api_key_ref",
    "enabled",
    "is_default",
    "created_at_ms",
    "updated_at_ms",
];

/// Allowlisted columns for `role_profiles`.
pub const ROLE_PROFILE_COLUMNS: &[&str] = &[
    "account_id",
    "id",
    "name",
    "role_kind",
    "lifecycle",
    "parent_bot_id",
    "engine_id",
    "mission",
    "reply_policy",
    "is_default_bot",
    "created_at_ms",
    "updated_at_ms",
];

/// Allowlisted columns for `entity_identities`.
pub const ENTITY_IDENTITY_COLUMNS: &[&str] = &[
    "account_id",
    "entity_id",
    "display_name",
    "entity_kind",
    "incognito",
    "created_at_ms",
    "updated_at_ms",
];

/// Allowlisted columns for `entity_channel_links`.
pub const ENTITY_CHANNEL_LINK_COLUMNS: &[&str] = &[
    "account_id",
    "entity_id",
    "channel",
    "external_id",
    "created_at_ms",
];

/// Allowlisted columns for `cognitive_memories`.
pub const COGNITIVE_MEMORY_COLUMNS: &[&str] = &[
    "account_id",
    "id",
    "layer",
    "owner_id",
    "category",
    "fact_key",
    "fact_digest",
    "tags_json",
    "confidence",
    "importance",
    "source_kind",
    "status",
    "expires_at_ms",
    "hit_count",
    "created_at_ms",
    "updated_at_ms",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DownstreamEngineKind {
    LocalCli,
    ExternalApi,
    ExternalBot,
}

impl DownstreamEngineKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LocalCli => "local_cli",
            Self::ExternalApi => "external_api",
            Self::ExternalBot => "external_bot",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "local_cli" => Some(Self::LocalCli),
            "external_api" => Some(Self::ExternalApi),
            "external_bot" => Some(Self::ExternalBot),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownstreamEngineRecord {
    pub account_id: String,
    pub id: String,
    pub name: String,
    pub kind: DownstreamEngineKind,
    pub provider: String,
    pub command_or_endpoint: String,
    /// `None` means auto-follow the CLI's or provider's own default model.
    pub model_override: Option<String>,
    /// Keychain / environment reference ONLY — never a raw API key.
    pub api_key_ref: Option<String>,
    pub enabled: bool,
    pub is_default: bool,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoleKind {
    Bot,
    Agent,
}

impl RoleKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Bot => "bot",
            Self::Agent => "agent",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "bot" => Some(Self::Bot),
            "agent" => Some(Self::Agent),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoleLifecycle {
    Persistent,
    Ephemeral,
}

impl RoleLifecycle {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Persistent => "persistent",
            Self::Ephemeral => "ephemeral",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "persistent" => Some(Self::Persistent),
            "ephemeral" => Some(Self::Ephemeral),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoleReplyPolicy {
    RequireApproval,
    AutoReply,
    ManualOnly,
}

impl RoleReplyPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RequireApproval => "require_approval",
            Self::AutoReply => "auto_reply",
            Self::ManualOnly => "manual_only",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "require_approval" => Some(Self::RequireApproval),
            "auto_reply" => Some(Self::AutoReply),
            "manual_only" => Some(Self::ManualOnly),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleProfileRecord {
    pub account_id: String,
    pub id: String,
    pub name: String,
    pub role_kind: RoleKind,
    pub lifecycle: RoleLifecycle,
    pub parent_bot_id: Option<String>,
    pub engine_id: Option<String>,
    pub mission: String,
    pub reply_policy: RoleReplyPolicy,
    pub is_default_bot: bool,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntityKind {
    Person,
    Group,
}

impl EntityKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Person => "person",
            Self::Group => "group",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "person" => Some(Self::Person),
            "group" => Some(Self::Group),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EntityIdentityRecord {
    pub account_id: String,
    pub entity_id: String,
    pub display_name: String,
    pub entity_kind: EntityKind,
    pub incognito: bool,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EntityChannelLinkRecord {
    pub account_id: String,
    pub entity_id: String,
    pub channel: String,
    pub external_id: String,
    pub created_at_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryLayer {
    UserSelf,
    Entity,
    Role,
}

impl MemoryLayer {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::UserSelf => "user_self",
            Self::Entity => "entity",
            Self::Role => "role",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "user_self" | "user" => Some(Self::UserSelf),
            "entity" | "contact" | "group" => Some(Self::Entity),
            "role" | "bot" | "agent" => Some(Self::Role),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryCategory {
    Preference,
    Fact,
    Decision,
    Commitment,
    Rule,
    Lesson,
}

impl MemoryCategory {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Preference => "preference",
            Self::Fact => "fact",
            Self::Decision => "decision",
            Self::Commitment => "commitment",
            Self::Rule => "rule",
            Self::Lesson => "lesson",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "preference" => Some(Self::Preference),
            "fact" => Some(Self::Fact),
            "decision" => Some(Self::Decision),
            "commitment" => Some(Self::Commitment),
            "rule" => Some(Self::Rule),
            "lesson" => Some(Self::Lesson),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemorySourceKind {
    HumanEdit,
    AiExtracted,
    AgentRollup,
}

impl MemorySourceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::HumanEdit => "human_edit",
            Self::AiExtracted => "ai_extracted",
            Self::AgentRollup => "agent_rollup",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "human_edit" => Some(Self::HumanEdit),
            "ai_extracted" => Some(Self::AiExtracted),
            "agent_rollup" => Some(Self::AgentRollup),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryStatus {
    Active,
    Archived,
    PendingReview,
}

impl MemoryStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Archived => "archived",
            Self::PendingReview => "pending_review",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "active" => Some(Self::Active),
            "archived" => Some(Self::Archived),
            "pending_review" => Some(Self::PendingReview),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CognitiveMemoryRecord {
    pub account_id: String,
    pub id: String,
    pub layer: MemoryLayer,
    pub owner_id: String,
    pub category: MemoryCategory,
    pub fact_key: String,
    /// Strictly bounded (`<= 280` chars) distilled cognitive fact; stored in `fact_digest`.
    #[serde(alias = "fact_digest")]
    pub fact_summary: String,
    pub tags: Vec<String>,
    pub confidence: f32,
    pub importance: u8,
    pub source_kind: MemorySourceKind,
    pub status: MemoryStatus,
    pub expires_at_ms: Option<i64>,
    pub hit_count: u32,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AccountMergeReport {
    pub engines_merged: usize,
    pub roles_merged: usize,
    pub entities_merged: usize,
    pub links_merged: usize,
    pub memories_merged: usize,
}

/// Plaintext structured snapshot used strictly inside memory during E2EE export/import.
/// Contains zero raw message bodies, zero avatars, and zero plaintext API keys.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VaultSnapshot {
    pub version: u32,
    pub account_id: String,
    pub exported_at_ms: i64,
    pub engines: Vec<DownstreamEngineRecord>,
    pub roles: Vec<RoleProfileRecord>,
    pub entities: Vec<EntityIdentityRecord>,
    pub entity_links: Vec<EntityChannelLinkRecord>,
    pub memories: Vec<CognitiveMemoryRecord>,
}

/// Authenticated E2EE vault payload ready for cloud sync (e.g., Google-authenticated backup).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EncryptedVaultEnvelope {
    pub version: u32,
    pub account_id: String,
    pub exported_at_ms: i64,
    pub salt_hex: String,
    pub nonce_hex: String,
    pub ciphertext_hex: String,
    pub snapshot_sha256: String,
}

/// Deterministic normalization for `fact_key` used in conflict-overwrite upserts.
pub fn normalize_fact_key(raw: &str) -> StoreResult<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(StoreError::InvalidReference(
            "fact_key must not be empty".into(),
        ));
    }
    let mut out = String::with_capacity(trimmed.len().min(MAX_FACT_KEY_CHARS));
    let mut prev_sep = false;
    for ch in trimmed.chars() {
        if ch.is_control() {
            return Err(StoreError::InvalidReference(
                "fact_key must not contain control characters".into(),
            ));
        }
        if ch.is_whitespace() || matches!(ch, '/' | '\\' | ':' | '|' | ',' | ';') {
            if !out.is_empty() && !prev_sep {
                out.push('_');
                prev_sep = true;
            }
        } else {
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
            prev_sep = false;
        }
    }
    while out.ends_with('_') {
        out.pop();
    }
    if out.is_empty() {
        return Err(StoreError::InvalidReference(
            "fact_key normalized to empty string".into(),
        ));
    }
    if out.chars().count() > MAX_FACT_KEY_CHARS {
        return Err(StoreError::InvalidReference(format!(
            "fact_key exceeds {MAX_FACT_KEY_CHARS} chars"
        )));
    }
    Ok(out)
}

fn clean_account_id(raw: &str) -> StoreResult<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(DEFAULT_ACCOUNT_ID.to_string());
    }
    if trimmed.len() > 128 || trimmed.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(StoreError::InvalidReference(
            "invalid account_id identifier".into(),
        ));
    }
    Ok(trimmed.to_string())
}

fn clean_id(field: &str, raw: &str) -> StoreResult<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(StoreError::InvalidReference(format!(
            "{field} must not be empty"
        )));
    }
    if trimmed.len() > 160 || trimmed.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(StoreError::InvalidReference(format!(
            "{field} contains invalid characters or exceeds length limit"
        )));
    }
    Ok(trimmed.to_string())
}

fn validate_api_key_ref(raw: Option<&str>) -> StoreResult<Option<String>> {
    let Some(val) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if val.len() > 128 || val.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(StoreError::InvalidReference(
            "api_key_ref must be a compact keychain/env reference without whitespace".into(),
        ));
    }
    let lower = val.to_ascii_lowercase();
    for forbidden_prefix in [
        "sk-",
        "sk_",
        "pk_",
        "aiza",
        "ghp_",
        "gho_",
        "xoxb-",
        "xoxp-",
        "bearer ",
        "anthropic-",
    ] {
        if lower.starts_with(forbidden_prefix) {
            return Err(StoreError::InvalidReference(
                "plaintext API keys must never be persisted; pass a keychain/env api_key_ref instead"
                    .into(),
            ));
        }
    }
    Ok(Some(val.to_string()))
}

fn validate_fact_summary(raw: &str) -> StoreResult<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(StoreError::InvalidReference(
            "fact_summary must not be empty".into(),
        ));
    }
    if trimmed.contains('\n') || trimmed.contains('\r') {
        return Err(StoreError::InvalidReference(
            "fact_summary must be a single-line cognitive distillation, never a multi-line chat transcript"
                .into(),
        ));
    }
    if trimmed.chars().count() > MAX_FACT_SUMMARY_CHARS {
        return Err(StoreError::InvalidReference(format!(
            "fact_summary exceeds {MAX_FACT_SUMMARY_CHARS} chars"
        )));
    }
    let lower = trimmed.to_ascii_lowercase();
    if (lower.contains("user:") && lower.contains("assistant:"))
        || (lower.contains("human:") && lower.contains("ai:"))
    {
        return Err(StoreError::InvalidReference(
            "raw chat transcript dumps are forbidden in cognitive_memories".into(),
        ));
    }
    Ok(trimmed.to_string())
}

fn validate_mission(raw: &str) -> StoreResult<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(StoreError::InvalidReference(
            "role mission must not be empty".into(),
        ));
    }
    if trimmed.chars().count() > MAX_MISSION_CHARS {
        return Err(StoreError::InvalidReference(format!(
            "role mission exceeds {MAX_MISSION_CHARS} chars"
        )));
    }
    Ok(trimmed.to_string())
}

fn sanitize_tags(tags: &[String]) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for tag in tags {
        let t = tag.trim().to_ascii_lowercase();
        if !t.is_empty() && t.chars().count() <= 32 && seen.insert(t.clone()) {
            out.push(t);
        }
    }
    out
}

fn derive_vault_key(master_key: &[u8; 32], salt: &[u8; 16]) -> StoreResult<Zeroizing<[u8; 32]>> {
    let hk = Hkdf::<Sha256>::new(Some(salt), master_key);
    let mut derived = Zeroizing::new([0u8; 32]);
    hk.expand(VAULT_HKDF_INFO, derived.as_mut())
        .map_err(|_| StoreError::Crypto("HKDF expansion failed".into()))?;
    Ok(derived)
}

/// Decrypts an `EncryptedVaultEnvelope` using the account's 32-byte E2EE master key.
pub fn decrypt_vault_payload(
    envelope: &EncryptedVaultEnvelope,
    master_key: &[u8; 32],
) -> StoreResult<VaultSnapshot> {
    if envelope.version != VAULT_E2EE_VERSION {
        return Err(StoreError::Crypto(format!(
            "unsupported vault version {}",
            envelope.version
        )));
    }
    let salt_vec = hex::decode(&envelope.salt_hex)
        .map_err(|e| StoreError::Crypto(format!("invalid salt hex: {e}")))?;
    let salt: [u8; 16] = salt_vec
        .try_into()
        .map_err(|_| StoreError::Crypto("invalid salt length".into()))?;
    let nonce_vec = hex::decode(&envelope.nonce_hex)
        .map_err(|e| StoreError::Crypto(format!("invalid nonce hex: {e}")))?;
    let nonce_bytes: [u8; 12] = nonce_vec
        .try_into()
        .map_err(|_| StoreError::Crypto("invalid nonce length".into()))?;
    let ciphertext = hex::decode(&envelope.ciphertext_hex)
        .map_err(|e| StoreError::Crypto(format!("invalid ciphertext hex: {e}")))?;

    let derived = derive_vault_key(master_key, &salt)?;
    let cipher = ChaCha20Poly1305::new(Key::from_slice(derived.as_ref()));
    let plaintext = Zeroizing::new(
        cipher
            .decrypt(
                Nonce::from_slice(&nonce_bytes),
                Payload {
                    msg: &ciphertext,
                    aad: envelope.account_id.as_bytes(),
                },
            )
            .map_err(|_| StoreError::Crypto("AEAD authentication failed".into()))?,
    );

    let mut hasher = Sha256::new();
    hasher.update(plaintext.as_slice());
    let actual_sha = hex::encode(hasher.finalize());
    if actual_sha != envelope.snapshot_sha256 {
        return Err(StoreError::Crypto("snapshot SHA-256 mismatch".into()));
    }

    let snapshot: VaultSnapshot = serde_json::from_slice(plaintext.as_slice())
        .map_err(|e| StoreError::Crypto(format!("invalid vault snapshot JSON: {e}")))?;
    Ok(snapshot)
}

impl FactStore {
    // -------------------------------------------------------------------------
    // 1. Downstream Engines
    // -------------------------------------------------------------------------

    pub fn upsert_downstream_engine(
        &self,
        engine: &DownstreamEngineRecord,
    ) -> StoreResult<DownstreamEngineRecord> {
        let account_id = clean_account_id(&engine.account_id)?;
        let id = clean_id("engine.id", &engine.id)?;
        let name = clean_id("engine.name", &engine.name)?;
        let provider = clean_id("engine.provider", &engine.provider)?;
        let command_or_endpoint =
            clean_id("engine.command_or_endpoint", &engine.command_or_endpoint)?;
        let model_override = engine
            .model_override
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let api_key_ref = validate_api_key_ref(engine.api_key_ref.as_deref())?;

        let tx = self.conn.unchecked_transaction()?;
        if engine.is_default {
            tx.execute(
                "UPDATE downstream_engines SET is_default = 0 WHERE account_id = ?1 AND id <> ?2",
                params![account_id, id],
            )?;
        }
        tx.execute(
            "INSERT INTO downstream_engines
             (account_id, id, name, kind, provider, command_or_endpoint, model_override,
              api_key_ref, enabled, is_default, created_at_ms, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
             ON CONFLICT(account_id, id) DO UPDATE SET
               name = excluded.name,
               kind = excluded.kind,
               provider = excluded.provider,
               command_or_endpoint = excluded.command_or_endpoint,
               model_override = excluded.model_override,
               api_key_ref = excluded.api_key_ref,
               enabled = excluded.enabled,
               is_default = excluded.is_default,
               updated_at_ms = excluded.updated_at_ms",
            params![
                account_id,
                id,
                name,
                engine.kind.as_str(),
                provider,
                command_or_endpoint,
                model_override,
                api_key_ref,
                i64::from(engine.enabled),
                i64::from(engine.is_default),
                engine.created_at_ms,
                engine.updated_at_ms,
            ],
        )?;
        tx.commit()?;

        self.get_downstream_engine(&account_id, &id)?
            .ok_or_else(|| StoreError::InvalidReference("upserted engine missing".into()))
    }

    pub fn get_downstream_engine(
        &self,
        account_id: &str,
        id: &str,
    ) -> StoreResult<Option<DownstreamEngineRecord>> {
        let account_id = clean_account_id(account_id)?;
        let row = self
            .conn
            .query_row(
                "SELECT account_id, id, name, kind, provider, command_or_endpoint, model_override,
                        api_key_ref, enabled, is_default, created_at_ms, updated_at_ms
                 FROM downstream_engines
                 WHERE account_id = ?1 AND id = ?2",
                params![account_id, id.trim()],
                map_engine_row,
            )
            .optional()?;
        Ok(row)
    }

    pub fn get_default_downstream_engine(
        &self,
        account_id: &str,
    ) -> StoreResult<Option<DownstreamEngineRecord>> {
        let account_id = clean_account_id(account_id)?;
        let row = self
            .conn
            .query_row(
                "SELECT account_id, id, name, kind, provider, command_or_endpoint, model_override,
                        api_key_ref, enabled, is_default, created_at_ms, updated_at_ms
                 FROM downstream_engines
                 WHERE account_id = ?1 AND enabled = 1
                 ORDER BY is_default DESC, updated_at_ms DESC, id ASC
                 LIMIT 1",
                params![account_id],
                map_engine_row,
            )
            .optional()?;
        Ok(row)
    }

    pub fn list_downstream_engines(
        &self,
        account_id: &str,
    ) -> StoreResult<Vec<DownstreamEngineRecord>> {
        let account_id = clean_account_id(account_id)?;
        let mut stmt = self.conn.prepare(
            "SELECT account_id, id, name, kind, provider, command_or_endpoint, model_override,
                    api_key_ref, enabled, is_default, created_at_ms, updated_at_ms
             FROM downstream_engines
             WHERE account_id = ?1
             ORDER BY is_default DESC, enabled DESC, name ASC, id ASC",
        )?;
        let rows = stmt
            .query_map(params![account_id], map_engine_row)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn delete_downstream_engine(&self, account_id: &str, id: &str) -> StoreResult<bool> {
        let account_id = clean_account_id(account_id)?;
        let affected = self.conn.execute(
            "DELETE FROM downstream_engines WHERE account_id = ?1 AND id = ?2",
            params![account_id, id.trim()],
        )?;
        Ok(affected > 0)
    }

    // -------------------------------------------------------------------------
    // 2. Role Profiles (Bot & Agent) + Default Bot Seed
    // -------------------------------------------------------------------------

    /// Idempotently creates the zero-friction built-in default Bot (`emo 助理`)
    /// so beginners never need to configure Bot/Agent concepts on Day 1.
    pub fn ensure_default_bot(
        &self,
        account_id: &str,
        now_ms: i64,
    ) -> StoreResult<RoleProfileRecord> {
        let account_id = clean_account_id(account_id)?;
        if let Some(existing) = self.get_role_profile(&account_id, DEFAULT_BOT_ID)? {
            return Ok(existing);
        }
        let default_bot = RoleProfileRecord {
            account_id,
            id: DEFAULT_BOT_ID.to_string(),
            name: DEFAULT_BOT_NAME.to_string(),
            role_kind: RoleKind::Bot,
            lifecycle: RoleLifecycle::Persistent,
            parent_bot_id: None,
            engine_id: None,
            mission: DEFAULT_BOT_MISSION.to_string(),
            reply_policy: RoleReplyPolicy::RequireApproval,
            is_default_bot: true,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
        };
        self.upsert_role_profile(&default_bot)
    }

    pub fn upsert_role_profile(
        &self,
        profile: &RoleProfileRecord,
    ) -> StoreResult<RoleProfileRecord> {
        let account_id = clean_account_id(&profile.account_id)?;
        let id = clean_id("role.id", &profile.id)?;
        let name = clean_id("role.name", &profile.name)?;
        let mission = validate_mission(&profile.mission)?;

        if profile.role_kind == RoleKind::Bot && profile.lifecycle != RoleLifecycle::Persistent {
            return Err(StoreError::InvalidReference(
                "bot roles must use persistent lifecycle".into(),
            ));
        }
        if profile.role_kind == RoleKind::Bot && profile.parent_bot_id.is_some() {
            return Err(StoreError::InvalidReference(
                "bot roles cannot have a parent_bot_id".into(),
            ));
        }
        if profile.is_default_bot && profile.role_kind != RoleKind::Bot {
            return Err(StoreError::InvalidReference(
                "only a bot role can be marked is_default_bot".into(),
            ));
        }
        let parent_bot_id = profile
            .parent_bot_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let engine_id = profile
            .engine_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);

        let tx = self.conn.unchecked_transaction()?;
        if profile.is_default_bot {
            tx.execute(
                "UPDATE role_profiles SET is_default_bot = 0 WHERE account_id = ?1 AND id <> ?2",
                params![account_id, id],
            )?;
        }
        tx.execute(
            "INSERT INTO role_profiles
             (account_id, id, name, role_kind, lifecycle, parent_bot_id, engine_id,
              mission, reply_policy, is_default_bot, created_at_ms, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
             ON CONFLICT(account_id, id) DO UPDATE SET
               name = excluded.name,
               role_kind = excluded.role_kind,
               lifecycle = excluded.lifecycle,
               parent_bot_id = excluded.parent_bot_id,
               engine_id = excluded.engine_id,
               mission = excluded.mission,
               reply_policy = excluded.reply_policy,
               is_default_bot = excluded.is_default_bot,
               updated_at_ms = excluded.updated_at_ms",
            params![
                account_id,
                id,
                name,
                profile.role_kind.as_str(),
                profile.lifecycle.as_str(),
                parent_bot_id,
                engine_id,
                mission,
                profile.reply_policy.as_str(),
                i64::from(profile.is_default_bot),
                profile.created_at_ms,
                profile.updated_at_ms,
            ],
        )?;
        tx.commit()?;

        self.get_role_profile(&account_id, &id)?
            .ok_or_else(|| StoreError::InvalidReference("upserted role profile missing".into()))
    }

    pub fn get_role_profile(
        &self,
        account_id: &str,
        id: &str,
    ) -> StoreResult<Option<RoleProfileRecord>> {
        let account_id = clean_account_id(account_id)?;
        let row = self
            .conn
            .query_row(
                "SELECT account_id, id, name, role_kind, lifecycle, parent_bot_id, engine_id,
                        mission, reply_policy, is_default_bot, created_at_ms, updated_at_ms
                 FROM role_profiles
                 WHERE account_id = ?1 AND id = ?2",
                params![account_id, id.trim()],
                map_role_row,
            )
            .optional()?;
        Ok(row)
    }

    pub fn get_default_bot(&self, account_id: &str) -> StoreResult<Option<RoleProfileRecord>> {
        let account_id = clean_account_id(account_id)?;
        let row = self
            .conn
            .query_row(
                "SELECT account_id, id, name, role_kind, lifecycle, parent_bot_id, engine_id,
                        mission, reply_policy, is_default_bot, created_at_ms, updated_at_ms
                 FROM role_profiles
                 WHERE account_id = ?1 AND role_kind = 'bot'
                 ORDER BY is_default_bot DESC, updated_at_ms DESC, id ASC
                 LIMIT 1",
                params![account_id],
                map_role_row,
            )
            .optional()?;
        Ok(row)
    }

    pub fn list_role_profiles(
        &self,
        account_id: &str,
        role_kind: Option<RoleKind>,
    ) -> StoreResult<Vec<RoleProfileRecord>> {
        let account_id = clean_account_id(account_id)?;
        if let Some(kind) = role_kind {
            let mut stmt = self.conn.prepare(
                "SELECT account_id, id, name, role_kind, lifecycle, parent_bot_id, engine_id,
                        mission, reply_policy, is_default_bot, created_at_ms, updated_at_ms
                 FROM role_profiles
                 WHERE account_id = ?1 AND role_kind = ?2
                 ORDER BY is_default_bot DESC, name ASC, id ASC",
            )?;
            let rows = stmt
                .query_map(params![account_id, kind.as_str()], map_role_row)?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        } else {
            let mut stmt = self.conn.prepare(
                "SELECT account_id, id, name, role_kind, lifecycle, parent_bot_id, engine_id,
                        mission, reply_policy, is_default_bot, created_at_ms, updated_at_ms
                 FROM role_profiles
                 WHERE account_id = ?1
                 ORDER BY role_kind ASC, is_default_bot DESC, name ASC, id ASC",
            )?;
            let rows = stmt
                .query_map(params![account_id], map_role_row)?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        }
    }

    pub fn delete_role_profile(&self, account_id: &str, id: &str) -> StoreResult<bool> {
        let account_id = clean_account_id(account_id)?;
        let affected = self.conn.execute(
            "DELETE FROM role_profiles WHERE account_id = ?1 AND id = ?2",
            params![account_id, id.trim()],
        )?;
        Ok(affected > 0)
    }

    // -------------------------------------------------------------------------
    // 3. Cross-Channel Entity Identities & Channel Links (Incognito-aware)
    // -------------------------------------------------------------------------

    pub fn upsert_entity_identity(
        &self,
        entity: &EntityIdentityRecord,
    ) -> StoreResult<EntityIdentityRecord> {
        let account_id = clean_account_id(&entity.account_id)?;
        let entity_id = clean_id("entity.entity_id", &entity.entity_id)?;
        let display_name = clean_id("entity.display_name", &entity.display_name)?;
        self.conn.execute(
            "INSERT INTO entity_identities
             (account_id, entity_id, display_name, entity_kind, incognito, created_at_ms, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(account_id, entity_id) DO UPDATE SET
               display_name = excluded.display_name,
               entity_kind = excluded.entity_kind,
               incognito = excluded.incognito,
               updated_at_ms = excluded.updated_at_ms",
            params![
                account_id,
                entity_id,
                display_name,
                entity.entity_kind.as_str(),
                i64::from(entity.incognito),
                entity.created_at_ms,
                entity.updated_at_ms,
            ],
        )?;
        self.get_entity_identity(&account_id, &entity_id)?
            .ok_or_else(|| StoreError::InvalidReference("upserted entity missing".into()))
    }

    pub fn get_entity_identity(
        &self,
        account_id: &str,
        entity_id: &str,
    ) -> StoreResult<Option<EntityIdentityRecord>> {
        let account_id = clean_account_id(account_id)?;
        let row = self
            .conn
            .query_row(
                "SELECT account_id, entity_id, display_name, entity_kind, incognito, created_at_ms, updated_at_ms
                 FROM entity_identities
                 WHERE account_id = ?1 AND entity_id = ?2",
                params![account_id, entity_id.trim()],
                map_entity_row,
            )
            .optional()?;
        Ok(row)
    }

    pub fn list_entity_identities(
        &self,
        account_id: &str,
    ) -> StoreResult<Vec<EntityIdentityRecord>> {
        let account_id = clean_account_id(account_id)?;
        let mut stmt = self.conn.prepare(
            "SELECT account_id, entity_id, display_name, entity_kind, incognito, created_at_ms, updated_at_ms
             FROM entity_identities
             WHERE account_id = ?1
             ORDER BY display_name ASC, entity_id ASC",
        )?;
        let rows = stmt
            .query_map(params![account_id], map_entity_row)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Toggles incognito ("无痕模式: 0 记忆留痕") on an entity.
    /// When enabling incognito with `purge_existing = true`, deletes all persisted entity memories
    /// stored under the entity or its linked channels.
    pub fn set_entity_incognito(
        &self,
        account_id: &str,
        entity_id: &str,
        incognito: bool,
        purge_existing: bool,
        now_ms: i64,
    ) -> StoreResult<bool> {
        let account_id = clean_account_id(account_id)?;
        let entity_id = clean_id("entity_id", entity_id)?;
        let affected = self.conn.execute(
            "UPDATE entity_identities
             SET incognito = ?1, updated_at_ms = ?2
             WHERE account_id = ?3 AND entity_id = ?4",
            params![i64::from(incognito), now_ms, account_id, entity_id],
        )?;
        if affected > 0 && incognito && purge_existing {
            self.purge_entity_memories(&account_id, &entity_id)?;
        }
        Ok(affected > 0)
    }

    pub fn link_entity_channel(
        &self,
        account_id: &str,
        entity_id: &str,
        channel: &str,
        external_id: &str,
        now_ms: i64,
    ) -> StoreResult<EntityChannelLinkRecord> {
        let account_id = clean_account_id(account_id)?;
        let entity_id = clean_id("entity_id", entity_id)?;
        let channel = clean_id("channel", channel)?.to_ascii_lowercase();
        let external_id = clean_id("external_id", external_id)?;

        if self.get_entity_identity(&account_id, &entity_id)?.is_none() {
            return Err(StoreError::InvalidReference(format!(
                "entity_id `{entity_id}` does not exist in account `{account_id}`"
            )));
        }

        self.conn.execute(
            "INSERT INTO entity_channel_links
             (account_id, entity_id, channel, external_id, created_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(account_id, channel, external_id) DO UPDATE SET
               entity_id = excluded.entity_id,
               created_at_ms = excluded.created_at_ms",
            params![account_id, entity_id, channel, external_id, now_ms],
        )?;

        Ok(EntityChannelLinkRecord {
            account_id,
            entity_id,
            channel,
            external_id,
            created_at_ms: now_ms,
        })
    }

    pub fn unlink_entity_channel(
        &self,
        account_id: &str,
        channel: &str,
        external_id: &str,
    ) -> StoreResult<bool> {
        let account_id = clean_account_id(account_id)?;
        let affected = self.conn.execute(
            "DELETE FROM entity_channel_links
             WHERE account_id = ?1 AND channel = ?2 AND external_id = ?3",
            params![
                account_id,
                channel.trim().to_ascii_lowercase(),
                external_id.trim()
            ],
        )?;
        Ok(affected > 0)
    }

    pub fn list_entity_channel_links(
        &self,
        account_id: &str,
        entity_id: Option<&str>,
    ) -> StoreResult<Vec<EntityChannelLinkRecord>> {
        let account_id = clean_account_id(account_id)?;
        if let Some(eid) = entity_id {
            let mut stmt = self.conn.prepare(
                "SELECT account_id, entity_id, channel, external_id, created_at_ms
                 FROM entity_channel_links
                 WHERE account_id = ?1 AND entity_id = ?2
                 ORDER BY channel ASC, external_id ASC",
            )?;
            let rows = stmt
                .query_map(params![account_id, eid.trim()], map_entity_link_row)?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        } else {
            let mut stmt = self.conn.prepare(
                "SELECT account_id, entity_id, channel, external_id, created_at_ms
                 FROM entity_channel_links
                 WHERE account_id = ?1
                 ORDER BY entity_id ASC, channel ASC, external_id ASC",
            )?;
            let rows = stmt
                .query_map(params![account_id], map_entity_link_row)?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        }
    }

    pub fn resolve_entity_by_channel(
        &self,
        account_id: &str,
        channel: &str,
        external_id: &str,
    ) -> StoreResult<Option<EntityIdentityRecord>> {
        let account_id = clean_account_id(account_id)?;
        let row = self
            .conn
            .query_row(
                "SELECT e.account_id, e.entity_id, e.display_name, e.entity_kind, e.incognito,
                        e.created_at_ms, e.updated_at_ms
                 FROM entity_identities e
                 INNER JOIN entity_channel_links l
                    ON e.account_id = l.account_id AND e.entity_id = l.entity_id
                 WHERE l.account_id = ?1 AND l.channel = ?2 AND l.external_id = ?3",
                params![
                    account_id,
                    channel.trim().to_ascii_lowercase(),
                    external_id.trim()
                ],
                map_entity_row,
            )
            .optional()?;
        Ok(row)
    }

    /// Checks whether an entity owner (`entity_id` or `channel:external_id`) is marked incognito.
    pub fn is_entity_owner_incognito(&self, account_id: &str, owner_id: &str) -> StoreResult<bool> {
        let account_id = clean_account_id(account_id)?;
        let owner_id = owner_id.trim();
        if let Some(entity) = self.get_entity_identity(&account_id, owner_id)? {
            return Ok(entity.incognito);
        }
        if let Some((ch, ext)) = owner_id.split_once(':')
            && let Some(entity) = self.resolve_entity_by_channel(&account_id, ch, ext)?
        {
            return Ok(entity.incognito);
        }
        Ok(false)
    }

    /// Merges `merge_entity_id` into `keep_entity_id`, re-pointing channel links and consolidating
    /// entity memories under `keep_entity_id` (preserving incognito if either entity was incognito).
    pub fn merge_entities(
        &self,
        account_id: &str,
        keep_entity_id: &str,
        merge_entity_id: &str,
        now_ms: i64,
    ) -> StoreResult<()> {
        let account_id = clean_account_id(account_id)?;
        let keep_id = clean_id("keep_entity_id", keep_entity_id)?;
        let merge_id = clean_id("merge_entity_id", merge_entity_id)?;
        if keep_id == merge_id {
            return Ok(());
        }
        let keep = self
            .get_entity_identity(&account_id, &keep_id)?
            .ok_or_else(|| {
                StoreError::InvalidReference(format!("keep_entity_id `{keep_id}` not found"))
            })?;
        let merge = self
            .get_entity_identity(&account_id, &merge_id)?
            .ok_or_else(|| {
                StoreError::InvalidReference(format!("merge_entity_id `{merge_id}` not found"))
            })?;

        let merged_incognito = keep.incognito || merge.incognito;
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "UPDATE entity_identities SET incognito = ?1, updated_at_ms = ?2
             WHERE account_id = ?3 AND entity_id = ?4",
            params![i64::from(merged_incognito), now_ms, account_id, keep_id],
        )?;
        tx.execute(
            "UPDATE entity_channel_links SET entity_id = ?1
             WHERE account_id = ?2 AND entity_id = ?3",
            params![keep_id, account_id, merge_id],
        )?;

        if merged_incognito {
            tx.execute(
                "DELETE FROM cognitive_memories
                 WHERE account_id = ?1 AND layer = 'entity' AND owner_id IN (?2, ?3)",
                params![account_id, keep_id, merge_id],
            )?;
        } else {
            // Re-point non-conflicting memories; resolve conflicts by keeping newest updated_at_ms.
            let mut stmt = tx.prepare(
                "SELECT account_id, id, layer, owner_id, category, fact_key, fact_digest,
                        tags_json, confidence, importance, source_kind, status, expires_at_ms,
                        hit_count, created_at_ms, updated_at_ms
                 FROM cognitive_memories
                 WHERE account_id = ?1 AND layer = 'entity' AND owner_id = ?2",
            )?;
            let incoming = stmt
                .query_map(params![account_id, merge_id], map_memory_row)?
                .collect::<Result<Vec<_>, _>>()?;
            drop(stmt);

            for mem in incoming {
                let tags_json = serde_json::to_string(&mem.tags).unwrap_or_else(|_| "[]".into());
                tx.execute(
                    "INSERT INTO cognitive_memories
                     (account_id, id, layer, owner_id, category, fact_key, fact_digest, tags_json,
                      confidence, importance, source_kind, status, expires_at_ms, hit_count,
                      created_at_ms, updated_at_ms)
                     VALUES (?1, ?2, 'entity', ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
                     ON CONFLICT(account_id, layer, owner_id, fact_key) DO UPDATE SET
                       category = CASE WHEN excluded.updated_at_ms >= cognitive_memories.updated_at_ms THEN excluded.category ELSE cognitive_memories.category END,
                       fact_digest = CASE WHEN excluded.updated_at_ms >= cognitive_memories.updated_at_ms THEN excluded.fact_digest ELSE cognitive_memories.fact_digest END,
                       tags_json = CASE WHEN excluded.updated_at_ms >= cognitive_memories.updated_at_ms THEN excluded.tags_json ELSE cognitive_memories.tags_json END,
                       confidence = CASE WHEN excluded.updated_at_ms >= cognitive_memories.updated_at_ms THEN excluded.confidence ELSE cognitive_memories.confidence END,
                       importance = CASE WHEN excluded.updated_at_ms >= cognitive_memories.updated_at_ms THEN excluded.importance ELSE cognitive_memories.importance END,
                       source_kind = CASE WHEN excluded.updated_at_ms >= cognitive_memories.updated_at_ms THEN excluded.source_kind ELSE cognitive_memories.source_kind END,
                       status = CASE WHEN excluded.updated_at_ms >= cognitive_memories.updated_at_ms THEN excluded.status ELSE cognitive_memories.status END,
                       expires_at_ms = CASE WHEN excluded.updated_at_ms >= cognitive_memories.updated_at_ms THEN excluded.expires_at_ms ELSE cognitive_memories.expires_at_ms END,
                       hit_count = cognitive_memories.hit_count + excluded.hit_count,
                       updated_at_ms = MAX(cognitive_memories.updated_at_ms, excluded.updated_at_ms)",
                    params![
                        account_id,
                        format!("{}_merged", mem.id),
                        keep_id,
                        mem.category.as_str(),
                        mem.fact_key,
                        mem.fact_summary,
                        tags_json,
                        f64::from(mem.confidence),
                        i64::from(mem.importance),
                        mem.source_kind.as_str(),
                        mem.status.as_str(),
                        mem.expires_at_ms,
                        i64::from(mem.hit_count),
                        mem.created_at_ms,
                        mem.updated_at_ms,
                    ],
                )?;
            }
            tx.execute(
                "DELETE FROM cognitive_memories
                 WHERE account_id = ?1 AND layer = 'entity' AND owner_id = ?2",
                params![account_id, merge_id],
            )?;
        }

        tx.execute(
            "DELETE FROM entity_identities WHERE account_id = ?1 AND entity_id = ?2",
            params![account_id, merge_id],
        )?;
        tx.commit()?;
        Ok(())
    }

    // -------------------------------------------------------------------------
    // 4. Cognitive Memory Vault (Conflict-Overwrite + Decay + Incognito Guard)
    // -------------------------------------------------------------------------

    /// Inserts or conflict-overwrites a structured cognitive memory on
    /// `(account_id, layer, owner_id, fact_key)`.
    ///
    /// - Refuses writes for any entity marked `incognito == true`.
    /// - Rejects raw multi-line chat transcripts and facts exceeding 280 chars.
    /// - Overwrites contradictory duplicates deterministically by normalized `fact_key`.
    pub fn upsert_cognitive_memory(
        &self,
        mem: &CognitiveMemoryRecord,
    ) -> StoreResult<CognitiveMemoryRecord> {
        let account_id = clean_account_id(&mem.account_id)?;
        let id = clean_id("memory.id", &mem.id)?;
        let mut owner_id = clean_id("memory.owner_id", &mem.owner_id)?;
        let fact_key = normalize_fact_key(&mem.fact_key)?;
        let fact_summary = validate_fact_summary(&mem.fact_summary)?;
        if !mem.confidence.is_finite() || !(0.0..=1.0).contains(&mem.confidence) {
            return Err(StoreError::InvalidReference(
                "memory confidence must be within 0.0..=1.0".into(),
            ));
        }
        if !(1..=5).contains(&mem.importance) {
            return Err(StoreError::InvalidReference(
                "memory importance must be within 1..=5".into(),
            ));
        }

        if mem.layer == MemoryLayer::UserSelf {
            owner_id = account_id.clone();
        } else if mem.layer == MemoryLayer::Entity {
            // Canonicalize channel:external_id to linked entity_id if linked, and ALWAYS enforce incognito.
            if let Some((ch, ext)) = owner_id.split_once(':')
                && let Some(entity) = self.resolve_entity_by_channel(&account_id, ch, ext)?
            {
                if entity.incognito {
                    return Err(StoreError::IncognitoBlocked(entity.entity_id));
                }
                owner_id = entity.entity_id;
            } else if self.is_entity_owner_incognito(&account_id, &owner_id)? {
                return Err(StoreError::IncognitoBlocked(owner_id));
            }
        }

        let tags = sanitize_tags(&mem.tags);
        let tags_json = serde_json::to_string(&tags).unwrap_or_else(|_| "[]".into());

        self.conn.execute(
            "INSERT INTO cognitive_memories
             (account_id, id, layer, owner_id, category, fact_key, fact_digest, tags_json,
              confidence, importance, source_kind, status, expires_at_ms, hit_count,
              created_at_ms, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)
             ON CONFLICT(account_id, layer, owner_id, fact_key) DO UPDATE SET
               category = excluded.category,
               fact_digest = excluded.fact_digest,
               tags_json = excluded.tags_json,
               confidence = excluded.confidence,
               importance = excluded.importance,
               source_kind = excluded.source_kind,
               status = excluded.status,
               expires_at_ms = excluded.expires_at_ms,
               updated_at_ms = excluded.updated_at_ms",
            params![
                account_id,
                id,
                mem.layer.as_str(),
                owner_id,
                mem.category.as_str(),
                fact_key,
                fact_summary,
                tags_json,
                f64::from(mem.confidence),
                i64::from(mem.importance),
                mem.source_kind.as_str(),
                mem.status.as_str(),
                mem.expires_at_ms,
                i64::from(mem.hit_count),
                mem.created_at_ms,
                mem.updated_at_ms,
            ],
        )?;

        self.conn
            .query_row(
                "SELECT account_id, id, layer, owner_id, category, fact_key, fact_digest,
                        tags_json, confidence, importance, source_kind, status, expires_at_ms,
                        hit_count, created_at_ms, updated_at_ms
                 FROM cognitive_memories
                 WHERE account_id = ?1 AND layer = ?2 AND owner_id = ?3 AND fact_key = ?4",
                params![account_id, mem.layer.as_str(), owner_id, fact_key],
                map_memory_row,
            )
            .map_err(Into::into)
    }

    pub fn get_cognitive_memory(
        &self,
        account_id: &str,
        id: &str,
    ) -> StoreResult<Option<CognitiveMemoryRecord>> {
        let account_id = clean_account_id(account_id)?;
        let row = self
            .conn
            .query_row(
                "SELECT account_id, id, layer, owner_id, category, fact_key, fact_digest,
                        tags_json, confidence, importance, source_kind, status, expires_at_ms,
                        hit_count, created_at_ms, updated_at_ms
                 FROM cognitive_memories
                 WHERE account_id = ?1 AND id = ?2",
                params![account_id, id.trim()],
                map_memory_row,
            )
            .optional()?;
        Ok(row)
    }

    pub fn list_cognitive_memories(
        &self,
        account_id: &str,
        layer: Option<MemoryLayer>,
        owner_id: Option<&str>,
        status: Option<MemoryStatus>,
    ) -> StoreResult<Vec<CognitiveMemoryRecord>> {
        let account_id = clean_account_id(account_id)?;
        let mut sql = String::from(
            "SELECT account_id, id, layer, owner_id, category, fact_key, fact_digest,
                    tags_json, confidence, importance, source_kind, status, expires_at_ms,
                    hit_count, created_at_ms, updated_at_ms
             FROM cognitive_memories
             WHERE account_id = ?1",
        );
        let mut owned_params: Vec<String> = vec![account_id.clone()];
        if let Some(l) = layer {
            owned_params.push(l.as_str().to_string());
            sql.push_str(&format!(" AND layer = ?{}", owned_params.len()));
        }
        if let Some(o) = owner_id.map(str::trim).filter(|s| !s.is_empty()) {
            owned_params.push(o.to_string());
            sql.push_str(&format!(" AND owner_id = ?{}", owned_params.len()));
        }
        if let Some(s) = status {
            owned_params.push(s.as_str().to_string());
            sql.push_str(&format!(" AND status = ?{}", owned_params.len()));
        }
        sql.push_str(" ORDER BY importance DESC, updated_at_ms DESC, id ASC");

        let mut stmt = self.conn.prepare(&sql)?;
        let param_refs: Vec<&dyn rusqlite::ToSql> = owned_params
            .iter()
            .map(|s| s as &dyn rusqlite::ToSql)
            .collect();
        let rows = stmt
            .query_map(param_refs.as_slice(), map_memory_row)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Loads active entity memories for an entity (by `entity_id` or linked `(channel, external_id)`),
    /// automatically honoring cross-channel links and returning zero memories for incognito entities.
    pub fn load_memories_for_entity(
        &self,
        account_id: &str,
        entity_or_channel_owner: &str,
        now_ms: i64,
    ) -> StoreResult<Vec<CognitiveMemoryRecord>> {
        let account_id = clean_account_id(account_id)?;
        let raw_owner = entity_or_channel_owner.trim();
        if raw_owner.is_empty() {
            return Ok(Vec::new());
        }

        let resolved_entity =
            if let Some(entity) = self.get_entity_identity(&account_id, raw_owner)? {
                Some(entity)
            } else if let Some((ch, ext)) = raw_owner.split_once(':') {
                self.resolve_entity_by_channel(&account_id, ch, ext)?
            } else {
                None
            };

        let mut owner_keys = BTreeSet::new();
        if let Some(entity) = resolved_entity {
            if entity.incognito {
                return Ok(Vec::new());
            }
            owner_keys.insert(entity.entity_id.clone());
            for link in self.list_entity_channel_links(&account_id, Some(&entity.entity_id))? {
                owner_keys.insert(format!("{}:{}", link.channel, link.external_id));
            }
        } else {
            owner_keys.insert(raw_owner.to_string());
        }

        let mut dedup: BTreeMap<String, CognitiveMemoryRecord> = BTreeMap::new();
        for key in owner_keys {
            let mems = self.list_cognitive_memories(
                &account_id,
                Some(MemoryLayer::Entity),
                Some(&key),
                Some(MemoryStatus::Active),
            )?;
            for mem in mems {
                if mem.expires_at_ms.is_some_and(|exp| exp <= now_ms) {
                    continue;
                }
                match dedup.get(&mem.fact_key) {
                    Some(existing) if existing.updated_at_ms > mem.updated_at_ms => {}
                    _ => {
                        dedup.insert(mem.fact_key.clone(), mem);
                    }
                }
            }
        }

        let mut result: Vec<CognitiveMemoryRecord> = dedup.into_values().collect();
        result.sort_by(|a, b| {
            b.importance
                .cmp(&a.importance)
                .then_with(|| b.updated_at_ms.cmp(&a.updated_at_ms))
                .then_with(|| a.id.cmp(&b.id))
        });
        Ok(result)
    }

    pub fn record_memory_hits(
        &self,
        account_id: &str,
        memory_ids: &[String],
    ) -> StoreResult<usize> {
        let account_id = clean_account_id(account_id)?;
        let tx = self.conn.unchecked_transaction()?;
        let mut updated = 0usize;
        for id in memory_ids {
            updated += tx.execute(
                "UPDATE cognitive_memories
                 SET hit_count = hit_count + 1
                 WHERE account_id = ?1 AND id = ?2",
                params![account_id, id.trim()],
            )?;
        }
        tx.commit()?;
        Ok(updated)
    }

    /// Automatic decay helper: archives expired active memories (e.g., temporary commitments)
    /// where `expires_at_ms <= now_ms`.
    pub fn archive_expired_memories(&self, account_id: &str, now_ms: i64) -> StoreResult<usize> {
        let account_id = clean_account_id(account_id)?;
        let affected = self.conn.execute(
            "UPDATE cognitive_memories
             SET status = 'archived', updated_at_ms = ?1
             WHERE account_id = ?2
               AND status = 'active'
               AND expires_at_ms IS NOT NULL
               AND expires_at_ms <= ?1",
            params![now_ms, account_id],
        )?;
        Ok(affected)
    }

    pub fn delete_cognitive_memory(&self, account_id: &str, id: &str) -> StoreResult<bool> {
        let account_id = clean_account_id(account_id)?;
        let affected = self.conn.execute(
            "DELETE FROM cognitive_memories WHERE account_id = ?1 AND id = ?2",
            params![account_id, id.trim()],
        )?;
        Ok(affected > 0)
    }

    pub fn purge_entity_memories(&self, account_id: &str, entity_id: &str) -> StoreResult<usize> {
        let account_id = clean_account_id(account_id)?;
        let entity_id = entity_id.trim();
        let mut owner_keys = vec![entity_id.to_string()];
        for link in self.list_entity_channel_links(&account_id, Some(entity_id))? {
            owner_keys.push(format!("{}:{}", link.channel, link.external_id));
        }
        let tx = self.conn.unchecked_transaction()?;
        let mut removed = 0usize;
        for owner in owner_keys {
            removed += tx.execute(
                "DELETE FROM cognitive_memories
                 WHERE account_id = ?1 AND layer = 'entity' AND owner_id = ?2",
                params![account_id, owner],
            )?;
        }
        tx.commit()?;
        Ok(removed)
    }

    // -------------------------------------------------------------------------
    // 5. Account Migration & E2EE Sync Vault Export / Import
    // -------------------------------------------------------------------------

    /// Transactionally merges all local-first (`account_id = 'local'`) records into
    /// `target_account_id` (for first-time Google/cloud login without losing any local memory).
    pub fn merge_local_account_into(
        &self,
        target_account_id: &str,
        now_ms: i64,
    ) -> StoreResult<AccountMergeReport> {
        let target = clean_account_id(target_account_id)?;
        if target == DEFAULT_ACCOUNT_ID {
            return Err(StoreError::InvalidReference(
                "target_account_id must differ from 'local'".into(),
            ));
        }

        let engines = self.list_downstream_engines(DEFAULT_ACCOUNT_ID)?;
        let roles = self.list_role_profiles(DEFAULT_ACCOUNT_ID, None)?;
        let entities = self.list_entity_identities(DEFAULT_ACCOUNT_ID)?;
        let links = self.list_entity_channel_links(DEFAULT_ACCOUNT_ID, None)?;
        let memories = self.list_cognitive_memories(DEFAULT_ACCOUNT_ID, None, None, None)?;

        let snapshot = VaultSnapshot {
            version: VAULT_E2EE_VERSION,
            account_id: target.clone(),
            exported_at_ms: now_ms,
            engines,
            roles,
            entities,
            entity_links: links,
            memories,
        };
        let report = self.import_vault_snapshot(&target, &snapshot, now_ms)?;

        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "DELETE FROM cognitive_memories WHERE account_id = ?1",
            params![DEFAULT_ACCOUNT_ID],
        )?;
        tx.execute(
            "DELETE FROM entity_channel_links WHERE account_id = ?1",
            params![DEFAULT_ACCOUNT_ID],
        )?;
        tx.execute(
            "DELETE FROM entity_identities WHERE account_id = ?1",
            params![DEFAULT_ACCOUNT_ID],
        )?;
        tx.execute(
            "DELETE FROM role_profiles WHERE account_id = ?1",
            params![DEFAULT_ACCOUNT_ID],
        )?;
        tx.execute(
            "DELETE FROM downstream_engines WHERE account_id = ?1",
            params![DEFAULT_ACCOUNT_ID],
        )?;
        tx.commit()?;

        Ok(report)
    }

    /// Exports an account's engines, roles, entities, links, and non-incognito cognitive memories
    /// as an authenticated ChaCha20-Poly1305 encrypted envelope (zero raw bodies, zero plaintext keys).
    pub fn export_encrypted_vault_payload(
        &self,
        account_id: &str,
        master_key: &[u8; 32],
        now_ms: i64,
    ) -> StoreResult<EncryptedVaultEnvelope> {
        let account_id = clean_account_id(account_id)?;
        let engines = self.list_downstream_engines(&account_id)?;
        let roles = self.list_role_profiles(&account_id, None)?;
        let entities = self.list_entity_identities(&account_id)?;
        let entity_links = self.list_entity_channel_links(&account_id, None)?;
        let incognito_ids: BTreeSet<String> = entities
            .iter()
            .filter(|e| e.incognito)
            .map(|e| e.entity_id.clone())
            .collect();
        let memories: Vec<CognitiveMemoryRecord> = self
            .list_cognitive_memories(&account_id, None, None, None)?
            .into_iter()
            .filter(|m| !(m.layer == MemoryLayer::Entity && incognito_ids.contains(&m.owner_id)))
            .collect();

        let snapshot = VaultSnapshot {
            version: VAULT_E2EE_VERSION,
            account_id: account_id.clone(),
            exported_at_ms: now_ms,
            engines,
            roles,
            entities,
            entity_links,
            memories,
        };
        let plaintext = Zeroizing::new(
            serde_json::to_vec(&snapshot)
                .map_err(|e| StoreError::Crypto(format!("serialize vault failed: {e}")))?,
        );
        let mut hasher = Sha256::new();
        hasher.update(plaintext.as_slice());
        let snapshot_sha256 = hex::encode(hasher.finalize());

        let mut salt = [0u8; 16];
        let mut nonce_bytes = [0u8; 12];
        rand::rng().fill_bytes(&mut salt);
        rand::rng().fill_bytes(&mut nonce_bytes);

        let derived = derive_vault_key(master_key, &salt)?;
        let cipher = ChaCha20Poly1305::new(Key::from_slice(derived.as_ref()));
        let ciphertext = cipher
            .encrypt(
                Nonce::from_slice(&nonce_bytes),
                Payload {
                    msg: plaintext.as_slice(),
                    aad: account_id.as_bytes(),
                },
            )
            .map_err(|_| StoreError::Crypto("AEAD encryption failed".into()))?;

        Ok(EncryptedVaultEnvelope {
            version: VAULT_E2EE_VERSION,
            account_id,
            exported_at_ms: now_ms,
            salt_hex: hex::encode(salt),
            nonce_hex: hex::encode(nonce_bytes),
            ciphertext_hex: hex::encode(ciphertext),
            snapshot_sha256,
        })
    }

    /// Merges a decrypted `VaultSnapshot` cleanly into `account_id` while preserving
    /// target defaults, incognito guards, and newest-wins conflict resolution.
    pub fn import_vault_snapshot(
        &self,
        target_account_id: &str,
        snapshot: &VaultSnapshot,
        now_ms: i64,
    ) -> StoreResult<AccountMergeReport> {
        let target = clean_account_id(target_account_id)?;
        let target_has_default_engine = self.get_default_downstream_engine(&target)?.is_some();
        let target_has_default_bot = self.get_default_bot(&target)?.is_some();
        let mut report = AccountMergeReport::default();

        for mut eng in snapshot.engines.clone() {
            eng.account_id = target.clone();
            if target_has_default_engine {
                eng.is_default = false;
            }
            if let Some(existing) = self.get_downstream_engine(&target, &eng.id)?
                && existing.updated_at_ms > eng.updated_at_ms
            {
                continue;
            }
            self.upsert_downstream_engine(&eng)?;
            report.engines_merged += 1;
        }

        for mut role in snapshot.roles.clone() {
            role.account_id = target.clone();
            if target_has_default_bot {
                role.is_default_bot = false;
            }
            if let Some(existing) = self.get_role_profile(&target, &role.id)?
                && existing.updated_at_ms > role.updated_at_ms
            {
                continue;
            }
            self.upsert_role_profile(&role)?;
            report.roles_merged += 1;
        }

        for mut entity in snapshot.entities.clone() {
            entity.account_id = target.clone();
            if let Some(existing) = self.get_entity_identity(&target, &entity.entity_id)? {
                // Never weaken incognito when merging two accounts/devices.
                entity.incognito = existing.incognito || entity.incognito;
                if existing.updated_at_ms > entity.updated_at_ms {
                    entity.display_name = existing.display_name;
                    entity.entity_kind = existing.entity_kind;
                }
                entity.updated_at_ms = existing.updated_at_ms.max(entity.updated_at_ms).max(now_ms);
            }
            self.upsert_entity_identity(&entity)?;
            report.entities_merged += 1;
        }

        for link in &snapshot.entity_links {
            if self
                .get_entity_identity(&target, &link.entity_id)?
                .is_some()
            {
                self.link_entity_channel(
                    &target,
                    &link.entity_id,
                    &link.channel,
                    &link.external_id,
                    link.created_at_ms,
                )?;
                report.links_merged += 1;
            }
        }

        for mut mem in snapshot.memories.clone() {
            mem.account_id = target.clone();
            if mem.layer == MemoryLayer::UserSelf {
                mem.owner_id = target.clone();
            }
            // Skip incognito entities on import/merge.
            if mem.layer == MemoryLayer::Entity
                && self.is_entity_owner_incognito(&target, &mem.owner_id)?
            {
                continue;
            }
            // Respect newest-wins on existing (account_id, layer, owner_id, fact_key).
            let norm_key = normalize_fact_key(&mem.fact_key)?;
            let existing_updated: Option<i64> = self
                .conn
                .query_row(
                    "SELECT updated_at_ms FROM cognitive_memories
                     WHERE account_id = ?1 AND layer = ?2 AND owner_id = ?3 AND fact_key = ?4",
                    params![target, mem.layer.as_str(), mem.owner_id, norm_key],
                    |row| row.get(0),
                )
                .optional()?;
            if existing_updated.is_some_and(|ts| ts > mem.updated_at_ms) {
                continue;
            }
            // Avoid primary key collision on `id` if target already has a different fact with same id.
            if let Some(by_id) = self.get_cognitive_memory(&target, &mem.id)?
                && (by_id.layer != mem.layer
                    || by_id.owner_id != mem.owner_id
                    || by_id.fact_key != norm_key)
            {
                mem.id = format!("{}_m", mem.id);
            }
            self.upsert_cognitive_memory(&mem)?;
            report.memories_merged += 1;
        }

        Ok(report)
    }
}

fn map_engine_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<DownstreamEngineRecord> {
    let kind_raw: String = row.get(3)?;
    let enabled_int: i64 = row.get(8)?;
    let default_int: i64 = row.get(9)?;
    Ok(DownstreamEngineRecord {
        account_id: row.get(0)?,
        id: row.get(1)?,
        name: row.get(2)?,
        kind: DownstreamEngineKind::parse(&kind_raw).unwrap_or(DownstreamEngineKind::LocalCli),
        provider: row.get(4)?,
        command_or_endpoint: row.get(5)?,
        model_override: row.get(6)?,
        api_key_ref: row.get(7)?,
        enabled: enabled_int != 0,
        is_default: default_int != 0,
        created_at_ms: row.get(10)?,
        updated_at_ms: row.get(11)?,
    })
}

fn map_role_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RoleProfileRecord> {
    let kind_raw: String = row.get(3)?;
    let life_raw: String = row.get(4)?;
    let policy_raw: String = row.get(8)?;
    let default_int: i64 = row.get(9)?;
    Ok(RoleProfileRecord {
        account_id: row.get(0)?,
        id: row.get(1)?,
        name: row.get(2)?,
        role_kind: RoleKind::parse(&kind_raw).unwrap_or(RoleKind::Bot),
        lifecycle: RoleLifecycle::parse(&life_raw).unwrap_or(RoleLifecycle::Persistent),
        parent_bot_id: row.get(5)?,
        engine_id: row.get(6)?,
        mission: row.get(7)?,
        reply_policy: RoleReplyPolicy::parse(&policy_raw)
            .unwrap_or(RoleReplyPolicy::RequireApproval),
        is_default_bot: default_int != 0,
        created_at_ms: row.get(10)?,
        updated_at_ms: row.get(11)?,
    })
}

fn map_entity_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<EntityIdentityRecord> {
    let kind_raw: String = row.get(3)?;
    let incog_int: i64 = row.get(4)?;
    Ok(EntityIdentityRecord {
        account_id: row.get(0)?,
        entity_id: row.get(1)?,
        display_name: row.get(2)?,
        entity_kind: EntityKind::parse(&kind_raw).unwrap_or(EntityKind::Person),
        incognito: incog_int != 0,
        created_at_ms: row.get(5)?,
        updated_at_ms: row.get(6)?,
    })
}

fn map_entity_link_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<EntityChannelLinkRecord> {
    Ok(EntityChannelLinkRecord {
        account_id: row.get(0)?,
        entity_id: row.get(1)?,
        channel: row.get(2)?,
        external_id: row.get(3)?,
        created_at_ms: row.get(4)?,
    })
}

fn map_memory_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<CognitiveMemoryRecord> {
    let layer_raw: String = row.get(2)?;
    let cat_raw: String = row.get(4)?;
    let tags_raw: String = row.get(7)?;
    let conf_f64: f64 = row.get(8)?;
    let imp_i64: i64 = row.get(9)?;
    let src_raw: String = row.get(10)?;
    let status_raw: String = row.get(11)?;
    let hit_i64: i64 = row.get(13)?;
    let tags: Vec<String> = serde_json::from_str(&tags_raw).unwrap_or_default();
    Ok(CognitiveMemoryRecord {
        account_id: row.get(0)?,
        id: row.get(1)?,
        layer: MemoryLayer::parse(&layer_raw).unwrap_or(MemoryLayer::Entity),
        owner_id: row.get(3)?,
        category: MemoryCategory::parse(&cat_raw).unwrap_or(MemoryCategory::Fact),
        fact_key: row.get(5)?,
        fact_summary: row.get(6)?,
        tags,
        confidence: conf_f64 as f32,
        importance: imp_i64.clamp(1, 5) as u8,
        source_kind: MemorySourceKind::parse(&src_raw).unwrap_or(MemorySourceKind::AiExtracted),
        status: MemoryStatus::parse(&status_raw).unwrap_or(MemoryStatus::Active),
        expires_at_ms: row.get(12)?,
        hit_count: u32::try_from(hit_i64).unwrap_or(0),
        created_at_ms: row.get(14)?,
        updated_at_ms: row.get(15)?,
    })
}
