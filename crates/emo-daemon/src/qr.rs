//! Channel-agnostic QR code rendering (SVG path + UTF-8 terminal half-blocks).
//! Uses the zero-dependency `qrcodegen` crate.

use qrcodegen::{QrCode, QrCodeEcc};
use serde::{Deserialize, Serialize};

use crate::DaemonError;

const MAX_QR_URL_BYTES: usize = 2048;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenderedQr {
    /// ViewBox dimension (modules + quiet zone border * 2).
    pub viewbox_size: i32,
    /// SVG `<path d="...">` data for dark modules (safe for XSS-free DOM construction).
    pub svg_path: String,
    /// Complete standalone `<svg>` markup.
    pub svg: String,
    /// Compact UTF-8 terminal QR code using Unicode half-block characters.
    pub terminal: String,
}

pub fn render_qr(content: &str) -> Result<RenderedQr, DaemonError> {
    if content.is_empty() || content.len() > MAX_QR_URL_BYTES {
        return Err(DaemonError::InvalidInput(format!(
            "QR content length must be 1..={MAX_QR_URL_BYTES} bytes"
        )));
    }
    let qr = QrCode::encode_text(content, QrCodeEcc::Medium)
        .map_err(|e| DaemonError::Plugin(format!("failed to encode QR code: {e}")))?;

    let size = qr.size();
    let border = 2i32;
    let viewbox_size = size + border * 2;

    let mut svg_path = String::new();
    for y in 0..size {
        for x in 0..size {
            if qr.get_module(x, y) {
                let px = x + border;
                let py = y + border;
                use std::fmt::Write as _;
                let _ = write!(svg_path, "M{px},{py}h1v1h-1z");
            }
        }
    }

    let svg = format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 {viewbox_size} {viewbox_size}\" shape-rendering=\"crispEdges\">\
         <rect width=\"100%\" height=\"100%\" fill=\"#ffffff\"/>\
         <path d=\"{svg_path}\" fill=\"#000000\"/>\
         </svg>"
    );

    // Compact UTF-8 half-block rendering (2 module rows per terminal line).
    // Dark terminal backgrounds expect dark=space or inverted? Standard terminal QR
    // uses white quiet zone (full block █) and dark modules (space), OR dark=██ on white.
    // Wait: on dark terminals (default for developers), light modules as `█` and dark
    // modules as ` ` gives high-contrast dark-on-light scannable QR codes!
    let mut terminal = String::new();
    let total = size + border * 2;
    let is_dark = |x: i32, y: i32| -> bool {
        let mx = x - border;
        let my = y - border;
        if mx < 0 || my < 0 || mx >= size || my >= size {
            false
        } else {
            qr.get_module(mx, my)
        }
    };
    let mut y = 0;
    while y < total {
        for x in 0..total {
            let top_light = !is_dark(x, y);
            let bot_light = if y + 1 < total {
                !is_dark(x, y + 1)
            } else {
                true
            };
            let ch = match (top_light, bot_light) {
                (true, true) => '█',
                (true, false) => '▀',
                (false, true) => '▄',
                (false, false) => ' ',
            };
            terminal.push(ch);
        }
        terminal.push('\n');
        y += 2;
    }

    Ok(RenderedQr {
        viewbox_size,
        svg_path,
        svg,
        terminal,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_svg_and_terminal_qr_generically() {
        let rendered = render_qr("https://example.invalid/auth/session-123").unwrap();
        assert!(rendered.viewbox_size >= 25);
        assert!(rendered.svg.starts_with("<svg "));
        assert!(rendered.svg.ends_with("</svg>"));
        assert!(!rendered.svg_path.is_empty());
        assert!(rendered.terminal.contains('█'));
        assert!(rendered.terminal.contains('\n'));
    }

    #[test]
    fn rejects_empty_qr_content() {
        assert!(render_qr("").is_err());
    }
}
