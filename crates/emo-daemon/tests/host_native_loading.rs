//! Offline evidence that the production channel factory still loads the
//! host-native adapters the frozen base loaded.
//!
//! The test calls the same factory entry point the daemon binary uses, with an
//! empty plugin root, and only synthetic environment values. No channel is
//! connected, so no network request is made and no real credential is used.

use std::ffi::OsString;
use std::sync::{Arc, Mutex};

use emo_core::EmoError;
use emo_daemon::EmoPaths;
use emo_daemon::host_channels::{HOST_NATIVE_ADAPTERS, LoadContext, load, load_channels, merge};

/// `std::env` is process-wide; the two tests share one lock.
static ENVIRONMENT: Mutex<()> = Mutex::new(());

/// Environment variables the tests touch, plus every adapter variable, so a
/// developer shell cannot inject an unrelated channel into the factory.
const ISOLATED_VARIABLES: &[&str] = &[
    "EMO_DINGTALK_CLIENT_ID",
    "EMO_DINGTALK_CLIENT_SECRET",
    "EMO_DINGTALK_ROBOT_CODE",
    "EMO_DISCORD_BOT_TOKEN",
    "EMO_DISCORD_MESSAGE_CONTENT",
    "EMO_EMAIL_ACCOUNTS",
    "EMO_EMAIL_ACCOUNT_WORK_IMAP_HOST",
    "EMO_EMAIL_ACCOUNT_WORK_SMTP_HOST",
    "EMO_EMAIL_ACCOUNT_WORK_AUTH_MODE",
    "EMO_EMAIL_ACCOUNT_WORK_CREDENTIAL",
    "EMO_EMAIL_ACCOUNT_WORK_FROM",
    "EMO_EMAIL_IMAP_USERNAME",
    "EMO_EMAIL_SMTP_USERNAME",
    "EMO_GOOGLE_CHAT_SERVICE_ACCOUNT_FILE",
    "EMO_GOOGLE_CHAT_SPACES",
    "EMO_LINE_CHANNEL_ACCESS_TOKEN",
    "EMO_LINE_CHANNEL_SECRET",
    "EMO_MASTODON_BASE_URL",
    "EMO_MASTODON_ACCESS_TOKEN",
    "EMO_MATRIX_ACCESS_TOKEN",
    "EMO_MATRIX_HOMESERVER",
    "EMO_MATRIX_ROOMS",
    "EMO_MESSENGER_PAGE_ACCESS_TOKEN",
    "EMO_MESSENGER_PAGE_ID",
    "EMO_QQ_APP_ID",
    "EMO_QQ_CLIENT_SECRET",
    "EMO_SLACK_APP_TOKEN",
    "EMO_SLACK_BOT_TOKEN",
    "EMO_TEAMS_TENANT_ID",
    "EMO_TEAMS_CLIENT_ID",
    "EMO_TEAMS_CLIENT_SECRET",
    "EMO_TELEGRAM_BOT_TOKEN",
    "EMO_VIBER_BOT_TOKEN",
    "EMO_VIBER_SENDER_NAME",
    "EMO_VIBER_ALLOWED_RECEIVERS",
    "EMO_WECHAT_ILINK",
    "EMO_WECHAT_ILINK_TOKEN",
    "EMO_WECHAT_ILINK_USER_ID",
    "EMO_WECHAT_ILINK_BOT_ID",
    "EMO_WECHAT_ILINK_BASE_URL",
    "EMO_WECHAT_ILINK_ALLOWED_TARGETS",
    "EMO_WECHAT_ILINK_POLL_TIMEOUT_MS",
    "EMO_WECHAT_ILINK_REQUEST_TIMEOUT_MS",
    "EMO_WECHAT_ILINK_SESSION_TTL_MS",
    "EMO_WECHAT_ILINK_ROUTE_TAG",
    "EMO_WHATSAPP_ACCESS_TOKEN",
    "EMO_WHATSAPP_PHONE_NUMBER_ID",
    "EMO_WHATSAPP_ALLOWED_RECIPIENTS",
    "EMO_WHATSAPP_SEND_AUTHORIZED",
    "EMO_X_ACCESS_TOKEN",
    "EMO_X_USER_ID",
    "EMO_FEISHU_APP_ID",
    "EMO_FEISHU_APP_SECRET",
    "EMO_WECOM_BOT_ID",
    "EMO_WECOM_BOT_SECRET",
];

struct EnvironmentReset {
    saved: Vec<(&'static str, Option<OsString>)>,
}

impl EnvironmentReset {
    fn new() -> Self {
        let saved = ISOLATED_VARIABLES
            .iter()
            .map(|name| (*name, std::env::var_os(name)))
            .collect();
        for name in ISOLATED_VARIABLES {
            // SAFETY: the test binary serializes all environment mutation
            // through `ENVIRONMENT`.
            unsafe { std::env::remove_var(name) };
        }
        Self { saved }
    }

    fn set(&self, name: &str, value: &str) {
        // SAFETY: see `new`.
        unsafe { std::env::set_var(name, value) };
    }
}

impl Drop for EnvironmentReset {
    fn drop(&mut self) {
        for (name, value) in self.saved.drain(..) {
            // SAFETY: see `EnvironmentReset::new`.
            unsafe {
                match value {
                    Some(value) => std::env::set_var(name, value),
                    None => std::env::remove_var(name),
                }
            }
        }
    }
}

/// Synthetic values that satisfy each adapter's local validation. None of
/// these is a real credential and none triggers network I/O at construction.
fn configure_required_channels(environment: &EnvironmentReset) {
    environment.set("EMO_EMAIL_ACCOUNTS", "work");
    environment.set("EMO_EMAIL_ACCOUNT_WORK_IMAP_HOST", "imap.example.invalid");
    environment.set("EMO_EMAIL_ACCOUNT_WORK_SMTP_HOST", "smtp.example.invalid");
    environment.set("EMO_EMAIL_ACCOUNT_WORK_AUTH_MODE", "app_password");
    environment.set("EMO_EMAIL_ACCOUNT_WORK_CREDENTIAL", "synthetic-credential");
    environment.set("EMO_EMAIL_ACCOUNT_WORK_FROM", "owner@example.invalid");
    environment.set("EMO_EMAIL_IMAP_USERNAME", "synthetic-owner");
    environment.set("EMO_EMAIL_SMTP_USERNAME", "synthetic-owner");

    environment.set(
        "EMO_TEAMS_TENANT_ID",
        "11111111-1111-1111-1111-111111111111",
    );
    environment.set(
        "EMO_TEAMS_CLIENT_ID",
        "22222222-2222-2222-2222-222222222222",
    );
    environment.set("EMO_TEAMS_CLIENT_SECRET", "synthetic-client-secret-value");

    environment.set("EMO_X_ACCESS_TOKEN", "synthetic-access-token");
    environment.set("EMO_X_USER_ID", "1234567890");

    environment.set("EMO_LINE_CHANNEL_ACCESS_TOKEN", "synthetic-access-token");

    environment.set("EMO_WHATSAPP_ACCESS_TOKEN", "synthetic-access-token");
    environment.set("EMO_WHATSAPP_PHONE_NUMBER_ID", "1234567890");
    environment.set("EMO_WHATSAPP_ALLOWED_RECIPIENTS", "phone:1234567890");
    environment.set("EMO_WHATSAPP_SEND_AUTHORIZED", "true");
}

#[test]
fn production_factory_loads_the_required_host_native_channels_offline() {
    let _guard = ENVIRONMENT.lock().unwrap();
    let environment = EnvironmentReset::new();
    configure_required_channels(&environment);

    let home = tempfile::tempdir().unwrap();
    let paths = EmoPaths::from_home(home.path());
    let plugin_root = home.path().join("plugins");
    let channels = load_channels(
        plugin_root,
        &paths,
        Arc::new(emo_channel_whatsapp::ContactRegistry::new()),
        "wa-main".to_owned(),
        None,
    )
    .expect("the production factory must load configured host-native channels");

    let loaded: Vec<&str> = channels.iter().map(|channel| channel.id()).collect();
    for required in ["email", "teams", "x", "line", "whatsapp"] {
        assert!(
            loaded.contains(&required),
            "production factory did not load configured channel {required}; loaded {loaded:?}"
        );
    }
    // The single source of truth for the host-native set lists each required
    // adapter, so a future table edit cannot silently drop one.
    for required in ["email", "teams", "x", "line", "whatsapp"] {
        assert!(
            HOST_NATIVE_ADAPTERS
                .iter()
                .any(|adapter| adapter.id == required),
            "the host-native adapter table must keep {required}"
        );
    }
}

#[test]
fn a_channel_id_from_two_providers_fails_closed() {
    let _guard = ENVIRONMENT.lock().unwrap();
    let environment = EnvironmentReset::new();
    configure_required_channels(&environment);

    let home = tempfile::tempdir().unwrap();
    let paths = EmoPaths::from_home(home.path());
    let context = LoadContext {
        whatsapp_contacts: Some(Arc::new(emo_channel_whatsapp::ContactRegistry::new())),
        whatsapp_connection_id: "wa-main".to_owned(),
        wechat_kf: None,
    };
    let host_channels = load(&paths, &context).expect("host-native channels must load");

    // A second provider for the same channel id, as if an installed plugin also
    // declared `email`. The merge must reject the duplicate instead of loading
    // both.
    let duplicate = emo_channel_email::from_env()
        .expect("synthetic email configuration must build")
        .expect("synthetic email configuration must be present");

    let Err(error) = merge(host_channels, vec![duplicate]) else {
        panic!("a duplicate channel id must fail closed");
    };
    assert!(
        matches!(&error, EmoError::Channel(message) if message.contains("email")),
        "the duplicate error must name the channel id, got: {error}"
    );
}

/// A plugin package installed by a previous core release must not stop the
/// daemon from starting.
///
/// The installed manifest keeps the compatibility range it was built with, so
/// a package declaring `0.1.0..=0.1.0` is out of range for the running core.
/// The daemon must skip that package instead of refusing to start, and the
/// package must not become an available channel.
#[test]
fn a_stale_installed_plugin_package_does_not_block_daemon_startup() {
    let _guard = ENVIRONMENT.lock().unwrap();
    let environment = EnvironmentReset::new();
    configure_required_channels(&environment);

    let home = tempfile::tempdir().unwrap();
    let paths = EmoPaths::from_home(home.path());
    let plugin_root = home.path().join("plugins");

    // Build and install a package the way the previous core release did.
    let source = home.path().join("package-source");
    std::fs::create_dir_all(source.join("bin")).unwrap();
    let script = "#!/bin/sh\nexit 0\n";
    std::fs::write(source.join("bin/plugin"), script).unwrap();
    let manifest = serde_json::json!({
        "manifest_version": 1,
        "id": "stale-channel",
        "display_name": "Stale Channel",
        "version": "0.1.0",
        "plugin_type": "channel",
        "api_version": 1,
        "protocol_version": 1,
        "core_compatibility": {"min_core_version": "0.1.0", "max_core_version": "0.1.0"},
        "entrypoint": "bin/plugin",
        "integrity": {"sha256": emo_core::hash_bytes(script.as_bytes())},
        "permissions": {
            "network_domains": [],
            "credential_variables": [],
            "environment_variables": [],
            "capabilities": ["channel.receive_text"],
            "attachments": false
        },
        "config_schema": {"type": "object", "additionalProperties": false, "properties": {}},
        "lifecycle": {
            "startup": "on_demand",
            "shutdown": "graceful_then_terminate",
            "request_timeout_ms": 1000,
            "max_in_flight": 1,
            "crash_policy": "bounded_restart"
        }
    });
    std::fs::write(
        source.join("plugin.json"),
        serde_json::to_vec(&manifest).unwrap(),
    )
    .unwrap();
    let previous_core = emo_plugin_host::PluginManager::new(plugin_root.clone(), "0.1.0");
    previous_core.install(&source).unwrap();
    previous_core.enable("stale-channel").unwrap();

    // The running core is newer. The production factory must still start.
    let channels = load_channels(
        plugin_root,
        &paths,
        Arc::new(emo_channel_whatsapp::ContactRegistry::new()),
        "wa-main".to_owned(),
        None,
    )
    .expect("a stale plugin package must not block daemon startup");
    let loaded: Vec<&str> = channels.iter().map(|channel| channel.id()).collect();
    assert!(
        !loaded.contains(&"stale-channel"),
        "an out-of-range package must not become an available channel; loaded {loaded:?}"
    );
    // The host-native channels still load.
    for required in ["email", "teams", "x", "line", "whatsapp"] {
        assert!(
            loaded.contains(&required),
            "production factory did not load configured channel {required}; loaded {loaded:?}"
        );
    }
}
