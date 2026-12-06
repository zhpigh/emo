//! Offline fixture for `scripts/dev/verify-channel.sh`.
//!
//! This binary starts the real daemon server with the in-memory
//! [`emo_testkit::FakeChannel`] inside a caller-supplied `EMO_HOME`. It injects
//! one inbound marker, waits for `SIGINT`/`SIGTERM`, then writes an evidence
//! file containing outbound metadata and body hashes only. It never stores the
//! marker in that file.
//!
//! `EMO_VERIFY_NEGATIVE_CONTROL=1` additionally writes the inbound marker to
//! `EMO_VERIFY_LEAK_PATH`. That deliberately broken behavior exists only to
//! prove the offline verification fails closed when content reaches disk. It
//! is never used for a live channel run.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use emo_core::{Channel, Policy};
use emo_daemon::{EmoPaths, ServerConfig, start};
use emo_testkit::FakeChannel;
use serde_json::json;

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

fn required_env(name: &str) -> io::Result<String> {
    std::env::var(name).map_err(|_| invalid(format!("{name} must be set")))
}

fn parse_home() -> io::Result<PathBuf> {
    let mut home = None;
    let mut take_next = false;
    for argument in std::env::args().skip(1) {
        if take_next {
            home = Some(PathBuf::from(argument));
            take_next = false;
            continue;
        }
        match argument.as_str() {
            "--home" => take_next = true,
            "--help" | "-h" => {
                println!("usage: emo-verify-fixture --home <EMO_HOME>");
                std::process::exit(0);
            }
            other => return Err(invalid(format!("unknown argument: {other}"))),
        }
    }
    if take_next {
        return Err(invalid("--home requires a directory"));
    }
    home.ok_or_else(|| invalid("missing required --home <EMO_HOME>"))
}

#[cfg(unix)]
async fn wait_for_signal() {
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .expect("install SIGTERM handler");
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = terminate.recv() => {}
    }
}

#[cfg(not(unix))]
async fn wait_for_signal() {
    let _ = tokio::signal::ctrl_c().await;
}

fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(std::io::stderr)
        .with_max_level(tracing::Level::INFO)
        .init();

    let home = parse_home()?;
    let conversation = std::env::var("EMO_VERIFY_CONVERSATION")
        .unwrap_or_else(|_| "verify-conversation".to_owned());
    let inbound_marker = required_env("EMO_VERIFY_INBOUND_MARKER")?;
    let inbound_id = std::env::var("EMO_VERIFY_INBOUND_MESSAGE_ID")
        .unwrap_or_else(|_| "verify-inbound-1".to_owned());
    let evidence_path = std::env::var_os("EMO_VERIFY_EVIDENCE").map(PathBuf::from);
    let negative_control =
        std::env::var("EMO_VERIFY_NEGATIVE_CONTROL").ok().as_deref() == Some("1");

    let (channel, injector) = FakeChannel::new();
    let channel = Arc::new(channel);
    let paths = EmoPaths::from_home(&home);
    // The daemon's default policy is fail-closed (`allow_send: false`). This
    // fixture is an offline synthetic daemon whose only channel is the
    // in-memory FakeChannel, so it explicitly opts its own process in; a live
    // run still goes through `emo-daemon` and its `EMO_ALLOW_SEND` gate.
    let config = ServerConfig {
        policy: Policy {
            allow_send: true,
            ..Policy::default()
        },
        ..ServerConfig::default()
    };
    let handle = start(paths, config, vec![channel.clone()]).await?;

    injector.inject_text(&conversation, &inbound_id, &inbound_marker)?;

    if negative_control {
        let path = std::env::var_os("EMO_VERIFY_LEAK_PATH")
            .map(PathBuf::from)
            .ok_or_else(|| invalid("negative control requires EMO_VERIFY_LEAK_PATH"))?;
        write_private(
            &path,
            format!("negative-control leak: {inbound_marker}\n").as_bytes(),
        )?;
    }

    wait_for_signal().await;
    handle.shutdown().await?;

    if let Some(path) = evidence_path {
        let outbound: Vec<_> = channel
            .outbound()
            .into_iter()
            .map(|record| {
                json!({
                    "channel": record.channel,
                    "conversation_id": record.conversation_id,
                    "kind": record.kind,
                    "body_hash": record.body_hash,
                    "body_size": record.body_size,
                    "reply_to": record.reply_to,
                    "message_id": record.sent_ref.message_id,
                })
            })
            .collect();
        let evidence = json!({
            "channel": channel.info().id,
            "outbound": outbound,
        });
        let mut bytes = serde_json::to_vec_pretty(&evidence)?;
        bytes.push(b'\n');
        write_private(&path, &bytes)?;
    }
    Ok(())
}
