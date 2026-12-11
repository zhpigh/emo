//! Cross-platform native system tray / macOS menu bar icon for `emo-desktop`.
//!
//! Renders the official emo Plan-1 Flat 2D Swiss Interlock monochrome template
//! mark programmatically in pure Rust (zero external image files, zero
//! Electron/Node) with 4x4 supersampled exact signed-distance anti-aliasing,
//! and manages the tray menu and hide-to-tray window state machine.

use tray_icon::menu::{Menu, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

pub const TRAY_ICON_SIZE: u32 = 32;
#[cfg(any(test, not(target_os = "macos")))]
pub const WINDOW_ICON_SIZE: u32 = 64;
pub const TRAY_TOOLTIP: &str = "emo";
pub const TRAY_MENU_TOGGLE_LABEL: &str = "显示 / 隐藏 emo";
pub const TRAY_MENU_QUIT_LABEL: &str = "退出 emo";

pub const TRAY_MENU_TOGGLE_ID: &str = "emo.tray.toggle";
pub const TRAY_MENU_QUIT_ID: &str = "emo.tray.quit";
pub const APP_MENU_QUIT_ID: &str = "emo.app.quit";
pub const APP_MENU_CLOSE_ID: &str = "emo.app.close";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuAction {
    ToggleWindow,
    CloseWindow,
    Quit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    ToggleWindow,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowCommand {
    ShowAndFocus,
    HideToTray,
    Quit,
}

/// Pure window visibility & lifecycle state machine shared across tray clicks,
/// tray menu items, `Cmd+W`, red close button, Dock reopen, and `Cmd+Q`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrayWindowState {
    visible: bool,
    hide_on_close: bool,
}

impl TrayWindowState {
    pub fn new(hide_on_close: bool) -> Self {
        Self {
            visible: true,
            hide_on_close,
        }
    }

    #[cfg(test)]
    pub fn is_visible(&self) -> bool {
        self.visible
    }

    #[cfg(test)]
    pub fn hide_on_close(&self) -> bool {
        self.hide_on_close
    }

    pub fn on_window_close_requested(&mut self) -> WindowCommand {
        if self.hide_on_close {
            self.visible = false;
            WindowCommand::HideToTray
        } else {
            self.visible = false;
            WindowCommand::Quit
        }
    }

    pub fn on_close_shortcut(&mut self) -> WindowCommand {
        self.on_window_close_requested()
    }

    pub fn on_toggle_window(&mut self, os_visible: bool, os_minimized: bool) -> WindowCommand {
        if !self.visible || !os_visible || os_minimized {
            self.visible = true;
            WindowCommand::ShowAndFocus
        } else {
            self.visible = false;
            WindowCommand::HideToTray
        }
    }

    pub fn on_show_window(&mut self) -> WindowCommand {
        self.visible = true;
        WindowCommand::ShowAndFocus
    }

    pub fn on_quit_requested(&mut self) -> WindowCommand {
        self.visible = false;
        WindowCommand::Quit
    }
}

/// On macOS, closing the window via the red button or `Cmd+W` hides to the menu
/// bar tray unless `--smoke-exit-ms` is active (automated smoke tests must exit
/// cleanly without lingering).
pub const fn should_hide_on_close(is_macos: bool, smoke_exit_ms: Option<u64>) -> bool {
    is_macos && smoke_exit_ms.is_none()
}

pub fn classify_menu_id(id: &str) -> Option<MenuAction> {
    match id {
        TRAY_MENU_TOGGLE_ID => Some(MenuAction::ToggleWindow),
        TRAY_MENU_QUIT_ID | APP_MENU_QUIT_ID => Some(MenuAction::Quit),
        APP_MENU_CLOSE_ID => Some(MenuAction::CloseWindow),
        _ => None,
    }
}

pub fn classify_tray_event(event: &TrayIconEvent) -> Option<TrayAction> {
    match event {
        TrayIconEvent::Click {
            button: MouseButton::Left,
            button_state: MouseButtonState::Up,
            ..
        } => Some(TrayAction::ToggleWindow),
        _ => None,
    }
}

pub struct TrayHandle {
    _tray_icon: TrayIcon,
}

/// Create the native system tray / macOS menu bar icon and its context menu.
///
/// Must be called on the main event-loop thread once the loop has initialized
/// (`Event::NewEvents(StartCause::Init)`).
pub fn install_tray_icon() -> Result<TrayHandle, String> {
    let icon = build_tray_icon()?;
    let menu = build_tray_menu()?;

    let tray_icon = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .with_menu_on_right_click(true)
        .with_tooltip(TRAY_TOOLTIP)
        .with_icon(icon)
        .with_icon_as_template(cfg!(target_os = "macos"))
        .build()
        .map_err(|e| format!("failed to create system tray icon: {e}"))?;

    Ok(TrayHandle {
        _tray_icon: tray_icon,
    })
}

fn build_tray_menu() -> Result<Menu, String> {
    let toggle_item = MenuItem::with_id(TRAY_MENU_TOGGLE_ID, TRAY_MENU_TOGGLE_LABEL, true, None);
    let separator = PredefinedMenuItem::separator();
    let quit_item = MenuItem::with_id(TRAY_MENU_QUIT_ID, TRAY_MENU_QUIT_LABEL, true, None);

    Menu::with_items(&[&toggle_item, &separator, &quit_item])
        .map_err(|e| format!("failed to build system tray menu: {e}"))
}

pub fn build_tray_icon() -> Result<Icon, String> {
    #[cfg(target_os = "macos")]
    let rgba = render_tray_icon_rgba(TRAY_ICON_SIZE);
    #[cfg(not(target_os = "macos"))]
    let rgba = render_brand_icon_rgba(TRAY_ICON_SIZE);
    Icon::from_rgba(rgba, TRAY_ICON_SIZE, TRAY_ICON_SIZE)
        .map_err(|e| format!("failed to build tray icon from RGBA buffer: {e}"))
}

/// Build the native window/taskbar icon (64x64 full-color Plan-1 Swiss Interlock
/// squircle) for Windows and Linux desktop windows.
#[cfg(any(test, not(target_os = "macos")))]
pub fn build_window_icon() -> Result<tao::window::Icon, String> {
    let rgba = render_brand_icon_rgba(WINDOW_ICON_SIZE);
    tao::window::Icon::from_rgba(rgba, WINDOW_ICON_SIZE, WINDOW_ICON_SIZE)
        .map_err(|e| format!("failed to build window icon from RGBA buffer: {e}"))
}

/// Programmatically render the full-color official emo Plan-1 Flat 2D Swiss
/// Interlock icon (`#111417` obsidian continuous squircle + `#FFFFFF` upper-left
/// interlocking U-hook + `#10B981` lower-right interlocking U-hook) with 4x4
/// supersampled signed-distance anti-aliasing (zero external image assets).
///
/// Matches `assets/emo-logo.svg` and `scripts/package-desktop-app.sh` 1:1.
#[cfg(any(test, not(target_os = "macos")))]
pub fn render_brand_icon_rgba(size: u32) -> Vec<u8> {
    const SQ_FRAC: f64 = 824.0 / 1024.0;
    const SQ_N: f64 = 5.4;
    const STROKE_FRAC: f64 = 0.080;
    const GAP_FRAC: f64 = 0.060;
    const U_OUT_RATIO: f64 = 1.24;
    const SUBPIXEL_OFFSETS: [f64; 4] = [-0.375, -0.125, 0.125, 0.375];

    const BG_R: f64 = 17.0;
    const BG_G: f64 = 20.0;
    const BG_B: f64 = 23.0;
    const W_R: f64 = 255.0;
    const W_G: f64 = 255.0;
    const W_B: f64 = 255.0;
    const E_R: f64 = 16.0;
    const E_G: f64 = 185.0;
    const E_B: f64 = 129.0;

    let dim = size as usize;
    let mut buf = Vec::with_capacity(dim * dim * 4);
    if size == 0 {
        return buf;
    }

    let sz = f64::from(size);
    let sq_w = sz * SQ_FRAC;
    let half_a = sq_w * 0.5;
    let center = sz * 0.5;
    let stroke = STROKE_FRAC * sq_w;
    let gap = GAP_FRAC * sq_w;
    let h = (stroke + gap) * 0.5;
    let hs = stroke * 0.5;
    let u_out = U_OUT_RATIO * h;
    let aa = 0.25_f64;

    for y in 0..size {
        let by = (f64::from(y) + 0.5) - center;
        for x in 0..size {
            let bx = (f64::from(x) + 0.5) - center;
            if bx.abs() > half_a + 1.5 || by.abs() > half_a + 1.5 {
                buf.extend_from_slice(&[0, 0, 0, 0]);
                continue;
            }
            let mut sr = 0.0_f64;
            let mut sg = 0.0_f64;
            let mut sb = 0.0_f64;
            let mut sa = 0.0_f64;
            for &oy in &SUBPIXEL_OFFSETS {
                let dy = by + oy;
                for &ox in &SUBPIXEL_OFFSETS {
                    let dx = bx + ox;
                    let d_sq = sd_squircle(dx, dy, half_a, SQ_N);
                    let a_bg = 1.0 - smoothstep(-aa, aa, d_sq);
                    if a_bg <= 0.0005 {
                        continue;
                    }
                    let u = (dx - dy) * std::f64::consts::FRAC_1_SQRT_2;
                    let v = (dx + dy) * std::f64::consts::FRAC_1_SQRT_2;
                    let dw = sd_hook_scaled(u, v, h, hs, u_out);
                    let dg = sd_hook_scaled(-u, -v, h, hs, u_out);
                    let cw = 1.0 - smoothstep(-aa, aa, dw);
                    let cg = 1.0 - smoothstep(-aa, aa, dg);
                    let mut r = BG_R;
                    let mut g = BG_G;
                    let mut b = BG_B;
                    if cw > 0.0 {
                        r = r * (1.0 - cw) + W_R * cw;
                        g = g * (1.0 - cw) + W_G * cw;
                        b = b * (1.0 - cw) + W_B * cw;
                    }
                    if cg > 0.0 {
                        r = r * (1.0 - cg) + E_R * cg;
                        g = g * (1.0 - cg) + E_G * cg;
                        b = b * (1.0 - cg) + E_B * cg;
                    }
                    sr += r * a_bg;
                    sg += g * a_bg;
                    sb += b * a_bg;
                    sa += a_bg;
                }
            }
            let alpha_norm = sa / 16.0;
            if alpha_norm <= 0.0005 {
                buf.extend_from_slice(&[0, 0, 0, 0]);
            } else {
                let inv = 1.0 / sa;
                buf.extend_from_slice(&[
                    (sr * inv).round().clamp(0.0, 255.0) as u8,
                    (sg * inv).round().clamp(0.0, 255.0) as u8,
                    (sb * inv).round().clamp(0.0, 255.0) as u8,
                    (alpha_norm * 255.0).round().clamp(0.0, 255.0) as u8,
                ]);
            }
        }
    }

    buf
}

#[cfg(any(test, not(target_os = "macos")))]
fn sd_squircle(dx: f64, dy: f64, half_a: f64, n: f64) -> f64 {
    let ax = dx.abs() / half_a;
    let ay = dy.abs() / half_a;
    if ax == 0.0 && ay == 0.0 {
        return -half_a;
    }
    let ax_n1 = ax.powf(n - 1.0);
    let ay_n1 = ay.powf(n - 1.0);
    let f = ax_n1 * ax + ay_n1 * ay - 1.0;
    let g = (n / half_a) * ax_n1.hypot(ay_n1);
    if g > 1e-12 { f / g } else { -half_a }
}

#[cfg(any(test, not(target_os = "macos")))]
fn sd_hook_scaled(u: f64, v: f64, h: f64, hs: f64, u_out: f64) -> f64 {
    let du_outer = u - u.clamp(-h, u_out);
    let d_outer = du_outer.hypot(v + 3.0 * h);
    let du_inner = u - u.clamp(-h, h);
    let d_inner = du_inner.hypot(v - h);
    let mut d = d_outer.min(d_inner);
    if u <= -h {
        let d_arc = ((u + h).hypot(v + h) - 2.0 * h).abs();
        d = d.min(d_arc);
    }
    d - hs
}

/// Programmatically render a crisp monochrome template RGBA buffer of the
/// official emo Plan-1 Flat 2D Swiss Interlock mark (zero external image files).
///
/// Uses exact Euclidean signed distance fields for the two 180-degree
/// rotationally symmetric 45-degree interlocking U-arcs (matching
/// `assets/emo-logo-template.svg`) with 4x4 supersampled anti-aliasing so the
/// central S-channel negative-space gap stays razor-sharp at 16pt / 32px.
///
/// Each pixel uses monochrome black `(0, 0, 0, alpha)` so macOS renders it as a
/// native adaptive light/dark menu bar template image (`isTemplate = true`).
#[cfg(any(test, target_os = "macos"))]
pub fn render_tray_icon_rgba(size: u32) -> Vec<u8> {
    let dim = size as usize;
    let mut buf = Vec::with_capacity(dim * dim * 4);
    if size == 0 {
        return buf;
    }

    const SUBPIXEL_OFFSETS: [f64; 4] = [-0.375, -0.125, 0.125, 0.375];
    let inv_half = 2.0_f64 / f64::from(size);
    let sub_aa = 0.25_f64 * inv_half;

    for y in 0..size {
        let base_y = f64::from(y) + 0.5;
        for x in 0..size {
            let base_x = f64::from(x) + 0.5;
            let mut cov_sum = 0.0_f64;
            for &oy in &SUBPIXEL_OFFSETS {
                let ny = (base_y + oy) * inv_half - 1.0;
                for &ox in &SUBPIXEL_OFFSETS {
                    let nx = (base_x + ox) * inv_half - 1.0;
                    let dist = sd_interlock_mark(nx, ny);
                    cov_sum += 1.0 - smoothstep(-sub_aa, sub_aa, dist);
                }
            }
            let cov = cov_sum / 16.0;
            let alpha = (cov * 255.0).round().clamp(0.0, 255.0) as u8;
            buf.extend_from_slice(&[0, 0, 0, alpha]);
        }
    }

    buf
}

fn clamp01(x: f64) -> f64 {
    x.clamp(0.0, 1.0)
}

fn smoothstep(edge0: f64, edge1: f64, x: f64) -> f64 {
    let t = clamp01((x - edge0) / (edge1 - edge0));
    t * t * (3.0 - 2.0 * t)
}

/// Exact Euclidean signed distance field for one interlocking U-hook in
/// 45-degree rotated `(u, v)` coordinates (`+u` points NE, `+v` points SE).
///
/// Scaled for refined macOS menu bar optical balance (~5px transparent margin
/// on all four sides of the 32x32 @2x canvas, matching native Wi-Fi / Control
/// Center icon height) and synchronized with `assets/emo-logo-template.svg`
/// (`viewBox="0 0 64 64"`, `stroke = 5.36`, `gap = 5.74`, `half_pitch = 5.55`,
/// `u_out = 1.24 * half_pitch`).
#[cfg(any(test, target_os = "macos"))]
fn sd_interlock_hook(u: f64, v: f64) -> f64 {
    const HALF_PITCH: f64 = 5.55 / 32.0; // 0.1734375 in [-1, 1]
    const HALF_STROKE: f64 = 2.68 / 32.0; // 0.08375 in [-1, 1]
    const U_OUT: f64 = 1.24 * HALF_PITCH;

    // Outer straight arm: (-H, -3H) -> (+U_OUT, -3H)
    let du_outer = u - u.clamp(-HALF_PITCH, U_OUT);
    let d_outer = du_outer.hypot(v + 3.0 * HALF_PITCH);

    // Inner straight arm: (-H, +H) -> (+H, +H)
    let du_inner = u - u.clamp(-HALF_PITCH, HALF_PITCH);
    let d_inner = du_inner.hypot(v - HALF_PITCH);

    let mut d = d_outer.min(d_inner);

    // Semicircular U-bend centered at (-H, -H), radius 2H on half-plane u <= -H.
    if u <= -HALF_PITCH {
        let d_arc = ((u + HALF_PITCH).hypot(v + HALF_PITCH) - 2.0 * HALF_PITCH).abs();
        d = d.min(d_arc);
    }

    d - HALF_STROKE
}

/// Signed distance field for the complete 180-degree rotationally symmetric
/// Plan-1 Swiss Interlock mark in normalized `[-1, 1]` coordinates.
#[cfg(any(test, target_os = "macos"))]
fn sd_interlock_mark(px: f64, py: f64) -> f64 {
    use std::f64::consts::FRAC_1_SQRT_2;

    let u = (px - py) * FRAC_1_SQRT_2;
    let v = (px + py) * FRAC_1_SQRT_2;
    sd_interlock_hook(u, v).min(sd_interlock_hook(-u, -v))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tray_icon::{Rect, TrayIconId, dpi::PhysicalPosition};

    #[test]
    fn renders_crisp_monochrome_32x32_template_icon() {
        let rgba = render_tray_icon_rgba(TRAY_ICON_SIZE);
        assert_eq!(rgba.len(), (TRAY_ICON_SIZE * TRAY_ICON_SIZE * 4) as usize);

        let mut opaque_pixels = 0usize;
        let mut visible_pixels = 0usize;
        let mut transparent_pixels = 0usize;
        let (pixels, remainder) = rgba.as_chunks::<4>();
        assert!(remainder.is_empty());
        for px in pixels {
            // Monochrome template buffer: RGB is strictly (0, 0, 0).
            assert_eq!(&px[..3], &[0, 0, 0]);
            if px[3] == 255 {
                opaque_pixels += 1;
            } else if px[3] == 0 {
                transparent_pixels += 1;
            }
            if px[3] >= 128 {
                visible_pixels += 1;
            }
        }

        // Corners must be transparent (clean margin around glyph).
        assert_eq!(rgba[3], 0, "top-left corner should be transparent");
        assert_eq!(
            rgba[rgba.len() - 1],
            0,
            "bottom-right corner should be transparent"
        );
        // Glyph should occupy a refined visible fraction of the 32x32 canvas
        // with ~5px optical padding matching native macOS menu bar icons.
        assert!(
            opaque_pixels >= 60 && visible_pixels >= 120,
            "expected substantial glyph stroke, got opaque={opaque_pixels} visible={visible_pixels}"
        );
        assert!(
            transparent_pixels >= 400,
            "expected clean transparent background, got {transparent_pixels}"
        );

        // Must construct a valid tray_icon::Icon cleanly.
        build_tray_icon().expect("valid RGBA tray icon");
    }

    #[test]
    fn renders_full_color_plan1_brand_icon_for_windows_and_linux() {
        let rgba = render_brand_icon_rgba(WINDOW_ICON_SIZE);
        assert_eq!(
            rgba.len(),
            (WINDOW_ICON_SIZE * WINDOW_ICON_SIZE * 4) as usize
        );

        let mut obsidian = 0usize;
        let mut white_hook = 0usize;
        let mut emerald_hook = 0usize;
        let (pixels, remainder) = rgba.as_chunks::<4>();
        assert!(remainder.is_empty());
        for px in pixels {
            if px[3] == 255 {
                if px[0] == 17 && px[1] == 20 && px[2] == 23 {
                    obsidian += 1;
                } else if px[0] >= 245 && px[1] >= 245 && px[2] >= 245 {
                    white_hook += 1;
                } else if px[1] >= 175 && px[2] >= 120 && px[0] <= 30 {
                    emerald_hook += 1;
                }
            }
        }

        // Corners outside the continuous squircle stay transparent.
        assert_eq!(rgba[3], 0, "top-left corner must be transparent");
        assert_eq!(
            rgba[rgba.len() - 1],
            0,
            "bottom-right corner must be transparent"
        );
        assert!(
            obsidian >= 1000,
            "expected solid #111417 squircle body, got {obsidian}"
        );
        assert!(
            white_hook >= 80,
            "expected crisp #FFFFFF upper-left hook, got {white_hook}"
        );
        assert!(
            emerald_hook >= 80,
            "expected crisp #10B981 lower-right hook, got {emerald_hook}"
        );

        build_window_icon().expect("valid tao window icon");
    }

    #[test]
    fn interlock_template_icon_is_180_degree_symmetric_with_clear_center_channel() {
        let size = TRAY_ICON_SIZE as usize;
        let rgba = render_tray_icon_rgba(TRAY_ICON_SIZE);
        let alpha_at = |x: usize, y: usize| rgba[(y * size + x) * 4 + 3];

        // Exact 180-degree rotational symmetry around the canvas center.
        for y in 0..size {
            for x in 0..size {
                assert_eq!(
                    alpha_at(x, y),
                    alpha_at(size - 1 - x, size - 1 - y),
                    "expected exact 180-deg rotational symmetry at ({x}, {y})"
                );
            }
        }

        // Center 2x2 pixels sit inside the negative-space S-channel between
        // the two parallel interlocking arms and must remain completely open.
        for &(cx, cy) in &[(15, 15), (16, 15), (15, 16), (16, 16)] {
            assert_eq!(
                alpha_at(cx, cy),
                0,
                "expected clear negative-space S-channel at center pixel ({cx}, {cy})"
            );
        }

        // Outer 4px optical margins stay transparent (zero clipping & refined macOS menu bar scale).
        for m in 0..4 {
            for i in 0..size {
                assert_eq!(alpha_at(i, m), 0, "top margin clipped at ({i}, {m})");
                assert_eq!(
                    alpha_at(i, size - 1 - m),
                    0,
                    "bottom margin clipped at ({i}, {})",
                    size - 1 - m
                );
                assert_eq!(alpha_at(m, i), 0, "left margin clipped at ({m}, {i})");
                assert_eq!(
                    alpha_at(size - 1 - m, i),
                    0,
                    "right margin clipped at ({}, {i})",
                    size - 1 - m
                );
            }
        }
    }

    #[test]
    fn classifies_tray_and_app_menu_ids() {
        assert_eq!(
            classify_menu_id(TRAY_MENU_TOGGLE_ID),
            Some(MenuAction::ToggleWindow)
        );
        assert_eq!(classify_menu_id(TRAY_MENU_QUIT_ID), Some(MenuAction::Quit));
        assert_eq!(classify_menu_id(APP_MENU_QUIT_ID), Some(MenuAction::Quit));
        assert_eq!(
            classify_menu_id(APP_MENU_CLOSE_ID),
            Some(MenuAction::CloseWindow)
        );
        assert_eq!(classify_menu_id("unknown.menu.id"), None);
    }

    #[test]
    fn classifies_tray_click_events_without_double_firing() {
        let id = TrayIconId::new("emo-tray");
        let pos = PhysicalPosition::new(10.0, 10.0);
        let rect = Rect::default();

        // Left button release triggers a single clean toggle.
        let left_up = TrayIconEvent::Click {
            id: id.clone(),
            position: pos,
            rect,
            button: MouseButton::Left,
            button_state: MouseButtonState::Up,
        };
        assert_eq!(
            classify_tray_event(&left_up),
            Some(TrayAction::ToggleWindow)
        );

        // Left down, right click, middle click, and hover events do not toggle.
        let left_down = TrayIconEvent::Click {
            id: id.clone(),
            position: pos,
            rect,
            button: MouseButton::Left,
            button_state: MouseButtonState::Down,
        };
        assert_eq!(classify_tray_event(&left_down), None);

        let right_up = TrayIconEvent::Click {
            id: id.clone(),
            position: pos,
            rect,
            button: MouseButton::Right,
            button_state: MouseButtonState::Up,
        };
        assert_eq!(classify_tray_event(&right_up), None);

        let enter = TrayIconEvent::Enter {
            id,
            position: pos,
            rect,
        };
        assert_eq!(classify_tray_event(&enter), None);
    }

    #[test]
    fn hide_on_close_policy_respects_platform_and_smoke_mode() {
        assert!(should_hide_on_close(true, None));
        assert!(!should_hide_on_close(true, Some(400)));
        assert!(!should_hide_on_close(false, None));
        assert!(!should_hide_on_close(false, Some(400)));
    }

    #[test]
    fn macos_state_machine_hides_on_close_and_toggles_cleanly() {
        let mut state = TrayWindowState::new(should_hide_on_close(true, None));
        assert!(state.is_visible());
        assert!(state.hide_on_close());

        // Red close button hides to tray on macOS.
        assert_eq!(state.on_window_close_requested(), WindowCommand::HideToTray);
        assert!(!state.is_visible());

        // Clicking tray icon restores and focuses.
        assert_eq!(
            state.on_toggle_window(false, false),
            WindowCommand::ShowAndFocus
        );
        assert!(state.is_visible());

        // Clicking tray icon again while visible hides to tray.
        assert_eq!(
            state.on_toggle_window(true, false),
            WindowCommand::HideToTray
        );
        assert!(!state.is_visible());

        // Dock reopen shows and focuses.
        assert_eq!(state.on_show_window(), WindowCommand::ShowAndFocus);
        assert!(state.is_visible());

        // Cmd+W hides to tray on macOS.
        assert_eq!(state.on_close_shortcut(), WindowCommand::HideToTray);
        assert!(!state.is_visible());

        // Minimized or OS-hidden window restores on toggle instead of hiding.
        state.on_show_window();
        assert_eq!(
            state.on_toggle_window(true, true),
            WindowCommand::ShowAndFocus
        );
        assert_eq!(
            state.on_toggle_window(false, false),
            WindowCommand::ShowAndFocus
        );

        // Cmd+Q / "退出 emo" always quits cleanly even when hidden.
        assert_eq!(state.on_window_close_requested(), WindowCommand::HideToTray);
        assert_eq!(state.on_quit_requested(), WindowCommand::Quit);
        assert!(!state.is_visible());
    }

    #[test]
    fn smoke_mode_and_non_macos_quit_on_close_and_shortcut() {
        let mut mac_smoke = TrayWindowState::new(should_hide_on_close(true, Some(400)));
        assert_eq!(mac_smoke.on_window_close_requested(), WindowCommand::Quit);
        assert_eq!(mac_smoke.on_close_shortcut(), WindowCommand::Quit);

        let mut linux = TrayWindowState::new(should_hide_on_close(false, None));
        assert_eq!(
            linux.on_toggle_window(true, false),
            WindowCommand::HideToTray
        );
        assert_eq!(
            linux.on_toggle_window(false, false),
            WindowCommand::ShowAndFocus
        );
        assert_eq!(linux.on_window_close_requested(), WindowCommand::Quit);
        assert_eq!(linux.on_quit_requested(), WindowCommand::Quit);
    }
}
