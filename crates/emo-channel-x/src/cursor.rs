//! Durable, content-free polling cursor for the X DM adapter.
//!
//! X DM pages are newest-first and `next_token` walks backward through
//! history. The cursor therefore stores only an opaque backlog token, the next
//! polling lane, and a numeric high-water mark for event ids already observed.
//! Message bodies, attachment data, and sender metadata are never written here.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use emo_core::{EmoError, EmoResult};
use serde::{Deserialize, Serialize};

use crate::model::{is_numeric_id, is_valid_event_id};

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
    seen_through_event_id: Option<String>,
}

impl PollCursor {
    pub(crate) fn new(authenticated_user_id: String) -> Self {
        Self {
            version: CURSOR_VERSION,
            authenticated_user_id,
            next_poll: PollKind::Newest,
            backlog_token: None,
            backlog_initialized: false,
            seen_through_event_id: None,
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
        self.validate(&self.authenticated_user_id)?;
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

    /// Whether a newest-page event was already observed at or below the
    /// durable high-water mark. This keeps a repeatedly full newest page from
    /// re-enqueueing old history after the volatile dedupe window evicts it.
    /// Backlog pages must not use this filter: their purpose is to deliver
    /// history older than the mark.
    pub(crate) fn newest_event_is_seen(&self, event_id: &str) -> bool {
        is_valid_event_id(event_id)
            && self
                .seen_through_event_id
                .as_deref()
                .is_some_and(|high_water| !event_id_is_newer_than(event_id, high_water))
    }

    /// Advance after a newest-page request. Existing backlog work is never
    /// replaced by a newer token. Once the initial backlog is drained, a new
    /// backlog starts only when a full newest page is entirely newer than the
    /// durable high-water mark. A full page made entirely of seen history is
    /// not overflow and must not restart the crawl. If a full page has a token
    /// but no valid id boundary, stop rather than silently skipping possible
    /// overflow or repeatedly walking an unverifiable token.
    ///
    /// While a backlog token is active, the durable high-water mark does not
    /// advance. Otherwise a newest page could move the mark past events that
    /// are still hidden behind the older backlog token. Newest-page filtering
    /// remains safe: events above the unchanged mark are delivered, and the
    /// backlog drains before the mark can move forward again.
    pub(crate) fn after_newest(
        &mut self,
        next_token: Option<String>,
        page_full: bool,
        oldest_event_id: Option<&str>,
        newest_event_id: Option<&str>,
    ) -> EmoResult<()> {
        self.validate(&self.authenticated_user_id)?;
        validate_token(next_token.as_deref())?;
        validate_event_id(oldest_event_id)?;
        validate_event_id(newest_event_id)?;
        // Capture whether this request must preserve an older backlog before
        // initializing a token below. The initial newest page and a new
        // overflow crawl must still establish the durable high-water mark;
        // only a pre-existing older backlog suppresses that update.
        let had_active_backlog = self.backlog_token.is_some();
        if !self.backlog_initialized {
            self.backlog_initialized = true;
            self.backlog_token = next_token;
        } else if self.backlog_token.is_none() && page_full && next_token.is_some() {
            let Some(oldest_event_id) = oldest_event_id else {
                return Err(EmoError::Channel(
                    "X polling cursor cannot infer overflow without a valid event id boundary; refusing to skip unread pages".into(),
                ));
            };
            let unseen_overflow = match self.seen_through_event_id.as_deref() {
                // Fresh or legacy cursors may not have a durable high-water
                // mark yet. A full newest page with a token could hide unseen
                // overflow, so walk it once conservatively. This page
                // establishes the mark below; subsequent newest pages can then
                // distinguish seen history from actual overflow without
                // restarting the crawl.
                None => true,
                Some(high_water) => event_id_is_newer_than(oldest_event_id, high_water),
            };
            if unseen_overflow {
                self.backlog_token = next_token;
            }
        }
        if !had_active_backlog {
            self.observe_event_id(newest_event_id);
        }
        self.next_poll = if self.backlog_token.is_some() {
            PollKind::Backlog
        } else {
            PollKind::Newest
        };
        Ok(())
    }

    /// Advance after a backlog-page request. The next cycle always checks the
    /// newest page so a long backlog cannot starve newly arriving DMs. An
    /// existing high-water mark never moves backward; a legacy cursor without
    /// one establishes it from the newest page, because a backlog page can be
    /// older than events already observed before the upgrade.
    pub(crate) fn after_backlog(
        &mut self,
        next_token: Option<String>,
        newest_event_id: Option<&str>,
    ) -> EmoResult<()> {
        self.validate(&self.authenticated_user_id)?;
        validate_token(next_token.as_deref())?;
        validate_event_id(newest_event_id)?;
        self.backlog_initialized = true;
        if self.seen_through_event_id.is_some() {
            self.observe_event_id(newest_event_id);
        }
        self.backlog_token = next_token;
        self.next_poll = PollKind::Newest;
        Ok(())
    }

    fn observe_event_id(&mut self, event_id: Option<&str>) {
        let Some(event_id) = event_id else {
            return;
        };
        if self
            .seen_through_event_id
            .as_deref()
            .is_none_or(|high_water| event_id_is_newer_than(event_id, high_water))
        {
            self.seen_through_event_id = Some(event_id.to_owned());
        }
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
        validate_event_id(self.seen_through_event_id.as_deref())?;
        // The only valid uninitialized state is the untouched cursor: no
        // high-water mark, no backlog token, and no request for a backlog page.
        // Every other uninitialized combination is impossible and could make
        // the next newest-page success overwrite unread history.
        if !self.backlog_initialized {
            if self.backlog_token.is_some() {
                return Err(EmoError::Channel(
                    "X polling cursor has a backlog token but no initialized backlog; refusing to skip unread pages".into(),
                ));
            }
            if self.seen_through_event_id.is_some() {
                return Err(EmoError::Channel(
                    "X polling cursor has a high-water mark but no initialized backlog; refusing to skip unread pages".into(),
                ));
            }
            if self.next_poll != PollKind::Newest {
                return Err(EmoError::Channel(
                    "X polling cursor requests a backlog before initialization; refusing to skip unread pages".into(),
                ));
            }
        }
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

fn validate_event_id(event_id: Option<&str>) -> EmoResult<()> {
    if let Some(event_id) = event_id
        && (!is_valid_event_id(event_id) || event_id.len() > MAX_CURSOR_TOKEN_BYTES)
    {
        return Err(EmoError::Channel(
            "X polling cursor contains an invalid event id boundary".into(),
        ));
    }
    Ok(())
}

/// Compare validated numeric X event ids without parsing them into a
/// fixed-width integer: trimming leading zeroes and then comparing digit count
/// and bytes supports identifiers larger than u128.
fn event_id_is_newer_than(candidate: &str, high_water: &str) -> bool {
    let candidate = candidate.trim_start_matches('0');
    let high_water = high_water.trim_start_matches('0');
    (candidate.len(), candidate) > (high_water.len(), high_water)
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
            .after_newest(Some("OPAQUE-TOKEN".into()), true, Some("200"), Some("200"))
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
    fn cursor_with_unread_history_but_no_backlog_state_fails_closed() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("x-poll-cursor.json");
        let mut cursor = PollCursor::new("42".into());
        cursor
            .after_newest(Some("UNREAD".into()), true, Some("100"), Some("100"))
            .unwrap();
        // An uninitialized flag with no token can only arise from invalid or
        // manually corrupted state: a real drained backlog sets the flag, while
        // unread history retains its token. It must never silently reset to the
        // newest page and discard the unread backlog.
        cursor.backlog_initialized = false;
        cursor.backlog_token = None;
        assert!(cursor.save(&path).is_err());
        std::fs::write(
            &path,
            br#"{"version":1,"authenticated_user_id":"42","next_poll":"newest","backlog_token":null,"backlog_initialized":false,"seen_through_event_id":"100"}"#,
        )
        .unwrap();
        assert!(PollCursor::load(&path, "42").is_err());

        // The initial, untouched cursor has no high-water mark and is safe.
        PollCursor::new("42".into()).save(&path).unwrap();
        assert_eq!(
            PollCursor::load(&path, "42").unwrap().seen_through_event_id,
            None
        );
    }

    #[test]
    fn every_impossible_uninitialized_cursor_state_fails_closed_before_mutation() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("x-poll-cursor.json");

        for next_poll in [PollKind::Newest, PollKind::Backlog] {
            for backlog_token in [None, Some("UNREAD")] {
                for seen_through_event_id in [None, Some("100")] {
                    // The untouched cursor is the sole valid uninitialized
                    // state. Every other combination is impossible.
                    if next_poll == PollKind::Newest
                        && backlog_token.is_none()
                        && seen_through_event_id.is_none()
                    {
                        continue;
                    }
                    let mut cursor = PollCursor::new("42".into());
                    cursor.next_poll = next_poll;
                    cursor.backlog_token = backlog_token.map(str::to_owned);
                    cursor.seen_through_event_id = seen_through_event_id.map(str::to_owned);
                    let before = cursor.clone();

                    assert!(cursor.save(&path).is_err());
                    assert!(cursor.request_token().is_err());
                    assert!(
                        cursor
                            .after_newest(
                                Some("REPLACEMENT".into()),
                                true,
                                Some("200"),
                                Some("200"),
                            )
                            .is_err()
                    );
                    assert_eq!(cursor, before);
                    assert!(cursor.after_backlog(None, Some("200")).is_err());
                    assert_eq!(cursor, before);

                    // Persisted impossible state is rejected on load too,
                    // before it can overwrite or discard the unread token.
                    std::fs::write(&path, serde_json::to_vec(&cursor).unwrap()).unwrap();
                    assert!(PollCursor::load(&path, "42").is_err());
                }
            }
        }

        // Valid untouched and initialized cursors remain usable.
        PollCursor::new("42".into()).save(&path).unwrap();
        assert_eq!(
            PollCursor::load(&path, "42").unwrap(),
            PollCursor::new("42".into())
        );
        let mut initialized = PollCursor::new("42".into());
        initialized
            .after_newest(Some("UNREAD".into()), true, Some("100"), Some("100"))
            .unwrap();
        initialized.save(&path).unwrap();
        assert_eq!(PollCursor::load(&path, "42").unwrap(), initialized);
        initialized.after_backlog(None, Some("99")).unwrap();
        initialized.save(&path).unwrap();
        assert_eq!(PollCursor::load(&path, "42").unwrap(), initialized);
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
        cursor
            .after_newest(Some("OLDER-1".into()), true, Some("200"), Some("200"))
            .unwrap();
        assert_eq!(cursor.next_poll(), PollKind::Backlog);
        cursor
            .after_backlog(Some("OLDER-2".into()), Some("150"))
            .unwrap();
        assert_eq!(cursor.next_poll(), PollKind::Newest);
        cursor
            .after_newest(Some("IGNORED".into()), true, Some("200"), Some("200"))
            .unwrap();
        assert_eq!(cursor.request_token().unwrap(), Some("OLDER-2"));
        cursor.after_backlog(None, Some("100")).unwrap();
        cursor
            .after_newest(Some("HISTORY".into()), false, Some("200"), Some("200"))
            .unwrap();
        assert_eq!(cursor.next_poll(), PollKind::Newest);
        cursor
            .after_newest(Some("OVERFLOW".into()), true, Some("201"), Some("202"))
            .unwrap();
        assert_eq!(cursor.request_token().unwrap(), Some("OVERFLOW"));
    }

    #[test]
    fn active_backlog_does_not_advance_high_water_past_unfetched_overflow() {
        let mut cursor = PollCursor::new("42".into());
        cursor.backlog_initialized = true;
        cursor.backlog_token = Some("OLDER-BACKLOG".into());
        cursor.next_poll = PollKind::Backlog;
        cursor.seen_through_event_id = Some("200".into());

        // More than one page of new events arrives while the older backlog is
        // still active. The newest page's token points at the unseen overflow,
        // but the older backlog must drain first. Advancing the high-water mark
        // here would make that overflow look already observed after the drain.
        cursor
            .after_newest(
                Some("NEWER-OVERFLOW".into()),
                true,
                Some("301"),
                Some("350"),
            )
            .unwrap();
        assert_eq!(cursor.request_token().unwrap(), Some("OLDER-BACKLOG"));
        assert_eq!(cursor.seen_through_event_id.as_deref(), Some("200"));

        cursor.after_backlog(None, Some("100")).unwrap();
        assert_eq!(cursor.seen_through_event_id.as_deref(), Some("200"));
        cursor
            .after_newest(
                Some("NEWER-OVERFLOW".into()),
                true,
                Some("301"),
                Some("350"),
            )
            .unwrap();
        assert_eq!(cursor.request_token().unwrap(), Some("NEWER-OVERFLOW"));
        assert_eq!(cursor.seen_through_event_id.as_deref(), Some("350"));
    }

    #[test]
    fn full_seen_newest_pages_do_not_restart_a_drained_backlog() {
        let mut cursor = PollCursor::new("42".into());
        cursor
            .after_newest(Some("BACKLOG".into()), true, Some("200"), Some("200"))
            .unwrap();
        cursor.after_backlog(None, Some("100")).unwrap();

        // Each newest page still has max_results old events and a token, but
        // every id is at or below the durable high-water mark.
        for _ in 0..4 {
            cursor
                .after_newest(Some("OLD-HISTORY".into()), true, Some("100"), Some("101"))
                .unwrap();
            assert_eq!(cursor.next_poll(), PollKind::Newest);
            assert_eq!(cursor.request_token().unwrap(), None);
        }
        // Even after the volatile SeenIds window has evicted ids, a full page
        // of already observed history still cannot restart the crawl.
        cursor
            .after_newest(Some("OLD-HISTORY".into()), true, Some("100"), Some("101"))
            .unwrap();
        assert_eq!(cursor.next_poll(), PollKind::Newest);

        // A full page mixing seen and unseen ids has room for all unseen ids
        // on the page itself, so its token does not imply hidden overflow.
        cursor
            .after_newest(Some("MIXED".into()), true, Some("199"), Some("201"))
            .unwrap();
        assert_eq!(cursor.next_poll(), PollKind::Newest);
        assert_eq!(cursor.seen_through_event_id.as_deref(), Some("201"));

        // A full page entirely above the high-water mark means more than
        // max_results unseen events exist, so walk the older overflow page.
        cursor
            .after_newest(Some("OVERFLOW".into()), true, Some("202"), Some("203"))
            .unwrap();
        assert_eq!(cursor.next_poll(), PollKind::Backlog);
        assert_eq!(cursor.request_token().unwrap(), Some("OVERFLOW"));
    }

    #[test]
    fn seen_high_water_survives_restart_after_seen_id_eviction() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("x-poll-cursor.json");
        let mut cursor = PollCursor::new("42".into());
        cursor
            .after_newest(Some("BACKLOG".into()), true, Some("200"), Some("200"))
            .unwrap();
        cursor.after_backlog(None, Some("100")).unwrap();
        cursor.save(&path).unwrap();
        let mut restarted = PollCursor::load(&path, "42").unwrap();

        // Model more than SEEN_CAPACITY distinct ids arriving after the
        // high-water mark. They fill the volatile SeenIds window in
        // channel.rs, so old history is no longer deduplicated in memory;
        // only the durable cursor still prevents another crawl from
        // re-emitting it.
        let mut seen = crate::channel::SeenIds::new();
        assert!(!seen.insert("100"));
        for id in 201..=(200 + crate::channel::SEEN_CAPACITY) {
            let id = id.to_string();
            assert!(!seen.insert(&id));
            restarted
                .after_newest(Some("NEWEST".into()), false, Some(&id), Some(&id))
                .unwrap();
        }
        // The old id was present before the window filled and has now been
        // evicted, so only the durable high-water mark suppresses its replay.
        assert!(!seen.contains("100"));
        restarted.save(&path).unwrap();
        let mut restarted = PollCursor::load(&path, "42").unwrap();
        assert_eq!(restarted.next_poll(), PollKind::Newest);
        assert!(restarted.newest_event_is_seen("100"));
        assert!(restarted.newest_event_is_seen("101"));
        assert!(!restarted.newest_event_is_seen("4297"));
        assert!(!restarted.newest_event_is_seen("not-an-id"));
        for _ in 0..4 {
            restarted
                .after_newest(Some("OLD-HISTORY".into()), true, Some("100"), Some("101"))
                .unwrap();
            assert_eq!(restarted.next_poll(), PollKind::Newest);
            assert_eq!(restarted.request_token().unwrap(), None);
        }
    }

    #[test]
    fn legacy_cursor_json_without_a_high_water_mark_checks_overflow_once() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("x-poll-cursor.json");
        std::fs::write(
            &path,
            br#"{"version":1,"authenticated_user_id":"42","next_poll":"newest","backlog_token":null,"backlog_initialized":true}"#,
        )
        .unwrap();
        let mut cursor = PollCursor::load(&path, "42").unwrap();
        assert_eq!(cursor.seen_through_event_id, None);
        cursor
            .after_newest(Some("OLD-HISTORY".into()), true, Some("100"), Some("100"))
            .unwrap();
        assert_eq!(cursor.next_poll(), PollKind::Backlog);
        assert_eq!(cursor.request_token().unwrap(), Some("OLD-HISTORY"));
        assert_eq!(cursor.seen_through_event_id.as_deref(), Some("100"));

        // After the conservative backlog page drains, a repeated seen newest
        // page does not restart the crawl; genuinely newer overflow still does.
        cursor.after_backlog(None, Some("99")).unwrap();
        cursor
            .after_newest(Some("OLD-HISTORY".into()), true, Some("100"), Some("100"))
            .unwrap();
        assert_eq!(cursor.next_poll(), PollKind::Newest);
        assert_eq!(cursor.request_token().unwrap(), None);

        cursor
            .after_newest(Some("OVERFLOW".into()), true, Some("101"), Some("102"))
            .unwrap();
        assert_eq!(cursor.next_poll(), PollKind::Backlog);
        assert_eq!(cursor.request_token().unwrap(), Some("OVERFLOW"));
    }

    #[test]
    fn legacy_drained_cursor_without_a_high_water_mark_checks_possible_overflow_once() {
        let mut cursor = PollCursor::new("42".into());
        cursor.backlog_initialized = true;
        cursor
            .after_newest(Some("OLD-HISTORY".into()), true, Some("100"), Some("100"))
            .unwrap();
        assert_eq!(cursor.next_poll(), PollKind::Backlog);
        assert_eq!(cursor.request_token().unwrap(), Some("OLD-HISTORY"));

        cursor.after_backlog(None, None).unwrap();
        cursor
            .after_newest(Some("OLD-HISTORY".into()), true, Some("100"), Some("100"))
            .unwrap();
        assert_eq!(cursor.next_poll(), PollKind::Newest);
        assert_eq!(cursor.request_token().unwrap(), None);
    }

    #[test]
    fn legacy_backlog_cursor_without_a_high_water_mark_waits_for_newest_history() {
        let mut cursor = PollCursor::new("42".into());
        cursor.backlog_initialized = true;
        cursor.backlog_token = Some("BACKLOG".into());
        cursor.next_poll = PollKind::Backlog;
        cursor.after_backlog(None, Some("100")).unwrap();
        assert_eq!(cursor.seen_through_event_id, None);

        // The pre-upgrade newest page may already have contained ids above
        // this older backlog page. Without a high-water mark, conservatively
        // walk the possible overflow once; the newest page establishes it.
        cursor
            .after_newest(Some("OLD-HISTORY".into()), true, Some("100"), Some("101"))
            .unwrap();
        assert_eq!(cursor.next_poll(), PollKind::Backlog);
        assert_eq!(cursor.request_token().unwrap(), Some("OLD-HISTORY"));
        assert_eq!(cursor.seen_through_event_id.as_deref(), Some("101"));
    }

    #[test]
    fn event_id_comparison_handles_maximum_documented_ids() {
        let newer = "9999999999999999999";
        let older = "8888888888888888888";
        assert!(event_id_is_newer_than(newer, older));
        assert!(!event_id_is_newer_than(older, newer));
        assert!(!event_id_is_newer_than(newer, newer));
        assert!(event_id_is_newer_than(newer, "00099"));
    }

    #[test]
    fn full_newest_page_without_a_valid_boundary_fails_closed() {
        for high_water in [None, Some("100")] {
            let mut cursor = PollCursor::new("42".into());
            cursor.backlog_initialized = true;
            cursor.seen_through_event_id = high_water.map(str::to_owned);
            let before = cursor.clone();

            let error = cursor
                .after_newest(Some("OLDER".into()), true, None, None)
                .unwrap_err();
            assert!(error.to_string().contains("cannot infer overflow"));
            assert_eq!(cursor, before);
        }
    }

    #[test]
    fn invalid_event_boundary_fails_closed_without_advancing() {
        let mut cursor = PollCursor::new("42".into());
        cursor
            .after_newest(Some("BACKLOG".into()), true, Some("100"), Some("100"))
            .unwrap();
        let before = cursor.clone();
        assert!(cursor.after_backlog(None, Some("not-an-id")).is_err());
        assert_eq!(cursor, before);
        assert!(cursor.after_backlog(None, Some("")).is_err());
        assert_eq!(cursor, before);

        cursor.backlog_initialized = true;
        cursor.seen_through_event_id = Some("not-an-id".into());
        assert!(
            cursor
                .save(&tempfile::tempdir().unwrap().path().join("cursor"))
                .is_err()
        );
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
