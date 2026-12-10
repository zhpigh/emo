//! Native macOS application menu bar (App, File, Edit, Window).
//!
//! Predefined Edit items (`Undo`, `Redo`, `Cut`, `Copy`, `Paste`, `Select All`)
//! route directly through AppKit's responder chain so WKWebView shortcuts work
//! natively. `Quit` (Cmd+Q) and `Close Window` (Cmd+W) use explicit menu IDs
//! handled by the unified `MenuEvent` dispatcher in `main.rs` so `Cmd+W` hides
//! to tray (or exits in smoke mode) while `Cmd+Q` always terminates the child
//! `emo ui` process cleanly before exit.

use tray_icon::menu::accelerator::{Accelerator, Code, Modifiers};
use tray_icon::menu::{AboutMetadata, Menu, MenuItem, PredefinedMenuItem, Submenu};

use crate::tray::{APP_MENU_CLOSE_ID, APP_MENU_QUIT_ID};

pub struct MacMenu {
    _menu: Menu,
}

pub fn install_macos_menu() -> Result<MacMenu, String> {
    let quit_item = MenuItem::with_id(
        APP_MENU_QUIT_ID,
        "Quit emo",
        true,
        Some(Accelerator::new(Some(Modifiers::META), Code::KeyQ)),
    );
    let close_item = MenuItem::with_id(
        APP_MENU_CLOSE_ID,
        "Close Window",
        true,
        Some(Accelerator::new(Some(Modifiers::META), Code::KeyW)),
    );

    let about_meta = AboutMetadata {
        name: Some("emo".to_string()),
        version: Some(env!("CARGO_PKG_VERSION").to_string()),
        comments: Some("Local-first, zero-message-storage AI messaging plane".to_string()),
        ..Default::default()
    };

    let app_menu = Submenu::with_items(
        "emo",
        true,
        &[
            &PredefinedMenuItem::about(Some("About emo"), Some(about_meta)),
            &PredefinedMenuItem::separator(),
            &PredefinedMenuItem::hide(Some("Hide emo")),
            &PredefinedMenuItem::hide_others(Some("Hide Others")),
            &PredefinedMenuItem::show_all(Some("Show All")),
            &PredefinedMenuItem::separator(),
            &quit_item,
        ],
    )
    .map_err(|e| format!("failed to build macOS App menu: {e}"))?;

    let file_menu = Submenu::with_items("File", true, &[&close_item])
        .map_err(|e| format!("failed to build macOS File menu: {e}"))?;

    let edit_menu = Submenu::with_items(
        "Edit",
        true,
        &[
            &PredefinedMenuItem::undo(None),
            &PredefinedMenuItem::redo(None),
            &PredefinedMenuItem::separator(),
            &PredefinedMenuItem::cut(None),
            &PredefinedMenuItem::copy(None),
            &PredefinedMenuItem::paste(None),
            &PredefinedMenuItem::select_all(None),
        ],
    )
    .map_err(|e| format!("failed to build macOS Edit menu: {e}"))?;

    let window_menu = Submenu::with_items(
        "Window",
        true,
        &[
            &PredefinedMenuItem::minimize(None),
            &PredefinedMenuItem::maximize(None),
            &PredefinedMenuItem::separator(),
            &PredefinedMenuItem::fullscreen(None),
        ],
    )
    .map_err(|e| format!("failed to build macOS Window menu: {e}"))?;

    let menu = Menu::with_items(&[&app_menu, &file_menu, &edit_menu, &window_menu])
        .map_err(|e| format!("failed to construct macOS menu bar: {e}"))?;

    menu.init_for_nsapp();

    Ok(MacMenu { _menu: menu })
}
