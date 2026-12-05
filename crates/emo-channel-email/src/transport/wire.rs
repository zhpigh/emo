//! Bounded, content-free protocol primitives shared by IMAP and SMTP.

use std::time::Instant;

use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use zeroize::{Zeroize, Zeroizing};

pub(super) const MAX_LINE_BYTES: usize = 64 * 1024;
pub(super) const MAX_RESPONSE_BYTES: usize = 32 * 1024 * 1024;
pub(super) const IO_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum WireError {
    Protocol,
    Closed,
    Io,
    Timeout,
    TooLarge,
}

// TLS owns its own buffers, but emo's plaintext read-ahead storage must wipe
// consumed data as well as unread data when the connection drops.
pub(super) struct WipingReader<R> {
    inner: R,
    buffer: Zeroizing<Vec<u8>>,
    start: usize,
    end: usize,
}

impl<R> WipingReader<R> {
    pub(super) fn new(inner: R) -> Self {
        Self {
            inner,
            buffer: Zeroizing::new(vec![0; 8 * 1024]),
            start: 0,
            end: 0,
        }
    }

    pub(super) fn get_mut(&mut self) -> &mut R {
        &mut self.inner
    }
}

impl<R: tokio::io::AsyncRead + Unpin> AsyncBufRead for WipingReader<R> {
    fn poll_fill_buf(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<&[u8]>> {
        let this = self.get_mut();
        if this.start == this.end {
            let mut buffer = tokio::io::ReadBuf::new(&mut this.buffer);
            std::task::ready!(std::pin::Pin::new(&mut this.inner).poll_read(cx, &mut buffer))?;
            this.start = 0;
            this.end = buffer.filled().len();
        }
        std::task::Poll::Ready(Ok(&this.buffer[this.start..this.end]))
    }

    fn consume(mut self: std::pin::Pin<&mut Self>, len: usize) {
        let end = (self.start + len).min(self.end);
        let start = self.start;
        self.buffer[start..end].zeroize();
        self.start = end;
    }
}

impl<R: tokio::io::AsyncRead + Unpin> tokio::io::AsyncRead for WipingReader<R> {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        output: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        if output.remaining() != 0 {
            let input = std::task::ready!(self.as_mut().poll_fill_buf(cx))?;
            let count = input.len().min(output.remaining());
            output.put_slice(&input[..count]);
            self.consume(count);
        }
        std::task::Poll::Ready(Ok(()))
    }
}

pub(super) type WireResult<T> = Result<T, WireError>;

pub(super) fn map_wire(error: WireError, operation: &'static str) -> emo_core::EmoError {
    match error {
        WireError::TooLarge => emo_core::EmoError::Channel(format!(
            "email {operation} protocol response exceeds limit"
        )),
        WireError::Closed => {
            emo_core::EmoError::Channel(format!("email {operation} connection closed"))
        }
        WireError::Timeout => emo_core::EmoError::Channel(format!("email {operation} timed out")),
        WireError::Io | WireError::Protocol => {
            emo_core::EmoError::Channel(format!("email {operation} protocol failed"))
        }
    }
}

/// Returns one line without its CRLF/LF terminator. No server text is retained
/// in an error, because it can contain addresses or echoed authentication data.
pub(super) async fn read_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
) -> WireResult<Zeroizing<Vec<u8>>> {
    // Reserve the line limit once so appending cannot reallocate and leave a
    // plaintext protocol fragment in a freed buffer.
    let mut line = Zeroizing::new(Vec::with_capacity(MAX_LINE_BYTES));
    loop {
        let available = reader.fill_buf().await.map_err(|_| WireError::Io)?;
        if available.is_empty() {
            return Err(WireError::Closed);
        }
        if let Some(end) = available.iter().position(|byte| *byte == b'\n') {
            if line.len() + end + 1 > MAX_LINE_BYTES {
                return Err(WireError::TooLarge);
            }
            line.extend_from_slice(&available[..end]);
            reader.consume(end + 1);
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            if line
                .iter()
                .any(|byte| *byte == 0 || (*byte < 0x20 && *byte != b'\t') || *byte == 0x7f)
            {
                return Err(WireError::Protocol);
            }
            return Ok(line);
        }
        if line.len() + available.len() > MAX_LINE_BYTES {
            return Err(WireError::TooLarge);
        }
        line.extend_from_slice(available);
        let consumed = available.len();
        reader.consume(consumed);
    }
}

pub(super) async fn write_line<W: AsyncWrite + Unpin>(
    writer: &mut W,
    line: &[u8],
) -> WireResult<()> {
    if line.len() > MAX_LINE_BYTES || line.iter().any(|byte| matches!(*byte, b'\r' | b'\n' | 0)) {
        return Err(WireError::Protocol);
    }
    writer.write_all(line).await.map_err(|_| WireError::Io)?;
    writer.write_all(b"\r\n").await.map_err(|_| WireError::Io)?;
    writer.flush().await.map_err(|_| WireError::Io)
}

pub(super) async fn read_with_deadline<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    deadline: Option<Instant>,
) -> WireResult<Zeroizing<Vec<u8>>> {
    if let Some(deadline) = deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        tokio::time::timeout(remaining, read_line(reader))
            .await
            .map_err(|_| WireError::Timeout)?
    } else {
        read_line(reader).await
    }
}

/// A bounded literal announced by an IMAP line ending in `{<decimal>}`.
pub(super) fn literal_size(line: &[u8]) -> WireResult<Option<usize>> {
    let Some(open) = line.iter().rposition(|byte| *byte == b'{') else {
        return Ok(None);
    };
    if line.last() != Some(&b'}') || open + 2 == line.len() {
        return Err(WireError::Protocol);
    }
    let digits = &line[open + 1..line.len() - 1];
    if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
        return Err(WireError::Protocol);
    }
    let mut size = 0usize;
    for digit in digits {
        size = size
            .checked_mul(10)
            .and_then(|value| value.checked_add(usize::from(*digit - b'0')))
            .ok_or(WireError::TooLarge)?;
    }
    Ok(Some(size))
}

pub(super) async fn read_literal<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    size: usize,
    response_bytes: &mut usize,
) -> WireResult<Zeroizing<Vec<u8>>> {
    if size > MAX_RESPONSE_BYTES.saturating_sub(*response_bytes) {
        return Err(WireError::TooLarge);
    }
    let mut literal = Zeroizing::new(vec![0u8; size]);
    reader.read_exact(&mut literal).await.map_err(|error| {
        if error.kind() == std::io::ErrorKind::UnexpectedEof {
            WireError::Closed
        } else {
            WireError::Io
        }
    })?;
    *response_bytes += size;
    Ok(literal)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ImapStatus {
    Ok,
    No,
    Bad,
    PreAuth,
    Bye,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Part {
    Text(Zeroizing<Vec<u8>>),
    Literal(Zeroizing<Vec<u8>>),
}

#[derive(Debug)]
pub(super) struct ImapResponse {
    pub tag: Option<String>,
    pub status: ImapStatus,
    pub parts: Vec<Part>,
}

fn looks_tagged(line: &[u8]) -> bool {
    let Some(separator) = line.iter().position(|byte| *byte == b' ') else {
        return false;
    };
    let status = &line[separator + 1..];
    parse_status(status).is_ok()
}

fn parse_tagged_line(
    line: &[u8],
    expected_tag: Option<&str>,
    continuation_seen: bool,
) -> WireResult<(Option<String>, Option<ImapStatus>)> {
    let separator = line
        .iter()
        .position(|byte| *byte == b' ')
        .ok_or(WireError::Protocol)?;
    let tag = std::str::from_utf8(&line[..separator]).map_err(|_| WireError::Protocol)?;
    if tag.is_empty()
        || !tag
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte.is_ascii_punctuation())
        || (continuation_seen && tag.ends_with('-'))
    {
        return Err(WireError::Protocol);
    }
    if let Some(expected) = expected_tag
        && !tag.eq_ignore_ascii_case(expected)
    {
        return Err(WireError::Protocol);
    }
    if expected_tag.is_none() {
        return Err(WireError::Protocol);
    }
    Ok((
        Some(tag.to_owned()),
        Some(parse_status(&line[separator + 1..])?),
    ))
}

fn parse_status(text: &[u8]) -> WireResult<ImapStatus> {
    let token = text.split(|byte| *byte == b' ').next().unwrap_or_default();
    match token {
        b"OK" => Ok(ImapStatus::Ok),
        b"NO" => Ok(ImapStatus::No),
        b"BAD" => Ok(ImapStatus::Bad),
        b"PREAUTH" => Ok(ImapStatus::PreAuth),
        b"BYE" => Ok(ImapStatus::Bye),
        _ => Err(WireError::Protocol),
    }
}

/// Read one complete tagged/untagged response, including IMAP literals.
/// `deadline` makes cancellation before a complete response detectable.
pub(super) async fn read_imap_response<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    expected_tag: Option<&str>,
    deadline: Option<Instant>,
) -> WireResult<ImapResponse> {
    let mut parts = Vec::new();
    let mut response_bytes = 0usize;
    let mut continuation_seen = false;
    let mut after_literal = false;
    loop {
        let line = read_with_deadline(reader, deadline).await?;
        response_bytes = response_bytes
            .checked_add(line.len())
            .ok_or(WireError::TooLarge)?;
        if response_bytes > MAX_RESPONSE_BYTES || parts.len() >= 4096 {
            return Err(WireError::TooLarge);
        }
        let literal = literal_size(&line)?;
        let (tag, status) = if after_literal && !line.starts_with(b"+ ") {
            // Bytes following a literal can continue the FETCH syntax (for
            // example a closing `)`); they are not a new tagged response.
            let tagged = looks_tagged(&line);
            if tagged {
                parse_tagged_line(&line, expected_tag, continuation_seen)?
            } else {
                (None, None)
            }
        } else if line.starts_with(b"* ") {
            if expected_tag.is_none() {
                let status = line[2..]
                    .split(|byte| *byte == b' ')
                    .next()
                    .unwrap_or_default();
                if matches!(status, b"OK" | b"NO" | b"BAD" | b"PREAUTH" | b"BYE") {
                    (None, Some(parse_status(status)?))
                } else {
                    (None, None)
                }
            } else {
                (None, None)
            }
        } else if line.starts_with(b"+ ") {
            // Authentication/IDLE continuation. It is not a tagged response.
            continuation_seen = true;
            (None, None)
        } else if matches!(line.as_slice(), b"OK" | b"PREAUTH" | b"BYE")
            || line.starts_with(b"OK ")
            || line.starts_with(b"PREAUTH ")
            || line.starts_with(b"BYE ")
        {
            (None, Some(parse_status(&line)?))
        } else {
            parse_tagged_line(&line, expected_tag, continuation_seen)?
        };
        let mut fetch_literal = literal.is_some();
        if literal.is_some() {
            let upper = line.iter().map(u8::to_ascii_uppercase).collect::<Vec<_>>();
            if !upper.windows(6).any(|window| window == b"FETCH ") {
                return Err(WireError::Protocol);
            }
        }
        parts.push(Part::Text(line));
        if let Some(size) = literal {
            let literal = read_literal(reader, size, &mut response_bytes).await?;
            fetch_literal = true;
            after_literal = true;
            parts.push(Part::Literal(literal));
        }
        if let Some(status) = status {
            if let Some(tag) = tag {
                // An untagged fetch cannot precede another command's tagged result.
                if fetch_literal && !parts.iter().any(|part| matches!(part, Part::Text(line) if line.to_ascii_uppercase().starts_with(b"* "))) {
                    return Err(WireError::Protocol);
                }
                return Ok(ImapResponse {
                    tag: Some(tag),
                    status,
                    parts,
                });
            }
            if expected_tag.is_none() {
                return Ok(ImapResponse {
                    tag: None,
                    status,
                    parts,
                });
            }
        }
    }
}

#[derive(Debug)]
pub(super) struct SmtpResponse {
    pub code: u16,
    pub lines: Vec<Zeroizing<Vec<u8>>>,
}

pub(super) async fn read_smtp_response<R: AsyncBufRead + Unpin>(
    reader: &mut R,
) -> WireResult<SmtpResponse> {
    let mut lines: Vec<Zeroizing<Vec<u8>>> = Vec::new();
    let mut total = 0usize;
    loop {
        let line = read_line(reader).await?;
        total = total.checked_add(line.len()).ok_or(WireError::TooLarge)?;
        if total > MAX_RESPONSE_BYTES || lines.len() >= 1024 {
            return Err(WireError::TooLarge);
        }
        if line.len() < 3 || !line[..3].iter().all(u8::is_ascii_digit) {
            return Err(WireError::Protocol);
        }
        let code = std::str::from_utf8(&line[..3])
            .map_err(|_| WireError::Protocol)?
            .parse::<u16>()
            .map_err(|_| WireError::Protocol)?;
        let final_line = match line.get(3) {
            Some(b'-') => false,
            Some(b' ') | None => true,
            _ => return Err(WireError::Protocol),
        };
        if let Some(previous) = lines.first()
            && previous[..3] != line[..3]
        {
            return Err(WireError::Protocol);
        }
        lines.push(line);
        if final_line {
            return Ok(SmtpResponse { code, lines });
        }
    }
}
