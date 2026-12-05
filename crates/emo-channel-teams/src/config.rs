use std::fmt;

use emo_core::config::{TEAMS_REGIONS, is_entra_guid, is_teams_tenant, parse_config_bool};
use emo_core::{EmoError, EmoResult};
use zeroize::Zeroizing;

pub const ENV_TENANT_ID: &str = "EMO_TEAMS_TENANT_ID";
pub const ENV_CLIENT_ID: &str = "EMO_TEAMS_CLIENT_ID";
pub const ENV_CLIENT_SECRET: &str = "EMO_TEAMS_CLIENT_SECRET";
pub const ENV_REGION: &str = "EMO_TEAMS_REGION";
pub const ENV_TENANT_IN_PATH: &str = "EMO_TEAMS_TENANT_IN_PATH";

pub const BOT_FRAMEWORK_SCOPE: &str = "https://api.botframework.com/.default";
pub const TOKEN_AUTHORITY: &str = "login.microsoftonline.com";
pub const CONNECT_HOST_SUFFIX: &str = "botapi.skype.com";
pub const DEFAULT_REGION: &str = "amer";

/// Teams credentials are read only from the environment and remain zeroized.
#[derive(Clone)]
pub struct TeamsConfig {
    tenant_id: Zeroizing<String>,
    client_id: Zeroizing<String>,
    client_secret: Zeroizing<String>,
    region: String,
    tenant_in_path: bool,
}

impl TeamsConfig {
    pub fn new(
        tenant_id: impl Into<String>,
        client_id: impl Into<String>,
        client_secret: impl Into<String>,
        region: impl Into<String>,
        tenant_in_path: bool,
    ) -> Self {
        Self {
            tenant_id: Zeroizing::new(tenant_id.into()),
            client_id: Zeroizing::new(client_id.into()),
            client_secret: Zeroizing::new(client_secret.into()),
            region: region.into(),
            tenant_in_path,
        }
    }

    pub fn tenant_id(&self) -> &str {
        &self.tenant_id
    }

    pub fn client_id(&self) -> &str {
        &self.client_id
    }

    pub fn client_secret(&self) -> &str {
        &self.client_secret
    }

    pub fn region(&self) -> &str {
        &self.region
    }

    pub fn validate(&self) -> EmoResult<()> {
        if self.tenant_in_path && !is_entra_guid(self.tenant_id()) {
            return Err(EmoError::Channel(
                "EMO_TEAMS_TENANT_IN_PATH requires a directory tenant GUID".into(),
            ));
        }
        if !is_teams_tenant(self.tenant_id()) {
            return Err(EmoError::Channel(format!(
                "{ENV_TENANT_ID} must be a directory GUID or botframework.com"
            )));
        }
        if !is_entra_guid(self.client_id()) {
            return Err(EmoError::Channel(format!(
                "{ENV_CLIENT_ID} must be an application GUID"
            )));
        }
        validate_secret(self.client_secret())?;
        if !TEAMS_REGIONS.contains(&self.region.as_str()) {
            return Err(EmoError::Channel(format!(
                "{ENV_REGION} must be one of {}",
                TEAMS_REGIONS.join(", ")
            )));
        }
        Ok(())
    }

    /// Token endpoint follows the official Entra client-credentials flow.
    /// `botframework.com` is documented for multi-tenant registrations.
    pub fn token_endpoint(&self) -> String {
        let tenant = if self.tenant_id.eq_ignore_ascii_case("botframework.com") {
            "botframework.com"
        } else {
            self.tenant_id()
        };
        format!("https://{TOKEN_AUTHORITY}/{tenant}/oauth2/v2.0/token")
    }

    /// The official Microsoft Teams sample constructs this region-prefixed
    /// route. The tenantized route is opt-in and sample-backed; Microsoft Learn
    /// currently publishes the shorter `/{version}/websockets/connect` route.
    /// See the subsystem doc for this documented preview/production difference.
    pub fn connect_endpoint(&self) -> EmoResult<String> {
        self.validate()?;
        let region = self.region();
        if self.tenant_in_path {
            Ok(format!(
                "https://{region}.{CONNECT_HOST_SUFFIX}/{region}/{}/v3/websockets/connect",
                self.tenant_id()
            ))
        } else {
            Ok(format!(
                "https://{region}.{CONNECT_HOST_SUFFIX}/{region}/v3/websockets/connect"
            ))
        }
    }
}

impl fmt::Debug for TeamsConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TeamsConfig")
            .field("tenant_id", &"<redacted>")
            .field("client_id", &"<redacted>")
            .field("client_secret", &"<redacted>")
            .field("region", &self.region)
            .field("tenant_in_path", &self.tenant_in_path)
            .finish()
    }
}

fn validate_secret(secret: &str) -> EmoResult<()> {
    if secret.len() < 8 || secret.len() > 4096 {
        return Err(EmoError::Channel(
            "EMO_TEAMS_CLIENT_SECRET must be a non-empty client secret".into(),
        ));
    }
    if secret
        .chars()
        .any(|character| character.is_control() || character.is_whitespace())
    {
        return Err(EmoError::Channel(
            "EMO_TEAMS_CLIENT_SECRET contains invalid whitespace or control characters".into(),
        ));
    }
    Ok(())
}

fn from_values(
    tenant_id: Option<Zeroizing<String>>,
    client_id: Option<Zeroizing<String>>,
    client_secret: Option<Zeroizing<String>>,
    region: Option<String>,
    tenant_in_path: Option<bool>,
) -> EmoResult<Option<TeamsConfig>> {
    match (tenant_id, client_id, client_secret) {
        (None, None, None) => {
            if region.is_some() || tenant_in_path.is_some() {
                return Err(EmoError::Channel(
                    "Teams optional settings require the complete Teams credential set".into(),
                ));
            }
            Ok(None)
        }
        (Some(tenant_id), Some(client_id), Some(client_secret)) => {
            let config = TeamsConfig {
                tenant_id,
                client_id,
                client_secret,
                region: region.unwrap_or_else(|| DEFAULT_REGION.to_owned()),
                tenant_in_path: tenant_in_path.unwrap_or(false),
            };
            config.validate()?;
            Ok(Some(config))
        }
        _ => Err(EmoError::Channel(
            "Teams requires EMO_TEAMS_TENANT_ID, EMO_TEAMS_CLIENT_ID, and EMO_TEAMS_CLIENT_SECRET together, or none".into(),
        )),
    }
}

/// Read environment only. This function never performs network I/O.
pub fn from_env() -> EmoResult<Option<TeamsConfig>> {
    from_values(
        read_secret(ENV_TENANT_ID)?,
        read_secret(ENV_CLIENT_ID)?,
        read_secret(ENV_CLIENT_SECRET)?,
        read_optional(ENV_REGION)?,
        read_optional_bool(ENV_TENANT_IN_PATH)?,
    )
}

fn read_secret(name: &str) -> EmoResult<Option<Zeroizing<String>>> {
    read_optional(name).map(|value| value.map(Zeroizing::new))
}

fn read_optional(name: &str) -> EmoResult<Option<String>> {
    match std::env::var(name) {
        Ok(value) => Ok(Some(value)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => Err(EmoError::Channel(format!(
            "{name} must contain valid Unicode"
        ))),
    }
}

fn read_optional_bool(name: &str) -> EmoResult<Option<bool>> {
    read_optional(name)?.map_or(Ok(None), |value| {
        parse_config_bool(&value)
            .map(Some)
            .ok_or_else(|| EmoError::Channel(format!("{name} must be 0/1/true/false")))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const TENANT: &str = "11111111-1111-1111-1111-111111111111";
    const CLIENT: &str = "22222222-2222-2222-2222-222222222222";

    fn config() -> TeamsConfig {
        TeamsConfig::new(TENANT, CLIENT, "synthetic-client-secret", "amer", false)
    }

    #[test]
    fn configuration_is_optional_but_not_partial() {
        assert!(from_values(None, None, None, None, None).unwrap().is_none());
        assert!(from_values(Some(Zeroizing::new(TENANT.into())), None, None, None, None).is_err());
        assert!(from_values(None, None, None, Some("amer".into()), None).is_err());
    }

    #[test]
    fn complete_configuration_is_valid_and_debug_redacts_credentials() {
        let config = config();
        config.validate().unwrap();
        let debug = format!("{config:?}");
        assert!(debug.contains("redacted"));
        assert!(!debug.contains("synthetic-client-secret"));
        assert!(!debug.contains(TENANT));
        assert!(!debug.contains(CLIENT));
    }

    #[test]
    fn credentials_and_region_are_strictly_validated() {
        for bad in [
            "",
            "tenant",
            "../../tenant",
            "11111111-1111-1111-1111-11111111111g",
        ] {
            assert!(
                TeamsConfig::new(bad, CLIENT, "secret-value", "amer", false)
                    .validate()
                    .is_err()
            );
        }
        assert!(
            TeamsConfig::new(TENANT, CLIENT, "short", "amer", false)
                .validate()
                .is_err()
        );
        assert!(
            TeamsConfig::new(TENANT, CLIENT, "secret value", "amer", false)
                .validate()
                .is_err()
        );
        assert!(
            TeamsConfig::new(TENANT, CLIENT, "secret-value", "unknown", false)
                .validate()
                .is_err()
        );
    }

    #[test]
    fn token_and_sample_connect_routes_are_exact() {
        let config = config();
        assert_eq!(
            config.token_endpoint(),
            format!("https://login.microsoftonline.com/{TENANT}/oauth2/v2.0/token")
        );
        assert_eq!(
            config.connect_endpoint().unwrap(),
            "https://amer.botapi.skype.com/amer/v3/websockets/connect"
        );
        assert_eq!(
            TeamsConfig::new(TENANT, CLIENT, "secret-value", "apac", true)
                .connect_endpoint()
                .unwrap(),
            format!("https://apac.botapi.skype.com/apac/{TENANT}/v3/websockets/connect")
        );
        assert_eq!(
            TeamsConfig::new("botframework.com", CLIENT, "secret-value", "amer", false)
                .connect_endpoint()
                .unwrap(),
            "https://amer.botapi.skype.com/amer/v3/websockets/connect"
        );
    }
}
