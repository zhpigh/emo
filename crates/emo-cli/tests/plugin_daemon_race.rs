//! The resident daemon must not discover enabled plugins while a CLI plugin
//! mutation is in flight on the same home.
//!
//! The daemon takes the same exclusive home lock as `emo plugin
//! enable|disable|remove`. The daemon therefore either observes the mutation
//! or fails to start; it must never discover a half-applied plugin state.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use emo_cli::plugin::require_stopped_daemon;
use emo_core::hash_bytes;
use emo_daemon::{ChannelSource, EmoPaths, ServerConfig, start_with_channels};
use emo_plugin_host::PluginManager;
use serde_json::json;

/// Install one channel plugin package and return its manager.
fn install_test_channel(scratch: &Path, plugins_root: &Path) -> PluginManager {
    let source = scratch.join("package-source");
    std::fs::create_dir_all(source.join("bin")).unwrap();
    let script = "#!/bin/sh\nwhile IFS= read -r line; do\n  id=${line#*\\\"request_id\\\":}\n  id=${id%%,*}\n  printf '%s\\n' \"{\\\"protocol_version\\\":1,\\\"request_id\\\":$id,\\\"ok\\\":true,\\\"result\\\":null,\\\"error_code\\\":null}\"\ndone\n";
    std::fs::write(source.join("bin/plugin"), script).unwrap();
    let manifest = json!({
        "manifest_version": 1,
        "id": "test-channel",
        "display_name": "Test Channel",
        "version": "0.1.0",
        "plugin_type": "channel",
        "api_version": 1,
        "protocol_version": 1,
        "core_compatibility": {"min_core_version": "0.1.0", "max_core_version": "0.9.0"},
        "entrypoint": "bin/plugin",
        "integrity": {"sha256": hash_bytes(script.as_bytes())},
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
    let manager = PluginManager::new(plugins_root, "0.1.0");
    manager.install(&source).unwrap();
    manager
}

#[tokio::test]
async fn a_cli_mutation_and_a_daemon_start_cannot_interleave() {
    let temp = tempfile::tempdir().unwrap();
    let paths = EmoPaths::from_home(temp.path().join("emo"));
    paths.prepare().unwrap();
    let plugins_root = paths.root.join("plugins");
    let manager = install_test_channel(temp.path(), &plugins_root);

    // The CLI mutates the plugin state while holding the exclusive home lock.
    let (locked_tx, locked_rx) = std::sync::mpsc::channel::<()>();
    let (proceed_tx, proceed_rx) = std::sync::mpsc::channel::<()>();
    let cli_paths = paths.clone();
    let cli_plugins_root = plugins_root.clone();
    let cli = std::thread::spawn(move || {
        let _lock = require_stopped_daemon(&cli_paths).unwrap();
        locked_tx.send(()).unwrap();
        proceed_rx.recv().unwrap();
        let manager = PluginManager::new(cli_plugins_root, "0.1.0");
        manager.enable("test-channel").unwrap();
    });

    // The daemon start races the in-flight mutation. It must fail
    // deterministically instead of discovering plugin state mid-mutation.
    locked_rx.recv().unwrap();
    let discovered = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&discovered);
    let attempt = start_with_channels(
        paths.clone(),
        ServerConfig::default(),
        ChannelSource::Factory(Box::new(move || {
            flag.store(true, Ordering::SeqCst);
            Ok(Vec::new())
        })),
    )
    .await;
    assert!(
        attempt.is_err(),
        "the daemon must not start while a CLI mutation owns the home"
    );
    assert!(
        !discovered.load(Ordering::SeqCst),
        "plugin discovery must not run before the daemon owns the home lock"
    );

    proceed_tx.send(()).unwrap();
    cli.join().unwrap();

    // The mutation is complete: the daemon now observes the enabled plugin.
    let observed = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = Arc::clone(&observed);
    let discovery_manager = PluginManager::new(plugins_root.clone(), "0.1.0");
    let handle = start_with_channels(
        paths.clone(),
        ServerConfig::default(),
        ChannelSource::Factory(Box::new(move || {
            let channels = discovery_manager.enabled_channels().unwrap();
            sink.lock()
                .unwrap()
                .extend(channels.iter().map(|channel| channel.id().to_owned()));
            Ok(channels)
        })),
    )
    .await
    .unwrap();
    let observed_ids = observed.lock().unwrap().clone();
    assert_eq!(
        observed_ids,
        vec!["test-channel".to_owned()],
        "the daemon must observe the completed mutation"
    );
    handle.shutdown().await.unwrap();

    // The reverse order is equally safe: the mutation waits for the daemon to
    // release the home, so the daemon's view stays stable.
    {
        let _lock = require_stopped_daemon(&paths).unwrap();
        manager.disable("test-channel").unwrap();
    }

    let observed = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = Arc::clone(&observed);
    let discovery_manager = PluginManager::new(plugins_root.clone(), "0.1.0");
    let handle = start_with_channels(
        paths.clone(),
        ServerConfig::default(),
        ChannelSource::Factory(Box::new(move || {
            let channels = discovery_manager.enabled_channels().unwrap();
            sink.lock()
                .unwrap()
                .extend(channels.iter().map(|channel| channel.id().to_owned()));
            Ok(channels)
        })),
    )
    .await
    .unwrap();
    assert!(
        observed.lock().unwrap().is_empty(),
        "a disabled plugin must not be discovered"
    );
    handle.shutdown().await.unwrap();
}
