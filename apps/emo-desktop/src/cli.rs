//! CLI argument parser for `emo-desktop` (zero external parser crates).

use crate::overlay::{
    DEFAULT_FLASH_COUNT, DEFAULT_FLASH_DURATION_MS, FlashRequest, MAX_FLASH_COUNT,
    MAX_FLASH_DURATION_MS, MIN_FLASH_COUNT, MIN_FLASH_DURATION_MS, ScreenRect,
    parse_flash_rect_arg,
};
use crate::security::parse_loopback_origin;

pub const DEFAULT_TITLE: &str = "Emo";
pub const DEFAULT_WIDTH: u32 = 1180;
pub const DEFAULT_HEIGHT: u32 = 780;
pub const MIN_INNER_WIDTH: u32 = 860;
pub const MIN_INNER_HEIGHT: u32 = 560;

const MIN_ALLOWED_WIDTH: u32 = 320;
const MIN_ALLOWED_HEIGHT: u32 = 240;
const MAX_ALLOWED_DIM: u32 = 16_384;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchOptions {
    pub url: Option<String>,
    pub title: String,
    pub width: u32,
    pub height: u32,
    pub smoke_exit_ms: Option<u64>,
}

impl Default for LaunchOptions {
    fn default() -> Self {
        Self {
            url: None,
            title: DEFAULT_TITLE.to_string(),
            width: DEFAULT_WIDTH,
            height: DEFAULT_HEIGHT,
            smoke_exit_ms: None,
        }
    }
}

impl LaunchOptions {
    pub fn effective_min_size(&self) -> (u32, u32) {
        (
            MIN_INNER_WIDTH.min(self.width),
            MIN_INNER_HEIGHT.min(self.height),
        )
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum CliAction {
    Run(LaunchOptions),
    FlashOverlay(FlashRequest),
    PrintVersion,
    PrintHelp,
}

pub fn usage_text() -> &'static str {
    concat!(
        "emo-desktop ",
        env!("CARGO_PKG_VERSION"),
        "\n",
        "Ultra-lightweight standalone native window for emo (pure Rust tao + wry).\n\n",
        "USAGE:\n",
        "    emo-desktop [OPTIONS]\n",
        "    emo-desktop --flash-rect X,Y,W,H [--flash-label TEXT] [--flashes N] [--flash-ms MS]\n\n",
        "OPTIONS:\n",
        "    --url <URL>              Connect to an existing loopback emo ui URL (http://127.0.0.1:<port>/...)\n",
        "    --title <NAME>           Window title [default: Emo]\n",
        "    --width <PX>             Initial inner width in logical pixels [default: 1180]\n",
        "    --height <PX>            Initial inner height in logical pixels [default: 780]\n",
        "    --smoke-exit-ms <MS>     Auto-close after MS milliseconds (for automated smoke tests)\n",
        "    --flash-rect <X,Y,W,H>   Show a click-through emerald highlight overlay at screen rect and exit\n",
        "    --flash-label <TEXT>     Optional compact corner label for --flash-rect\n",
        "    --flashes <N>            Number of flash pulses (1..=10) [default: 3]\n",
        "    --flash-ms <MS>          Total flash duration in milliseconds (150..=10000) [default: 1800]\n",
        "    -V, --version            Print version and exit\n",
        "    -h, --help               Print this help and exit\n",
    )
}

pub fn parse_args<I, S>(args: I) -> Result<CliAction, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut iter = args.into_iter().map(|s| s.as_ref().to_string());
    // Skip argv[0].
    let _program = iter.next();

    let mut opts = LaunchOptions::default();
    let mut flash_rect: Option<ScreenRect> = None;
    let mut flash_label: Option<String> = None;
    let mut flashes: Option<u8> = None;
    let mut flash_ms: Option<u64> = None;

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-V" | "--version" => return Ok(CliAction::PrintVersion),
            "-h" | "--help" => return Ok(CliAction::PrintHelp),
            "--url" => {
                let val = next_value(&mut iter, "--url")?;
                parse_loopback_origin(&val).map_err(|e| format!("invalid --url value: {e}"))?;
                opts.url = Some(val);
            }
            "--title" => {
                let val = next_value(&mut iter, "--title")?;
                if val.trim().is_empty() {
                    return Err("--title must not be empty".to_string());
                }
                opts.title = val;
            }
            "--width" => {
                let val = next_value(&mut iter, "--width")?;
                opts.width = parse_dimension(&val, "--width", MIN_ALLOWED_WIDTH)?;
            }
            "--height" => {
                let val = next_value(&mut iter, "--height")?;
                opts.height = parse_dimension(&val, "--height", MIN_ALLOWED_HEIGHT)?;
            }
            "--smoke-exit-ms" => {
                let val = next_value(&mut iter, "--smoke-exit-ms")?;
                opts.smoke_exit_ms = Some(parse_smoke_ms(&val)?);
            }
            "--flash-rect" => {
                let val = next_value(&mut iter, "--flash-rect")?;
                flash_rect = Some(parse_flash_rect_arg(&val)?);
            }
            "--flash-label" => {
                let val = next_value(&mut iter, "--flash-label")?;
                flash_label = Some(val);
            }
            "--flashes" => {
                let val = next_value(&mut iter, "--flashes")?;
                flashes = Some(parse_flashes(&val)?);
            }
            "--flash-ms" => {
                let val = next_value(&mut iter, "--flash-ms")?;
                flash_ms = Some(parse_flash_ms(&val)?);
            }
            other => {
                if let Some(val) = other.strip_prefix("--url=") {
                    parse_loopback_origin(val).map_err(|e| format!("invalid --url value: {e}"))?;
                    opts.url = Some(val.to_string());
                } else if let Some(val) = other.strip_prefix("--title=") {
                    if val.trim().is_empty() {
                        return Err("--title must not be empty".to_string());
                    }
                    opts.title = val.to_string();
                } else if let Some(val) = other.strip_prefix("--width=") {
                    opts.width = parse_dimension(val, "--width", MIN_ALLOWED_WIDTH)?;
                } else if let Some(val) = other.strip_prefix("--height=") {
                    opts.height = parse_dimension(val, "--height", MIN_ALLOWED_HEIGHT)?;
                } else if let Some(val) = other.strip_prefix("--smoke-exit-ms=") {
                    opts.smoke_exit_ms = Some(parse_smoke_ms(val)?);
                } else if let Some(val) = other.strip_prefix("--flash-rect=") {
                    flash_rect = Some(parse_flash_rect_arg(val)?);
                } else if let Some(val) = other.strip_prefix("--flash-label=") {
                    flash_label = Some(val.to_string());
                } else if let Some(val) = other.strip_prefix("--flashes=") {
                    flashes = Some(parse_flashes(val)?);
                } else if let Some(val) = other.strip_prefix("--flash-ms=") {
                    flash_ms = Some(parse_flash_ms(val)?);
                } else {
                    return Err(format!(
                        "unrecognized argument `{other}` (use --help for usage)"
                    ));
                }
            }
        }
    }

    if let Some(rect) = flash_rect {
        let req = FlashRequest::new(
            rect,
            flash_label.as_deref(),
            flashes.unwrap_or(DEFAULT_FLASH_COUNT),
            flash_ms.unwrap_or(DEFAULT_FLASH_DURATION_MS),
        )?;
        return Ok(CliAction::FlashOverlay(req));
    }

    if flash_label.is_some() || flashes.is_some() || flash_ms.is_some() {
        return Err(
            "`--flash-label`, `--flashes`, and `--flash-ms` require `--flash-rect X,Y,W,H`"
                .to_string(),
        );
    }

    Ok(CliAction::Run(opts))
}

fn next_value(iter: &mut impl Iterator<Item = String>, flag: &str) -> Result<String, String> {
    iter.next()
        .ok_or_else(|| format!("missing value for `{flag}`"))
}

fn parse_dimension(raw: &str, flag: &str, min: u32) -> Result<u32, String> {
    let val: u32 = raw
        .parse()
        .map_err(|_| format!("invalid integer for `{flag}`: `{raw}`"))?;
    if val < min || val > MAX_ALLOWED_DIM {
        return Err(format!(
            "`{flag}` must be between {min} and {MAX_ALLOWED_DIM}, got {val}"
        ));
    }
    Ok(val)
}

fn parse_smoke_ms(raw: &str) -> Result<u64, String> {
    let val: u64 = raw
        .parse()
        .map_err(|_| format!("invalid integer for `--smoke-exit-ms`: `{raw}`"))?;
    if val == 0 {
        return Err("`--smoke-exit-ms` must be greater than 0".to_string());
    }
    Ok(val)
}

fn parse_flashes(raw: &str) -> Result<u8, String> {
    let val: u8 = raw
        .parse()
        .map_err(|_| format!("invalid integer for `--flashes`: `{raw}`"))?;
    if !(MIN_FLASH_COUNT..=MAX_FLASH_COUNT).contains(&val) {
        return Err(format!(
            "`--flashes` must be between {MIN_FLASH_COUNT} and {MAX_FLASH_COUNT}, got {val}"
        ));
    }
    Ok(val)
}

fn parse_flash_ms(raw: &str) -> Result<u64, String> {
    let val: u64 = raw
        .parse()
        .map_err(|_| format!("invalid integer for `--flash-ms`: `{raw}`"))?;
    if !(MIN_FLASH_DURATION_MS..=MAX_FLASH_DURATION_MS).contains(&val) {
        return Err(format!(
            "`--flash-ms` must be between {MIN_FLASH_DURATION_MS} and {MAX_FLASH_DURATION_MS}, got {val}"
        ));
    }
    Ok(val)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_spec() {
        let action = parse_args(["emo-desktop"]).expect("defaults parse");
        assert_eq!(
            action,
            CliAction::Run(LaunchOptions {
                url: None,
                title: "Emo".to_string(),
                width: 1180,
                height: 780,
                smoke_exit_ms: None,
            })
        );
    }

    #[test]
    fn parses_version_and_help_flags() {
        assert_eq!(
            parse_args(["emo-desktop", "--version"]).unwrap(),
            CliAction::PrintVersion
        );
        assert_eq!(
            parse_args(["emo-desktop", "-V"]).unwrap(),
            CliAction::PrintVersion
        );
        assert_eq!(
            parse_args(["emo-desktop", "--help"]).unwrap(),
            CliAction::PrintHelp
        );
        assert_eq!(
            parse_args(["emo-desktop", "-h"]).unwrap(),
            CliAction::PrintHelp
        );
    }

    #[test]
    fn parses_all_launch_flags_both_forms() {
        let action = parse_args([
            "emo-desktop",
            "--url",
            "http://127.0.0.1:43210/?token=abc123",
            "--title=Emo Lab",
            "--width",
            "1280",
            "--height=820",
            "--smoke-exit-ms",
            "750",
        ])
        .expect("parse all");

        assert_eq!(
            action,
            CliAction::Run(LaunchOptions {
                url: Some("http://127.0.0.1:43210/?token=abc123".to_string()),
                title: "Emo Lab".to_string(),
                width: 1280,
                height: 820,
                smoke_exit_ms: Some(750),
            })
        );
    }

    #[test]
    fn rejects_external_url_and_invalid_values() {
        assert!(parse_args(["emo-desktop", "--url", "https://example.com"]).is_err());
        assert!(parse_args(["emo-desktop", "--url", "http://0.0.0.0:8080/"]).is_err());
        assert!(parse_args(["emo-desktop", "--width", "100"]).is_err());
        assert!(parse_args(["emo-desktop", "--height", "not-a-num"]).is_err());
        assert!(parse_args(["emo-desktop", "--smoke-exit-ms", "0"]).is_err());
        assert!(parse_args(["emo-desktop", "--title", "   "]).is_err());
        assert!(parse_args(["emo-desktop", "--unknown"]).is_err());
        assert!(parse_args(["emo-desktop", "--url"]).is_err());
        assert!(parse_args(["emo-desktop", "--flashes", "2"]).is_err());
        assert!(parse_args(["emo-desktop", "--flash-rect", "10,10,0,50"]).is_err());
        assert!(
            parse_args([
                "emo-desktop",
                "--flash-rect",
                "10,10,50,50",
                "--flashes",
                "0"
            ])
            .is_err()
        );
        assert!(
            parse_args([
                "emo-desktop",
                "--flash-rect",
                "10,10,50,50",
                "--flash-ms",
                "50"
            ])
            .is_err()
        );
    }

    #[test]
    fn parses_flash_rect_cli_mode_with_defaults_and_overrides() {
        let minimal = parse_args(["emo-desktop", "--flash-rect", "120,120,360,72"])
            .expect("parse minimal flash-rect");
        assert_eq!(
            minimal,
            CliAction::FlashOverlay(FlashRequest {
                rect: ScreenRect {
                    x: 120.0,
                    y: 120.0,
                    width: 360.0,
                    height: 72.0,
                },
                label: None,
                flashes: DEFAULT_FLASH_COUNT,
                duration_ms: DEFAULT_FLASH_DURATION_MS,
            })
        );

        let full = parse_args([
            "emo-desktop",
            "--flash-rect=100,200,320,64",
            "--flash-label",
            "WeChat · 已接管",
            "--flashes=2",
            "--flash-ms",
            "400",
        ])
        .expect("parse full flash-rect");
        assert_eq!(
            full,
            CliAction::FlashOverlay(FlashRequest {
                rect: ScreenRect {
                    x: 100.0,
                    y: 200.0,
                    width: 320.0,
                    height: 64.0,
                },
                label: Some("WeChat · 已接管".to_string()),
                flashes: 2,
                duration_ms: 400,
            })
        );
    }
}
