//! Zero-message-body MTProto session storage.
//!
//! Persists STRICTLY datacenter routing and 256-byte MTProto auth keys
//! (`home_dc` + `dc_options`). Never persists message bodies, chat histories,
//! contact names, or plaintext credentials. Any optional file write uses atomic
//! replacement with Unix `0600` permissions.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Mutex, MutexGuard};

use base64::Engine as _;
use grammers_session::types::{
    ChannelState, DcOption, PeerId, PeerInfo, UpdateState, UpdatesState,
};
use grammers_session::{BoxFuture, Session, SessionData};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

const BLOB_VERSION: u32 = 1;

/// Auth-key-only serializable snapshot. Contains ZERO message bodies,
/// ZERO chat titles, and ZERO message history.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct AuthKeyOnlyBlob {
    version: u32,
    home_dc: i32,
    dc_options: Vec<DcOption>,
}

#[derive(Debug)]
pub enum AuthSessionError {
    Poisoned,
}

impl std::fmt::Display for AuthSessionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Poisoned => f.write_str("telegram auth session lock poisoned"),
        }
    }
}

impl std::error::Error for AuthSessionError {}

/// In-memory `grammers_session::Session` that exports/imports strictly
/// MTProto auth keys (`home_dc` + `dc_options`). Peer cache and update cursors
/// remain strictly volatile in RAM.
pub struct AuthKeySession {
    inner: Mutex<SessionData>,
}

impl Default for AuthKeySession {
    fn default() -> Self {
        Self::new()
    }
}

impl AuthKeySession {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(SessionData::default()),
        }
    }

    fn data(&self) -> Result<MutexGuard<'_, SessionData>, AuthSessionError> {
        self.inner.lock().map_err(|_| AuthSessionError::Poisoned)
    }

    /// Exports ONLY `home_dc` and `dc_options` (auth keys) as base64 JSON.
    pub fn export_base64(&self) -> Result<Zeroizing<String>, String> {
        let guard = self.data().map_err(|e| e.to_string())?;
        let mut dc_options: Vec<DcOption> = guard.dc_options.values().cloned().collect();
        dc_options.sort_by_key(|d| d.id);
        let blob = AuthKeyOnlyBlob {
            version: BLOB_VERSION,
            home_dc: guard.home_dc,
            dc_options,
        };
        let raw = Zeroizing::new(
            serde_json::to_vec(&blob)
                .map_err(|_| "failed to serialize Telegram auth key".to_owned())?,
        );
        Ok(Zeroizing::new(
            base64::engine::general_purpose::STANDARD.encode(raw.as_slice()),
        ))
    }

    /// Imports an auth-key-only base64 snapshot into a fresh `AuthKeySession`.
    pub fn from_base64(encoded: &str) -> Result<Self, String> {
        let raw = Zeroizing::new(
            base64::engine::general_purpose::STANDARD
                .decode(encoded.trim())
                .map_err(|_| "invalid Telegram session encoding".to_owned())?,
        );
        let blob: AuthKeyOnlyBlob = serde_json::from_slice(&raw)
            .map_err(|_| "invalid Telegram auth-key session payload".to_owned())?;
        if blob.version != BLOB_VERSION {
            return Err(format!(
                "unsupported Telegram session version {}",
                blob.version
            ));
        }
        let mut base = SessionData::default();
        for opt in blob.dc_options {
            base.dc_options.insert(opt.id, opt);
        }
        if base.dc_options.contains_key(&blob.home_dc) {
            base.home_dc = blob.home_dc;
        }
        base.peer_infos = HashMap::new();
        base.updates_state = UpdatesState::default();
        Ok(Self {
            inner: Mutex::new(base),
        })
    }

    /// Saves strictly the auth-key blob to disk with `0600` permissions (atomic rename).
    pub fn save_to_file_0600(&self, path: &Path) -> Result<(), String> {
        let encoded = self.export_base64()?;
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)
                .map_err(|_| "failed to create Telegram session directory".to_owned())?;
        }
        let tmp = path.with_extension("tmp");
        write_secret_file_0600(&tmp, encoded.as_bytes())?;
        std::fs::rename(&tmp, path)
            .map_err(|_| "failed to atomically replace Telegram session file".to_owned())?;
        Ok(())
    }

    /// Loads strictly the auth-key blob from disk if present.
    pub fn load_from_file(path: &Path) -> Result<Self, String> {
        let raw = Zeroizing::new(
            std::fs::read_to_string(path)
                .map_err(|_| "failed to read Telegram session file".to_owned())?,
        );
        Self::from_base64(&raw)
    }

    /// Returns whether at least one DC holds a negotiated MTProto auth key.
    pub fn has_auth_key(&self) -> bool {
        self.data()
            .map(|d| d.dc_options.values().any(|dc| dc.auth_key.is_some()))
            .unwrap_or(false)
    }
}

fn write_secret_file_0600(path: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(path)
            .map_err(|_| "failed to open Telegram session temp file".to_owned())?;
        f.write_all(bytes)
            .map_err(|_| "failed to write Telegram auth key".to_owned())?;
        f.sync_all()
            .map_err(|_| "failed to sync Telegram session file".to_owned())?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .map_err(|_| "failed to enforce 0600 mode on Telegram session file".to_owned())?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let mut f = std::fs::File::create(path)
            .map_err(|_| "failed to create Telegram session temp file".to_owned())?;
        f.write_all(bytes)
            .map_err(|_| "failed to write Telegram auth key".to_owned())?;
        f.sync_all()
            .map_err(|_| "failed to sync Telegram session file".to_owned())?;
        Ok(())
    }
}

impl Session for AuthKeySession {
    type Error = AuthSessionError;

    fn home_dc_id(&self) -> Result<i32, AuthSessionError> {
        Ok(self.data()?.home_dc)
    }

    fn set_home_dc_id(&self, dc_id: i32) -> BoxFuture<'_, Result<(), AuthSessionError>> {
        Box::pin(async move {
            self.data()?.home_dc = dc_id;
            Ok(())
        })
    }

    fn dc_option(&self, dc_id: i32) -> Result<Option<DcOption>, AuthSessionError> {
        Ok(self.data()?.dc_options.get(&dc_id).cloned())
    }

    fn set_dc_option(&self, dc_option: &DcOption) -> BoxFuture<'_, Result<(), AuthSessionError>> {
        let dc_option = dc_option.clone();
        Box::pin(async move {
            self.data()?.dc_options.insert(dc_option.id, dc_option);
            Ok(())
        })
    }

    fn peer(&self, peer: PeerId) -> BoxFuture<'_, Result<Option<PeerInfo>, AuthSessionError>> {
        Box::pin(async move { Ok(self.data()?.peer_infos.get(&peer).cloned()) })
    }

    fn cache_peer(&self, peer: PeerInfo) -> BoxFuture<'_, Result<(), AuthSessionError>> {
        Box::pin(async move {
            self.data()?
                .peer_infos
                .entry(peer.id())
                .or_insert_with(|| peer.clone())
                .extend_info(&peer);
            Ok(())
        })
    }

    fn updates_state(&self) -> BoxFuture<'_, Result<UpdatesState, AuthSessionError>> {
        Box::pin(async move { Ok(self.data()?.updates_state.clone()) })
    }

    fn set_update_state(&self, update: UpdateState) -> BoxFuture<'_, Result<(), AuthSessionError>> {
        Box::pin(async move {
            let mut data = self.data()?;
            match update {
                UpdateState::All(updates_state) => data.updates_state = updates_state,
                UpdateState::Primary { pts, date, seq } => {
                    data.updates_state.pts = pts;
                    data.updates_state.date = date;
                    data.updates_state.seq = seq;
                }
                UpdateState::Secondary { qts } => {
                    data.updates_state.qts = qts;
                }
                UpdateState::Channel { id, pts } => {
                    data.updates_state.channels.retain(|c| c.id != id);
                    data.updates_state.channels.push(ChannelState { id, pts });
                }
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn session_persists_only_auth_key_with_0600_and_zero_messages() {
        let session = AuthKeySession::new();
        session.set_home_dc_id(2).await.unwrap();
        let mut dc2 = session.dc_option(2).unwrap().unwrap();
        dc2.auth_key = Some([0x42u8; 256]);
        session.set_dc_option(&dc2).await.unwrap();
        session
            .cache_peer(PeerInfo::User {
                id: 999,
                auth: None,
                bot: Some(false),
                is_self: Some(false),
            })
            .await
            .unwrap();

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tg.session");
        session.save_to_file_0600(&path).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        // Verify disk artifact contains strictly auth key / DC metadata, zero peers/messages.
        let encoded = std::fs::read_to_string(&path).unwrap();
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(encoded.trim())
            .unwrap();
        let text = String::from_utf8(decoded).unwrap();
        assert!(!text.contains("peer_infos"));
        assert!(!text.contains("messages"));
        assert!(!text.contains("999"));

        let restored = AuthKeySession::load_from_file(&path).unwrap();
        assert!(restored.has_auth_key());
        assert_eq!(restored.home_dc_id().unwrap(), 2);
        assert_eq!(
            restored.dc_option(2).unwrap().unwrap().auth_key,
            Some([0x42u8; 256])
        );
        assert!(
            restored
                .peer(PeerId::user_unchecked(999))
                .await
                .unwrap()
                .is_none()
        );
    }
}
