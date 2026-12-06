//! Plugin-backed channel diagnostics.
//!
//! Feishu and WeCom are loaded only through installed, enabled runtime
//! plugins. Their legacy environment configuration can still be present while
//! no plugin provides the channel. The daemon warns about that gap instead of
//! staying silent. Every other base adapter keeps its host-native load path,
//! so its configuration is never ignored.

use emo_plugin_host::{PLUGIN_BACKED_CHANNEL_ADAPTERS, unbacked_plugin_adapters};

/// Warn about every plugin-backed adapter that is configured in the environment
/// but that no enabled plugin provides.
///
/// `enabled_channel_ids` are the channel ids the daemon actually discovered.
pub fn warn_unbacked_plugin_adapters(enabled_channel_ids: &[String]) {
    for adapter in unbacked_plugin_adapters(
        PLUGIN_BACKED_CHANNEL_ADAPTERS,
        enabled_channel_ids,
        |name| std::env::var_os(name).is_some(),
    ) {
        tracing::warn!(
            channel = adapter.id,
            adapter = adapter.display_name,
            "plugin-backed channel configuration detected; no enabled runtime plugin provides it"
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
            warn_unbacked_plugin_adapters(enabled_channel_ids);
        });
        let bytes = capture.0.lock().unwrap().clone();
        String::from_utf8(bytes).unwrap()
    }

    /// The environment is process-wide, so the plugin-backed adapter tests take turns.
    static ENVIRONMENT: Mutex<()> = Mutex::new(());

    fn capture_with_feishu_configuration(enabled_channel_ids: &[String]) -> String {
        let _guard = ENVIRONMENT.lock().unwrap();
        unsafe { std::env::set_var("EMO_FEISHU_APP_ID", "synthetic-app-id") };
        let output = capture_warnings(enabled_channel_ids);
        unsafe { std::env::remove_var("EMO_FEISHU_APP_ID") };
        output
    }

    #[test]
    fn a_configured_plugin_backed_adapter_without_an_enabled_plugin_warns() {
        let output = capture_with_feishu_configuration(&["wecom".to_owned()]);

        assert!(
            output.contains("plugin-backed channel configuration detected"),
            "expected a plugin-backed adapter warning, got: {output}"
        );
        assert!(
            output.contains("feishu"),
            "expected the feishu adapter to be named, got: {output}"
        );
    }

    #[test]
    fn an_enabled_plugin_silences_the_plugin_backed_adapter_warning() {
        let output = capture_with_feishu_configuration(&["feishu".to_owned()]);

        assert!(
            !output.contains("feishu"),
            "an enabled plugin must silence the warning, got: {output}"
        );
    }

    #[test]
    fn the_plugin_backed_adapter_table_covers_every_plugin_backed_channel_once() {
        let mut ids: Vec<&str> = PLUGIN_BACKED_CHANNEL_ADAPTERS
            .iter()
            .map(|adapter| adapter.id)
            .collect();
        ids.sort_unstable();
        let count = ids.len();
        ids.dedup();
        assert_eq!(ids.len(), count, "plugin-backed adapter ids must be unique");
        // Every environment-configured adapter whose only load path is a
        // runtime plugin must appear in the table, so the diagnostic cannot
        // silently skip an adapter.
        assert_eq!(
            ids,
            ["feishu", "wecom"],
            "the plugin-backed adapter table must cover every plugin-backed channel"
        );
        assert!(
            PLUGIN_BACKED_CHANNEL_ADAPTERS
                .iter()
                .all(|adapter| !adapter.variables.is_empty()),
            "every plugin-backed adapter must name the variables that configure it"
        );
    }
}
