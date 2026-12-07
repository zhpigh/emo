//! Metadata-only live AX probe. It never prints AX text, contact names, group
//! names, message bodies, drafts, filenames, or credentials.

use std::path::PathBuf;
use std::process::ExitCode;

use emo_channel_wechat_desktop::config::{DEFAULT_APP_PATH, DEFAULT_SUPPORTED_VERSION_PREFIX};

fn main() -> ExitCode {
    let mut app_path = PathBuf::from(DEFAULT_APP_PATH);
    let mut version_prefix = DEFAULT_SUPPORTED_VERSION_PREFIX.to_owned();
    let mut args = std::env::args().skip(1);
    while let Some(argument) = args.next() {
        match argument.as_str() {
            "--app" => {
                let Some(value) = args.next() else {
                    eprintln!("--app requires a path");
                    return ExitCode::FAILURE;
                };
                app_path = PathBuf::from(value);
            }
            "--version-prefix" => {
                let Some(value) = args.next() else {
                    eprintln!("--version-prefix requires a value");
                    return ExitCode::FAILURE;
                };
                version_prefix = value;
            }
            other => {
                eprintln!("unknown argument: {other}");
                return ExitCode::FAILURE;
            }
        }
    }
    if !emo_channel_wechat_desktop::readiness::valid_supported_version_prefix(&version_prefix) {
        eprintln!(
            "--version-prefix must be a non-empty literal using only ASCII letters, digits, '.', '-', '_', or '+'"
        );
        return ExitCode::FAILURE;
    }
    version_prefix = version_prefix.trim().to_owned();

    #[cfg(target_os = "macos")]
    {
        use std::time::Duration;

        use emo_channel_wechat_desktop::config::WeChatDesktopConfig;
        use emo_channel_wechat_desktop::macos::probe;
        let config = match WeChatDesktopConfig::new(
            app_path,
            version_prefix,
            Vec::new(),
            Duration::from_millis(750),
        ) {
            Ok(config) => config,
            Err(error) => {
                eprintln!("invalid WeChat desktop configuration: {error}");
                return ExitCode::FAILURE;
            }
        };
        let report = probe(&config);
        let ready = report.readiness.send_structure_ready;
        println!("{}", serde_json::to_string_pretty(&report).unwrap());
        if ready {
            ExitCode::SUCCESS
        } else {
            // A blocked/degraded probe is useful output, not success.
            ExitCode::from(2)
        }
    }

    #[cfg(not(target_os = "macos"))]
    {
        let _ = (app_path, version_prefix);
        println!(
            "{}",
            serde_json::json!({
                "state": "error",
                "reason": "unsupported_host",
                "blocked": true
            })
        );
        ExitCode::from(2)
    }
}
