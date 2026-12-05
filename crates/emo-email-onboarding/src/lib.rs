//! Offline email onboarding contracts.
//!
//! This crate deliberately contains no HTTP, DNS, IMAP, SMTP, OAuth, or
//! Keychain implementation. It owns only the non-secret capability registry,
//! deterministic local address discovery, fail-closed remote-discovery policy
//! contracts, and the typed result returned by a future read-only preflight.
//!
//! It never creates a channel. Providers and mailboxes stay internal account
//! details of the single user-visible `email` channel; a future adapter must
//! consume these contracts from inside that channel and must keep credentials
//! behind the existing daemon-owned `SecretBytes` boundary.
//!
//! The discovery contracts never accept or transmit a credential.

use std::fmt;

use emo_core::SecretBytes;
use serde::{Deserialize, Serialize};

pub const REGISTRY_SCHEMA_VERSION: u16 = 1;
pub const MAX_DISCOVERY_RESPONSE_BYTES: usize = 256 * 1024;

/// Providers represented in the local, reviewed capability registry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderId {
    Gmail,
    Microsoft365Outlook,
    Icloud,
    Netease163,
    NeteaseEnterprise,
    QqMail,
    TencentExmail,
    Yahoo,
    Zoho,
    Fastmail,
    ProtonBridge,
    GenericImapSmtp,
}

impl ProviderId {
    pub const ALL: [Self; 12] = [
        Self::Gmail,
        Self::Microsoft365Outlook,
        Self::Icloud,
        Self::Netease163,
        Self::NeteaseEnterprise,
        Self::QqMail,
        Self::TencentExmail,
        Self::Yahoo,
        Self::Zoho,
        Self::Fastmail,
        Self::ProtonBridge,
        Self::GenericImapSmtp,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Gmail => "gmail",
            Self::Microsoft365Outlook => "microsoft-365-outlook",
            Self::Icloud => "icloud",
            Self::Netease163 => "netease-163",
            Self::NeteaseEnterprise => "netease-enterprise",
            Self::QqMail => "qq-mail",
            Self::TencentExmail => "tencent-exmail",
            Self::Yahoo => "yahoo",
            Self::Zoho => "zoho",
            Self::Fastmail => "fastmail",
            Self::ProtonBridge => "proton-bridge",
            Self::GenericImapSmtp => "generic-imap-smtp",
        }
    }
}

impl fmt::Display for ProviderId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// How much the registry entry is trusted. None of these levels means a live
/// account was verified; they only describe how the static data was sourced.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerifiedLevel {
    /// Endpoint details are sourced from a provider's published settings.
    OfficialStatic,
    /// A reviewed built-in registry entry, not a live account verification.
    Registry,
    /// Discovery is a hint and needs user confirmation before use.
    NeedsUserConfirmation,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Protocol {
    Imap,
    SmtpSubmission,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SecurityMode {
    ImplicitTls,
    StartTls,
    LocalBridgeTls,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsernameKind {
    FullAddress,
    LocalPart,
    Configured,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceEndpoint {
    pub protocol: Protocol,
    pub host: String,
    pub port: u16,
    pub security: SecurityMode,
    pub username: UsernameKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthKind {
    OAuth2,
    AppPassword,
    AuthorizationCode,
    /// Display-only refusal. This can never be enabled or automatically used.
    PrimaryPassword,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthProfile {
    pub kind: AuthKind,
    pub enabled: bool,
    pub allowed_for_automatic_flow: bool,
    pub user_action: String,
}

/// Static provider metadata, not an implementation claim.
///
/// `potential_read_imap` and `potential_send_smtp` only say that the registry
/// contains an endpoint. No mail transport or probe executor ships in this
/// crate, so the corresponding `*_implemented` flags are always false.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailCapabilities {
    pub potential_read_imap: bool,
    pub potential_send_smtp: bool,
    pub transport_implemented: bool,
    pub read_only_probe_implemented: bool,
    pub oauth: bool,
    pub app_password: bool,
    pub authorization_code: bool,
    pub local_bridge: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceRef {
    pub title: String,
    pub url: String,
}

/// Version of the reviewed pre-integration mail transport contract.
///
/// This is deliberately a local contract, not a dependency on the unmerged
/// email transport PR. It models the only combinations that transport can
/// currently represent: OAuth2/app-password auth and implicit TLS on 993/465.
pub const IMPLICIT_TLS_TRANSPORT_CONTRACT_VERSION: u16 = 1;

/// A reason a provider profile cannot be passed to the current transport
/// contract without an explicit, reviewed mapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransportMappingIssue {
    UnsupportedAuth(AuthKind),
    UnsupportedSecurityMode(SecurityMode),
    UnsupportedPort { protocol: Protocol, port: u16 },
}

/// Fail-closed assessment for a future provider-profile-to-transport mapping.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransportCompatibility {
    pub contract_version: u16,
    pub supported: bool,
    pub issues: Vec<TransportMappingIssue>,
}

/// Returned when a profile is not representable by the current transport
/// contract. No partial or lossy mapping is performed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("provider profile is incompatible with the implicit-TLS transport contract: {issues:?}")]
pub struct TransportMappingError {
    pub issues: Vec<TransportMappingIssue>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrivacyProfile {
    pub local_registry_only: bool,
    pub remote_queries_may_expose_domain: bool,
    pub full_address_sent_by_default: bool,
}

/// A domain matching rule of a built-in profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind", content = "value")]
pub enum DomainMatcher {
    Exact(String),
    Suffix(String),
}

/// A non-secret, auditable provider profile.
///
/// It intentionally has no password, token, refresh token, or message field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderProfile {
    pub schema_version: u16,
    pub id: ProviderId,
    pub display_name: String,
    pub matchers: Vec<DomainMatcher>,
    pub incoming: Option<ServiceEndpoint>,
    pub outgoing: Option<ServiceEndpoint>,
    pub auth: Vec<AuthProfile>,
    pub capabilities: MailCapabilities,
    pub onboarding: String,
    pub privacy: PrivacyProfile,
    pub source_refs: Vec<SourceRef>,
    pub verified_level: VerifiedLevel,
}

impl ProviderProfile {
    fn matches(&self, domain: &str) -> bool {
        self.matchers.iter().any(|matcher| match matcher {
            DomainMatcher::Exact(value) => value == domain,
            DomainMatcher::Suffix(value) => {
                domain == value || domain.ends_with(&format!(".{value}"))
            }
        })
    }

    fn match_specificity(&self, domain: &str) -> usize {
        self.matchers
            .iter()
            .filter_map(|matcher| match matcher {
                DomainMatcher::Exact(value) | DomainMatcher::Suffix(value)
                    if domain == value || domain.ends_with(&format!(".{value}")) =>
                {
                    Some(value.len())
                }
                _ => None,
            })
            .max()
            .unwrap_or_default()
    }

    /// No automatic authorization flow ships in this slice, so this is always
    /// false. It exists so callers can never infer a working one-click path
    /// from registry metadata.
    pub fn is_automatic_auth_available(&self) -> bool {
        self.auth
            .iter()
            .any(|auth| auth.enabled && auth.allowed_for_automatic_flow)
    }

    /// Assess this profile against the reviewed implicit-TLS transport
    /// contract. This crate provides no conversion into transport config.
    /// Future integration must call [`Self::validate_transport_mapping`] and
    /// fail closed on any unsupported auth, security mode, or port.
    pub fn transport_compatibility(&self) -> TransportCompatibility {
        let mut issues = Vec::new();
        for auth in &self.auth {
            if auth.enabled && !matches!(auth.kind, AuthKind::OAuth2 | AuthKind::AppPassword) {
                issues.push(TransportMappingIssue::UnsupportedAuth(auth.kind));
            }
        }
        for endpoint in [self.incoming.as_ref(), self.outgoing.as_ref()]
            .into_iter()
            .flatten()
        {
            if endpoint.security != SecurityMode::ImplicitTls {
                issues.push(TransportMappingIssue::UnsupportedSecurityMode(
                    endpoint.security,
                ));
            }
            let supported_port = match endpoint.protocol {
                Protocol::Imap => endpoint.port == 993,
                Protocol::SmtpSubmission => endpoint.port == 465,
            };
            if !supported_port {
                issues.push(TransportMappingIssue::UnsupportedPort {
                    protocol: endpoint.protocol,
                    port: endpoint.port,
                });
            }
        }
        TransportCompatibility {
            contract_version: IMPLICIT_TLS_TRANSPORT_CONTRACT_VERSION,
            supported: issues.is_empty(),
            issues,
        }
    }

    /// Fail closed unless every enabled auth mode and endpoint is representable
    /// by the current transport contract. A later integration PR must implement
    /// explicit mappings before relaxing this check.
    pub fn validate_transport_mapping(&self) -> Result<(), TransportMappingError> {
        let compatibility = self.transport_compatibility();
        if compatibility.supported {
            Ok(())
        } else {
            Err(TransportMappingError {
                issues: compatibility.issues,
            })
        }
    }
}

fn endpoint(
    protocol: Protocol,
    host: &str,
    port: u16,
    security: SecurityMode,
    username: UsernameKind,
) -> ServiceEndpoint {
    ServiceEndpoint {
        protocol,
        host: host.to_owned(),
        port,
        security,
        username,
    }
}

fn auth(kind: AuthKind, enabled: bool, action: &str) -> AuthProfile {
    AuthProfile {
        kind,
        enabled,
        // No authorization flow is implemented by this slice. Keeping this
        // false prevents metadata from being mistaken for a working one-click
        // authorization path.
        allowed_for_automatic_flow: false,
        user_action: action.to_owned(),
    }
}

fn capabilities(
    oauth: bool,
    app_password: bool,
    authorization_code: bool,
    local_bridge: bool,
) -> MailCapabilities {
    MailCapabilities {
        // Filled from endpoint presence by `profile`; never inferred from the
        // provider name alone.
        potential_read_imap: false,
        potential_send_smtp: false,
        transport_implemented: false,
        read_only_probe_implemented: false,
        oauth,
        app_password,
        authorization_code,
        local_bridge,
    }
}

#[allow(clippy::too_many_arguments)]
fn profile(
    id: ProviderId,
    display_name: &str,
    matchers: &[DomainMatcher],
    incoming: Option<ServiceEndpoint>,
    outgoing: Option<ServiceEndpoint>,
    auth: Vec<AuthProfile>,
    capabilities: MailCapabilities,
    onboarding: &str,
    verified_level: VerifiedLevel,
    source_refs: &[(&str, &str)],
) -> ProviderProfile {
    let capabilities = MailCapabilities {
        potential_read_imap: incoming.is_some(),
        potential_send_smtp: outgoing.is_some(),
        ..capabilities
    };
    ProviderProfile {
        schema_version: REGISTRY_SCHEMA_VERSION,
        id,
        display_name: display_name.to_owned(),
        matchers: matchers.to_vec(),
        incoming,
        outgoing,
        auth,
        capabilities,
        onboarding: onboarding.to_owned(),
        privacy: PrivacyProfile {
            local_registry_only: true,
            remote_queries_may_expose_domain: true,
            full_address_sent_by_default: false,
        },
        source_refs: source_refs
            .iter()
            .map(|(title, url)| SourceRef {
                title: (*title).to_owned(),
                url: (*url).to_owned(),
            })
            .collect(),
        verified_level,
    }
}

/// Return a fresh copy of every reviewed, non-secret built-in profile.
///
/// This is intentionally a function rather than a mutable or remotely updated
/// registry. A profile change therefore goes through code review and release.
pub fn builtin_profiles() -> Vec<ProviderProfile> {
    vec![
        profile(
            ProviderId::Gmail,
            "Gmail",
            &[
                DomainMatcher::Exact("gmail.com".into()),
                DomainMatcher::Exact("googlemail.com".into()),
            ],
            Some(endpoint(
                Protocol::Imap,
                "imap.gmail.com",
                993,
                SecurityMode::ImplicitTls,
                UsernameKind::FullAddress,
            )),
            Some(endpoint(
                Protocol::SmtpSubmission,
                "smtp.gmail.com",
                465,
                SecurityMode::ImplicitTls,
                UsernameKind::FullAddress,
            )),
            vec![
                auth(
                    AuthKind::OAuth2,
                    true,
                    "Use the provider-specific OAuth flow.",
                ),
                auth(
                    AuthKind::AppPassword,
                    true,
                    "Enable two-step verification and create an app password.",
                ),
                auth(
                    AuthKind::PrimaryPassword,
                    false,
                    "Primary account passwords are not accepted.",
                ),
            ],
            capabilities(true, true, false, false),
            "OAuth or an app password; Workspace administrator policies may apply.",
            VerifiedLevel::OfficialStatic,
            &[(
                "Gmail IMAP and SMTP",
                "https://developers.google.com/workspace/gmail/imap/imap-smtp",
            )],
        ),
        profile(
            ProviderId::Microsoft365Outlook,
            "Microsoft 365 / Outlook.com",
            &[
                DomainMatcher::Exact("outlook.com".into()),
                DomainMatcher::Exact("hotmail.com".into()),
                DomainMatcher::Exact("live.com".into()),
            ],
            Some(endpoint(
                Protocol::Imap,
                "outlook.office365.com",
                993,
                SecurityMode::ImplicitTls,
                UsernameKind::FullAddress,
            )),
            Some(endpoint(
                Protocol::SmtpSubmission,
                "smtp.office365.com",
                587,
                SecurityMode::StartTls,
                UsernameKind::FullAddress,
            )),
            vec![
                auth(
                    AuthKind::OAuth2,
                    true,
                    "Use delegated OAuth; organization consent may be required.",
                ),
                auth(
                    AuthKind::PrimaryPassword,
                    false,
                    "Primary account passwords are not accepted.",
                ),
            ],
            capabilities(true, false, false, false),
            "Delegated OAuth only in this slice; enterprise autodiscover and admin consent are not implemented.",
            VerifiedLevel::OfficialStatic,
            &[(
                "Microsoft OAuth for IMAP/SMTP",
                "https://learn.microsoft.com/en-us/exchange/client-developer/legacy-protocols/how-to-authenticate-an-imap-pop-smtp-application-by-using-oauth",
            )],
        ),
        profile(
            ProviderId::Icloud,
            "iCloud Mail",
            &[
                DomainMatcher::Exact("icloud.com".into()),
                DomainMatcher::Exact("me.com".into()),
                DomainMatcher::Exact("mac.com".into()),
            ],
            Some(endpoint(
                Protocol::Imap,
                "imap.mail.me.com",
                993,
                SecurityMode::ImplicitTls,
                UsernameKind::FullAddress,
            )),
            Some(endpoint(
                Protocol::SmtpSubmission,
                "smtp.mail.me.com",
                587,
                SecurityMode::StartTls,
                UsernameKind::FullAddress,
            )),
            vec![
                auth(
                    AuthKind::AppPassword,
                    true,
                    "Enable Apple two-factor authentication and create an app-specific password.",
                ),
                auth(
                    AuthKind::PrimaryPassword,
                    false,
                    "The Apple Account password is not accepted.",
                ),
            ],
            capabilities(false, true, false, false),
            "Use an Apple app-specific password; do not enter the Apple Account password.",
            VerifiedLevel::OfficialStatic,
            &[(
                "Apple iCloud Mail server settings",
                "https://support.apple.com/en-ie/102525",
            )],
        ),
        profile(
            ProviderId::Netease163,
            "网易 163 邮箱",
            &[DomainMatcher::Exact("163.com".into())],
            Some(endpoint(
                Protocol::Imap,
                "imap.163.com",
                993,
                SecurityMode::ImplicitTls,
                UsernameKind::FullAddress,
            )),
            Some(endpoint(
                Protocol::SmtpSubmission,
                "smtp.163.com",
                465,
                SecurityMode::ImplicitTls,
                UsernameKind::FullAddress,
            )),
            vec![
                auth(
                    AuthKind::AuthorizationCode,
                    true,
                    "Enable IMAP/SMTP in webmail and create an authorization code.",
                ),
                auth(
                    AuthKind::PrimaryPassword,
                    false,
                    "The primary mailbox password is not guessed or retried.",
                ),
            ],
            capabilities(false, false, true, false),
            "Static registry hint only; confirm the current webmail IMAP/SMTP settings before authorizing.",
            VerifiedLevel::NeedsUserConfirmation,
            &[(
                "Unconfirmed general reference: NetEase enterprise settings (not personal 163)",
                "https://www.163email.com.cn/help/343",
            )],
        ),
        profile(
            ProviderId::NeteaseEnterprise,
            "网易企业邮箱",
            &[DomainMatcher::Suffix("qiye.163.com".into())],
            Some(endpoint(
                Protocol::Imap,
                "imap.qiye.163.com",
                993,
                SecurityMode::ImplicitTls,
                UsernameKind::FullAddress,
            )),
            Some(endpoint(
                Protocol::SmtpSubmission,
                "smtp.qiye.163.com",
                994,
                SecurityMode::ImplicitTls,
                UsernameKind::FullAddress,
            )),
            vec![
                auth(
                    AuthKind::AuthorizationCode,
                    true,
                    "Ask the organization administrator to enable IMAP/SMTP and create a client code.",
                ),
                auth(
                    AuthKind::PrimaryPassword,
                    false,
                    "The primary mailbox password is not guessed or retried.",
                ),
            ],
            capabilities(false, false, true, false),
            "Enterprise administrator policy and regional endpoints must be confirmed.",
            VerifiedLevel::NeedsUserConfirmation,
            &[(
                "网易企业邮箱官方参数",
                "https://www.163email.com.cn/help/343",
            )],
        ),
        profile(
            ProviderId::QqMail,
            "QQ 邮箱",
            &[DomainMatcher::Exact("qq.com".into())],
            Some(endpoint(
                Protocol::Imap,
                "imap.qq.com",
                993,
                SecurityMode::ImplicitTls,
                UsernameKind::FullAddress,
            )),
            Some(endpoint(
                Protocol::SmtpSubmission,
                "smtp.qq.com",
                465,
                SecurityMode::ImplicitTls,
                UsernameKind::FullAddress,
            )),
            vec![
                auth(
                    AuthKind::AuthorizationCode,
                    true,
                    "Enable IMAP/SMTP in QQ Mail and create an authorization code.",
                ),
                auth(
                    AuthKind::PrimaryPassword,
                    false,
                    "The mailbox login password is not accepted.",
                ),
            ],
            capabilities(false, false, true, false),
            "Static registry hint only; provider settings and regional policy require user confirmation.",
            VerifiedLevel::NeedsUserConfirmation,
            &[(
                "Secondary integration reference: Tencent HiFlow QQ Mail",
                "https://hiflow.tencent.com/docs/applications/qq-mail/",
            )],
        ),
        profile(
            ProviderId::TencentExmail,
            "腾讯企业邮箱",
            &[DomainMatcher::Suffix("exmail.qq.com".into())],
            Some(endpoint(
                Protocol::Imap,
                "imap.exmail.qq.com",
                993,
                SecurityMode::ImplicitTls,
                UsernameKind::FullAddress,
            )),
            Some(endpoint(
                Protocol::SmtpSubmission,
                "smtp.exmail.qq.com",
                465,
                SecurityMode::ImplicitTls,
                UsernameKind::FullAddress,
            )),
            vec![
                auth(
                    AuthKind::AuthorizationCode,
                    true,
                    "Ask the organization administrator to enable client access and create a client code.",
                ),
                auth(
                    AuthKind::PrimaryPassword,
                    false,
                    "Do not retry the primary mailbox password.",
                ),
            ],
            capabilities(false, false, true, false),
            "Enterprise settings and administrator policy must be confirmed; this is not QQ personal mail.",
            VerifiedLevel::NeedsUserConfirmation,
            &[(
                "Unconfirmed reference: Tencent Exmail SSL settings (non-canonical domain)",
                "https://service.rtxmail.net/help/233.html",
            )],
        ),
        profile(
            ProviderId::Yahoo,
            "Yahoo Mail",
            &[
                DomainMatcher::Exact("yahoo.com".into()),
                DomainMatcher::Exact("ymail.com".into()),
                DomainMatcher::Exact("rocketmail.com".into()),
            ],
            Some(endpoint(
                Protocol::Imap,
                "imap.mail.yahoo.com",
                993,
                SecurityMode::ImplicitTls,
                UsernameKind::FullAddress,
            )),
            Some(endpoint(
                Protocol::SmtpSubmission,
                "smtp.mail.yahoo.com",
                465,
                SecurityMode::ImplicitTls,
                UsernameKind::FullAddress,
            )),
            vec![
                auth(
                    AuthKind::AppPassword,
                    true,
                    "Generate a Yahoo app password for the mail client.",
                ),
                auth(
                    AuthKind::PrimaryPassword,
                    false,
                    "The Yahoo account password is not accepted.",
                ),
            ],
            capabilities(false, true, false, false),
            "Generate an app password in Yahoo security settings.",
            VerifiedLevel::OfficialStatic,
            &[(
                "Yahoo IMAP server settings",
                "https://help.yahoo.com/kb/imap-settings-sln4075.html",
            )],
        ),
        profile(
            ProviderId::Zoho,
            "Zoho Mail",
            &[DomainMatcher::Exact("zoho.com".into())],
            Some(endpoint(
                Protocol::Imap,
                "imap.zoho.com",
                993,
                SecurityMode::ImplicitTls,
                UsernameKind::FullAddress,
            )),
            Some(endpoint(
                Protocol::SmtpSubmission,
                "smtp.zoho.com",
                465,
                SecurityMode::ImplicitTls,
                UsernameKind::FullAddress,
            )),
            vec![
                auth(
                    AuthKind::OAuth2,
                    true,
                    "Use only Zoho's protocol-specific OAuth registration.",
                ),
                auth(
                    AuthKind::AppPassword,
                    true,
                    "Create an application-specific password when policy requires it.",
                ),
                auth(
                    AuthKind::PrimaryPassword,
                    false,
                    "The primary account password is not accepted.",
                ),
            ],
            capabilities(true, true, false, false),
            "The data center and plan may change endpoints; confirm the profile before use.",
            VerifiedLevel::NeedsUserConfirmation,
            &[(
                "Zoho IMAP access",
                "https://www.zoho.com/mail/help/imap-access.html",
            )],
        ),
        profile(
            ProviderId::Fastmail,
            "Fastmail",
            &[
                DomainMatcher::Exact("fastmail.com".into()),
                DomainMatcher::Exact("fastmail.fm".into()),
            ],
            Some(endpoint(
                Protocol::Imap,
                "imap.fastmail.com",
                993,
                SecurityMode::ImplicitTls,
                UsernameKind::FullAddress,
            )),
            Some(endpoint(
                Protocol::SmtpSubmission,
                "smtp.fastmail.com",
                465,
                SecurityMode::ImplicitTls,
                UsernameKind::FullAddress,
            )),
            vec![
                auth(
                    AuthKind::OAuth2,
                    true,
                    "Use Fastmail's registered OAuth client policy.",
                ),
                auth(
                    AuthKind::AppPassword,
                    true,
                    "Create a protocol-limited app password.",
                ),
                auth(
                    AuthKind::PrimaryPassword,
                    false,
                    "The primary account password is not accepted.",
                ),
            ],
            capabilities(true, true, false, false),
            "OAuth registration and app-password policy are provider-specific and not implemented here.",
            VerifiedLevel::NeedsUserConfirmation,
            &[(
                "Fastmail server names and ports",
                "https://www.fastmail.help/hc/en-us/articles/1500000278342-Server-names-and-ports",
            )],
        ),
        profile(
            ProviderId::ProtonBridge,
            "Proton Mail Bridge",
            &[],
            Some(endpoint(
                Protocol::Imap,
                "127.0.0.1",
                1143,
                SecurityMode::LocalBridgeTls,
                UsernameKind::Configured,
            )),
            Some(endpoint(
                Protocol::SmtpSubmission,
                "127.0.0.1",
                1025,
                SecurityMode::LocalBridgeTls,
                UsernameKind::Configured,
            )),
            vec![
                auth(
                    AuthKind::AppPassword,
                    true,
                    "Start a local Proton Mail Bridge and use its generated password.",
                ),
                auth(
                    AuthKind::PrimaryPassword,
                    false,
                    "The Proton account password is not sent to a mail client.",
                ),
            ],
            capabilities(false, true, false, true),
            "Only a user-confirmed local Bridge is supported; public Proton endpoints are not inferred.",
            VerifiedLevel::NeedsUserConfirmation,
            &[(
                "Proton Bridge setup",
                "https://proton.me/support/imap-smtp-and-pop3-setup",
            )],
        ),
        profile(
            ProviderId::GenericImapSmtp,
            "Generic IMAP/SMTP",
            &[],
            None,
            None,
            vec![
                auth(
                    AuthKind::AppPassword,
                    true,
                    "Enter a provider-issued app password or authorization code.",
                ),
                auth(
                    AuthKind::AuthorizationCode,
                    true,
                    "Enter a provider-issued authorization code.",
                ),
                auth(
                    AuthKind::PrimaryPassword,
                    false,
                    "Primary passwords are never guessed or enabled by discovery.",
                ),
            ],
            capabilities(false, true, true, false),
            "Manually provide confirmed TLS IMAP and SMTP submission endpoints.",
            VerifiedLevel::NeedsUserConfirmation,
            &[(
                "RFC 8314 TLS for email",
                "https://datatracker.ietf.org/doc/html/rfc8314",
            )],
        ),
    ]
}

/// The generic fallback profile used when no built-in domain matches.
pub fn generic_profile() -> ProviderProfile {
    builtin_profiles()
        .into_iter()
        .find(|profile| profile.id == ProviderId::GenericImapSmtp)
        .expect("the registry always contains the generic profile")
}

/// A parsed address held in memory for this discovery operation.
///
/// Its `Debug`, `Display`, and serialized forms are masked so that accidental
/// diagnostics, CLI output, or IPC payloads do not carry the full address.
/// This type is not a credential and is never persisted by this crate.
#[derive(Clone, PartialEq, Eq)]
pub struct EmailAddress {
    normalized: String,
    domain: String,
}

impl EmailAddress {
    pub fn parse(input: &str) -> Result<Self, DiscoveryError> {
        // Reject control characters before trimming: a trailing newline must
        // never be silently accepted as part of an address.
        if input.chars().any(|character| character.is_control()) {
            return Err(DiscoveryError::InvalidAddress(AddressError::ControlOrEmpty));
        }
        let input = input.trim();
        if input.is_empty() {
            return Err(DiscoveryError::InvalidAddress(AddressError::ControlOrEmpty));
        }
        if input.chars().filter(|character| *character == '@').count() != 1 {
            return Err(DiscoveryError::InvalidAddress(AddressError::WrongAtCount));
        }
        let (local, domain) = input.split_once('@').expect("checked exactly one @ above");
        if local.is_empty() || domain.is_empty() || local.chars().any(char::is_whitespace) {
            return Err(DiscoveryError::InvalidAddress(
                AddressError::EmptyOrWhitespace,
            ));
        }

        // IDN conversion is intentionally not guessed in this first slice. A
        // future IDNA parser can be added behind the same fail-closed boundary.
        if !domain.is_ascii() {
            return Err(DiscoveryError::InvalidAddress(
                AddressError::UnsupportedDomain,
            ));
        }
        let domain = domain.to_ascii_lowercase();
        if !valid_domain(&domain) {
            return Err(DiscoveryError::InvalidAddress(AddressError::InvalidDomain));
        }
        // Preserve the local part: RFC 5321 allows it to be case-sensitive.
        // Only the domain is normalized for registry matching.
        Ok(Self {
            normalized: format!("{local}@{domain}"),
            domain,
        })
    }

    /// The normalized full address. Callers must not log or persist it.
    pub fn as_str(&self) -> &str {
        &self.normalized
    }

    pub fn domain(&self) -> &str {
        &self.domain
    }

    /// The masked form, safe for output.
    pub fn masked(&self) -> String {
        redact_address(&self.normalized)
    }
}

impl fmt::Debug for EmailAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EmailAddress")
            .field("value", &self.masked())
            .finish()
    }
}

impl fmt::Display for EmailAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.masked())
    }
}

impl Serialize for EmailAddress {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.masked())
    }
}

fn redact_address(address: &str) -> String {
    let Some((local, domain)) = address.split_once('@') else {
        return "<redacted>".to_owned();
    };
    let marker = local.chars().next().unwrap_or('*');
    format!("{marker}***@{domain}")
}

fn valid_domain(domain: &str) -> bool {
    if domain.len() > 253
        || domain.starts_with('.')
        || domain.ends_with('.')
        || domain.contains("..")
    {
        return false;
    }
    domain.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum AddressError {
    ControlOrEmpty,
    WrongAtCount,
    EmptyOrWhitespace,
    UnsupportedDomain,
    InvalidDomain,
}

#[derive(Debug, thiserror::Error)]
pub enum DiscoveryError {
    #[error("invalid email address ({0:?})")]
    InvalidAddress(AddressError),
}

/// The only source used by the pure local discovery function.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiscoverySource {
    LocalRegistry,
    GenericFallback,
    ProviderAutoconfig,
    ExchangeAutodiscover,
    DnsSrv,
    MozillaIspdb,
}

/// A planned remote query. It is a contract only: this crate never executes
/// it. All remote sources are disabled by default in the first slice.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteDiscoveryPolicy {
    pub source: DiscoverySource,
    pub enabled: bool,
    /// HTTPS for HTTP-based sources; TLS-only SRV endpoints for DNS sources.
    pub require_tls: bool,
    pub query_domain_only: bool,
    pub allow_redirects: bool,
    pub max_response_bytes: usize,
}

impl RemoteDiscoveryPolicy {
    pub const fn fail_closed(source: DiscoverySource) -> Self {
        Self {
            source,
            enabled: false,
            require_tls: true,
            query_domain_only: true,
            allow_redirects: false,
            max_response_bytes: MAX_DISCOVERY_RESPONSE_BYTES,
        }
    }
}

/// Policies for all future standards-based discovery mechanisms.
pub fn remote_discovery_policies() -> Vec<RemoteDiscoveryPolicy> {
    vec![
        RemoteDiscoveryPolicy::fail_closed(DiscoverySource::ExchangeAutodiscover),
        RemoteDiscoveryPolicy::fail_closed(DiscoverySource::ProviderAutoconfig),
        RemoteDiscoveryPolicy::fail_closed(DiscoverySource::DnsSrv),
        RemoteDiscoveryPolicy::fail_closed(DiscoverySource::MozillaIspdb),
    ]
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteDiscoveryPlan {
    pub source: DiscoverySource,
    pub domain: String,
    pub policy: RemoteDiscoveryPolicy,
}

/// Result of a local-only discovery pass. `remote_fallbacks` are placeholders
/// for a later opt-in phase and are never executed here.
#[derive(Clone, PartialEq, Eq, Serialize)]
pub struct DiscoveryResult {
    pub address: EmailAddress,
    pub provider: Option<ProviderId>,
    pub profile: Option<ProviderProfile>,
    /// Fail-closed assessment for a future transport mapping. This slice does
    /// not perform that mapping.
    pub transport_compatibility: Option<TransportCompatibility>,
    pub source: DiscoverySource,
    pub remote_fallbacks: Vec<RemoteDiscoveryPlan>,
    pub requires_user_confirmation: bool,
}

impl fmt::Debug for DiscoveryResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DiscoveryResult")
            .field("address", &self.address)
            .field("provider", &self.provider)
            .field("profile", &self.profile.as_ref().map(|profile| profile.id))
            .field("transport_compatibility", &self.transport_compatibility)
            .field("source", &self.source)
            .field(
                "remote_fallbacks",
                &self
                    .remote_fallbacks
                    .iter()
                    .map(|step| step.source)
                    .collect::<Vec<_>>(),
            )
            .field(
                "requires_user_confirmation",
                &self.requires_user_confirmation,
            )
            .finish()
    }
}

/// Pure domain-to-provider discovery. It performs no DNS, HTTP, IMAP, SMTP,
/// OAuth, Keychain, or filesystem operation.
pub fn discover_email(input: &str) -> Result<DiscoveryResult, DiscoveryError> {
    let address = EmailAddress::parse(input)?;
    let matched = builtin_profiles()
        .into_iter()
        .filter(|profile| profile.matches(address.domain()))
        .max_by_key(|profile| profile.match_specificity(address.domain()));

    let (provider, profile, source) = match matched {
        Some(profile) => (
            Some(profile.id),
            Some(profile),
            DiscoverySource::LocalRegistry,
        ),
        None => (
            None,
            Some(generic_profile()),
            DiscoverySource::GenericFallback,
        ),
    };

    let domain = address.domain().to_owned();
    let transport_compatibility = profile
        .as_ref()
        .map(ProviderProfile::transport_compatibility);
    Ok(DiscoveryResult {
        address,
        provider,
        requires_user_confirmation: true,
        profile,
        transport_compatibility,
        source,
        remote_fallbacks: remote_discovery_policies()
            .into_iter()
            .map(|policy| RemoteDiscoveryPlan {
                source: policy.source,
                domain: domain.clone(),
                policy,
            })
            .collect(),
    })
}

/// Resolve only a domain using the same local registry as [`discover_email`].
pub fn provider_for_domain(domain: &str) -> Option<ProviderId> {
    let normalized = domain.trim().to_ascii_lowercase();
    if !valid_domain(&normalized) {
        return None;
    }
    builtin_profiles()
        .into_iter()
        .filter(|profile| profile.matches(&normalized))
        .max_by_key(|profile| profile.match_specificity(&normalized))
        .map(|profile| profile.id)
}

/// Whether an endpoint host is syntactically acceptable for a future adapter.
///
/// This checks syntax only, not trust. Registry hosts are compiled-in and
/// remote discovery is disabled; a future remote candidate must still pass
/// TLS hostname validation and explicit user confirmation.
pub fn is_valid_endpoint_host(host: &str) -> bool {
    if host == "127.0.0.1" || host == "::1" || host == "localhost" {
        return true;
    }
    valid_domain(host)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreflightService {
    Imap,
    Smtp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreflightStage {
    Dns,
    Tls,
    Capability,
    ReadOnlyMailbox,
    Authentication,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreflightFailureCode {
    NotAttempted,
    DnsUnavailable,
    TlsRejected,
    HostnameMismatch,
    UnsupportedSecurity,
    CapabilityUnavailable,
    AuthenticationRequired,
    AuthenticationRejected,
    ServiceDisabled,
    Timeout,
    PolicyRejected,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreflightFailure {
    pub service: PreflightService,
    pub stage: PreflightStage,
    pub code: PreflightFailureCode,
    pub remediation: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServicePreflight {
    pub service: PreflightService,
    pub passed: bool,
    pub failure: Option<PreflightFailure>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreflightOutcome {
    Passed,
    Partial,
    Failed,
}

/// The side effects a read-only preflight must never perform.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ReadOnlyGuarantee {
    pub allows_message_submission: bool,
    pub allows_body_fetch: bool,
    pub allows_seen_mutation: bool,
    pub allows_smtp_mail_commands: bool,
}

/// Typed, metadata-only result of a future explicit read-only connectivity
/// check. It deliberately has no server response, address, credential, or
/// message content field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreflightReport {
    pub provider: Option<ProviderId>,
    pub imap: ServicePreflight,
    pub smtp: ServicePreflight,
    pub outcome: PreflightOutcome,
    pub guarantee: ReadOnlyGuarantee,
}

impl PreflightReport {
    /// The fail-closed report: nothing was probed.
    pub fn not_attempted(provider: Option<ProviderId>) -> Self {
        let failure = |service: PreflightService| PreflightFailure {
            service,
            stage: PreflightStage::Dns,
            code: PreflightFailureCode::NotAttempted,
            remediation: "An explicit user action is required before a connectivity check.".into(),
        };
        Self {
            provider,
            imap: ServicePreflight {
                service: PreflightService::Imap,
                passed: false,
                failure: Some(failure(PreflightService::Imap)),
            },
            smtp: ServicePreflight {
                service: PreflightService::Smtp,
                passed: false,
                failure: Some(failure(PreflightService::Smtp)),
            },
            outcome: PreflightOutcome::Failed,
            guarantee: ReadOnlyGuarantee::default(),
        }
    }
}

/// The only credential-shaped input a future network adapter may receive:
/// the existing daemon-owned zeroizing boundary. Discovery itself never
/// receives this value.
pub trait ReadOnlyPreflightAdapter {
    fn run(&self, provider: Option<ProviderId>, credential: &SecretBytes) -> PreflightReport;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_contains_expected_profiles_and_no_automatic_auth() {
        let profiles = builtin_profiles();
        assert_eq!(profiles.len(), ProviderId::ALL.len());
        for profile in &profiles {
            assert_eq!(profile.schema_version, REGISTRY_SCHEMA_VERSION);
            assert!(
                profile
                    .auth
                    .iter()
                    .filter(|auth| auth.kind == AuthKind::PrimaryPassword)
                    .all(|auth| !auth.enabled && !auth.allowed_for_automatic_flow)
            );
            assert!(!profile.is_automatic_auth_available());
            assert!(!profile.privacy.full_address_sent_by_default);
            assert!(profile.source_refs.iter().all(|reference| {
                reference.url.starts_with("https://") && !reference.title.is_empty()
            }));
            for endpoint in [profile.incoming.as_ref(), profile.outgoing.as_ref()]
                .into_iter()
                .flatten()
            {
                assert!(is_valid_endpoint_host(&endpoint.host));
            }
        }
    }

    #[test]
    fn capability_metadata_never_claims_implemented_transport_or_probe() {
        for profile in builtin_profiles() {
            assert_eq!(
                profile.capabilities.potential_read_imap,
                profile.incoming.is_some(),
                "{} read capability must match endpoint presence",
                profile.id
            );
            assert_eq!(
                profile.capabilities.potential_send_smtp,
                profile.outgoing.is_some(),
                "{} send capability must match endpoint presence",
                profile.id
            );
            assert!(!profile.capabilities.transport_implemented);
            assert!(!profile.capabilities.read_only_probe_implemented);
        }
    }

    #[test]
    fn generic_profile_has_no_endpoint_capabilities() {
        let profile = generic_profile();
        assert!(profile.incoming.is_none());
        assert!(profile.outgoing.is_none());
        assert!(!profile.capabilities.potential_read_imap);
        assert!(!profile.capabilities.potential_send_smtp);
        assert!(!profile.capabilities.transport_implemented);
        assert!(!profile.capabilities.read_only_probe_implemented);
        let json = serde_json::to_string(&profile).unwrap();
        assert!(json.contains("\"potential_read_imap\":false"));
        assert!(json.contains("\"potential_send_smtp\":false"));
        assert!(json.contains("\"read_only_probe_implemented\":false"));
    }

    #[test]
    fn transport_mapping_contract_fails_closed_for_known_incompatible_profiles() {
        let profiles = builtin_profiles();
        let profile = |id| {
            profiles
                .iter()
                .find(|profile| profile.id == id)
                .expect("registry profile")
        };

        for id in [
            ProviderId::Netease163,
            ProviderId::QqMail,
            ProviderId::TencentExmail,
        ] {
            let compatibility = profile(id).transport_compatibility();
            assert!(!compatibility.supported);
            assert!(
                compatibility
                    .issues
                    .contains(&TransportMappingIssue::UnsupportedAuth(
                        AuthKind::AuthorizationCode
                    ))
            );
            assert!(profile(id).validate_transport_mapping().is_err());
        }

        let microsoft = profile(ProviderId::Microsoft365Outlook).transport_compatibility();
        assert!(!microsoft.supported);
        assert!(
            microsoft
                .issues
                .contains(&TransportMappingIssue::UnsupportedSecurityMode(
                    SecurityMode::StartTls
                ))
        );
        assert!(
            microsoft
                .issues
                .contains(&TransportMappingIssue::UnsupportedPort {
                    protocol: Protocol::SmtpSubmission,
                    port: 587,
                })
        );

        let icloud = profile(ProviderId::Icloud).transport_compatibility();
        assert!(!icloud.supported);
        assert!(
            icloud
                .issues
                .contains(&TransportMappingIssue::UnsupportedSecurityMode(
                    SecurityMode::StartTls
                ))
        );
        assert!(
            icloud
                .issues
                .contains(&TransportMappingIssue::UnsupportedPort {
                    protocol: Protocol::SmtpSubmission,
                    port: 587,
                })
        );

        let netease_enterprise = profile(ProviderId::NeteaseEnterprise).transport_compatibility();
        assert!(!netease_enterprise.supported);
        assert!(
            netease_enterprise
                .issues
                .contains(&TransportMappingIssue::UnsupportedPort {
                    protocol: Protocol::SmtpSubmission,
                    port: 994,
                })
        );

        let proton = profile(ProviderId::ProtonBridge).transport_compatibility();
        assert!(!proton.supported);
        assert!(
            proton
                .issues
                .contains(&TransportMappingIssue::UnsupportedSecurityMode(
                    SecurityMode::LocalBridgeTls
                ))
        );
        assert!(
            proton
                .issues
                .contains(&TransportMappingIssue::UnsupportedPort {
                    protocol: Protocol::Imap,
                    port: 1143,
                })
        );
        assert!(
            proton
                .issues
                .contains(&TransportMappingIssue::UnsupportedPort {
                    protocol: Protocol::SmtpSubmission,
                    port: 1025,
                })
        );
    }

    #[test]
    fn transport_mapping_contract_accepts_only_representable_profiles() {
        for profile in builtin_profiles() {
            let compatibility = profile.transport_compatibility();
            if compatibility.supported {
                assert!(profile.validate_transport_mapping().is_ok());
            } else {
                assert!(profile.validate_transport_mapping().is_err());
            }
        }
        let gmail = builtin_profiles()
            .into_iter()
            .find(|profile| profile.id == ProviderId::Gmail)
            .unwrap();
        assert!(gmail.validate_transport_mapping().is_ok());
    }

    #[test]
    fn uncertain_sources_are_explicitly_downgraded() {
        let profiles = builtin_profiles();
        let source_title = |id| {
            profiles
                .iter()
                .find(|profile| profile.id == id)
                .expect("registry profile")
                .source_refs
                .iter()
                .map(|source| source.title.as_str())
                .collect::<Vec<_>>()
        };
        assert!(
            source_title(ProviderId::Netease163)
                .iter()
                .any(|title| title.contains("Unconfirmed general reference"))
        );
        assert!(
            source_title(ProviderId::TencentExmail)
                .iter()
                .any(|title| title.contains("Unconfirmed reference"))
        );
        assert!(
            source_title(ProviderId::QqMail)
                .iter()
                .any(|title| title.contains("Secondary integration reference"))
        );
    }

    #[test]
    fn personal_and_enterprise_chinese_mailboxes_stay_separate() {
        assert_eq!(provider_for_domain("qq.com"), Some(ProviderId::QqMail));
        assert_eq!(
            provider_for_domain("exmail.qq.com"),
            Some(ProviderId::TencentExmail)
        );
        assert_eq!(provider_for_domain("163.com"), Some(ProviderId::Netease163));
        assert_eq!(
            provider_for_domain("qiye.163.com"),
            Some(ProviderId::NeteaseEnterprise)
        );
        assert_ne!(
            provider_for_domain("qq.com"),
            provider_for_domain("exmail.qq.com")
        );
    }

    #[test]
    fn known_domains_are_purely_discovered_locally() {
        assert_eq!(provider_for_domain("GMAIL.COM"), Some(ProviderId::Gmail));
        assert_eq!(
            provider_for_domain("outlook.com"),
            Some(ProviderId::Microsoft365Outlook)
        );
        assert_eq!(provider_for_domain("company.example"), None);
        assert_eq!(provider_for_domain("imap.gmail.com"), None);
        assert_eq!(provider_for_domain("not a domain"), None);
    }

    #[test]
    fn discovery_never_places_the_full_address_in_debug_or_serialized_output() {
        let result = discover_email("alice+secret@gmail.com").unwrap();
        let debug = format!("{result:?}");
        let json = serde_json::to_string(&result).unwrap();
        assert!(!debug.contains("alice+secret@gmail.com"));
        assert!(!json.contains("alice+secret@gmail.com"));
        assert!(debug.contains("a***@gmail.com"));
        assert!(json.contains("a***@gmail.com"));
        assert_eq!(result.provider, Some(ProviderId::Gmail));
        assert_eq!(result.source, DiscoverySource::LocalRegistry);
        assert!(
            result
                .remote_fallbacks
                .iter()
                .all(|step| !step.policy.enabled)
        );
    }

    #[test]
    fn unknown_domains_fall_back_to_the_generic_profile() {
        let result = discover_email("user@corp.example").unwrap();
        assert_eq!(result.provider, None);
        assert_eq!(result.source, DiscoverySource::GenericFallback);
        assert_eq!(
            result.profile.as_ref().map(|profile| profile.id),
            Some(ProviderId::GenericImapSmtp)
        );
        assert!(
            result
                .profile
                .as_ref()
                .expect("generic profile")
                .incoming
                .is_none()
        );
    }

    #[test]
    fn malformed_addresses_fail_without_echoing_input() {
        for input in [
            "alice@example.com\r\nX-Header: secret",
            "a@@example.com",
            "alice@",
            "alice@bücher.example",
        ] {
            let error = discover_email(input).unwrap_err();
            let debug = format!("{error:?}");
            assert!(!debug.contains(input));
        }
    }

    #[test]
    fn preflight_result_is_metadata_only_and_read_only_by_default() {
        let report = PreflightReport::not_attempted(Some(ProviderId::Gmail));
        assert_eq!(report.outcome, PreflightOutcome::Failed);
        assert_eq!(report.guarantee, ReadOnlyGuarantee::default());
        let json = serde_json::to_string(&report).unwrap();
        for forbidden in [
            "password",
            "token",
            "content",
            "payload",
            "server_response",
            "@",
        ] {
            assert!(!json.contains(forbidden));
        }
        assert!(!report.guarantee.allows_body_fetch);
    }

    #[test]
    fn secret_boundary_debug_is_redacted() {
        let credential = SecretBytes::from_text("synthetic-never-log-this");
        assert!(!format!("{credential:?}").contains("synthetic-never-log-this"));
    }

    #[test]
    fn remote_policies_are_fail_closed_and_domain_only() {
        for policy in remote_discovery_policies() {
            assert!(!policy.enabled);
            assert!(policy.require_tls);
            assert!(policy.query_domain_only);
            assert!(!policy.allow_redirects);
            assert_eq!(policy.max_response_bytes, MAX_DISCOVERY_RESPONSE_BYTES);
        }
    }

    #[test]
    fn endpoint_host_policy_rejects_unsafe_hosts() {
        assert!(is_valid_endpoint_host("imap.gmail.com"));
        assert!(is_valid_endpoint_host("127.0.0.1"));
        assert!(is_valid_endpoint_host("imap.gmail.com.evil.example"));
        assert!(!is_valid_endpoint_host("http://imap.gmail.com"));
        assert!(!is_valid_endpoint_host(""));
    }
}
