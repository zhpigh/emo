//! Durable, content-free polling cursor for the X DM adapter.
//!
//! X DM pages are newest-first and `next_token` walks backward through
//! history. The cursor therefore stores only an opaque backlog token and the
//! next polling lane. Message bodies, attachment data, and sender metadata are
//! never written here.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use emo_core::{EmoError, EmoResult};
use serde::{Deserialize, Serialize};

use crate::model::is_numeric_id;

pub(crate) const CURSOR_VERSION: u8 = 1;
pub(crate) const MAX_CURSOR_BYTES: u64 = 64 * 1024;
pub(crate) const MAX_CURSOR_TOKEN_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PollKind {
    Newest,
    Backlog,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PollCursor {
    version: u8,
    authenticated_user_id: String,
    next_poll: PollKind,
    backlog_token: Option<String>,
    backlog_initialized: bool,
}

impl PollCursor {
    pub(crate) fn new(authenticated_user_id: String) -> Self {
        Self {
            version: CURSOR_VERSION,
            authenticated_user_id,
            next_poll: PollKind::Newest,
            backlog_token: None,
            backlog_initialized: false,
        }
    }

    pub(crate) fn load(path: &Path, authenticated_user_id: &str) -> EmoResult<Self> {
        let metadata = match std::fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(Self::new(authenticated_user_id.to_owned()));
            }
            Err(error) => return Err(cursor_error("could not inspect X polling cursor", error)),
        };
        if !metadata.file_type().is_file() || metadata.len() > MAX_CURSOR_BYTES {
            return Err(EmoError::Channel(
                "X polling cursor is not a bounded regular file".into(),
            ));
        }
        let file = File::open(path)
            .map_err(|error| cursor_error("could not open X polling cursor", error))?;
        let mut bytes = Vec::new();
        file.take(MAX_CURSOR_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| cursor_error("could not read X polling cursor", error))?;
        if bytes.len() as u64 > MAX_CURSOR_BYTES {
            return Err(EmoError::Channel(
                "X polling cursor exceeds its size bound".into(),
            ));
        }
        let cursor: Self = serde_json::from_slice(&bytes).map_err(|_| {
            EmoError::Channel("X polling cursor is corrupt; refusing to skip unread pages".into())
        })?;
        cursor.validate(authenticated_user_id)?;
        Ok(cursor)
    }

    pub(crate) fn save(&self, path: &Path) -> EmoResult<()> {
        self.validate(&self.authenticated_user_id)?;
        let bytes = serde_json::to_vec(self)
            .map_err(|_| EmoError::Channel("could not encode X polling cursor".into()))?;
        if bytes.len() as u64 > MAX_CURSOR_BYTES {
            return Err(EmoError::Channel(
                "X polling cursor exceeds its size bound".into(),
            ));
        }
        let temporary = temporary_path(path);
        write_private_atomic(path, &temporary, &bytes)
    }

    pub(crate) fn next_poll(&self) -> PollKind {
        self.next_poll
    }

    pub(crate) fn authenticated_user_id(&self) -> &str {
        &self.authenticated_user_id
    }

    pub(crate) fn request_token(&self) -> EmoResult<Option<&str>> {
        match self.next_poll {
            PollKind::Newest => Ok(None),
            PollKind::Backlog => match self.backlog_token.as_deref() {
                Some(token) => Ok(Some(token)),
                None => Err(EmoError::Channel(
                    "X polling cursor has no backlog token; refusing to skip unread pages".into(),
                )),
            },
        }
    }

    /// Advance after a newest-page request. Existing backlog work is never
    /// replaced by a newer token. Once the initial backlog is drained, a new
    /// backlog starts only when a newest page is full, preventing an endless
    /// crawl through already-read history while still catching overflow.
    pub(crate) fn after_newest(
        &mut self,
        next_token: Option<String>,
        page_full: bool,
    ) -> EmoResult<()> {
        validate_token(next_token.as_deref())?;
        if !self.backlog_initialized {
            self.backlog_initialized = true;
            self.backlog_token = next_token;
        } else if self.backlog_token.is_none() && page_full {
            self.backlog_token = next_token;
        }
        self.next_poll = if self.backlog_token.is_some() {
            PollKind::Backlog
        } else {
            PollKind::Newest
        };
        Ok(())
    }

    /// Advance after a backlog-page request. The next cycle always checks the
    /// newest page so a long backlog cannot starve newly arriving DMs.
    pub(crate) fn after_backlog(&mut self, next_token: Option<String>) -> EmoResult<()> {
        validate_token(next_token.as_deref())?;
        self.backlog_initialized = true;
        self.backlog_token = next_token;
        self.next_poll = PollKind::Newest;
        Ok(())
    }

    fn validate(&self, authenticated_user_id: &str) -> EmoResult<()> {
        if self.version != CURSOR_VERSION {
            return Err(EmoError::Channel(
                "unsupported X polling cursor version; refusing to skip unread pages".into(),
            ));
        }
        if self.authenticated_user_id != authenticated_user_id
            || !is_numeric_id(&self.authenticated_user_id)
        {
            return Err(EmoError::Channel(
                "X polling cursor belongs to a different or invalid authenticated user".into(),
            ));
        }
        validate_token(self.backlog_token.as_deref())?;
        if self.next_poll == PollKind::Backlog && self.backlog_token.is_none() {
            return Err(EmoError::Channel(
                "X polling cursor requests a backlog without a token".into(),
            ));
        }
        Ok(())
    }
}

fn validate_token(token: Option<&str>) -> EmoResult<()> {
    if let Some(token) = token
        && (token.is_empty() || token.len() > MAX_CURSOR_TOKEN_BYTES)
    {
        return Err(EmoError::Channel(
            "X polling cursor contains an invalid pagination token".into(),
        ));
    }
    Ok(())
}

fn temporary_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".tmp");
    PathBuf::from(name)
}

fn cursor_error(context: &str, error: io::Error) -> EmoError {
    EmoError::Channel(format!("{context}: {error}"))
}

fn write_private_atomic(path: &Path, temporary: &Path, bytes: &[u8]) -> EmoResult<()> {
    let mut file = match open_private_temporary(temporary) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            let metadata = std::fs::symlink_metadata(temporary).map_err(|error| {
                cursor_error("could not inspect X cursor temporary file", error)
            })?;
            if !metadata.file_type().is_file() {
                return Err(EmoError::Channel(
                    "X cursor temporary path is not a regular file".into(),
                ));
            }
            std::fs::remove_file(temporary).map_err(|error| {
                cursor_error("could not remove stale X cursor temporary file", error)
            })?;
            open_private_temporary(temporary)
                .map_err(|error| cursor_error("could not create X cursor temporary file", error))?
        }
        Err(error) => {
            return Err(cursor_error(
                "could not create X cursor temporary file",
                error,
            ));
        }
    };
    set_private_permissions(temporary)?;
    let result = (|| {
        file.write_all(bytes)
            .map_err(|error| cursor_error("could not write X polling cursor", error))?;
        file.sync_all()
            .map_err(|error| cursor_error("could not sync X polling cursor", error))?;
        drop(file);
        std::fs::rename(temporary, path)
            .map_err(|error| cursor_error("could not replace X polling cursor", error))
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(temporary);
    }
    result
}

#[cfg(unix)]
fn open_private_temporary(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

#[cfg(not(unix))]
fn open_private_temporary(path: &Path) -> io::Result<File> {
    OpenOptions::new().write(true).create_new(true).open(path)
}

#[cfg(unix)]
fn set_private_permissions(path: &Path) -> EmoResult<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .map_err(|error| cursor_error("could not protect X polling cursor", error))
}

#[cfg(not(unix))]
fn set_private_permissions(_path: &Path) -> EmoResult<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_round_trips_without_message_content() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("x-poll-cursor.json");
        let mut cursor = PollCursor::new("42".into());
        cursor
            .after_newest(Some("OPAQUE-TOKEN".into()), true)
            .unwrap();
        cursor.save(&path).unwrap();

        let loaded = PollCursor::load(&path, "42").unwrap();
        assert_eq!(loaded, cursor);
        assert_eq!(loaded.request_token().unwrap(), Some("OPAQUE-TOKEN"));
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("text"));
        assert!(!raw.contains("body"));
        assert!(!raw.contains("attachment"));
    }

    #[test]
    fn cursor_is_bound_to_the_authenticated_user() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("x-poll-cursor.json");
        PollCursor::new("42".into()).save(&path).unwrap();
        assert!(PollCursor::load(&path, "43").is_err());
    }

    #[test]
    fn corrupt_or_oversized_cursor_fails_closed() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("x-poll-cursor.json");
        std::fs::write(&path, b"not-json").unwrap();
        assert!(PollCursor::load(&path, "42").is_err());

        std::fs::write(&path, vec![b'x'; MAX_CURSOR_BYTES as usize + 1]).unwrap();
        assert!(PollCursor::load(&path, "42").is_err());
    }

    #[test]
    fn backlog_and_newest_lanes_alternate() {
        let mut cursor = PollCursor::new("42".into());
        cursor.after_newest(Some("OLDER-1".into()), true).unwrap();
        assert_eq!(cursor.next_poll(), PollKind::Backlog);
        cursor.after_backlog(Some("OLDER-2".into())).unwrap();
        assert_eq!(cursor.next_poll(), PollKind::Newest);
        cursor.after_newest(Some("IGNORED".into()), true).unwrap();
        assert_eq!(cursor.request_token().unwrap(), Some("OLDER-2"));
        cursor.after_backlog(None).unwrap();
        cursor.after_newest(Some("HISTORY".into()), false).unwrap();
        assert_eq!(cursor.next_poll(), PollKind::Newest);
        cursor.after_newest(Some("OVERFLOW".into()), true).unwrap();
        assert_eq!(cursor.request_token().unwrap(), Some("OVERFLOW"));
    }

    #[cfg(unix)]
    #[test]
    fn cursor_file_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("x-poll-cursor.json");
        PollCursor::new("42".into()).save(&path).unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}
