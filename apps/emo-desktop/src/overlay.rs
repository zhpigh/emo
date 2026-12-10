//! Cross-platform native click-through Flash-Highlight Overlay.
//!
//! Renders a borderless, transparent, always-on-top, non-activating,
//! click-through emerald-green (`#00a884`) glowing rectangle at exact screen
//! coordinates `{ x, y, width, height }` with an optional compact corner pill
//! label (e.g. `WeChat · 已接管`), smoothly pulsing N times before destroying
//! itself cleanly.
//!
//! Safety & privacy invariants:
//! - Strictly click-through (`set_ignore_cursor_events(true)` -> macOS
//!   `ignoresMouseEvents = true`, Windows `WS_EX_TRANSPARENT`, Linux empty input
//!   region) and non-focus-stealing (`with_focused(false)` + `set_focusable(false)`).
//! - Zero disk writes; overlay HTML is generated strictly in memory.
//! - Overlay WebView denies all navigation fail-closed.

use tao::dpi::{LogicalPosition, LogicalSize};
use tao::event_loop::EventLoopWindowTarget;
use tao::window::{Window, WindowBuilder};
use wry::{WebView, WebViewBuilder};

pub const DEFAULT_FLASH_COUNT: u8 = 3;
pub const MIN_FLASH_COUNT: u8 = 1;
pub const MAX_FLASH_COUNT: u8 = 10;

pub const DEFAULT_FLASH_DURATION_MS: u64 = 1800;
pub const MIN_FLASH_DURATION_MS: u64 = 150;
pub const MAX_FLASH_DURATION_MS: u64 = 10_000;

pub const MIN_COORD: f64 = -16_384.0;
pub const MAX_COORD: f64 = 16_384.0;
pub const MIN_RECT_DIM: f64 = 16.0;
pub const MAX_RECT_DIM: f64 = 8_192.0;

const MAX_LABEL_CHARS: usize = 80;
const HALO_PAD: f64 = 14.0;
const LABEL_TOP_PAD: f64 = 30.0;

/// Validated, bounds-clamped screen rectangle in logical screen coordinates
/// (top-left origin).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScreenRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl ScreenRect {
    /// Validate finite coordinates and strictly positive dimensions, then clamp
    /// to safe cross-platform bounds.
    pub fn new(x: f64, y: f64, width: f64, height: f64) -> Result<Self, String> {
        if !x.is_finite() || !y.is_finite() || !width.is_finite() || !height.is_finite() {
            return Err("overlay rect coordinates and dimensions must be finite numbers".into());
        }
        if width <= 0.0 || height <= 0.0 {
            return Err(format!(
                "overlay rect width and height must be > 0 (got {width}x{height})"
            ));
        }
        Ok(Self {
            x: x.clamp(MIN_COORD, MAX_COORD),
            y: y.clamp(MIN_COORD, MAX_COORD),
            width: width.clamp(MIN_RECT_DIM, MAX_RECT_DIM),
            height: height.clamp(MIN_RECT_DIM, MAX_RECT_DIM),
        })
    }
}

/// Complete request to flash a screen highlight rectangle.
#[derive(Debug, Clone, PartialEq)]
pub struct FlashRequest {
    pub rect: ScreenRect,
    pub label: Option<String>,
    pub flashes: u8,
    pub duration_ms: u64,
}

impl FlashRequest {
    pub fn new(
        rect: ScreenRect,
        label: Option<&str>,
        flashes: u8,
        duration_ms: u64,
    ) -> Result<Self, String> {
        if !(MIN_FLASH_COUNT..=MAX_FLASH_COUNT).contains(&flashes) {
            return Err(format!(
                "flash count must be between {MIN_FLASH_COUNT} and {MAX_FLASH_COUNT}, got {flashes}"
            ));
        }
        if !(MIN_FLASH_DURATION_MS..=MAX_FLASH_DURATION_MS).contains(&duration_ms) {
            return Err(format!(
                "flash duration must be between {MIN_FLASH_DURATION_MS} and {MAX_FLASH_DURATION_MS} ms, got {duration_ms}"
            ));
        }
        Ok(Self {
            rect,
            label: label.and_then(sanitize_label),
            flashes,
            duration_ms,
        })
    }
}

/// Live overlay window + transparent WebView pair owned by the main event loop.
/// Dropping `ActiveOverlay` destroys the WebView and native window cleanly.
pub struct ActiveOverlay {
    pub generation: u64,
    _webview: WebView,
    window: Window,
}

impl ActiveOverlay {
    /// Hide and prepare for destruction without touching focus.
    pub fn dismiss(&self) {
        self.window.set_visible(false);
    }
}

/// Computed outer window frame and inner border offsets so the glowing border
/// aligns pixel-exact with `req.rect` while giving the glow and optional label
/// pill breathing room.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OverlayGeometry {
    pub win_x: f64,
    pub win_y: f64,
    pub win_w: f64,
    pub win_h: f64,
    pub pad_x: f64,
    pub pad_top: f64,
    pub label_above: bool,
}

pub fn compute_overlay_geometry(req: &FlashRequest) -> OverlayGeometry {
    let label_above = req.label.is_some() && req.rect.y >= LABEL_TOP_PAD;
    let pad_x = HALO_PAD;
    let pad_top = if label_above { LABEL_TOP_PAD } else { HALO_PAD };
    let pad_bottom = HALO_PAD;

    OverlayGeometry {
        win_x: req.rect.x - pad_x,
        win_y: req.rect.y - pad_top,
        win_w: req.rect.width + pad_x * 2.0,
        win_h: req.rect.height + pad_top + pad_bottom,
        pad_x,
        pad_top,
        label_above,
    }
}

/// Parse a CLI `--flash-rect` value formatted as `x,y,w,h`.
pub fn parse_flash_rect_arg(raw: &str) -> Result<ScreenRect, String> {
    let parts: Vec<&str> = raw.split(',').map(str::trim).collect();
    if parts.len() != 4 {
        return Err(format!(
            "`--flash-rect` expects `x,y,w,h` (4 comma-separated numbers), got `{raw}`"
        ));
    }
    let parse_num = |idx: usize, name: &str| -> Result<f64, String> {
        parts[idx].parse::<f64>().map_err(|_| {
            format!(
                "invalid number for `{name}` in `--flash-rect`: `{}`",
                parts[idx]
            )
        })
    };
    let x = parse_num(0, "x")?;
    let y = parse_num(1, "y")?;
    let w = parse_num(2, "w")?;
    let h = parse_num(3, "h")?;
    ScreenRect::new(x, y, w, h)
}

/// Sanitize an optional compact corner label (strip control chars, trim, cap length).
pub fn sanitize_label(raw: &str) -> Option<String> {
    let cleaned: String = raw.chars().filter(|&c| !c.is_control()).collect::<String>();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return None;
    }
    let truncated: String = trimmed.chars().take(MAX_LABEL_CHARS).collect();
    Some(truncated)
}

/// Parse a WebView IPC JSON payload posted via `window.ipc.postMessage(...)`.
///
/// Expected schema:
/// `{ "type": "flash_rect", "rect": { "x": ..., "y": ..., "width": ..., "height": ... }, "label": "...", "flashes": 3, "duration_ms": 1800 }`
///
/// Returns:
/// - `Ok(Some(FlashRequest))` when `type == "flash_rect"` and payload is valid.
/// - `Ok(None)` when valid JSON has a different `"type"` (ignored cleanly).
/// - `Err(msg)` when malformed JSON or invalid `flash_rect` fields are supplied.
pub fn parse_ipc_flash_message(raw: &str) -> Result<Option<FlashRequest>, String> {
    if raw.len() > 8192 {
        return Err("IPC payload exceeds 8 KiB limit".into());
    }
    let root = JsonValue::parse(raw)?;
    let obj = root
        .as_object()
        .ok_or_else(|| "IPC payload must be a JSON object".to_string())?;

    let msg_type = obj
        .get("type")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| "IPC payload missing string field `type`".to_string())?;
    if msg_type != "flash_rect" {
        return Ok(None);
    }

    let rect_obj = obj
        .get("rect")
        .and_then(JsonValue::as_object)
        .ok_or_else(|| "`flash_rect` message missing object field `rect`".to_string())?;

    let x = rect_obj
        .get("x")
        .and_then(JsonValue::as_f64)
        .ok_or_else(|| "`rect.x` must be a number".to_string())?;
    let y = rect_obj
        .get("y")
        .and_then(JsonValue::as_f64)
        .ok_or_else(|| "`rect.y` must be a number".to_string())?;
    let width = rect_obj
        .get("width")
        .or_else(|| rect_obj.get("w"))
        .and_then(JsonValue::as_f64)
        .ok_or_else(|| "`rect.width` must be a number".to_string())?;
    let height = rect_obj
        .get("height")
        .or_else(|| rect_obj.get("h"))
        .and_then(JsonValue::as_f64)
        .ok_or_else(|| "`rect.height` must be a number".to_string())?;

    let rect = ScreenRect::new(x, y, width, height)?;

    let label = match obj.get("label") {
        None | Some(JsonValue::Null) => None,
        Some(JsonValue::String(s)) => Some(s.as_str()),
        Some(_) => return Err("`label` must be a string or null".into()),
    };

    let flashes = match obj.get("flashes") {
        None | Some(JsonValue::Null) => DEFAULT_FLASH_COUNT,
        Some(v) => {
            let n = v
                .as_f64()
                .ok_or_else(|| "`flashes` must be a number".to_string())?;
            if !n.is_finite() || n < f64::from(MIN_FLASH_COUNT) || n > f64::from(MAX_FLASH_COUNT) {
                return Err(format!(
                    "`flashes` must be between {MIN_FLASH_COUNT} and {MAX_FLASH_COUNT}"
                ));
            }
            n.round() as u8
        }
    };

    let duration_ms = match obj.get("duration_ms").or_else(|| obj.get("flash_ms")) {
        None | Some(JsonValue::Null) => DEFAULT_FLASH_DURATION_MS,
        Some(v) => {
            let n = v
                .as_f64()
                .ok_or_else(|| "`duration_ms` must be a number".to_string())?;
            if !n.is_finite()
                || n < MIN_FLASH_DURATION_MS as f64
                || n > MAX_FLASH_DURATION_MS as f64
            {
                return Err(format!(
                    "`duration_ms` must be between {MIN_FLASH_DURATION_MS} and {MAX_FLASH_DURATION_MS}"
                ));
            }
            n.round() as u64
        }
    };

    let req = FlashRequest::new(rect, label, flashes, duration_ms)?;
    Ok(Some(req))
}

/// Build the self-contained transparent HTML document rendered inside the
/// click-through overlay WebView.
pub fn build_overlay_html(req: &FlashRequest, geom: &OverlayGeometry) -> String {
    let cycle_ms = (req.duration_ms / u64::from(req.flashes)).max(80);
    let label_html = match &req.label {
        Some(text) => {
            let escaped = escape_html(text);
            let pos_class = if geom.label_above {
                "emo-pill above"
            } else {
                "emo-pill inside"
            };
            format!(r#"<div class="{pos_class}">{escaped}</div>"#)
        }
        None => String::new(),
    };

    format!(
        r#"<!doctype html>
<html>
<head>
<meta charset="utf-8">
<style>
  html, body {{
    margin: 0;
    padding: 0;
    width: 100%;
    height: 100%;
    background: transparent !important;
    overflow: hidden;
    pointer-events: none;
    user-select: none;
    -webkit-user-select: none;
  }}
  .emo-frame {{
    position: fixed;
    left: {pad_x:.1}px;
    top: {pad_top:.1}px;
    width: {width:.1}px;
    height: {height:.1}px;
    box-sizing: border-box;
    border: 3px solid #00a884;
    border-radius: 10px;
    background: rgba(0, 168, 132, 0.11);
    box-shadow:
      0 0 0 1.5px rgba(0, 168, 132, 0.42),
      0 0 14px 2px rgba(0, 168, 132, 0.58),
      inset 0 0 10px rgba(0, 168, 132, 0.16);
    opacity: 0;
    animation: emoFlashPulse {cycle_ms}ms ease-in-out 0s {flashes} normal forwards;
    will-change: opacity, transform;
  }}
  .emo-pill {{
    position: absolute;
    display: inline-flex;
    align-items: center;
    max-width: calc(100% - 12px);
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    padding: 3px 8px;
    border-radius: 6px;
    background: #00a884;
    color: #ffffff;
    font: 600 11px/1.2 -apple-system, BlinkMacSystemFont, "SF Pro Text", "Segoe UI", system-ui, sans-serif;
    letter-spacing: 0.01em;
    box-shadow: 0 2px 8px rgba(0, 0, 0, 0.24);
  }}
  .emo-pill.above {{
    top: -24px;
    left: 0;
  }}
  .emo-pill.inside {{
    top: 6px;
    left: 6px;
  }}
  @keyframes emoFlashPulse {{
    0%   {{ opacity: 0.05; transform: scale(0.992); }}
    32%  {{ opacity: 1.00; transform: scale(1.000); }}
    66%  {{ opacity: 0.88; transform: scale(1.000); }}
    100% {{ opacity: 0.00; transform: scale(0.996); }}
  }}
</style>
</head>
<body>
  <div class="emo-frame">{label_html}</div>
</body>
</html>"#,
        pad_x = geom.pad_x,
        pad_top = geom.pad_top,
        width = req.rect.width,
        height = req.rect.height,
        cycle_ms = cycle_ms,
        flashes = req.flashes,
        label_html = label_html,
    )
}

/// Create and display a click-through, non-activating transparent overlay window
/// on the main event loop thread.
pub fn spawn_overlay<T>(
    target: &EventLoopWindowTarget<T>,
    req: &FlashRequest,
    generation: u64,
) -> Result<ActiveOverlay, String> {
    let geom = compute_overlay_geometry(req);

    let builder = WindowBuilder::new()
        .with_title("")
        .with_decorations(false)
        .with_transparent(true)
        .with_always_on_top(true)
        .with_resizable(false)
        .with_focused(false)
        .with_visible(true)
        .with_visible_on_all_workspaces(true)
        .with_position(LogicalPosition::new(geom.win_x, geom.win_y))
        .with_inner_size(LogicalSize::new(geom.win_w, geom.win_h));

    #[cfg(target_os = "macos")]
    let builder = {
        use tao::platform::macos::WindowBuilderExtMacOS;
        builder.with_has_shadow(false)
    };

    #[cfg(target_os = "windows")]
    let builder = {
        use tao::platform::windows::WindowBuilderExtWindows;
        builder.with_skip_taskbar(true).with_drag_and_drop(false)
    };

    let window = builder
        .build(target)
        .map_err(|e| format!("failed to create flash overlay window: {e}"))?;

    // Guarantee click-through and non-focus-stealing behavior on every platform.
    // On macOS, tao's `set_ignore_cursor_events(true)` sets `NSWindow.ignoresMouseEvents = true`.
    window.set_focusable(false);
    let _ = window.set_ignore_cursor_events(true);

    let html = build_overlay_html(req, &geom);
    let webview_builder = WebViewBuilder::new()
        .with_transparent(true)
        .with_focused(false)
        .with_html(html)
        .with_navigation_handler(|_| false);

    #[cfg(any(
        target_os = "windows",
        target_os = "macos",
        target_os = "ios",
        target_os = "android"
    ))]
    let webview = webview_builder
        .build(&window)
        .map_err(|e| format!("failed to create flash overlay WebView: {e}"))?;

    #[cfg(not(any(
        target_os = "windows",
        target_os = "macos",
        target_os = "ios",
        target_os = "android"
    )))]
    let webview = {
        use tao::platform::unix::WindowExtUnix;
        use wry::WebViewBuilderExtUnix;
        let vbox = window
            .default_vbox()
            .ok_or_else(|| "failed to obtain GTK container for flash overlay".to_string())?;
        webview_builder
            .build_gtk(vbox)
            .map_err(|e| format!("failed to create GTK flash overlay WebView: {e}"))?
    };

    Ok(ActiveOverlay {
        generation,
        _webview: webview,
        window,
    })
}

fn escape_html(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Minimal zero-dependency RFC 8259 JSON parser (keeps emo-desktop < 2 MiB)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
enum JsonValue {
    Null,
    Bool(bool),
    Number(f64),
    String(String),
    Array(Vec<JsonValue>),
    Object(Vec<(String, JsonValue)>),
}

impl JsonValue {
    fn parse(input: &str) -> Result<Self, String> {
        let mut parser = JsonParser {
            bytes: input.as_bytes(),
            pos: 0,
            depth: 0,
        };
        let val = parser.parse_value()?;
        parser.skip_ws();
        if parser.pos != parser.bytes.len() {
            return Err("trailing characters after JSON value".into());
        }
        Ok(val)
    }

    fn as_object(&self) -> Option<JsonObjectRef<'_>> {
        match self {
            Self::Object(entries) => Some(JsonObjectRef(entries)),
            _ => None,
        }
    }

    fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(s) => Some(s.as_str()),
            _ => None,
        }
    }

    fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Number(n) => Some(*n),
            _ => None,
        }
    }
}

struct JsonObjectRef<'a>(&'a [(String, JsonValue)]);

impl<'a> JsonObjectRef<'a> {
    fn get(&self, key: &str) -> Option<&'a JsonValue> {
        // Last value wins if duplicate keys occur, matching standard JS JSON.parse.
        self.0.iter().rev().find(|(k, _)| k == key).map(|(_, v)| v)
    }
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
    depth: usize,
}

const MAX_JSON_DEPTH: usize = 16;

impl<'a> JsonParser<'a> {
    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() {
            match self.bytes[self.pos] {
                b' ' | b'\t' | b'\r' | b'\n' => self.pos += 1,
                _ => break,
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn parse_value(&mut self) -> Result<JsonValue, String> {
        self.skip_ws();
        let b = self
            .peek()
            .ok_or_else(|| "unexpected end of JSON input".to_string())?;
        match b {
            b'{' => self.parse_object(),
            b'[' => self.parse_array(),
            b'"' => self.parse_string().map(JsonValue::String),
            b't' => self.expect_literal(b"true", JsonValue::Bool(true)),
            b'f' => self.expect_literal(b"false", JsonValue::Bool(false)),
            b'n' => self.expect_literal(b"null", JsonValue::Null),
            b'-' | b'0'..=b'9' => self.parse_number(),
            _ => Err(format!("unexpected JSON token at byte {}", self.pos)),
        }
    }

    fn expect_literal(&mut self, lit: &[u8], val: JsonValue) -> Result<JsonValue, String> {
        if self.bytes[self.pos..].starts_with(lit) {
            self.pos += lit.len();
            Ok(val)
        } else {
            Err(format!("invalid JSON literal at byte {}", self.pos))
        }
    }

    fn parse_object(&mut self) -> Result<JsonValue, String> {
        if self.depth >= MAX_JSON_DEPTH {
            return Err("JSON nesting depth exceeded".into());
        }
        self.depth += 1;
        self.pos += 1; // '{'
        self.skip_ws();
        let mut entries = Vec::new();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            self.depth -= 1;
            return Ok(JsonValue::Object(entries));
        }
        loop {
            self.skip_ws();
            if self.peek() != Some(b'"') {
                return Err(format!("expected JSON object key at byte {}", self.pos));
            }
            let key = self.parse_string()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err(format!("expected `:` after JSON key at byte {}", self.pos));
            }
            self.pos += 1;
            let value = self.parse_value()?;
            entries.push((key, value));
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    self.depth -= 1;
                    return Ok(JsonValue::Object(entries));
                }
                _ => return Err(format!("expected `,` or `}}` at byte {}", self.pos)),
            }
        }
    }

    fn parse_array(&mut self) -> Result<JsonValue, String> {
        if self.depth >= MAX_JSON_DEPTH {
            return Err("JSON nesting depth exceeded".into());
        }
        self.depth += 1;
        self.pos += 1; // '['
        self.skip_ws();
        let mut items = Vec::new();
        if self.peek() == Some(b']') {
            self.pos += 1;
            self.depth -= 1;
            return Ok(JsonValue::Array(items));
        }
        loop {
            let val = self.parse_value()?;
            items.push(val);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    self.depth -= 1;
                    return Ok(JsonValue::Array(items));
                }
                _ => return Err(format!("expected `,` or `]` at byte {}", self.pos)),
            }
        }
    }

    fn parse_string(&mut self) -> Result<String, String> {
        self.pos += 1; // opening '"'
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b == b'"' {
                self.pos += 1;
                return Ok(out);
            }
            if b == b'\\' {
                self.pos += 1;
                let esc = self
                    .peek()
                    .ok_or_else(|| "unterminated escape in JSON string".to_string())?;
                self.pos += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\u{0008}'),
                    b'f' => out.push('\u{000c}'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        let code = self.parse_hex4()?;
                        if (0xD800..=0xDBFF).contains(&code) {
                            // UTF-16 surrogate pair
                            if self.bytes[self.pos..].starts_with(b"\\u") {
                                self.pos += 2;
                                let low = self.parse_hex4()?;
                                if (0xDC00..=0xDFFF).contains(&low) {
                                    let combined = 0x10000
                                        + (((u32::from(code) - 0xD800) << 10)
                                            | (u32::from(low) - 0xDC00));
                                    if let Some(ch) = char::from_u32(combined) {
                                        out.push(ch);
                                        continue;
                                    }
                                }
                            }
                            return Err("invalid UTF-16 surrogate escape in JSON string".into());
                        }
                        let ch = char::from_u32(u32::from(code))
                            .ok_or_else(|| "invalid unicode escape in JSON string".to_string())?;
                        out.push(ch);
                    }
                    _ => return Err("invalid escape sequence in JSON string".into()),
                }
            } else if b < 0x20 {
                return Err("unescaped control character in JSON string".into());
            } else {
                // Consume valid UTF-8 scalar from original &str slice.
                let slice = std::str::from_utf8(&self.bytes[self.pos..])
                    .map_err(|_| "invalid UTF-8 in JSON string".to_string())?;
                let ch = slice
                    .chars()
                    .next()
                    .ok_or_else(|| "unterminated JSON string".to_string())?;
                out.push(ch);
                self.pos += ch.len_utf8();
            }
        }
        Err("unterminated JSON string".into())
    }

    fn parse_hex4(&mut self) -> Result<u16, String> {
        if self.pos + 4 > self.bytes.len() {
            return Err("truncated \\uXXXX escape in JSON string".into());
        }
        let hex_str = std::str::from_utf8(&self.bytes[self.pos..self.pos + 4])
            .map_err(|_| "invalid \\uXXXX escape".to_string())?;
        self.pos += 4;
        u16::from_str_radix(hex_str, 16)
            .map_err(|_| format!("invalid hex in \\uXXXX escape: `{hex_str}`"))
    }

    fn parse_number(&mut self) -> Result<JsonValue, String> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        let digits_start = self.pos;
        while let Some(b) = self.peek() {
            if b.is_ascii_digit() {
                self.pos += 1;
            } else {
                break;
            }
        }
        if self.pos == digits_start {
            return Err(format!("invalid JSON number at byte {start}"));
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            let frac_start = self.pos;
            while let Some(b) = self.peek() {
                if b.is_ascii_digit() {
                    self.pos += 1;
                } else {
                    break;
                }
            }
            if self.pos == frac_start {
                return Err(format!("invalid JSON fractional number at byte {start}"));
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            let exp_start = self.pos;
            while let Some(b) = self.peek() {
                if b.is_ascii_digit() {
                    self.pos += 1;
                } else {
                    break;
                }
            }
            if self.pos == exp_start {
                return Err(format!("invalid JSON exponent at byte {start}"));
            }
        }
        let raw = std::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|_| "invalid UTF-8 in number".to_string())?;
        let val: f64 = raw.parse().map_err(|_| format!("invalid number `{raw}`"))?;
        if !val.is_finite() {
            return Err(format!("non-finite number `{raw}`"));
        }
        Ok(JsonValue::Number(val))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valid_flash_rect_cli_args_and_clamps_bounds() {
        let r = parse_flash_rect_arg("120, 140, 360, 72").expect("valid rect");
        assert_eq!(
            r,
            ScreenRect {
                x: 120.0,
                y: 140.0,
                width: 360.0,
                height: 72.0,
            }
        );

        // Multi-monitor negative coordinates are preserved within safe bounds;
        // tiny positive dimensions clamp up to MIN_RECT_DIM, huge ones clamp down to MAX_RECT_DIM.
        let clamped = parse_flash_rect_arg("-25000,30000,4,99999").expect("clamped rect");
        assert_eq!(clamped.x, MIN_COORD);
        assert_eq!(clamped.y, MAX_COORD);
        assert_eq!(clamped.width, MIN_RECT_DIM);
        assert_eq!(clamped.height, MAX_RECT_DIM);
    }

    #[test]
    fn rejects_zero_negative_nan_and_malformed_rects() {
        for bad in [
            "10,20,0,50",
            "10,20,50,0",
            "10,20,-50,40",
            "10,20,50,-1",
            "10,20,30",
            "10,20,30,40,50",
            "abc,20,30,40",
            "NaN,20,30,40",
            "10,inf,30,40",
        ] {
            assert!(
                parse_flash_rect_arg(bad).is_err(),
                "expected `{bad}` to be rejected"
            );
        }
        assert!(ScreenRect::new(0.0, 0.0, 0.0, 50.0).is_err());
        assert!(ScreenRect::new(0.0, 0.0, 50.0, -10.0).is_err());
        assert!(ScreenRect::new(f64::NAN, 0.0, 50.0, 50.0).is_err());
    }

    #[test]
    fn parses_ipc_flash_rect_json_with_cjk_label_and_custom_timing() {
        let payload = r#"{
            "type": "flash_rect",
            "rect": { "x": 164.5, "y": 148, "width": 238, "height": 64 },
            "label": "WeChat \u00b7 已接管",
            "flashes": 4,
            "duration_ms": 2000
        }"#;
        let req = parse_ipc_flash_message(payload)
            .expect("valid ipc json")
            .expect("flash_rect message");
        assert_eq!(
            req.rect,
            ScreenRect {
                x: 164.5,
                y: 148.0,
                width: 238.0,
                height: 64.0,
            }
        );
        assert_eq!(req.label.as_deref(), Some("WeChat · 已接管"));
        assert_eq!(req.flashes, 4);
        assert_eq!(req.duration_ms, 2000);
    }

    #[test]
    fn ipc_parser_ignores_other_types_and_rejects_invalid_flash_payloads() {
        let other = parse_ipc_flash_message(r#"{"type":"ping","ts":123}"#).expect("valid json");
        assert!(other.is_none());

        // Minimal defaults when optional fields omitted
        let minimal = parse_ipc_flash_message(
            r#"{"type":"flash_rect","rect":{"x":10,"y":20,"width":200,"height":80}}"#,
        )
        .expect("valid minimal")
        .expect("some");
        assert_eq!(minimal.flashes, DEFAULT_FLASH_COUNT);
        assert_eq!(minimal.duration_ms, DEFAULT_FLASH_DURATION_MS);
        assert_eq!(minimal.label, None);

        // Invalid payloads fail closed
        for bad in [
            "not json",
            r#"[]"#,
            r#"{"type":"flash_rect"}"#,
            r#"{"type":"flash_rect","rect":{"x":10,"y":20,"width":0,"height":80}}"#,
            r#"{"type":"flash_rect","rect":{"x":10,"y":20,"width":100,"height":-5}}"#,
            r#"{"type":"flash_rect","rect":{"x":10,"y":20,"width":100,"height":50},"flashes":0}"#,
            r#"{"type":"flash_rect","rect":{"x":10,"y":20,"width":100,"height":50},"duration_ms":50}"#,
            r#"{"type":"flash_rect","rect":{"x":10,"y":20,"width":100,"height":50},"label":123}"#,
        ] {
            assert!(
                parse_ipc_flash_message(bad).is_err(),
                "expected `{bad}` to fail"
            );
        }
    }

    #[test]
    fn overlay_html_uses_emerald_border_escapes_label_and_places_pill_safely() {
        let req = FlashRequest::new(
            ScreenRect::new(100.0, 120.0, 320.0, 68.0).unwrap(),
            Some("WeChat <script> · 已接管"),
            3,
            1800,
        )
        .unwrap();
        let geom = compute_overlay_geometry(&req);
        assert!(geom.label_above);
        assert_eq!(geom.win_x, 100.0 - HALO_PAD);
        assert_eq!(geom.win_y, 120.0 - LABEL_TOP_PAD);

        let html = build_overlay_html(&req, &geom);
        assert!(html.contains("#00a884"));
        assert!(html.contains("WeChat &lt;script&gt; · 已接管"));
        assert!(!html.contains("<script>"));
        assert!(html.contains("emo-pill above"));
        assert!(html.contains("600ms ease-in-out 0s 3"));

        // Near top of screen -> pill falls inside so it never clips off-screen
        let top_req = FlashRequest::new(
            ScreenRect::new(20.0, 8.0, 320.0, 68.0).unwrap(),
            Some("Top"),
            2,
            400,
        )
        .unwrap();
        let top_geom = compute_overlay_geometry(&top_req);
        assert!(!top_geom.label_above);
        let top_html = build_overlay_html(&top_req, &top_geom);
        assert!(top_html.contains("emo-pill inside"));
    }
}
