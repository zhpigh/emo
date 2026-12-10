//! Host-native channel loading.
//!
//! ADR 0015 makes channel plugins the distribution path, but it keeps email
//! host-native and does not yet package runtime wrappers for the other adapters
//! the daemon used to build from the environment. Those adapters keep their
//! previous host-native load path so a configured channel does not silently
//! disappear; only Feishu and WeCom are plugin-backed.
//!
//! Every loader below performs no network I/O. `from_env` only reads names and
//! validates local configuration; the daemon opens outbound connections from
//! `Channel::connect` after it owns the exclusive home lock.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use emo_core::{Channel, EmoError, EmoResult};
use emo_plugin_host::PluginManager;

use crate::paths::EmoPaths;

/// Context one host-native loader may need beyond the home path.
///
/// Two channels use it:
///
/// * WhatsApp carries the daemon's memory-only contact registry, which the
///   webhook adapter also writes into, and the webhook connection id that
///   scopes contact resolution.
/// * WeChat Customer Service carries the shared runtime handle. Its callback
///   half and its channel half must share one transport and one in-memory
///   state, so the loader installs the connection's parts into the runtime
///   handle the daemon created before it configured the private ingress.
#[derive(Clone, Default)]
pub struct LoadContext {
    pub whatsapp_contacts: Option<Arc<emo_channel_whatsapp::ContactRegistry>>,
    pub whatsapp_connection_id: String,
    /// The shared WeChat Customer Service runtime, when the channel is
    /// configured.
    pub wechat_kf: Option<Arc<emo_channel_wechat_kf::WeChatKfRuntime>>,
}

/// Build one configured adapter, or `None` when it is not configured.
type LoadChannel = fn(&EmoPaths, &LoadContext) -> EmoResult<Option<Arc<dyn Channel>>>;

/// One channel adapter that the daemon still builds in-process from the
/// environment.
#[derive(Debug, Clone, Copy)]
pub struct HostNativeAdapter {
    /// Channel id reported by [`Channel::id`].
    pub id: &'static str,
    /// Human-readable name used by diagnostics.
    pub display_name: &'static str,
    /// Cargo package that provides the adapter, used by architecture tests.
    pub crate_name: &'static str,
    /// Environment variables that configure the adapter (names only).
    pub variables: &'static [&'static str],
    /// Build the adapter, or `None` when it is not configured.
    pub load: LoadChannel,
    /// Whether invalid configuration aborts daemon startup.
    ///
    /// X keeps the base behavior: invalid optional configuration disables only
    /// that channel. Every other adapter fails closed at startup.
    pub fatal_on_invalid_config: bool,
}

/// Coerce a concrete adapter into the trait object the factory stores.
fn boxed<T>(result: EmoResult<Option<Arc<T>>>) -> EmoResult<Option<Arc<dyn Channel>>>
where
    T: Channel + 'static,
{
    result.map(|channel| channel.map(|channel| channel as Arc<dyn Channel>))
}

fn load_dingtalk(_: &EmoPaths, _: &LoadContext) -> EmoResult<Option<Arc<dyn Channel>>> {
    emo_channel_dingtalk::from_env()
}

fn load_discord(_: &EmoPaths, _: &LoadContext) -> EmoResult<Option<Arc<dyn Channel>>> {
    emo_channel_discord::from_env()
}

fn load_email(_: &EmoPaths, _: &LoadContext) -> EmoResult<Option<Arc<dyn Channel>>> {
    emo_channel_email::from_env()
}

fn load_googlechat(_: &EmoPaths, _: &LoadContext) -> EmoResult<Option<Arc<dyn Channel>>> {
    boxed(emo_channel_googlechat::from_env())
}

fn load_line(_: &EmoPaths, _: &LoadContext) -> EmoResult<Option<Arc<dyn Channel>>> {
    boxed(emo_channel_line::from_env())
}

fn load_mastodon(_: &EmoPaths, _: &LoadContext) -> EmoResult<Option<Arc<dyn Channel>>> {
    emo_channel_mastodon::from_env()
}

fn load_matrix(_: &EmoPaths, _: &LoadContext) -> EmoResult<Option<Arc<dyn Channel>>> {
    boxed(emo_channel_matrix::from_env())
}

fn load_messenger(_: &EmoPaths, _: &LoadContext) -> EmoResult<Option<Arc<dyn Channel>>> {
    emo_channel_messenger::from_env()
}

fn load_qq(_: &EmoPaths, _: &LoadContext) -> EmoResult<Option<Arc<dyn Channel>>> {
    emo_channel_qq::from_env()
}

fn load_slack(_: &EmoPaths, _: &LoadContext) -> EmoResult<Option<Arc<dyn Channel>>> {
    boxed(emo_channel_slack::from_env())
}

fn load_teams(_: &EmoPaths, _: &LoadContext) -> EmoResult<Option<Arc<dyn Channel>>> {
    boxed(emo_channel_teams::from_env())
}

fn load_telegram(_: &EmoPaths, _: &LoadContext) -> EmoResult<Option<Arc<dyn Channel>>> {
    emo_channel_telegram::from_env()
}

fn load_viber(_: &EmoPaths, _: &LoadContext) -> EmoResult<Option<Arc<dyn Channel>>> {
    emo_channel_viber::from_env()
}

fn load_wechat(_: &EmoPaths, _: &LoadContext) -> EmoResult<Option<Arc<dyn Channel>>> {
    emo_channel_wechat_ilink::from_env()
        .map(|channel| channel.map(|channel| channel as Arc<dyn Channel>))
}

fn load_wechat_kf(_: &EmoPaths, context: &LoadContext) -> EmoResult<Option<Arc<dyn Channel>>> {
    // The callback half and the channel half share one runtime. The daemon
    // created the runtime before it configured the private ingress, so the
    // callback adapter can already be registered; the loader now installs the
    // connection's parts into it, and both halves then use the same transport
    // and the same per-person state.
    let Some(runtime) = context.wechat_kf.as_ref() else {
        return Ok(None);
    };
    let Some(parts) = runtime.parts() else {
        return Ok(None);
    };
    Ok(Some(emo_channel_wechat_kf::WeChatKfRuntime::channel(
        &parts,
    )?))
}

/// Load the WhatsApp channel with the daemon's memory-only contact registry.
///
/// The registry is shared with the webhook adapter, so a verified inbound
/// message teaches the outbound channel which contact a message came from.
/// The WhatsApp channel is otherwise configured exactly like every other
/// host-native adapter.
fn load_whatsapp(_: &EmoPaths, context: &LoadContext) -> EmoResult<Option<Arc<dyn Channel>>> {
    let Some(config) = emo_channel_whatsapp::WhatsAppConfig::from_env()? else {
        return Ok(None);
    };
    let Some(contacts) = context.whatsapp_contacts.clone() else {
        // Without a shared registry the channel cannot resolve a contact
        // reference, so no WhatsApp send would ever be possible. Fail closed
        // instead of constructing a channel that can never send.
        return Err(EmoError::Channel(
            "WhatsApp requires the daemon's shared contact registry".into(),
        ));
    };
    let channel = emo_channel_whatsapp::WhatsAppChannel::with_shared_contacts(
        config,
        contacts,
        context.whatsapp_connection_id.clone(),
    )?;
    Ok(Some(channel as Arc<dyn Channel>))
}

fn load_x(paths: &EmoPaths, _: &LoadContext) -> EmoResult<Option<Arc<dyn Channel>>> {
    emo_channel_x::from_env(paths.run_dir().join("x-poll-cursor.json"))
}

/// Every host-native adapter, in one table.
///
/// Feishu and WeCom are absent on purpose: their runtime plugin wrappers are
/// the only load path, and the daemon must not link their adapter crates.
/// Weibo is absent because the frozen base never loaded it from the
/// environment; adding a load path for it would be a new capability.
pub const HOST_NATIVE_ADAPTERS: &[HostNativeAdapter] = &[
    HostNativeAdapter {
        id: "dingtalk",
        display_name: "DingTalk",
        crate_name: "emo-channel-dingtalk",
        variables: &[
            "EMO_DINGTALK_CLIENT_ID",
            "EMO_DINGTALK_CLIENT_SECRET",
            "EMO_DINGTALK_ROBOT_CODE",
        ],
        load: load_dingtalk,
        fatal_on_invalid_config: true,
    },
    HostNativeAdapter {
        id: "discord",
        display_name: "Discord",
        crate_name: "emo-channel-discord",
        variables: &["EMO_DISCORD_BOT_TOKEN", "EMO_DISCORD_MESSAGE_CONTENT"],
        load: load_discord,
        fatal_on_invalid_config: true,
    },
    HostNativeAdapter {
        id: "email",
        display_name: "Email",
        crate_name: "emo-channel-email",
        variables: &["EMO_EMAIL_ACCOUNTS"],
        load: load_email,
        fatal_on_invalid_config: true,
    },
    HostNativeAdapter {
        id: "googlechat",
        display_name: "Google Chat",
        crate_name: "emo-channel-googlechat",
        variables: &[
            "EMO_GOOGLE_CHAT_SERVICE_ACCOUNT_FILE",
            "EMO_GOOGLE_CHAT_SPACES",
        ],
        load: load_googlechat,
        fatal_on_invalid_config: true,
    },
    HostNativeAdapter {
        id: "line",
        display_name: "LINE",
        crate_name: "emo-channel-line",
        variables: &["EMO_LINE_CHANNEL_ACCESS_TOKEN", "EMO_LINE_CHANNEL_SECRET"],
        load: load_line,
        fatal_on_invalid_config: true,
    },
    HostNativeAdapter {
        id: "mastodon",
        display_name: "Mastodon",
        crate_name: "emo-channel-mastodon",
        variables: &["EMO_MASTODON_BASE_URL", "EMO_MASTODON_ACCESS_TOKEN"],
        load: load_mastodon,
        fatal_on_invalid_config: true,
    },
    HostNativeAdapter {
        id: "matrix",
        display_name: "Matrix",
        crate_name: "emo-channel-matrix",
        variables: &[
            "EMO_MATRIX_ACCESS_TOKEN",
            "EMO_MATRIX_HOMESERVER",
            "EMO_MATRIX_ROOMS",
        ],
        load: load_matrix,
        fatal_on_invalid_config: true,
    },
    HostNativeAdapter {
        id: "messenger",
        display_name: "Messenger",
        crate_name: "emo-channel-messenger",
        variables: &["EMO_MESSENGER_PAGE_ACCESS_TOKEN", "EMO_MESSENGER_PAGE_ID"],
        load: load_messenger,
        fatal_on_invalid_config: true,
    },
    HostNativeAdapter {
        id: "qq",
        display_name: "QQ",
        crate_name: "emo-channel-qq",
        variables: &["EMO_QQ_APP_ID", "EMO_QQ_CLIENT_SECRET"],
        load: load_qq,
        fatal_on_invalid_config: true,
    },
    HostNativeAdapter {
        id: "slack",
        display_name: "Slack",
        crate_name: "emo-channel-slack",
        variables: &["EMO_SLACK_APP_TOKEN", "EMO_SLACK_BOT_TOKEN"],
        load: load_slack,
        fatal_on_invalid_config: true,
    },
    HostNativeAdapter {
        id: "teams",
        display_name: "Microsoft Teams",
        crate_name: "emo-channel-teams",
        variables: &[
            "EMO_TEAMS_TENANT_ID",
            "EMO_TEAMS_CLIENT_ID",
            "EMO_TEAMS_CLIENT_SECRET",
        ],
        load: load_teams,
        fatal_on_invalid_config: true,
    },
    HostNativeAdapter {
        id: "telegram",
        display_name: "Telegram",
        crate_name: "emo-channel-telegram",
        variables: &["EMO_TELEGRAM_BOT_TOKEN"],
        load: load_telegram,
        fatal_on_invalid_config: true,
    },
    HostNativeAdapter {
        id: "viber",
        display_name: "Viber",
        crate_name: "emo-channel-viber",
        variables: &[
            "EMO_VIBER_BOT_TOKEN",
            "EMO_VIBER_SENDER_NAME",
            "EMO_VIBER_ALLOWED_RECEIVERS",
        ],
        load: load_viber,
        fatal_on_invalid_config: true,
    },
    HostNativeAdapter {
        id: "wechat",
        display_name: "WeChat",
        crate_name: "emo-channel-wechat-ilink",
        variables: &[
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
        ],
        load: load_wechat,
        fatal_on_invalid_config: true,
    },
    HostNativeAdapter {
        id: "wechat-kf",
        display_name: "WeChat Customer Service",
        crate_name: "emo-channel-wechat-kf",
        variables: &[
            "EMO_WECHAT_KF_CORP_ID",
            "EMO_WECHAT_KF_CORP_SECRET",
            "EMO_WECHAT_KF_CALLBACK_TOKEN",
            "EMO_WECHAT_KF_ENCODING_AES_KEY",
            "EMO_WECHAT_KF_OPEN_KF_ID",
        ],
        load: load_wechat_kf,
        fatal_on_invalid_config: true,
    },
    HostNativeAdapter {
        id: "whatsapp",
        display_name: "WhatsApp Cloud",
        crate_name: "emo-channel-whatsapp",
        variables: &["EMO_WHATSAPP_ACCESS_TOKEN", "EMO_WHATSAPP_PHONE_NUMBER_ID"],
        load: load_whatsapp,
        fatal_on_invalid_config: true,
    },
    HostNativeAdapter {
        id: "x",
        display_name: "X",
        crate_name: "emo-channel-x",
        variables: &["EMO_X_ACCESS_TOKEN", "EMO_X_USER_ID"],
        load: load_x,
        fatal_on_invalid_config: false,
    },
];

/// Build every configured host-native channel.
///
/// A loader that returns `None` means its channel is not configured. Invalid
/// configuration is fatal except for adapters that mark themselves optional,
/// which degrade exactly like the frozen base: warn without leaking values
/// and leave only that channel disabled.
pub fn load(paths: &EmoPaths, context: &LoadContext) -> EmoResult<Vec<Arc<dyn Channel>>> {
    let mut channels = Vec::new();
    for adapter in HOST_NATIVE_ADAPTERS {
        match (adapter.load)(paths, context) {
            Ok(None) => {}
            Ok(Some(channel)) => {
                if channel.id() != adapter.id {
                    return Err(EmoError::Channel(format!(
                        "host-native adapter {} returned channel {}",
                        adapter.id,
                        channel.id()
                    )));
                }
                channels.push(channel);
            }
            Err(error) if adapter.fatal_on_invalid_config => return Err(error),
            Err(_) => {
                // Configuration errors may contain user-provided values. Keep
                // the diagnostic generic and disable only this channel.
                tracing::warn!(
                    channel = adapter.id,
                    "channel configuration invalid; channel disabled"
                );
            }
        }
    }
    Ok(channels)
}

/// Merge host-native and plugin-backed channels fail-closed.
///
/// Each channel id may have exactly one provider. A duplicate, whether from
/// two installed plugins or from a plugin plus the host-native loader, aborts
/// startup instead of silently loading both.
pub fn merge(
    host_channels: Vec<Arc<dyn Channel>>,
    plugin_channels: Vec<Arc<dyn Channel>>,
) -> EmoResult<Vec<Arc<dyn Channel>>> {
    let mut seen = HashSet::new();
    let mut merged = Vec::with_capacity(host_channels.len() + plugin_channels.len());
    for channel in host_channels.into_iter().chain(plugin_channels) {
        let id = channel.id().to_owned();
        if !seen.insert(id.clone()) {
            return Err(EmoError::Channel(format!(
                "channel {id} is provided more than once; disable the duplicate plugin or its host-native configuration"
            )));
        }
        merged.push(channel);
    }
    Ok(merged)
}

/// The daemon's production channel factory.
///
/// Plugin discovery and host-native construction both run inside the exclusive
/// home lock because this function is called from [`crate::ChannelSource`].
///
/// The WeChat Customer Service runtime is filled in here: the daemon created
/// the runtime handle before it configured the private ingress, and this
/// factory installs the connection's parts into it. The callback adapter that
/// the ingress already holds resolves the parts through the same handle, so
/// the two halves share one transport and one per-person state.
pub fn load_channels(
    plugin_root: PathBuf,
    paths: &EmoPaths,
    whatsapp_contacts: Arc<emo_channel_whatsapp::ContactRegistry>,
    whatsapp_connection_id: String,
    wechat_kf: Option<Arc<emo_channel_wechat_kf::WeChatKfRuntime>>,
) -> EmoResult<Vec<Arc<dyn Channel>>> {
    let plugins = PluginManager::new(plugin_root, env!("CARGO_PKG_VERSION"));
    let plugin_channels = plugins.enabled_channels().map_err(|error| {
        EmoError::Channel(format!(
            "installed channel plugin validation failed: {error}"
        ))
    })?;
    let context = LoadContext {
        whatsapp_contacts: Some(whatsapp_contacts),
        whatsapp_connection_id,
        wechat_kf,
    };
    let channels = merge(load(paths, &context)?, plugin_channels)?;
    let enabled: Vec<String> = channels
        .iter()
        .map(|channel| channel.id().to_owned())
        .collect();
    crate::staged::warn_unbacked_plugin_adapters(&enabled);
    Ok(channels)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_native_adapter_ids_are_unique() {
        let mut ids: Vec<&str> = HOST_NATIVE_ADAPTERS
            .iter()
            .map(|adapter| adapter.id)
            .collect();
        ids.sort_unstable();
        let count = ids.len();
        ids.dedup();
        assert_eq!(ids.len(), count, "host-native adapter ids must be unique");
    }

    #[test]
    fn host_native_adapter_crates_are_unique_and_named() {
        let mut crates: Vec<&str> = HOST_NATIVE_ADAPTERS
            .iter()
            .map(|adapter| adapter.crate_name)
            .collect();
        crates.sort_unstable();
        let count = crates.len();
        crates.dedup();
        assert_eq!(crates.len(), count, "adapter crates must be unique");
        assert!(
            crates.iter().all(|name| name.starts_with("emo-channel-")),
            "every host-native adapter must name its channel crate"
        );
        assert!(
            HOST_NATIVE_ADAPTERS
                .iter()
                .all(|adapter| !adapter.variables.is_empty()),
            "every host-native adapter must name the variables that configure it"
        );
    }

    #[test]
    fn host_native_adapters_exclude_plugin_backed_channels() {
        for id in ["feishu", "wecom"] {
            assert!(
                !HOST_NATIVE_ADAPTERS.iter().any(|adapter| adapter.id == id),
                "{id} is plugin-backed and must not have a host-native load path"
            );
        }
    }
}
