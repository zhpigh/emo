//! Built-in offline automatic email provider discovery.
//!
//! Resolves standard IMAP and SMTP endpoints deterministically from an email
//! address domain (Gmail, Outlook/Exchange, iCloud, QQ Mail, Tencent Exmail,
//! NetEase 163/126/Enterprise, Fastmail, Yahoo, Zoho, Proton Bridge, and
//! Generic IMAP/SMTP fallback) with zero network queries and zero address leaks
//! in debug/serialized output.

use std::fmt;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderId {
    Gmail,
    Microsoft365Outlook,
    Icloud,
    QqMail,
    TencentExmail,
    FeishuMail,
    AliyunEnterprise,
    Netease163,
    Netease126,
    NeteaseYeah,
    NeteaseEnterprise,
    Fastmail,
    Yahoo,
    Zoho,
    ProtonBridge,
    GenericImapSmtp,
}

impl ProviderId {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Gmail => "gmail",
            Self::Microsoft365Outlook => "microsoft-365-outlook",
            Self::Icloud => "icloud",
            Self::QqMail => "qq-mail",
            Self::TencentExmail => "tencent-exmail",
            Self::FeishuMail => "feishu-mail",
            Self::AliyunEnterprise => "aliyun-enterprise",
            Self::Netease163 => "netease-163",
            Self::Netease126 => "netease-126",
            Self::NeteaseYeah => "netease-yeah",
            Self::NeteaseEnterprise => "netease-enterprise",
            Self::Fastmail => "fastmail",
            Self::Yahoo => "yahoo",
            Self::Zoho => "zoho",
            Self::ProtonBridge => "proton-bridge",
            Self::GenericImapSmtp => "generic-imap-smtp",
        }
    }

    pub fn from_name(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "gmail" => Some(Self::Gmail),
            "outlook" | "microsoft-365-outlook" | "exchange" | "office365" | "m365" => {
                Some(Self::Microsoft365Outlook)
            }
            "icloud" => Some(Self::Icloud),
            "qq" | "qq-mail" => Some(Self::QqMail),
            "exmail" | "wecom-exmail" | "tencent-exmail" => Some(Self::TencentExmail),
            "feishu" | "feishu-mail" | "lark" | "lark-mail" => Some(Self::FeishuMail),
            "aliyun" | "qiye-aliyun" | "aliyun-enterprise" | "dingtalk-mail" => {
                Some(Self::AliyunEnterprise)
            }
            "163" | "netease-163" | "mailmaster" => Some(Self::Netease163),
            "126" | "netease-126" => Some(Self::Netease126),
            "yeah" | "netease-yeah" => Some(Self::NeteaseYeah),
            "qiye-163" | "netease-enterprise" => Some(Self::NeteaseEnterprise),
            "fastmail" => Some(Self::Fastmail),
            "yahoo" => Some(Self::Yahoo),
            "zoho" => Some(Self::Zoho),
            "proton" | "proton-bridge" => Some(Self::ProtonBridge),
            "generic" | "generic-imap-smtp" => Some(Self::GenericImapSmtp),
            _ => None,
        }
    }
}

impl fmt::Display for ProviderId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SecurityMode {
    ImplicitTls,
    StartTls,
}

impl SecurityMode {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "implicit_tls" | "implicit-tls" | "tls" | "ssl" => Ok(Self::ImplicitTls),
            "starttls" | "start_tls" | "start-tls" => Ok(Self::StartTls),
            _ => Err("email security mode must be implicit_tls or starttls".to_owned()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailEndpoint {
    pub host: String,
    pub port: u16,
    pub security: SecurityMode,
}

impl MailEndpoint {
    pub fn validate(&self) -> Result<(), String> {
        if !is_valid_host(&self.host) {
            return Err("mail endpoint host is invalid".to_owned());
        }
        if self.port == 0 {
            return Err("mail endpoint port must be non-zero".to_owned());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderProfile {
    pub id: ProviderId,
    pub display_name: String,
    pub imap: Option<MailEndpoint>,
    pub smtp: Option<MailEndpoint>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiscoverySource {
    ExplicitProvider,
    LocalRegistry,
    DnsMxSrv,
    GenericFallback,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveryResult {
    /// Masked address (`a***@domain`) so full personal addresses never appear
    /// in logs, Debug, or serialized diagnostics.
    pub masked_address: String,
    pub domain: String,
    pub provider: ProviderId,
    pub source: DiscoverySource,
    pub profile: ProviderProfile,
}

pub fn is_valid_email_address(address: &str) -> bool {
    let trimmed = address.trim();
    if trimmed.is_empty()
        || trimmed.len() > 254
        || trimmed
            .bytes()
            .any(|b| b <= 0x20 || b >= 0x7f || matches!(b, b'<' | b'>' | b',' | b';' | b'"'))
    {
        return false;
    }
    let Some((local, domain)) = trimmed.split_once('@') else {
        return false;
    };
    if local.is_empty() || local.len() > 64 || domain.contains('@') {
        return false;
    }
    is_valid_domain(domain)
}

pub fn is_valid_domain(domain: &str) -> bool {
    if domain.is_empty() || domain.len() > 253 || !domain.contains('.') {
        return false;
    }
    domain.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    })
}

pub fn is_valid_host(host: &str) -> bool {
    if host == "127.0.0.1" || host == "localhost" {
        return true;
    }
    is_valid_domain(host)
}

pub fn mask_address(address: &str) -> Result<(String, String), String> {
    if !is_valid_email_address(address) {
        // Deliberately do not echo the malformed address.
        return Err("email address is malformed".to_owned());
    }
    let trimmed = address.trim();
    let (local, domain) = trimmed
        .split_once('@')
        .ok_or_else(|| "email address is malformed".to_owned())?;
    let domain_lower = domain.to_ascii_lowercase();
    let first = local.chars().next().unwrap_or('*');
    Ok((format!("{first}***@{domain_lower}"), domain_lower))
}

pub fn profile_for_provider(id: ProviderId) -> ProviderProfile {
    let ep = |host: &str, port: u16, security: SecurityMode| MailEndpoint {
        host: host.to_owned(),
        port,
        security,
    };
    match id {
        ProviderId::Gmail => ProviderProfile {
            id,
            display_name: "Gmail".to_owned(),
            imap: Some(ep("imap.gmail.com", 993, SecurityMode::ImplicitTls)),
            smtp: Some(ep("smtp.gmail.com", 465, SecurityMode::ImplicitTls)),
        },
        ProviderId::Microsoft365Outlook => ProviderProfile {
            id,
            display_name: "Microsoft 365 / Outlook.com".to_owned(),
            imap: Some(ep("outlook.office365.com", 993, SecurityMode::ImplicitTls)),
            smtp: Some(ep("smtp.office365.com", 587, SecurityMode::StartTls)),
        },
        ProviderId::Icloud => ProviderProfile {
            id,
            display_name: "iCloud Mail".to_owned(),
            imap: Some(ep("imap.mail.me.com", 993, SecurityMode::ImplicitTls)),
            smtp: Some(ep("smtp.mail.me.com", 587, SecurityMode::StartTls)),
        },
        ProviderId::QqMail => ProviderProfile {
            id,
            display_name: "QQ 邮箱".to_owned(),
            imap: Some(ep("imap.qq.com", 993, SecurityMode::ImplicitTls)),
            smtp: Some(ep("smtp.qq.com", 465, SecurityMode::ImplicitTls)),
        },
        ProviderId::TencentExmail => ProviderProfile {
            id,
            display_name: "企业微信邮箱 / 腾讯企业邮箱".to_owned(),
            imap: Some(ep("imap.exmail.qq.com", 993, SecurityMode::ImplicitTls)),
            smtp: Some(ep("smtp.exmail.qq.com", 465, SecurityMode::ImplicitTls)),
        },
        ProviderId::FeishuMail => ProviderProfile {
            id,
            display_name: "飞书邮箱 (Feishu Mail)".to_owned(),
            imap: Some(ep("imap.feishu.cn", 993, SecurityMode::ImplicitTls)),
            smtp: Some(ep("smtp.feishu.cn", 465, SecurityMode::ImplicitTls)),
        },
        ProviderId::AliyunEnterprise => ProviderProfile {
            id,
            display_name: "钉钉 / 阿里企业邮箱".to_owned(),
            imap: Some(ep("imap.qiye.aliyun.com", 993, SecurityMode::ImplicitTls)),
            smtp: Some(ep("smtp.qiye.aliyun.com", 465, SecurityMode::ImplicitTls)),
        },
        ProviderId::Netease163 => ProviderProfile {
            id,
            display_name: "网易 163 邮箱".to_owned(),
            imap: Some(ep("imap.163.com", 993, SecurityMode::ImplicitTls)),
            smtp: Some(ep("smtp.163.com", 465, SecurityMode::ImplicitTls)),
        },
        ProviderId::Netease126 => ProviderProfile {
            id,
            display_name: "网易 126 邮箱".to_owned(),
            imap: Some(ep("imap.126.com", 993, SecurityMode::ImplicitTls)),
            smtp: Some(ep("smtp.126.com", 465, SecurityMode::ImplicitTls)),
        },
        ProviderId::NeteaseYeah => ProviderProfile {
            id,
            display_name: "网易 yeah.net 邮箱".to_owned(),
            imap: Some(ep("imap.yeah.net", 993, SecurityMode::ImplicitTls)),
            smtp: Some(ep("smtp.yeah.net", 465, SecurityMode::ImplicitTls)),
        },
        ProviderId::NeteaseEnterprise => ProviderProfile {
            id,
            display_name: "网易企业邮箱".to_owned(),
            imap: Some(ep("imap.qiye.163.com", 993, SecurityMode::ImplicitTls)),
            smtp: Some(ep("smtp.qiye.163.com", 994, SecurityMode::ImplicitTls)),
        },
        ProviderId::Fastmail => ProviderProfile {
            id,
            display_name: "Fastmail".to_owned(),
            imap: Some(ep("imap.fastmail.com", 993, SecurityMode::ImplicitTls)),
            smtp: Some(ep("smtp.fastmail.com", 465, SecurityMode::ImplicitTls)),
        },
        ProviderId::Yahoo => ProviderProfile {
            id,
            display_name: "Yahoo Mail".to_owned(),
            imap: Some(ep("imap.mail.yahoo.com", 993, SecurityMode::ImplicitTls)),
            smtp: Some(ep("smtp.mail.yahoo.com", 465, SecurityMode::ImplicitTls)),
        },
        ProviderId::Zoho => ProviderProfile {
            id,
            display_name: "Zoho Mail".to_owned(),
            imap: Some(ep("imap.zoho.com", 993, SecurityMode::ImplicitTls)),
            smtp: Some(ep("smtp.zoho.com", 465, SecurityMode::ImplicitTls)),
        },
        ProviderId::ProtonBridge => ProviderProfile {
            id,
            display_name: "Proton Mail Bridge".to_owned(),
            imap: Some(ep("127.0.0.1", 1143, SecurityMode::StartTls)),
            smtp: Some(ep("127.0.0.1", 1025, SecurityMode::StartTls)),
        },
        ProviderId::GenericImapSmtp => ProviderProfile {
            id,
            display_name: "Generic IMAP/SMTP".to_owned(),
            imap: None,
            smtp: None,
        },
    }
}

pub fn provider_for_domain(domain: &str) -> Option<ProviderId> {
    let d = domain.trim().to_ascii_lowercase();
    if !is_valid_domain(&d) {
        return None;
    }
    match d.as_str() {
        "gmail.com" | "googlemail.com" => Some(ProviderId::Gmail),
        "outlook.com" | "hotmail.com" | "live.com" | "msn.com" | "office365.com" => {
            Some(ProviderId::Microsoft365Outlook)
        }
        "icloud.com" | "me.com" | "mac.com" => Some(ProviderId::Icloud),
        "qq.com" | "foxmail.com" => Some(ProviderId::QqMail),
        "163.com" => Some(ProviderId::Netease163),
        "126.com" => Some(ProviderId::Netease126),
        "yeah.net" => Some(ProviderId::NeteaseYeah),
        "feishu.cn" | "larksuite.com" => Some(ProviderId::FeishuMail),
        "aliyun.com" | "dingtalk.com" => Some(ProviderId::AliyunEnterprise),
        "fastmail.com" | "fastmail.fm" => Some(ProviderId::Fastmail),
        "yahoo.com" | "ymail.com" | "rocketmail.com" => Some(ProviderId::Yahoo),
        "zoho.com" => Some(ProviderId::Zoho),
        "proton.me" | "protonmail.com" | "pm.me" | "protonmail.ch" => {
            Some(ProviderId::ProtonBridge)
        }
        _ if d == "exmail.qq.com" || d.ends_with(".exmail.qq.com") => {
            Some(ProviderId::TencentExmail)
        }
        _ if d == "qiye.aliyun.com" || d.ends_with(".qiye.aliyun.com") => {
            Some(ProviderId::AliyunEnterprise)
        }
        _ if d == "qiye.163.com" || d.ends_with(".qiye.163.com") => {
            Some(ProviderId::NeteaseEnterprise)
        }
        _ => None,
    }
}

/// Maps DNS MX hostnames for custom corporate domains to known hosted mail providers.
pub fn infer_provider_from_mx_records(mx_hosts: &[&str]) -> Option<ProviderId> {
    for raw in mx_hosts {
        let host = raw.trim().trim_end_matches('.').to_ascii_lowercase();
        if host.is_empty() {
            continue;
        }
        if host.ends_with("feishu.cn") || host.ends_with("larksuite.com") {
            return Some(ProviderId::FeishuMail);
        }
        if host.ends_with("exmail.qq.com")
            || host.ends_with("mxbiz1.qq.com")
            || host.ends_with("mxbiz2.qq.com")
        {
            return Some(ProviderId::TencentExmail);
        }
        if host.ends_with("mxhichina.com")
            || host.ends_with("qiye.aliyun.com")
            || host.ends_with("aliyun.com")
        {
            return Some(ProviderId::AliyunEnterprise);
        }
        if host.ends_with("qiye.163.com") || host.ends_with("ym.163.com") {
            return Some(ProviderId::NeteaseEnterprise);
        }
        if host.ends_with("google.com") || host.ends_with("googlemail.com") {
            return Some(ProviderId::Gmail);
        }
        if host.ends_with("protection.outlook.com")
            || host.ends_with("outlook.com")
            || host.ends_with("hotmail.com")
        {
            return Some(ProviderId::Microsoft365Outlook);
        }
        if host.ends_with("icloud.com") || host.ends_with("me.com") {
            return Some(ProviderId::Icloud);
        }
        if host.ends_with("fastmail.com") || host.ends_with("messagingengine.com") {
            return Some(ProviderId::Fastmail);
        }
        if host.ends_with("zoho.com") {
            return Some(ProviderId::Zoho);
        }
    }
    None
}

/// Parses a `dig +short SRV` line (`priority weight port target.`) into a `MailEndpoint`.
pub fn parse_srv_endpoint(line: &str, security: SecurityMode) -> Option<MailEndpoint> {
    let mut parts = line.split_whitespace();
    let _priority: u16 = parts.next()?.parse().ok()?;
    let _weight: u16 = parts.next()?.parse().ok()?;
    let port: u16 = parts.next()?.parse().ok()?;
    let host = parts.next()?.trim_end_matches('.').to_ascii_lowercase();
    let ep = MailEndpoint {
        host,
        port,
        security,
    };
    ep.validate().ok()?;
    Some(ep)
}

/// Asynchronous discovery combining built-in provider table + optional DNS MX/SRV lookup
/// (RFC 6186 `_imaps._tcp` / `_submissions._tcp` / `_submission._tcp` + MX provider inference).
pub async fn discover_email_with_dns(
    address: &str,
    explicit_provider: Option<ProviderId>,
    enable_dns: bool,
) -> Result<DiscoveryResult, String> {
    let base = discover_email(address, explicit_provider)?;
    if !enable_dns || base.source != DiscoverySource::GenericFallback {
        return Ok(base);
    }

    // 1. Try DNS MX provider inference for hosted custom domains (Feishu Mail, WeCom Exmail,
    //    Aliyun/DingTalk Enterprise, NetEase Enterprise, Google Workspace, M365).
    if let Some(mx_hosts) = query_dns_mx(&base.domain).await {
        let refs: Vec<&str> = mx_hosts.iter().map(String::as_str).collect();
        if let Some(provider) = infer_provider_from_mx_records(&refs) {
            return Ok(DiscoveryResult {
                masked_address: base.masked_address,
                domain: base.domain,
                provider,
                source: DiscoverySource::DnsMxSrv,
                profile: profile_for_provider(provider),
            });
        }
    }

    // 2. Try RFC 6186 SRV records (`_imaps._tcp.<domain>` and `_submissions._tcp.<domain>`).
    let imap = query_dns_srv(
        &format!("_imaps._tcp.{}", base.domain),
        SecurityMode::ImplicitTls,
    )
    .await
    .or(query_dns_srv(
        &format!("_imap._tcp.{}", base.domain),
        SecurityMode::StartTls,
    )
    .await);
    let smtp = query_dns_srv(
        &format!("_submissions._tcp.{}", base.domain),
        SecurityMode::ImplicitTls,
    )
    .await
    .or(query_dns_srv(
        &format!("_submission._tcp.{}", base.domain),
        SecurityMode::StartTls,
    )
    .await);
    if imap.is_some() || smtp.is_some() {
        return Ok(DiscoveryResult {
            masked_address: base.masked_address,
            domain: base.domain,
            provider: ProviderId::GenericImapSmtp,
            source: DiscoverySource::DnsMxSrv,
            profile: ProviderProfile {
                id: ProviderId::GenericImapSmtp,
                display_name: "Discovered via DNS SRV".to_owned(),
                imap,
                smtp,
            },
        });
    }

    Ok(base)
}

async fn query_dns_mx(domain: &str) -> Option<Vec<String>> {
    if !is_valid_domain(domain) {
        return None;
    }
    let fut = tokio::process::Command::new("dig")
        .args(["+time=2", "+tries=1", "+short", "MX", domain])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .output();
    let out = tokio::time::timeout(std::time::Duration::from_secs(3), fut)
        .await
        .ok()?
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let hosts: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.split_whitespace().nth(1))
        .map(|h| h.trim_end_matches('.').to_owned())
        .filter(|h| !h.is_empty())
        .collect();
    (!hosts.is_empty()).then_some(hosts)
}

async fn query_dns_srv(record: &str, security: SecurityMode) -> Option<MailEndpoint> {
    let fut = tokio::process::Command::new("dig")
        .args(["+time=2", "+tries=1", "+short", "SRV", record])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .output();
    let out = tokio::time::timeout(std::time::Duration::from_secs(3), fut)
        .await
        .ok()?
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .find_map(|l| parse_srv_endpoint(l, security))
}

pub fn discover_email(
    address: &str,
    explicit_provider: Option<ProviderId>,
) -> Result<DiscoveryResult, String> {
    let (masked_address, domain) = mask_address(address)?;
    if let Some(provider) = explicit_provider {
        return Ok(DiscoveryResult {
            masked_address,
            domain,
            provider,
            source: DiscoverySource::ExplicitProvider,
            profile: profile_for_provider(provider),
        });
    }
    if let Some(provider) = provider_for_domain(&domain) {
        return Ok(DiscoveryResult {
            masked_address,
            domain,
            provider,
            source: DiscoverySource::LocalRegistry,
            profile: profile_for_provider(provider),
        });
    }
    Ok(DiscoveryResult {
        masked_address,
        domain,
        provider: ProviderId::GenericImapSmtp,
        source: DiscoverySource::GenericFallback,
        profile: profile_for_provider(ProviderId::GenericImapSmtp),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovers_all_major_global_and_chinese_providers_from_address() {
        let cases = [
            (
                "alice@gmail.com",
                ProviderId::Gmail,
                "imap.gmail.com",
                993,
                "smtp.gmail.com",
                465,
            ),
            (
                "bob@googlemail.com",
                ProviderId::Gmail,
                "imap.gmail.com",
                993,
                "smtp.gmail.com",
                465,
            ),
            (
                "carol@outlook.com",
                ProviderId::Microsoft365Outlook,
                "outlook.office365.com",
                993,
                "smtp.office365.com",
                587,
            ),
            (
                "dan@hotmail.com",
                ProviderId::Microsoft365Outlook,
                "outlook.office365.com",
                993,
                "smtp.office365.com",
                587,
            ),
            (
                "eve@icloud.com",
                ProviderId::Icloud,
                "imap.mail.me.com",
                993,
                "smtp.mail.me.com",
                587,
            ),
            (
                "frank@qq.com",
                ProviderId::QqMail,
                "imap.qq.com",
                993,
                "smtp.qq.com",
                465,
            ),
            (
                "corp@exmail.qq.com",
                ProviderId::TencentExmail,
                "imap.exmail.qq.com",
                993,
                "smtp.exmail.qq.com",
                465,
            ),
            (
                "grace@163.com",
                ProviderId::Netease163,
                "imap.163.com",
                993,
                "smtp.163.com",
                465,
            ),
            (
                "heidi@126.com",
                ProviderId::Netease126,
                "imap.126.com",
                993,
                "smtp.126.com",
                465,
            ),
            (
                "ops@qiye.163.com",
                ProviderId::NeteaseEnterprise,
                "imap.qiye.163.com",
                993,
                "smtp.qiye.163.com",
                994,
            ),
            (
                "ivan@fastmail.com",
                ProviderId::Fastmail,
                "imap.fastmail.com",
                993,
                "smtp.fastmail.com",
                465,
            ),
            (
                "judy@yahoo.com",
                ProviderId::Yahoo,
                "imap.mail.yahoo.com",
                993,
                "smtp.mail.yahoo.com",
                465,
            ),
            (
                "karl@zoho.com",
                ProviderId::Zoho,
                "imap.zoho.com",
                993,
                "smtp.zoho.com",
                465,
            ),
            (
                "leo@proton.me",
                ProviderId::ProtonBridge,
                "127.0.0.1",
                1143,
                "127.0.0.1",
                1025,
            ),
        ];

        for (addr, expected_id, imap_host, imap_port, smtp_host, smtp_port) in cases {
            let res = discover_email(addr, None).unwrap();
            assert_eq!(res.provider, expected_id, "provider mismatch for {addr}");
            assert_eq!(res.source, DiscoverySource::LocalRegistry);
            let imap = res.profile.imap.unwrap();
            let smtp = res.profile.smtp.unwrap();
            assert_eq!(imap.host, imap_host);
            assert_eq!(imap.port, imap_port);
            assert_eq!(smtp.host, smtp_host);
            assert_eq!(smtp.port, smtp_port);
        }
    }

    #[test]
    fn unknown_domain_falls_back_to_generic_and_masks_address() {
        let res = discover_email("alice.secret@corp.example", None).unwrap();
        assert_eq!(res.provider, ProviderId::GenericImapSmtp);
        assert_eq!(res.source, DiscoverySource::GenericFallback);
        assert!(res.profile.imap.is_none());
        assert!(res.profile.smtp.is_none());
        assert_eq!(res.masked_address, "a***@corp.example");

        let debug = format!("{res:?}");
        let json = serde_json::to_string(&res).unwrap();
        assert!(!debug.contains("alice.secret@corp.example"));
        assert!(!json.contains("alice.secret@corp.example"));
    }

    #[test]
    fn malformed_addresses_fail_without_echoing_input() {
        for bad in [
            "alice@example.com\r\nX-Inject: 1",
            "a@@example.com",
            "alice@",
            "alice@localhost",
        ] {
            let err = discover_email(bad, None).unwrap_err();
            assert!(!err.contains(bad));
        }
    }
}
