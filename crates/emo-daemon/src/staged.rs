//! Staged-channel diagnostics.
//!
//! The plugin architecture loads channels only through installed runtime
//! plugins. The adapters the frozen base loaded from the environment are
//! staged: their configuration can still be present while no plugin provides
//! the channel. The daemon warns about that gap instead of staying silent.

use emo_plugin_host::{STAGED_CHANNEL_ADAPTERS, unbacked_staged_adapters};

/// Warn about every staged adapter that is configured in the environment but
/// that no enabled plugin provides.
///
/// `enabled_channel_ids` are the channel ids the daemon actually discovered.
pub fn warn_unbacked_staged_adapters(enabled_channel_ids: &[String]) {
    for adapter in unbacked_staged_adapters(STAGED_CHANNEL_ADAPTERS, enabled_channel_ids, |name| {
        std::env::var_os(name).is_some()
    }) {
        tracing::warn!(
            channel = adapter.id,
            adapter = adapter.display_name,
            "staged adapter configuration detected; no runtime plugin wrapper is loaded"
        );
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    use tracing_subscriber::fmt::MakeWriter;

    use super::*;

    #[derive(Clone, Default)]
    struct Capture(Arc<Mutex<Vec<u8>>>);

    impl Write for Capture {
        fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buffer);
            Ok(buffer.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> MakeWriter<'a> for Capture {
        type Writer = Capture;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    fn capture_warnings(enabled_channel_ids: &[String]) -> String {
        let capture = Capture::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(capture.clone())
            .with_max_level(tracing::Level::WARN)
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            warn_unbacked_staged_adapters(enabled_channel_ids);
        });
        let bytes = capture.0.lock().unwrap().clone();
        String::from_utf8(bytes).unwrap()
    }

    /// The environment is process-wide, so the staged-adapter tests take turns.
    static ENVIRONMENT: Mutex<()> = Mutex::new(());

    fn capture_with_telegram_token(enabled_channel_ids: &[String]) -> String {
        let _guard = ENVIRONMENT.lock().unwrap();
        unsafe { std::env::set_var("EMO_TELEGRAM_BOT_TOKEN", "synthetic-token") };
        let output = capture_warnings(enabled_channel_ids);
        unsafe { std::env::remove_var("EMO_TELEGRAM_BOT_TOKEN") };
        output
    }

    #[test]
    fn a_configured_staged_adapter_without_an_enabled_plugin_warns() {
        let output = capture_with_telegram_token(&["feishu".to_owned()]);

        assert!(
            output.contains("staged adapter configuration detected"),
            "expected a staged adapter warning, got: {output}"
        );
        assert!(
            output.contains("telegram"),
            "expected the telegram adapter to be named, got: {output}"
        );
    }

    #[test]
    fn an_enabled_plugin_silences_the_staged_adapter_warning() {
        let output = capture_with_telegram_token(&["telegram".to_owned()]);

        assert!(
            !output.contains("telegram"),
            "an enabled plugin must silence the staged adapter warning, got: {output}"
        );
    }

    #[test]
    fn the_staged_adapter_table_covers_every_staged_channel_once() {
        let mut ids: Vec<&str> = STAGED_CHANNEL_ADAPTERS
            .iter()
            .map(|adapter| adapter.id)
            .collect();
        ids.sort_unstable();
        let count = ids.len();
        ids.dedup();
        assert_eq!(ids.len(), count, "staged adapter ids must be unique");
        // Every environment-configured adapter except the two that ship a
        // runtime plugin wrapper must appear in the table, so the diagnostic
        // cannot silently skip an adapter.
        assert_eq!(
            ids,
            [
                "dingtalk",
                "discord",
                "email",
                "googlechat",
                "line",
                "mastodon",
                "matrix",
                "messenger",
                "qq",
                "slack",
                "teams",
                "telegram",
                "viber",
                "wechat",
                "weibo",
                "whatsapp",
                "x",
            ],
            "the staged adapter table must cover every staged channel"
        );
        assert!(
            STAGED_CHANNEL_ADAPTERS
                .iter()
                .all(|adapter| !adapter.variables.is_empty()),
            "every staged adapter must name the variables that configure it"
        );
    }
}
