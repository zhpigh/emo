use std::collections::HashMap;

use emo_proto::{ApprovalMetadata, ApprovalState, ApprovalView};
use zeroize::Zeroizing;

use crate::CoreError;
use crate::security::{canonical_target, constant_time_eq, generate_hex_token, sha256_hex};

pub const DEFAULT_APPROVAL_TTL_MS: u64 = 5 * 60 * 1000;
pub const MAX_APPROVAL_TTL_MS: u64 = 30 * 60 * 1000;
const MAX_STORED_APPROVALS: usize = 2048;

struct StoredApproval {
    meta: ApprovalMetadata,
    /// Present ONLY while `meta.state == ApprovalState::Pending`.
    /// Immediately taken/wiped on approve, reject, or expiry.
    body: Option<Zeroizing<String>>,
}

pub struct ConsumedApproval {
    pub meta: ApprovalMetadata,
    pub body: Zeroizing<String>,
}

#[derive(Default)]
pub struct ApprovalEngine {
    records: HashMap<String, StoredApproval>,
    order: Vec<String>,
}

impl ApprovalEngine {
    pub fn new() -> Self {
        Self::default()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn prepare(
        &mut self,
        channel: &str,
        target: &str,
        text: String,
        reply_to: Option<String>,
        session_id: Option<String>,
        requested_by: &str,
        ttl_ms: Option<u64>,
        now_ms: i64,
    ) -> Result<ApprovalMetadata, CoreError> {
        let channel = canonical_target(channel)?;
        let target = canonical_target(target)?;
        if text.is_empty() {
            return Err(CoreError::InvalidInput(
                "outbound text must not be empty".into(),
            ));
        }
        let ttl = ttl_ms
            .unwrap_or(DEFAULT_APPROVAL_TTL_MS)
            .clamp(1_000, MAX_APPROVAL_TTL_MS) as i64;
        let approval_id = format!("apr_{}", generate_hex_token(16));
        let body_sha256 = sha256_hex(text.as_bytes());
        let body_bytes = text.len();

        let meta = ApprovalMetadata {
            approval_id: approval_id.clone(),
            channel,
            target,
            body_sha256,
            body_bytes,
            reply_to,
            session_id,
            plugin_action: None,
            requested_by: requested_by.to_string(),
            state: ApprovalState::Pending,
            created_at_ms: now_ms,
            expires_at_ms: now_ms.saturating_add(ttl),
            decided_at_ms: None,
            decided_by: None,
            sent_message_id: None,
        };

        self.records.insert(
            approval_id.clone(),
            StoredApproval {
                meta: meta.clone(),
                body: Some(Zeroizing::new(text)),
            },
        );
        self.order.push(approval_id);
        self.evict_old();
        Ok(meta)
    }

    /// Stages a single-use approval for a privileged plugin extension action
    /// (`requires_approval == true`). The serialized JSON params stay strictly
    /// in RAM (`Zeroizing<String>`), bound by SHA-256 + TTL + channel + action name.
    #[allow(clippy::too_many_arguments)]
    pub fn prepare_plugin_action(
        &mut self,
        channel: &str,
        target: &str,
        plugin_action: &str,
        params_json: String,
        session_id: Option<String>,
        requested_by: &str,
        ttl_ms: Option<u64>,
        now_ms: i64,
    ) -> Result<ApprovalMetadata, CoreError> {
        let channel = canonical_target(channel)?;
        let target = canonical_target(target)?;
        emo_proto::validate_action_name("plugin_action", plugin_action)
            .map_err(|e| CoreError::InvalidInput(e.to_string()))?;
        let canonical_params = if params_json.trim().is_empty() {
            "{}".to_string()
        } else {
            params_json
        };
        let ttl = ttl_ms
            .unwrap_or(DEFAULT_APPROVAL_TTL_MS)
            .clamp(1_000, MAX_APPROVAL_TTL_MS) as i64;
        let approval_id = format!("apr_{}", generate_hex_token(16));
        let body_sha256 = sha256_hex(canonical_params.as_bytes());
        let body_bytes = canonical_params.len();

        let meta = ApprovalMetadata {
            approval_id: approval_id.clone(),
            channel,
            target,
            body_sha256,
            body_bytes,
            reply_to: None,
            session_id,
            plugin_action: Some(plugin_action.to_string()),
            requested_by: requested_by.to_string(),
            state: ApprovalState::Pending,
            created_at_ms: now_ms,
            expires_at_ms: now_ms.saturating_add(ttl),
            decided_at_ms: None,
            decided_by: None,
            sent_message_id: None,
        };

        self.records.insert(
            approval_id.clone(),
            StoredApproval {
                meta: meta.clone(),
                body: Some(Zeroizing::new(canonical_params)),
            },
        );
        self.order.push(approval_id);
        self.evict_old();
        Ok(meta)
    }

    /// Atomically consumes a single-use approval bound to channel + canonical target
    /// + body SHA-256 + TTL. Any replay fails closed with `CoreError::ApprovalReplayed`.
    pub fn consume_for_send(
        &mut self,
        approval_id: &str,
        decided_by: &str,
        expected_body_sha256: Option<&str>,
        now_ms: i64,
    ) -> Result<ConsumedApproval, CoreError> {
        let record = self
            .records
            .get_mut(approval_id)
            .ok_or(CoreError::ApprovalNotFound)?;

        match record.meta.state {
            ApprovalState::Approved => return Err(CoreError::ApprovalReplayed),
            ApprovalState::Rejected => return Err(CoreError::ApprovalRejected),
            ApprovalState::Expired => return Err(CoreError::ApprovalExpired),
            ApprovalState::Pending => {}
        }

        if now_ms > record.meta.expires_at_ms {
            record.meta.state = ApprovalState::Expired;
            record.body = None;
            return Err(CoreError::ApprovalExpired);
        }

        if let Some(expected) = expected_body_sha256
            && !constant_time_eq(expected, &record.meta.body_sha256)
        {
            return Err(CoreError::ApprovalBindingMismatch);
        }

        let body = record.body.take().ok_or(CoreError::ApprovalReplayed)?;
        let actual_sha = sha256_hex(body.as_bytes());
        if !constant_time_eq(&actual_sha, &record.meta.body_sha256) {
            return Err(CoreError::ApprovalBindingMismatch);
        }

        record.meta.state = ApprovalState::Approved;
        record.meta.decided_at_ms = Some(now_ms);
        record.meta.decided_by = Some(decided_by.to_string());

        Ok(ConsumedApproval {
            meta: record.meta.clone(),
            body,
        })
    }

    pub fn reject(
        &mut self,
        approval_id: &str,
        decided_by: &str,
        now_ms: i64,
    ) -> Result<ApprovalMetadata, CoreError> {
        let record = self
            .records
            .get_mut(approval_id)
            .ok_or(CoreError::ApprovalNotFound)?;

        match record.meta.state {
            ApprovalState::Approved => return Err(CoreError::ApprovalReplayed),
            ApprovalState::Rejected => return Err(CoreError::ApprovalRejected),
            ApprovalState::Expired => return Err(CoreError::ApprovalExpired),
            ApprovalState::Pending => {}
        }

        record.meta.state = ApprovalState::Rejected;
        record.meta.decided_at_ms = Some(now_ms);
        record.meta.decided_by = Some(decided_by.to_string());
        record.body = None;
        Ok(record.meta.clone())
    }

    pub fn record_sent_ref(
        &mut self,
        approval_id: &str,
        message_id: String,
    ) -> Option<ApprovalMetadata> {
        let record = self.records.get_mut(approval_id)?;
        record.meta.sent_message_id = Some(message_id);
        Some(record.meta.clone())
    }

    pub fn get_metadata(&mut self, approval_id: &str, now_ms: i64) -> Option<ApprovalMetadata> {
        self.expire_stale(now_ms);
        self.records.get(approval_id).map(|r| r.meta.clone())
    }

    pub fn list(
        &mut self,
        pending_only: bool,
        include_preview_for_human: bool,
        now_ms: i64,
    ) -> Vec<ApprovalView> {
        self.expire_stale(now_ms);
        self.order
            .iter()
            .rev()
            .filter_map(|id| self.records.get(id))
            .filter(|rec| !pending_only || rec.meta.state == ApprovalState::Pending)
            .map(|rec| ApprovalView {
                meta: rec.meta.clone(),
                preview: if include_preview_for_human {
                    rec.body.as_ref().map(|b| b.to_string())
                } else {
                    None
                },
            })
            .collect()
    }

    fn expire_stale(&mut self, now_ms: i64) {
        for rec in self.records.values_mut() {
            if rec.meta.state == ApprovalState::Pending && now_ms > rec.meta.expires_at_ms {
                rec.meta.state = ApprovalState::Expired;
                rec.body = None;
            }
        }
    }

    fn evict_old(&mut self) {
        while self.order.len() > MAX_STORED_APPROVALS {
            let old = self.order.remove(0);
            self.records.remove(&old);
        }
    }
}
