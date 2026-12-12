//! Metadata-only SQLite fact store (`facts.db`).
//!
//! Hard invariant: message bodies NEVER touch disk. This crate has zero APIs
//! for message text, payloads, summaries, or secrets.

use std::path::Path;

use emo_proto::{
    ApprovalMetadata, ApprovalState, DEFAULT_MAX_AUTO_TURNS_PER_MIN, DeliveryStatus, Direction,
    Envelope, Goal, GoalState, GoalStep, Handoff, MessageKind, PluginConversationKind,
    ReceiptStatus, ResponderPolicy, ResponderRule, ResponderScope, RosterEntry, RosterSource,
    Session, SessionState, StepReceipt, StepState, Visibility,
};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

pub mod vault;

pub use vault::{
    AccountMergeReport, COGNITIVE_MEMORY_COLUMNS, CognitiveMemoryRecord, DEFAULT_ACCOUNT_ID,
    DEFAULT_BOT_ID, DEFAULT_BOT_NAME, DOWNSTREAM_ENGINE_COLUMNS, DownstreamEngineKind,
    DownstreamEngineRecord, ENTITY_CHANNEL_LINK_COLUMNS, ENTITY_IDENTITY_COLUMNS,
    EncryptedVaultEnvelope, EntityChannelLinkRecord, EntityIdentityRecord, EntityKind,
    MAX_FACT_KEY_CHARS, MAX_FACT_SUMMARY_CHARS, MAX_MISSION_CHARS, MemoryCategory, MemoryLayer,
    MemorySourceKind, MemoryStatus, ROLE_PROFILE_COLUMNS, RoleKind, RoleLifecycle,
    RoleProfileRecord, RoleReplyPolicy, VaultSnapshot, decrypt_vault_payload, normalize_fact_key,
};

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("database error: {0}")]
    Database(#[from] rusqlite::Error),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid persisted reference: {0}")]
    InvalidReference(String),
    #[error("incognito entity blocks memory persistence: {0}")]
    IncognitoBlocked(String),
    #[error("vault encryption/decryption error: {0}")]
    Crypto(String),
}

pub type StoreResult<T> = Result<T, StoreError>;

/// Allowlisted columns for `task_facts`.
pub const TASK_FACT_COLUMNS: &[&str] = &[
    "id",
    "message_id",
    "source",
    "conversation_id",
    "sender_hash",
    "direction",
    "status",
    "size",
    "kind",
    "occurred_at_ms",
];

/// Allowlisted columns for `approval_facts`.
pub const APPROVAL_FACT_COLUMNS: &[&str] = &[
    "approval_id",
    "channel",
    "target",
    "body_sha256",
    "body_bytes",
    "session_id",
    "plugin_action",
    "requested_by",
    "state",
    "created_at_ms",
    "expires_at_ms",
    "decided_at_ms",
    "decided_by",
    "sent_message_id",
];

/// Allowlisted columns for `session_facts`.
pub const SESSION_FACT_COLUMNS: &[&str] = &[
    "session_id",
    "channel",
    "conversation_id",
    "owner_actor_id",
    "assigned_actor_id",
    "state",
    "revision",
    "created_at_ms",
    "updated_at_ms",
];

/// Allowlisted columns for `handoff_facts`.
pub const HANDOFF_FACT_COLUMNS: &[&str] = &[
    "handoff_id",
    "session_id",
    "from_actor",
    "to_actor",
    "target_visibility",
    "from_revision",
    "created_at_ms",
    "completed_at_ms",
];

/// Allowlisted columns for `goal_facts`.
pub const GOAL_FACT_COLUMNS: &[&str] = &[
    "goal_id",
    "owner_actor_id",
    "state",
    "channel",
    "target",
    "session_id",
    "description_sha256",
    "description_bytes",
    "max_steps",
    "max_retries",
    "timeout_ms",
    "total_dispatches",
    "total_failures",
    "circuit_breaker_reason",
    "created_at_ms",
    "updated_at_ms",
    "deadline_ms",
    "completed_at_ms",
];

/// Allowlisted columns for `goal_step_facts`.
pub const GOAL_STEP_FACT_COLUMNS: &[&str] = &[
    "goal_id",
    "step_id",
    "state",
    "required_capabilities",
    "depends_on",
    "outbound_delivery",
    "plugin_action",
    "assigned_actor_id",
    "selected_channel",
    "selected_target",
    "session_id",
    "handoff_id",
    "approval_id",
    "input_sha256",
    "input_bytes",
    "attempts",
    "max_retries",
    "dispatched_at_ms",
    "completed_at_ms",
];

/// Allowlisted columns for `step_receipt_facts`.
pub const STEP_RECEIPT_FACT_COLUMNS: &[&str] = &[
    "receipt_id",
    "goal_id",
    "step_id",
    "actor_id",
    "attempt",
    "status",
    "output_sha256",
    "output_bytes",
    "error_code",
    "recorded_at_ms",
];

/// Allowlisted columns for `roster_facts` (strictly metadata, zero message bodies).
pub const ROSTER_FACT_COLUMNS: &[&str] = &[
    "channel_id",
    "channel_display_name",
    "conversation_id",
    "title",
    "kind",
    "owner_name",
    "group_tag",
    "source",
    "active_actor_id",
    "pinned",
    "updated_at_ms",
];

/// Allowlisted columns for `responder_rules` (strictly metadata/policy/harness/model names; zero message bodies).
pub const RESPONDER_RULE_COLUMNS: &[&str] = &[
    "scope",
    "channel",
    "target_id",
    "harness",
    "model",
    "policy",
    "max_auto_turns_per_min",
    "updated_at_ms",
];

/// Allowlisted columns for `sync_scopes` (strictly per-channel opt-in loading scope IDs; zero bodies, zero avatars).
pub const SYNC_SCOPE_COLUMNS: &[&str] = &[
    "resource_type",
    "channel",
    "mode",
    "selected_ids_json",
    "updated_at_ms",
];

const SCHEMA: &str = r#"
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
PRAGMA foreign_keys = ON;

CREATE TABLE IF NOT EXISTS task_facts (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    message_id TEXT NOT NULL,
    source TEXT NOT NULL,
    conversation_id TEXT NOT NULL,
    sender_hash TEXT NOT NULL,
    direction TEXT NOT NULL,
    status TEXT NOT NULL,
    size INTEGER NOT NULL,
    kind TEXT NOT NULL,
    occurred_at_ms INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_task_facts_source_conv
    ON task_facts (source, conversation_id, occurred_at_ms DESC);

CREATE TABLE IF NOT EXISTS approval_facts (
    approval_id TEXT PRIMARY KEY,
    channel TEXT NOT NULL,
    target TEXT NOT NULL,
    body_sha256 TEXT NOT NULL,
    body_bytes INTEGER NOT NULL,
    session_id TEXT,
    plugin_action TEXT,
    requested_by TEXT NOT NULL,
    state TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    expires_at_ms INTEGER NOT NULL,
    decided_at_ms INTEGER,
    decided_by TEXT,
    sent_message_id TEXT
);

CREATE TABLE IF NOT EXISTS session_facts (
    session_id TEXT PRIMARY KEY,
    channel TEXT NOT NULL,
    conversation_id TEXT NOT NULL,
    owner_actor_id TEXT NOT NULL,
    assigned_actor_id TEXT,
    state TEXT NOT NULL,
    revision INTEGER NOT NULL,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS handoff_facts (
    handoff_id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL,
    from_actor TEXT NOT NULL,
    to_actor TEXT NOT NULL,
    target_visibility TEXT NOT NULL,
    from_revision INTEGER NOT NULL,
    created_at_ms INTEGER NOT NULL,
    completed_at_ms INTEGER
);

CREATE TABLE IF NOT EXISTS goal_facts (
    goal_id TEXT PRIMARY KEY,
    owner_actor_id TEXT NOT NULL,
    state TEXT NOT NULL,
    channel TEXT,
    target TEXT,
    session_id TEXT,
    description_sha256 TEXT NOT NULL,
    description_bytes INTEGER NOT NULL,
    max_steps INTEGER NOT NULL,
    max_retries INTEGER NOT NULL,
    timeout_ms INTEGER NOT NULL,
    total_dispatches INTEGER NOT NULL,
    total_failures INTEGER NOT NULL,
    circuit_breaker_reason TEXT,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    deadline_ms INTEGER NOT NULL,
    completed_at_ms INTEGER
);

CREATE TABLE IF NOT EXISTS goal_step_facts (
    goal_id TEXT NOT NULL,
    step_id TEXT NOT NULL,
    state TEXT NOT NULL,
    required_capabilities TEXT NOT NULL,
    depends_on TEXT NOT NULL,
    outbound_delivery INTEGER NOT NULL,
    plugin_action TEXT,
    assigned_actor_id TEXT,
    selected_channel TEXT,
    selected_target TEXT,
    session_id TEXT,
    handoff_id TEXT,
    approval_id TEXT,
    input_sha256 TEXT NOT NULL,
    input_bytes INTEGER NOT NULL,
    attempts INTEGER NOT NULL,
    max_retries INTEGER,
    dispatched_at_ms INTEGER,
    completed_at_ms INTEGER,
    PRIMARY KEY (goal_id, step_id)
);

CREATE TABLE IF NOT EXISTS step_receipt_facts (
    receipt_id TEXT PRIMARY KEY,
    goal_id TEXT NOT NULL,
    step_id TEXT NOT NULL,
    actor_id TEXT NOT NULL,
    attempt INTEGER NOT NULL,
    status TEXT NOT NULL,
    output_sha256 TEXT,
    output_bytes INTEGER NOT NULL,
    error_code TEXT,
    recorded_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS roster_facts (
    channel_id TEXT NOT NULL,
    channel_display_name TEXT NOT NULL,
    conversation_id TEXT NOT NULL,
    title TEXT NOT NULL,
    kind TEXT NOT NULL,
    owner_name TEXT,
    group_tag TEXT,
    source TEXT NOT NULL,
    active_actor_id TEXT,
    pinned INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    PRIMARY KEY (channel_id, conversation_id)
);

CREATE TABLE IF NOT EXISTS responder_rules (
    scope TEXT NOT NULL,
    channel TEXT NOT NULL,
    target_id TEXT NOT NULL,
    harness TEXT NOT NULL,
    model TEXT NOT NULL,
    policy TEXT NOT NULL,
    max_auto_turns_per_min INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    PRIMARY KEY (scope, channel, target_id)
);

CREATE TABLE IF NOT EXISTS sync_scopes (
    resource_type TEXT NOT NULL,
    channel TEXT NOT NULL,
    mode TEXT NOT NULL,
    selected_ids_json TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    PRIMARY KEY (resource_type, channel)
);

CREATE TABLE IF NOT EXISTS downstream_engines (
    account_id TEXT NOT NULL DEFAULT 'local',
    id TEXT NOT NULL,
    name TEXT NOT NULL,
    kind TEXT NOT NULL,
    provider TEXT NOT NULL,
    command_or_endpoint TEXT NOT NULL,
    model_override TEXT,
    api_key_ref TEXT,
    enabled INTEGER NOT NULL DEFAULT 1,
    is_default INTEGER NOT NULL DEFAULT 0,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    PRIMARY KEY (account_id, id)
);

CREATE INDEX IF NOT EXISTS idx_downstream_engines_account_default
    ON downstream_engines (account_id, is_default DESC, enabled DESC);

CREATE TABLE IF NOT EXISTS role_profiles (
    account_id TEXT NOT NULL DEFAULT 'local',
    id TEXT NOT NULL,
    name TEXT NOT NULL,
    role_kind TEXT NOT NULL,
    lifecycle TEXT NOT NULL,
    parent_bot_id TEXT,
    engine_id TEXT,
    mission TEXT NOT NULL,
    reply_policy TEXT NOT NULL,
    is_default_bot INTEGER NOT NULL DEFAULT 0,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    PRIMARY KEY (account_id, id)
);

CREATE INDEX IF NOT EXISTS idx_role_profiles_account_kind
    ON role_profiles (account_id, role_kind, is_default_bot DESC);

CREATE TABLE IF NOT EXISTS entity_identities (
    account_id TEXT NOT NULL DEFAULT 'local',
    entity_id TEXT NOT NULL,
    display_name TEXT NOT NULL,
    entity_kind TEXT NOT NULL,
    incognito INTEGER NOT NULL DEFAULT 0,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    PRIMARY KEY (account_id, entity_id)
);

CREATE TABLE IF NOT EXISTS entity_channel_links (
    account_id TEXT NOT NULL DEFAULT 'local',
    entity_id TEXT NOT NULL,
    channel TEXT NOT NULL,
    external_id TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    PRIMARY KEY (account_id, channel, external_id),
    FOREIGN KEY (account_id, entity_id)
        REFERENCES entity_identities(account_id, entity_id)
        ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS idx_entity_channel_links_entity
    ON entity_channel_links (account_id, entity_id);

CREATE TABLE IF NOT EXISTS cognitive_memories (
    account_id TEXT NOT NULL DEFAULT 'local',
    id TEXT NOT NULL,
    layer TEXT NOT NULL,
    owner_id TEXT NOT NULL,
    category TEXT NOT NULL,
    fact_key TEXT NOT NULL,
    fact_digest TEXT NOT NULL,
    tags_json TEXT NOT NULL,
    confidence REAL NOT NULL,
    importance INTEGER NOT NULL,
    source_kind TEXT NOT NULL,
    status TEXT NOT NULL,
    expires_at_ms INTEGER,
    hit_count INTEGER NOT NULL DEFAULT 0,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    PRIMARY KEY (account_id, id),
    UNIQUE (account_id, layer, owner_id, fact_key)
);

CREATE INDEX IF NOT EXISTS idx_cognitive_memories_lookup
    ON cognitive_memories (account_id, layer, owner_id, status, updated_at_ms DESC);

CREATE INDEX IF NOT EXISTS idx_cognitive_memories_expiry
    ON cognitive_memories (account_id, status, expires_at_ms);
"#;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncResourceType {
    Conversations,
    Contacts,
}

impl SyncResourceType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Conversations => "conversations",
            Self::Contacts => "contacts",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "conversations" | "conversation" | "chats" | "chat" => Some(Self::Conversations),
            "contacts" | "contact" => Some(Self::Contacts),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncScopeMode {
    #[default]
    Selected,
    All,
}

impl SyncScopeMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Selected => "selected",
            Self::All => "all",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "selected" => Some(Self::Selected),
            "all" => Some(Self::All),
            _ => None,
        }
    }
}

/// Metadata-only per-channel opt-in loading scope (`conversations` or `contacts`).
/// Contains strictly resource type, channel ID, mode (`selected` | `all`),
/// opaque ID allowlist, and update timestamp — zero bodies, zero avatars.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncScope {
    pub resource_type: SyncResourceType,
    pub channel: String,
    pub mode: SyncScopeMode,
    pub selected_ids: Vec<String>,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskFact {
    pub id: i64,
    pub message_id: String,
    pub source: String,
    pub conversation_id: String,
    pub sender_hash: String,
    pub direction: Direction,
    pub status: DeliveryStatus,
    pub size: usize,
    pub kind: MessageKind,
    pub occurred_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaTable {
    pub name: String,
    pub columns: Vec<(String, String)>,
}

pub struct FactStore {
    pub(crate) conn: Connection,
}

impl FactStore {
    pub fn open(path: impl AsRef<Path>) -> StoreResult<Self> {
        let path = path.as_ref();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path)
            {
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
                }
                Err(e) => return Err(e.into()),
            }
        }
        let conn = Connection::open(path)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.execute_batch(SCHEMA)?;
        // Forward-compatible additive metadata column migrations for pre-existing facts.db files.
        let _ = conn.execute(
            "ALTER TABLE approval_facts ADD COLUMN plugin_action TEXT",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE goal_step_facts ADD COLUMN plugin_action TEXT",
            [],
        );
        Ok(Self { conn })
    }

    pub fn open_in_memory() -> StoreResult<Self> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(SCHEMA)?;
        Ok(Self { conn })
    }

    pub fn open_read_only(path: impl AsRef<Path>) -> StoreResult<Self> {
        let conn =
            Connection::open_with_flags(path.as_ref(), rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        Ok(Self { conn })
    }

    pub fn checkpoint_truncate(&self) -> StoreResult<()> {
        self.conn
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
        Ok(())
    }

    pub fn record_inbound(&self, env: &Envelope) -> StoreResult<i64> {
        env.validate()
            .map_err(|e| StoreError::InvalidReference(e.to_string()))?;
        self.conn.execute(
            "INSERT INTO task_facts
             (message_id, source, conversation_id, sender_hash, direction, status, size, kind, occurred_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                env.message_id,
                env.source,
                env.conversation_id,
                env.sender_hash,
                direction_str(Direction::Inbound),
                status_str(DeliveryStatus::Received),
                env.size as i64,
                kind_str(env.kind),
                env.timestamp_ms,
            ],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_outbound(
        &self,
        message_id: &str,
        source: &str,
        conversation_id: &str,
        sender_hash: &str,
        status: DeliveryStatus,
        size: usize,
        occurred_at_ms: i64,
    ) -> StoreResult<i64> {
        self.conn.execute(
            "INSERT INTO task_facts
             (message_id, source, conversation_id, sender_hash, direction, status, size, kind, occurred_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                message_id,
                source,
                conversation_id,
                sender_hash,
                direction_str(Direction::Outbound),
                status_str(status),
                size as i64,
                kind_str(MessageKind::Text),
                occurred_at_ms,
            ],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn upsert_approval(&self, meta: &ApprovalMetadata) -> StoreResult<()> {
        self.conn.execute(
            "INSERT INTO approval_facts
             (approval_id, channel, target, body_sha256, body_bytes, session_id, plugin_action,
              requested_by, state, created_at_ms, expires_at_ms, decided_at_ms, decided_by, sent_message_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
             ON CONFLICT(approval_id) DO UPDATE SET
              state = excluded.state,
              decided_at_ms = excluded.decided_at_ms,
              decided_by = excluded.decided_by,
              sent_message_id = excluded.sent_message_id",
            params![
                meta.approval_id,
                meta.channel,
                meta.target,
                meta.body_sha256,
                meta.body_bytes as i64,
                meta.session_id,
                meta.plugin_action,
                meta.requested_by,
                approval_state_str(meta.state),
                meta.created_at_ms,
                meta.expires_at_ms,
                meta.decided_at_ms,
                meta.decided_by,
                meta.sent_message_id,
            ],
        )?;
        Ok(())
    }

    pub fn upsert_session(&self, session: &Session) -> StoreResult<()> {
        self.conn.execute(
            "INSERT INTO session_facts
             (session_id, channel, conversation_id, owner_actor_id, assigned_actor_id,
              state, revision, created_at_ms, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(session_id) DO UPDATE SET
              assigned_actor_id = excluded.assigned_actor_id,
              state = excluded.state,
              revision = excluded.revision,
              updated_at_ms = excluded.updated_at_ms",
            params![
                session.session_id,
                session.channel,
                session.conversation_id,
                session.owner_actor_id,
                session.assigned_actor_id,
                session_state_str(session.state),
                session.revision as i64,
                session.created_at_ms,
                session.updated_at_ms,
            ],
        )?;
        Ok(())
    }

    pub fn record_handoff(&self, handoff: &Handoff) -> StoreResult<()> {
        self.conn.execute(
            "INSERT INTO handoff_facts
             (handoff_id, session_id, from_actor, to_actor, target_visibility,
              from_revision, created_at_ms, completed_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(handoff_id) DO UPDATE SET
              completed_at_ms = excluded.completed_at_ms",
            params![
                handoff.handoff_id,
                handoff.session_id,
                handoff.from_actor,
                handoff.to_actor,
                visibility_str(handoff.target_visibility),
                handoff.from_revision as i64,
                handoff.created_at_ms,
                handoff.completed_at_ms,
            ],
        )?;
        Ok(())
    }

    pub fn upsert_goal(&self, goal: &Goal) -> StoreResult<()> {
        self.conn.execute(
            "INSERT INTO goal_facts
             (goal_id, owner_actor_id, state, channel, target, session_id,
              description_sha256, description_bytes, max_steps, max_retries, timeout_ms,
              total_dispatches, total_failures, circuit_breaker_reason,
              created_at_ms, updated_at_ms, deadline_ms, completed_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)
             ON CONFLICT(goal_id) DO UPDATE SET
              state = excluded.state,
              channel = excluded.channel,
              target = excluded.target,
              session_id = excluded.session_id,
              total_dispatches = excluded.total_dispatches,
              total_failures = excluded.total_failures,
              circuit_breaker_reason = excluded.circuit_breaker_reason,
              updated_at_ms = excluded.updated_at_ms,
              completed_at_ms = excluded.completed_at_ms",
            params![
                goal.goal_id,
                goal.owner_actor_id,
                goal_state_str(goal.state),
                goal.channel,
                goal.target,
                goal.session_id,
                goal.description_sha256,
                goal.description_bytes as i64,
                goal.budget.max_steps as i64,
                goal.budget.max_retries as i64,
                goal.budget.timeout_ms as i64,
                goal.total_dispatches as i64,
                goal.total_failures as i64,
                goal.circuit_breaker_reason,
                goal.created_at_ms,
                goal.updated_at_ms,
                goal.deadline_ms,
                goal.completed_at_ms,
            ],
        )?;
        for step in &goal.steps {
            self.upsert_goal_step(&goal.goal_id, step)?;
        }
        Ok(())
    }

    pub fn upsert_goal_step(&self, goal_id: &str, step: &GoalStep) -> StoreResult<()> {
        let caps_csv = step.required_capabilities.join(",");
        let deps_csv = step.depends_on.join(",");
        self.conn.execute(
            "INSERT INTO goal_step_facts
             (goal_id, step_id, state, required_capabilities, depends_on, outbound_delivery,
              plugin_action, assigned_actor_id, selected_channel, selected_target, session_id,
              handoff_id, approval_id, input_sha256, input_bytes, attempts, max_retries,
              dispatched_at_ms, completed_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19)
             ON CONFLICT(goal_id, step_id) DO UPDATE SET
              state = excluded.state,
              plugin_action = excluded.plugin_action,
              assigned_actor_id = excluded.assigned_actor_id,
              selected_channel = excluded.selected_channel,
              selected_target = excluded.selected_target,
              session_id = excluded.session_id,
              handoff_id = excluded.handoff_id,
              approval_id = excluded.approval_id,
              attempts = excluded.attempts,
              dispatched_at_ms = excluded.dispatched_at_ms,
              completed_at_ms = excluded.completed_at_ms",
            params![
                goal_id,
                step.step_id,
                step_state_str(step.state),
                caps_csv,
                deps_csv,
                i64::from(step.outbound_delivery),
                step.plugin_action,
                step.assigned_actor_id,
                step.selected_channel,
                step.selected_target,
                step.session_id,
                step.handoff_id,
                step.approval_id,
                step.input_sha256,
                step.input_bytes as i64,
                step.attempts as i64,
                step.max_retries.map(i64::from),
                step.dispatched_at_ms,
                step.completed_at_ms,
            ],
        )?;
        Ok(())
    }

    pub fn record_step_receipt(&self, receipt: &StepReceipt) -> StoreResult<()> {
        self.conn.execute(
            "INSERT INTO step_receipt_facts
             (receipt_id, goal_id, step_id, actor_id, attempt, status,
              output_sha256, output_bytes, error_code, recorded_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(receipt_id) DO NOTHING",
            params![
                receipt.receipt_id,
                receipt.goal_id,
                receipt.step_id,
                receipt.actor_id,
                receipt.attempt as i64,
                receipt_status_str(receipt.status),
                receipt.output_sha256,
                receipt.output_bytes as i64,
                receipt.error_code,
                receipt.recorded_at_ms,
            ],
        )?;
        Ok(())
    }

    pub fn count_goal_facts(&self) -> StoreResult<i64> {
        let count: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM goal_facts", [], |row| row.get(0))?;
        Ok(count)
    }

    pub fn count_task_facts(&self) -> StoreResult<i64> {
        let count: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM task_facts", [], |row| row.get(0))?;
        Ok(count)
    }

    pub fn upsert_roster_entry(&self, entry: &RosterEntry) -> StoreResult<()> {
        self.conn.execute(
            "INSERT INTO roster_facts
             (channel_id, channel_display_name, conversation_id, title, kind, owner_name,
              group_tag, source, active_actor_id, pinned, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
             ON CONFLICT(channel_id, conversation_id) DO UPDATE SET
              channel_display_name = excluded.channel_display_name,
              title = excluded.title,
              kind = excluded.kind,
              owner_name = excluded.owner_name,
              group_tag = excluded.group_tag,
              source = excluded.source,
              active_actor_id = excluded.active_actor_id,
              pinned = excluded.pinned,
              updated_at_ms = excluded.updated_at_ms",
            params![
                entry.channel_id,
                entry.channel_display_name,
                entry.conversation_id,
                entry.title,
                conv_kind_str(entry.kind),
                entry.owner_name,
                entry.group_tag,
                roster_source_str(entry.source),
                entry.active_actor_id,
                i64::from(entry.pinned),
                entry.updated_at_ms,
            ],
        )?;
        Ok(())
    }

    pub fn delete_roster_entry(
        &self,
        channel_id: &str,
        conversation_id: &str,
    ) -> StoreResult<bool> {
        let affected = self.conn.execute(
            "DELETE FROM roster_facts WHERE channel_id = ?1 AND conversation_id = ?2",
            params![channel_id, conversation_id],
        )?;
        Ok(affected > 0)
    }

    pub fn load_roster_entries(&self) -> StoreResult<Vec<RosterEntry>> {
        let mut stmt = self.conn.prepare(
            "SELECT channel_id, channel_display_name, conversation_id, title, kind, owner_name,
                    group_tag, source, active_actor_id, pinned, updated_at_ms
             FROM roster_facts
             ORDER BY updated_at_ms DESC, channel_id ASC, conversation_id ASC",
        )?;
        let rows = stmt
            .query_map([], |row| {
                let kind_raw: String = row.get(4)?;
                let source_raw: String = row.get(7)?;
                let pinned_int: i64 = row.get(9)?;
                Ok(RosterEntry {
                    channel_id: row.get(0)?,
                    channel_display_name: row.get(1)?,
                    conversation_id: row.get(2)?,
                    title: row.get(3)?,
                    kind: parse_conv_kind(&kind_raw),
                    owner_name: row.get(5)?,
                    group_tag: row.get(6)?,
                    source: parse_roster_source(&source_raw),
                    active_actor_id: row.get(8)?,
                    pinned: pinned_int != 0,
                    updated_at_ms: row.get(10)?,
                    avatar: None,
                    owner_avatar: None,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn count_roster_facts(&self) -> StoreResult<i64> {
        let count: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM roster_facts", [], |row| row.get(0))?;
        Ok(count)
    }

    pub fn upsert_responder_rule(&self, rule: &ResponderRule) -> StoreResult<()> {
        let channel = rule.channel.as_deref().unwrap_or("");
        let target_id = rule.target_id.as_deref().unwrap_or("");
        self.conn.execute(
            "INSERT INTO responder_rules
             (scope, channel, target_id, harness, model, policy, max_auto_turns_per_min, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(scope, channel, target_id) DO UPDATE SET
              harness = excluded.harness,
              model = excluded.model,
              policy = excluded.policy,
              max_auto_turns_per_min = excluded.max_auto_turns_per_min,
              updated_at_ms = excluded.updated_at_ms",
            params![
                rule.scope.as_str(),
                channel,
                target_id,
                rule.harness,
                rule.model,
                rule.policy.as_str(),
                i64::from(rule.max_auto_turns_per_min),
                rule.updated_at_ms,
            ],
        )?;
        Ok(())
    }

    pub fn delete_responder_rule(
        &self,
        scope: ResponderScope,
        channel: Option<&str>,
        target_id: Option<&str>,
    ) -> StoreResult<bool> {
        let affected = self.conn.execute(
            "DELETE FROM responder_rules WHERE scope = ?1 AND channel = ?2 AND target_id = ?3",
            params![
                scope.as_str(),
                channel.unwrap_or(""),
                target_id.unwrap_or(""),
            ],
        )?;
        Ok(affected > 0)
    }

    pub fn load_responder_rules(&self) -> StoreResult<Vec<ResponderRule>> {
        let mut stmt = self.conn.prepare(
            "SELECT scope, channel, target_id, harness, model, policy, max_auto_turns_per_min, updated_at_ms
             FROM responder_rules
             ORDER BY scope ASC, channel ASC, target_id ASC",
        )?;
        let rows = stmt
            .query_map([], |row| {
                let scope_raw: String = row.get(0)?;
                let ch_raw: String = row.get(1)?;
                let tgt_raw: String = row.get(2)?;
                let policy_raw: String = row.get(5)?;
                let max_turns_i64: i64 = row.get(6)?;
                let scope = ResponderScope::parse(&scope_raw).unwrap_or(ResponderScope::Global);
                let policy =
                    ResponderPolicy::parse(&policy_raw).unwrap_or(ResponderPolicy::RequireApproval);
                let max_auto_turns_per_min = u32::try_from(max_turns_i64)
                    .ok()
                    .unwrap_or(DEFAULT_MAX_AUTO_TURNS_PER_MIN);
                Ok(ResponderRule {
                    scope,
                    channel: if ch_raw.is_empty() {
                        None
                    } else {
                        Some(ch_raw)
                    },
                    target_id: if tgt_raw.is_empty() {
                        None
                    } else {
                        Some(tgt_raw)
                    },
                    harness: row.get(3)?,
                    model: row.get(4)?,
                    policy,
                    max_auto_turns_per_min,
                    updated_at_ms: row.get(7)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn count_responder_rules(&self) -> StoreResult<i64> {
        let count: i64 =
            self.conn
                .query_row("SELECT COUNT(*) FROM responder_rules", [], |row| row.get(0))?;
        Ok(count)
    }

    pub fn upsert_sync_scope(&self, scope: &SyncScope) -> StoreResult<()> {
        let channel = scope.channel.trim();
        if channel.is_empty() {
            return Err(StoreError::InvalidReference(
                "sync scope channel must not be empty".into(),
            ));
        }
        let mut seen = std::collections::BTreeSet::new();
        let mut cleaned_ids = Vec::with_capacity(scope.selected_ids.len());
        for raw in &scope.selected_ids {
            let trimmed = raw.trim();
            if !trimmed.is_empty() && seen.insert(trimmed.to_string()) {
                cleaned_ids.push(trimmed.to_string());
            }
        }
        let ids_json = encode_json_string_array(&cleaned_ids);
        self.conn.execute(
            "INSERT INTO sync_scopes
             (resource_type, channel, mode, selected_ids_json, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(resource_type, channel) DO UPDATE SET
               mode = excluded.mode,
               selected_ids_json = excluded.selected_ids_json,
               updated_at_ms = excluded.updated_at_ms",
            params![
                scope.resource_type.as_str(),
                channel,
                scope.mode.as_str(),
                ids_json,
                scope.updated_at_ms,
            ],
        )?;
        Ok(())
    }

    pub fn load_sync_scopes(
        &self,
        resource_type: Option<SyncResourceType>,
    ) -> StoreResult<Vec<SyncScope>> {
        let map_row = |row: &rusqlite::Row<'_>| {
            let rt_raw: String = row.get(0)?;
            let channel: String = row.get(1)?;
            let mode_raw: String = row.get(2)?;
            let ids_raw: String = row.get(3)?;
            let updated_at_ms: i64 = row.get(4)?;
            let rt = SyncResourceType::parse(&rt_raw).unwrap_or(SyncResourceType::Contacts);
            let mode = SyncScopeMode::parse(&mode_raw).unwrap_or(SyncScopeMode::Selected);
            let selected_ids = decode_json_string_array(&ids_raw);
            Ok(SyncScope {
                resource_type: rt,
                channel,
                mode,
                selected_ids,
                updated_at_ms,
            })
        };

        if let Some(rt) = resource_type {
            let mut stmt = self.conn.prepare(
                "SELECT resource_type, channel, mode, selected_ids_json, updated_at_ms
                 FROM sync_scopes
                 WHERE resource_type = ?1
                 ORDER BY channel ASC",
            )?;
            let rows = stmt
                .query_map(params![rt.as_str()], map_row)?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        } else {
            let mut stmt = self.conn.prepare(
                "SELECT resource_type, channel, mode, selected_ids_json, updated_at_ms
                 FROM sync_scopes
                 ORDER BY resource_type ASC, channel ASC",
            )?;
            let rows = stmt
                .query_map([], map_row)?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        }
    }

    pub fn get_sync_scope(
        &self,
        resource_type: SyncResourceType,
        channel: &str,
    ) -> StoreResult<Option<SyncScope>> {
        let channel = channel.trim();
        let row = self
            .conn
            .query_row(
                "SELECT resource_type, channel, mode, selected_ids_json, updated_at_ms
                 FROM sync_scopes
                 WHERE resource_type = ?1 AND channel = ?2",
                params![resource_type.as_str(), channel],
                |row| {
                    let rt_raw: String = row.get(0)?;
                    let ch: String = row.get(1)?;
                    let mode_raw: String = row.get(2)?;
                    let ids_raw: String = row.get(3)?;
                    let updated_at_ms: i64 = row.get(4)?;
                    let rt = SyncResourceType::parse(&rt_raw).unwrap_or(SyncResourceType::Contacts);
                    let mode = SyncScopeMode::parse(&mode_raw).unwrap_or(SyncScopeMode::Selected);
                    let selected_ids = decode_json_string_array(&ids_raw);
                    Ok(SyncScope {
                        resource_type: rt,
                        channel: ch,
                        mode,
                        selected_ids,
                        updated_at_ms,
                    })
                },
            )
            .optional()?;
        Ok(row)
    }

    pub fn get_approval_state(&self, approval_id: &str) -> StoreResult<Option<String>> {
        let state = self
            .conn
            .query_row(
                "SELECT state FROM approval_facts WHERE approval_id = ?1",
                params![approval_id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(state)
    }

    /// Inspect user table schema metadata only (never queries row data).
    pub fn schema_tables(&self) -> StoreResult<Vec<SchemaTable>> {
        let mut stmt = self.conn.prepare(
            "SELECT name FROM sqlite_master
             WHERE type = 'table' AND name NOT LIKE 'sqlite_%'
             ORDER BY name",
        )?;
        let names = stmt
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;

        let mut tables = Vec::with_capacity(names.len());
        for name in names {
            let escaped = name.replace('"', "\"\"");
            let pragma = format!("PRAGMA table_info(\"{escaped}\")");
            let mut col_stmt = self.conn.prepare(&pragma)?;
            let columns = col_stmt
                .query_map([], |row| {
                    Ok((row.get::<_, String>(1)?, row.get::<_, String>(2)?))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            tables.push(SchemaTable { name, columns });
        }
        Ok(tables)
    }
}

fn direction_str(d: Direction) -> &'static str {
    match d {
        Direction::Inbound => "inbound",
        Direction::Outbound => "outbound",
    }
}

fn status_str(s: DeliveryStatus) -> &'static str {
    match s {
        DeliveryStatus::Received => "received",
        DeliveryStatus::Sent => "sent",
        DeliveryStatus::Failed => "failed",
    }
}

fn kind_str(k: MessageKind) -> &'static str {
    match k {
        MessageKind::Text => "text",
        MessageKind::Notice => "notice",
        MessageKind::System => "system",
        MessageKind::Unknown => "unknown",
    }
}

fn approval_state_str(s: ApprovalState) -> &'static str {
    match s {
        ApprovalState::Pending => "pending",
        ApprovalState::Approved => "approved",
        ApprovalState::Rejected => "rejected",
        ApprovalState::Expired => "expired",
    }
}

fn session_state_str(s: SessionState) -> &'static str {
    match s {
        SessionState::Active => "active",
        SessionState::HandoffPending => "handoff_pending",
        SessionState::Resolved => "resolved",
    }
}

fn visibility_str(v: Visibility) -> &'static str {
    match v {
        Visibility::Metadata => "metadata",
        Visibility::HandoffPayload => "handoff_payload",
        Visibility::SourceBody => "source_body",
    }
}

fn goal_state_str(s: GoalState) -> &'static str {
    match s {
        GoalState::Pending => "pending",
        GoalState::Running => "running",
        GoalState::AwaitingApproval => "awaiting_approval",
        GoalState::Completed => "completed",
        GoalState::CircuitBroken => "circuit_broken",
        GoalState::Canceled => "canceled",
    }
}

fn step_state_str(s: StepState) -> &'static str {
    match s {
        StepState::Pending => "pending",
        StepState::Ready => "ready",
        StepState::Dispatched => "dispatched",
        StepState::AwaitingApproval => "awaiting_approval",
        StepState::Completed => "completed",
        StepState::Failed => "failed",
        StepState::Canceled => "canceled",
    }
}

fn receipt_status_str(s: ReceiptStatus) -> &'static str {
    match s {
        ReceiptStatus::Completed => "completed",
        ReceiptStatus::Failed => "failed",
    }
}

fn conv_kind_str(k: PluginConversationKind) -> &'static str {
    match k {
        PluginConversationKind::Direct => "direct",
        PluginConversationKind::Group => "group",
        PluginConversationKind::Channel => "channel",
    }
}

fn parse_conv_kind(s: &str) -> PluginConversationKind {
    match s {
        "group" => PluginConversationKind::Group,
        "channel" => PluginConversationKind::Channel,
        _ => PluginConversationKind::Direct,
    }
}

fn roster_source_str(s: RosterSource) -> &'static str {
    match s {
        RosterSource::OwnerCurated => "owner_curated",
        RosterSource::AiTakeover => "ai_takeover",
    }
}

fn parse_roster_source(s: &str) -> RosterSource {
    match s {
        "ai_takeover" => RosterSource::AiTakeover,
        _ => RosterSource::OwnerCurated,
    }
}

fn encode_json_string_array(items: &[String]) -> String {
    let mut out = String::from("[");
    for (idx, item) in items.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        out.push('"');
        for ch in item.chars() {
            match ch {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c if (c as u32) < 0x20 => {
                    out.push_str(&format!("\\u{:04x}", c as u32));
                }
                c => out.push(c),
            }
        }
        out.push('"');
    }
    out.push(']');
    out
}

fn decode_json_string_array(raw: &str) -> Vec<String> {
    let bytes = raw.as_bytes();
    let mut i = 0usize;
    let skip_ws = |idx: &mut usize| {
        while *idx < bytes.len() && bytes[*idx].is_ascii_whitespace() {
            *idx += 1;
        }
    };
    skip_ws(&mut i);
    if i >= bytes.len() || bytes[i] != b'[' {
        return Vec::new();
    }
    i += 1;
    let mut out = Vec::new();
    loop {
        skip_ws(&mut i);
        if i >= bytes.len() || bytes[i] == b']' {
            break;
        }
        if bytes[i] == b',' {
            i += 1;
            continue;
        }
        if bytes[i] != b'"' {
            break;
        }
        i += 1;
        let mut s = String::new();
        while i < bytes.len() {
            let b = bytes[i];
            if b == b'"' {
                i += 1;
                break;
            }
            if b == b'\\' && i + 1 < bytes.len() {
                i += 1;
                match bytes[i] {
                    b'"' => {
                        s.push('"');
                        i += 1;
                    }
                    b'\\' => {
                        s.push('\\');
                        i += 1;
                    }
                    b'/' => {
                        s.push('/');
                        i += 1;
                    }
                    b'n' => {
                        s.push('\n');
                        i += 1;
                    }
                    b'r' => {
                        s.push('\r');
                        i += 1;
                    }
                    b't' => {
                        s.push('\t');
                        i += 1;
                    }
                    b'u' if i + 4 < bytes.len() => {
                        if let Ok(hex_str) = std::str::from_utf8(&bytes[i + 1..i + 5])
                            && let Ok(code) = u32::from_str_radix(hex_str, 16)
                            && let Some(ch) = char::from_u32(code)
                        {
                            s.push(ch);
                        }
                        i += 5;
                    }
                    other => {
                        s.push(other as char);
                        i += 1;
                    }
                }
            } else {
                let rest = &raw[i..];
                if let Some(ch) = rest.chars().next() {
                    s.push(ch);
                    i += ch.len_utf8();
                } else {
                    break;
                }
            }
        }
        out.push(s);
    }
    out
}
