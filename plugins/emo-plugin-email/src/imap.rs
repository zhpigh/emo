//! Verified-TLS IMAP4rev1 client (Implicit TLS + STARTTLS, LOGIN / XOAUTH2,
//! read-only `BODY.PEEK[]` polling, zero message body persistence).

use std::sync::Arc;

use base64::Engine as _;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use zeroize::Zeroizing;

use crate::config::{AuthMode, EmailConfig};
use crate::discovery::SecurityMode;
use crate::tls::{IO_TIMEOUT, build_client_config, connect_implicit_tls, connect_tcp, upgrade_tls};

const MAX_LINE_BYTES: usize = 64 * 1024;
const MAX_FETCH_BYTES: usize = 16 * 1024 * 1024;
const MAX_MESSAGES_PER_POLL: usize = 32;

#[derive(Clone)]
pub struct FetchedMessage {
    pub uid: u32,
    pub raw_rfc5322: Zeroizing<Vec<u8>>,
}

pub struct PollOutcome {
    pub uidvalidity: Option<u32>,
    pub highest_uid: u32,
    pub messages: Vec<FetchedMessage>,
}

/// Connect over verified TLS (Implicit TLS or STARTTLS), authenticate, select
/// the configured folder, fetch new messages via `UID FETCH ... BODY.PEEK[]`,
/// and cleanly `LOGOUT`.
pub async fn poll_mailbox(
    config: &EmailConfig,
    last_seen_uid: Option<u32>,
) -> Result<PollOutcome, String> {
    let tls_cfg = build_client_config(config.test_ca_pem())?;
    let endpoint = config.imap();

    let tls_stream = match endpoint.security {
        SecurityMode::ImplicitTls => connect_implicit_tls(endpoint, tls_cfg).await?,
        SecurityMode::StartTls => {
            let tcp = connect_tcp(endpoint).await?;
            let mut reader = BufReader::new(tcp);
            let greeting = read_imap_line(&mut reader).await?;
            if !greeting.starts_with(b"* OK") && !greeting.starts_with(b"* PREAUTH") {
                return Err("IMAP server greeting rejected".to_owned());
            }
            reader
                .get_mut()
                .write_all(b"A000 STARTTLS\r\n")
                .await
                .map_err(|_| "IMAP STARTTLS write failed".to_owned())?;
            reader
                .get_mut()
                .flush()
                .await
                .map_err(|_| "IMAP STARTTLS flush failed".to_owned())?;
            expect_tagged_ok(&mut reader, "A000").await?;
            let tcp = reader.into_inner();
            upgrade_tls(tcp, &endpoint.host, Arc::clone(&tls_cfg)).await?
        }
    };

    let mut conn = ImapConn {
        reader: BufReader::new(tls_stream),
        tag_seq: 1,
    };

    if endpoint.security == SecurityMode::ImplicitTls {
        let greeting = read_imap_line(&mut conn.reader).await?;
        if !greeting.starts_with(b"* OK") && !greeting.starts_with(b"* PREAUTH") {
            return Err("IMAP server greeting rejected".to_owned());
        }
    }

    // Authenticate
    match config.auth_mode() {
        AuthMode::Password => {
            let cmd = Zeroizing::new(format!(
                "LOGIN {} {}",
                imap_quote(config.address()),
                imap_quote(config.credential())
            ));
            conn.command(&cmd).await?;
        }
        AuthMode::OAuth2 => {
            let sasl_raw = Zeroizing::new(format!(
                "user={}\x01auth=Bearer {}\x01\x01",
                config.address(),
                config.credential()
            ));
            let b64 = Zeroizing::new(
                base64::engine::general_purpose::STANDARD.encode(sasl_raw.as_bytes()),
            );
            let cmd = Zeroizing::new(format!("AUTHENTICATE XOAUTH2 {}", b64.as_str()));
            conn.command(&cmd).await?;
        }
    }

    // SELECT folder (read-only EXAMINE or SELECT)
    let select_lines = conn
        .command(&format!("EXAMINE {}", imap_quote(config.folder())))
        .await?;
    let uidvalidity = parse_uidvalidity(&select_lines);
    let uidnext = parse_uidnext(&select_lines);

    let start_uid = match last_seen_uid {
        Some(prev) => prev.saturating_add(1),
        None => match config.initial_uid() {
            Some(uid) => uid,
            None => uidnext.unwrap_or(1),
        },
    };

    let search_lines = conn
        .command(&format!("UID SEARCH UID {start_uid}:*"))
        .await?;
    let mut uids = parse_search_uids(&search_lines);
    uids.retain(|&u| u >= start_uid);
    uids.sort_unstable();
    uids.dedup();
    if uids.len() > MAX_MESSAGES_PER_POLL {
        uids.truncate(MAX_MESSAGES_PER_POLL);
    }

    let mut highest_uid = last_seen_uid.unwrap_or_else(|| start_uid.saturating_sub(1));
    let mut messages = Vec::new();

    for uid in uids {
        if let Some(raw) = conn.uid_fetch_body_peek(uid).await? {
            messages.push(FetchedMessage {
                uid,
                raw_rfc5322: raw,
            });
        }
        highest_uid = highest_uid.max(uid);
    }

    let _ = conn.command("LOGOUT").await;
    Ok(PollOutcome {
        uidvalidity,
        highest_uid,
        messages,
    })
}

struct ImapConn<S> {
    reader: BufReader<S>,
    tag_seq: u32,
}

impl<S: AsyncRead + AsyncWrite + Unpin> ImapConn<S> {
    fn next_tag(&mut self) -> String {
        let tag = format!("A{:04}", self.tag_seq);
        self.tag_seq = self.tag_seq.wrapping_add(1);
        tag
    }

    async fn command(&mut self, body: &str) -> Result<Vec<Zeroizing<Vec<u8>>>, String> {
        let tag = self.next_tag();
        let line = Zeroizing::new(format!("{tag} {body}\r\n"));
        tokio::time::timeout(IO_TIMEOUT, async {
            self.reader
                .get_mut()
                .write_all(line.as_bytes())
                .await
                .map_err(|_| "IMAP write failed".to_owned())?;
            self.reader
                .get_mut()
                .flush()
                .await
                .map_err(|_| "IMAP flush failed".to_owned())
        })
        .await
        .map_err(|_| "IMAP command timed out".to_owned())??;

        expect_tagged_ok(&mut self.reader, &tag).await
    }

    async fn uid_fetch_body_peek(
        &mut self,
        uid: u32,
    ) -> Result<Option<Zeroizing<Vec<u8>>>, String> {
        let tag = self.next_tag();
        let cmd = format!("{tag} UID FETCH {uid} (UID BODY.PEEK[])\r\n");
        tokio::time::timeout(IO_TIMEOUT, async {
            self.reader
                .get_mut()
                .write_all(cmd.as_bytes())
                .await
                .map_err(|_| "IMAP fetch write failed".to_owned())?;
            self.reader
                .get_mut()
                .flush()
                .await
                .map_err(|_| "IMAP fetch flush failed".to_owned())
        })
        .await
        .map_err(|_| "IMAP fetch timed out".to_owned())??;

        let mut literal_body: Option<Zeroizing<Vec<u8>>> = None;
        let mut lines_read = 0usize;
        loop {
            lines_read += 1;
            if lines_read > 2048 {
                return Err("IMAP fetch response too long".to_owned());
            }
            let line = read_imap_line(&mut self.reader).await?;
            if let Some(size) = parse_literal_size(&line) {
                if size > MAX_FETCH_BYTES {
                    return Err("IMAP message exceeds 16 MiB fetch limit".to_owned());
                }
                let mut literal = Zeroizing::new(vec![0u8; size]);
                tokio::time::timeout(IO_TIMEOUT, self.reader.read_exact(&mut literal))
                    .await
                    .map_err(|_| "IMAP literal read timed out".to_owned())?
                    .map_err(|_| "IMAP literal read failed".to_owned())?;
                if literal_body.is_none() {
                    literal_body = Some(literal);
                }
                continue;
            }
            if let Some(status) = match_tagged_status(&line, &tag) {
                if status == "OK" {
                    return Ok(literal_body);
                }
                return Err(format!("IMAP UID FETCH rejected ({status})"));
            }
        }
    }
}

async fn read_imap_line<R: AsyncBufReadExt + Unpin>(
    reader: &mut R,
) -> Result<Zeroizing<Vec<u8>>, String> {
    let mut buf = Zeroizing::new(Vec::new());
    tokio::time::timeout(IO_TIMEOUT, async {
        loop {
            let avail = reader
                .fill_buf()
                .await
                .map_err(|_| "IMAP read failed".to_owned())?;
            if avail.is_empty() {
                return Err("IMAP connection closed unexpectedly".to_owned());
            }
            if let Some(pos) = avail.iter().position(|&b| b == b'\n') {
                let take = pos + 1;
                if buf.len() + take > MAX_LINE_BYTES {
                    return Err("IMAP line exceeds safety bound".to_owned());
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
                return Err("IMAP line exceeds safety bound".to_owned());
            }
            buf.extend_from_slice(avail);
            reader.consume(len);
        }
    })
    .await
    .map_err(|_| "IMAP read timed out".to_owned())??;
    Ok(buf)
}

async fn expect_tagged_ok<R: AsyncBufReadExt + Unpin>(
    reader: &mut R,
    tag: &str,
) -> Result<Vec<Zeroizing<Vec<u8>>>, String> {
    let mut untagged = Vec::new();
    for _ in 0..2048 {
        let line = read_imap_line(reader).await?;
        if let Some(status) = match_tagged_status(&line, tag) {
            if status == "OK" {
                return Ok(untagged);
            }
            return Err(format!("IMAP command failed ({status})"));
        }
        untagged.push(line);
    }
    Err("IMAP response exceeded line bound".to_owned())
}

fn match_tagged_status<'a>(line: &'a [u8], tag: &str) -> Option<&'a str> {
    let s = std::str::from_utf8(line).ok()?;
    let rest = s.strip_prefix(tag)?.strip_prefix(' ')?;
    let status = rest.split_whitespace().next()?;
    matches!(status, "OK" | "NO" | "BAD").then_some(status)
}

fn parse_literal_size(line: &[u8]) -> Option<usize> {
    if !line.ends_with(b"}") {
        return None;
    }
    let open = line.iter().rposition(|&b| b == b'{')?;
    let num = std::str::from_utf8(&line[open + 1..line.len() - 1]).ok()?;
    num.parse::<usize>().ok()
}

fn parse_uidvalidity(lines: &[Zeroizing<Vec<u8>>]) -> Option<u32> {
    for line in lines {
        let s = std::str::from_utf8(line).ok()?;
        let upper = s.to_ascii_uppercase();
        if let Some(idx) = upper.find("UIDVALIDITY ") {
            let rest = &s[idx + "UIDVALIDITY ".len()..];
            let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(v) = digits.parse::<u32>() {
                return Some(v);
            }
        }
    }
    None
}

fn parse_uidnext(lines: &[Zeroizing<Vec<u8>>]) -> Option<u32> {
    for line in lines {
        let s = std::str::from_utf8(line).ok()?;
        let upper = s.to_ascii_uppercase();
        if let Some(idx) = upper.find("UIDNEXT ") {
            let rest = &s[idx + "UIDNEXT ".len()..];
            let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(v) = digits.parse::<u32>() {
                return Some(v);
            }
        }
    }
    None
}

fn parse_search_uids(lines: &[Zeroizing<Vec<u8>>]) -> Vec<u32> {
    let mut uids = Vec::new();
    for line in lines {
        if let Ok(s) = std::str::from_utf8(line)
            && let Some(rest) = s
                .strip_prefix("* SEARCH")
                .or_else(|| s.strip_prefix("* search"))
        {
            for tok in rest.split_whitespace() {
                if let Ok(uid) = tok.parse::<u32>() {
                    uids.push(uid);
                }
            }
        }
    }
    uids
}

fn imap_quote(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        if ch == '\\' || ch == '"' {
            out.push('\\');
        }
        out.push(ch);
    }
    out.push('"');
    out
}
