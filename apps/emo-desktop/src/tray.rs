//! Cross-platform native system tray / macOS menu bar icon for `emo-desktop`.
//!
//! Renders a crisp monochrome template "e" glyph programmatically in pure Rust
//! (zero external image files, zero Electron/Node) and manages the tray menu
//! and hide-to-tray window state machine.

use tray_icon::menu::{Menu, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

pub const TRAY_ICON_SIZE: u32 = 32;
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
        .with_icon_as_template(true)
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
    let rgba = render_tray_icon_rgba(TRAY_ICON_SIZE);
    Icon::from_rgba(rgba, TRAY_ICON_SIZE, TRAY_ICON_SIZE)
        .map_err(|e| format!("failed to build tray icon from RGBA buffer: {e}"))
}

/// Programmatically render a crisp monochrome template RGBA buffer of the
/// minimalist geometric lowercase `"e"` ring/glyph (zero external image files).
///
/// Each pixel uses monochrome black `(0, 0, 0, alpha)` so macOS renders it as a
/// native adaptive light/dark menu bar template image while preserving crisp
/// anti-aliased silhouette edges.
pub fn render_tray_icon_rgba(size: u32) -> Vec<u8> {
    let dim = size as usize;
    let mut buf = Vec::with_capacity(dim * dim * 4);
    if size == 0 {
        return buf;
    }

    let inv_half = 2.0_f64 / f64::from(size);
    let aa = 1.6_f64 / f64::from(size);

    for y in 0..size {
        let ny = (f64::from(y) + 0.5) * inv_half - 1.0;
        for x in 0..size {
            let nx = (f64::from(x) + 0.5) * inv_half - 1.0;
            let dist = sd_letter_e(nx, ny);
            let cov = 1.0 - smoothstep(-aa, aa, dist);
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

fn sd_segment(px: f64, py: f64, ax: f64, ay: f64, bx: f64, by: f64) -> f64 {
    let pax = px - ax;
    let pay = py - ay;
    let bax = bx - ax;
    let bay = by - ay;
    let denom = bax * bax + bay * bay;
    let h = if denom > 0.0 {
        clamp01((pax * bax + pay * bay) / denom)
    } else {
        0.0
    };
    (pax - bax * h).hypot(pay - bay * h)
}

/// Signed distance field for the minimalist geometric lowercase `"e"` ring +
/// crossbar in normalized `[-1, 1]` coordinates.
fn sd_letter_e(px: f64, py: f64) -> f64 {
    // Generously proportioned inside [-1, 1] with ~14% breathing margin so the
    // glyph stays bold and crisp at 18pt / 22px / 32px tray sizes.
    let r_mid = 0.62;
    let half_stroke = 0.14;
    let cx = 0.0;
    let cy = 0.02;
    let dx = px - cx;
    let dy = py - cy;
    let dist_c = dx.hypot(dy);
    let ang = dy.atan2(dx);

    // Open lower-right gap matching the emo brand "e" silhouette.
    let gap_start = 0.14;
    let gap_end = 0.90;
    let d_ring = if ang > gap_start && ang < gap_end {
        let d1 = (dx - r_mid * gap_start.cos()).hypot(dy - r_mid * gap_start.sin()) - half_stroke;
        let d2 = (dx - r_mid * gap_end.cos()).hypot(dy - r_mid * gap_end.sin()) - half_stroke;
        d1.min(d2)
    } else {
        (dist_c - r_mid).abs() - half_stroke
    };

    let bar_y = cy + 0.01;
    let d_bar =
        sd_segment(px, py, cx - r_mid + 0.02, bar_y, cx + r_mid, bar_y) - (half_stroke * 0.88);
    let d_outer_clip = dist_c - (r_mid + half_stroke);
    let d_bar_clipped = d_bar.max(d_outer_clip);

    d_ring.min(d_bar_clipped)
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
        }

        // Corners must be transparent (clean margin around glyph).
        assert_eq!(rgba[3], 0, "top-left corner should be transparent");
        assert_eq!(
            rgba[rgba.len() - 1],
            0,
            "bottom-right corner should be transparent"
        );
        // Glyph should occupy a healthy visible fraction of the 32x32 canvas.
        assert!(
            opaque_pixels >= 120,
            "expected substantial opaque glyph stroke, got {opaque_pixels}"
        );
        assert!(
            transparent_pixels >= 400,
            "expected clean transparent background, got {transparent_pixels}"
        );

        // Must construct a valid tray_icon::Icon cleanly.
        build_tray_icon().expect("valid RGBA tray icon");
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
