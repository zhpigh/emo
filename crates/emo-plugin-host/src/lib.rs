//! Local, fail-closed plugin package management and process hosting.
//!
//! Plugins are separate executables, never Rust `cdylib`s. The host validates
//! manifests and package integrity, passes only declared credentials, and uses
//! a bounded versioned stdio protocol. Installing a package is an explicit
//! local trust decision; the manifest and protocol intentionally grant no
//! host-mediated filesystem or network capability, but native children inherit
//! OS-user permissions and this crate does not establish an OS sandbox.

mod runtime;

pub use runtime::{
    DEDUPE_BYTE_BUDGET, MAX_FRAME_BYTES, PluginChannel, ProtocolRequest, ProtocolResponse,
    invoke_harness_plugin, read_protocol_frame, zeroize_json_strings,
};

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const MANIFEST_FILE: &str = "plugin.json";
pub const HOST_API_VERSION: u32 = 1;
pub const PROTOCOL_VERSION_V1: u32 = 1;
pub const PROTOCOL_VERSION_V2: u32 = 2;
pub const MAX_MANIFEST_BYTES: u64 = 64 * 1024;
pub const MAX_EXECUTABLE_BYTES: u64 = 256 * 1024 * 1024;
const HASH_BUFFER_BYTES: usize = 64 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum PluginError {
    #[error("plugin package is invalid")]
    InvalidPackage,
    #[error("plugin is not installed")]
    NotInstalled,
    #[error("plugin must be disabled before removal")]
    MustDisableBeforeRemoval,
    #[error(
        "plugin enabled marker is malformed; disable the plugin to quarantine it before retrying"
    )]
    MalformedEnabledMarker,
    #[error("plugin source is not a directory")]
    InvalidSource,
    #[error("plugin filesystem operation failed")]
    Io(#[from] std::io::Error),
    #[error("plugin manifest is invalid")]
    Manifest(#[from] serde_json::Error),
}

pub type Result<T> = std::result::Result<T, PluginError>;

/// One channel adapter that the frozen base loaded from the environment and
/// that the plugin architecture stages behind an installed runtime plugin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StagedChannelAdapter {
    /// Channel id of the staged adapter.
    pub id: &'static str,
    /// Display name of the staged adapter.
    pub display_name: &'static str,
    /// Environment variables that configure the staged adapter.
    pub variables: &'static [&'static str],
}

/// Every staged channel adapter, in one table.
///
/// The table is the single source of truth for the staged-adapter diagnostic
/// so it cannot drift from the adapters the base used to load. Feishu and
/// WeCom are absent on purpose: both ship a runtime plugin wrapper.
pub const STAGED_CHANNEL_ADAPTERS: &[StagedChannelAdapter] = &[
    StagedChannelAdapter {
        id: "dingtalk",
        display_name: "DingTalk",
        variables: &[
            "EMO_DINGTALK_CLIENT_ID",
            "EMO_DINGTALK_CLIENT_SECRET",
            "EMO_DINGTALK_ROBOT_CODE",
        ],
    },
    StagedChannelAdapter {
        id: "discord",
        display_name: "Discord",
        variables: &["EMO_DISCORD_BOT_TOKEN", "EMO_DISCORD_MESSAGE_CONTENT"],
    },
    StagedChannelAdapter {
        id: "qq",
        display_name: "QQ",
        variables: &["EMO_QQ_APP_ID", "EMO_QQ_CLIENT_SECRET"],
    },
    StagedChannelAdapter {
        id: "slack",
        display_name: "Slack",
        variables: &["EMO_SLACK_APP_TOKEN", "EMO_SLACK_BOT_TOKEN"],
    },
    StagedChannelAdapter {
        id: "telegram",
        display_name: "Telegram",
        variables: &["EMO_TELEGRAM_BOT_TOKEN"],
    },
    StagedChannelAdapter {
        id: "viber",
        display_name: "Viber",
        variables: &[
            "EMO_VIBER_BOT_TOKEN",
            "EMO_VIBER_SENDER_NAME",
            "EMO_VIBER_ALLOWED_RECEIVERS",
        ],
    },
    StagedChannelAdapter {
        id: "googlechat",
        display_name: "Google Chat",
        variables: &[
            "EMO_GOOGLE_CHAT_SERVICE_ACCOUNT_FILE",
            "EMO_GOOGLE_CHAT_SPACES",
        ],
    },
    StagedChannelAdapter {
        id: "matrix",
        display_name: "Matrix",
        variables: &[
            "EMO_MATRIX_ACCESS_TOKEN",
            "EMO_MATRIX_HOMESERVER",
            "EMO_MATRIX_ROOMS",
        ],
    },
    StagedChannelAdapter {
        id: "mastodon",
        display_name: "Mastodon",
        variables: &["EMO_MASTODON_BASE_URL", "EMO_MASTODON_ACCESS_TOKEN"],
    },
    StagedChannelAdapter {
        id: "messenger",
        display_name: "Messenger",
        variables: &["EMO_MESSENGER_PAGE_ACCESS_TOKEN", "EMO_MESSENGER_PAGE_ID"],
    },
    StagedChannelAdapter {
        id: "wechat",
        display_name: "WeChat",
        variables: &["EMO_WECHAT_DESKTOP", "EMO_WECHAT_DESKTOP_APP_PATH"],
    },
    StagedChannelAdapter {
        id: "email",
        display_name: "Email",
        variables: &["EMO_EMAIL_ACCOUNTS"],
    },
    StagedChannelAdapter {
        id: "x",
        display_name: "X",
        variables: &["EMO_X_ACCESS_TOKEN", "EMO_X_USER_ID"],
    },
    StagedChannelAdapter {
        id: "teams",
        display_name: "Microsoft Teams",
        variables: &[
            "EMO_TEAMS_TENANT_ID",
            "EMO_TEAMS_CLIENT_ID",
            "EMO_TEAMS_CLIENT_SECRET",
        ],
    },
    StagedChannelAdapter {
        id: "whatsapp",
        display_name: "WhatsApp Cloud",
        variables: &["EMO_WHATSAPP_ACCESS_TOKEN", "EMO_WHATSAPP_PHONE_NUMBER_ID"],
    },
    StagedChannelAdapter {
        id: "line",
        display_name: "LINE",
        variables: &["EMO_LINE_CHANNEL_ACCESS_TOKEN", "EMO_LINE_CHANNEL_SECRET"],
    },
    StagedChannelAdapter {
        id: "weibo",
        display_name: "Weibo",
        variables: &["EMO_WEIBO_ACCESS_TOKEN", "EMO_WEIBO_APP_KEY"],
    },
];

/// Staged adapters whose configuration is present but that no enabled plugin
/// provides.
///
/// `is_configured` reports whether one environment variable is set. An adapter
/// that an enabled plugin already backs is never reported: the plugin is the
/// runtime path for that channel.
pub fn unbacked_staged_adapters<'a>(
    adapters: &'a [StagedChannelAdapter],
    enabled_channel_ids: &[String],
    is_configured: impl Fn(&str) -> bool,
) -> Vec<&'a StagedChannelAdapter> {
    adapters
        .iter()
        .filter(|adapter| {
            !enabled_channel_ids.iter().any(|id| id == adapter.id)
                && adapter.variables.iter().any(|name| is_configured(name))
        })
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginType {
    Channel,
    Harness,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Compatibility {
    pub min_core_version: String,
    pub max_core_version: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CredentialVariable {
    pub name: String,
    pub required: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginPermissions {
    /// Declared expected outbound domains for review; not an OS-enforced allowlist.
    #[serde(default)]
    pub network_domains: Vec<String>,
    /// Names only; secret values are provided in the process environment.
    #[serde(default)]
    pub credential_variables: Vec<CredentialVariable>,
    /// Declared non-secret configuration forwarded from the host environment.
    /// Values are never copied into the package or diagnostics.
    #[serde(default)]
    pub environment_variables: Vec<String>,
    /// Explicit capability declaration, e.g. `channel.receive_text`.
    #[serde(default)]
    pub capabilities: Vec<String>,
    /// Sending is never enabled by manifest declaration alone.
    #[serde(default)]
    pub send_scope: Option<String>,
    /// Attachments require a separate operator grant; this must remain false by default.
    #[serde(default)]
    pub attachments: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginIntegrity {
    /// Lowercase SHA-256 of the regular-file executable at `entrypoint`.
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginManifest {
    pub manifest_version: u32,
    pub id: String,
    /// Human-readable channel or Harness name, never used as an identifier.
    pub display_name: String,
    pub version: String,
    pub plugin_type: PluginType,
    pub api_version: u32,
    pub protocol_version: u32,
    pub core_compatibility: Compatibility,
    /// Relative path to one regular executable file; never a shell fragment.
    pub entrypoint: String,
    pub integrity: PluginIntegrity,
    #[serde(default)]
    pub permissions: PluginPermissions,
    /// JSON Schema document describing user configuration. Values are validated
    /// by the host and are never passed through a shell.
    #[serde(default)]
    pub config_schema: serde_json::Value,
    /// Declares explicit lifecycle semantics without allowing lifecycle hooks
    /// to execute arbitrary commands.
    pub lifecycle: PluginLifecycle,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginLifecycle {
    pub startup: String,
    pub shutdown: String,
    pub request_timeout_ms: u64,
    pub max_in_flight: u32,
    pub crash_policy: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstalledPlugin {
    pub manifest: PluginManifest,
    pub enabled: bool,
}

#[derive(Debug, Clone)]
pub struct PluginManager {
    root: PathBuf,
    core_version: String,
}

impl PluginManager {
    pub fn new(root: impl Into<PathBuf>, core_version: impl Into<String>) -> Self {
        Self {
            root: root.into(),
            core_version: core_version.into(),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Revalidates only explicitly enabled packages and constructs channel
    /// plugins. Disabled packages and valid enabled Harness plugins cannot block
    /// daemon startup. Child processes remain unstarted until their first I/O.
    pub fn enabled_channels(&self) -> Result<Vec<std::sync::Arc<dyn emo_core::Channel>>> {
        let mut channels: Vec<std::sync::Arc<dyn emo_core::Channel>> = Vec::new();
        for id in self.package_ids()? {
            let directory = self.plugin_dir(&id);
            if !package_enabled(&directory)? {
                continue;
            }
            let installed = self.info(&id)?;
            if installed.manifest.plugin_type != PluginType::Channel {
                continue;
            }
            let runtime = runtime::PluginChannel::new(installed, directory, self.clone())?;
            channels.push(runtime);
        }
        Ok(channels)
    }

    /// Look up one enabled Harness without validating unrelated packages.
    /// Disabled or missing packages return `None` before integrity validation so
    /// setup remains recoverable when an unrelated package is damaged.
    pub fn enabled_harness(&self, id: &str) -> Result<Option<InstalledPlugin>> {
        validate_id(id)?;
        let directory = self.plugin_dir(id);
        if !package_exists(&directory)? || !package_enabled(&directory)? {
            return Ok(None);
        }
        let installed = self.info(id)?;
        if installed.manifest.plugin_type == PluginType::Harness
            && installed
                .manifest
                .permissions
                .capabilities
                .iter()
                .any(|value| value == "harness.plan")
        {
            return Ok(Some(installed));
        }
        Ok(None)
    }

    pub fn list(&self) -> Result<Vec<InstalledPlugin>> {
        let mut plugins = Vec::new();
        for id in self.package_ids()? {
            let directory = self.plugin_dir(&id);
            let manifest = read_validated_manifest(&directory, &self.core_version)?;
            if manifest.id != id {
                return Err(PluginError::InvalidPackage);
            }
            plugins.push(InstalledPlugin {
                manifest,
                enabled: package_enabled(&directory)?,
            });
        }
        plugins.sort_by(|a, b| a.manifest.id.cmp(&b.manifest.id));
        Ok(plugins)
    }

    pub fn info(&self, id: &str) -> Result<InstalledPlugin> {
        validate_id(id)?;
        let dir = self.require_package_dir(id)?;
        let manifest = read_validated_manifest(&dir, &self.core_version)?;
        if manifest.id != id {
            return Err(PluginError::InvalidPackage);
        }
        Ok(InstalledPlugin {
            enabled: package_enabled(&dir)?,
            manifest,
        })
    }

    /// Installs only from a user-supplied local directory. No network fetch,
    /// shell evaluation, symlink traversal, or overwrite of an existing id.
    pub fn install(&self, source: &Path) -> Result<InstalledPlugin> {
        let source = source
            .canonicalize()
            .map_err(|_| PluginError::InvalidSource)?;
        if !source.is_dir() {
            return Err(PluginError::InvalidSource);
        }
        let manifest = read_validated_manifest(&source, &self.core_version)?;
        let target = self.plugin_dir(&manifest.id);
        if path_present(&target)? {
            return Err(PluginError::InvalidPackage);
        }
        fs::create_dir_all(&self.root)?;
        set_private_permissions(&self.root)?;
        let staging = create_staging_directory(&self.root, &manifest.id)?;
        let result = (|| {
            fs::copy(source.join(MANIFEST_FILE), staging.join(MANIFEST_FILE))?;
            let executable = source.join(&manifest.entrypoint);
            let destination = staging.join(&manifest.entrypoint);
            if let Some(parent) = destination.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::copy(executable, &destination)?;
            set_private_permissions(&destination)?;
            let copied = read_validated_manifest(&staging, &self.core_version)?;
            if copied != manifest {
                return Err(PluginError::InvalidPackage);
            }
            fs::rename(&staging, &target)?;
            Ok(InstalledPlugin {
                manifest,
                enabled: false,
            })
        })();
        if result.is_err() {
            let _ = fs::remove_dir_all(&staging);
        }
        result
    }

    pub fn enable(&self, id: &str) -> Result<()> {
        let installed = self.info(id)?;
        if installed.enabled {
            return Ok(());
        }
        let directory = self.plugin_dir(id);
        match enabled_marker(&directory)? {
            EnabledMarker::Absent => {}
            EnabledMarker::Regular => return Ok(()),
            EnabledMarker::Malformed => return Err(PluginError::MalformedEnabledMarker),
        }
        write_atomic(&directory.join("enabled"), b"enabled\n")?;
        Ok(())
    }

    /// The daemon must stop and join the plugin process before calling this
    /// method. The manager does not signal or kill processes itself. Recovery
    /// operations intentionally do not require a valid executable or manifest.
    pub fn disable(&self, id: &str) -> Result<()> {
        let directory = self.require_package_dir(id)?;
        remove_enabled_marker(&directory)?;
        Ok(())
    }

    /// The daemon must stop and join the plugin process before removal. Enabled
    /// packages are rejected instead of being unlinked under a running process.
    /// A damaged package can still be disabled and removed for recovery.
    pub fn remove(&self, id: &str) -> Result<()> {
        let directory = self.require_package_dir(id)?;
        match enabled_marker(&directory)? {
            EnabledMarker::Absent => {}
            EnabledMarker::Regular => return Err(PluginError::MustDisableBeforeRemoval),
            EnabledMarker::Malformed => return Err(PluginError::MalformedEnabledMarker),
        }
        fs::remove_dir_all(directory)?;
        Ok(())
    }

    fn plugin_dir(&self, id: &str) -> PathBuf {
        self.root.join(id)
    }

    fn require_package_dir(&self, id: &str) -> Result<PathBuf> {
        validate_id(id)?;
        let directory = self.plugin_dir(id);
        if !package_exists(&directory)? {
            return Err(PluginError::NotInstalled);
        }
        Ok(directory)
    }

    fn package_ids(&self) -> Result<Vec<String>> {
        if !path_present(&self.root)? {
            return Ok(Vec::new());
        }
        let mut ids = Vec::new();
        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                return Err(PluginError::InvalidPackage);
            };
            // Hidden directories include interrupted-install staging areas.
            // They are never runtime packages and must not poison enumeration.
            if name.starts_with('.') {
                continue;
            }
            if !valid_id(&name) || !entry.file_type()?.is_dir() {
                return Err(PluginError::InvalidPackage);
            }
            ids.push(name);
        }
        ids.sort();
        Ok(ids)
    }
}

fn path_present(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn package_exists(directory: &Path) -> Result<bool> {
    if !path_present(directory)? {
        return Ok(false);
    }
    let metadata = fs::symlink_metadata(directory)?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(PluginError::InvalidPackage);
    }
    Ok(true)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EnabledMarker {
    Absent,
    Regular,
    Malformed,
}

fn enabled_marker(directory: &Path) -> Result<EnabledMarker> {
    let marker = directory.join("enabled");
    if !path_present(&marker)? {
        return Ok(EnabledMarker::Absent);
    }
    let metadata = fs::symlink_metadata(&marker)?;
    Ok(if metadata.file_type().is_file() {
        EnabledMarker::Regular
    } else {
        EnabledMarker::Malformed
    })
}

fn package_enabled(directory: &Path) -> Result<bool> {
    Ok(matches!(enabled_marker(directory)?, EnabledMarker::Regular))
}

fn remove_enabled_marker(directory: &Path) -> Result<()> {
    match enabled_marker(directory)? {
        EnabledMarker::Absent => Ok(()),
        EnabledMarker::Regular => fs::remove_file(directory.join("enabled")).map_err(Into::into),
        EnabledMarker::Malformed => quarantine_enabled_marker(directory),
    }
}

/// Preserve a malformed marker and anything it contains instead of recursively
/// deleting operator-controlled content. The caller reaches this only through
/// the explicit `disable` recovery operation.
fn quarantine_enabled_marker(directory: &Path) -> Result<()> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let marker = directory.join("enabled");
    for _ in 0..32 {
        let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
        let quarantine = directory.join(format!(
            ".enabled.malformed-{}-{counter}",
            std::process::id()
        ));
        if path_present(&quarantine)? {
            continue;
        }
        match fs::rename(&marker, &quarantine) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.into()),
        }
    }
    Err(PluginError::InvalidPackage)
}

fn create_staging_directory(root: &Path, id: &str) -> Result<PathBuf> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    for _ in 0..32 {
        let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = root.join(format!(".install-{id}-{}-{counter}", std::process::id()));
        match fs::create_dir(&path) {
            Ok(()) => return Ok(path),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.into()),
        }
    }
    Err(PluginError::InvalidPackage)
}

fn read_validated_manifest(directory: &Path, core_version: &str) -> Result<PluginManifest> {
    let path = directory.join(MANIFEST_FILE);
    let metadata = fs::symlink_metadata(&path)?;
    if !metadata.file_type().is_file() || metadata.len() > MAX_MANIFEST_BYTES {
        return Err(PluginError::InvalidPackage);
    }
    let manifest: PluginManifest = serde_json::from_slice(&fs::read(path)?)?;
    validate_manifest(&manifest, directory, core_version)?;
    Ok(manifest)
}

fn validate_manifest(
    manifest: &PluginManifest,
    directory: &Path,
    core_version: &str,
) -> Result<()> {
    if manifest.manifest_version != 1
        || manifest.api_version != HOST_API_VERSION
        || !valid_protocol_version(manifest)
        || manifest.id.is_empty()
        || !valid_id(&manifest.id)
        || !valid_display_name(&manifest.display_name)
        || parse_version(&manifest.version).is_none()
        || !valid_sha256(&manifest.integrity.sha256)
        || !valid_environment_declarations(manifest)
        || manifest.lifecycle.request_timeout_ms == 0
        || manifest.lifecycle.request_timeout_ms > 60_000
        || manifest.lifecycle.max_in_flight == 0
        || manifest.lifecycle.max_in_flight > 1024
        || manifest.lifecycle.startup != "on_demand"
        || manifest.lifecycle.shutdown != "graceful_then_terminate"
        || manifest.lifecycle.crash_policy != "bounded_restart"
        || !version_in_range(core_version, &manifest.core_compatibility)
        || manifest.permissions.attachments
        || !manifest
            .permissions
            .network_domains
            .iter()
            .all(|domain| valid_domain(domain))
        || !manifest
            .permissions
            .credential_variables
            .iter()
            .all(|credential| valid_env_name(&credential.name))
        || !manifest.permissions.capabilities.iter().all(|capability| {
            matches!(
                capability.as_str(),
                "channel.receive_text" | "channel.send_text" | "harness.plan"
            )
        })
        || manifest
            .permissions
            .send_scope
            .as_deref()
            .is_some_and(|scope| scope != "conversation")
        || !valid_config_schema(&manifest.config_schema)
        || !capabilities_match_type(manifest)
    {
        return Err(PluginError::InvalidPackage);
    }
    let relative = Path::new(&manifest.entrypoint);
    if !manifest.entrypoint.split('/').all(|part| {
        !part.is_empty()
            && part != "."
            && part != ".."
            && part
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    }) || relative
        .components()
        .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(PluginError::InvalidPackage);
    }
    let mut path = directory.to_path_buf();
    let components: Vec<_> = relative.components().collect();
    if components.first().is_some_and(|component| {
        matches!(component, Component::Normal(name)
            if *name == OsStr::new("enabled") || *name == OsStr::new(MANIFEST_FILE))
    }) {
        return Err(PluginError::InvalidPackage);
    }
    for (index, component) in components.iter().enumerate() {
        path.push(component);
        let metadata = fs::symlink_metadata(&path)?;
        if metadata.file_type().is_symlink() {
            return Err(PluginError::InvalidPackage);
        }
        if index + 1 < components.len() {
            if !metadata.is_dir() {
                return Err(PluginError::InvalidPackage);
            }
        } else if !metadata.file_type().is_file() || metadata.len() > MAX_EXECUTABLE_BYTES {
            return Err(PluginError::InvalidPackage);
        }
    }
    let digest = sha256_file(&path)?;
    if digest != manifest.integrity.sha256 {
        return Err(PluginError::InvalidPackage);
    }
    Ok(())
}

/// Hash an executable through a fixed-size buffer so package validation memory
/// stays bounded even at the maximum allowed executable size.
fn sha256_file(path: &Path) -> Result<String> {
    sha256_reader(fs::File::open(path)?)
}

fn sha256_reader(reader: impl Read) -> Result<String> {
    let mut reader = reader;
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; HASH_BUFFER_BYTES];
    loop {
        let count = reader.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hasher.update(&buffer[..count]);
    }
    Ok(hex::encode(hasher.finalize()))
}

fn valid_protocol_version(manifest: &PluginManifest) -> bool {
    match manifest.plugin_type {
        PluginType::Channel => matches!(
            manifest.protocol_version,
            PROTOCOL_VERSION_V1 | PROTOCOL_VERSION_V2
        ),
        PluginType::Harness => manifest.protocol_version == PROTOCOL_VERSION_V1,
    }
}

fn capabilities_match_type(manifest: &PluginManifest) -> bool {
    let mut capabilities = HashSet::new();
    if !manifest
        .permissions
        .capabilities
        .iter()
        .all(|value| capabilities.insert(value.as_str()))
    {
        return false;
    }
    match manifest.plugin_type {
        PluginType::Channel => {
            capabilities
                .iter()
                .all(|value| matches!(*value, "channel.receive_text" | "channel.send_text"))
                && capabilities.contains("channel.receive_text")
                && manifest.permissions.send_scope.is_some()
                    == capabilities.contains("channel.send_text")
        }
        PluginType::Harness => {
            capabilities.len() == 1
                && capabilities.contains("harness.plan")
                && manifest.permissions.send_scope.is_none()
        }
    }
}

fn valid_config_schema(schema: &serde_json::Value) -> bool {
    schema.as_object().is_some_and(|object| {
        object.get("type").and_then(serde_json::Value::as_str) == Some("object")
            && object
                .get("additionalProperties")
                .and_then(serde_json::Value::as_bool)
                == Some(false)
            && object.get("properties").is_none_or(|properties| {
                properties
                    .as_object()
                    .is_some_and(|properties| properties.is_empty())
            })
    })
}

fn valid_domain(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 253
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-'))
        && !value.starts_with('.')
        && !value.ends_with('.')
}

fn valid_env_name(value: &str) -> bool {
    let mut bytes = value.bytes();
    bytes
        .next()
        .is_some_and(|byte| byte.is_ascii_uppercase() || byte == b'_')
        && bytes.all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_')
}

fn valid_environment_declarations(manifest: &PluginManifest) -> bool {
    let mut names = HashSet::new();
    manifest
        .permissions
        .credential_variables
        .iter()
        .all(|credential| valid_env_name(&credential.name) && names.insert(&credential.name))
        && manifest
            .permissions
            .environment_variables
            .iter()
            .all(|name| valid_env_name(name) && names.insert(name))
}

fn valid_display_name(value: &str) -> bool {
    !value.is_empty() && value.chars().count() <= 64 && !value.chars().any(char::is_control)
}

fn valid_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn valid_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        && value.as_bytes()[0].is_ascii_lowercase()
}

fn validate_id(id: &str) -> Result<()> {
    if valid_id(id) {
        Ok(())
    } else {
        Err(PluginError::InvalidPackage)
    }
}

fn version_in_range(version: &str, compatibility: &Compatibility) -> bool {
    match (
        parse_version(version),
        parse_version(&compatibility.min_core_version),
        parse_version(&compatibility.max_core_version),
    ) {
        (Some(version), Some(minimum), Some(maximum)) => minimum <= version && version <= maximum,
        _ => false,
    }
}

fn parse_version(version: &str) -> Option<(u64, u64, u64)> {
    let mut parts = version.split('.').map(str::parse::<u64>);
    let result = (
        parts.next()?.ok()?,
        parts.next()?.ok()?,
        parts.next()?.ok()?,
    );
    if parts.next().is_some() {
        None
    } else {
        Some(result)
    }
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("plugin");
    for _ in 0..32 {
        let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
        let temporary = parent.join(format!(".{file_name}.tmp-{}-{counter}", std::process::id()));
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = match options.open(&temporary) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.into()),
        };
        let result = (|| {
            use std::io::Write;
            file.write_all(bytes)?;
            file.sync_all()?;
            drop(file);
            fs::rename(&temporary, path)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        return result;
    }
    Err(PluginError::InvalidPackage)
}

fn set_private_permissions(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn package(root: &Path, id: &str) -> PathBuf {
        let source = root.join("source");
        fs::create_dir_all(&source).unwrap();
        let executable = source.join("bin/plugin");
        fs::create_dir_all(executable.parent().unwrap()).unwrap();
        fs::write(&executable, b"opaque fixture executable").unwrap();
        let manifest = PluginManifest {
            manifest_version: 1,
            id: id.into(),
            display_name: "Test Channel".into(),
            version: "1.0.0".into(),
            plugin_type: PluginType::Channel,
            api_version: HOST_API_VERSION,
            protocol_version: 1,
            core_compatibility: Compatibility {
                min_core_version: "0.1.0".into(),
                max_core_version: "0.9.0".into(),
            },
            entrypoint: "bin/plugin".into(),
            integrity: PluginIntegrity {
                sha256: hex::encode(Sha256::digest(b"opaque fixture executable")),
            },
            permissions: PluginPermissions {
                capabilities: vec!["channel.receive_text".into()],
                ..PluginPermissions::default()
            },
            config_schema: serde_json::json!({"type":"object","additionalProperties":false}),
            lifecycle: PluginLifecycle {
                startup: "on_demand".into(),
                shutdown: "graceful_then_terminate".into(),
                request_timeout_ms: 5_000,
                max_in_flight: 16,
                crash_policy: "bounded_restart".into(),
            },
        };
        fs::write(
            source.join(MANIFEST_FILE),
            serde_json::to_vec_pretty(&manifest).unwrap(),
        )
        .unwrap();
        source
    }

    #[test]
    fn executable_hash_streams_through_a_fixed_size_buffer() {
        struct BoundedReader<R> {
            inner: R,
        }

        impl<R: Read> Read for BoundedReader<R> {
            fn read(&mut self, output: &mut [u8]) -> std::io::Result<usize> {
                assert!(
                    output.len() <= HASH_BUFFER_BYTES,
                    "executable hashing must not request an unbounded buffer"
                );
                self.inner.read(output)
            }
        }

        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("large-executable");
        let file = fs::File::create(&path).unwrap();
        let size = 32 * 1024 * 1024;
        file.set_len(size).unwrap();

        let expected = {
            let mut hasher = Sha256::new();
            let zeros = [0_u8; 8 * 1024];
            for _ in 0..(size as usize / zeros.len()) {
                hasher.update(zeros);
            }
            hex::encode(hasher.finalize())
        };
        let streamed = sha256_reader(BoundedReader {
            inner: fs::File::open(&path).unwrap(),
        })
        .unwrap();
        assert_eq!(streamed, expected);
        assert_eq!(sha256_file(&path).unwrap(), expected);
    }

    #[test]
    fn install_enable_disable_remove_lifecycle_is_explicit() {
        let temp = tempfile::tempdir().unwrap();
        let source = package(temp.path(), "test-channel");
        let manager = PluginManager::new(temp.path().join("plugins"), "0.1.0");
        let installed = manager.install(&source).unwrap();
        assert!(!installed.enabled);
        manager.enable("test-channel").unwrap();
        assert!(manager.info("test-channel").unwrap().enabled);
        assert!(matches!(
            manager.remove("test-channel"),
            Err(PluginError::MustDisableBeforeRemoval)
        ));
        manager.disable("test-channel").unwrap();
        manager.remove("test-channel").unwrap();
        assert!(matches!(
            manager.info("test-channel"),
            Err(PluginError::NotInstalled)
        ));
    }

    #[test]
    fn channel_protocol_v2_is_valid_and_harness_remains_v1_only() {
        let temp = tempfile::tempdir().unwrap();
        let manager = PluginManager::new(temp.path().join("plugins"), "0.1.0");

        let source = package(temp.path(), "channel-v2");
        let mut manifest: PluginManifest =
            serde_json::from_slice(&fs::read(source.join(MANIFEST_FILE)).unwrap()).unwrap();
        manifest.protocol_version = PROTOCOL_VERSION_V2;
        fs::write(
            source.join(MANIFEST_FILE),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        assert_eq!(
            manager.install(&source).unwrap().manifest.protocol_version,
            PROTOCOL_VERSION_V2
        );

        let source = package(temp.path(), "harness-v2");
        let mut manifest: PluginManifest =
            serde_json::from_slice(&fs::read(source.join(MANIFEST_FILE)).unwrap()).unwrap();
        manifest.plugin_type = PluginType::Harness;
        manifest.protocol_version = PROTOCOL_VERSION_V2;
        manifest.permissions.capabilities = vec!["harness.plan".into()];
        fs::write(
            source.join(MANIFEST_FILE),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        assert!(matches!(
            manager.install(&source),
            Err(PluginError::InvalidPackage)
        ));
    }

    #[test]
    fn malformed_directory_marker_fails_closed_and_explicit_disable_preserves_content() {
        let temp = tempfile::tempdir().unwrap();
        let manager = PluginManager::new(temp.path().join("plugins"), "0.1.0");
        manager
            .install(&package(temp.path(), "good-channel"))
            .unwrap();
        manager.enable("good-channel").unwrap();
        manager
            .install(&package(temp.path(), "directory-marker"))
            .unwrap();
        let package_dir = manager.root().join("directory-marker");
        let marker = package_dir.join("enabled");
        fs::create_dir_all(marker.join("operator-content")).unwrap();
        fs::write(marker.join("operator-content/keep"), b"preserve me").unwrap();

        assert!(!manager.info("directory-marker").unwrap().enabled);
        assert_eq!(manager.list().unwrap().len(), 2);
        assert!(
            !manager
                .list()
                .unwrap()
                .iter()
                .find(|plugin| plugin.manifest.id == "directory-marker")
                .unwrap()
                .enabled
        );
        assert_eq!(manager.enabled_channels().unwrap().len(), 1);
        assert!(matches!(
            manager.enable("directory-marker"),
            Err(PluginError::MalformedEnabledMarker)
        ));
        assert!(matches!(
            manager.remove("directory-marker"),
            Err(PluginError::MalformedEnabledMarker)
        ));

        manager.disable("directory-marker").unwrap();
        assert!(!marker.exists());
        let quarantines: Vec<_> = fs::read_dir(&package_dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with(".enabled.malformed-"))
            })
            .collect();
        assert_eq!(quarantines.len(), 1);
        assert_eq!(
            fs::read(quarantines[0].join("operator-content/keep")).unwrap(),
            b"preserve me"
        );
        assert!(!manager.info("directory-marker").unwrap().enabled);
        manager.remove("directory-marker").unwrap();
        assert!(matches!(
            manager.info("directory-marker"),
            Err(PluginError::NotInstalled)
        ));
    }

    #[cfg(unix)]
    #[test]
    fn malformed_symlink_marker_fails_closed_and_explicit_disable_preserves_target() {
        let temp = tempfile::tempdir().unwrap();
        let manager = PluginManager::new(temp.path().join("plugins"), "0.1.0");
        manager
            .install(&package(temp.path(), "symlink-marker"))
            .unwrap();
        let package_dir = manager.root().join("symlink-marker");
        let target = temp.path().join("operator-target");
        fs::write(&target, b"preserve target").unwrap();
        let marker = package_dir.join("enabled");
        std::os::unix::fs::symlink(&target, &marker).unwrap();

        assert!(!manager.info("symlink-marker").unwrap().enabled);
        assert!(!manager.list().unwrap()[0].enabled);
        assert!(manager.enabled_channels().unwrap().is_empty());
        assert!(matches!(
            manager.enable("symlink-marker"),
            Err(PluginError::MalformedEnabledMarker)
        ));
        assert!(matches!(
            manager.remove("symlink-marker"),
            Err(PluginError::MalformedEnabledMarker)
        ));

        manager.disable("symlink-marker").unwrap();
        assert!(!marker.exists());
        let quarantines: Vec<_> = fs::read_dir(&package_dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with(".enabled.malformed-"))
            })
            .collect();
        assert_eq!(quarantines.len(), 1);
        assert_eq!(fs::read_link(&quarantines[0]).unwrap(), target);
        assert_eq!(fs::read(&target).unwrap(), b"preserve target");
        manager.remove("symlink-marker").unwrap();
        assert_eq!(fs::read(target).unwrap(), b"preserve target");
    }

    #[test]
    fn rejects_tampered_executable_and_shell_entrypoint() {
        let temp = tempfile::tempdir().unwrap();
        let source = package(temp.path(), "tampered");
        fs::write(source.join("bin/plugin"), b"changed").unwrap();
        let manager = PluginManager::new(temp.path().join("plugins"), "0.1.0");
        assert!(matches!(
            manager.install(&source),
            Err(PluginError::InvalidPackage)
        ));

        let source = package(temp.path(), "shell");
        let mut manifest: PluginManifest =
            serde_json::from_slice(&fs::read(source.join(MANIFEST_FILE)).unwrap()).unwrap();
        manifest.entrypoint = "sh -c true".into();
        // An existing executable with the correct digest must still be rejected.
        fs::rename(source.join("bin/plugin"), source.join(&manifest.entrypoint)).unwrap();
        fs::write(
            source.join(MANIFEST_FILE),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        assert!(matches!(
            manager.install(&source),
            Err(PluginError::InvalidPackage)
        ));
    }

    #[test]
    fn reserved_enable_marker_cannot_be_an_entrypoint() {
        let temp = tempfile::tempdir().unwrap();
        let source = package(temp.path(), "reserved-entrypoint");
        let executable = source.join("bin/plugin");
        fs::copy(&executable, source.join("enabled")).unwrap();
        let mut manifest: PluginManifest =
            serde_json::from_slice(&fs::read(source.join(MANIFEST_FILE)).unwrap()).unwrap();
        manifest.entrypoint = "enabled".into();
        fs::write(
            source.join(MANIFEST_FILE),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        let manager = PluginManager::new(temp.path().join("plugins"), "0.1.0");
        assert!(matches!(
            manager.install(&source),
            Err(PluginError::InvalidPackage)
        ));
    }

    #[test]
    fn rejects_incompatible_core_and_symlinked_entrypoint() {
        let temp = tempfile::tempdir().unwrap();
        let source = package(temp.path(), "incompatible");
        let mut manifest: PluginManifest =
            serde_json::from_slice(&fs::read(source.join(MANIFEST_FILE)).unwrap()).unwrap();
        manifest.core_compatibility = Compatibility {
            min_core_version: "9.0.0".into(),
            max_core_version: "10.0.0".into(),
        };
        fs::write(
            source.join(MANIFEST_FILE),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        let manager = PluginManager::new(temp.path().join("plugins"), "0.1.0");
        assert!(matches!(
            manager.install(&source),
            Err(PluginError::InvalidPackage)
        ));

        #[cfg(unix)]
        {
            let source = package(temp.path(), "symlinked");
            let target = temp.path().join("outside-executable");
            fs::write(&target, b"opaque fixture executable").unwrap();
            fs::remove_file(source.join("bin/plugin")).unwrap();
            std::os::unix::fs::symlink(&target, source.join("bin/plugin")).unwrap();
            assert!(matches!(
                manager.install(&source),
                Err(PluginError::InvalidPackage)
            ));
        }
    }

    #[test]
    fn duplicate_install_is_rejected() {
        let temp = tempfile::tempdir().unwrap();
        let source = package(temp.path(), "duplicate");
        let manager = PluginManager::new(temp.path().join("plugins"), "0.1.0");
        manager.install(&source).unwrap();
        assert!(matches!(
            manager.install(&source),
            Err(PluginError::InvalidPackage)
        ));
    }

    #[test]
    fn rejects_cross_type_capabilities_and_nonempty_config_schema() {
        let temp = tempfile::tempdir().unwrap();
        let manager = PluginManager::new(temp.path().join("plugins"), "0.1.0");

        let source = package(temp.path(), "cross-type");
        let mut manifest: PluginManifest =
            serde_json::from_slice(&fs::read(source.join(MANIFEST_FILE)).unwrap()).unwrap();
        manifest
            .permissions
            .capabilities
            .push("harness.plan".into());
        fs::write(
            source.join(MANIFEST_FILE),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        assert!(matches!(
            manager.install(&source),
            Err(PluginError::InvalidPackage)
        ));

        let source = package(temp.path(), "configured");
        let mut manifest: PluginManifest =
            serde_json::from_slice(&fs::read(source.join(MANIFEST_FILE)).unwrap()).unwrap();
        manifest.config_schema = serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {"token": {"type": "string"}}
        });
        fs::write(
            source.join(MANIFEST_FILE),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        assert!(matches!(
            manager.install(&source),
            Err(PluginError::InvalidPackage)
        ));
    }

    #[test]
    fn unknown_manifest_fields_are_rejected() {
        let temp = tempfile::tempdir().unwrap();
        let source = package(temp.path(), "unknown-field");
        let path = source.join(MANIFEST_FILE);
        let mut manifest: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        manifest["unexpected_security_field"] = serde_json::json!(true);
        fs::write(&path, serde_json::to_vec(&manifest).unwrap()).unwrap();
        let manager = PluginManager::new(temp.path().join("plugins"), "0.1.0");
        assert!(manager.install(&source).is_err());

        let source = package(temp.path(), "unknown-nested-field");
        let path = source.join(MANIFEST_FILE);
        let mut manifest: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        manifest["permissions"]["unexpected_scope"] = serde_json::json!("everywhere");
        fs::write(&path, serde_json::to_vec(&manifest).unwrap()).unwrap();
        assert!(manager.install(&source).is_err());
    }

    #[test]
    fn corrupt_nonhidden_package_entries_fail_closed() {
        let temp = tempfile::tempdir().unwrap();
        let manager = PluginManager::new(temp.path().join("plugins"), "0.1.0");
        fs::create_dir_all(manager.root()).unwrap();
        fs::write(manager.root().join("stray"), b"not a package").unwrap();
        assert!(matches!(manager.list(), Err(PluginError::InvalidPackage)));
        assert!(matches!(
            manager.enabled_channels(),
            Err(PluginError::InvalidPackage)
        ));

        fs::remove_file(manager.root().join("stray")).unwrap();
        fs::create_dir_all(manager.root().join("Invalid_Name")).unwrap();
        assert!(matches!(manager.list(), Err(PluginError::InvalidPackage)));
    }

    #[test]
    fn interrupted_install_and_enable_temporaries_do_not_poison_packages() {
        let temp = tempfile::tempdir().unwrap();
        let manager = PluginManager::new(temp.path().join("plugins"), "0.1.0");
        fs::create_dir_all(manager.root().join(".install-interrupted")).unwrap();
        let source = package(temp.path(), "recoverable");
        manager.install(&source).unwrap();
        fs::write(
            manager.root().join("recoverable/.enabled.tmp-stale"),
            b"stale",
        )
        .unwrap();
        manager.enable("recoverable").unwrap();
        let listed = manager.list().unwrap();
        assert_eq!(listed.len(), 1);
        assert!(listed[0].enabled);
    }

    #[test]
    fn disabled_damage_does_not_block_enabled_channels_and_can_be_removed() {
        let temp = tempfile::tempdir().unwrap();
        let manager = PluginManager::new(temp.path().join("plugins"), "0.1.0");
        manager
            .install(&package(temp.path(), "good-channel"))
            .unwrap();
        manager.enable("good-channel").unwrap();
        manager.install(&package(temp.path(), "damaged")).unwrap();
        manager.disable("damaged").unwrap();
        fs::write(manager.root().join("damaged/plugin.json"), b"not json").unwrap();
        assert_eq!(manager.enabled_channels().unwrap().len(), 1);

        manager
            .install(&package(temp.path(), "enabled-damaged"))
            .unwrap();
        manager.enable("enabled-damaged").unwrap();
        fs::write(
            manager.root().join("enabled-damaged/plugin.json"),
            b"not json",
        )
        .unwrap();
        manager.disable("enabled-damaged").unwrap();
        manager.remove("enabled-damaged").unwrap();
        assert!(matches!(
            manager.info("enabled-damaged"),
            Err(PluginError::NotInstalled)
        ));
    }

    #[test]
    fn enabled_harness_does_not_block_channel_construction() {
        let temp = tempfile::tempdir().unwrap();
        let manager = PluginManager::new(temp.path().join("plugins"), "0.1.0");
        let source = package(temp.path(), "harness");
        let mut manifest: PluginManifest =
            serde_json::from_slice(&fs::read(source.join(MANIFEST_FILE)).unwrap()).unwrap();
        manifest.plugin_type = PluginType::Harness;
        manifest.permissions.capabilities = vec!["harness.plan".into()];
        fs::write(
            source.join(MANIFEST_FILE),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        manager.install(&source).unwrap();
        manager.enable("harness").unwrap();
        manager.install(&package(temp.path(), "channel")).unwrap();
        manager.enable("channel").unwrap();
        assert_eq!(manager.enabled_channels().unwrap().len(), 1);
        assert!(manager.enabled_harness("harness").unwrap().is_some());
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_entrypoint_parent_is_rejected() {
        let temp = tempfile::tempdir().unwrap();
        let source = package(temp.path(), "parent-link");
        let outside = temp.path().join("outside-bin");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("plugin"), b"opaque fixture executable").unwrap();
        fs::remove_dir_all(source.join("bin")).unwrap();
        std::os::unix::fs::symlink(&outside, source.join("bin")).unwrap();
        let manager = PluginManager::new(temp.path().join("plugins"), "0.1.0");
        assert!(matches!(
            manager.install(&source),
            Err(PluginError::InvalidPackage)
        ));
    }
}
