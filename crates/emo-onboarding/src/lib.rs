//! Single source of truth for implemented channels and side-effect-free local
//! onboarding diagnostics.
//!
//! The registry describes implementation capability, not live authorization.
//! Offline checks never open a channel, start a process, or perform network I/O.
//! Offline checks never open a channel, start a process, or retain/emit
//! credential values. Email secrets receive only a redacted shape validation so
//! diagnostics fail closed exactly like daemon startup; other secret fields
//! remain presence-only and their values are never requested.
//! Secret fields are presence-only except where a channel has an explicit local
//! pure-validation contract; LINE validates credential shape without echoing it.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::Path;

use emo_core::SecretBytes;
use emo_core::config::{
    DINGTALK_ENDPOINT, FEISHU_ENDPOINT, OfficialEndpoint, QQ_API_ENDPOINT, QQ_TOKEN_ENDPOINT,
    WECHAT_KF_ENDPOINT, WECOM_ENDPOINT, WHATSAPP_GRAPH_ENDPOINT, parse_whatsapp_allowed_recipients,
    valid_whatsapp_account_id, valid_whatsapp_graph_version,
};
use serde::Serialize;

pub const DOCTOR_SCHEMA_VERSION: u32 = 2;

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
    WhatsAppPhoneNumberId,
    WhatsAppGraphVersion,
    WhatsAppAllowedRecipients,
    WhatsAppSendAuthorization,
    EmailConfirmationTtl,
    EmailPollMillis,
    EmailBoolean,
    EmailImapUsername,
    EmailSmtpUsername,
    EntraGuid,
    TeamsTenant,
    TeamsRegion,
    XUserId,
    XReadiness,
    XPollSeconds,
    XMaxResults,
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
    WeChatKfCorpId,
    WeChatKfCallbackToken,
    WeChatKfEncodingAesKey,
    WeChatKfOpenKfId,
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
        summary: "A configuration field has an invalid value.",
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
    ReasonMetadata {
        code: "desktop_operations_paused",
        remediation: "build_and_run_ax_probe",
        summary: "Personal WeChat desktop automation is paused and the AX connector is not loaded by the daemon, so the daemon reports no detection state; only the standalone probe observes AX structure. Offline doctor cannot check lock, Accessibility permission, app version, or AX tree.",
    },
    ReasonMetadata {
        code: "legacy_desktop_disabled",
        remediation: "configure_official_wechat_ilink",
        summary: "Legacy desktop WeChat mode is disabled and cannot satisfy official iLink configuration.",
    },
    ReasonMetadata {
        code: "email_not_configured",
        remediation: "configure_email_account_environment",
        summary: "Email is implemented but no account environment is configured.",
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
        name: "EMO_WECHAT_ILINK",
        required: false,
        secret: false,
        validation: Some(FieldValidation::WeChatOptIn),
    },
    ConfigField {
        name: "EMO_WECHAT_ILINK_TOKEN",
        // Optional: without the pair the daemon waits for `emo wechat login`.
        required: false,
        secret: true,
        validation: None,
    },
    ConfigField {
        name: "EMO_WECHAT_ILINK_USER_ID",
        required: false,
        secret: false,
        validation: Some(FieldValidation::NonEmpty),
    },
    ConfigField {
        name: "EMO_WECHAT_ILINK_BOT_ID",
        required: false,
        secret: false,
        validation: Some(FieldValidation::NonEmpty),
    },
    ConfigField {
        name: "EMO_WECHAT_ILINK_BASE_URL",
        required: false,
        secret: false,
        validation: Some(FieldValidation::NonEmpty),
    },
    ConfigField {
        name: "EMO_WECHAT_ILINK_ALLOWED_TARGETS",
        required: false,
        secret: false,
        validation: None,
    },
    ConfigField {
        name: "EMO_WECHAT_ILINK_POLL_TIMEOUT_MS",
        required: false,
        secret: false,
        validation: Some(FieldValidation::NonEmpty),
    },
    ConfigField {
        name: "EMO_WECHAT_ILINK_REQUEST_TIMEOUT_MS",
        required: false,
        secret: false,
        validation: Some(FieldValidation::NonEmpty),
    },
    ConfigField {
        name: "EMO_WECHAT_ILINK_SESSION_TTL_MS",
        required: false,
        secret: false,
        validation: Some(FieldValidation::NonEmpty),
    },
    ConfigField {
        name: "EMO_WECHAT_ILINK_ROUTE_TAG",
        required: false,
        secret: false,
        validation: Some(FieldValidation::NonEmpty),
    },
    // Kept as optional legacy diagnostics only; these fields do not load a daemon provider.
    ConfigField {
        name: "EMO_WECHAT_DESKTOP",
        required: false,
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

const EMAIL_FIELDS: &[ConfigField] = &[
    ConfigField {
        name: "EMO_EMAIL_ACCOUNTS",
        required: true,
        secret: false,
        validation: Some(FieldValidation::NonEmpty),
    },
    ConfigField {
        name: "EMO_EMAIL_IMAP_USERNAME",
        required: true,
        secret: false,
        validation: Some(FieldValidation::EmailImapUsername),
    },
    ConfigField {
        name: "EMO_EMAIL_SMTP_USERNAME",
        required: true,
        secret: false,
        validation: Some(FieldValidation::EmailSmtpUsername),
    },
    ConfigField {
        name: "EMO_EMAIL_ALLOW_ATTACHMENTS",
        required: false,
        secret: false,
        validation: Some(FieldValidation::EmailBoolean),
    },
    ConfigField {
        name: "EMO_EMAIL_ALLOW_BCC",
        required: false,
        secret: false,
        validation: Some(FieldValidation::EmailBoolean),
    },
    ConfigField {
        name: "EMO_EMAIL_CONFIRM_TTL_SECONDS",
        required: false,
        secret: false,
        validation: Some(FieldValidation::EmailConfirmationTtl),
    },
    ConfigField {
        name: "EMO_EMAIL_POLL_MS",
        required: false,
        secret: false,
        validation: Some(FieldValidation::EmailPollMillis),
    },
    ConfigField {
        name: "EMO_EMAIL_OAUTH_TOKEN_URL",
        required: false,
        secret: false,
        validation: None,
    },
    ConfigField {
        name: "EMO_EMAIL_OAUTH_CLIENT_ID",
        required: false,
        secret: true,
        validation: None,
    },
    ConfigField {
        name: "EMO_EMAIL_OAUTH_CLIENT_SECRET",
        required: false,
        secret: true,
        validation: None,
    },
    ConfigField {
        name: "EMO_EMAIL_OAUTH_SCOPE",
        required: false,
        secret: false,
        validation: None,
    },
];

const TEAMS_FIELDS: &[ConfigField] = &[
    ConfigField {
        name: "EMO_TEAMS_TENANT_ID",
        required: true,
        secret: false,
        validation: Some(FieldValidation::TeamsTenant),
    },
    ConfigField {
        name: "EMO_TEAMS_CLIENT_ID",
        required: true,
        secret: false,
        validation: Some(FieldValidation::EntraGuid),
    },
    ConfigField {
        name: "EMO_TEAMS_CLIENT_SECRET",
        required: true,
        secret: true,
        validation: None,
    },
    ConfigField {
        name: "EMO_TEAMS_REGION",
        required: false,
        secret: false,
        validation: Some(FieldValidation::TeamsRegion),
    },
    ConfigField {
        name: "EMO_TEAMS_TENANT_IN_PATH",
        required: false,
        secret: false,
        validation: Some(FieldValidation::Boolean),
    },
];

const X_FIELDS: &[ConfigField] = &[
    ConfigField {
        name: "EMO_X_ACCESS_TOKEN",
        required: true,
        secret: true,
        validation: None,
    },
    ConfigField {
        name: "EMO_X_USER_ID",
        required: true,
        secret: false,
        validation: Some(FieldValidation::XUserId),
    },
    ConfigField {
        name: "EMO_X_CLIENT_ID",
        required: false,
        secret: false,
        validation: None,
    },
    ConfigField {
        name: "EMO_X_REDIRECT_URI",
        required: false,
        secret: false,
        validation: None,
    },
    ConfigField {
        name: "EMO_X_READINESS",
        required: false,
        secret: false,
        validation: Some(FieldValidation::XReadiness),
    },
    ConfigField {
        name: "EMO_X_POLL_INTERVAL_SECONDS",
        required: false,
        secret: false,
        validation: Some(FieldValidation::XPollSeconds),
    },
    ConfigField {
        name: "EMO_X_MAX_RESULTS",
        required: false,
        secret: false,
        validation: Some(FieldValidation::XMaxResults),
    },
];

const LINE_FIELDS: &[ConfigField] = &[
    ConfigField {
        name: "EMO_LINE_CHANNEL_ACCESS_TOKEN",
        required: true,
        secret: true,
        validation: None,
    },
    ConfigField {
        name: "EMO_LINE_CHANNEL_SECRET",
        required: false,
        secret: true,
        validation: None,
    },
];

const WHATSAPP_FIELDS: &[ConfigField] = &[
    ConfigField {
        name: "EMO_WHATSAPP_ACCESS_TOKEN",
        required: true,
        secret: true,
        validation: None,
    },
    ConfigField {
        name: "EMO_WHATSAPP_PHONE_NUMBER_ID",
        required: true,
        secret: false,
        validation: Some(FieldValidation::WhatsAppPhoneNumberId),
    },
    ConfigField {
        name: "EMO_WHATSAPP_GRAPH_VERSION",
        required: false,
        secret: false,
        validation: Some(FieldValidation::WhatsAppGraphVersion),
    },
    ConfigField {
        name: "EMO_WHATSAPP_ALLOWED_RECIPIENTS",
        required: true,
        secret: false,
        validation: Some(FieldValidation::WhatsAppAllowedRecipients),
    },
    ConfigField {
        name: "EMO_WHATSAPP_SEND_AUTHORIZED",
        required: true,
        secret: false,
        validation: Some(FieldValidation::WhatsAppSendAuthorization),
    },
    ConfigField {
        name: "EMO_WHATSAPP_VERIFY_TOKEN",
        required: false,
        secret: true,
        validation: None,
    },
    ConfigField {
        name: "EMO_WHATSAPP_APP_SECRET",
        required: false,
        secret: true,
        validation: None,
    },
];

const FEISHU_ENDPOINTS: &[EndpointProfile] = &[EndpointProfile {
    id: "feishu",
    official_endpoint: FEISHU_ENDPOINT.default,
    override_var: Some("EMO_FEISHU_DOMAIN"),
    policy: Some(FEISHU_ENDPOINT),
}];

/// The official WeChat Customer Service fields.
///
/// Every value is read from the daemon's environment. The CorpSecret, the
/// callback `Token`, and the `EncodingAESKey` are credentials: they are never
/// logged, never written to disk, and never sent to a chat, an issue, or a
/// pull request.
const WECHAT_KF_FIELDS: &[ConfigField] = &[
    ConfigField {
        name: "EMO_WECHAT_KF_CORP_ID",
        required: true,
        secret: false,
        validation: Some(FieldValidation::WeChatKfCorpId),
    },
    ConfigField {
        name: "EMO_WECHAT_KF_CORP_SECRET",
        required: true,
        secret: true,
        validation: None,
    },
    ConfigField {
        name: "EMO_WECHAT_KF_CALLBACK_TOKEN",
        required: true,
        secret: true,
        validation: Some(FieldValidation::WeChatKfCallbackToken),
    },
    ConfigField {
        name: "EMO_WECHAT_KF_ENCODING_AES_KEY",
        required: true,
        secret: true,
        validation: Some(FieldValidation::WeChatKfEncodingAesKey),
    },
    ConfigField {
        name: "EMO_WECHAT_KF_OPEN_KF_ID",
        required: true,
        secret: false,
        validation: Some(FieldValidation::WeChatKfOpenKfId),
    },
];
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

const TEAMS_ENDPOINTS: &[EndpointProfile] = &[
    EndpointProfile {
        id: "teams-entra",
        official_endpoint: "https://login.microsoftonline.com",
        override_var: None,
        policy: None,
    },
    EndpointProfile {
        id: "teams-acs",
        official_endpoint: "https://amer.botapi.skype.com",
        override_var: None,
        policy: None,
    },
    EndpointProfile {
        id: "teams-signalr",
        official_endpoint: "wss://<instance>.service.signalr.net",
        override_var: None,
        policy: None,
    },
    EndpointProfile {
        id: "teams-rest",
        official_endpoint: "https://smba.trafficmanager.net",
        override_var: None,
        policy: None,
    },
];

const X_ENDPOINTS: &[EndpointProfile] = &[
    EndpointProfile {
        id: "x-api",
        official_endpoint: "https://api.x.com",
        override_var: None,
        policy: None,
    },
    EndpointProfile {
        id: "x-oauth-authorize",
        official_endpoint: "https://x.com/i/oauth2/authorize",
        override_var: None,
        policy: None,
    },
    EndpointProfile {
        id: "x-oauth-token",
        official_endpoint: "https://api.x.com/2/oauth2/token",
        override_var: None,
        policy: None,
    },
    EndpointProfile {
        id: "x-oauth-revoke",
        official_endpoint: "https://api.x.com/2/oauth2/revoke",
        override_var: None,
        policy: None,
    },
];

const LINE_ENDPOINTS: &[EndpointProfile] = &[EndpointProfile {
    id: "line-messaging-api",
    official_endpoint: "https://api.line.me",
    override_var: None,
    policy: None,
}];

/// Stable order is part of the CLI and JSON contract. Only implemented channels
/// belong here; mailboxes remain internal accounts of the single email channel.
/// Only channels present on the implementation branch belong here; the planned
/// email adapter does not.
const WHATSAPP_ENDPOINTS: &[EndpointProfile] = &[EndpointProfile {
    id: "whatsapp-cloud-graph",
    official_endpoint: WHATSAPP_GRAPH_ENDPOINT.default,
    override_var: None,
    policy: Some(WHATSAPP_GRAPH_ENDPOINT),
}];

/// The official WeChat Customer Service API host.
///
/// The host is not overridable: the official contract is the Tencent API, and
/// an operator-selected host would let a credential be sent somewhere else.
const WECHAT_KF_ENDPOINTS: &[EndpointProfile] = &[EndpointProfile {
    id: "wechat-kf-qyapi",
    official_endpoint: WECHAT_KF_ENDPOINT.default,
    override_var: None,
    policy: Some(WECHAT_KF_ENDPOINT),
}];

pub const CHANNELS: &[ChannelDescriptor] = &[
    ChannelDescriptor {
        id: "feishu",
        display_name: "飞书",
        official_api: true,
        capabilities: Capabilities {
            receive: true,
            send_text: true,
            send_file: false,
            download: false,
        },
        fields: FEISHU_FIELDS,
        credential_pairs: &[("EMO_FEISHU_APP_ID", "EMO_FEISHU_APP_SECRET")],
        endpoints: FEISHU_ENDPOINTS,
        authorizations: &[
            "im:message.p2p_msg:readonly",
            "im:message.group_at_msg:readonly",
            "im:message:send_as_bot",
        ],
        default_mode: "receive_only",
        target_format: "<chat_id>",
        docs_path: "docs/subsystems/emo-plugin-feishu.md",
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
        official_api: true,
        capabilities: Capabilities {
            receive: true,
            send_text: true,
            send_file: false,
            download: false,
        },
        fields: WECHAT_FIELDS,
        credential_pairs: &[("EMO_WECHAT_ILINK_TOKEN", "EMO_WECHAT_ILINK_USER_ID")],
        endpoints: &[],
        authorizations: &[
            "Owner-completed official QR authorization",
            "Tencent iLink/ClawBot beta entitlement",
            "Exact direct-user target allowlist and per-send approval",
        ],
        default_mode: "receive_only",
        target_format: "opaque direct user id",
        docs_path: "docs/subsystems/emo-channel-wechat-ilink.md",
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
        id: "email",
        display_name: "邮件",
        official_api: true,
        capabilities: Capabilities {
            receive: true,
            send_text: true,
            send_file: true,
            download: false,
        },
        fields: EMAIL_FIELDS,
        credential_pairs: &[],
        endpoints: &[],
        authorizations: &[
            "Environment-only account configuration; no credential values are inspected offline",
            "Per-account implicit-TLS IMAP/SMTP hosts and explicit OAuth2 or app-password mode",
            "Owner-controlled recipient allowlist for every To/Cc/Bcc recipient",
            "Live provider authorization and delivery remain not checked",
        ],
        default_mode: "receive_only",
        target_format: "email:prepare",
        docs_path: "docs/subsystems/emo-channel-email.md",
        reasons: REASON_METADATA,
    },
    ChannelDescriptor {
        id: "teams",
        display_name: "Microsoft Teams",
        official_api: true,
        capabilities: Capabilities {
            receive: true,
            send_text: true,
            send_file: false,
            download: false,
        },
        fields: TEAMS_FIELDS,
        credential_pairs: &[("EMO_TEAMS_CLIENT_ID", "EMO_TEAMS_CLIENT_SECRET")],
        endpoints: TEAMS_ENDPOINTS,
        authorizations: &[
            "Microsoft Entra app with client credentials and api.botframework.com/.default",
            "Teams agent/bot registration with ACS Socket Mode enabled (public preview)",
            "Tenant/team installation and bot permission to send messages",
        ],
        default_mode: "receive_only",
        target_format: "<official-service-url>|conversation:<conversation-id>",
        docs_path: "docs/subsystems/emo-channel-teams.md",
        reasons: REASON_METADATA,
    },
    ChannelDescriptor {
        id: "x",
        display_name: "X",
        official_api: true,
        capabilities: Capabilities {
            receive: true,
            send_text: true,
            send_file: false,
            download: false,
        },
        fields: X_FIELDS,
        credential_pairs: &[("EMO_X_ACCESS_TOKEN", "EMO_X_USER_ID")],
        endpoints: X_ENDPOINTS,
        authorizations: &["dm.read", "dm.write", "tweet.read", "users.read"],
        default_mode: "receive_only",
        target_format: "user:<participant_id> | conversation:<dm_conversation_id>",
        docs_path: "docs/subsystems/emo-channel-x.md",
        reasons: REASON_METADATA,
    },
    ChannelDescriptor {
        id: "line",
        display_name: "LINE",
        official_api: true,
        capabilities: Capabilities {
            receive: false,
            send_text: true,
            send_file: false,
            download: false,
        },
        fields: LINE_FIELDS,
        credential_pairs: &[],
        endpoints: LINE_ENDPOINTS,
        authorizations: &[
            "Official LINE provider and Messaging API channel",
            "Channel access token permitted to push to approved targets",
            "Target user, group, or room satisfies LINE delivery conditions",
            "Public webhook ingress remains blocked by owner policy",
        ],
        default_mode: "send_only",
        target_format: "user:U<userId> | group:C<groupId> | room:R<roomId>",
        docs_path: "docs/subsystems/emo-channel-line.md",
        reasons: REASON_METADATA,
    },
    ChannelDescriptor {
        id: "whatsapp",
        display_name: "WhatsApp Cloud",
        official_api: true,
        capabilities: Capabilities {
            receive: true,
            send_text: true,
            send_file: false,
            download: false,
        },
        fields: WHATSAPP_FIELDS,
        credential_pairs: &[("EMO_WHATSAPP_ACCESS_TOKEN", "EMO_WHATSAPP_PHONE_NUMBER_ID")],
        endpoints: WHATSAPP_ENDPOINTS,
        authorizations: &[
            "Meta Business portfolio and WhatsApp Business Account",
            "Business phone number registered to the WhatsApp Business Account",
            "Cloud API access token with messaging permission for the configured phone-number id",
            "Exact canonical recipients in the bounded EMO_WHATSAPP_ALLOWED_RECIPIENTS allowlist",
            "Explicit EMO_WHATSAPP_SEND_AUTHORIZED=true before any transport request",
            "Recipient opt-in and the customer-service window or an approved template",
            "Owner-operated public HTTPS gateway with Meta challenge, raw-body signature verification, and WABA messages subscription",
            "Private Unix-socket forwarding into emo with bounded memory-only processing",
            "A separate owner-started loopback gateway process (emo whatsapp gateway) that forwards untouched signed requests",
            "Recipient opt-in inside the 24-hour customer-service window, or an approved message template",
        ],
        default_mode: "receive_only",
        // The AI addresses a person by the scoped opaque contact reference it
        // learned from that person's inbound message. It never handles a
        // phone number; the daemon resolves the reference in memory.
        target_format: "opaque contact reference learned from a verified inbound message",
        docs_path: "docs/subsystems/emo-channel-whatsapp.md",
        reasons: REASON_METADATA,
    },
    ChannelDescriptor {
        id: "wechat-kf",
        display_name: "微信客服",
        official_api: true,
        capabilities: Capabilities {
            receive: true,
            send_text: true,
            send_file: false,
            download: false,
        },
        fields: WECHAT_KF_FIELDS,
        credential_pairs: &[
            ("EMO_WECHAT_KF_CORP_ID", "EMO_WECHAT_KF_CORP_SECRET"),
            (
                "EMO_WECHAT_KF_CALLBACK_TOKEN",
                "EMO_WECHAT_KF_ENCODING_AES_KEY",
            ),
        ],
        endpoints: WECHAT_KF_ENDPOINTS,
        authorizations: &[
            "A registered Enterprise WeChat account with a verified enterprise entity",
            "A WeChat Customer Service account (open_kfid) created by the enterprise",
            "The official callback URL, Token, and EncodingAESKey configured on that account",
            "An owner-operated public HTTPS gateway that forwards the untouched callback to emo's private Unix ingress",
            "Official qyapi.weixin.qq.com access for gettoken, kf/sync_msg, and kf/send_msg",
            "At most 5 outbound messages per customer within 48 hours of that customer's last message",
            "An explicit single-use owner approval for every outbound message, bound to the channel, the destination, and the body",
        ],
        default_mode: "receive_only",
        target_format: "opaque_<hex> per-person ref from the inbound message",
        docs_path: "docs/subsystems/emo-channel-wechat-kf.md",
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

/// Local environment access. Implementations must not call `value` for fields
/// marked `secret`; email diagnostics use [`Environment::validate_secret`] to
/// inspect only presence/shape and never receive the secret value.
/// Environment access for offline diagnostics. Secret fields are normally
/// existence-only; a channel may opt into a documented local pure-validation
/// contract such as LINE and must report those reads via `value_inspected`.
pub trait Environment {
    fn present(&self, name: &str) -> bool;
    fn value(&self, name: &str) -> Option<OsString>;

    /// Classify a secret without returning or retaining its bytes. The default
    /// preserves presence-only behavior for unrelated channel diagnostics.
    fn validate_secret(&self, name: &str) -> SecretValidation {
        if self.present(name) {
            SecretValidation::Valid
        } else {
            SecretValidation::Absent
        }
    }
}

/// Redacted result of inspecting a secret's environment representation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretValidation {
    Absent,
    Empty,
    Invalid,
    Valid,
}

impl SecretValidation {
    fn present(self) -> bool {
        !matches!(self, Self::Absent)
    }
}

/// Inspect only UTF-8 validity and emptiness/whitespace without copying the
/// value. The system environment path moves its owned representation into a
/// zeroizing owner before dropping it.
fn classify_secret(value: Option<&std::ffi::OsStr>) -> SecretValidation {
    let Some(value) = value else {
        return SecretValidation::Absent;
    };
    match value.to_str() {
        None => SecretValidation::Invalid,
        Some("") => SecretValidation::Empty,
        Some(value) if value.trim().is_empty() => SecretValidation::Invalid,
        Some(_) => SecretValidation::Valid,
    }
}

pub struct SystemEnvironment;

impl Environment for SystemEnvironment {
    fn present(&self, name: &str) -> bool {
        let Some(value) = std::env::var_os(name) else {
            return false;
        };
        drop(SecretBytes::new(value.into_encoded_bytes()));
        true
    }

    fn value(&self, name: &str) -> Option<OsString> {
        std::env::var_os(name)
    }

    fn validate_secret(&self, name: &str) -> SecretValidation {
        let Some(value) = std::env::var_os(name) else {
            return SecretValidation::Absent;
        };
        let validation = classify_secret(Some(value.as_os_str()));
        drop(SecretBytes::new(value.into_encoded_bytes()));
        validation
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct DiagnosticReason {
    pub code: &'static str,
    pub remediation: &'static str,
    pub fields: Vec<String>,
}

impl DiagnosticReason {
    fn new<I, S>(metadata: ReasonMetadata, fields: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            code: metadata.code,
            remediation: metadata.remediation,
            fields: fields.into_iter().map(Into::into).collect(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct CredentialReference {
    pub name: String,
    pub present: bool,
    pub value_inspected: bool,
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
        FieldValidation::VersionPrefix => emo_core::config::valid_supported_version_prefix(value),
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
        FieldValidation::WhatsAppPhoneNumberId => valid_whatsapp_account_id(value),
        FieldValidation::WhatsAppGraphVersion => valid_whatsapp_graph_version(value),
        FieldValidation::WhatsAppAllowedRecipients => {
            parse_whatsapp_allowed_recipients(value).is_some()
        }
        FieldValidation::WhatsAppSendAuthorization => {
            emo_core::config::parse_config_bool(value) == Some(true)
        }
        FieldValidation::WeChatKfCorpId => emo_channel_wechat_kf::config::valid_open_kfid(value),
        FieldValidation::WeChatKfCallbackToken => {
            emo_channel_wechat_kf::config::valid_callback_token(value)
        }
        FieldValidation::WeChatKfEncodingAesKey => {
            emo_channel_wechat_kf::config::valid_encoding_aes_key(value)
        }
        FieldValidation::WeChatKfOpenKfId => emo_channel_wechat_kf::config::valid_open_kfid(value),
        FieldValidation::EmailConfirmationTtl => value
            .parse::<u64>()
            .is_ok_and(|seconds| (1..=300).contains(&seconds)),
        FieldValidation::EmailPollMillis => value
            .parse::<u64>()
            .is_ok_and(|millis| (250..=300_000).contains(&millis)),
        FieldValidation::EmailBoolean => {
            emo_channel_email::config::parse_email_flag(value).is_some()
        }
        FieldValidation::EmailImapUsername => {
            emo_channel_email::transport::validate_imap_username(value).is_ok()
        }
        FieldValidation::EmailSmtpUsername => {
            emo_channel_email::transport::validate_smtp_username(value).is_ok()
        }
        FieldValidation::EntraGuid => emo_core::config::is_entra_guid(value),
        FieldValidation::TeamsTenant => emo_core::config::is_teams_tenant(value),
        FieldValidation::TeamsRegion => emo_core::config::TEAMS_REGIONS.contains(&value),
        FieldValidation::XUserId => {
            !value.is_empty()
                && value.len() <= 19
                && value.bytes().all(|byte| byte.is_ascii_digit())
        }
        FieldValidation::XReadiness => {
            matches!(
                value,
                "" | "implemented_but_unverified" | "missing_entitlement" | "live_verified"
            )
        }
        FieldValidation::XPollSeconds => value
            .trim()
            .parse::<u64>()
            .is_ok_and(|seconds| (180..=3_600).contains(&seconds)),
        FieldValidation::XMaxResults => value
            .trim()
            .parse::<usize>()
            .is_ok_and(|results| (1..=100).contains(&results)),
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

fn diagnose_channel_fields(
    descriptor: &ChannelDescriptor,
    environment: &dyn Environment,
) -> ChannelDiagnostic {
    let enabled = if descriptor.id == "wechat" {
        ["EMO_WECHAT_ILINK", "EMO_WECHAT_DESKTOP"]
            .iter()
            .any(|name| {
                environment
                    .value(name)
                    .as_deref()
                    .and_then(std::ffi::OsStr::to_str)
                    .and_then(emo_core::config::parse_config_bool)
                    == Some(true)
            })
    } else if let Some(opt_in) = descriptor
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
    } else if descriptor.id == "email" {
        environment
            .value(emo_channel_email::ENV_ACCOUNTS)
            .is_some_and(|raw| raw.to_str().is_none_or(|value| !value.trim().is_empty()))
    } else {
        descriptor.fields.iter().any(|field| {
            environment.present(field.name)
                && (field.required
                    || matches!(
                        descriptor.id,
                        "googlechat" | "teams" | "matrix" | "x" | "line" | "whatsapp"
                    ))
        })
    };
    let line_credentials = if descriptor.id == "line" && enabled {
        let read_present = |name| {
            environment
                .present(name)
                .then(|| environment.value(name))
                .flatten()
        };
        Some((
            read_present(emo_channel_line::LINE_ACCESS_TOKEN_ENV),
            read_present(emo_channel_line::LINE_CHANNEL_SECRET_ENV),
        ))
    } else {
        None
    };
    let credential_refs = descriptor
        .fields
        .iter()
        .filter(|field| field.secret)
        .map(|field| CredentialReference {
            name: field.name.to_owned(),
            present: environment.present(field.name),
            value_inspected: descriptor.id == "line" && environment.present(field.name),
        })
        .collect();
    let mut reasons = Vec::new();
    if enabled {
        if let Some((access_token, channel_secret)) = &line_credentials
            && emo_channel_line::validate_credentials(
                access_token.as_deref(),
                channel_secret.as_deref(),
            )
            .is_err()
        {
            reasons.push(DiagnosticReason::new(
                reason("invalid_value"),
                descriptor
                    .fields
                    .iter()
                    .filter(|field| field.secret && environment.present(field.name))
                    .map(|field| field.name)
                    .collect::<Vec<&'static str>>(),
            ));
        }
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
        if descriptor.id == "teams" {
            let value = |field| {
                environment
                    .value(field)
                    .and_then(|value| value.into_string().ok())
            };
            if value("EMO_TEAMS_TENANT_IN_PATH")
                .as_deref()
                .and_then(emo_core::config::parse_config_bool)
                == Some(true)
                && value("EMO_TEAMS_TENANT_ID")
                    .is_some_and(|tenant| tenant.eq_ignore_ascii_case("botframework.com"))
            {
                reasons.push(DiagnosticReason::new(
                    reason("invalid_value"),
                    vec!["EMO_TEAMS_TENANT_IN_PATH", "EMO_TEAMS_TENANT_ID"],
                ));
            }
        }
        if descriptor.id == "matrix" {
            validate_matrix_relationships(environment, &mut reasons);
        }
    }
    let configured = if !enabled {
        ConfiguredState::NotConfigured
    } else if reasons.is_empty() {
        ConfiguredState::Configured
    } else {
        ConfiguredState::Invalid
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
    }
}

/// Official WeChat iLink credentials are optional: with neither set, the
/// daemon loads the channel idle and waits for `emo wechat login`. A half-set
/// pair, or a bot id without the pair, is fatal at daemon start, so offline
/// doctor reports it too. Values are never read, only presence.
fn diagnose_wechat_login_route(environment: &dyn Environment, reasons: &mut Vec<DiagnosticReason>) {
    const TOKEN: &str = "EMO_WECHAT_ILINK_TOKEN";
    const USER_ID: &str = "EMO_WECHAT_ILINK_USER_ID";
    const BOT_ID: &str = "EMO_WECHAT_ILINK_BOT_ID";
    let fields: Option<Vec<&'static str>> = match (
        environment.present(TOKEN),
        environment.present(USER_ID),
        environment.present(BOT_ID),
    ) {
        (true, false, _) => Some(vec![USER_ID, TOKEN]),
        (false, true, _) => Some(vec![TOKEN, USER_ID]),
        (false, false, true) => Some(vec![TOKEN, USER_ID, BOT_ID]),
        _ => None,
    };
    if let Some(fields) = fields {
        reasons.push(DiagnosticReason::new(
            reason("partial_credential_pair"),
            fields,
        ));
    }
}

fn diagnose_channel(
    descriptor: &ChannelDescriptor,
    environment: &dyn Environment,
) -> ChannelDiagnostic {
    let mut diagnostic = diagnose_channel_fields(descriptor, environment);
    if descriptor.id == "wechat"
        && diagnostic.enabled
        && environment
            .value("EMO_WECHAT_ILINK")
            .as_deref()
            .and_then(std::ffi::OsStr::to_str)
            .and_then(emo_core::config::parse_config_bool)
            != Some(true)
    {
        diagnostic.reasons.push(DiagnosticReason::new(
            reason("legacy_desktop_disabled"),
            ["EMO_WECHAT_ILINK", "EMO_WECHAT_DESKTOP"],
        ));
    }
    if descriptor.id == "wechat" && diagnostic.enabled {
        diagnose_wechat_login_route(environment, &mut diagnostic.reasons);
        diagnostic.configured = if diagnostic.reasons.is_empty() {
            ConfiguredState::Configured
        } else {
            ConfiguredState::Invalid
        };
    }
    if descriptor.id == "email" {
        diagnose_email_accounts(environment, &mut diagnostic);
        diagnostic.configured = if !diagnostic.enabled {
            ConfiguredState::NotConfigured
        } else if diagnostic.reasons.is_empty() {
            ConfiguredState::Configured
        } else {
            ConfiguredState::Invalid
        };
    }
    diagnostic
}

fn email_global_setting<T: Default>(
    environment: &dyn Environment,
    diagnostic: &mut ChannelDiagnostic,
    name: &str,
    parse: impl FnOnce(Option<&str>) -> emo_core::EmoResult<T>,
) -> T {
    let raw = environment.value(name);
    let value = match raw.as_ref().and_then(|value| value.to_str()) {
        Some(value) => Some(value),
        None if raw.is_some() => {
            diagnostic
                .reasons
                .push(DiagnosticReason::new(reason("invalid_value"), [name]));
            return T::default();
        }
        None => None,
    };
    parse(value).unwrap_or_else(|_| {
        diagnostic
            .reasons
            .push(DiagnosticReason::new(reason("invalid_value"), [name]));
        T::default()
    })
}

fn diagnose_email_accounts(environment: &dyn Environment, diagnostic: &mut ChannelDiagnostic) {
    use emo_channel_email::config::{
        EmailAccount, EmailConfig, account_env_prefix, parse_account_list, parse_email_flag,
        parse_global_duration, parse_global_flag, parse_watched_folders, validate_account_id,
        validate_auth_mode, validate_from_identity, validate_watched_folders,
    };
    use emo_channel_email::transport::{AuthCredentials, Endpoint, validate_oauth_token_url};

    const ACCOUNTS: &str = "EMO_EMAIL_ACCOUNTS";
    if !diagnostic.enabled {
        diagnostic.reasons.push(DiagnosticReason::new(
            reason("email_not_configured"),
            [ACCOUNTS],
        ));
        return;
    }

    let Some(raw_accounts) = environment.value(ACCOUNTS) else {
        return;
    };
    let Some(accounts) = raw_accounts.to_str() else {
        diagnostic
            .reasons
            .push(DiagnosticReason::new(reason("invalid_value"), [ACCOUNTS]));
        return;
    };
    let account_ids = match parse_account_list(accounts) {
        Ok(account_ids) => account_ids,
        Err(_) => {
            diagnostic
                .reasons
                .push(DiagnosticReason::new(reason("invalid_value"), [ACCOUNTS]));
            return;
        }
    };

    let oauth_selected = account_ids.iter().any(|account_id| {
        let prefix = account_env_prefix(account_id);
        environment
            .value(&format!("EMO_EMAIL_ACCOUNT_{prefix}_AUTH_MODE"))
            .is_some_and(|raw| raw.to_str() == Some("oauth2"))
    });
    let mut prefixes = BTreeSet::new();
    let mut parsed = Vec::with_capacity(account_ids.len());
    let mut collision = false;
    for account_id in &account_ids {
        let prefix = account_env_prefix(account_id);
        collision |= !prefixes.insert(prefix.clone());
        if validate_account_id(account_id).is_err() {
            diagnostic
                .reasons
                .push(DiagnosticReason::new(reason("invalid_value"), [ACCOUNTS]));
        }
        parsed.push(prefix);
    }
    if collision {
        diagnostic
            .reasons
            .push(DiagnosticReason::new(reason("invalid_value"), [ACCOUNTS]));
        return;
    }

    let mut config = EmailConfig {
        allow_attachments: email_global_setting(
            environment,
            diagnostic,
            emo_channel_email::ENV_ALLOW_ATTACHMENTS,
            |value| parse_global_flag(emo_channel_email::ENV_ALLOW_ATTACHMENTS, value),
        ),
        allow_bcc: email_global_setting(
            environment,
            diagnostic,
            emo_channel_email::ENV_ALLOW_BCC,
            |value| parse_global_flag(emo_channel_email::ENV_ALLOW_BCC, value),
        ),
        confirmation_ttl: email_global_setting(
            environment,
            diagnostic,
            emo_channel_email::ENV_CONFIRM_TTL,
            |value| {
                parse_global_duration(
                    emo_channel_email::ENV_CONFIRM_TTL,
                    value,
                    120,
                    1,
                    300,
                    std::time::Duration::from_secs(1),
                )
            },
        ),
        poll_interval: email_global_setting(
            environment,
            diagnostic,
            emo_channel_email::ENV_POLL_MS,
            |value| {
                parse_global_duration(
                    emo_channel_email::ENV_POLL_MS,
                    value,
                    30_000,
                    250,
                    300_000,
                    std::time::Duration::from_millis(1),
                )
            },
        ),
        ..EmailConfig::default()
    };
    let mut default_identities = 0_usize;
    for (account_id, prefix) in account_ids.into_iter().zip(parsed) {
        let mut account_config_valid = true;
        for (suffix, secret) in [
            ("IMAP_HOST", false),
            ("SMTP_HOST", false),
            ("AUTH_MODE", false),
            ("CREDENTIAL", true),
            ("FROM", false),
        ] {
            let name = format!("EMO_EMAIL_ACCOUNT_{prefix}_{suffix}");
            if secret {
                let validation = environment.validate_secret(&name);
                diagnostic.credential_refs.push(CredentialReference {
                    name: name.clone(),
                    present: validation.present(),
                    value_inspected: validation.present(),
                });
                match validation {
                    SecretValidation::Absent => {
                        diagnostic
                            .reasons
                            .push(DiagnosticReason::new(reason("missing_field"), [name]));
                        account_config_valid = false;
                    }
                    SecretValidation::Empty | SecretValidation::Invalid => {
                        diagnostic
                            .reasons
                            .push(DiagnosticReason::new(reason("invalid_value"), [name]));
                        account_config_valid = false;
                    }
                    SecretValidation::Valid => {}
                }
                continue;
            }
            if !environment.present(&name) {
                diagnostic
                    .reasons
                    .push(DiagnosticReason::new(reason("missing_field"), [name]));
                account_config_valid = false;
                continue;
            }
            let value = environment
                .value(&name)
                .and_then(|raw| raw.to_str().map(str::to_owned));
            let valid = match suffix {
                "AUTH_MODE" => value
                    .as_deref()
                    .is_some_and(|value| validate_auth_mode(value).is_ok()),
                "FROM" => value
                    .as_deref()
                    .is_some_and(|value| validate_from_identity(value).is_ok()),
                _ => value
                    .as_deref()
                    .is_some_and(|value| !value.trim().is_empty()),
            };
            if !valid {
                diagnostic
                    .reasons
                    .push(DiagnosticReason::new(reason("invalid_value"), [name]));
                account_config_valid = false;
            }
        }

        let default_name = format!("EMO_EMAIL_ACCOUNT_{prefix}_DEFAULT_IDENTITY");
        let default_identity = match environment.value(&default_name) {
            None => false,
            Some(raw) => raw.to_str().and_then(parse_email_flag).unwrap_or_else(|| {
                diagnostic.reasons.push(DiagnosticReason::new(
                    reason("invalid_value"),
                    [default_name],
                ));
                account_config_valid = false;
                false
            }),
        };
        default_identities += usize::from(default_identity);

        let folders_name = format!("EMO_EMAIL_ACCOUNT_{prefix}_WATCH_FOLDERS");
        let watched_folders = environment
            .value(&folders_name)
            .map(|raw| match raw.to_str() {
                Some(value) => parse_watched_folders(value),
                None => {
                    diagnostic.reasons.push(DiagnosticReason::new(
                        reason("invalid_value"),
                        [folders_name.clone()],
                    ));
                    account_config_valid = false;
                    Vec::new()
                }
            })
            .unwrap_or_else(|| vec!["INBOX".to_owned()]);
        if validate_watched_folders(&watched_folders).is_err() {
            diagnostic.reasons.push(DiagnosticReason::new(
                reason("invalid_value"),
                [folders_name],
            ));
            account_config_valid = false;
        }

        if account_config_valid {
            let imap_host = environment
                .value(&format!("EMO_EMAIL_ACCOUNT_{prefix}_IMAP_HOST"))
                .and_then(|raw| raw.to_str().map(str::to_owned))
                .unwrap_or_default();
            let smtp_host = environment
                .value(&format!("EMO_EMAIL_ACCOUNT_{prefix}_SMTP_HOST"))
                .and_then(|raw| raw.to_str().map(str::to_owned))
                .unwrap_or_default();
            let auth_mode = environment
                .value(&format!("EMO_EMAIL_ACCOUNT_{prefix}_AUTH_MODE"))
                .and_then(|raw| raw.to_str().map(str::to_owned))
                .unwrap_or_default();
            let from = environment
                .value(&format!("EMO_EMAIL_ACCOUNT_{prefix}_FROM"))
                .and_then(|raw| raw.to_str().map(str::to_owned))
                .unwrap_or_default();
            // The placeholder is never read from the environment or exposed; it
            // only lets the shared pure validator check the account shape.
            let credential = SecretBytes::from_text("offline-presence-only");
            let credentials = match auth_mode.as_str() {
                "oauth2" => AuthCredentials::OAuth2(credential),
                "app_password" => AuthCredentials::AppPassword(credential),
                _ => unreachable!("validated email auth mode"),
            };
            config.accounts.push(EmailAccount {
                account_id: account_id.to_owned(),
                imap: Endpoint {
                    host: imap_host,
                    port: 993,
                    implicit_tls: true,
                },
                smtp: Endpoint {
                    host: smtp_host,
                    port: 465,
                    implicit_tls: true,
                },
                credentials,
                from,
                watched_folders,
                default_identity,
                external_recipients: BTreeSet::new(),
            });
        }
    }
    if default_identities > 1 {
        diagnostic.reasons.push(DiagnosticReason::new(
            reason("invalid_value"),
            ["EMO_EMAIL_ACCOUNTS"],
        ));
    }
    if config.validate().is_err() {
        diagnostic
            .reasons
            .push(DiagnosticReason::new(reason("invalid_value"), [ACCOUNTS]));
    }

    if oauth_selected {
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum TokenUrl {
            Absent,
            Configured,
            Invalid,
        }

        let token_url = environment.value("EMO_EMAIL_OAUTH_TOKEN_URL");
        let token_url_state = match token_url.as_ref().and_then(|raw| raw.to_str()) {
            None if token_url.is_some() => {
                diagnostic.reasons.push(DiagnosticReason::new(
                    reason("invalid_value"),
                    ["EMO_EMAIL_OAUTH_TOKEN_URL"],
                ));
                TokenUrl::Invalid
            }
            None => TokenUrl::Absent,
            Some(value) if value.trim().is_empty() => TokenUrl::Absent,
            Some(value) if validate_oauth_token_url(value).is_ok() => TokenUrl::Configured,
            Some(_) => {
                diagnostic.reasons.push(DiagnosticReason::new(
                    reason("invalid_value"),
                    ["EMO_EMAIL_OAUTH_TOKEN_URL"],
                ));
                TokenUrl::Invalid
            }
        };

        let client_id = environment.validate_secret("EMO_EMAIL_OAUTH_CLIENT_ID");
        let client_secret = environment.validate_secret("EMO_EMAIL_OAUTH_CLIENT_SECRET");
        for (name, validation) in [
            ("EMO_EMAIL_OAUTH_CLIENT_ID", client_id),
            ("EMO_EMAIL_OAUTH_CLIENT_SECRET", client_secret),
        ] {
            if let Some(reference) = diagnostic
                .credential_refs
                .iter_mut()
                .find(|reference| reference.name == name)
            {
                reference.value_inspected = validation.present();
            }
        }
        for (name, validation) in [
            ("EMO_EMAIL_OAUTH_CLIENT_ID", client_id),
            ("EMO_EMAIL_OAUTH_CLIENT_SECRET", client_secret),
        ] {
            if matches!(
                validation,
                SecretValidation::Empty | SecretValidation::Invalid
            ) {
                diagnostic
                    .reasons
                    .push(DiagnosticReason::new(reason("invalid_value"), [name]));
            }
        }

        if token_url_state == TokenUrl::Configured && client_id == SecretValidation::Absent {
            diagnostic.reasons.push(DiagnosticReason::new(
                reason("missing_field"),
                ["EMO_EMAIL_OAUTH_CLIENT_ID"],
            ));
        }
        if token_url_state == TokenUrl::Absent
            && (client_id == SecretValidation::Valid || client_secret == SecretValidation::Valid)
        {
            diagnostic.reasons.push(DiagnosticReason::new(
                reason("invalid_value"),
                ["EMO_EMAIL_OAUTH_TOKEN_URL"],
            ));
        }
        if environment
            .value("EMO_EMAIL_OAUTH_SCOPE")
            .is_some_and(|raw| raw.to_str().is_none())
        {
            diagnostic.reasons.push(DiagnosticReason::new(
                reason("invalid_value"),
                ["EMO_EMAIL_OAUTH_SCOPE"],
            ));
        }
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
        (root.join("run/x-poll-cursor.json"), "x_poll_cursor"),
        (root.join("run/x-poll-cursor.json.tmp"), "x_poll_cursor_tmp"),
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
            .then(|| DiagnosticReason::new(reason("permission_too_open"), Vec::<&str>::new())),
        evidence,
    }
}

fn check_schema(root: &Path) -> Check {
    let database = root.join("facts.db");
    if !database.exists() {
        return Check {
            id: "no_message_persistence",
            status: CheckStatus::Skipped,
            reason: Some(DiagnosticReason::new(
                reason("store_missing"),
                Vec::<&str>::new(),
            )),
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
                Vec::<&str>::new(),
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
                Vec::<&str>::new(),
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
                Vec::<&str>::new(),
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
                Vec::<&str>::new(),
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
        reason: reason.map(|metadata| DiagnosticReason::new(metadata, Vec::<&str>::new())),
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
        reasons: vec![DiagnosticReason::new(
            reason("unknown_channel"),
            Vec::<&str>::new(),
        )],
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

    #[cfg(unix)]
    use std::os::unix::ffi::OsStringExt;

    #[derive(Clone)]
    struct FakeEnvironment(BTreeMap<String, OsString>);

    impl FakeEnvironment {
        fn new(values: &[(&str, &str)]) -> Self {
            Self(
                values
                    .iter()
                    .map(|(name, value)| ((*name).to_owned(), OsString::from(value)))
                    .collect(),
            )
        }

        fn set(&mut self, name: &str, value: &str) {
            self.0.insert(name.to_owned(), OsString::from(value));
        }

        fn set_os(&mut self, name: &str, value: OsString) {
            self.0.insert(name.to_owned(), value);
        }

        fn remove(&mut self, name: &str) {
            self.0.remove(name);
        }
    }

    impl Environment for FakeEnvironment {
        fn present(&self, name: &str) -> bool {
            self.0.contains_key(name)
        }

        fn value(&self, name: &str) -> Option<OsString> {
            self.0.get(name).cloned()
        }

        fn validate_secret(&self, name: &str) -> SecretValidation {
            classify_secret(self.0.get(name).map(OsString::as_os_str))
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

    fn email_environment_for_account(account_id: &str) -> FakeEnvironment {
        let prefix = emo_channel_email::config::account_env_prefix(account_id);
        let mut environment = FakeEnvironment::new(&[
            ("EMO_EMAIL_ACCOUNTS", account_id),
            ("EMO_EMAIL_IMAP_USERNAME", "imap-user"),
            ("EMO_EMAIL_SMTP_USERNAME", "smtp-user"),
        ]);
        for (suffix, value) in [
            ("IMAP_HOST", "imap.example.test"),
            ("SMTP_HOST", "smtp.example.test"),
            ("AUTH_MODE", "app_password"),
            ("CREDENTIAL", "credential-canary"),
            ("FROM", "owner@example.test"),
        ] {
            environment.set(&format!("EMO_EMAIL_ACCOUNT_{prefix}_{suffix}"), value);
        }
        environment
    }

    fn valid_email_environment() -> FakeEnvironment {
        email_environment_for_account("work")
    }

    fn assert_email_reason(diagnostic: &ChannelDiagnostic, code: &str, field: &str) {
        assert!(
            diagnostic
                .reasons
                .iter()
                .any(|reason| { reason.code == code && reason.fields == [field.to_owned()] }),
            "missing {code} reason for {field}: {:?}",
            diagnostic.reasons
        );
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
                "email",
                "teams",
                "x",
                "line",
                "whatsapp",
                "wechat-kf"
            ]
        );
        assert!(channel("email").is_some());
        assert_eq!(channel("email").unwrap().display_name, "邮件");
        assert!(channel("discord").is_some());
        for descriptor in CHANNELS {
            assert!(!descriptor.fields.is_empty());
            let expected_mode = match descriptor.id {
                "line" | "viber" => "send_only",
                "whatsapp" => "receive_only",
                "messenger" => "outbound_only",
                "wechat" => "receive_only",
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
    fn email_offline_readiness_is_actionable_and_secret_values_stay_redacted() {
        let descriptor = channel("email").unwrap();
        let empty = diagnose_channel(descriptor, &FakeEnvironment::new(&[]));
        assert!(empty.implemented);
        assert!(!empty.enabled);
        assert_eq!(empty.configured, ConfiguredState::NotConfigured);
        assert_eq!(empty.reasons[0].code, "email_not_configured");
        assert_eq!(
            empty.reasons[0].remediation,
            "configure_email_account_environment"
        );
        assert_eq!(
            empty.reasons[0].fields,
            vec!["EMO_EMAIL_ACCOUNTS".to_owned()]
        );

        struct PresenceOnlySecrets<'a>(&'a FakeEnvironment);
        impl Environment for PresenceOnlySecrets<'_> {
            fn present(&self, name: &str) -> bool {
                self.0.present(name)
            }

            fn value(&self, name: &str) -> Option<OsString> {
                assert!(
                    !name.ends_with("_CREDENTIAL")
                        && name != "EMO_EMAIL_OAUTH_CLIENT_ID"
                        && name != "EMO_EMAIL_OAUTH_CLIENT_SECRET",
                    "secret value requested for {name}"
                );
                self.0.value(name)
            }
        }

        let partial_env = FakeEnvironment::new(&[
            ("EMO_EMAIL_ACCOUNTS", "work"),
            ("EMO_EMAIL_IMAP_USERNAME", "imap-user"),
            ("EMO_EMAIL_SMTP_USERNAME", "smtp-user"),
        ]);
        let partial = diagnose_channel(descriptor, &PresenceOnlySecrets(&partial_env));
        assert_eq!(partial.configured, ConfiguredState::Invalid);
        for missing in [
            "EMO_EMAIL_ACCOUNT_WORK_IMAP_HOST",
            "EMO_EMAIL_ACCOUNT_WORK_SMTP_HOST",
            "EMO_EMAIL_ACCOUNT_WORK_AUTH_MODE",
            "EMO_EMAIL_ACCOUNT_WORK_CREDENTIAL",
            "EMO_EMAIL_ACCOUNT_WORK_FROM",
        ] {
            assert!(
                partial
                    .reasons
                    .iter()
                    .any(|reason| reason.fields == [missing.to_owned()]),
                "missing readiness field {missing}"
            );
        }

        let complete_env = FakeEnvironment::new(&[
            ("EMO_EMAIL_ACCOUNTS", "work"),
            ("EMO_EMAIL_IMAP_USERNAME", "imap-user"),
            ("EMO_EMAIL_SMTP_USERNAME", "smtp-user"),
            ("EMO_EMAIL_ACCOUNT_WORK_IMAP_HOST", "imap.example.test"),
            ("EMO_EMAIL_ACCOUNT_WORK_SMTP_HOST", "smtp.example.test"),
            ("EMO_EMAIL_ACCOUNT_WORK_AUTH_MODE", "app_password"),
            ("EMO_EMAIL_ACCOUNT_WORK_CREDENTIAL", "credential-canary"),
            ("EMO_EMAIL_ACCOUNT_WORK_FROM", "owner@example.test"),
        ]);
        let complete = diagnose_channel(descriptor, &PresenceOnlySecrets(&complete_env));
        assert_eq!(complete.configured, ConfiguredState::Configured);
        assert_eq!(complete.authorized, "not_checked");
        assert!(complete.credential_refs.iter().any(|reference| {
            reference.name == "EMO_EMAIL_ACCOUNT_WORK_CREDENTIAL"
                && reference.present
                && reference.value_inspected
        }));
        let json = serde_json::to_string(&complete).unwrap();
        assert!(!json.contains("credential-canary"));
        assert!(!json.contains("owner@example.test"));
    }

    #[test]
    fn email_empty_account_selection_matches_startup_as_unconfigured() {
        let descriptor = channel("email").unwrap();
        for accounts in ["", "   "] {
            let environment = FakeEnvironment::new(&[
                ("EMO_EMAIL_ACCOUNTS", accounts),
                ("EMO_EMAIL_IMAP_USERNAME", "imap-user"),
                ("EMO_EMAIL_SMTP_USERNAME", "smtp-user"),
            ]);
            let diagnostic = diagnose_channel(descriptor, &environment);
            assert!(!diagnostic.enabled, "{accounts:?}");
            assert_eq!(diagnostic.configured, ConfiguredState::NotConfigured);
        }
    }

    #[test]
    fn email_invalid_account_selection_is_never_configured() {
        let descriptor = channel("email").unwrap();
        for accounts in [",,", "work!,work?"] {
            let environment = FakeEnvironment::new(&[
                ("EMO_EMAIL_ACCOUNTS", accounts),
                ("EMO_EMAIL_IMAP_USERNAME", "imap-user"),
                ("EMO_EMAIL_SMTP_USERNAME", "smtp-user"),
            ]);
            let diagnostic = diagnose_channel(descriptor, &environment);
            assert!(diagnostic.enabled);
            assert_eq!(diagnostic.configured, ConfiguredState::Invalid);
            assert!(diagnostic.reasons.iter().any(|reason| {
                reason.code == "invalid_value" && reason.fields == ["EMO_EMAIL_ACCOUNTS".to_owned()]
            }));
        }
    }

    #[test]
    fn email_offline_validation_rejects_startup_invalid_fields() {
        let descriptor = channel("email").unwrap();
        for (field, value) in [
            ("EMO_EMAIL_ACCOUNT_WORK_IMAP_HOST", ""),
            ("EMO_EMAIL_ACCOUNT_WORK_IMAP_HOST", "   "),
            ("EMO_EMAIL_ACCOUNT_WORK_SMTP_HOST", ""),
            ("EMO_EMAIL_ACCOUNT_WORK_SMTP_HOST", "   "),
            ("EMO_EMAIL_ACCOUNT_WORK_AUTH_MODE", "password"),
            ("EMO_EMAIL_ACCOUNT_WORK_FROM", "not-an-address"),
            ("EMO_EMAIL_ACCOUNT_WORK_CREDENTIAL", ""),
            ("EMO_EMAIL_ACCOUNT_WORK_CREDENTIAL", "   "),
            ("EMO_EMAIL_ACCOUNT_WORK_DEFAULT_IDENTITY", "yes"),
            ("EMO_EMAIL_ACCOUNT_WORK_WATCH_FOLDERS", ""),
            ("EMO_EMAIL_ACCOUNT_WORK_WATCH_FOLDERS", "INBOX,inbox"),
            ("EMO_EMAIL_ACCOUNT_WORK_WATCH_FOLDERS", "INBOX,InBoX"),
            ("EMO_EMAIL_ACCOUNT_WORK_WATCH_FOLDERS", "Archive,Archive"),
            ("EMO_EMAIL_IMAP_USERNAME", ""),
            ("EMO_EMAIL_IMAP_USERNAME", "bad\nname"),
            ("EMO_EMAIL_SMTP_USERNAME", "last,first"),
            ("EMO_EMAIL_ALLOW_ATTACHMENTS", "yes"),
            ("EMO_EMAIL_ALLOW_BCC", "yes"),
            ("EMO_EMAIL_CONFIRM_TTL_SECONDS", "0"),
            ("EMO_EMAIL_CONFIRM_TTL_SECONDS", "301"),
            ("EMO_EMAIL_POLL_MS", "249"),
            ("EMO_EMAIL_POLL_MS", "300001"),
        ] {
            let mut environment = valid_email_environment();
            environment.set(field, value);
            let diagnostic = diagnose_channel(descriptor, &environment);
            assert_eq!(
                diagnostic.configured,
                ConfiguredState::Invalid,
                "{field}={value:?}"
            );
            assert_email_reason(&diagnostic, "invalid_value", field);
        }

        let mut imap_comma = valid_email_environment();
        imap_comma.set("EMO_EMAIL_IMAP_USERNAME", "last,first");
        let diagnostic = diagnose_channel(descriptor, &imap_comma);
        assert_eq!(diagnostic.configured, ConfiguredState::Configured);

        let mut missing_credential = valid_email_environment();
        missing_credential.remove("EMO_EMAIL_ACCOUNT_WORK_CREDENTIAL");
        let diagnostic = diagnose_channel(descriptor, &missing_credential);
        assert_eq!(diagnostic.configured, ConfiguredState::Invalid);
        assert_email_reason(
            &diagnostic,
            "missing_field",
            "EMO_EMAIL_ACCOUNT_WORK_CREDENTIAL",
        );
        assert!(diagnostic.credential_refs.iter().any(|reference| {
            reference.name == "EMO_EMAIL_ACCOUNT_WORK_CREDENTIAL"
                && !reference.present
                && !reference.value_inspected
        }));
    }

    #[test]
    fn email_global_settings_match_daemon_startup_validation_contract() {
        let descriptor = channel("email").unwrap();
        for (field, value) in [
            (emo_channel_email::ENV_ALLOW_ATTACHMENTS, "yes"),
            (emo_channel_email::ENV_ALLOW_BCC, "2"),
            (emo_channel_email::ENV_CONFIRM_TTL, "not-a-number"),
            (emo_channel_email::ENV_CONFIRM_TTL, "0"),
            (emo_channel_email::ENV_CONFIRM_TTL, "301"),
            (emo_channel_email::ENV_POLL_MS, "not-a-number"),
            (emo_channel_email::ENV_POLL_MS, "249"),
            (emo_channel_email::ENV_POLL_MS, "300001"),
        ] {
            let mut environment = valid_email_environment();
            environment.set(field, value);
            let diagnostic = diagnose_channel(descriptor, &environment);
            assert_eq!(diagnostic.configured, ConfiguredState::Invalid, "{field}");
            assert_email_reason(&diagnostic, "invalid_value", field);
            let startup = emo_channel_email::config::parse_global_email_settings(|name| {
                Ok::<_, emo_core::EmoError>(
                    environment
                        .0
                        .get(name)
                        .and_then(|value| value.to_str())
                        .map(str::to_owned),
                )
            });
            assert!(startup.is_err(), "startup accepted malformed {field}");
        }

        for (field, value) in [
            (emo_channel_email::ENV_ALLOW_ATTACHMENTS, "true"),
            (emo_channel_email::ENV_ALLOW_BCC, ""),
            (emo_channel_email::ENV_CONFIRM_TTL, "1"),
            (emo_channel_email::ENV_CONFIRM_TTL, "300"),
            (emo_channel_email::ENV_POLL_MS, "250"),
            (emo_channel_email::ENV_POLL_MS, "300000"),
        ] {
            let mut environment = valid_email_environment();
            environment.set(field, value);
            let diagnostic = diagnose_channel(descriptor, &environment);
            assert_eq!(
                diagnostic.configured,
                ConfiguredState::Configured,
                "{field}"
            );
            assert!(
                emo_channel_email::config::parse_global_email_settings(|name| {
                    Ok::<_, emo_core::EmoError>(
                        environment
                            .0
                            .get(name)
                            .and_then(|value| value.to_str())
                            .map(str::to_owned),
                    )
                })
                .is_ok()
            );
        }
    }

    #[test]
    fn email_offline_validation_rejects_invalid_account_ids_and_prefix_collisions() {
        let descriptor = channel("email").unwrap();
        let invalid_id = email_environment_for_account("work:personal");
        let diagnostic = diagnose_channel(descriptor, &invalid_id);
        assert_eq!(diagnostic.configured, ConfiguredState::Invalid);
        assert_email_reason(&diagnostic, "invalid_value", "EMO_EMAIL_ACCOUNTS");

        for accounts in ["work,work", "work,WORK", "work!,work?"] {
            let mut environment = valid_email_environment();
            environment.set("EMO_EMAIL_ACCOUNTS", accounts);
            let diagnostic = diagnose_channel(descriptor, &environment);
            assert_eq!(
                diagnostic.configured,
                ConfiguredState::Invalid,
                "{accounts:?}"
            );
            assert_email_reason(&diagnostic, "invalid_value", "EMO_EMAIL_ACCOUNTS");
        }
    }

    #[test]
    fn email_offline_folder_validation_preserves_case_sensitive_non_inbox_names() {
        let descriptor = channel("email").unwrap();
        for folders in [
            "inbox",
            "InBoX",
            "INBOX,Archive,archive,Inbox.Archive",
            "Archive,archive",
        ] {
            let mut environment = valid_email_environment();
            environment.set("EMO_EMAIL_ACCOUNT_WORK_WATCH_FOLDERS", folders);
            let diagnostic = diagnose_channel(descriptor, &environment);
            assert_eq!(
                diagnostic.configured,
                ConfiguredState::Configured,
                "{folders:?}: {:?}",
                diagnostic.reasons
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn email_offline_non_unicode_watched_folders_and_secrets_fail_closed() {
        let descriptor = channel("email").unwrap();
        let invalid_unicode = OsString::from_vec(b"\xffnon-unicode-canary".to_vec());
        for field in [
            "EMO_EMAIL_ACCOUNT_WORK_WATCH_FOLDERS",
            "EMO_EMAIL_ACCOUNT_WORK_CREDENTIAL",
            "EMO_EMAIL_ALLOW_ATTACHMENTS",
            "EMO_EMAIL_ALLOW_BCC",
            "EMO_EMAIL_CONFIRM_TTL_SECONDS",
            "EMO_EMAIL_POLL_MS",
        ] {
            let mut environment = valid_email_environment();
            environment.set_os(field, invalid_unicode.clone());
            let diagnostic = diagnose_channel(descriptor, &environment);
            assert_eq!(diagnostic.configured, ConfiguredState::Invalid, "{field}");
            assert_email_reason(&diagnostic, "invalid_value", field);
            let json = serde_json::to_string(&diagnostic).unwrap();
            assert!(!json.contains("non-unicode-canary"));
            if [
                emo_channel_email::ENV_ALLOW_ATTACHMENTS,
                emo_channel_email::ENV_ALLOW_BCC,
                emo_channel_email::ENV_CONFIRM_TTL,
                emo_channel_email::ENV_POLL_MS,
            ]
            .contains(&field)
            {
                let startup = emo_channel_email::config::parse_global_email_settings(|name| {
                    environment
                        .0
                        .get(name)
                        .map(|raw| {
                            raw.to_str()
                                .map(str::to_owned)
                                .ok_or_else(|| emo_core::EmoError::InvalidInput(name.to_owned()))
                        })
                        .transpose()
                });
                assert!(startup.is_err(), "startup accepted non-Unicode {field}");
            }
            if field.ends_with("_CREDENTIAL") {
                assert!(diagnostic.credential_refs.iter().any(|reference| {
                    reference.name == field && reference.present && reference.value_inspected
                }));
            }
        }
    }

    #[test]
    fn email_offline_oauth_secret_shape_matches_startup() {
        let descriptor = channel("email").unwrap();
        #[cfg(unix)]
        let invalid_unicode = OsString::from_vec(b"\xffoauth-client-canary".to_vec());
        for (field, value, expected) in [
            ("EMO_EMAIL_OAUTH_CLIENT_ID", "", ConfiguredState::Invalid),
            ("EMO_EMAIL_OAUTH_CLIENT_ID", "   ", ConfiguredState::Invalid),
            (
                "EMO_EMAIL_OAUTH_CLIENT_SECRET",
                "",
                ConfiguredState::Invalid,
            ),
            (
                "EMO_EMAIL_OAUTH_CLIENT_SECRET",
                "   ",
                ConfiguredState::Invalid,
            ),
        ] {
            let mut environment = valid_email_environment();
            environment.set("EMO_EMAIL_ACCOUNT_WORK_AUTH_MODE", "oauth2");
            environment.set(
                "EMO_EMAIL_OAUTH_TOKEN_URL",
                "https://provider.example/token",
            );
            environment.set("EMO_EMAIL_OAUTH_CLIENT_ID", "client-id");
            environment.set(field, value);
            let diagnostic = diagnose_channel(descriptor, &environment);
            assert_eq!(diagnostic.configured, expected, "{field}={value:?}");
            let json = serde_json::to_string(&diagnostic).unwrap();
            assert!(!json.contains("client-id-canary"));
            assert!(!json.contains("credential-canary"));
        }

        #[cfg(unix)]
        for field in ["EMO_EMAIL_OAUTH_CLIENT_ID", "EMO_EMAIL_OAUTH_CLIENT_SECRET"] {
            let mut environment = valid_email_environment();
            environment.set("EMO_EMAIL_ACCOUNT_WORK_AUTH_MODE", "oauth2");
            environment.set(
                "EMO_EMAIL_OAUTH_TOKEN_URL",
                "https://provider.example/token",
            );
            environment.set("EMO_EMAIL_OAUTH_CLIENT_ID", "client-id");
            environment.set_os(field, invalid_unicode.clone());
            let diagnostic = diagnose_channel(descriptor, &environment);
            assert_eq!(diagnostic.configured, ConfiguredState::Invalid, "{field}");
            assert_email_reason(&diagnostic, "invalid_value", field);
            let json = serde_json::to_string(&diagnostic).unwrap();
            assert!(!json.contains("oauth-client-canary"));
        }

        for field in ["EMO_EMAIL_OAUTH_CLIENT_ID", "EMO_EMAIL_OAUTH_CLIENT_SECRET"] {
            let mut environment = valid_email_environment();
            environment.set("EMO_EMAIL_ACCOUNT_WORK_AUTH_MODE", "oauth2");
            environment.set(field, "");
            let diagnostic = diagnose_channel(descriptor, &environment);
            assert_eq!(diagnostic.configured, ConfiguredState::Invalid, "{field}");
            assert_email_reason(&diagnostic, "invalid_value", field);

            environment.set(field, "client-without-url");
            let diagnostic = diagnose_channel(descriptor, &environment);
            assert_eq!(diagnostic.configured, ConfiguredState::Invalid, "{field}");
            assert_email_reason(&diagnostic, "invalid_value", "EMO_EMAIL_OAUTH_TOKEN_URL");
        }
    }

    #[test]
    fn email_offline_validation_rejects_multiple_default_identities() {
        let descriptor = channel("email").unwrap();
        let mut environment = email_environment_for_account("work");
        environment
            .0
            .extend(email_environment_for_account("personal").0);
        environment.set("EMO_EMAIL_ACCOUNTS", "work,personal");
        environment.set("EMO_EMAIL_ACCOUNT_WORK_DEFAULT_IDENTITY", "1");
        environment.set("EMO_EMAIL_ACCOUNT_PERSONAL_DEFAULT_IDENTITY", "true");

        let diagnostic = diagnose_channel(descriptor, &environment);
        assert_eq!(diagnostic.configured, ConfiguredState::Invalid);
        assert_email_reason(&diagnostic, "invalid_value", "EMO_EMAIL_ACCOUNTS");

        environment.remove("EMO_EMAIL_ACCOUNT_PERSONAL_DEFAULT_IDENTITY");
        let diagnostic = diagnose_channel(descriptor, &environment);
        assert_eq!(diagnostic.configured, ConfiguredState::Configured);
    }

    #[test]
    fn email_offline_diagnostics_do_not_expose_raw_configuration_values() {
        let descriptor = channel("email").unwrap();
        let mut environment = valid_email_environment();
        environment.set(
            "EMO_EMAIL_ACCOUNT_WORK_IMAP_HOST",
            "imap-canary.example.test",
        );
        environment.set(
            "EMO_EMAIL_ACCOUNT_WORK_SMTP_HOST",
            "smtp-canary.example.test",
        );
        environment.set("EMO_EMAIL_ACCOUNT_WORK_FROM", "owner-canary@example.test");
        environment.set(
            "EMO_EMAIL_ACCOUNT_WORK_WATCH_FOLDERS",
            "FolderCanary,archive",
        );
        let diagnostic = diagnose_channel(descriptor, &environment);
        assert_eq!(diagnostic.configured, ConfiguredState::Configured);
        let json = serde_json::to_string(&diagnostic).unwrap();
        for canary in [
            "credential-canary",
            "imap-canary.example.test",
            "smtp-canary.example.test",
            "owner-canary@example.test",
            "FolderCanary",
        ] {
            assert!(!json.contains(canary), "diagnostic exposed {canary}");
        }

        environment.set("EMO_EMAIL_ACCOUNT_WORK_FROM", "invalid-from-canary");
        let diagnostic = diagnose_channel(descriptor, &environment);
        assert_eq!(diagnostic.configured, ConfiguredState::Invalid);
        let json = serde_json::to_string(&diagnostic).unwrap();
        assert!(!json.contains("invalid-from-canary"));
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
    fn email_offline_oauth_refresh_requires_a_client_id_only_when_selected() {
        let descriptor = channel("email").unwrap();
        let mut values = vec![
            ("EMO_EMAIL_ACCOUNTS", "work"),
            ("EMO_EMAIL_IMAP_USERNAME", "imap-user"),
            ("EMO_EMAIL_SMTP_USERNAME", "smtp-user"),
            ("EMO_EMAIL_ACCOUNT_WORK_IMAP_HOST", "imap.example.test"),
            ("EMO_EMAIL_ACCOUNT_WORK_SMTP_HOST", "smtp.example.test"),
            ("EMO_EMAIL_ACCOUNT_WORK_AUTH_MODE", "oauth2"),
            ("EMO_EMAIL_ACCOUNT_WORK_CREDENTIAL", "credential-canary"),
            ("EMO_EMAIL_ACCOUNT_WORK_FROM", "owner@example.test"),
            (
                "EMO_EMAIL_OAUTH_TOKEN_URL",
                "https://provider.example/token",
            ),
        ];
        let missing = diagnose_channel(descriptor, &FakeEnvironment::new(&values));
        assert_eq!(missing.configured, ConfiguredState::Invalid);
        assert!(missing.reasons.iter().any(|reason| {
            reason.code == "missing_field"
                && reason.fields == ["EMO_EMAIL_OAUTH_CLIENT_ID".to_owned()]
        }));

        values.push(("EMO_EMAIL_OAUTH_CLIENT_ID", "client-id-canary"));
        let complete = diagnose_channel(descriptor, &FakeEnvironment::new(&values));
        assert_eq!(complete.configured, ConfiguredState::Configured);
        let json = serde_json::to_string(&complete).unwrap();
        assert!(!json.contains("client-id-canary"));
        assert!(!json.contains("credential-canary"));
    }

    #[test]
    fn email_offline_oauth_validation_matches_startup_scope() {
        let descriptor = channel("email").unwrap();
        let mut oauth = valid_email_environment();
        oauth.set("EMO_EMAIL_ACCOUNT_WORK_AUTH_MODE", "oauth2");
        oauth.set(
            "EMO_EMAIL_OAUTH_TOKEN_URL",
            "https://provider.example/token",
        );
        oauth.set("EMO_EMAIL_OAUTH_CLIENT_ID", "client-id-canary");

        let complete = diagnose_channel(descriptor, &oauth);
        assert_eq!(complete.configured, ConfiguredState::Configured);

        for token_url in [
            "http://provider.example/token",
            "https://user:password@provider.example/token",
            "https://provider.example/token?query=canary",
            "https://provider.example/token#fragment",
            "not-a-url",
        ] {
            let mut invalid = oauth.clone();
            invalid.set("EMO_EMAIL_OAUTH_TOKEN_URL", token_url);
            let diagnostic = diagnose_channel(descriptor, &invalid);
            assert_eq!(
                diagnostic.configured,
                ConfiguredState::Invalid,
                "{token_url:?}"
            );
            assert_email_reason(&diagnostic, "invalid_value", "EMO_EMAIL_OAUTH_TOKEN_URL");
        }

        let mut static_oauth = valid_email_environment();
        static_oauth.set("EMO_EMAIL_ACCOUNT_WORK_AUTH_MODE", "oauth2");
        let diagnostic = diagnose_channel(descriptor, &static_oauth);
        assert_eq!(diagnostic.configured, ConfiguredState::Configured);

        let mut client_without_url = static_oauth.clone();
        client_without_url.set("EMO_EMAIL_OAUTH_CLIENT_ID", "client-id-canary");
        let diagnostic = diagnose_channel(descriptor, &client_without_url);
        assert_eq!(diagnostic.configured, ConfiguredState::Invalid);
        assert_email_reason(&diagnostic, "invalid_value", "EMO_EMAIL_OAUTH_TOKEN_URL");

        let mut app_password = valid_email_environment();
        app_password.set("EMO_EMAIL_OAUTH_TOKEN_URL", "not-a-url");
        app_password.set("EMO_EMAIL_OAUTH_CLIENT_ID", "client-id-canary");
        app_password.set("EMO_EMAIL_OAUTH_CLIENT_SECRET", "client-secret-canary");
        let diagnostic = diagnose_channel(descriptor, &app_password);
        assert_eq!(diagnostic.configured, ConfiguredState::Configured);
        let json = serde_json::to_string(&diagnostic).unwrap();
        assert!(!json.contains("client-id-canary"));
        assert!(!json.contains("client-secret-canary"));
        assert!(!json.contains("not-a-url"));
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
    fn x_registry_capabilities_and_scopes_match_the_adapter() {
        let descriptor = channel("x").unwrap();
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
        assert_eq!(
            descriptor.authorizations,
            ["dm.read", "dm.write", "tweet.read", "users.read"]
        );
        assert_eq!(
            descriptor
                .endpoints
                .iter()
                .map(|endpoint| endpoint.official_endpoint)
                .collect::<Vec<_>>(),
            [
                "https://api.x.com",
                "https://x.com/i/oauth2/authorize",
                "https://api.x.com/2/oauth2/token",
                "https://api.x.com/2/oauth2/revoke",
            ]
        );
        assert!(
            descriptor
                .endpoints
                .iter()
                .all(|endpoint| { endpoint.override_var.is_none() && endpoint.policy.is_none() })
        );
    }

    #[test]
    fn x_offline_validates_identity_and_polling_without_reading_the_token() {
        struct XEnvironment {
            user_id: &'static str,
            poll_seconds: &'static str,
            max_results: &'static str,
            readiness: &'static str,
        }
        impl Environment for XEnvironment {
            fn present(&self, name: &str) -> bool {
                matches!(
                    name,
                    "EMO_X_ACCESS_TOKEN"
                        | "EMO_X_USER_ID"
                        | "EMO_X_POLL_INTERVAL_SECONDS"
                        | "EMO_X_MAX_RESULTS"
                        | "EMO_X_READINESS"
                )
            }

            fn value(&self, name: &str) -> Option<OsString> {
                assert_ne!(name, "EMO_X_ACCESS_TOKEN", "secret value requested");
                Some(OsString::from(match name {
                    "EMO_X_USER_ID" => self.user_id,
                    "EMO_X_POLL_INTERVAL_SECONDS" => self.poll_seconds,
                    "EMO_X_MAX_RESULTS" => self.max_results,
                    "EMO_X_READINESS" => self.readiness,
                    _ => return None,
                }))
            }
        }

        let descriptor = channel("x").unwrap();
        let valid = XEnvironment {
            user_id: "42",
            poll_seconds: "180",
            max_results: "100",
            readiness: "implemented_but_unverified",
        };
        let report = diagnose_channel(descriptor, &valid);
        assert_eq!(report.configured, ConfiguredState::Configured);
        assert_eq!(report.authorized, "not_checked");
        assert!(report.credential_refs[0].present);
        assert!(!report.credential_refs[0].value_inspected);

        for invalid in [
            XEnvironment {
                user_id: "not-numeric",
                poll_seconds: "180",
                max_results: "50",
                readiness: "live_verified",
            },
            XEnvironment {
                user_id: "42",
                poll_seconds: "179",
                max_results: "50",
                readiness: "live_verified",
            },
            XEnvironment {
                user_id: "42",
                poll_seconds: "3601",
                max_results: "50",
                readiness: "live_verified",
            },
            XEnvironment {
                user_id: "42",
                poll_seconds: "180",
                max_results: "0",
                readiness: "live_verified",
            },
            XEnvironment {
                user_id: "42",
                poll_seconds: "180",
                max_results: "101",
                readiness: "live_verified",
            },
            XEnvironment {
                user_id: "42",
                poll_seconds: "180",
                max_results: "50",
                readiness: "verified",
            },
        ] {
            let report = diagnose_channel(descriptor, &invalid);
            assert_eq!(report.configured, ConfiguredState::Invalid);
            assert!(!report.reasons.is_empty());
        }

        let optional_only = FakeEnvironment::new(&[("EMO_X_CLIENT_ID", "synthetic-client")]);
        let report = diagnose_channel(descriptor, &optional_only);
        assert!(report.enabled);
        assert_eq!(report.configured, ConfiguredState::Invalid);
        assert!(
            report
                .reasons
                .iter()
                .any(|reason| reason.fields == ["EMO_X_ACCESS_TOKEN"])
        );
        assert!(
            report
                .reasons
                .iter()
                .any(|reason| reason.fields == ["EMO_X_USER_ID"])
        );
    }

    #[test]
    fn line_registry_is_outbound_only_and_uses_shared_pure_validation() {
        let descriptor = channel("line").unwrap();
        assert!(descriptor.official_api);
        assert_eq!(descriptor.default_mode, "send_only");
        assert!(descriptor.credential_pairs.is_empty());
        assert!(!descriptor.fields[1].required);
        assert_eq!(
            descriptor.capabilities,
            Capabilities {
                receive: false,
                send_text: true,
                send_file: false,
                download: false,
            }
        );
        assert_eq!(descriptor.endpoints.len(), 1);
        assert!(descriptor.endpoints[0].override_var.is_none());

        let absent = diagnose_channel(descriptor, &FakeEnvironment::new(&[]));
        assert!(!absent.enabled);
        assert_eq!(absent.configured, ConfiguredState::NotConfigured);
        assert!(
            absent
                .credential_refs
                .iter()
                .all(|item| !item.present && !item.value_inspected)
        );

        let token_only = diagnose_channel(
            descriptor,
            &FakeEnvironment::new(&[("EMO_LINE_CHANNEL_ACCESS_TOKEN", "synthetic-token")]),
        );
        assert_eq!(token_only.configured, ConfiguredState::Configured);
        assert_eq!(token_only.authorized, "not_checked");
        assert_eq!(token_only.credential_refs.len(), 2);
        assert!(token_only.credential_refs[0].present);
        assert!(token_only.credential_refs[0].value_inspected);
        assert!(!token_only.credential_refs[1].present);
        assert!(!token_only.credential_refs[1].value_inspected);

        let complete = diagnose_channel(
            descriptor,
            &FakeEnvironment::new(&[
                ("EMO_LINE_CHANNEL_ACCESS_TOKEN", "synthetic-token"),
                ("EMO_LINE_CHANNEL_SECRET", "synthetic-secret-canary"),
            ]),
        );
        assert_eq!(complete.configured, ConfiguredState::Configured);
        assert!(
            complete
                .credential_refs
                .iter()
                .all(|item| item.present && item.value_inspected)
        );
        let json = serde_json::to_string(&complete).unwrap();
        assert!(!json.contains("synthetic-token"));
        assert!(!json.contains("synthetic-secret-canary"));

        let secret_only = diagnose_channel(
            descriptor,
            &FakeEnvironment::new(&[("EMO_LINE_CHANNEL_SECRET", "synthetic-secret-canary")]),
        );
        assert!(secret_only.enabled);
        assert_eq!(secret_only.configured, ConfiguredState::Invalid);
        assert!(
            secret_only
                .reasons
                .iter()
                .any(|reason| reason.code == "invalid_value")
        );
        assert!(!secret_only.credential_refs[0].present);
        assert!(secret_only.credential_refs[1].present);
        assert!(secret_only.credential_refs[1].value_inspected);
        let json = serde_json::to_string(&secret_only).unwrap();
        assert!(!json.contains("synthetic-secret-canary"));
    }

    #[test]
    fn line_offline_rejects_the_same_invalid_credential_shapes_as_startup() {
        let descriptor = channel("line").unwrap();
        let oversized = "x".repeat(4_097);
        for (token, secret) in [
            ("", None),
            ("token with spaces", None),
            (&oversized, None),
            ("synthetic-token", Some("")),
            ("synthetic-token", Some("secret\nvalue")),
            ("synthetic-token", Some(oversized.as_str())),
        ] {
            let values = match secret {
                Some(secret) => vec![
                    ("EMO_LINE_CHANNEL_ACCESS_TOKEN", token),
                    ("EMO_LINE_CHANNEL_SECRET", secret),
                ],
                None => vec![("EMO_LINE_CHANNEL_ACCESS_TOKEN", token)],
            };
            let report = diagnose_channel(descriptor, &FakeEnvironment::new(&values));
            assert_eq!(report.configured, ConfiguredState::Invalid);
            assert!(
                report
                    .reasons
                    .iter()
                    .any(|reason| reason.code == "invalid_value")
            );
            let json = serde_json::to_string(&report).unwrap();
            assert!(!json.contains("secret\nvalue"));
            assert!(!json.contains(&oversized));
        }
    }

    #[test]
    fn line_offline_rejects_non_utf8_credentials_without_echoing_them() {
        use std::os::unix::ffi::OsStringExt;

        let descriptor = channel("line").unwrap();
        let mut environment = FakeEnvironment::new(&[]);
        environment.set_os(
            "EMO_LINE_CHANNEL_ACCESS_TOKEN",
            OsString::from_vec(b"synthetic-\xff-token".to_vec()),
        );
        let report = diagnose_channel(descriptor, &environment);
        assert_eq!(report.configured, ConfiguredState::Invalid);
        assert!(report.credential_refs[0].value_inspected);
        let json = serde_json::to_string(&report).unwrap();
        assert!(!json.contains("synthetic-"));
        assert!(!json.contains("\u{fffd}"));
    }

    #[test]
    fn googlechat_offline_validates_settings_without_opening_key_file() {
        let descriptor = channel("googlechat").unwrap();
        let partial = FakeEnvironment::new(&[("EMO_GOOGLE_CHAT_SPACES", "spaces/AAA")]);
        let report = diagnose_channel(descriptor, &partial);
        assert_eq!(report.configured, ConfiguredState::Invalid);
        assert_eq!(
            report.reasons[0].fields,
            vec!["EMO_GOOGLE_CHAT_SERVICE_ACCOUNT_FILE".to_owned()]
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
            vec![
                "EMO_SLACK_BOT_TOKEN".to_owned(),
                "EMO_SLACK_APP_TOKEN".to_owned()
            ]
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
        for descriptor in CHANNELS.iter().filter(|item| {
            !item.credential_pairs.is_empty()
                && item.id != "teams"
                && item.id != "wechat"
                && item.id != "wechat-kf"
        }) {
            for (identifier, secret) in descriptor.credential_pairs {
                let identifier_only = FakeEnvironment::new(&[(identifier, "synthetic-id")]);
                let diagnostic = diagnose_channel(descriptor, &identifier_only);
                assert_eq!(diagnostic.configured, ConfiguredState::Invalid);
                assert_eq!(diagnostic.reasons[0].code, "partial_credential_pair");
                assert_eq!(
                    diagnostic.reasons[0].fields,
                    vec![(*secret).to_owned(), (*identifier).to_owned()]
                );

                let secret_only = FakeEnvironment::new(&[(secret, "synthetic-secret")]);
                let diagnostic = diagnose_channel(descriptor, &secret_only);
                assert_eq!(diagnostic.configured, ConfiguredState::Invalid);
                assert_eq!(diagnostic.reasons[0].code, "partial_credential_pair");
                assert_eq!(
                    diagnostic.reasons[0].fields,
                    vec![(*identifier).to_owned(), (*secret).to_owned()]
                );
            }
        }
    }

    #[test]
    fn teams_partial_credential_sets_are_reported_without_reading_the_secret() {
        let descriptor = channel("teams").unwrap();
        for values in [
            vec![("EMO_TEAMS_CLIENT_ID", "synthetic-id")],
            vec![("EMO_TEAMS_CLIENT_SECRET", "synthetic-secret")],
            vec![(
                "EMO_TEAMS_TENANT_ID",
                "11111111-1111-1111-1111-111111111111",
            )],
        ] {
            let environment = FakeEnvironment::new(&values);
            let diagnostic = diagnose_channel(descriptor, &environment);
            assert_eq!(diagnostic.configured, ConfiguredState::Invalid);
            assert!(diagnostic.reasons.iter().any(|reason| {
                reason.code == "missing_field" || reason.code == "partial_credential_pair"
            }));
            assert!(
                diagnostic
                    .credential_refs
                    .iter()
                    .all(|credential| !credential.value_inspected)
            );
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
        assert_eq!(value["schema_version"], 2);
        assert_eq!(value["summary"]["implemented"], CHANNELS.len());
        assert_eq!(value["summary"]["registry_total"], CHANNELS.len());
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

        let unknown = doctor_offline(root.path(), &empty, &["not-a-channel".into()]);
        assert_eq!(unknown.exit_code, 1);
        assert_eq!(unknown.channels.len(), 1);
        assert!(!unknown.channels[0].implemented);
        assert_eq!(unknown.channels[0].reasons[0].code, "unknown_channel");

        let email = doctor_offline(root.path(), &empty, &["email".into()]);
        assert_eq!(email.exit_code, 0);
        assert!(email.channels[0].implemented);
        assert_eq!(email.channels[0].configured, ConfiguredState::NotConfigured);
        assert_eq!(email.channels[0].reasons[0].code, "email_not_configured");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
            assert_eq!(doctor_offline(root.path(), &empty, &[]).exit_code, 3);
        }
    }

    #[test]
    fn email_exit_codes_preserve_valid_and_invalid_offline_results() {
        let root = private_tempdir();
        emo_store::FactStore::open(root.path().join("facts.db")).unwrap();
        let selected = vec!["email".to_owned()];

        let valid = doctor_offline(root.path(), &valid_email_environment(), &selected);
        assert_eq!(valid.exit_code, 0);
        assert_eq!(valid.status, CheckStatus::Pass);
        assert_eq!(valid.channels[0].configured, ConfiguredState::Configured);

        let mut invalid = valid_email_environment();
        invalid.set("EMO_EMAIL_ACCOUNT_WORK_WATCH_FOLDERS", "INBOX,inbox");
        let invalid = doctor_offline(root.path(), &invalid, &selected);
        assert_eq!(invalid.exit_code, 1);
        assert_eq!(invalid.status, CheckStatus::Fail);
        assert_eq!(invalid.channels[0].configured, ConfiguredState::Invalid);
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

    #[cfg(unix)]
    #[test]
    fn permissions_audit_checks_x_poll_cursor_files() {
        use std::os::unix::fs::PermissionsExt;

        let root = private_tempdir();
        let run = root.path().join("run");
        std::fs::create_dir(&run).unwrap();
        std::fs::set_permissions(&run, std::fs::Permissions::from_mode(0o700)).unwrap();
        let cursor = run.join("x-poll-cursor.json");
        std::fs::write(&cursor, b"{}").unwrap();
        std::fs::set_permissions(&cursor, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(check_permissions(root.path()).status, CheckStatus::Pass);

        std::fs::set_permissions(&cursor, std::fs::Permissions::from_mode(0o644)).unwrap();
        let check = check_permissions(root.path());
        assert_eq!(check.status, CheckStatus::Fail);
        assert!(
            check
                .evidence
                .iter()
                .any(|item| item == "x_poll_cursor: checked")
        );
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
        // The merged registry implements feishu, slack, and email, so three of
        // the three selected channels are implemented.
        assert_eq!(report.summary.implemented, 3);
        assert_eq!(report.summary.registry_total, CHANNELS.len());
        assert_eq!(
            report.summary.implemented,
            report
                .channels
                .iter()
                .filter(|item| item.implemented)
                .count()
        );
        assert_eq!(report.summary.not_configured, 3);
    }

    fn valid_wechat_ilink_environment() -> FakeEnvironment {
        FakeEnvironment::new(&[
            ("EMO_WECHAT_ILINK", "1"),
            ("EMO_WECHAT_ILINK_TOKEN", "token-canary"),
            ("EMO_WECHAT_ILINK_USER_ID", "user@id"),
        ])
    }

    #[test]
    fn wechat_legacy_desktop_mode_fails_closed_without_ilink_credentials() {
        let env = FakeEnvironment::new(&[("EMO_WECHAT_DESKTOP", "1")]);
        let diagnostic = diagnose_channel(channel("wechat").unwrap(), &env);
        assert!(diagnostic.enabled);
        // Missing iLink credentials alone are the login-pending route; the
        // legacy desktop flag is what makes this configuration invalid.
        assert_eq!(diagnostic.configured, ConfiguredState::Invalid);
        assert!(
            !diagnostic
                .reasons
                .iter()
                .any(|reason| reason.code == "missing_field")
        );
        assert!(
            diagnostic
                .reasons
                .iter()
                .any(|reason| reason.code == "legacy_desktop_disabled")
        );
    }

    #[test]
    fn wechat_without_credentials_is_configured_for_qr_login() {
        let env = FakeEnvironment::new(&[("EMO_WECHAT_ILINK", "1")]);
        let diagnostic = diagnose_channel(channel("wechat").unwrap(), &env);
        assert!(diagnostic.enabled);
        assert_eq!(diagnostic.configured, ConfiguredState::Configured);
        assert!(diagnostic.reasons.is_empty());
        assert_eq!(diagnostic.authorized, "not_checked");
    }

    #[test]
    fn wechat_half_set_credentials_still_fail_closed() {
        for (extra, expected) in [
            (
                vec![("EMO_WECHAT_ILINK_TOKEN", "token-canary")],
                vec!["EMO_WECHAT_ILINK_USER_ID", "EMO_WECHAT_ILINK_TOKEN"],
            ),
            (
                vec![("EMO_WECHAT_ILINK_USER_ID", "user@id")],
                vec!["EMO_WECHAT_ILINK_TOKEN", "EMO_WECHAT_ILINK_USER_ID"],
            ),
            (
                vec![("EMO_WECHAT_ILINK_BOT_ID", "bot@id")],
                vec![
                    "EMO_WECHAT_ILINK_TOKEN",
                    "EMO_WECHAT_ILINK_USER_ID",
                    "EMO_WECHAT_ILINK_BOT_ID",
                ],
            ),
        ] {
            let mut pairs = vec![("EMO_WECHAT_ILINK", "1")];
            pairs.extend(extra);
            let env = FakeEnvironment::new(&pairs);
            let diagnostic = diagnose_channel(channel("wechat").unwrap(), &env);
            assert_eq!(diagnostic.configured, ConfiguredState::Invalid);
            assert!(
                diagnostic.reasons.iter().any(|reason| {
                    reason.code == "partial_credential_pair" && reason.fields == expected
                }),
                "{expected:?}"
            );
            assert!(!format!("{diagnostic:?}").contains("token-canary"));
        }
    }

    #[test]
    fn wechat_requires_an_explicit_ilink_enable_value() {
        for value in ["0", "false", "FALSE", "yes", ""] {
            let env = FakeEnvironment::new(&[("EMO_WECHAT_ILINK", value)]);
            let diagnostic = diagnose_channel(channel("wechat").unwrap(), &env);
            assert!(!diagnostic.enabled, "iLink treats {value:?} as disabled");
            assert_eq!(diagnostic.configured, ConfiguredState::NotConfigured);
            assert!(diagnostic.reasons.is_empty());
        }
        let optional_only = FakeEnvironment::new(&[("EMO_WECHAT_ILINK_TOKEN", "token-canary")]);
        let diagnostic = diagnose_channel(channel("wechat").unwrap(), &optional_only);
        assert!(!diagnostic.enabled);
        assert_eq!(diagnostic.configured, ConfiguredState::NotConfigured);
        assert!(diagnostic.reasons.is_empty());

        for value in ["1", "true", "TRUE"] {
            let mut env = valid_wechat_ilink_environment();
            env.set("EMO_WECHAT_ILINK", value);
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

    #[test]
    fn capability_matrix_matches_the_onboarding_registry() {
        let matrix = include_str!("../../../docs/channel-capability-matrix.md");
        let rows = matrix
            .lines()
            .filter_map(|line| {
                let cells = line.split('|').map(str::trim).collect::<Vec<_>>();
                (cells.len() >= 9 && cells[1].starts_with('`') && cells[1].ends_with('`'))
                    .then_some(cells)
            })
            .collect::<Vec<_>>();
        assert_eq!(rows.len(), CHANNELS.len());
        for descriptor in CHANNELS {
            let row = rows
                .iter()
                .find(|row| row[1].trim_matches('`') == descriptor.id)
                .unwrap_or_else(|| panic!("matrix row missing for {}", descriptor.id));
            assert_eq!(row[2], descriptor.display_name);
            if descriptor.official_api {
                assert_eq!(row[3], "Yes", "{}", descriptor.id);
            } else {
                assert!(row[3].starts_with("No"), "{}", descriptor.id);
            }
            for (cell, enabled, name) in [
                (row[4], descriptor.capabilities.receive, "receive"),
                (row[5], descriptor.capabilities.send_text, "send_text"),
                (row[6], descriptor.capabilities.send_file, "send_file"),
                (row[7], descriptor.capabilities.download, "download"),
            ] {
                assert_eq!(
                    cell.replace("**", ""),
                    if enabled { "Yes" } else { "No" },
                    "{} {name}",
                    descriptor.id
                );
            }
        }
    }

    #[test]
    fn whatsapp_registry_is_official_gateway_receive_and_outbound() {
        let descriptor = channel("whatsapp").unwrap();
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
        assert_eq!(descriptor.default_mode, "receive_only");
        // The AI addresses a person by the scoped opaque contact reference it
        // learned from that person's inbound message, never by a phone number.
        assert_eq!(
            descriptor.target_format,
            "opaque contact reference learned from a verified inbound message"
        );
        for required in [
            "EMO_WHATSAPP_ALLOWED_RECIPIENTS",
            "EMO_WHATSAPP_SEND_AUTHORIZED",
        ] {
            assert!(
                descriptor
                    .fields
                    .iter()
                    .any(|field| { field.name == required && field.required && !field.secret })
            );
        }
        assert_eq!(descriptor.endpoints.len(), 1);
        assert_eq!(descriptor.endpoints[0].override_var, None);
        assert_eq!(
            descriptor.endpoints[0].official_endpoint,
            "https://graph.facebook.com"
        );
        assert!(
            descriptor
                .authorizations
                .iter()
                .any(|item| item.contains("Owner-operated public HTTPS gateway"))
        );
    }

    #[test]
    fn whatsapp_offline_validates_metadata_without_reading_the_token() {
        struct TokenPresenceOnly {
            token_present: bool,
            values: BTreeMap<&'static str, OsString>,
        }

        impl Environment for TokenPresenceOnly {
            fn present(&self, name: &str) -> bool {
                name == "EMO_WHATSAPP_ACCESS_TOKEN" && self.token_present
                    || self.values.contains_key(name)
            }

            fn value(&self, name: &str) -> Option<OsString> {
                assert_ne!(name, "EMO_WHATSAPP_ACCESS_TOKEN", "secret value requested");
                self.values.get(name).cloned()
            }
        }

        let descriptor = channel("whatsapp").unwrap();
        let configured = TokenPresenceOnly {
            token_present: true,
            values: BTreeMap::from([
                (
                    "EMO_WHATSAPP_PHONE_NUMBER_ID",
                    OsString::from("106540352242922"),
                ),
                ("EMO_WHATSAPP_GRAPH_VERSION", OsString::from("v27.0")),
                (
                    "EMO_WHATSAPP_ALLOWED_RECIPIENTS",
                    OsString::from("phone:8613812345678"),
                ),
                ("EMO_WHATSAPP_SEND_AUTHORIZED", OsString::from("true")),
            ]),
        };
        let report = diagnose_channel(descriptor, &configured);
        assert_eq!(report.configured, ConfiguredState::Configured);
        assert_eq!(report.authorized, "not_checked");
        assert!(report.credential_refs[0].present);
        assert!(!report.credential_refs[0].value_inspected);
        assert!(
            !serde_json::to_string(&report)
                .unwrap()
                .contains("EMO_WHATSAPP_ACCESS_TOKEN=synthetic")
        );

        let optional_only = diagnose_channel(
            descriptor,
            &TokenPresenceOnly {
                token_present: false,
                values: BTreeMap::from([("EMO_WHATSAPP_GRAPH_VERSION", OsString::from("v27.0"))]),
            },
        );
        assert!(optional_only.enabled);
        assert_eq!(optional_only.configured, ConfiguredState::Invalid);

        for (field, invalid_values) in [
            ("EMO_WHATSAPP_PHONE_NUMBER_ID", &["+106540352242922"][..]),
            ("EMO_WHATSAPP_GRAPH_VERSION", &["latest"][..]),
            (
                "EMO_WHATSAPP_ALLOWED_RECIPIENTS",
                &[
                    "",
                    "8613812345678",
                    "phone:12345678, phone:87654321",
                    "phone:12345678,phone:12345678",
                    "phone:12345678,*",
                ][..],
            ),
            ("EMO_WHATSAPP_SEND_AUTHORIZED", &["", "false", "yes"][..]),
        ] {
            for invalid in invalid_values {
                let mut values = BTreeMap::from([
                    (
                        "EMO_WHATSAPP_PHONE_NUMBER_ID",
                        OsString::from("106540352242922"),
                    ),
                    ("EMO_WHATSAPP_GRAPH_VERSION", OsString::from("v27.0")),
                    (
                        "EMO_WHATSAPP_ALLOWED_RECIPIENTS",
                        OsString::from("phone:8613812345678"),
                    ),
                    ("EMO_WHATSAPP_SEND_AUTHORIZED", OsString::from("true")),
                ]);
                values.insert(field, OsString::from(*invalid));
                let report = diagnose_channel(
                    descriptor,
                    &TokenPresenceOnly {
                        token_present: true,
                        values,
                    },
                );
                assert_eq!(
                    report.configured,
                    ConfiguredState::Invalid,
                    "{field}={invalid:?}"
                );
                assert_eq!(report.reasons[0].fields, [field]);
            }
        }
    }

    #[test]
    fn wechat_customer_service_registry_is_the_official_per_person_channel() {
        let descriptor = channel("wechat-kf").unwrap();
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
        assert_eq!(descriptor.default_mode, "receive_only");
        assert!(descriptor.target_format.contains("opaque_"));
        // The endpoint is the official Tencent API and is not overridable: an
        // operator-selected host would send the CorpSecret somewhere else.
        assert_eq!(descriptor.endpoints.len(), 1);
        assert_eq!(descriptor.endpoints[0].override_var, None);
        assert_eq!(
            descriptor.endpoints[0].official_endpoint,
            "https://qyapi.weixin.qq.com"
        );
        // Every official field is declared, and the three secrets are marked
        // secret so the doctor never reads their values.
        for (name, secret) in [
            ("EMO_WECHAT_KF_CORP_ID", false),
            ("EMO_WECHAT_KF_CORP_SECRET", true),
            ("EMO_WECHAT_KF_CALLBACK_TOKEN", true),
            ("EMO_WECHAT_KF_ENCODING_AES_KEY", true),
            ("EMO_WECHAT_KF_OPEN_KF_ID", false),
        ] {
            let field = descriptor
                .fields
                .iter()
                .find(|field| field.name == name)
                .unwrap_or_else(|| panic!("field missing for {name}"));
            assert!(field.required, "{name} must be required");
            assert_eq!(field.secret, secret, "{name} must have the right secrecy");
        }
        assert!(
            descriptor
                .authorizations
                .iter()
                .any(|item| item.contains("owner-operated public HTTPS gateway"))
        );
        assert!(
            descriptor
                .authorizations
                .iter()
                .any(|item| item
                    .contains("At most 5 outbound messages per customer within 48 hours"))
        );
    }

    #[test]
    fn wechat_customer_service_offline_validates_metadata_without_reading_a_secret() {
        /// An environment that reports the secrets as present but refuses to
        /// hand out their values.
        struct SecretPresenceOnly {
            values: BTreeMap<&'static str, OsString>,
        }

        const SECRETS: &[&str] = &[
            "EMO_WECHAT_KF_CORP_SECRET",
            "EMO_WECHAT_KF_CALLBACK_TOKEN",
            "EMO_WECHAT_KF_ENCODING_AES_KEY",
        ];

        impl Environment for SecretPresenceOnly {
            fn present(&self, name: &str) -> bool {
                SECRETS.contains(&name) || self.values.contains_key(name)
            }

            fn value(&self, name: &str) -> Option<OsString> {
                assert!(
                    !SECRETS.contains(&name),
                    "the secret value {name} must never be read"
                );
                self.values.get(name).cloned()
            }
        }

        let descriptor = channel("wechat-kf").unwrap();
        let report = diagnose_channel(
            descriptor,
            &SecretPresenceOnly {
                values: BTreeMap::from([
                    ("EMO_WECHAT_KF_CORP_ID", OsString::from("ww-synthetic-corp")),
                    ("EMO_WECHAT_KF_OPEN_KF_ID", OsString::from("wkSYNTHETIC")),
                ]),
            },
        );
        assert_eq!(report.configured, ConfiguredState::Configured);
        assert_eq!(report.authorized, "not_checked");
        assert!(
            report
                .credential_refs
                .iter()
                .all(|item| !item.value_inspected)
        );
        assert!(
            !serde_json::to_string(&report)
                .unwrap()
                .contains("EMO_WECHAT_KF_CORP_SECRET=")
        );

        // A malformed metadata value fails closed without reading a secret.
        for (field, invalid) in [
            ("EMO_WECHAT_KF_CORP_ID", "  "),
            ("EMO_WECHAT_KF_OPEN_KF_ID", ""),
        ] {
            let mut values = BTreeMap::from([
                ("EMO_WECHAT_KF_CORP_ID", OsString::from("ww-synthetic-corp")),
                ("EMO_WECHAT_KF_OPEN_KF_ID", OsString::from("wkSYNTHETIC")),
            ]);
            values.insert(field, OsString::from(invalid));
            let report = diagnose_channel(descriptor, &SecretPresenceOnly { values });
            assert_eq!(
                report.configured,
                ConfiguredState::Invalid,
                "{field}={invalid:?}"
            );
        }
    }
}
