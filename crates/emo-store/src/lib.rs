//! Task facts only. This crate intentionally has no API for message content.

use std::path::Path;

use emo_core::{Envelope, MAX_IDENTIFIER_BYTES, MessageKind, SentRef, hash_bytes, now_unix_ms};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("database error: {0}")]
    Database(#[from] rusqlite::Error),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid persisted reference: {0}")]
    InvalidReference(&'static str),
}

pub type StoreResult<T> = Result<T, StoreError>;

/// Exact persisted task-fact columns. Diagnostics use this allowlist rather
/// than maintaining a second schema definition.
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
    "occurred_at",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    Inbound,
    Outbound,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Received,
    Sent,
    Failed,
}

/// The complete persisted task-fact shape. Every field is a reference, time,
/// size, hash, or status. There is no content field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskFact {
    pub id: i64,
    pub message_id: String,
    pub source: String,
    pub conversation_id: String,
    pub sender_hash: String,
    pub direction: Direction,
    pub status: TaskStatus,
    pub size: usize,
    pub kind: MessageKind,
    pub occurred_at: i64,
}

/// User-table metadata only; no row data is queried.
pub struct SchemaTable {
    pub name: String,
    pub columns: Vec<(String, String)>,
}

pub struct FactStore {
    connection: Connection,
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

            // Create the file with private permissions before SQLite can write
            // any references or create WAL sidecars. Preserve existing data.
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path)
            {
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
                }
                Err(error) => return Err(error.into()),
            }
        }
        let connection = Connection::open(path)?;
        connection.execute_batch(SCHEMA)?;
        Ok(Self { connection })
    }

    pub fn open_in_memory() -> StoreResult<Self> {
        let connection = Connection::open_in_memory()?;
        connection.execute_batch(SCHEMA)?;
        Ok(Self { connection })
    }

    /// Open the task-fact store without creating it or applying the schema.
    ///
    /// Setup uses this to prove the resident daemon initialized the store
    /// before any Harness configuration is written. A missing or schema-less
    /// database is reported instead of being created as a side effect.
    pub fn open_existing(path: impl AsRef<Path>) -> StoreResult<Self> {
        let connection = Connection::open_with_flags(
            path.as_ref(),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE,
        )?;
        Ok(Self { connection })
    }

    /// Open an existing store without creating, migrating, or writing it.
    /// Offline diagnostics use immutable mode so SQLite cannot create WAL/SHM
    /// sidecars in EMO_HOME. The caller must check for an uncheckpointed WAL
    /// before relying on this snapshot for a schema audit.
    pub fn open_read_only(path: impl AsRef<Path>) -> StoreResult<Self> {
        let path = path.as_ref();
        let uri = format!("file:{}?mode=ro&immutable=1", sqlite_file_uri_path(path));
        let connection = Connection::open_with_flags(
            uri,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_URI,
        )?;
        connection.pragma_update(None, "query_only", "ON")?;
        Ok(Self { connection })
    }

    pub fn record_inbound(&self, envelope: &Envelope) -> StoreResult<i64> {
        check_reference(envelope.message_id.as_str(), "message_id")?;
        check_reference(envelope.source.as_str(), "source")?;
        check_reference(envelope.conversation_id.as_str(), "conversation_id")?;
        check_reference(envelope.sender_hash.as_str(), "sender_hash")?;
        self.connection.execute(
            "INSERT INTO task_facts
                (message_id, source, conversation_id, sender_hash, direction, status, size, kind, occurred_at)
             VALUES (?1, ?2, ?3, ?4, 'inbound', 'received', ?5, ?6, ?7)",
            params![
                envelope.message_id,
                envelope.source,
                envelope.conversation_id,
                envelope.sender_hash,
                envelope.size as i64,
                kind_as_str(envelope.kind),
                envelope.timestamp,
            ],
        )?;
        Ok(self.connection.last_insert_rowid())
    }

    pub fn record_outbound(&self, sent: &SentRef, status: TaskStatus) -> StoreResult<i64> {
        check_reference(sent.message_id.as_str(), "message_id")?;
        check_reference(sent.channel.as_str(), "source")?;
        check_reference(sent.conversation_id.as_str(), "conversation_id")?;
        self.connection.execute(
            "INSERT INTO task_facts
                (message_id, source, conversation_id, sender_hash, direction, status, size, kind, occurred_at)
             VALUES (?1, ?2, ?3, ?4, 'outbound', ?5, ?6, ?7, ?8)",
            params![
                sent.message_id,
                sent.channel,
                sent.conversation_id,
                hash_ref(&sent.conversation_id),
                status_as_str(status),
                sent.size as i64,
                kind_as_str(MessageKind::Text),
                if sent.timestamp == 0 { now_unix_ms() } else { sent.timestamp },
            ],
        )?;
        Ok(self.connection.last_insert_rowid())
    }

    pub fn set_status(&self, id: i64, status: TaskStatus) -> StoreResult<()> {
        self.connection.execute(
            "UPDATE task_facts SET status = ?1 WHERE id = ?2",
            params![status_as_str(status), id],
        )?;
        Ok(())
    }

    pub fn list(&self, limit: usize) -> StoreResult<Vec<TaskFact>> {
        let mut statement = self.connection.prepare(
            "SELECT id, message_id, source, conversation_id, sender_hash,
                    direction, status, size, kind, occurred_at
             FROM task_facts ORDER BY id DESC LIMIT ?1",
        )?;
        let rows = statement.query_map(params![limit as i64], |row| {
            Ok(TaskFact {
                id: row.get(0)?,
                message_id: row.get(1)?,
                source: row.get(2)?,
                conversation_id: row.get(3)?,
                sender_hash: row.get(4)?,
                direction: match row.get::<_, String>(5)?.as_str() {
                    "inbound" => Direction::Inbound,
                    "outbound" => Direction::Outbound,
                    _ => return Err(rusqlite::Error::InvalidQuery),
                },
                status: match row.get::<_, String>(6)?.as_str() {
                    "received" => TaskStatus::Received,
                    "sent" => TaskStatus::Sent,
                    "failed" => TaskStatus::Failed,
                    _ => return Err(rusqlite::Error::InvalidQuery),
                },
                size: row.get::<_, i64>(7)? as usize,
                kind: match row.get::<_, String>(8)?.as_str() {
                    "text" => MessageKind::Text,
                    "file" => MessageKind::File,
                    "image" => MessageKind::Image,
                    "unsupported" => MessageKind::Unsupported,
                    _ => return Err(rusqlite::Error::InvalidQuery),
                },
                occurred_at: row.get(9)?,
            })
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    pub fn count(&self) -> StoreResult<usize> {
        Ok(self
            .connection
            .query_row("SELECT COUNT(*) FROM task_facts", [], |row| {
                row.get::<_, i64>(0)
            })? as usize)
    }

    pub fn table_columns(&self) -> StoreResult<Vec<(String, String)>> {
        self.columns_for_table("task_facts")
    }

    /// List every user table and its column names/types without reading rows.
    /// Internal SQLite tables (such as `sqlite_sequence`) are excluded.
    pub fn schema_tables(&self) -> StoreResult<Vec<SchemaTable>> {
        let mut statement = self.connection.prepare(
            "SELECT name FROM main.sqlite_schema
             WHERE type = 'table' AND name NOT GLOB 'sqlite_*'
             ORDER BY name",
        )?;
        let names = statement
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        names
            .into_iter()
            .map(|name| {
                let columns = self.columns_for_table(&name)?;
                Ok(SchemaTable { name, columns })
            })
            .collect()
    }

    fn columns_for_table(&self, table: &str) -> StoreResult<Vec<(String, String)>> {
        let mut statement = self
            .connection
            .prepare("SELECT name, type FROM pragma_table_xinfo(?1, 'main')")?;
        let rows = statement.query_map([table], |row| Ok((row.get(0)?, row.get(1)?)))?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }
}

fn sqlite_file_uri_path(path: &Path) -> String {
    let mut escaped = String::new();
    #[cfg(unix)]
    let bytes = std::os::unix::ffi::OsStrExt::as_bytes(path.as_os_str()).to_vec();
    #[cfg(not(unix))]
    let bytes = path.as_os_str().to_string_lossy().into_bytes();
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for byte in bytes {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'_' | b'.' | b'~' | b':') {
            escaped.push(byte as char);
        } else {
            escaped.push('%');
            escaped.push(HEX[(byte >> 4) as usize] as char);
            escaped.push(HEX[(byte & 0x0f) as usize] as char);
        }
    }
    escaped
}

const SCHEMA: &str = r#"
PRAGMA journal_mode = WAL;
PRAGMA foreign_keys = ON;
CREATE TABLE IF NOT EXISTS task_facts (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    message_id TEXT NOT NULL,
    source TEXT NOT NULL,
    conversation_id TEXT NOT NULL,
    sender_hash TEXT NOT NULL,
    direction TEXT NOT NULL CHECK (direction IN ('inbound', 'outbound')),
    status TEXT NOT NULL CHECK (status IN ('received', 'sent', 'failed')),
    size INTEGER NOT NULL CHECK (size >= 0),
    kind TEXT NOT NULL CHECK (kind IN ('text', 'file', 'image', 'unsupported')),
    occurred_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS task_facts_conversation_idx
    ON task_facts(source, conversation_id, occurred_at);
"#;

fn kind_as_str(kind: MessageKind) -> &'static str {
    match kind {
        MessageKind::Text => "text",
        MessageKind::File => "file",
        MessageKind::Image => "image",
        MessageKind::Unsupported => "unsupported",
    }
}

fn status_as_str(status: TaskStatus) -> &'static str {
    match status {
        TaskStatus::Received => "received",
        TaskStatus::Sent => "sent",
        TaskStatus::Failed => "failed",
    }
}

fn hash_ref(value: &str) -> String {
    hash_bytes(value.as_bytes())
}

/// Persisted references are bounded so an oversized identifier can never be
/// written to the task-fact table. The store holds references only; this is a
/// size guard, not a message-data filter.
fn check_reference(value: &str, field: &'static str) -> StoreResult<()> {
    if value.len() > MAX_IDENTIFIER_BYTES {
        return Err(StoreError::InvalidReference(field));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use emo_core::{Envelope, MessageKind, SentRef};

    #[test]
    fn stores_only_task_facts() {
        let store = FactStore::open_in_memory().unwrap();
        let envelope = Envelope::new(
            "fake",
            "conversation-1",
            "message-1",
            "sender-1",
            MessageKind::Text,
            12,
            None,
            Vec::new(),
        );
        let id = store.record_inbound(&envelope).unwrap();
        store.set_status(id, TaskStatus::Sent).unwrap();
        let facts = store.list(10).unwrap();
        assert_eq!(facts.len(), 1);
        assert_eq!(facts[0].message_id, "message-1");
        assert_eq!(facts[0].size, 12);
        assert_eq!(store.table_columns().unwrap().len(), 10);
    }

    #[test]
    fn oversized_references_are_never_persisted() {
        let store = FactStore::open_in_memory().unwrap();
        let oversized = "m".repeat(MAX_IDENTIFIER_BYTES + 1);
        let envelope = Envelope::new(
            "fake",
            "conversation-1",
            oversized.clone(),
            "sender-1",
            MessageKind::Text,
            12,
            None,
            Vec::new(),
        );
        assert!(matches!(
            store.record_inbound(&envelope),
            Err(StoreError::InvalidReference("message_id"))
        ));
        let sent = SentRef {
            channel: "fake".into(),
            conversation_id: "conversation-1".into(),
            message_id: oversized,
            timestamp: 1,
            size: 12,
        };
        assert!(matches!(
            store.record_outbound(&sent, TaskStatus::Sent),
            Err(StoreError::InvalidReference("message_id"))
        ));
        assert!(store.list(10).unwrap().is_empty());
    }

    #[test]
    fn open_read_only_never_creates_or_migrates() {
        let directory = tempfile::tempdir().unwrap();
        let missing = directory.path().join("missing.db");
        assert!(FactStore::open_read_only(&missing).is_err());
        assert!(!missing.exists());

        let initialized = directory.path().join("initialized ?#%.db");
        FactStore::open(&initialized).unwrap();
        let store = FactStore::open_read_only(&initialized).unwrap();
        assert_eq!(store.table_columns().unwrap().len(), 10);
        assert!(
            store
                .record_inbound(&Envelope::new(
                    "fake",
                    "conversation-1",
                    "message-1",
                    "sender-1",
                    MessageKind::Text,
                    12,
                    None,
                    Vec::new(),
                ))
                .is_err()
        );
    }

    #[test]
    #[cfg(unix)]
    fn open_creates_private_database_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("facts.db");
        drop(FactStore::open(&database).unwrap());
        let mode = std::fs::metadata(&database).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn open_existing_never_creates_or_migrates() {
        let directory = tempfile::tempdir().unwrap();
        let missing = directory.path().join("missing.db");
        assert!(FactStore::open_existing(&missing).is_err());
        assert!(!missing.exists());

        let empty = directory.path().join("empty.db");
        std::fs::write(&empty, []).unwrap();
        let store = FactStore::open_existing(&empty).unwrap();
        assert!(store.table_columns().unwrap().is_empty());

        let initialized = directory.path().join("initialized.db");
        FactStore::open(&initialized).unwrap();
        let store = FactStore::open_existing(&initialized).unwrap();
        assert_eq!(store.table_columns().unwrap().len(), 10);
    }
}
