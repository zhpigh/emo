//! `emo` command-line client library.
//!
//! The binary is a thin wrapper; send preparation and the onboarding planner
//! live here so tests can exercise validation without spawning a subprocess.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, anyhow, bail};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use emo_core::OutboundMessage;

pub mod plugin;
pub mod setup;
pub mod wechat;
pub mod whatsapp;

/// Prepare a send request before the CLI starts or contacts the daemon.
///
/// Text-only channels reject file sends before `EMO_SEND_ROOT` lookup or any
/// local file access. This keeps an unsupported attachment request from
/// starting a daemon or reaching IPC.
pub fn prepare_send_body(
    channel: &str,
    conversation_id: &str,
    text: Option<&str>,
    file: Option<&Path>,
) -> anyhow::Result<(String, Option<String>)> {
    match (text, file) {
        (Some(text), None) => Ok((BASE64.encode(text.as_bytes()), None)),
        (None, Some(path)) => {
            let text_only_channel = match channel {
                "googlechat" => Some("Google Chat"),
                "whatsapp" => Some("WhatsApp Cloud"),
                "viber" => Some("Viber"),
                "wechat-kf" => Some("WeChat Customer Service"),
                _ => None,
            };
            if let Some(display_name) = text_only_channel {
                bail!("{display_name} supports text sends only; file_path is unsupported");
            }
            let root = std::env::var_os("EMO_SEND_ROOT")
                .map(PathBuf::from)
                .ok_or_else(|| {
                    anyhow!("--file is disabled: set EMO_SEND_ROOT to an allowed directory")
                })?;
            let file_name = path
                .file_name()
                .and_then(|value| value.to_str())
                .ok_or_else(|| anyhow!("file path has no valid file name"))?
                .to_owned();
            let outbound =
                OutboundMessage::file_with_root(channel, conversation_id, path, Some(&root))
                    .context("cannot prepare file send")?;
            Ok((BASE64.encode(outbound.body.as_bytes()), Some(file_name)))
        }
        _ => bail!("provide exactly one of --text or --file"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whatsapp_file_send_is_rejected_before_file_or_root_access() {
        let directory = tempfile::tempdir().unwrap();
        let missing = directory.path().join("missing.txt");
        let error = prepare_send_body(
            "whatsapp",
            "phone:8613812345678",
            None,
            Some(missing.as_path()),
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "WhatsApp Cloud supports text sends only; file_path is unsupported"
        );
        assert!(!missing.exists());
    }

    #[test]
    fn text_send_preparation_remains_channel_agnostic() {
        let (body, file_name) =
            prepare_send_body("whatsapp", "phone:8613812345678", Some("synthetic"), None).unwrap();
        assert_eq!(BASE64.decode(body).unwrap(), b"synthetic");
        assert_eq!(file_name, None);
    }

    #[test]
    fn wechat_customer_service_file_send_is_rejected_before_file_or_root_access() {
        let directory = tempfile::tempdir().unwrap();
        let missing = directory.path().join("missing.txt");
        let error = prepare_send_body(
            "wechat-kf",
            "opaque_0000000000000000000000000000000000000000000000000000000000000000",
            None,
            Some(missing.as_path()),
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "WeChat Customer Service supports text sends only; file_path is unsupported"
        );
        assert!(!missing.exists());
    }
}
