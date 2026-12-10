//! Verified-TLS IMAP4rev1 client (Implicit TLS + STARTTLS, LOGIN / XOAUTH2,
//! IMAP IDLE real-time push with polling fallback, read-only `BODY.PEEK[]`
//! fetching, folder listing, `\Seen` flag update, and archive support — zero
//! message body persistence).

use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio_rustls::client::TlsStream;
use zeroize::Zeroizing;

use crate::config::{AuthMode, EmailConfig};
use crate::discovery::SecurityMode;
use crate::tls::{IO_TIMEOUT, build_client_config, connect_implicit_tls, connect_tcp, upgrade_tls};

const MAX_LINE_BYTES: usize = 64 * 1024;
const MAX_FETCH_BYTES: usize = 16 * 1024 * 1024;
const MAX_MESSAGES_PER_POLL: usize = 32;
const MAX_IDLE_WINDOW: Duration = Duration::from_secs(24 * 60);

#[derive(Clone)]
pub struct FetchedMessage {
    pub uid: u32,
    pub is_seen: bool,
    pub raw_rfc5322: Zeroizing<Vec<u8>>,
}

pub struct PollOutcome {
    pub uidvalidity: Option<u32>,
    pub highest_uid: u32,
    pub messages: Vec<FetchedMessage>,
    pub supports_idle: bool,
}

async fn connect_and_auth(config: &EmailConfig) -> Result<ImapConn<TlsStream<TcpStream>>, String> {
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
    Ok(conn)
}

/// Connect over verified TLS (Implicit TLS or STARTTLS), authenticate, select
/// the configured folder, fetch new messages via `UID FETCH ... (UID FLAGS BODY.PEEK[])`,
/// and cleanly `LOGOUT`.
pub async fn poll_mailbox(
    config: &EmailConfig,
    last_seen_uid: Option<u32>,
) -> Result<PollOutcome, String> {
    let mut conn = connect_and_auth(config).await?;
    let cap_lines = conn.command("CAPABILITY").await.unwrap_or_default();
    let supports_idle = has_capability(&cap_lines, "IDLE");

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

    let (highest_uid, messages) = fetch_since_uid(&mut conn, start_uid, last_seen_uid).await?;
    let _ = conn.command("LOGOUT").await;
    Ok(PollOutcome {
        uidvalidity,
        highest_uid,
        messages,
        supports_idle,
    })
}

/// Opens a persistent verified-TLS IMAP connection, performs initial catch-up,
/// and if the server advertises `IDLE` (RFC 2177), waits in `IDLE` for real-time
/// `* N EXISTS` push notifications before exiting `DONE` and yielding new mail.
pub async fn wait_idle_or_poll(
    config: &EmailConfig,
    last_seen_uid: Option<u32>,
    stop: &mut watch::Receiver<bool>,
) -> Result<PollOutcome, String> {
    let mut conn = connect_and_auth(config).await?;
    let cap_lines = conn.command("CAPABILITY").await.unwrap_or_default();
    let supports_idle = has_capability(&cap_lines, "IDLE");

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

    let (mut highest_uid, mut messages) =
        fetch_since_uid(&mut conn, start_uid, last_seen_uid).await?;

    // If no new messages yet and server supports IDLE, enter real-time IMAP IDLE push!
    if messages.is_empty() && supports_idle && !*stop.borrow() {
        let idle_window = config
            .poll_interval()
            .max(Duration::from_millis(200))
            .min(MAX_IDLE_WINDOW);
        let got_exists = conn.idle_wait(idle_window, stop).await?;
        if got_exists && !*stop.borrow() {
            let next_start = highest_uid.saturating_add(1).max(start_uid);
            let (new_highest, new_msgs) =
                fetch_since_uid(&mut conn, next_start, Some(highest_uid)).await?;
            highest_uid = highest_uid.max(new_highest);
            messages.extend(new_msgs);
        }
    }

    let _ = conn.command("LOGOUT").await;
    Ok(PollOutcome {
        uidvalidity,
        highest_uid,
        messages,
        supports_idle,
    })
}

/// On-demand IMAP pull of the most recent `limit` messages strictly in memory.
pub async fn fetch_recent_mailbox(
    config: &EmailConfig,
    limit: usize,
) -> Result<Vec<FetchedMessage>, String> {
    let mut conn = connect_and_auth(config).await?;
    let _ = conn
        .command(&format!("EXAMINE {}", imap_quote(config.folder())))
        .await?;
    let search_lines = conn.command("UID SEARCH ALL").await?;
    let mut uids = parse_search_uids(&search_lines);
    uids.sort_unstable();
    uids.dedup();
    let take = limit.clamp(1, MAX_MESSAGES_PER_POLL);
    if uids.len() > take {
        uids = uids.split_off(uids.len() - take);
    }

    let mut messages = Vec::with_capacity(uids.len());
    for uid in uids {
        if let Some((is_seen, raw)) = conn.uid_fetch_body_peek(uid).await? {
            messages.push(FetchedMessage {
                uid,
                is_seen,
                raw_rfc5322: raw,
            });
        }
    }
    let _ = conn.command("LOGOUT").await;
    Ok(messages)
}

/// Lists all IMAP mailbox folders (`LIST "" "*"`).
pub async fn list_folders(config: &EmailConfig) -> Result<Vec<String>, String> {
    let mut conn = connect_and_auth(config).await?;
    let lines = conn.command("LIST \"\" \"*\"").await?;
    let _ = conn.command("LOGOUT").await;
    let mut folders = Vec::new();
    for line in lines {
        if let Ok(s) = std::str::from_utf8(&line)
            && let Some(name) = parse_list_folder_name(s)
        {
            folders.push(name);
        }
    }
    folders.sort();
    folders.dedup();
    Ok(folders)
}

/// Marks a message UID as `\Seen` in the given folder (`SELECT` + `UID STORE`).
pub async fn mark_message_read(config: &EmailConfig, folder: &str, uid: u32) -> Result<(), String> {
    validate_folder_name(folder)?;
    if uid == 0 {
        return Err("IMAP UID must be >= 1".to_owned());
    }
    let mut conn = connect_and_auth(config).await?;
    conn.command(&format!("SELECT {}", imap_quote(folder)))
        .await?;
    conn.command(&format!("UID STORE {uid} +FLAGS.SILENT (\\Seen)"))
        .await?;
    let _ = conn.command("LOGOUT").await;
    Ok(())
}

/// Archives a message UID by copying to `archive_folder` and expunging from `folder`.
pub async fn archive_message(
    config: &EmailConfig,
    folder: &str,
    uid: u32,
    archive_folder: &str,
) -> Result<(), String> {
    validate_folder_name(folder)?;
    validate_folder_name(archive_folder)?;
    if uid == 0 {
        return Err("IMAP UID must be >= 1".to_owned());
    }
    let mut conn = connect_and_auth(config).await?;
    conn.command(&format!("SELECT {}", imap_quote(folder)))
        .await?;
    conn.command(&format!("UID COPY {uid} {}", imap_quote(archive_folder)))
        .await?;
    conn.command(&format!("UID STORE {uid} +FLAGS.SILENT (\\Deleted)"))
        .await?;
    conn.command("EXPUNGE").await?;
    let _ = conn.command("LOGOUT").await;
    Ok(())
}

fn validate_folder_name(folder: &str) -> Result<(), String> {
    if folder.is_empty() || folder.len() > 256 || folder.contains(['\r', '\n', '\0', '"', '\\']) {
        return Err("invalid IMAP folder name".to_owned());
    }
    Ok(())
}

async fn fetch_since_uid<S: AsyncRead + AsyncWrite + Unpin>(
    conn: &mut ImapConn<S>,
    start_uid: u32,
    last_seen_uid: Option<u32>,
) -> Result<(u32, Vec<FetchedMessage>), String> {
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
        if let Some((is_seen, raw)) = conn.uid_fetch_body_peek(uid).await? {
            messages.push(FetchedMessage {
                uid,
                is_seen,
                raw_rfc5322: raw,
            });
        }
        highest_uid = highest_uid.max(uid);
    }
    Ok((highest_uid, messages))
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

    /// Runs RFC 2177 `IDLE`, returning `Ok(true)` if an untagged `EXISTS` or
    /// `RECENT` push arrived, or `Ok(false)` on window timeout / stop signal.
    async fn idle_wait(
        &mut self,
        window: Duration,
        stop: &mut watch::Receiver<bool>,
    ) -> Result<bool, String> {
        let tag = self.next_tag();
        let line = format!("{tag} IDLE\r\n");
        tokio::time::timeout(IO_TIMEOUT, async {
            self.reader
                .get_mut()
                .write_all(line.as_bytes())
                .await
                .map_err(|_| "IMAP IDLE write failed".to_owned())?;
            self.reader
                .get_mut()
                .flush()
                .await
                .map_err(|_| "IMAP IDLE flush failed".to_owned())
        })
        .await
        .map_err(|_| "IMAP IDLE write timed out".to_owned())??;

        // Server responds with `+ idling` continuation.
        let cont = read_imap_line(&mut self.reader).await?;
        if !cont.starts_with(b"+") {
            return Err("IMAP server rejected IDLE continuation".to_owned());
        }

        let mut got_update = false;
        let deadline = tokio::time::Instant::now() + window;
        loop {
            let read_res = tokio::select! {
                _ = stop.changed() => None,
                _ = tokio::time::sleep_until(deadline) => None,
                line = read_imap_line_unbounded_timeout(&mut self.reader) => Some(line),
            };
            match read_res {
                None => break,
                Some(Ok(line)) => {
                    if let Ok(s) = std::str::from_utf8(&line) {
                        let upper = s.to_ascii_uppercase();
                        if upper.contains(" EXISTS") || upper.contains(" RECENT") {
                            got_update = true;
                            break;
                        }
                    }
                }
                Some(Err(err)) => return Err(err),
            }
        }

        // Exit IDLE with `DONE\r\n` and consume tagged OK.
        tokio::time::timeout(IO_TIMEOUT, async {
            self.reader
                .get_mut()
                .write_all(b"DONE\r\n")
                .await
                .map_err(|_| "IMAP DONE write failed".to_owned())?;
            self.reader
                .get_mut()
                .flush()
                .await
                .map_err(|_| "IMAP DONE flush failed".to_owned())
        })
        .await
        .map_err(|_| "IMAP DONE timed out".to_owned())??;
        let _ = expect_tagged_ok(&mut self.reader, &tag).await?;
        Ok(got_update)
    }

    async fn uid_fetch_body_peek(
        &mut self,
        uid: u32,
    ) -> Result<Option<(bool, Zeroizing<Vec<u8>>)>, String> {
        let tag = self.next_tag();
        let cmd = format!("{tag} UID FETCH {uid} (UID FLAGS BODY.PEEK[])\r\n");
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
        let mut is_seen = false;
        let mut lines_read = 0usize;
        loop {
            lines_read += 1;
            if lines_read > 2048 {
                return Err("IMAP fetch response too long".to_owned());
            }
            let line = read_imap_line(&mut self.reader).await?;
            if let Ok(s) = std::str::from_utf8(&line)
                && s.to_ascii_lowercase().contains("\\seen")
            {
                is_seen = true;
            }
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
                    return Ok(literal_body.map(|raw| (is_seen, raw)));
                }
                return Err(format!("IMAP UID FETCH rejected ({status})"));
            }
        }
    }
}

async fn read_imap_line_unbounded_timeout<R: AsyncBufReadExt + Unpin>(
    reader: &mut R,
) -> Result<Zeroizing<Vec<u8>>, String> {
    let mut buf = Zeroizing::new(Vec::new());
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
            return Ok(buf);
        }
        let len = avail.len();
        if buf.len() + len > MAX_LINE_BYTES {
            return Err("IMAP line exceeds safety bound".to_owned());
        }
        buf.extend_from_slice(avail);
        reader.consume(len);
    }
}

async fn read_imap_line<R: AsyncBufReadExt + Unpin>(
    reader: &mut R,
) -> Result<Zeroizing<Vec<u8>>, String> {
    tokio::time::timeout(IO_TIMEOUT, read_imap_line_unbounded_timeout(reader))
        .await
        .map_err(|_| "IMAP read timed out".to_owned())?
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

fn has_capability(lines: &[Zeroizing<Vec<u8>>], token: &str) -> bool {
    let target = token.to_ascii_uppercase();
    for line in lines {
        if let Ok(s) = std::str::from_utf8(line)
            && s.to_ascii_uppercase()
                .split_whitespace()
                .any(|w| w == target)
        {
            return true;
        }
    }
    false
}

fn parse_list_folder_name(line: &str) -> Option<String> {
    let rest = line
        .strip_prefix("* LIST ")
        .or_else(|| line.strip_prefix("* list "))?;
    // Format: (* LIST (\HasNoChildren) "/" "INBOX")
    let after_flags = rest.split_once(") ")?.1;
    let after_delim = if let Some(stripped) = after_flags.strip_prefix('"') {
        let end = stripped.find('"')?;
        stripped[end + 1..].trim_start()
    } else {
        after_flags.split_once(' ')?.1.trim_start()
    };
    let name = after_delim.trim().trim_matches('"');
    (!name.is_empty()).then(|| name.to_owned())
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_imap_list_folder_names_and_capabilities() {
        assert_eq!(
            parse_list_folder_name(r#"* LIST (\HasNoChildren) "/" "INBOX""#),
            Some("INBOX".to_owned())
        );
        assert_eq!(
            parse_list_folder_name(r#"* LIST (\Archive) "/" "Archive""#),
            Some("Archive".to_owned())
        );
        let caps = vec![Zeroizing::new(
            b"* CAPABILITY IMAP4rev1 IDLE UIDPLUS".to_vec(),
        )];
        assert!(has_capability(&caps, "IDLE"));
        assert!(!has_capability(&caps, "CONDSTORE"));
    }
}
