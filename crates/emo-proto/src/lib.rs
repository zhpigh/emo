//! Pure wire and domain protocol types for emo v2.
//!
//! This crate intentionally depends only on `serde`, `serde_json`, and
//! `thiserror`. Metadata types never carry message bodies.

pub mod app_icon;
pub mod approval;
pub mod avatar;
pub mod collab;
pub mod dispatch;
pub mod envelope;
pub mod ipc;
pub mod plugin;
pub mod responder;

pub use app_icon::{
    enclosing_app_bundle, extract_app_icon_data_uri, find_installed_app_bundle,
    resolve_host_apps_icon,
};
pub use approval::{ApprovalMetadata, ApprovalState, ApprovalView};
pub use avatar::{
    MAX_AVATAR_DATA_URI_BYTES, detect_raster_image_mime, encode_avatar_data_uri,
    sanitize_avatar_data_uri,
};
pub use collab::{
    Actor, ActorKind, Handoff, RosterEntry, RosterSource, Session, SessionState, Visibility,
};
pub use dispatch::{
    ClaimedStep, Goal, GoalBudget, GoalState, GoalStep, GoalStepSpec, GoalView, ReceiptStatus,
    RegisteredActor, StepReceipt, StepState,
};
pub use envelope::{
    ChannelStatus, ConversationSummary, DeliveryStatus, Direction, Envelope, MAX_FRAME_BYTES,
    MAX_IDENTIFIER_BYTES, MessageKind, MessageView, PROTOCOL_VERSION,
};
pub use ipc::{IpcCommand, IpcRequest, IpcResponse};
pub use plugin::{
    AuthChallengeKind, AuthFieldSpec, HostToPlugin, PluginActionSpec, PluginContact,
    PluginContactKind, PluginConversation, PluginConversationKind, PluginInfo, PluginManifest,
    PluginSecretStatus, PluginToHost, validate_action_name,
};
pub use responder::{
    CircuitBreakerStatus, DEFAULT_MAX_AI_TO_AI_HOPS, DEFAULT_MAX_AUTO_TURNS_PER_MIN,
    EffectiveResponder, MAX_AUTO_TURNS_PER_MIN, ResponderEvent, ResponderEventKind,
    ResponderPolicy, ResponderRule, ResponderScope,
};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProtoError {
    #[error("invalid identifier for {field}: {reason}")]
    InvalidIdentifier {
        field: &'static str,
        reason: &'static str,
    },
    #[error("unsupported protocol version: expected {expected}, got {got}")]
    UnsupportedProtocolVersion { expected: u32, got: u32 },
    #[error("invalid manifest: {0}")]
    InvalidManifest(String),
}

impl ProtoError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidIdentifier { .. } => "invalid_identifier",
            Self::UnsupportedProtocolVersion { .. } => "unsupported_protocol_version",
            Self::InvalidManifest(_) => "invalid_manifest",
        }
    }
}

pub fn validate_identifier(field: &'static str, value: &str) -> Result<(), ProtoError> {
    if value.is_empty() {
        return Err(ProtoError::InvalidIdentifier {
            field,
            reason: "must not be empty",
        });
    }
    if value.len() > MAX_IDENTIFIER_BYTES {
        return Err(ProtoError::InvalidIdentifier {
            field,
            reason: "exceeds max byte length",
        });
    }
    if value.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(ProtoError::InvalidIdentifier {
            field,
            reason: "contains control characters",
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_manifest() -> PluginManifest {
        PluginManifest {
            manifest_version: 1,
            id: "loopback".into(),
            channel_id: "loopback".into(),
            display_name: "Loopback".into(),
            version: "0.2.0".into(),
            protocol_version: 1,
            entrypoint: "bin/emo-plugin-loopback".into(),
            capabilities: vec!["receive_text".into(), "send_text".into()],
            required_env: vec!["EMO_TEST_SECRET".into()],
            optional_env: vec![],
            actions: vec![],
            host_apps: vec![],
        }
    }

    #[test]
    fn manifest_validation_enforces_fail_closed_rules() {
        assert!(sample_manifest().validate().is_ok());

        let mut bad_proto = sample_manifest();
        bad_proto.protocol_version = 2;
        assert!(bad_proto.validate().is_err());

        let mut bad_path = sample_manifest();
        bad_path.entrypoint = "../escape".into();
        assert!(bad_path.validate().is_err());

        let mut bad_env = sample_manifest();
        bad_env.required_env = vec!["lowercase_var".into()];
        assert!(bad_env.validate().is_err());

        let mut no_recv = sample_manifest();
        no_recv.capabilities = vec!["send_text".into()];
        assert!(no_recv.validate().is_err());

        let mut good_apps = sample_manifest();
        good_apps.host_apps = vec!["/System/Applications/Mail.app".into(), "Mail.app".into()];
        assert!(good_apps.validate().is_ok());

        let mut bad_app_traversal = sample_manifest();
        bad_app_traversal.host_apps = vec!["../Evil.app".into()];
        assert!(bad_app_traversal.validate().is_err());

        let mut too_many_apps = sample_manifest();
        too_many_apps.host_apps = (0..17).map(|i| format!("App{i}.app")).collect();
        assert!(too_many_apps.validate().is_err());
    }

    #[test]
    fn manifest_action_name_allows_dots_and_rejects_malformed_names() {
        for valid in [
            "chat.mark_read",
            "moments.browse",
            "doc.read",
            "ping_ext",
            "v1.group-info.get_2",
        ] {
            let mut m = sample_manifest();
            m.actions = vec![PluginActionSpec {
                name: valid.into(),
                description: "valid action".into(),
                input_schema: serde_json::json!({}),
                requires_approval: false,
            }];
            assert!(
                m.validate().is_ok(),
                "expected dotted action name `{valid}` to validate"
            );
        }

        for invalid in [
            "",
            ".leading_dot",
            "trailing_dot.",
            "double..dot",
            "a...b",
            "Upper.Case",
            "has space",
            "ctrl\x07char",
            "-leading-dash",
        ] {
            let mut m = sample_manifest();
            m.actions = vec![PluginActionSpec {
                name: invalid.into(),
                description: "invalid action".into(),
                input_schema: serde_json::json!({}),
                requires_approval: false,
            }];
            assert!(
                m.validate().is_err(),
                "expected invalid action name `{invalid:?}` to be rejected"
            );
        }
    }

    #[test]
    fn plugin_v1_frames_roundtrip_as_single_line_ndjson() {
        let host_frames = [
            HostToPlugin::Hello {
                protocol_version: 1,
                host_version: "0.2.0".into(),
            },
            HostToPlugin::Connect {
                channel_id: "loopback".into(),
                config: serde_json::json!({}),
            },
            HostToPlugin::Send {
                request_id: "r1".into(),
                conversation_id: "c1".into(),
                text: "hi".into(),
                reply_to: None,
            },
            HostToPlugin::Status {
                request_id: "r2".into(),
            },
            HostToPlugin::Shutdown { reason: None },
        ];
        for frame in host_frames {
            let s = serde_json::to_string(&frame).unwrap();
            assert!(!s.contains('\n'));
            let back: HostToPlugin = serde_json::from_str(&s).unwrap();
            assert_eq!(back, frame);
        }
    }
}
