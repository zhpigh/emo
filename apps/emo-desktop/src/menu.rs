//! Native macOS application menu bar (App, File, Edit, Window).
//!
//! Predefined Edit items (`Undo`, `Redo`, `Cut`, `Copy`, `Paste`, `Select All`)
//! route directly through AppKit's responder chain so WKWebView shortcuts work
//! natively. `Quit` (Cmd+Q) and `Close Window` (Cmd+W) use explicit menu items
//! dispatched into the `tao` event loop so the child `emo ui` process is always
//! terminated cleanly before exit.

use muda::accelerator::{Accelerator, Code, Modifiers};
use muda::{AboutMetadata, Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem, Submenu};
use tao::event_loop::EventLoopProxy;

use crate::UserEvent;

pub struct MacMenu {
    _menu: Menu,
}

pub fn install_macos_menu(proxy: EventLoopProxy<UserEvent>) -> Result<MacMenu, String> {
    let quit_item = MenuItem::new(
        "Quit emo",
        true,
        Some(Accelerator::new(Some(Modifiers::META), Code::KeyQ)),
    );
    let close_item = MenuItem::new(
        "Close Window",
        true,
        Some(Accelerator::new(Some(Modifiers::META), Code::KeyW)),
    );

    let quit_id: MenuId = quit_item.id().clone();
    let close_id: MenuId = close_item.id().clone();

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

    MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
        if event.id == quit_id || event.id == close_id {
            let _ = proxy.send_event(UserEvent::Shutdown);
        }
    }));

    Ok(MacMenu { _menu: menu })
}
