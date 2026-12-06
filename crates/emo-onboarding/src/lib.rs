//! Single source of truth for implemented channels and side-effect-free local
//! onboarding diagnostics.
//!
//! The registry describes implementation capability, not live authorization.
//! Offline checks never open a channel, start a process, or inspect credential
//! values. Secret fields are presence-only; their values are never requested.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::Path;

use emo_core::config::{
    DINGTALK_ENDPOINT, FEISHU_ENDPOINT, OfficialEndpoint, QQ_API_ENDPOINT, QQ_TOKEN_ENDPOINT,
    WECOM_ENDPOINT,
};
use serde::Serialize;

pub const DOCTOR_SCHEMA_VERSION: u32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    Pass,
    Warn,
    Fail,
    Skipped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfiguredState {
    Configured,
    NotConfigured,
    Invalid,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Capabilities {
    pub receive: bool,
    pub send_text: bool,
    pub send_file: bool,
    pub download: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldValidation {
    NonEmpty,
    Endpoint(usize),
    WeChatOptIn,
    VersionPrefix,
    PollMillis,
    Boolean,
    GoogleChatSpaces,
    GoogleChatPollMillis,
    MatrixHomeserver,
    MatrixRooms,
    MatrixSendRooms,
    MastodonBaseUrl,
    MastodonAllowedAccounts,
    MastodonPollMillis,
    MastodonVisibility,
    MessengerPageId,
    MessengerPsids,
    MessengerSendAuthorization,
    ViberSenderName,
    ViberReceivers,
    InstagramPageId,
    InstagramRecipients,
    InstagramSendAuthorization,
    InstagramInboundEnabled,
    InstagramIngressConfigured,
    InstagramInboundAccounts,
    InstagramQueueCapacity,
    InstagramDedupCapacity,
    InstagramDedupTtl,
    InstagramMaxBodyBytes,
    InstagramTimestampSkew,
    InstagramAttachmentSendAuthorization,
    InstagramAttachmentReceiveAuthorization,
    InstagramMaxAttachmentBytes,
}

#[derive(Debug, Clone, Copy)]
pub struct ConfigField {
    pub name: &'static str,
    pub required: bool,
    pub secret: bool,
    pub validation: Option<FieldValidation>,
}

#[derive(Debug, Clone, Copy)]
pub struct EndpointProfile {
    pub id: &'static str,
    pub official_endpoint: &'static str,
    pub override_var: Option<&'static str>,
    pub policy: Option<OfficialEndpoint>,
}

#[derive(Debug, Clone, Copy)]
pub struct ReasonMetadata {
    pub code: &'static str,
    pub remediation: &'static str,
    pub summary: &'static str,
}

#[derive(Debug, Clone, Copy)]
pub struct ChannelDescriptor {
    pub id: &'static str,
    pub display_name: &'static str,
    pub official_api: bool,
    pub capabilities: Capabilities,
    pub fields: &'static [ConfigField],
    /// Pairs of required credential field names; the second may also be a token.
    pub credential_pairs: &'static [(&'static str, &'static str)],
    pub endpoints: &'static [EndpointProfile],
    pub authorizations: &'static [&'static str],
    pub default_mode: &'static str,
    pub target_format: &'static str,
    pub docs_path: &'static str,
    pub reasons: &'static [ReasonMetadata],
}

const REASON_METADATA: &[ReasonMetadata] = &[
    ReasonMetadata {
        code: "unknown_channel",
        remediation: "select_implemented_channel",
        summary: "The requested channel is not in the implemented registry.",
    },
    ReasonMetadata {
        code: "partial_credential_pair",
        remediation: "set_complete_credential_pair",
        summary: "A credential pair is only partially present.",
    },
    ReasonMetadata {
        code: "missing_field",
        remediation: "set_required_field",
        summary: "A required non-secret configuration field is absent or empty.",
    },
    ReasonMetadata {
        code: "invalid_endpoint",
        remediation: "use_official_endpoint_profile",
        summary: "An endpoint override does not satisfy its profile policy.",
    },
    ReasonMetadata {
        code: "invalid_value",
        remediation: "correct_config_field",
        summary: "A non-secret configuration field has an invalid value.",
    },
    ReasonMetadata {
        code: "app_not_found",
        remediation: "install_supported_app",
        summary: "The configured desktop application path does not exist.",
    },
    ReasonMetadata {
        code: "store_missing",
        remediation: "start_daemon_once",
        summary: "The local task-fact store has not been initialized.",
    },
    ReasonMetadata {
        code: "schema_unreadable",
        remediation: "inspect_local_store",
        summary: "The local task-fact schema could not be inspected read-only.",
    },
    ReasonMetadata {
        code: "store_wal_pending",
        remediation: "checkpoint_store_before_offline_audit",
        summary: "An uncheckpointed WAL prevents a side-effect-free schema audit.",
    },
    ReasonMetadata {
        code: "message_persistence_forbidden",
        remediation: "remove_message_content_storage",
        summary: "A user table contains a forbidden message-content column.",
    },
    ReasonMetadata {
        code: "schema_mismatch",
        remediation: "restore_task_fact_schema",
        summary: "The database schema differs from the references-only table and column allowlist.",
    },
    ReasonMetadata {
        code: "permission_too_open",
        remediation: "restrict_local_permissions",
        summary: "A local privacy-sensitive path is accessible by other users.",
    },
    ReasonMetadata {
        code: "authorization_not_checked",
        remediation: "run_explicit_read_only_probe",
        summary: "Offline diagnostics cannot prove platform authorization.",
    },
];

fn reason(code: &'static str) -> ReasonMetadata {
    REASON_METADATA
        .iter()
        .find(|item| item.code == code)
        .copied()
        .unwrap_or(REASON_METADATA[0])
}

const FEISHU_FIELDS: &[ConfigField] = &[
    ConfigField {
        name: "EMO_FEISHU_APP_ID",
        required: true,
        secret: false,
        validation: Some(FieldValidation::NonEmpty),
    },
    ConfigField {
        name: "EMO_FEISHU_APP_SECRET",
        required: true,
        secret: true,
        validation: None,
    },
    ConfigField {
        name: "EMO_FEISHU_BOT_OPEN_ID",
        required: false,
        secret: false,
        validation: Some(FieldValidation::NonEmpty),
    },
    ConfigField {
        name: "EMO_FEISHU_DOMAIN",
        required: false,
        secret: false,
        validation: Some(FieldValidation::Endpoint(0)),
    },
];

const DINGTALK_FIELDS: &[ConfigField] = &[
    ConfigField {
        name: "EMO_DINGTALK_CLIENT_ID",
        required: true,
        secret: false,
        validation: Some(FieldValidation::NonEmpty),
    },
    ConfigField {
        name: "EMO_DINGTALK_CLIENT_SECRET",
        required: true,
        secret: true,
        validation: None,
    },
    ConfigField {
        name: "EMO_DINGTALK_ROBOT_CODE",
        required: false,
        secret: false,
        validation: Some(FieldValidation::NonEmpty),
    },
    ConfigField {
        name: "EMO_DINGTALK_API_BASE",
        required: false,
        secret: false,
        validation: Some(FieldValidation::Endpoint(0)),
    },
];

const QQ_FIELDS: &[ConfigField] = &[
    ConfigField {
        name: "EMO_QQ_APP_ID",
        required: true,
        secret: false,
        validation: Some(FieldValidation::NonEmpty),
    },
    ConfigField {
        name: "EMO_QQ_CLIENT_SECRET",
        required: true,
        secret: true,
        validation: None,
    },
    ConfigField {
        name: "EMO_QQ_API_BASE",
        required: false,
        secret: false,
        validation: Some(FieldValidation::Endpoint(0)),
    },
    ConfigField {
        name: "EMO_QQ_TOKEN_URL",
        required: false,
        secret: false,
        validation: Some(FieldValidation::Endpoint(1)),
    },
];

const WECOM_FIELDS: &[ConfigField] = &[
    ConfigField {
        name: "EMO_WECOM_BOT_ID",
        required: true,
        secret: false,
        validation: Some(FieldValidation::NonEmpty),
    },
    ConfigField {
        name: "EMO_WECOM_BOT_SECRET",
        required: true,
        secret: true,
        validation: None,
    },
    ConfigField {
        name: "EMO_WECOM_WS_URL",
        required: false,
        secret: false,
        validation: Some(FieldValidation::Endpoint(0)),
    },
];

const WECHAT_FIELDS: &[ConfigField] = &[
    ConfigField {
        name: "EMO_WECHAT_DESKTOP",
        required: true,
        secret: false,
        validation: Some(FieldValidation::WeChatOptIn),
    },
    ConfigField {
        name: "EMO_WECHAT_DESKTOP_APP_PATH",
        required: false,
        secret: false,
        validation: Some(FieldValidation::NonEmpty),
    },
    ConfigField {
        name: "EMO_WECHAT_DESKTOP_ALLOWED_TARGETS",
        required: false,
        secret: false,
        validation: None,
    },
    ConfigField {
        name: "EMO_WECHAT_DESKTOP_SUPPORTED_VERSION_PREFIX",
        required: false,
        secret: false,
        validation: Some(FieldValidation::VersionPrefix),
    },
    ConfigField {
        name: "EMO_WECHAT_DESKTOP_POLL_MS",
        required: false,
        secret: false,
        validation: Some(FieldValidation::PollMillis),
    },
];

const DISCORD_FIELDS: &[ConfigField] = &[
    ConfigField {
        name: "EMO_DISCORD_BOT_TOKEN",
        required: true,
        secret: true,
        validation: None,
    },
    ConfigField {
        name: "EMO_DISCORD_MESSAGE_CONTENT",
        required: false,
        secret: false,
        validation: Some(FieldValidation::Boolean),
    },
];

const TELEGRAM_FIELDS: &[ConfigField] = &[ConfigField {
    name: "EMO_TELEGRAM_BOT_TOKEN",
    required: true,
    secret: true,
    validation: None,
}];

const GOOGLECHAT_FIELDS: &[ConfigField] = &[
    ConfigField {
        name: "EMO_GOOGLE_CHAT_SERVICE_ACCOUNT_FILE",
        required: true,
        secret: false,
        validation: Some(FieldValidation::NonEmpty),
    },
    ConfigField {
        name: "EMO_GOOGLE_CHAT_SPACES",
        required: false,
        secret: false,
        validation: Some(FieldValidation::GoogleChatSpaces),
    },
    ConfigField {
        name: "EMO_GOOGLE_CHAT_POLL_INTERVAL_MS",
        required: false,
        secret: false,
        validation: Some(FieldValidation::GoogleChatPollMillis),
    },
];

const MATRIX_FIELDS: &[ConfigField] = &[
    ConfigField {
        name: emo_channel_matrix::ENV_ACCESS_TOKEN,
        required: true,
        secret: true,
        validation: None,
    },
    ConfigField {
        name: emo_channel_matrix::ENV_HOMESERVER,
        required: true,
        secret: false,
        validation: Some(FieldValidation::MatrixHomeserver),
    },
    ConfigField {
        name: emo_channel_matrix::ENV_ROOMS,
        required: true,
        secret: false,
        validation: Some(FieldValidation::MatrixRooms),
    },
    ConfigField {
        name: emo_channel_matrix::ENV_SEND_ENABLED,
        required: false,
        secret: false,
        validation: Some(FieldValidation::Boolean),
    },
    ConfigField {
        name: emo_channel_matrix::ENV_SEND_ROOMS,
        required: false,
        secret: false,
        validation: Some(FieldValidation::MatrixSendRooms),
    },
];

const MASTODON_FIELDS: &[ConfigField] = &[
    ConfigField {
        name: "EMO_MASTODON_BASE_URL",
        required: true,
        secret: false,
        validation: Some(FieldValidation::MastodonBaseUrl),
    },
    ConfigField {
        name: "EMO_MASTODON_ACCESS_TOKEN",
        required: true,
        secret: true,
        validation: None,
    },
    ConfigField {
        name: "EMO_MASTODON_ALLOW_SEND",
        required: false,
        secret: false,
        validation: Some(FieldValidation::Boolean),
    },
    ConfigField {
        name: "EMO_MASTODON_VISIBILITY",
        required: false,
        secret: false,
        validation: Some(FieldValidation::MastodonVisibility),
    },
    ConfigField {
        name: "EMO_MASTODON_ALLOWED_ACCOUNTS",
        required: false,
        secret: false,
        validation: Some(FieldValidation::MastodonAllowedAccounts),
    },
    ConfigField {
        name: "EMO_MASTODON_POLL_INTERVAL_MS",
        required: false,
        secret: false,
        validation: Some(FieldValidation::MastodonPollMillis),
    },
];

const MESSENGER_FIELDS: &[ConfigField] = &[
    ConfigField {
        name: "EMO_MESSENGER_PAGE_ACCESS_TOKEN",
        required: true,
        secret: true,
        validation: None,
    },
    ConfigField {
        name: "EMO_MESSENGER_PAGE_ID",
        required: true,
        secret: false,
        validation: Some(FieldValidation::MessengerPageId),
    },
    ConfigField {
        name: "EMO_MESSENGER_ALLOWED_PSIDS",
        required: true,
        secret: false,
        validation: Some(FieldValidation::MessengerPsids),
    },
    ConfigField {
        name: "EMO_MESSENGER_SEND_AUTHORIZED",
        required: true,
        secret: false,
        validation: Some(FieldValidation::MessengerSendAuthorization),
    },
];

const VIBER_FIELDS: &[ConfigField] = &[
    ConfigField {
        name: "EMO_VIBER_BOT_TOKEN",
        required: true,
        secret: true,
        validation: None,
    },
    ConfigField {
        name: "EMO_VIBER_SENDER_NAME",
        required: true,
        secret: false,
        validation: Some(FieldValidation::ViberSenderName),
    },
    ConfigField {
        name: "EMO_VIBER_ALLOWED_RECEIVERS",
        required: true,
        secret: false,
        validation: Some(FieldValidation::ViberReceivers),
    },
];

const SLACK_FIELDS: &[ConfigField] = &[
    ConfigField {
        name: "EMO_SLACK_APP_TOKEN",
        required: true,
        secret: true,
        validation: None,
    },
    ConfigField {
        name: "EMO_SLACK_BOT_TOKEN",
        required: true,
        secret: true,
        validation: None,
    },
];

const INSTAGRAM_FIELDS: &[ConfigField] = &[
    ConfigField {
        name: emo_channel_instagram::ENV_PAGE_ID,
        required: false,
        secret: false,
        validation: Some(FieldValidation::InstagramPageId),
    },
    ConfigField {
        name: emo_channel_instagram::ENV_ACCESS_TOKEN,
        required: false,
        secret: true,
        validation: None,
    },
    ConfigField {
        name: emo_channel_instagram::ENV_ALLOWED_RECIPIENTS,
        required: false,
        secret: false,
        validation: Some(FieldValidation::InstagramRecipients),
    },
    ConfigField {
        name: emo_channel_instagram::ENV_SEND_AUTHORIZED,
        required: false,
        secret: false,
        validation: Some(FieldValidation::InstagramSendAuthorization),
    },
    ConfigField {
        name: emo_channel_instagram::ENV_INBOUND_ENABLED,
        required: false,
        secret: false,
        validation: Some(FieldValidation::InstagramInboundEnabled),
    },
    ConfigField {
        name: emo_channel_instagram::ENV_INGRESS_CONFIGURED,
        required: false,
        secret: false,
        validation: Some(FieldValidation::InstagramIngressConfigured),
    },
    ConfigField {
        name: emo_channel_instagram::ENV_APP_SECRET,
        required: false,
        secret: true,
        validation: None,
    },
    ConfigField {
        name: emo_channel_instagram::ENV_VERIFY_TOKEN,
        required: false,
        secret: true,
        validation: None,
    },
    ConfigField {
        name: emo_channel_instagram::ENV_INBOUND_ACCOUNT_IDS,
        required: false,
        secret: false,
        validation: Some(FieldValidation::InstagramInboundAccounts),
    },
    ConfigField {
        name: emo_channel_instagram::ENV_QUEUE_CAPACITY,
        required: false,
        secret: false,
        validation: Some(FieldValidation::InstagramQueueCapacity),
    },
    ConfigField {
        name: emo_channel_instagram::ENV_DEDUP_CAPACITY,
        required: false,
        secret: false,
        validation: Some(FieldValidation::InstagramDedupCapacity),
    },
    ConfigField {
        name: emo_channel_instagram::ENV_DEDUP_TTL_SECONDS,
        required: false,
        secret: false,
        validation: Some(FieldValidation::InstagramDedupTtl),
    },
    ConfigField {
        name: emo_channel_instagram::ENV_MAX_BODY_BYTES,
        required: false,
        secret: false,
        validation: Some(FieldValidation::InstagramMaxBodyBytes),
    },
    ConfigField {
        name: emo_channel_instagram::ENV_MAX_TIMESTAMP_SKEW_SECONDS,
        required: false,
        secret: false,
        validation: Some(FieldValidation::InstagramTimestampSkew),
    },
    ConfigField {
        name: emo_channel_instagram::ENV_ATTACHMENT_SEND_AUTHORIZED,
        required: false,
        secret: false,
        validation: Some(FieldValidation::InstagramAttachmentSendAuthorization),
    },
    ConfigField {
        name: emo_channel_instagram::ENV_ATTACHMENT_RECEIVE_AUTHORIZED,
        required: false,
        secret: false,
        validation: Some(FieldValidation::InstagramAttachmentReceiveAuthorization),
    },
    ConfigField {
        name: emo_channel_instagram::ENV_MAX_ATTACHMENT_BYTES,
        required: false,
        secret: false,
        validation: Some(FieldValidation::InstagramMaxAttachmentBytes),
    },
];

const FEISHU_ENDPOINTS: &[EndpointProfile] = &[EndpointProfile {
    id: "feishu",
    official_endpoint: FEISHU_ENDPOINT.default,
    override_var: Some("EMO_FEISHU_DOMAIN"),
    policy: Some(FEISHU_ENDPOINT),
}];

const DINGTALK_ENDPOINTS: &[EndpointProfile] = &[EndpointProfile {
    id: "dingtalk",
    official_endpoint: DINGTALK_ENDPOINT.default,
    override_var: Some("EMO_DINGTALK_API_BASE"),
    policy: Some(DINGTALK_ENDPOINT),
}];

const QQ_ENDPOINTS: &[EndpointProfile] = &[
    EndpointProfile {
        id: "qq-api",
        official_endpoint: QQ_API_ENDPOINT.default,
        override_var: Some("EMO_QQ_API_BASE"),
        policy: Some(QQ_API_ENDPOINT),
    },
    EndpointProfile {
        id: "qq-token",
        official_endpoint: QQ_TOKEN_ENDPOINT.default,
        override_var: Some("EMO_QQ_TOKEN_URL"),
        policy: Some(QQ_TOKEN_ENDPOINT),
    },
];

const DISCORD_ENDPOINTS: &[EndpointProfile] = &[
    EndpointProfile {
        id: "discord-gateway",
        official_endpoint: "wss://gateway.discord.gg",
        override_var: None,
        policy: None,
    },
    EndpointProfile {
        id: "discord-rest",
        official_endpoint: "https://discord.com/api/v10",
        override_var: None,
        policy: None,
    },
];

const WECOM_ENDPOINTS: &[EndpointProfile] = &[EndpointProfile {
    id: "wecom-intelligent-bot",
    official_endpoint: WECOM_ENDPOINT.default,
    override_var: Some("EMO_WECOM_WS_URL"),
    policy: Some(WECOM_ENDPOINT),
}];

const TELEGRAM_ENDPOINTS: &[EndpointProfile] = &[EndpointProfile {
    id: "telegram-bot-api",
    official_endpoint: "https://api.telegram.org",
    override_var: None,
    policy: None,
}];

const GOOGLECHAT_ENDPOINTS: &[EndpointProfile] = &[
    EndpointProfile {
        id: "google-chat-rest",
        official_endpoint: "https://chat.googleapis.com",
        override_var: None,
        policy: None,
    },
    EndpointProfile {
        id: "google-oauth",
        official_endpoint: "https://oauth2.googleapis.com/token",
        override_var: None,
        policy: None,
    },
];

const MATRIX_ENDPOINTS: &[EndpointProfile] = &[EndpointProfile {
    id: "matrix-client-server",
    official_endpoint: "https://<validated-homeserver>",
    override_var: Some(emo_channel_matrix::ENV_HOMESERVER),
    policy: None,
}];

const MASTODON_ENDPOINTS: &[EndpointProfile] = &[EndpointProfile {
    id: "mastodon-instance",
    official_endpoint: "https://mastodon.example",
    override_var: Some("EMO_MASTODON_BASE_URL"),
    policy: None,
}];

const MESSENGER_ENDPOINTS: &[EndpointProfile] = &[EndpointProfile {
    id: "messenger-graph",
    official_endpoint: "https://graph.facebook.com/v27.0",
    override_var: None,
    policy: None,
}];

const VIBER_ENDPOINTS: &[EndpointProfile] = &[EndpointProfile {
    id: "viber-bot-api",
    official_endpoint: "https://chatapi.viber.com/pa",
    override_var: None,
    policy: None,
}];

const VIBER_REASONS: &[ReasonMetadata] = &[
    ReasonMetadata {
        code: "inbound_blocked",
        remediation: "approve_public_webhook_ingress",
        summary: "Viber receive is blocked until an owner-approved public HTTPS webhook path exists.",
    },
    ReasonMetadata {
        code: "authorization_not_checked",
        remediation: "run_explicit_read_only_probe",
        summary: "Offline diagnostics cannot prove platform authorization.",
    },
];

const SLACK_ENDPOINTS: &[EndpointProfile] = &[EndpointProfile {
    id: "slack",
    official_endpoint: "wss://wss-slack.com",
    override_var: None,
    policy: None,
}];

const INSTAGRAM_ENDPOINTS: &[EndpointProfile] = &[EndpointProfile {
    id: "instagram-graph",
    official_endpoint: "https://graph.facebook.com/v27.0",
    override_var: None,
    policy: None,
}];

/// Stable order is part of the CLI and JSON contract. Only channels present on
/// the implementation branch belong here; the planned email adapter does not.
pub const CHANNELS: &[ChannelDescriptor] = &[
    ChannelDescriptor {
        id: "feishu",
        display_name: "飞书",
        official_api: true,
        capabilities: Capabilities {
            receive: true,
            send_text: true,
            send_file: true,
            download: true,
        },
        fields: FEISHU_FIELDS,
        credential_pairs: &[("EMO_FEISHU_APP_ID", "EMO_FEISHU_APP_SECRET")],
        endpoints: FEISHU_ENDPOINTS,
        authorizations: &[
            "im:message.p2p_msg:readonly",
            "im:message.group_at_msg:readonly",
            "im:message:send_as_bot",
            "im:resource",
        ],
        default_mode: "receive_only",
        target_format: "chat:<chat_id>",
        docs_path: "docs/subsystems/emo-channel-feishu.md",
        reasons: REASON_METADATA,
    },
    ChannelDescriptor {
        id: "dingtalk",
        display_name: "钉钉",
        official_api: true,
        capabilities: Capabilities {
            receive: true,
            send_text: true,
            send_file: true,
            download: true,
        },
        fields: DINGTALK_FIELDS,
        credential_pairs: &[("EMO_DINGTALK_CLIENT_ID", "EMO_DINGTALK_CLIENT_SECRET")],
        endpoints: DINGTALK_ENDPOINTS,
        authorizations: &[
            "Stream message receipt",
            "Robot message send",
            "Published app and reachable robot",
        ],
        default_mode: "receive_only",
        target_format: "user:<staff_id> | group:<open_conversation_id>",
        docs_path: "docs/subsystems/emo-channel-dingtalk.md",
        reasons: REASON_METADATA,
    },
    ChannelDescriptor {
        id: "qq",
        display_name: "QQ",
        official_api: true,
        capabilities: Capabilities {
            receive: true,
            send_text: true,
            send_file: true,
            download: true,
        },
        fields: QQ_FIELDS,
        credential_pairs: &[("EMO_QQ_APP_ID", "EMO_QQ_CLIENT_SECRET")],
        endpoints: QQ_ENDPOINTS,
        authorizations: &[
            "GROUP_AND_C2C_EVENT",
            "Group/C2C event permissions",
            "Published sandbox or production robot",
        ],
        default_mode: "receive_only",
        target_format: "user:<user_openid> | group:<group_openid>",
        docs_path: "docs/subsystems/emo-channel-qq.md",
        reasons: REASON_METADATA,
    },
    ChannelDescriptor {
        id: "discord",
        display_name: "Discord",
        official_api: true,
        capabilities: Capabilities {
            receive: true,
            send_text: true,
            send_file: false,
            download: false,
        },
        fields: DISCORD_FIELDS,
        credential_pairs: &[],
        endpoints: DISCORD_ENDPOINTS,
        authorizations: &[
            "Official bot token and approved guild invitations",
            "View Channels and Send Messages permissions",
            "Message Content Intent enabled or withheld-content behavior accepted",
        ],
        default_mode: "receive_only",
        target_format: "channel:<channel_id>",
        docs_path: "docs/subsystems/emo-channel-discord.md",
        reasons: REASON_METADATA,
    },
    ChannelDescriptor {
        id: "wecom",
        display_name: "企业微信",
        official_api: true,
        capabilities: Capabilities {
            receive: true,
            send_text: true,
            send_file: false,
            download: false,
        },
        fields: WECOM_FIELDS,
        credential_pairs: &[("EMO_WECOM_BOT_ID", "EMO_WECOM_BOT_SECRET")],
        endpoints: WECOM_ENDPOINTS,
        authorizations: &[
            "Intelligent Bot long-connection robot id and secret",
            "Bot available to the intended users or groups",
        ],
        default_mode: "receive_only",
        target_format: "user:<userid> | group:<chatid>",
        docs_path: "docs/subsystems/emo-channel-wecom.md",
        reasons: REASON_METADATA,
    },
    ChannelDescriptor {
        id: "wechat",
        display_name: "微信",
        official_api: false,
        capabilities: Capabilities {
            receive: true,
            send_text: true,
            send_file: false,
            download: false,
        },
        fields: WECHAT_FIELDS,
        credential_pairs: &[],
        endpoints: &[],
        authorizations: &[
            "Explicit owner opt-in",
            "Isolated unlocked macOS host",
            "Accessibility permission for the exact emo-daemon",
            "Manual target approval",
            "ToS and account-ban risk acceptance",
        ],
        default_mode: "receive_only",
        target_format: "<approved desktop target id>",
        docs_path: "docs/subsystems/emo-channel-wechat-desktop.md",
        reasons: REASON_METADATA,
    },
    ChannelDescriptor {
        id: "telegram",
        display_name: "Telegram",
        official_api: true,
        capabilities: Capabilities {
            receive: true,
            send_text: true,
            send_file: false,
            download: false,
        },
        fields: TELEGRAM_FIELDS,
        credential_pairs: &[],
        endpoints: TELEGRAM_ENDPOINTS,
        authorizations: &[
            "BotFather bot token",
            "Bot added to the target chat",
            "Privacy mode and command visibility reviewed",
        ],
        default_mode: "receive_only",
        target_format: "chat:<numeric_chat_id>[:topic:<topic_id>]",
        docs_path: "docs/subsystems/emo-channel-telegram.md",
        reasons: REASON_METADATA,
    },
    ChannelDescriptor {
        id: "googlechat",
        display_name: "Google Chat",
        official_api: true,
        capabilities: Capabilities {
            receive: true,
            send_text: true,
            send_file: false,
            download: false,
        },
        fields: GOOGLECHAT_FIELDS,
        credential_pairs: &[],
        endpoints: GOOGLECHAT_ENDPOINTS,
        authorizations: &[
            "Google Workspace Chat app configured for service-account authentication",
            "chat.bot and chat.app.messages.readonly scopes",
            "Space resource names explicitly configured",
        ],
        default_mode: "receive_only",
        target_format: "spaces/{space_id}",
        docs_path: "docs/subsystems/emo-channel-googlechat.md",
        reasons: REASON_METADATA,
    },
    ChannelDescriptor {
        id: "matrix",
        display_name: "Matrix",
        official_api: true,
        capabilities: Capabilities {
            receive: true,
            send_text: true,
            send_file: false,
            download: false,
        },
        fields: MATRIX_FIELDS,
        credential_pairs: &[],
        endpoints: MATRIX_ENDPOINTS,
        authorizations: &[
            "Owner-supplied Matrix access token",
            "Bot joined to every explicitly allowed receive room",
            "Explicit send enablement and send-room allowlist",
        ],
        default_mode: "receive_only",
        target_format: "!<room_id>",
        docs_path: "docs/subsystems/emo-channel-matrix.md",
        reasons: REASON_METADATA,
    },
    ChannelDescriptor {
        id: "mastodon",
        display_name: "Mastodon",
        official_api: true,
        capabilities: Capabilities {
            receive: true,
            send_text: true,
            send_file: false,
            download: false,
        },
        fields: MASTODON_FIELDS,
        credential_pairs: &[("EMO_MASTODON_BASE_URL", "EMO_MASTODON_ACCESS_TOKEN")],
        endpoints: MASTODON_ENDPOINTS,
        authorizations: &[
            "Owner-provided OAuth user token with read:notifications; write:statuses only when sending",
            "Explicit EMO_MASTODON_ALLOW_SEND=true opt-in",
            "Explicit account allowlist for outbound sends",
        ],
        default_mode: "receive_only",
        target_format: "mention:<account_id>",
        docs_path: "docs/subsystems/emo-channel-mastodon.md",
        reasons: REASON_METADATA,
    },
    ChannelDescriptor {
        id: "messenger",
        display_name: "Messenger",
        official_api: true,
        capabilities: Capabilities {
            receive: false,
            send_text: true,
            send_file: false,
            download: false,
        },
        fields: MESSENGER_FIELDS,
        credential_pairs: &[],
        endpoints: MESSENGER_ENDPOINTS,
        authorizations: &[
            "Published Meta app with Standard Access for app-role users or Advanced Access after App Review",
            "Page access token requested by a user with MODERATE on the sending Page",
            "pages_messaging and pages_manage_metadata permissions",
            "App installed on the Page and the app platform enabled",
            "Approved public HTTPS webhook subscribed to the messages field (not implemented by emo)",
            "Explicit owner send authorization, PSID allowlist, and valid 24-hour response window",
        ],
        default_mode: "outbound_only",
        target_format: "psid:<PSID>",
        docs_path: "docs/subsystems/emo-channel-messenger.md",
        reasons: REASON_METADATA,
    },
    ChannelDescriptor {
        id: "viber",
        display_name: "Viber",
        official_api: true,
        capabilities: Capabilities {
            receive: false,
            send_text: true,
            send_file: false,
            download: false,
        },
        fields: VIBER_FIELDS,
        credential_pairs: &[],
        endpoints: VIBER_ENDPOINTS,
        authorizations: &[
            "Active Viber account and active Bot API bot",
            "Exact subscribed Viber user ids in EMO_VIBER_ALLOWED_RECEIVERS",
            "Outbound readiness through get_account_info",
            "Public HTTPS webhook ingress is blocked and not provided",
        ],
        default_mode: "send_only",
        target_format: "user:<viber_user_id>",
        docs_path: "docs/subsystems/emo-channel-viber.md",
        reasons: VIBER_REASONS,
    },
    ChannelDescriptor {
        id: "slack",
        display_name: "Slack",
        official_api: true,
        capabilities: Capabilities {
            receive: true,
            send_text: true,
            send_file: false,
            download: false,
        },
        fields: SLACK_FIELDS,
        credential_pairs: &[("EMO_SLACK_APP_TOKEN", "EMO_SLACK_BOT_TOKEN")],
        endpoints: SLACK_ENDPOINTS,
        authorizations: &[
            "App-level token with connections:write",
            "Bot token with event and chat:write scopes",
            "Socket Mode enabled",
            "Workspace installation and channel invitation",
        ],
        default_mode: "receive_only",
        target_format: "channel:<channel_id> | dm:<app_dm_id>",
        docs_path: "docs/subsystems/emo-channel-slack.md",
        reasons: REASON_METADATA,
    },
    ChannelDescriptor {
        id: "instagram",
        display_name: "Instagram",
        official_api: true,
        capabilities: Capabilities {
            receive: true,
            send_text: true,
            send_file: true,
            download: false,
        },
        fields: INSTAGRAM_FIELDS,
        credential_pairs: &[],
        endpoints: INSTAGRAM_ENDPOINTS,
        authorizations: &[
            "Instagram professional account linked to a Facebook Page",
            "Facebook Login for Business and a Page access token for outbound operations",
            "instagram_basic and pages_manage_metadata plus flow-specific messaging permissions",
            "Current Instagram messaging scope spelling and access level verified in the Meta app console",
            "Recipient-initiated conversation inside Meta's allowed messaging window",
            "Explicit IGSID recipient allowlist and EMO_INSTAGRAM_SEND_AUTHORIZED=true for outbound operations",
            "EMO_INSTAGRAM_INBOUND_ENABLED=true with app secret, verify token, and exact inbound account ids",
            "Owner-controlled gateway attestation via EMO_INSTAGRAM_INGRESS_CONFIGURED=true; emo exposes only a private Unix socket",
            "EMO_WEBHOOK_GATEWAY_TOKEN for gateway authentication to the private Unix socket; the daemon refuses to start without it",
            "Separate owner authorization for attachment send and attachment metadata receive; attachment download remains unsupported",
            "EMO_SEND_ROOT for CLI/MCP attachment sends; file sends are rejected without it",
        ],
        default_mode: "configurable",
        target_format: "igsid:<ig_id>",
        docs_path: "docs/subsystems/emo-channel-instagram.md",
        reasons: REASON_METADATA,
    },
];

pub fn channel(id: &str) -> Option<&'static ChannelDescriptor> {
    CHANNELS.iter().find(|descriptor| descriptor.id == id)
}

pub fn channel_ids() -> Vec<&'static str> {
    CHANNELS.iter().map(|descriptor| descriptor.id).collect()
}

pub fn official_channel_ids() -> Vec<&'static str> {
    CHANNELS
        .iter()
        .filter(|descriptor| descriptor.official_api)
        .map(|descriptor| descriptor.id)
        .collect()
}

/// Setup guidance is generated from the same descriptors used by doctor.
pub fn credential_guide() -> String {
    let mut lines = Vec::new();
    for descriptor in CHANNELS {
        let fields = descriptor
            .fields
            .iter()
            .map(|field| field.name)
            .collect::<Vec<_>>()
            .join(", ");
        lines.push(format!(
            "{} (`{}`, {}): {fields}. Guide: {}.",
            descriptor.display_name,
            descriptor.id,
            if descriptor.official_api {
                "official API"
            } else {
                "opt-in non-official desktop automation"
            },
            descriptor.docs_path,
        ));
    }
    lines.join("\n")
}

/// Existence-only environment access. Implementations must not call `value`
/// for fields marked `secret`.
pub trait Environment {
    fn present(&self, name: &str) -> bool;
    fn value(&self, name: &str) -> Option<OsString>;
}

pub struct SystemEnvironment;

impl Environment for SystemEnvironment {
    fn present(&self, name: &str) -> bool {
        std::env::var_os(name).is_some()
    }

    fn value(&self, name: &str) -> Option<OsString> {
        std::env::var_os(name)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct DiagnosticReason {
    pub code: &'static str,
    pub remediation: &'static str,
    pub fields: Vec<&'static str>,
}

impl DiagnosticReason {
    fn new(metadata: ReasonMetadata, fields: Vec<&'static str>) -> Self {
        Self {
            code: metadata.code,
            remediation: metadata.remediation,
            fields,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct CredentialReference {
    pub name: &'static str,
    pub present: bool,
    pub value_inspected: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct FeatureReadiness {
    pub feature: &'static str,
    pub supported: bool,
    pub ready: bool,
    pub blocker: Option<&'static str>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ChannelDiagnostic {
    pub id: String,
    pub display_name: &'static str,
    pub implemented: bool,
    pub enabled: bool,
    pub configured: ConfiguredState,
    /// Offline diagnostics never claim platform authorization.
    pub authorized: &'static str,
    pub capabilities: Option<Capabilities>,
    pub credential_refs: Vec<CredentialReference>,
    pub reasons: Vec<DiagnosticReason>,
    /// Feature gates are local configuration facts, never proof of live
    /// platform authorization. Channels without feature-specific gates emit an
    /// empty list.
    pub feature_readiness: Vec<FeatureReadiness>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Check {
    pub id: &'static str,
    pub status: CheckStatus,
    pub reason: Option<DiagnosticReason>,
    pub evidence: Vec<String>,
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct Summary {
    /// Number of implemented channels in this report's selection.
    pub implemented: usize,
    /// Total implemented channels in the registry, independent of selection.
    pub registry_total: usize,
    pub enabled: usize,
    pub configured: usize,
    pub invalid: usize,
    pub not_configured: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct DoctorReport {
    pub schema_version: u32,
    pub mode: &'static str,
    pub status: CheckStatus,
    pub exit_code: u8,
    pub summary: Summary,
    pub checks: Vec<Check>,
    pub channels: Vec<ChannelDiagnostic>,
}

fn valid_messenger_numeric_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 32
        && value.bytes().all(|byte| byte.is_ascii_digit())
        && value.parse::<u64>().is_ok()
        && value.bytes().any(|byte| byte != b'0')
}

fn validate_field(
    environment: &dyn Environment,
    descriptor: &ChannelDescriptor,
    field: &ConfigField,
    issues: &mut Vec<DiagnosticReason>,
) {
    let Some(validation) = field.validation else {
        return;
    };
    if !environment.present(field.name) {
        return;
    }
    // Secret fields have no value validator by construction. In particular,
    // Telegram and Slack token formats are deliberately not inspected offline.
    if field.secret {
        return;
    }
    let Some(raw) = environment.value(field.name) else {
        return;
    };
    let invalid_reason = if matches!(
        validation,
        FieldValidation::Endpoint(_)
            | FieldValidation::MatrixHomeserver
            | FieldValidation::MastodonBaseUrl
    ) {
        "invalid_endpoint"
    } else {
        "invalid_value"
    };
    let Some(value) = raw.to_str() else {
        issues.push(DiagnosticReason::new(
            reason(invalid_reason),
            vec![field.name],
        ));
        return;
    };
    let valid = match validation {
        FieldValidation::NonEmpty => !value.trim().is_empty(),
        FieldValidation::Endpoint(index) => descriptor
            .endpoints
            .get(index)
            .and_then(|profile| profile.policy)
            .is_some_and(|policy| policy.accepts(value)),
        FieldValidation::WeChatOptIn => emo_core::config::parse_config_bool(value) == Some(true),
        FieldValidation::VersionPrefix => !value.trim().is_empty() && value.trim() != "*",
        // The connector clamps any parsed integer into its supported range.
        FieldValidation::PollMillis => emo_core::config::parse_wechat_poll_ms(value).is_some(),
        FieldValidation::Boolean => emo_core::config::parse_config_bool(value).is_some(),
        FieldValidation::GoogleChatSpaces => {
            value.trim().is_empty()
                || (value.split(',').count() <= 64
                    && value.split(',').all(|space| {
                        let space = space.trim().strip_prefix("spaces/").unwrap_or(space.trim());
                        !space.is_empty()
                            && space.len() <= 128
                            && space.bytes().all(|byte| {
                                byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')
                            })
                    }))
        }
        FieldValidation::GoogleChatPollMillis => value
            .parse::<u64>()
            .is_ok_and(|millis| (1_000..=60_000).contains(&millis)),
        FieldValidation::MatrixHomeserver => {
            emo_channel_matrix::config::validate_homeserver(value).is_ok()
        }
        FieldValidation::MatrixRooms => {
            emo_channel_matrix::config::parse_room_list(value, emo_channel_matrix::ENV_ROOMS)
                .is_ok()
        }
        FieldValidation::MatrixSendRooms => {
            emo_channel_matrix::config::parse_room_list(value, emo_channel_matrix::ENV_SEND_ROOMS)
                .is_ok()
        }
        FieldValidation::MastodonBaseUrl => {
            emo_channel_mastodon::config::validate_instance_base_url(value)
                .is_ok_and(|normalized| normalized == value)
        }
        FieldValidation::MastodonAllowedAccounts => {
            let accounts = value
                .split(',')
                .map(str::trim)
                .filter(|account| !account.is_empty())
                .collect::<BTreeSet<_>>();
            accounts.len() <= 256
                && accounts.iter().all(|account| {
                    account.len() <= 128
                        && account.bytes().any(|byte| byte.is_ascii_alphanumeric())
                        && account.bytes().all(|byte| {
                            byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.')
                        })
                })
        }
        FieldValidation::MastodonPollMillis => value
            .parse::<u64>()
            .is_ok_and(|millis| (1_000..=60_000).contains(&millis)),
        FieldValidation::MastodonVisibility => {
            matches!(value, "public" | "unlisted" | "private" | "direct")
        }
        FieldValidation::ViberSenderName => {
            !value.trim().is_empty()
                && value.chars().count() <= 28
                && !value.chars().any(char::is_control)
        }
        FieldValidation::ViberReceivers => {
            let receivers = value.split(',').map(str::trim).collect::<Vec<_>>();
            value.len() <= 64 * 257
                && (1..=64).contains(&receivers.len())
                && receivers.iter().all(|receiver| {
                    !receiver.is_empty()
                        && receiver.len() <= 256
                        && receiver.bytes().all(|byte| {
                            byte.is_ascii_graphic() && !matches!(byte, b',' | b':' | b'*' | b'?')
                        })
                })
                && receivers.iter().collect::<BTreeSet<_>>().len() == receivers.len()
        }
        FieldValidation::MessengerPageId => valid_messenger_numeric_id(value),
        FieldValidation::MessengerPsids => {
            value.len() <= 8_192
                && value.split(',').count() <= 128
                && value
                    .split(',')
                    .all(|item| valid_messenger_numeric_id(item.trim()))
        }
        FieldValidation::MessengerSendAuthorization => {
            emo_core::config::parse_config_bool(value) == Some(true)
        }
        FieldValidation::InstagramPageId => emo_channel_instagram::normalize_page_id(value).is_ok(),
        FieldValidation::InstagramRecipients => {
            emo_channel_instagram::parse_allowed_recipients(value).is_ok()
        }
        FieldValidation::InstagramSendAuthorization
        | FieldValidation::InstagramInboundEnabled
        | FieldValidation::InstagramIngressConfigured
        | FieldValidation::InstagramAttachmentSendAuthorization
        | FieldValidation::InstagramAttachmentReceiveAuthorization => {
            emo_core::config::parse_config_bool(value).is_some()
        }
        FieldValidation::InstagramInboundAccounts => {
            let entries = value.split(',').map(str::trim).collect::<Vec<_>>();
            !value.trim().is_empty()
                && (1..=emo_channel_instagram::MAX_INBOUND_ACCOUNTS).contains(&entries.len())
                && entries.iter().all(|entry| {
                    !entry.is_empty() && emo_channel_instagram::normalize_account_id(entry).is_ok()
                })
        }
        FieldValidation::InstagramQueueCapacity => value
            .parse::<u64>()
            .is_ok_and(|capacity| (1..=65_536).contains(&capacity)),
        FieldValidation::InstagramDedupCapacity => value
            .parse::<u64>()
            .is_ok_and(|capacity| (1..=1_000_000).contains(&capacity)),
        FieldValidation::InstagramDedupTtl => value
            .parse::<u64>()
            .is_ok_and(|seconds| (1..=24 * 60 * 60).contains(&seconds)),
        FieldValidation::InstagramMaxBodyBytes => value
            .parse::<u64>()
            .is_ok_and(|bytes| (1..=16 * 1024 * 1024).contains(&bytes)),
        FieldValidation::InstagramTimestampSkew => value
            .parse::<u64>()
            .is_ok_and(|seconds| (1..=60 * 60).contains(&seconds)),
        FieldValidation::InstagramMaxAttachmentBytes => value
            .parse::<u64>()
            .is_ok_and(|bytes| (1..=25 * 1024 * 1024).contains(&bytes)),
    };
    if !valid {
        issues.push(DiagnosticReason::new(
            reason(invalid_reason),
            vec![field.name],
        ));
    }
    if matches!(validation, FieldValidation::NonEmpty)
        && field.name == "EMO_WECHAT_DESKTOP_APP_PATH"
        && !Path::new(value).exists()
    {
        issues.push(DiagnosticReason::new(
            reason("app_not_found"),
            vec![field.name],
        ));
    }
}

fn validate_matrix_relationships(
    environment: &dyn Environment,
    issues: &mut Vec<DiagnosticReason>,
) {
    let send_enabled = environment
        .value(emo_channel_matrix::ENV_SEND_ENABLED)
        .and_then(|value| value.into_string().ok())
        .as_deref()
        .and_then(emo_core::config::parse_config_bool)
        == Some(true);
    let rooms = environment
        .value(emo_channel_matrix::ENV_ROOMS)
        .and_then(|value| value.into_string().ok())
        .and_then(|value| {
            emo_channel_matrix::config::parse_room_list(&value, emo_channel_matrix::ENV_ROOMS).ok()
        });
    let send_rooms = environment
        .value(emo_channel_matrix::ENV_SEND_ROOMS)
        .and_then(|value| value.into_string().ok())
        .and_then(|value| {
            emo_channel_matrix::config::parse_room_list(&value, emo_channel_matrix::ENV_SEND_ROOMS)
                .ok()
        });
    if send_enabled && send_rooms.as_ref().is_none_or(Vec::is_empty) {
        issues.push(DiagnosticReason::new(
            reason("invalid_value"),
            vec![emo_channel_matrix::ENV_SEND_ROOMS],
        ));
    }
    if let (Some(rooms), Some(send_rooms)) = (rooms, send_rooms)
        && send_rooms
            .iter()
            .any(|room| !rooms.iter().any(|allowed| allowed == room))
    {
        issues.push(DiagnosticReason::new(
            reason("invalid_value"),
            vec![
                emo_channel_matrix::ENV_SEND_ROOMS,
                emo_channel_matrix::ENV_ROOMS,
            ],
        ));
    }
}

fn environment_bool(environment: &dyn Environment, name: &str) -> Option<bool> {
    environment
        .value(name)?
        .into_string()
        .ok()
        .and_then(|value| emo_core::config::parse_config_bool(&value))
}

fn instagram_inbound_setting_present(environment: &dyn Environment, name: &str) -> bool {
    matches!(
        name,
        emo_channel_instagram::ENV_INGRESS_CONFIGURED
            | emo_channel_instagram::ENV_APP_SECRET
            | emo_channel_instagram::ENV_VERIFY_TOKEN
            | emo_channel_instagram::ENV_INBOUND_ACCOUNT_IDS
            | emo_channel_instagram::ENV_QUEUE_CAPACITY
            | emo_channel_instagram::ENV_DEDUP_CAPACITY
            | emo_channel_instagram::ENV_DEDUP_TTL_SECONDS
            | emo_channel_instagram::ENV_MAX_BODY_BYTES
            | emo_channel_instagram::ENV_MAX_TIMESTAMP_SKEW_SECONDS
            | emo_channel_instagram::ENV_ATTACHMENT_RECEIVE_AUTHORIZED
    ) && environment.present(name)
}

fn validate_instagram_relationships(
    environment: &dyn Environment,
    issues: &mut Vec<DiagnosticReason>,
) {
    let outbound_requested = [
        emo_channel_instagram::ENV_PAGE_ID,
        emo_channel_instagram::ENV_ACCESS_TOKEN,
        emo_channel_instagram::ENV_ALLOWED_RECIPIENTS,
        emo_channel_instagram::ENV_SEND_AUTHORIZED,
    ]
    .iter()
    .any(|name| environment.present(name));
    let inbound_enabled =
        environment_bool(environment, emo_channel_instagram::ENV_INBOUND_ENABLED) == Some(true);
    let inbound_values_present = [
        emo_channel_instagram::ENV_INGRESS_CONFIGURED,
        emo_channel_instagram::ENV_APP_SECRET,
        emo_channel_instagram::ENV_VERIFY_TOKEN,
        emo_channel_instagram::ENV_INBOUND_ACCOUNT_IDS,
        emo_channel_instagram::ENV_QUEUE_CAPACITY,
        emo_channel_instagram::ENV_DEDUP_CAPACITY,
        emo_channel_instagram::ENV_DEDUP_TTL_SECONDS,
        emo_channel_instagram::ENV_MAX_BODY_BYTES,
        emo_channel_instagram::ENV_MAX_TIMESTAMP_SKEW_SECONDS,
        emo_channel_instagram::ENV_ATTACHMENT_RECEIVE_AUTHORIZED,
    ]
    .iter()
    .any(|name| instagram_inbound_setting_present(environment, name));

    if outbound_requested {
        let page_present = environment.present(emo_channel_instagram::ENV_PAGE_ID);
        let token_present = environment.present(emo_channel_instagram::ENV_ACCESS_TOKEN);
        if page_present != token_present {
            issues.push(DiagnosticReason::new(
                reason("partial_credential_pair"),
                vec![
                    emo_channel_instagram::ENV_PAGE_ID,
                    emo_channel_instagram::ENV_ACCESS_TOKEN,
                ],
            ));
        } else {
            for name in [
                emo_channel_instagram::ENV_PAGE_ID,
                emo_channel_instagram::ENV_ACCESS_TOKEN,
            ] {
                if !environment.present(name) {
                    issues.push(DiagnosticReason::new(reason("missing_field"), vec![name]));
                }
            }
        }
        if !environment.present(emo_channel_instagram::ENV_ALLOWED_RECIPIENTS) {
            issues.push(DiagnosticReason::new(
                reason("missing_field"),
                vec![emo_channel_instagram::ENV_ALLOWED_RECIPIENTS],
            ));
        }
    } else if !inbound_enabled {
        issues.push(DiagnosticReason::new(
            reason("invalid_value"),
            vec![emo_channel_instagram::ENV_INBOUND_ENABLED],
        ));
    }

    if inbound_enabled {
        for name in [
            emo_channel_instagram::ENV_APP_SECRET,
            emo_channel_instagram::ENV_VERIFY_TOKEN,
            emo_channel_instagram::ENV_INBOUND_ACCOUNT_IDS,
        ] {
            if !environment.present(name) {
                issues.push(DiagnosticReason::new(reason("missing_field"), vec![name]));
            }
        }
    } else if inbound_values_present {
        issues.push(DiagnosticReason::new(
            reason("invalid_value"),
            vec![emo_channel_instagram::ENV_INBOUND_ENABLED],
        ));
    }

    if environment_bool(
        environment,
        emo_channel_instagram::ENV_ATTACHMENT_SEND_AUTHORIZED,
    ) == Some(true)
        && environment_bool(environment, emo_channel_instagram::ENV_SEND_AUTHORIZED) != Some(true)
    {
        issues.push(DiagnosticReason::new(
            reason("invalid_value"),
            vec![
                emo_channel_instagram::ENV_ATTACHMENT_SEND_AUTHORIZED,
                emo_channel_instagram::ENV_SEND_AUTHORIZED,
            ],
        ));
    }
}

fn instagram_feature_readiness(
    environment: &dyn Environment,
    configuration_valid: bool,
) -> Vec<FeatureReadiness> {
    const CONFIG_BLOCKER: &str = "Instagram configuration is invalid";
    const OUTBOUND_BLOCKER: &str =
        "Instagram outbound requires explicit Page id, access token, and recipient allowlist";
    const SEND_BLOCKER: &str = "Instagram owner send authorization is not enabled";
    const ATTACHMENT_SEND_BLOCKER: &str = "Instagram attachment send authorization is not enabled";
    const ATTACHMENT_RECEIVE_BLOCKER: &str = "Instagram attachment receive authorization is not enabled; attachment metadata remains suppressed";
    const GATEWAY_TOKEN_BLOCKER: &str = "Instagram inbound requires the webhook gateway token the daemon uses to authenticate the owner-controlled gateway";
    const SEND_ROOT_BLOCKER: &str =
        "Instagram attachment sends require the send-root directory that bounds local file access";
    const DELIVERY_BLOCKER: &str = "Instagram delivery receipts are unsupported; official webhook research exposed read/seen but no separate delivery-receipt event";

    let outbound_complete = environment.present(emo_channel_instagram::ENV_PAGE_ID)
        && environment.present(emo_channel_instagram::ENV_ACCESS_TOKEN)
        && environment.present(emo_channel_instagram::ENV_ALLOWED_RECIPIENTS);
    let send_authorized =
        environment_bool(environment, emo_channel_instagram::ENV_SEND_AUTHORIZED) == Some(true);
    let inbound_complete =
        environment_bool(environment, emo_channel_instagram::ENV_INBOUND_ENABLED) == Some(true)
            && environment.present(emo_channel_instagram::ENV_APP_SECRET)
            && environment.present(emo_channel_instagram::ENV_VERIFY_TOKEN)
            && environment.present(emo_channel_instagram::ENV_INBOUND_ACCOUNT_IDS);
    let ingress_configured =
        environment_bool(environment, emo_channel_instagram::ENV_INGRESS_CONFIGURED) == Some(true);
    // The daemon refuses to start without the gateway token, so the private
    // ingress cannot be reachable without it.
    let gateway_token_present = environment.present(emo_webhook::config::ENV_GATEWAY_TOKEN);
    // CLI and MCP file sends are rejected without a send-root directory.
    let send_root_present = environment.present(emo_core::config::ENV_SEND_ROOT);
    let text_ready = configuration_valid && outbound_complete && send_authorized;
    let inbound_ready =
        configuration_valid && inbound_complete && ingress_configured && gateway_token_present;
    let text_blocker = if !configuration_valid {
        Some(CONFIG_BLOCKER)
    } else if !outbound_complete {
        Some(OUTBOUND_BLOCKER)
    } else if !send_authorized {
        Some(SEND_BLOCKER)
    } else {
        None
    };
    let inbound_blocker = if !configuration_valid {
        Some(CONFIG_BLOCKER)
    } else if !inbound_complete {
        Some(emo_channel_instagram::INBOUND_BLOCKER)
    } else if !ingress_configured {
        Some(emo_channel_instagram::INGRESS_BLOCKER)
    } else if !gateway_token_present {
        Some(GATEWAY_TOKEN_BLOCKER)
    } else {
        None
    };
    let feature = |feature, supported, ready, blocker| FeatureReadiness {
        feature,
        supported,
        ready,
        blocker,
    };

    vec![
        feature("outbound_text", true, text_ready, text_blocker),
        feature(
            "outbound_reply",
            true,
            text_ready && inbound_ready,
            text_blocker.or(inbound_blocker),
        ),
        feature(
            "outbound_attachment",
            true,
            text_ready
                && environment_bool(
                    environment,
                    emo_channel_instagram::ENV_ATTACHMENT_SEND_AUTHORIZED,
                ) == Some(true)
                && send_root_present,
            if !text_ready {
                text_blocker
            } else if environment_bool(
                environment,
                emo_channel_instagram::ENV_ATTACHMENT_SEND_AUTHORIZED,
            ) != Some(true)
            {
                Some(ATTACHMENT_SEND_BLOCKER)
            } else if !send_root_present {
                Some(SEND_ROOT_BLOCKER)
            } else {
                None
            },
        ),
        feature("inbound_events", true, inbound_ready, inbound_blocker),
        feature(
            "inbound_attachment_metadata",
            true,
            inbound_ready
                && environment_bool(
                    environment,
                    emo_channel_instagram::ENV_ATTACHMENT_RECEIVE_AUTHORIZED,
                ) == Some(true),
            if !inbound_ready {
                inbound_blocker
            } else if environment_bool(
                environment,
                emo_channel_instagram::ENV_ATTACHMENT_RECEIVE_AUTHORIZED,
            ) != Some(true)
            {
                Some(ATTACHMENT_RECEIVE_BLOCKER)
            } else {
                None
            },
        ),
        feature(
            "attachment_download",
            false,
            false,
            Some(emo_channel_instagram::ATTACHMENT_DOWNLOAD_BLOCKER),
        ),
        feature("delivery_receipts", false, false, Some(DELIVERY_BLOCKER)),
    ]
}

fn diagnose_channel(
    descriptor: &ChannelDescriptor,
    environment: &dyn Environment,
) -> ChannelDiagnostic {
    let enabled = if let Some(opt_in) = descriptor
        .fields
        .iter()
        .find(|field| field.validation == Some(FieldValidation::WeChatOptIn))
    {
        !opt_in.secret
            && environment
                .value(opt_in.name)
                .as_deref()
                .and_then(std::ffi::OsStr::to_str)
                .and_then(emo_core::config::parse_config_bool)
                == Some(true)
    } else {
        descriptor.fields.iter().any(|field| {
            environment.present(field.name)
                && (field.required
                    || matches!(descriptor.id, "googlechat" | "matrix" | "instagram"))
        })
    };
    let credential_refs = descriptor
        .fields
        .iter()
        .filter(|field| field.secret)
        .map(|field| CredentialReference {
            name: field.name,
            present: environment.present(field.name),
            value_inspected: false,
        })
        .collect();
    let mut reasons = Vec::new();
    if enabled {
        for field in descriptor.fields.iter().filter(|field| field.required) {
            if !environment.present(field.name) {
                let pair = descriptor
                    .credential_pairs
                    .iter()
                    .find_map(|(left, right)| {
                        let (missing, present) = if *left == field.name {
                            (*left, *right)
                        } else if *right == field.name {
                            (*right, *left)
                        } else {
                            return None;
                        };
                        (environment.present(present) && !environment.present(missing))
                            .then_some((missing, present))
                    });
                if let Some((missing, present)) = pair {
                    reasons.push(DiagnosticReason::new(
                        reason("partial_credential_pair"),
                        vec![missing, present],
                    ));
                } else {
                    reasons.push(DiagnosticReason::new(
                        reason("missing_field"),
                        vec![field.name],
                    ));
                }
            }
        }
        for field in descriptor.fields {
            validate_field(environment, descriptor, field, &mut reasons);
        }
        if descriptor.id == "matrix" {
            validate_matrix_relationships(environment, &mut reasons);
        }
        if descriptor.id == "instagram" {
            validate_instagram_relationships(environment, &mut reasons);
        }
    }
    let configured = if !enabled {
        ConfiguredState::NotConfigured
    } else if reasons.is_empty() {
        ConfiguredState::Configured
    } else {
        ConfiguredState::Invalid
    };
    let feature_readiness = if descriptor.id == "instagram" {
        instagram_feature_readiness(environment, configured != ConfiguredState::Invalid)
    } else {
        Vec::new()
    };
    ChannelDiagnostic {
        id: descriptor.id.to_owned(),
        display_name: descriptor.display_name,
        implemented: true,
        enabled,
        configured,
        authorized: "not_checked",
        capabilities: Some(descriptor.capabilities),
        credential_refs,
        reasons,
        feature_readiness,
    }
}

fn private_mode(path: &Path) -> Option<bool> {
    let metadata = std::fs::metadata(path).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        Some(metadata.permissions().mode() & 0o077 == 0)
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        Some(true)
    }
}

fn check_permissions(root: &Path) -> Check {
    let mut evidence = Vec::new();
    let mut too_open = Vec::new();
    let paths = [
        (root.to_path_buf(), "home"),
        (root.join("run"), "run"),
        (root.join("run/capability"), "capability"),
        (root.join("run/daemon.lock"), "daemon_lock"),
        (root.join("run/emo.sock"), "socket"),
        (root.join("setup.lock"), "setup_lock"),
        (root.join("facts.db"), "facts_db"),
        (root.join("facts.db-wal"), "facts_db_wal"),
        (root.join("facts.db-shm"), "facts_db_shm"),
    ];
    for (path, label) in paths {
        if !path.exists() {
            continue;
        }
        evidence.push(format!("{label}: checked"));
        if private_mode(&path) != Some(true) {
            too_open.push(label);
        }
    }
    let status = if too_open.is_empty() {
        CheckStatus::Pass
    } else {
        CheckStatus::Fail
    };
    Check {
        id: "local_permissions",
        status,
        reason: (!too_open.is_empty())
            .then(|| DiagnosticReason::new(reason("permission_too_open"), Vec::new())),
        evidence,
    }
}

fn check_schema(root: &Path) -> Check {
    let database = root.join("facts.db");
    if !database.exists() {
        return Check {
            id: "no_message_persistence",
            status: CheckStatus::Skipped,
            reason: Some(DiagnosticReason::new(reason("store_missing"), Vec::new())),
            evidence: vec!["store: absent".into()],
        };
    }
    let wal = root.join("facts.db-wal");
    if std::fs::metadata(&wal).is_ok_and(|metadata| metadata.len() > 0) {
        return Check {
            id: "no_message_persistence",
            status: CheckStatus::Skipped,
            reason: Some(DiagnosticReason::new(
                reason("store_wal_pending"),
                Vec::new(),
            )),
            evidence: vec!["store: uncheckpointed WAL".into()],
        };
    }
    let opened = emo_store::FactStore::open_read_only(&database);
    let Ok(store) = opened else {
        return Check {
            id: "no_message_persistence",
            status: CheckStatus::Fail,
            reason: Some(DiagnosticReason::new(
                reason("schema_unreadable"),
                Vec::new(),
            )),
            evidence: vec!["store: unreadable".into()],
        };
    };
    audit_store_schema(&store)
}

/// Inspect the schema of an already opened store without querying any rows.
pub fn audit_store_schema(store: &emo_store::FactStore) -> Check {
    let Ok(tables) = store.schema_tables() else {
        return Check {
            id: "no_message_persistence",
            status: CheckStatus::Fail,
            reason: Some(DiagnosticReason::new(
                reason("schema_unreadable"),
                Vec::new(),
            )),
            evidence: vec!["schema: unreadable".into()],
        };
    };
    if tables.is_empty() {
        return Check {
            id: "no_message_persistence",
            status: CheckStatus::Fail,
            reason: Some(DiagnosticReason::new(
                reason("schema_unreadable"),
                Vec::new(),
            )),
            evidence: vec!["task_facts: absent".into()],
        };
    }
    let forbidden = [
        "body",
        "content",
        "payload",
        "text",
        "raw_message",
        "message_body",
    ];
    let bad_count = tables
        .iter()
        .flat_map(|table| &table.columns)
        .filter(|(name, _)| {
            let lowered = name.to_ascii_lowercase();
            forbidden
                .iter()
                .any(|term| lowered == *term || lowered.ends_with(&format!("_{term}")))
        })
        .count();
    let task_facts = tables
        .iter()
        .find(|table| table.name == "task_facts")
        .map(|table| &table.columns);
    let actual = task_facts.map(|columns| {
        let mut names = columns
            .iter()
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>();
        names.sort_unstable();
        names
    });
    let mut expected = emo_store::TASK_FACT_COLUMNS.to_vec();
    expected.sort_unstable();
    let schema_matches = tables.len() == 1 && actual.as_deref() == Some(expected.as_slice());
    let schema_valid = bad_count == 0 && schema_matches;
    let status = if schema_valid {
        CheckStatus::Pass
    } else {
        CheckStatus::Fail
    };
    let reason = if bad_count > 0 {
        Some(reason("message_persistence_forbidden"))
    } else if !schema_matches {
        Some(reason("schema_mismatch"))
    } else {
        None
    };
    Check {
        id: "no_message_persistence",
        status,
        reason: reason.map(|metadata| DiagnosticReason::new(metadata, Vec::new())),
        // Column names are schema metadata, never row values. Keep evidence
        // bounded and omit actual names so malformed schemas cannot smuggle data.
        evidence: vec![
            format!("tables: {}", tables.len()),
            format!(
                "columns: {}",
                tables
                    .iter()
                    .map(|table| table.columns.len())
                    .sum::<usize>()
            ),
            format!("forbidden: {bad_count}"),
            format!(
                "schema: {}",
                if schema_matches { "match" } else { "mismatch" }
            ),
        ],
    }
}

pub fn unknown_channel_diagnostic(id: &str) -> ChannelDiagnostic {
    ChannelDiagnostic {
        id: id.to_owned(),
        display_name: "Unknown",
        implemented: false,
        enabled: false,
        configured: ConfiguredState::Invalid,
        authorized: "not_checked",
        capabilities: None,
        credential_refs: Vec::new(),
        reasons: vec![DiagnosticReason::new(reason("unknown_channel"), Vec::new())],
        feature_readiness: Vec::new(),
    }
}

/// Build a deterministic offline report. `selected` limits channel diagnostics;
/// an empty selection includes every implemented channel.
pub fn doctor_offline(
    root: &Path,
    environment: &dyn Environment,
    selected: &[String],
) -> DoctorReport {
    let known: BTreeSet<&str> = selected.iter().map(String::as_str).collect();
    let mut channels = Vec::new();
    for id in &known {
        match channel(id) {
            Some(descriptor) => channels.push(diagnose_channel(descriptor, environment)),
            None => channels.push(unknown_channel_diagnostic(id)),
        }
    }
    if selected.is_empty() {
        channels.extend(
            CHANNELS
                .iter()
                .map(|descriptor| diagnose_channel(descriptor, environment)),
        );
    }
    channels.sort_by(|left, right| {
        let left_index = CHANNELS.iter().position(|item| item.id == left.id);
        let right_index = CHANNELS.iter().position(|item| item.id == right.id);
        left_index
            .unwrap_or(usize::MAX)
            .cmp(&right_index.unwrap_or(usize::MAX))
            .then_with(|| left.id.cmp(&right.id))
    });
    let checks = vec![check_permissions(root), check_schema(root)];
    let summary = Summary {
        implemented: channels.iter().filter(|item| item.implemented).count(),
        registry_total: CHANNELS.len(),
        enabled: channels.iter().filter(|item| item.enabled).count(),
        configured: channels
            .iter()
            .filter(|item| item.configured == ConfiguredState::Configured)
            .count(),
        invalid: channels
            .iter()
            .filter(|item| item.configured == ConfiguredState::Invalid)
            .count(),
        not_configured: channels
            .iter()
            .filter(|item| item.configured == ConfiguredState::NotConfigured)
            .count(),
    };
    let local_failure = checks.iter().any(|check| check.status == CheckStatus::Fail);
    let channel_failure = channels
        .iter()
        .any(|item| !item.implemented || item.configured == ConfiguredState::Invalid);
    let warning = checks
        .iter()
        .any(|check| check.status == CheckStatus::Skipped || check.status == CheckStatus::Warn);
    let exit_code = if local_failure {
        3
    } else if channel_failure {
        1
    } else if warning {
        2
    } else {
        0
    };
    let status = match exit_code {
        0 => CheckStatus::Pass,
        2 => CheckStatus::Warn,
        _ => CheckStatus::Fail,
    };
    DoctorReport {
        schema_version: DOCTOR_SCHEMA_VERSION,
        mode: "offline",
        status,
        exit_code,
        summary,
        checks,
        channels,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    struct FakeEnvironment(BTreeMap<&'static str, OsString>);

    impl FakeEnvironment {
        fn new(values: &[(&'static str, &str)]) -> Self {
            Self(
                values
                    .iter()
                    .map(|(name, value)| (*name, OsString::from(value)))
                    .collect(),
            )
        }
    }

    impl Environment for FakeEnvironment {
        fn present(&self, name: &str) -> bool {
            self.0.contains_key(name)
        }

        fn value(&self, name: &str) -> Option<OsString> {
            self.0.get(name).cloned()
        }
    }

    fn private_tempdir() -> tempfile::TempDir {
        let directory = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700))
                .unwrap();
        }
        directory
    }

    #[test]
    fn registry_contains_only_implemented_channels_in_stable_order() {
        assert_eq!(
            channel_ids(),
            [
                "feishu",
                "dingtalk",
                "qq",
                "discord",
                "wecom",
                "wechat",
                "telegram",
                "googlechat",
                "matrix",
                "mastodon",
                "messenger",
                "viber",
                "slack",
                "instagram"
            ]
        );
        assert!(channel("email").is_none());
        assert!(channel("discord").is_some());
        for descriptor in CHANNELS {
            assert!(!descriptor.fields.is_empty());
            let expected_mode = match descriptor.id {
                "viber" => "send_only",
                "messenger" => "outbound_only",
                "instagram" => "configurable",
                _ => "receive_only",
            };
            assert_eq!(descriptor.default_mode, expected_mode);
            assert!(
                descriptor
                    .reasons
                    .iter()
                    .any(|item| item.code == "authorization_not_checked")
            );
        }
    }

    #[test]
    fn viber_registry_is_official_send_only_and_inbound_is_explicitly_blocked() {
        let descriptor = channel("viber").unwrap();
        assert!(descriptor.official_api);
        assert_eq!(descriptor.default_mode, "send_only");
        assert_eq!(descriptor.target_format, "user:<viber_user_id>");
        assert_eq!(descriptor.endpoints[0].override_var, None);
        assert_eq!(
            descriptor.capabilities,
            Capabilities {
                receive: false,
                send_text: true,
                send_file: false,
                download: false,
            }
        );
        assert!(
            descriptor
                .reasons
                .iter()
                .any(|item| item.code == "inbound_blocked")
        );
        for other in CHANNELS
            .iter()
            .filter(|descriptor| descriptor.id != "viber")
        {
            assert!(
                other
                    .reasons
                    .iter()
                    .all(|item| item.code != "inbound_blocked"),
                "{} must not advertise Viber inbound remediation",
                other.id
            );
        }
    }

    #[test]
    fn viber_offline_validates_allowlist_without_inspecting_token() {
        let descriptor = channel("viber").unwrap();
        let partial = FakeEnvironment::new(&[("EMO_VIBER_SENDER_NAME", "emo")]);
        let report = diagnose_channel(descriptor, &partial);
        assert_eq!(report.configured, ConfiguredState::Invalid);
        assert_eq!(report.reasons[0].fields, ["EMO_VIBER_BOT_TOKEN"]);

        let complete = FakeEnvironment::new(&[
            ("EMO_VIBER_BOT_TOKEN", "viber-secret-canary"),
            ("EMO_VIBER_SENDER_NAME", "emo"),
            ("EMO_VIBER_ALLOWED_RECEIVERS", "abc123=, xyz-._+/"),
        ]);
        let report = diagnose_channel(descriptor, &complete);
        assert_eq!(report.configured, ConfiguredState::Configured);
        assert_eq!(report.authorized, "not_checked");
        assert!(!report.capabilities.unwrap().receive);
        assert!(!report.credential_refs[0].value_inspected);
        let json = serde_json::to_string(&report).unwrap();
        assert!(!json.contains("viber-secret-canary"));

        for receivers in ["", "*", "user:abc", "one,,two", "one,one"] {
            let invalid = FakeEnvironment::new(&[
                ("EMO_VIBER_BOT_TOKEN", "viber-secret-canary"),
                ("EMO_VIBER_SENDER_NAME", "emo"),
                ("EMO_VIBER_ALLOWED_RECEIVERS", receivers),
            ]);
            let report = diagnose_channel(descriptor, &invalid);
            assert_eq!(report.configured, ConfiguredState::Invalid, "{receivers:?}");
        }
    }

    #[test]
    fn googlechat_registry_capabilities_match_the_adapter() {
        let descriptor = channel("googlechat").unwrap();
        assert!(descriptor.official_api);
        assert_eq!(
            descriptor.capabilities,
            Capabilities {
                receive: true,
                send_text: true,
                send_file: false,
                download: false,
            }
        );
    }

    #[test]
    fn instagram_registry_is_configurable_and_fail_closed() {
        let descriptor = channel("instagram").unwrap();
        assert!(descriptor.official_api);
        assert_eq!(descriptor.default_mode, "configurable");
        assert_eq!(
            descriptor.capabilities,
            Capabilities {
                receive: true,
                send_text: true,
                send_file: true,
                download: false,
            }
        );
        assert_eq!(descriptor.target_format, "igsid:<ig_id>");
        assert!(descriptor.endpoints[0].override_var.is_none());
        assert!(descriptor.fields.iter().all(|field| !field.required));
        for name in [
            emo_channel_instagram::ENV_INBOUND_ENABLED,
            emo_channel_instagram::ENV_INGRESS_CONFIGURED,
            emo_channel_instagram::ENV_INBOUND_ACCOUNT_IDS,
            emo_channel_instagram::ENV_ATTACHMENT_SEND_AUTHORIZED,
            emo_channel_instagram::ENV_ATTACHMENT_RECEIVE_AUTHORIZED,
        ] {
            assert!(descriptor.fields.iter().any(|field| field.name == name));
        }
        assert!(
            descriptor
                .authorizations
                .iter()
                .any(|item| item.contains("EMO_INSTAGRAM_SEND_AUTHORIZED=true"))
        );
        assert!(
            descriptor
                .authorizations
                .iter()
                .any(|item| item.contains("EMO_INSTAGRAM_INGRESS_CONFIGURED=true"))
        );
        assert!(
            descriptor
                .authorizations
                .iter()
                .any(|item| item.contains(emo_webhook::config::ENV_GATEWAY_TOKEN))
        );
        assert!(
            descriptor
                .authorizations
                .iter()
                .any(|item| item.contains(emo_core::config::ENV_SEND_ROOT))
        );
    }

    #[test]
    fn instagram_offline_checks_presence_and_allowlist_without_reading_token() {
        struct InstagramPresenceOnly;
        impl Environment for InstagramPresenceOnly {
            fn present(&self, name: &str) -> bool {
                matches!(
                    name,
                    "EMO_INSTAGRAM_PAGE_ID"
                        | "EMO_INSTAGRAM_ACCESS_TOKEN"
                        | "EMO_INSTAGRAM_ALLOWED_RECIPIENTS"
                        | "EMO_INSTAGRAM_SEND_AUTHORIZED"
                )
            }

            fn value(&self, name: &str) -> Option<OsString> {
                match name {
                    "EMO_INSTAGRAM_PAGE_ID" => Some(OsString::from("page-1")),
                    "EMO_INSTAGRAM_ALLOWED_RECIPIENTS" => Some(OsString::from("igsid-1,igsid-2")),
                    "EMO_INSTAGRAM_SEND_AUTHORIZED" => Some(OsString::from("true")),
                    "EMO_INSTAGRAM_ACCESS_TOKEN" => {
                        panic!("Instagram token value must not be inspected")
                    }
                    _ => None,
                }
            }
        }

        let descriptor = channel("instagram").unwrap();
        let report = diagnose_channel(descriptor, &InstagramPresenceOnly);
        assert_eq!(report.configured, ConfiguredState::Configured);
        assert_eq!(report.authorized, "not_checked");
        assert!(report.capabilities.unwrap().receive);
        assert!(
            report
                .credential_refs
                .iter()
                .all(|item| !item.value_inspected)
        );
        assert!(
            report
                .feature_readiness
                .iter()
                .find(|feature| feature.feature == "outbound_text")
                .unwrap()
                .ready
        );

        let invalid = FakeEnvironment::new(&[
            ("EMO_INSTAGRAM_PAGE_ID", "page-1"),
            ("EMO_INSTAGRAM_ACCESS_TOKEN", "synthetic-secret-canary"),
            ("EMO_INSTAGRAM_ALLOWED_RECIPIENTS", "igsid:igsid-1"),
            ("EMO_INSTAGRAM_SEND_AUTHORIZED", "true"),
        ]);
        let report = diagnose_channel(descriptor, &invalid);
        assert_eq!(report.configured, ConfiguredState::Invalid);
        assert!(report.reasons.iter().any(|reason| {
            reason.code == "invalid_value" && reason.fields == ["EMO_INSTAGRAM_ALLOWED_RECIPIENTS"]
        }));
        assert!(
            !serde_json::to_string(&report)
                .unwrap()
                .contains("synthetic-secret-canary")
        );
    }

    #[test]
    fn instagram_offline_rejects_graph_me_page_alias() {
        let descriptor = channel("instagram").unwrap();
        for (page_id, expected) in [
            ("me", ConfiguredState::Invalid),
            ("opaque-Page_9", ConfiguredState::Configured),
        ] {
            let environment = FakeEnvironment::new(&[
                ("EMO_INSTAGRAM_PAGE_ID", page_id),
                ("EMO_INSTAGRAM_ACCESS_TOKEN", "synthetic-secret-canary"),
                ("EMO_INSTAGRAM_ALLOWED_RECIPIENTS", "igsid-1"),
                ("EMO_INSTAGRAM_SEND_AUTHORIZED", "true"),
            ]);
            let report = diagnose_channel(descriptor, &environment);
            assert_eq!(report.configured, expected, "{page_id:?}");
            if expected == ConfiguredState::Invalid {
                assert!(report.reasons.iter().any(|reason| {
                    reason.code == "invalid_value" && reason.fields == ["EMO_INSTAGRAM_PAGE_ID"]
                }));
            }
            assert!(
                !serde_json::to_string(&report)
                    .unwrap()
                    .contains("synthetic-secret-canary")
            );
        }
    }

    #[test]
    fn instagram_send_authorization_is_explicit_and_false_is_disabled() {
        let descriptor = channel("instagram").unwrap();
        let base = [
            ("EMO_INSTAGRAM_PAGE_ID", "page-1"),
            ("EMO_INSTAGRAM_ACCESS_TOKEN", "synthetic-secret-canary"),
            ("EMO_INSTAGRAM_ALLOWED_RECIPIENTS", "igsid-1"),
        ];
        let missing = FakeEnvironment::new(&base);
        let report = diagnose_channel(descriptor, &missing);
        assert_eq!(report.configured, ConfiguredState::Configured);
        assert!(
            !report
                .feature_readiness
                .iter()
                .find(|feature| feature.feature == "outbound_text")
                .unwrap()
                .ready
        );

        for value in ["0", "false", "FALSE"] {
            let mut values = base.to_vec();
            values.push(("EMO_INSTAGRAM_SEND_AUTHORIZED", value));
            let report = diagnose_channel(descriptor, &FakeEnvironment::new(&values));
            assert_eq!(report.configured, ConfiguredState::Configured);
            assert_eq!(report.authorized, "not_checked");
            assert!(
                !report
                    .feature_readiness
                    .iter()
                    .find(|feature| feature.feature == "outbound_text")
                    .unwrap()
                    .ready
            );
            assert!(
                !serde_json::to_string(&report)
                    .unwrap()
                    .contains("synthetic-secret-canary")
            );
        }
        for value in ["yes", "", " true"] {
            let mut values = base.to_vec();
            values.push(("EMO_INSTAGRAM_SEND_AUTHORIZED", value));
            let report = diagnose_channel(descriptor, &FakeEnvironment::new(&values));
            assert_eq!(report.configured, ConfiguredState::Invalid);
            assert!(report.reasons.iter().any(|reason| {
                reason.code == "invalid_value" && reason.fields == ["EMO_INSTAGRAM_SEND_AUTHORIZED"]
            }));
        }
    }

    #[test]
    fn instagram_inbound_only_readiness_is_explicit_and_secret_free() {
        let descriptor = channel("instagram").unwrap();
        let base = [
            ("EMO_INSTAGRAM_INBOUND_ENABLED", "true"),
            ("EMO_INSTAGRAM_APP_SECRET", "fixture-app-secret-canary"),
            ("EMO_INSTAGRAM_VERIFY_TOKEN", "fixture-verify-token-canary"),
            ("EMO_INSTAGRAM_INBOUND_ACCOUNT_IDS", "ig-account-1"),
        ];
        let report = diagnose_channel(descriptor, &FakeEnvironment::new(&base));
        assert_eq!(report.configured, ConfiguredState::Configured);
        let inbound = report
            .feature_readiness
            .iter()
            .find(|feature| feature.feature == "inbound_events")
            .unwrap();
        assert!(inbound.supported);
        assert!(!inbound.ready);
        assert_eq!(
            inbound.blocker,
            Some(emo_channel_instagram::INGRESS_BLOCKER)
        );

        let mut ingress_values = base.to_vec();
        ingress_values.push(("EMO_INSTAGRAM_INGRESS_CONFIGURED", "true"));
        ingress_values.push(("EMO_INSTAGRAM_ATTACHMENT_RECEIVE_AUTHORIZED", "true"));
        let report = diagnose_channel(descriptor, &FakeEnvironment::new(&ingress_values));
        assert_eq!(report.configured, ConfiguredState::Configured);
        let inbound = report
            .feature_readiness
            .iter()
            .find(|feature| feature.feature == "inbound_events")
            .unwrap();
        assert!(!inbound.ready);
        assert_eq!(
            inbound.blocker,
            Some(
                "Instagram inbound requires the webhook gateway token the daemon uses to authenticate the owner-controlled gateway"
            )
        );

        let mut ready_values = ingress_values;
        ready_values.push(("EMO_WEBHOOK_GATEWAY_TOKEN", "fixture-gateway-token-canary"));
        let report = diagnose_channel(descriptor, &FakeEnvironment::new(&ready_values));
        assert_eq!(report.configured, ConfiguredState::Configured);
        assert!(
            report
                .feature_readiness
                .iter()
                .find(|feature| feature.feature == "inbound_events")
                .unwrap()
                .ready
        );
        assert!(
            report
                .feature_readiness
                .iter()
                .find(|feature| feature.feature == "inbound_attachment_metadata")
                .unwrap()
                .ready
        );
        assert!(
            !report
                .feature_readiness
                .iter()
                .find(|feature| feature.feature == "outbound_text")
                .unwrap()
                .ready
        );
        let json = serde_json::to_string(&report).unwrap();
        assert!(!json.contains("fixture-app-secret-canary"));
        assert!(!json.contains("fixture-verify-token-canary"));
        assert!(!json.contains("fixture-gateway-token-canary"));
        assert!(!json.contains("ig-account-1"));
    }

    #[test]
    fn instagram_attachment_send_readiness_requires_the_send_root() {
        let descriptor = channel("instagram").unwrap();
        let base = [
            ("EMO_INSTAGRAM_PAGE_ID", "page-1"),
            ("EMO_INSTAGRAM_ACCESS_TOKEN", "synthetic-secret-canary"),
            ("EMO_INSTAGRAM_ALLOWED_RECIPIENTS", "igsid-1"),
            ("EMO_INSTAGRAM_SEND_AUTHORIZED", "true"),
            ("EMO_INSTAGRAM_ATTACHMENT_SEND_AUTHORIZED", "true"),
        ];
        let report = diagnose_channel(descriptor, &FakeEnvironment::new(&base));
        assert_eq!(report.configured, ConfiguredState::Configured);
        let attachment = report
            .feature_readiness
            .iter()
            .find(|feature| feature.feature == "outbound_attachment")
            .unwrap();
        assert!(!attachment.ready);
        assert_eq!(
            attachment.blocker,
            Some(
                "Instagram attachment sends require the send-root directory that bounds local file access"
            )
        );

        let mut with_send_root = base.to_vec();
        with_send_root.push(("EMO_SEND_ROOT", "/private/send-root"));
        let report = diagnose_channel(descriptor, &FakeEnvironment::new(&with_send_root));
        assert_eq!(report.configured, ConfiguredState::Configured);
        assert!(
            report
                .feature_readiness
                .iter()
                .find(|feature| feature.feature == "outbound_attachment")
                .unwrap()
                .ready
        );
        assert!(
            !serde_json::to_string(&report)
                .unwrap()
                .contains("synthetic-secret-canary")
        );
    }

    #[test]
    fn instagram_partial_modes_and_attachment_authorization_fail_closed() {
        let descriptor = channel("instagram").unwrap();
        for values in [
            vec![("EMO_INSTAGRAM_INBOUND_ENABLED", "true")],
            vec![
                ("EMO_INSTAGRAM_INBOUND_ENABLED", "false"),
                ("EMO_INSTAGRAM_APP_SECRET", "fixture-app-secret-canary"),
            ],
            vec![
                ("EMO_INSTAGRAM_PAGE_ID", "page-1"),
                ("EMO_INSTAGRAM_ACCESS_TOKEN", "fixture-token-canary"),
                ("EMO_INSTAGRAM_ALLOWED_RECIPIENTS", "igsid-1"),
                ("EMO_INSTAGRAM_SEND_AUTHORIZED", "false"),
                ("EMO_INSTAGRAM_ATTACHMENT_SEND_AUTHORIZED", "true"),
            ],
            vec![
                ("EMO_INSTAGRAM_INBOUND_ENABLED", "true"),
                ("EMO_INSTAGRAM_APP_SECRET", "fixture-app-secret-canary"),
                ("EMO_INSTAGRAM_VERIFY_TOKEN", "fixture-verify-token-canary"),
                ("EMO_INSTAGRAM_INBOUND_ACCOUNT_IDS", "ig-account-1"),
                ("EMO_INSTAGRAM_QUEUE_CAPACITY", "0"),
            ],
        ] {
            let report = diagnose_channel(descriptor, &FakeEnvironment::new(&values));
            assert_eq!(report.configured, ConfiguredState::Invalid, "{values:?}");
        }
    }

    #[test]
    fn googlechat_offline_validates_settings_without_opening_key_file() {
        let descriptor = channel("googlechat").unwrap();
        let partial = FakeEnvironment::new(&[("EMO_GOOGLE_CHAT_SPACES", "spaces/AAA")]);
        let report = diagnose_channel(descriptor, &partial);
        assert_eq!(report.configured, ConfiguredState::Invalid);
        assert_eq!(
            report.reasons[0].fields,
            ["EMO_GOOGLE_CHAT_SERVICE_ACCOUNT_FILE"]
        );

        let keyed = FakeEnvironment::new(&[
            (
                "EMO_GOOGLE_CHAT_SERVICE_ACCOUNT_FILE",
                "/nonexistent/private-key-canary.json",
            ),
            ("EMO_GOOGLE_CHAT_SPACES", "spaces/AAA"),
            ("EMO_GOOGLE_CHAT_POLL_INTERVAL_MS", "5000"),
        ]);
        let report = diagnose_channel(descriptor, &keyed);
        assert_eq!(report.configured, ConfiguredState::Configured);
        assert_eq!(report.authorized, "not_checked");
        assert!(
            !serde_json::to_string(&report)
                .unwrap()
                .contains("private-key-canary")
        );
    }

    #[test]
    fn matrix_registry_capabilities_match_the_adapter() {
        let descriptor = channel("matrix").unwrap();
        assert!(descriptor.official_api);
        assert_eq!(descriptor.display_name, "Matrix");
        assert_eq!(
            descriptor.capabilities,
            Capabilities {
                receive: true,
                send_text: true,
                send_file: false,
                download: false,
            }
        );
        assert_eq!(descriptor.default_mode, "receive_only");
    }

    #[test]
    fn matrix_offline_validation_never_inspects_the_access_token() {
        struct MatrixEnvironment;
        impl Environment for MatrixEnvironment {
            fn present(&self, name: &str) -> bool {
                matches!(
                    name,
                    "EMO_MATRIX_ACCESS_TOKEN" | "EMO_MATRIX_HOMESERVER" | "EMO_MATRIX_ROOMS"
                )
            }

            fn value(&self, name: &str) -> Option<OsString> {
                match name {
                    "EMO_MATRIX_ACCESS_TOKEN" => panic!("secret value requested for {name}"),
                    "EMO_MATRIX_HOMESERVER" => Some(OsString::from("https://matrix.example.org")),
                    "EMO_MATRIX_ROOMS" => Some(OsString::from("!room:example.org")),
                    _ => None,
                }
            }
        }
        let diagnostic = diagnose_channel(channel("matrix").unwrap(), &MatrixEnvironment);
        assert_eq!(diagnostic.configured, ConfiguredState::Configured);
        assert_eq!(diagnostic.authorized, "not_checked");
        assert_eq!(diagnostic.credential_refs.len(), 1);
        assert!(diagnostic.credential_refs[0].present);
        assert!(!diagnostic.credential_refs[0].value_inspected);
    }

    #[test]
    fn matrix_offline_validation_fails_closed_on_https_rooms_and_send_policy() {
        let invalid = FakeEnvironment::new(&[
            ("EMO_MATRIX_ACCESS_TOKEN", "synthetic-secret"),
            ("EMO_MATRIX_HOMESERVER", "http://matrix.example.org"),
            ("EMO_MATRIX_ROOMS", "!room:example.org"),
            ("EMO_MATRIX_SEND_ENABLED", "true"),
            ("EMO_MATRIX_SEND_ROOMS", "!other:example.org"),
        ]);
        let diagnostic = diagnose_channel(channel("matrix").unwrap(), &invalid);
        assert_eq!(diagnostic.configured, ConfiguredState::Invalid);
        assert!(
            diagnostic
                .reasons
                .iter()
                .any(|reason| reason.fields == ["EMO_MATRIX_HOMESERVER"])
        );
        assert!(
            diagnostic
                .reasons
                .iter()
                .any(|reason| reason.fields == ["EMO_MATRIX_SEND_ROOMS", "EMO_MATRIX_ROOMS"])
        );
        let json = serde_json::to_string(&diagnostic).unwrap();
        assert!(!json.contains("synthetic-secret"));
        assert!(!json.contains("matrix.example.org"));

        let missing_send_rooms = FakeEnvironment::new(&[
            ("EMO_MATRIX_ACCESS_TOKEN", "synthetic-secret"),
            ("EMO_MATRIX_HOMESERVER", "https://matrix.example.org"),
            ("EMO_MATRIX_ROOMS", "!room:example.org"),
            ("EMO_MATRIX_SEND_ENABLED", "true"),
        ]);
        let diagnostic = diagnose_channel(channel("matrix").unwrap(), &missing_send_rooms);
        assert_eq!(diagnostic.configured, ConfiguredState::Invalid);
        assert!(
            diagnostic
                .reasons
                .iter()
                .any(|reason| reason.fields == ["EMO_MATRIX_SEND_ROOMS"])
        );
    }

    #[test]
    fn mastodon_registry_capabilities_match_the_adapter() {
        let descriptor = channel("mastodon").unwrap();
        assert!(descriptor.official_api);
        assert_eq!(descriptor.display_name, "Mastodon");
        assert_eq!(
            descriptor.capabilities,
            Capabilities {
                receive: true,
                send_text: true,
                send_file: false,
                download: false,
            }
        );
        assert_eq!(descriptor.default_mode, "receive_only");
        assert_eq!(descriptor.target_format, "mention:<account_id>");
    }

    #[test]
    fn mastodon_offline_validates_partial_and_optional_settings() {
        let descriptor = channel("mastodon").unwrap();
        let optional_only = FakeEnvironment::new(&[("EMO_MASTODON_VISIBILITY", "direct")]);
        let report = diagnose_channel(descriptor, &optional_only);
        assert!(!report.enabled);
        assert_eq!(report.configured, ConfiguredState::NotConfigured);
        assert!(report.reasons.is_empty());

        let partial =
            FakeEnvironment::new(&[("EMO_MASTODON_BASE_URL", "https://mastodon.example")]);
        let report = diagnose_channel(descriptor, &partial);
        assert_eq!(report.configured, ConfiguredState::Invalid);
        assert_eq!(report.reasons[0].code, "partial_credential_pair");
        assert_eq!(
            report.reasons[0].fields,
            ["EMO_MASTODON_ACCESS_TOKEN", "EMO_MASTODON_BASE_URL"]
        );

        let configured = FakeEnvironment::new(&[
            ("EMO_MASTODON_BASE_URL", "https://mastodon.example"),
            ("EMO_MASTODON_ACCESS_TOKEN", "synthetic-token-canary"),
            ("EMO_MASTODON_ALLOW_SEND", "TRUE"),
            ("EMO_MASTODON_VISIBILITY", "direct"),
            ("EMO_MASTODON_ALLOWED_ACCOUNTS", "7,, 8"),
            ("EMO_MASTODON_POLL_INTERVAL_MS", "60000"),
        ]);
        let report = diagnose_channel(descriptor, &configured);
        assert_eq!(report.configured, ConfiguredState::Configured);
        assert_eq!(report.authorized, "not_checked");
        assert!(!report.credential_refs[0].value_inspected);
        assert!(
            !serde_json::to_string(&report)
                .unwrap()
                .contains("synthetic-token-canary")
        );

        for (field, value) in [
            ("EMO_MASTODON_BASE_URL", "http://private-canary.example"),
            ("EMO_MASTODON_BASE_URL", "https://mastodon.example/"),
            ("EMO_MASTODON_VISIBILITY", "followers"),
            ("EMO_MASTODON_ALLOWED_ACCOUNTS", "7,../8"),
            ("EMO_MASTODON_POLL_INTERVAL_MS", "999"),
        ] {
            let invalid = FakeEnvironment::new(&[
                ("EMO_MASTODON_BASE_URL", "https://mastodon.example"),
                ("EMO_MASTODON_ACCESS_TOKEN", "synthetic-token-canary"),
                (field, value),
            ]);
            let report = diagnose_channel(descriptor, &invalid);
            assert_eq!(report.configured, ConfiguredState::Invalid, "{field}");
            assert_eq!(
                report.reasons.last().unwrap().code,
                if field == "EMO_MASTODON_BASE_URL" {
                    "invalid_endpoint"
                } else {
                    "invalid_value"
                }
            );
            let serialized = serde_json::to_string(&report).unwrap();
            assert!(!serialized.contains("private-canary.example"));
            assert!(!serialized.contains("synthetic-token-canary"));
        }
    }

    #[test]
    fn messenger_registry_is_outbound_only_and_doctor_never_reads_the_token() {
        struct MessengerEnvironment;
        impl Environment for MessengerEnvironment {
            fn present(&self, name: &str) -> bool {
                matches!(
                    name,
                    "EMO_MESSENGER_PAGE_ACCESS_TOKEN"
                        | "EMO_MESSENGER_PAGE_ID"
                        | "EMO_MESSENGER_ALLOWED_PSIDS"
                        | "EMO_MESSENGER_SEND_AUTHORIZED"
                )
            }

            fn value(&self, name: &str) -> Option<OsString> {
                assert_ne!(name, "EMO_MESSENGER_PAGE_ACCESS_TOKEN");
                Some(OsString::from(match name {
                    "EMO_MESSENGER_PAGE_ID" => "123456789",
                    "EMO_MESSENGER_ALLOWED_PSIDS" => "111222333,444555666",
                    "EMO_MESSENGER_SEND_AUTHORIZED" => "true",
                    _ => return None,
                }))
            }
        }

        let descriptor = channel("messenger").unwrap();
        assert!(descriptor.official_api);
        assert_eq!(descriptor.default_mode, "outbound_only");
        assert_eq!(
            descriptor.capabilities,
            Capabilities {
                receive: false,
                send_text: true,
                send_file: false,
                download: false,
            }
        );
        let report = diagnose_channel(descriptor, &MessengerEnvironment);
        assert_eq!(report.configured, ConfiguredState::Configured);
        assert_eq!(report.authorized, "not_checked");
        assert!(report.credential_refs[0].present);
        assert!(!report.credential_refs[0].value_inspected);
        assert!(
            !serde_json::to_string(&report)
                .unwrap()
                .contains("111222333")
        );
    }

    #[test]
    fn messenger_offline_validation_matches_the_connector_gates() {
        let descriptor = channel("messenger").unwrap();
        for (page_id, allowlist, authorized) in [
            ("page-canary-invalid", "psid-canary-111", "true"),
            ("0", "psid-canary-222", "true"),
            ("987654321", "", "true"),
            ("987654321", "psid-canary-333,", "true"),
            ("987654321", "psid-canary-444,abc", "true"),
            ("987654321", "psid-canary-555", "false"),
        ] {
            let env = FakeEnvironment::new(&[
                ("EMO_MESSENGER_PAGE_ACCESS_TOKEN", "fixture-secret"),
                ("EMO_MESSENGER_PAGE_ID", page_id),
                ("EMO_MESSENGER_ALLOWED_PSIDS", allowlist),
                ("EMO_MESSENGER_SEND_AUTHORIZED", authorized),
            ]);
            let report = diagnose_channel(descriptor, &env);
            assert_eq!(report.configured, ConfiguredState::Invalid);
            assert!(
                report
                    .reasons
                    .iter()
                    .any(|reason| reason.code == "invalid_value")
            );
            let json = serde_json::to_string(&report).unwrap();
            assert!(!json.contains("fixture-secret"));
            assert!(!json.contains(page_id));
            if !allowlist.is_empty() {
                assert!(!json.contains(allowlist));
            }
        }
    }

    #[test]
    fn partial_pair_has_precise_reason_without_requesting_secret_value() {
        struct PresenceOnly;
        impl Environment for PresenceOnly {
            fn present(&self, name: &str) -> bool {
                name == "EMO_SLACK_APP_TOKEN"
            }
            fn value(&self, name: &str) -> Option<OsString> {
                panic!("secret value requested for {name}")
            }
        }
        let diagnostic = diagnose_channel(channel("slack").unwrap(), &PresenceOnly);
        assert_eq!(diagnostic.configured, ConfiguredState::Invalid);
        assert_eq!(diagnostic.reasons[0].code, "partial_credential_pair");
        assert_eq!(
            diagnostic.reasons[0].fields,
            ["EMO_SLACK_BOT_TOKEN", "EMO_SLACK_APP_TOKEN"]
        );
        assert!(diagnostic.credential_refs[0].present);
        assert!(
            diagnostic
                .credential_refs
                .iter()
                .all(|item| !item.value_inspected)
        );
    }

    #[test]
    fn partial_credential_pairs_cover_all_multi_field_channels() {
        for descriptor in CHANNELS
            .iter()
            .filter(|item| !item.credential_pairs.is_empty())
        {
            for (identifier, secret) in descriptor.credential_pairs {
                let identifier_only = FakeEnvironment::new(&[(identifier, "synthetic-id")]);
                let diagnostic = diagnose_channel(descriptor, &identifier_only);
                assert_eq!(diagnostic.configured, ConfiguredState::Invalid);
                assert_eq!(diagnostic.reasons[0].code, "partial_credential_pair");
                assert_eq!(diagnostic.reasons[0].fields, [*secret, *identifier]);

                let secret_only = FakeEnvironment::new(&[(secret, "synthetic-secret")]);
                let diagnostic = diagnose_channel(descriptor, &secret_only);
                assert_eq!(diagnostic.configured, ConfiguredState::Invalid);
                assert_eq!(diagnostic.reasons[0].code, "partial_credential_pair");
                assert_eq!(diagnostic.reasons[0].fields, [*identifier, *secret]);
            }
        }
    }

    #[test]
    fn credential_endpoint_overrides_fail_closed_to_official_hosts() {
        for (channel_id, identifier, secret, override_name) in [
            (
                "feishu",
                "EMO_FEISHU_APP_ID",
                "EMO_FEISHU_APP_SECRET",
                "EMO_FEISHU_DOMAIN",
            ),
            (
                "dingtalk",
                "EMO_DINGTALK_CLIENT_ID",
                "EMO_DINGTALK_CLIENT_SECRET",
                "EMO_DINGTALK_API_BASE",
            ),
            (
                "qq",
                "EMO_QQ_APP_ID",
                "EMO_QQ_CLIENT_SECRET",
                "EMO_QQ_API_BASE",
            ),
        ] {
            let env = FakeEnvironment::new(&[
                (identifier, "synthetic-id"),
                (secret, "synthetic-secret"),
                (override_name, "https://attacker.example"),
            ]);
            let diagnostic = diagnose_channel(channel(channel_id).unwrap(), &env);
            assert_eq!(diagnostic.configured, ConfiguredState::Invalid);
            assert!(
                diagnostic
                    .reasons
                    .iter()
                    .any(|reason| reason.code == "invalid_endpoint")
            );
            let json = serde_json::to_string(&diagnostic).unwrap();
            assert!(!json.contains("attacker.example"));
            assert!(!json.contains("synthetic-secret"));
        }
        let lark = FakeEnvironment::new(&[
            ("EMO_FEISHU_APP_ID", "synthetic-id"),
            ("EMO_FEISHU_APP_SECRET", "synthetic-secret"),
            ("EMO_FEISHU_DOMAIN", "https://open.larksuite.com"),
        ]);
        assert_eq!(
            diagnose_channel(channel("feishu").unwrap(), &lark).configured,
            ConfiguredState::Configured
        );
    }

    #[test]
    fn invalid_endpoint_is_reported_without_echoing_its_value() {
        let env = FakeEnvironment::new(&[
            ("EMO_WECOM_BOT_ID", "bot"),
            ("EMO_WECOM_BOT_SECRET", "do-not-read"),
            (
                "EMO_WECOM_WS_URL",
                "wss://attacker.example/path?secret=value",
            ),
        ]);
        let diagnostic = diagnose_channel(channel("wecom").unwrap(), &env);
        assert_eq!(diagnostic.reasons[0].code, "invalid_endpoint");
        let json = serde_json::to_string(&diagnostic).unwrap();
        assert!(!json.contains("attacker.example"));
        assert!(!json.contains("do-not-read"));
    }

    #[test]
    fn report_is_deterministic_and_offline_authorization_is_unknown() {
        let root = private_tempdir();
        let env = FakeEnvironment::new(&[]);
        let first = doctor_offline(root.path(), &env, &[]);
        let second = doctor_offline(root.path(), &env, &[]);
        assert_eq!(
            serde_json::to_vec(&first).unwrap(),
            serde_json::to_vec(&second).unwrap()
        );
        assert_eq!(
            first.exit_code, 2,
            "missing store is an explicit offline skip"
        );
        assert!(
            first
                .channels
                .iter()
                .all(|item| item.authorized == "not_checked")
        );
    }

    #[test]
    fn report_json_schema_keys_and_values_are_stable() {
        fn keys(value: &serde_json::Value) -> Vec<&str> {
            let object = value.as_object().unwrap();
            let mut keys = object.keys().map(String::as_str).collect::<Vec<_>>();
            keys.sort_unstable();
            keys
        }
        let root = private_tempdir();
        let report = doctor_offline(root.path(), &FakeEnvironment::new(&[]), &[]);
        let value = serde_json::to_value(report).unwrap();
        assert_eq!(
            keys(&value),
            [
                "channels",
                "checks",
                "exit_code",
                "mode",
                "schema_version",
                "status",
                "summary"
            ]
        );
        assert_eq!(value["schema_version"], 3);
        assert_eq!(value["summary"]["implemented"], 14);
        assert_eq!(value["summary"]["registry_total"], 14);
        assert_eq!(value["mode"], "offline");
        assert_eq!(value["status"], "warn");
        assert_eq!(value["exit_code"], 2);
        assert_eq!(
            keys(&value["summary"]),
            [
                "configured",
                "enabled",
                "implemented",
                "invalid",
                "not_configured",
                "registry_total"
            ]
        );
        assert_eq!(
            keys(&value["checks"][0]),
            ["evidence", "id", "reason", "status"]
        );
        let channel = &value["channels"][0];
        assert_eq!(
            keys(channel),
            [
                "authorized",
                "capabilities",
                "configured",
                "credential_refs",
                "display_name",
                "enabled",
                "feature_readiness",
                "id",
                "implemented",
                "reasons"
            ]
        );
        assert_eq!(
            keys(&channel["capabilities"]),
            ["download", "receive", "send_file", "send_text"]
        );
        assert_eq!(
            keys(&channel["credential_refs"][0]),
            ["name", "present", "value_inspected"]
        );
        assert_eq!(channel["credential_refs"][0]["value_inspected"], false);
        let reason = &value["checks"][1]["reason"];
        assert_eq!(keys(reason), ["code", "fields", "remediation"]);
    }

    #[test]
    fn exit_codes_distinguish_channels_warnings_and_local_invariants() {
        let root = private_tempdir();
        let empty = FakeEnvironment::new(&[]);
        assert_eq!(doctor_offline(root.path(), &empty, &[]).exit_code, 2);

        emo_store::FactStore::open(root.path().join("facts.db")).unwrap();
        assert_eq!(doctor_offline(root.path(), &empty, &[]).exit_code, 0);

        let partial = FakeEnvironment::new(&[("EMO_FEISHU_APP_ID", "cli_example")]);
        assert_eq!(doctor_offline(root.path(), &partial, &[]).exit_code, 1);

        let unknown = doctor_offline(root.path(), &empty, &["email".into()]);
        assert_eq!(unknown.exit_code, 1);
        assert_eq!(unknown.channels.len(), 1);
        assert!(!unknown.channels[0].implemented);
        assert_eq!(unknown.channels[0].reasons[0].code, "unknown_channel");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
            assert_eq!(doctor_offline(root.path(), &empty, &[]).exit_code, 3);
        }
    }

    #[test]
    fn schema_and_permission_failures_have_stable_reasons_without_values() {
        let root = private_tempdir();
        let env = FakeEnvironment::new(&[]);
        let database = root.path().join("facts.db");
        std::fs::write(&database, []).unwrap();
        let report = doctor_offline(root.path(), &env, &[]);
        assert_eq!(report.exit_code, 3);
        assert_eq!(
            report.checks[1].reason.as_ref().unwrap().code,
            "schema_unreadable"
        );
        std::fs::remove_file(&database).unwrap();

        let connection = rusqlite::Connection::open(&database).unwrap();
        connection
            .execute_batch("CREATE TABLE task_facts (id INTEGER, body TEXT);")
            .unwrap();
        drop(connection);
        let report = doctor_offline(root.path(), &env, &[]);
        assert_eq!(report.exit_code, 3);
        assert_eq!(
            report.checks[1].reason.as_ref().unwrap().code,
            "message_persistence_forbidden"
        );
        assert!(!serde_json::to_string(&report).unwrap().contains("body"));
        std::fs::remove_file(&database).unwrap();

        let connection = rusqlite::Connection::open(&database).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE task_facts (
                    id INTEGER, message_id TEXT, source TEXT, conversation_id TEXT,
                    sender_hash TEXT, direction TEXT, status TEXT, size INTEGER,
                    kind TEXT, unexpected_metadata TEXT
                );",
            )
            .unwrap();
        drop(connection);
        let report = doctor_offline(root.path(), &env, &[]);
        assert_eq!(report.exit_code, 3);
        assert_eq!(
            report.checks[1].reason.as_ref().unwrap().code,
            "schema_mismatch"
        );
        let json = serde_json::to_string(&report).unwrap();
        assert!(!json.contains("unexpected_metadata"));
        assert!(!json.contains("occurred_at"));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::create_dir_all(root.path().join("run")).unwrap();
            std::fs::set_permissions(
                root.path().join("run"),
                std::fs::Permissions::from_mode(0o755),
            )
            .unwrap();
            let report = doctor_offline(root.path(), &env, &[]);
            assert_eq!(
                report.checks[0].reason.as_ref().unwrap().code,
                "permission_too_open"
            );
        }
    }

    #[test]
    fn schema_audit_rejects_extra_tables_and_forbidden_columns() {
        let root = private_tempdir();
        let database = root.path().join("facts.db");
        drop(emo_store::FactStore::open(&database).unwrap());
        let connection = rusqlite::Connection::open(&database).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE raw_messages (id INTEGER PRIMARY KEY, body TEXT);
                 PRAGMA wal_checkpoint(TRUNCATE);",
            )
            .unwrap();
        drop(connection);
        let report = doctor_offline(root.path(), &FakeEnvironment::new(&[]), &[]);
        assert_eq!(report.exit_code, 3);
        assert_eq!(
            report.checks[1].reason.as_ref().unwrap().code,
            "message_persistence_forbidden"
        );
        assert!(
            !serde_json::to_string(&report)
                .unwrap()
                .contains("raw_messages")
        );

        let root = private_tempdir();
        let database = root.path().join("facts.db");
        drop(emo_store::FactStore::open(&database).unwrap());
        let connection = rusqlite::Connection::open(&database).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE unrelated_metadata (id INTEGER PRIMARY KEY);
                 PRAGMA wal_checkpoint(TRUNCATE);",
            )
            .unwrap();
        drop(connection);
        let report = doctor_offline(root.path(), &FakeEnvironment::new(&[]), &[]);
        assert_eq!(report.exit_code, 3);
        assert_eq!(
            report.checks[1].reason.as_ref().unwrap().code,
            "schema_mismatch"
        );
    }

    #[test]
    fn permissions_audit_checks_database_without_reading_or_mutating_it() {
        let root = private_tempdir();
        let database = root.path().join("facts.db");
        drop(emo_store::FactStore::open(&database).unwrap());
        let before = std::fs::read(&database).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&database, std::fs::Permissions::from_mode(0o666)).unwrap();
            let check = check_permissions(root.path());
            assert_eq!(check.status, CheckStatus::Fail);
            assert!(
                check
                    .evidence
                    .iter()
                    .any(|item| item == "facts_db: checked")
            );
            assert_eq!(std::fs::read(&database).unwrap(), before);
        }
    }

    #[test]
    fn offline_inspection_does_not_mutate_home_or_database() {
        let root = private_tempdir();
        let database = root.path().join("facts.db");
        emo_store::FactStore::open(&database).unwrap();
        let before = std::fs::read(&database).unwrap();
        let entries = || {
            let mut entries = std::fs::read_dir(root.path())
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect::<Vec<_>>();
            entries.sort();
            entries
        };
        let before_entries = entries();
        let report = doctor_offline(root.path(), &FakeEnvironment::new(&[]), &[]);
        assert_eq!(report.exit_code, 0);
        assert_eq!(std::fs::read(&database).unwrap(), before);
        assert_eq!(entries(), before_entries);
    }

    #[test]
    fn uncheckpointed_wal_is_skipped_without_creating_sidecars() {
        let root = private_tempdir();
        let database = root.path().join("facts.db");
        let connection = rusqlite::Connection::open(&database).unwrap();
        connection
            .pragma_update(None, "journal_mode", "WAL")
            .unwrap();
        connection
            .execute_batch("CREATE TABLE task_facts (id INTEGER);")
            .unwrap();
        assert!(root.path().join("facts.db-wal").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for path in [
                &database,
                &root.path().join("facts.db-wal"),
                &root.path().join("facts.db-shm"),
            ] {
                if path.exists() {
                    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
                }
            }
        }
        let entries = || {
            let mut entries = std::fs::read_dir(root.path())
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect::<Vec<_>>();
            entries.sort();
            entries
        };
        let before = entries();
        let report = doctor_offline(root.path(), &FakeEnvironment::new(&[]), &[]);
        assert_eq!(report.exit_code, 2);
        assert_eq!(report.checks[1].status, CheckStatus::Skipped);
        assert_eq!(
            report.checks[1].reason.as_ref().unwrap().code,
            "store_wal_pending"
        );
        assert_eq!(entries(), before);
    }

    #[test]
    fn selected_channels_keep_registry_order_and_unknowns_sort_last() {
        let root = private_tempdir();
        let selected = vec![
            "slack".into(),
            "feishu".into(),
            "email".into(),
            "feishu".into(),
        ];
        let report = doctor_offline(root.path(), &FakeEnvironment::new(&[]), &selected);
        let ids = report
            .channels
            .iter()
            .map(|item| item.id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(ids, ["feishu", "slack", "email"]);
        assert_eq!(report.summary.implemented, 2);
        assert_eq!(report.summary.registry_total, 14);
        assert_eq!(
            report.summary.implemented,
            report
                .channels
                .iter()
                .filter(|item| item.implemented)
                .count()
        );
        assert_eq!(report.summary.not_configured, 2);
    }

    #[test]
    fn wechat_poll_interval_matches_connector_bounds() {
        for value in [
            "0",
            "100",
            "249",
            "250",
            "60000",
            "60001",
            "18446744073709551615",
        ] {
            let env = FakeEnvironment::new(&[
                ("EMO_WECHAT_DESKTOP", "1"),
                ("EMO_WECHAT_DESKTOP_POLL_MS", value),
            ]);
            assert_eq!(
                diagnose_channel(channel("wechat").unwrap(), &env).configured,
                ConfiguredState::Configured,
                "connector clamps parseable poll value {value}"
            );
        }
        for value in ["", "-1", "abc", "1.5"] {
            let env = FakeEnvironment::new(&[
                ("EMO_WECHAT_DESKTOP", "1"),
                ("EMO_WECHAT_DESKTOP_POLL_MS", value),
            ]);
            assert_eq!(
                diagnose_channel(channel("wechat").unwrap(), &env).configured,
                ConfiguredState::Invalid,
                "connector rejects unparseable poll value {value}"
            );
        }
    }

    #[test]
    fn wechat_requires_an_explicit_enable_value() {
        for value in ["0", "false", "FALSE", "yes", ""] {
            let env = FakeEnvironment::new(&[("EMO_WECHAT_DESKTOP", value)]);
            let diagnostic = diagnose_channel(channel("wechat").unwrap(), &env);
            assert!(
                !diagnostic.enabled,
                "connector treats {value:?} as disabled"
            );
            assert_eq!(diagnostic.configured, ConfiguredState::NotConfigured);
            assert!(diagnostic.reasons.is_empty());
        }
        let optional_only =
            FakeEnvironment::new(&[("EMO_WECHAT_DESKTOP_APP_PATH", "/tmp/WeChat.app")]);
        let diagnostic = diagnose_channel(channel("wechat").unwrap(), &optional_only);
        assert!(!diagnostic.enabled);
        assert_eq!(diagnostic.configured, ConfiguredState::NotConfigured);
        assert!(diagnostic.reasons.is_empty());

        for value in ["1", "true", "TRUE"] {
            let env = FakeEnvironment::new(&[("EMO_WECHAT_DESKTOP", value)]);
            let diagnostic = diagnose_channel(channel("wechat").unwrap(), &env);
            assert!(diagnostic.enabled);
            assert_eq!(diagnostic.configured, ConfiguredState::Configured);
        }
    }

    #[test]
    fn discord_message_content_flag_matches_connector_values() {
        for (value, expected) in [
            ("0", ConfiguredState::Configured),
            ("1", ConfiguredState::Configured),
            ("true", ConfiguredState::Configured),
            ("TRUE", ConfiguredState::Configured),
            ("false", ConfiguredState::Configured),
            ("FALSE", ConfiguredState::Configured),
            ("yes", ConfiguredState::Invalid),
            ("", ConfiguredState::Invalid),
        ] {
            let env = FakeEnvironment::new(&[
                ("EMO_DISCORD_BOT_TOKEN", "do-not-read"),
                ("EMO_DISCORD_MESSAGE_CONTENT", value),
            ]);
            assert_eq!(
                diagnose_channel(channel("discord").unwrap(), &env).configured,
                expected,
                "unexpected validation for {value:?}"
            );
        }
    }
}
