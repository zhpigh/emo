//! Official X (Twitter) Direct Message adapter.
//!
//! This adapter talks only to the documented `api.x.com` v2 DM endpoints
//! with an OAuth 2.0 Authorization Code + PKCE user-context token. It never
//! automates the X client, never scrapes, never uses a private protocol, and
//! never relays traffic through a cloud service.
//!
//! What is enabled today:
//!
//! - Bounded polling of `GET /2/dm_events`.
//! - One-to-one and existing-conversation sends through the two documented
//!   `POST .../messages` endpoints, each behind an explicit human
//!   confirmation.
//! - Bounded in-memory dedupe, rate-limit handling, and metadata-only
//!   reconciliation of an ambiguous send.
//! - A bounded, content-free polling cursor that alternates newest and backlog
//!   pages and retains its durable checkpoint while events remain queued.
//!
//! What is deliberately disabled:
//!
//! - Group conversation creation (`POST /2/dm_conversations`) stays off.
//! - Attachments and media download stay off until their upload and
//!   download semantics are verified.
//! - X Activity API (XAA) streaming and webhooks stay off. Their
//!   availability, tier, and pricing are not verified, and webhook delivery
//!   would require a public callback that emo's no-cloud-relay constraint
//!   forbids.
//!
//! Readiness is reported honestly. An adapter that is implemented but not
//! live-verified says so, and the owner-attested `live_verified` marker must
//! only be set after the acceptance steps in
//! `docs/subsystems/emo-channel-x.md` have been completed. The owner-attested
//! `missing_entitlement` marker is a local fail-closed gate: it disables reads
//! and sends and is not a live entitlement, billing, account-activity, XAA, or
//! delivery check.

pub mod channel;
pub mod config;
mod cursor;
pub mod model;
pub mod oauth;
pub mod transport;

use std::path::PathBuf;
use std::sync::Arc;

use emo_core::{Channel, EmoError};

pub use channel::{AmbiguousSend, XChannel};
pub use config::XConfig;
pub use model::SendTarget;
pub use transport::{EventQuery, HttpTransport, XTransport};

/// Build the X channel when the owner has configured it.
///
/// This function performs no network I/O. The daemon starts the bounded
/// polling loop through [`Channel::connect`] only after it owns the
/// exclusive per-home lock.
pub fn from_env(cursor_path: PathBuf) -> Result<Option<Arc<dyn Channel>>, EmoError> {
    let Some(config) = XConfig::from_env()? else {
        return Ok(None);
    };
    let transport = Arc::new(HttpTransport::new(config.clone())?);
    Ok(Some(XChannel::new_with_cursor_path(
        config,
        transport,
        Some(cursor_path),
    )?))
}

#[cfg(test)]
mod tests;
