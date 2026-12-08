//! `emo wechat login|logout`: owner-side driver for the daemon's official
//! WeChat iLink QR login.
//!
//! The CLI is a stateless IPC client. It only ever sees the QR content, an
//! opaque login id and a redacted status view; the bot token is installed in
//! daemon memory and never reaches this process. The phone PIN is read from
//! the controlling terminal (never argv or the environment) and is held in a
//! zeroizing buffer until it is sent over the local socket.

use std::io::{BufRead, Write};
use std::time::{Duration, Instant};

use emo_core::{EmoError, LoginState, LoginStatusView, SecretString};
use emo_daemon::{Command as DaemonCommand, IpcClient, ResponseBody};
use qrcodegen::{QrCode, QrCodeEcc};
use zeroize::Zeroizing;

/// Light border around the symbol, in modules.
const QUIET_ZONE: i32 = 2;
/// Upper bound on status steps; the daemon also ends a login after its window.
const MAX_STATUS_STEPS: usize = 600;
/// A status step that returns early (for example a transient gateway error
/// read as `wait`) is padded to this interval so the loop never spins.
const MIN_STEP_INTERVAL: Duration = Duration::from_secs(1);

/// Render `text` as a terminal QR code using half-block characters, two
/// module rows per line. With `ansi`, each line is drawn black-on-white so the
/// symbol scans on both light and dark terminal themes.
pub fn render_qr(text: &str, ansi: bool) -> Option<String> {
    let qr = QrCode::encode_text(text, QrCodeEcc::Low).ok()?;
    let size = qr.size();
    // Out-of-range coordinates read as light, which draws the quiet zone.
    let dark = |x: i32, y: i32| qr.get_module(x, y);
    let mut out = String::new();
    let mut y = -QUIET_ZONE;
    while y < size + QUIET_ZONE {
        if ansi {
            out.push_str("\x1b[30;47m");
        }
        for x in -QUIET_ZONE..size + QUIET_ZONE {
            out.push(match (dark(x, y), dark(x, y + 1)) {
                (true, true) => '\u{2588}',
                (true, false) => '\u{2580}',
                (false, true) => '\u{2584}',
                (false, false) => ' ',
            });
        }
        if ansi {
            out.push_str("\x1b[0m");
        }
        out.push('\n');
        y += 2;
    }
    Some(out)
}

/// Server-provided text is untrusted: refuse anything that could carry a
/// terminal escape sequence before printing it.
fn printable(text: &str) -> bool {
    !text.is_empty() && !text.chars().any(char::is_control)
}

/// Source of the phone verification number.
pub trait VerifyCodePrompt {
    /// Show `message` and read one code. `Ok(None)` means the owner gave none.
    fn read_code(&mut self, message: &str) -> std::io::Result<Option<Zeroizing<String>>>;
}

/// Reads the code from the controlling terminal, never from argv or env.
pub struct TtyPrompt;

impl VerifyCodePrompt for TtyPrompt {
    fn read_code(&mut self, message: &str) -> std::io::Result<Option<Zeroizing<String>>> {
        let tty = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/tty")?;
        let mut writer = &tty;
        write!(writer, "{message}\nNumber shown on the phone: ")?;
        writer.flush()?;
        let mut line = Zeroizing::new(String::new());
        std::io::BufReader::new(&tty).read_line(&mut line)?;
        let code = line.trim();
        if code.is_empty() {
            return Ok(None);
        }
        Ok(Some(Zeroizing::new(code.to_owned())))
    }
}

/// Drive one login to a terminal state. Progress and the QR go to `progress`
/// (stderr in the binary); the returned view is credential-free.
pub async fn login(
    client: &IpcClient,
    prompt: &mut dyn VerifyCodePrompt,
    progress: &mut dyn Write,
    show_qr: bool,
) -> Result<LoginStatusView, EmoError> {
    let ResponseBody::LoginStarted { start } =
        client.request(DaemonCommand::WechatLoginStart).await?
    else {
        return Err(EmoError::Ipc(
            "unexpected WeChat login start response".into(),
        ));
    };
    if !printable(&start.qr_url) {
        return Err(EmoError::Channel(
            "WeChat iLink returned unprintable QR content".into(),
        ));
    }
    if show_qr && let Some(qr) = render_qr(&start.qr_url, true) {
        let _ = write!(progress, "{qr}");
    }
    let _ = writeln!(
        progress,
        "Scan with WeChat on the phone, or open: {}",
        start.qr_url
    );
    let mut code: Option<Zeroizing<String>> = None;
    let mut last: Option<&'static str> = None;
    for _ in 0..MAX_STATUS_STEPS {
        let step_started = Instant::now();
        let verify_code = code.take().map(|value| SecretString::from(value.as_str()));
        let ResponseBody::LoginStatus { status } = client
            .request(DaemonCommand::WechatLoginStatus {
                login_id: start.login_id.clone(),
                verify_code,
            })
            .await?
        else {
            return Err(EmoError::Ipc(
                "unexpected WeChat login status response".into(),
            ));
        };
        let state = status.state.code();
        if status.state.is_terminal() {
            let _ = writeln!(progress, "{}", status.message);
            return Ok(status);
        }
        if status.state == LoginState::NeedsVerifyCode {
            match prompt.read_code(&status.message) {
                Ok(Some(value)) => code = Some(value),
                _ => {
                    return Err(EmoError::InvalidInput(
                        "a verify code is required to finish the WeChat login".into(),
                    ));
                }
            }
        } else {
            if last != Some(state) {
                let _ = writeln!(progress, "{}", status.message);
            }
            let elapsed = step_started.elapsed();
            if elapsed < MIN_STEP_INTERVAL {
                tokio::time::sleep(MIN_STEP_INTERVAL - elapsed).await;
            }
        }
        last = Some(state);
    }
    Err(EmoError::Channel(
        "WeChat login did not finish; start a new login".into(),
    ))
}

/// Revoke and zeroize the daemon's in-memory WeChat iLink session.
pub async fn logout(client: &IpcClient) -> Result<(), EmoError> {
    match client.request(DaemonCommand::WechatLogout).await? {
        ResponseBody::LoggedOut => Ok(()),
        _ => Err(EmoError::Ipc("unexpected WeChat logout response".into())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qr_renders_square_half_block_symbol_with_quiet_zone() {
        let text = "https://liteapp.weixin.qq.com/q/fixture";
        let plain = render_qr(text, false).unwrap();
        let size = QrCode::encode_text(text, QrCodeEcc::Low).unwrap().size();
        let width = (size + 2 * QUIET_ZONE) as usize;
        let lines: Vec<&str> = plain.lines().collect();
        assert_eq!(lines.len(), width.div_ceil(2));
        assert!(lines.iter().all(|line| line.chars().count() == width));
        // The first line is the quiet zone only.
        assert!(lines[0].chars().all(|ch| ch == ' '));
        assert!(plain.contains('\u{2588}') || plain.contains('\u{2580}'));
        // A terminal of ~80 columns fits a typical login URL.
        assert!(width <= 60, "QR is {width} columns wide");

        let ansi = render_qr(text, true).unwrap();
        assert!(
            ansi.lines()
                .all(|line| line.starts_with("\x1b[30;47m") && line.ends_with("\x1b[0m"))
        );
    }

    #[test]
    fn untrusted_qr_text_with_control_characters_is_not_printed() {
        assert!(printable("https://liteapp.weixin.qq.com/q/fixture"));
        assert!(!printable(""));
        assert!(!printable("https://x\x1b]52;c;evil\x07"));
        assert!(!printable("line\nbreak"));
    }
}

/// `emo wechat` subcommands (official iLink channel `wechat`, not WeCom).
#[derive(Debug, clap::Subcommand)]
pub enum WechatCommand {
    /// Scan an official QR code with WeChat; the daemon keeps the bot token in memory only.
    Login {
        /// Print only the URL fallback instead of drawing the QR code.
        #[arg(long)]
        no_qr: bool,
    },
    /// Revoke and zeroize the daemon's in-memory WeChat iLink session.
    Logout,
}

/// Run one `emo wechat` subcommand against the resident daemon.
pub async fn run(
    client: &IpcClient,
    command: WechatCommand,
    json: bool,
) -> Result<std::process::ExitCode, EmoError> {
    use std::io::IsTerminal;
    match command {
        WechatCommand::Login { no_qr } => {
            let mut stderr = std::io::stderr();
            let show_qr = !no_qr && stderr.is_terminal();
            let status = login(client, &mut TtyPrompt, &mut stderr, show_qr).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&status)?);
            }
            Ok(if status.state == LoginState::Connected {
                std::process::ExitCode::SUCCESS
            } else {
                std::process::ExitCode::FAILURE
            })
        }
        WechatCommand::Logout => {
            logout(client).await?;
            if json {
                println!(
                    "{}",
                    serde_json::json!({ "channel": "wechat", "logged_out": true })
                );
            } else {
                eprintln!("WeChat iLink session revoked and zeroized");
            }
            Ok(std::process::ExitCode::SUCCESS)
        }
    }
}
