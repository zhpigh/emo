//! Verified-TLS SMTP Submission client (Implicit TLS on 465/994 + STARTTLS on
//! 587/1025, AUTH PLAIN / AUTH XOAUTH2, zero message body persistence).

use std::sync::Arc;

use base64::Engine as _;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use zeroize::Zeroizing;

use crate::config::{AuthMode, EmailConfig};
use crate::discovery::{SecurityMode, is_valid_email_address};
use crate::tls::{IO_TIMEOUT, build_client_config, connect_implicit_tls, connect_tcp, upgrade_tls};

const MAX_LINE_BYTES: usize = 16 * 1024;

pub async fn send_message(
    config: &EmailConfig,
    recipient: &str,
    rfc5322_dot_stuffed: &[u8],
) -> Result<(), String> {
    send_message_multi(config, &[recipient.to_owned()], rfc5322_dot_stuffed).await
}

pub async fn send_message_multi(
    config: &EmailConfig,
    recipients: &[String],
    rfc5322_dot_stuffed: &[u8],
) -> Result<(), String> {
    if recipients.is_empty() || recipients.len() > 64 {
        return Err("SMTP requires 1..=64 recipients".to_owned());
    }
    for recipient in recipients {
        if !is_valid_email_address(recipient) {
            return Err("SMTP recipient address is invalid".to_owned());
        }
    }
    let tls_cfg = build_client_config(config.test_ca_pem())?;
    let endpoint = config.smtp();

    let tls_stream = match endpoint.security {
        SecurityMode::ImplicitTls => connect_implicit_tls(endpoint, tls_cfg).await?,
        SecurityMode::StartTls => {
            let tcp = connect_tcp(endpoint).await?;
            let mut reader = BufReader::new(tcp);
            expect_code(&mut reader, 220).await?;
            write_smtp_line(reader.get_mut(), b"EHLO emo.local").await?;
            expect_code(&mut reader, 250).await?;
            write_smtp_line(reader.get_mut(), b"STARTTLS").await?;
            expect_code(&mut reader, 220).await?;
            let tcp = reader.into_inner();
            upgrade_tls(tcp, &endpoint.host, Arc::clone(&tls_cfg)).await?
        }
    };

    let mut reader = BufReader::new(tls_stream);

    if endpoint.security == SecurityMode::ImplicitTls {
        expect_code(&mut reader, 220).await?;
    }

    write_smtp_line(reader.get_mut(), b"EHLO emo.local").await?;
    expect_code(&mut reader, 250).await?;

    // Authenticate
    match config.auth_mode() {
        AuthMode::Password => {
            let plain = Zeroizing::new(format!("\0{}\0{}", config.address(), config.credential()));
            let b64 =
                Zeroizing::new(base64::engine::general_purpose::STANDARD.encode(plain.as_bytes()));
            let cmd = Zeroizing::new(format!("AUTH PLAIN {}", b64.as_str()));
            write_smtp_line(reader.get_mut(), cmd.as_bytes()).await?;
            expect_code(&mut reader, 235).await?;
        }
        AuthMode::OAuth2 => {
            let sasl = Zeroizing::new(format!(
                "user={}\x01auth=Bearer {}\x01\x01",
                config.address(),
                config.credential()
            ));
            let b64 =
                Zeroizing::new(base64::engine::general_purpose::STANDARD.encode(sasl.as_bytes()));
            let cmd = Zeroizing::new(format!("AUTH XOAUTH2 {}", b64.as_str()));
            write_smtp_line(reader.get_mut(), cmd.as_bytes()).await?;
            expect_code(&mut reader, 235).await?;
        }
    }

    let mail_from = Zeroizing::new(format!("MAIL FROM:<{}>", config.address()));
    write_smtp_line(reader.get_mut(), mail_from.as_bytes()).await?;
    expect_code(&mut reader, 250).await?;

    for recipient in recipients {
        let rcpt_to = Zeroizing::new(format!("RCPT TO:<{recipient}>"));
        write_smtp_line(reader.get_mut(), rcpt_to.as_bytes()).await?;
        expect_code(&mut reader, 250).await?;
    }

    write_smtp_line(reader.get_mut(), b"DATA").await?;
    expect_code(&mut reader, 354).await?;

    tokio::time::timeout(IO_TIMEOUT, async {
        reader
            .get_mut()
            .write_all(rfc5322_dot_stuffed)
            .await
            .map_err(|_| "SMTP DATA write failed".to_owned())?;
        if !rfc5322_dot_stuffed.ends_with(b"\r\n") {
            reader
                .get_mut()
                .write_all(b"\r\n")
                .await
                .map_err(|_| "SMTP DATA CRLF write failed".to_owned())?;
        }
        reader
            .get_mut()
            .write_all(b".\r\n")
            .await
            .map_err(|_| "SMTP DATA terminator write failed".to_owned())?;
        reader
            .get_mut()
            .flush()
            .await
            .map_err(|_| "SMTP DATA flush failed".to_owned())
    })
    .await
    .map_err(|_| "SMTP DATA timed out".to_owned())??;

    expect_code(&mut reader, 250).await?;
    let _ = write_smtp_line(reader.get_mut(), b"QUIT").await;
    Ok(())
}

async fn write_smtp_line<W: AsyncWrite + Unpin>(writer: &mut W, line: &[u8]) -> Result<(), String> {
    tokio::time::timeout(IO_TIMEOUT, async {
        writer
            .write_all(line)
            .await
            .map_err(|_| "SMTP write failed".to_owned())?;
        writer
            .write_all(b"\r\n")
            .await
            .map_err(|_| "SMTP write failed".to_owned())?;
        writer
            .flush()
            .await
            .map_err(|_| "SMTP flush failed".to_owned())
    })
    .await
    .map_err(|_| "SMTP write timed out".to_owned())?
}

async fn expect_code<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
    expected: u16,
) -> Result<(), String> {
    let mut lines_read = 0usize;
    loop {
        lines_read += 1;
        if lines_read > 256 {
            return Err("SMTP response exceeded line bound".to_owned());
        }
        let line = read_smtp_line(reader).await?;
        if line.len() < 3 || !line[..3].iter().all(u8::is_ascii_digit) {
            return Err("SMTP server returned malformed status line".to_owned());
        }
        let code = std::str::from_utf8(&line[..3])
            .ok()
            .and_then(|s| s.parse::<u16>().ok())
            .ok_or_else(|| "SMTP server returned malformed status code".to_owned())?;
        let is_final = match line.get(3) {
            Some(b'-') => false,
            Some(b' ') | None => true,
            _ => return Err("SMTP server returned malformed continuation".to_owned()),
        };
        if is_final {
            if code != expected {
                return Err(format!("SMTP server rejected command (status {code})"));
            }
            return Ok(());
        }
    }
}

async fn read_smtp_line<R: AsyncBufReadExt + Unpin>(
    reader: &mut R,
) -> Result<Zeroizing<Vec<u8>>, String> {
    let mut buf = Zeroizing::new(Vec::new());
    tokio::time::timeout(IO_TIMEOUT, async {
        loop {
            let avail = reader
                .fill_buf()
                .await
                .map_err(|_| "SMTP read failed".to_owned())?;
            if avail.is_empty() {
                return Err("SMTP connection closed unexpectedly".to_owned());
            }
            if let Some(pos) = avail.iter().position(|&b| b == b'\n') {
                let take = pos + 1;
                if buf.len() + take > MAX_LINE_BYTES {
                    return Err("SMTP line exceeds safety bound".to_owned());
                }
                buf.extend_from_slice(&avail[..take]);
                reader.consume(take);
                while buf.ends_with(b"\n") || buf.ends_with(b"\r") {
                    buf.pop();
                }
                return Ok(());
            }
            let len = avail.len();
            if buf.len() + len > MAX_LINE_BYTES {
                return Err("SMTP line exceeds safety bound".to_owned());
            }
            buf.extend_from_slice(avail);
            reader.consume(len);
        }
    })
    .await
    .map_err(|_| "SMTP read timed out".to_owned())??;
    Ok(buf)
}
