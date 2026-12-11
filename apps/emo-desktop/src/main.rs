//! `emo-desktop` — ultra-lightweight, zero-Electron, cross-platform standalone
//! native window host for `emo` (`tao` + `wry`).

mod cli;
mod desktop_js;
mod json;
mod lifecycle;
#[cfg(target_os = "macos")]
mod menu;
mod overlay;
mod permissions;
mod security;
mod tray;

use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use tao::dpi::LogicalSize;
use tao::event::{Event, StartCause, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tao::window::{Window, WindowBuilder};
use tray_icon::TrayIconEvent;
use tray_icon::menu::MenuEvent;
use wry::{NewWindowResponse, WebViewBuilder};

use crate::cli::{CliAction, LaunchOptions, parse_args, usage_text};
use crate::desktop_js::{build_init_script, current_platform, uses_native_titlebar};
use crate::lifecycle::{
    DEFAULT_UI_STARTUP_TIMEOUT, DesktopInstanceLock, UiChildGuard, ensure_daemon_running,
    resolve_emo_binary, resolve_emo_home, spawn_emo_ui, stop_daemon_best_effort,
};
use crate::overlay::{ActiveOverlay, FlashRequest, parse_ipc_flash_message, spawn_overlay};
use crate::permissions::{
    DesktopIpcRequest, check_permissions, parse_desktop_ipc_message, request_accessibility,
    request_screen_recording, spawn_detached_relaunch,
};
use crate::security::{
    AllowedOrigin, NavigationDecision, classify_navigation, open_external_url,
    parse_loopback_origin,
};
#[cfg(not(target_os = "macos"))]
use crate::tray::build_window_icon;
use crate::tray::{
    MenuAction, TrayAction, TrayHandle, TrayWindowState, WindowCommand, classify_menu_id,
    classify_tray_event, install_tray_icon, should_hide_on_close,
};

const OVERLAY_DISMISS_BUFFER_MS: u64 = 80;

#[derive(Debug, Clone)]
pub enum UserEvent {
    Shutdown,
    ToggleWindow,
    CloseWindow,
    DragWindow,
    ToggleMaximize,
    FlashRect(FlashRequest),
    ClearOverlay(u64),
    CheckPermissions(u64),
    RequestScreenRecording(u64),
    RequestAccessibility(u64),
    RelaunchApp(u64),
}

fn shutdown_child(shared: &Arc<Mutex<Option<UiChildGuard>>>) {
    if let Ok(mut slot) = shared.lock()
        && let Some(mut guard) = slot.take()
    {
        guard.terminate();
    }
}

fn apply_window_command(
    command: WindowCommand,
    window: &Window,
    active_overlay: &mut Option<ActiveOverlay>,
    tray_handle: &mut Option<TrayHandle>,
    instance_lock: &mut Option<DesktopInstanceLock>,
    loop_child: &Arc<Mutex<Option<UiChildGuard>>>,
    control_flow: &mut ControlFlow,
) {
    match command {
        WindowCommand::ShowAndFocus => {
            if window.is_minimized() {
                window.set_minimized(false);
            }
            window.set_visible(true);
            window.set_focus();
        }
        WindowCommand::HideToTray => {
            if let Some(ov) = active_overlay.take() {
                ov.dismiss();
            }
            window.set_visible(false);
        }
        WindowCommand::Quit => {
            if let Some(ov) = active_overlay.take() {
                ov.dismiss();
            }
            tray_handle.take();
            shutdown_child(loop_child);
            instance_lock.take();
            *control_flow = ControlFlow::Exit;
        }
    }
}

fn resolve_ipc_js(webview: &wry::WebView, req_id: u64, payload_json: &str) {
    if req_id == 0 {
        return;
    }
    let script = format!(
        "window.__EMO_DESKTOP_RESOLVE__ && window.__EMO_DESKTOP_RESOLVE__({req_id}, {payload_json});"
    );
    let _ = webview.evaluate_script(&script);
}

fn main() -> ExitCode {
    let action = match parse_args(std::env::args()) {
        Ok(a) => a,
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::from(2);
        }
    };

    match action {
        CliAction::PrintVersion => {
            println!("emo-desktop {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        CliAction::PrintHelp => {
            print!("{}", usage_text());
            ExitCode::SUCCESS
        }
        CliAction::Run(opts) => match run_app(opts) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("error: {err}");
                ExitCode::FAILURE
            }
        },
        CliAction::FlashOverlay(req) => match run_flash_overlay(req) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("error: {err}");
                ExitCode::FAILURE
            }
        },
    }
}

fn run_flash_overlay(req: FlashRequest) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    let mut event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    #[cfg(not(target_os = "macos"))]
    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();

    #[cfg(target_os = "macos")]
    {
        use tao::platform::macos::{ActivationPolicy, EventLoopExtMacOS};
        // Never steal foreground focus or appear in the Dock during CLI flash-rect mode.
        event_loop.set_activation_policy(ActivationPolicy::Accessory);
    }

    let proxy = event_loop.create_proxy();
    {
        let signal_proxy = proxy.clone();
        let _ = ctrlc::set_handler(move || {
            let _ = signal_proxy.send_event(UserEvent::Shutdown);
        });
    }

    let mut active_overlay = Some(spawn_overlay(&event_loop, &req, 1)?);

    let done_proxy = proxy.clone();
    let sleep_ms = req.duration_ms.saturating_add(OVERLAY_DISMISS_BUFFER_MS);
    thread::spawn(move || {
        thread::sleep(Duration::from_millis(sleep_ms));
        let _ = done_proxy.send_event(UserEvent::ClearOverlay(1));
    });

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;

        match event {
            Event::UserEvent(UserEvent::ClearOverlay(1))
            | Event::UserEvent(UserEvent::Shutdown) => {
                if let Some(ov) = active_overlay.take() {
                    ov.dismiss();
                }
                *control_flow = ControlFlow::Exit;
            }
            Event::LoopDestroyed => {
                if let Some(ov) = active_overlay.take() {
                    ov.dismiss();
                }
            }
            _ => {}
        }
    });
}

fn run_app(opts: LaunchOptions) -> Result<(), String> {
    // Enforce single-instance desktop window via non-blocking file lock on
    // `$EMO_HOME/run/desktop.lock` unless running short-lived smoke mode.
    let mut instance_lock = if opts.smoke_exit_ms.is_none() {
        match DesktopInstanceLock::try_acquire(&resolve_emo_home())? {
            Some(lock) => Some(lock),
            None => {
                eprintln!("emo-desktop is already running; skipping duplicate window");
                return Ok(());
            }
        }
    } else {
        None
    };

    let (target_url, allowed_origin, child_guard, resolved_emo_bin): (
        String,
        AllowedOrigin,
        Option<UiChildGuard>,
        Option<std::path::PathBuf>,
    ) = match opts.url.clone() {
        Some(url) => {
            let origin = parse_loopback_origin(&url)?;
            (url, origin, None, resolve_emo_binary().ok())
        }
        None => {
            let emo_bin = resolve_emo_binary()?;
            ensure_daemon_running(&emo_bin)?;
            let (url, origin, guard) = spawn_emo_ui(&emo_bin, DEFAULT_UI_STARTUP_TIMEOUT)?;
            (url, origin, Some(guard), Some(emo_bin))
        }
    };

    let shared_child = Arc::new(Mutex::new(child_guard));

    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();

    // Ensure Ctrl-C / SIGTERM cleanly terminates the child `emo ui` and exits.
    {
        let signal_child = Arc::clone(&shared_child);
        let signal_proxy = proxy.clone();
        let _ = ctrlc::set_handler(move || {
            shutdown_child(&signal_child);
            let _ = signal_proxy.send_event(UserEvent::Shutdown);
        });
    }

    #[cfg(target_os = "macos")]
    let _mac_menu = menu::install_macos_menu()?;

    // Single unified MenuEvent handler covering both the macOS app menu and
    // the cross-platform system tray context menu.
    {
        let menu_proxy = proxy.clone();
        MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
            match classify_menu_id(event.id.as_ref()) {
                Some(MenuAction::ToggleWindow) => {
                    let _ = menu_proxy.send_event(UserEvent::ToggleWindow);
                }
                Some(MenuAction::CloseWindow) => {
                    let _ = menu_proxy.send_event(UserEvent::CloseWindow);
                }
                Some(MenuAction::Quit) => {
                    let _ = menu_proxy.send_event(UserEvent::Shutdown);
                }
                None => {}
            }
        }));
    }

    // Forward left-clicks on the system tray / menu bar icon to toggle the window.
    {
        let tray_proxy = proxy.clone();
        TrayIconEvent::set_event_handler(Some(move |event| {
            if matches!(classify_tray_event(&event), Some(TrayAction::ToggleWindow)) {
                let _ = tray_proxy.send_event(UserEvent::ToggleWindow);
            }
        }));
    }

    let (min_w, min_h) = opts.effective_min_size();
    let window_builder = WindowBuilder::new()
        .with_title(&opts.title)
        .with_inner_size(LogicalSize::new(
            f64::from(opts.width),
            f64::from(opts.height),
        ))
        .with_min_inner_size(LogicalSize::new(f64::from(min_w), f64::from(min_h)));

    #[cfg(target_os = "macos")]
    let window_builder = {
        use tao::platform::macos::WindowBuilderExtMacOS;
        window_builder
            .with_titlebar_transparent(true)
            .with_fullsize_content_view(true)
            .with_title_hidden(true)
    };

    #[cfg(not(target_os = "macos"))]
    let window_builder = window_builder
        .with_decorations(true)
        .with_window_icon(build_window_icon().ok());

    let window = window_builder.build(&event_loop).map_err(|e| {
        shutdown_child(&shared_child);
        format!("failed to create native window: {e}")
    })?;

    let init_script = build_init_script(
        current_platform(),
        uses_native_titlebar(),
        env!("CARGO_PKG_VERSION"),
    );

    let nav_origin = allowed_origin;
    let popup_origin = allowed_origin;
    let ipc_origin = allowed_origin;
    let ipc_proxy = proxy.clone();
    let webview_builder = WebViewBuilder::new()
        .with_url(&target_url)
        .with_accept_first_mouse(true)
        .with_initialization_script(init_script)
        .with_ipc_handler(move |req| {
            // Fail closed: only accept IPC messages from the exact bound loopback origin.
            let origin_uri = req.uri().to_string();
            if classify_navigation(&origin_uri, &ipc_origin) != NavigationDecision::AllowInWebView {
                return;
            }
            if let Ok(Some(flash_req)) = parse_ipc_flash_message(req.body()) {
                let _ = ipc_proxy.send_event(UserEvent::FlashRect(flash_req));
                return;
            }
            if let Some(desktop_req) = parse_desktop_ipc_message(req.body()) {
                let ev = match desktop_req {
                    DesktopIpcRequest::CheckPermissions { req_id } => {
                        UserEvent::CheckPermissions(req_id)
                    }
                    DesktopIpcRequest::RequestScreenRecording { req_id } => {
                        UserEvent::RequestScreenRecording(req_id)
                    }
                    DesktopIpcRequest::RequestAccessibility { req_id } => {
                        UserEvent::RequestAccessibility(req_id)
                    }
                    DesktopIpcRequest::RelaunchApp { req_id } => UserEvent::RelaunchApp(req_id),
                    DesktopIpcRequest::DragWindow => UserEvent::DragWindow,
                    DesktopIpcRequest::ToggleMaximize => UserEvent::ToggleMaximize,
                };
                let _ = ipc_proxy.send_event(ev);
            }
        })
        .with_navigation_handler(move |url| match classify_navigation(&url, &nav_origin) {
            NavigationDecision::AllowInWebView => true,
            NavigationDecision::OpenExternalBrowser => {
                open_external_url(&url);
                false
            }
            NavigationDecision::Block => false,
        })
        .with_new_window_req_handler(move |url, _features| {
            if matches!(
                classify_navigation(&url, &popup_origin),
                NavigationDecision::OpenExternalBrowser
            ) {
                open_external_url(&url);
            }
            NewWindowResponse::Deny
        });

    #[cfg(any(
        target_os = "windows",
        target_os = "macos",
        target_os = "ios",
        target_os = "android"
    ))]
    let _webview = webview_builder.build(&window).map_err(|e| {
        shutdown_child(&shared_child);
        format!("failed to create OS WebView: {e}")
    })?;

    #[cfg(not(any(
        target_os = "windows",
        target_os = "macos",
        target_os = "ios",
        target_os = "android"
    )))]
    let _webview = {
        use tao::platform::unix::WindowExtUnix;
        use wry::WebViewBuilderExtUnix;
        let vbox = window.default_vbox().ok_or_else(|| {
            shutdown_child(&shared_child);
            "failed to obtain GTK container for WebKitGTK WebView".to_string()
        })?;
        webview_builder.build_gtk(vbox).map_err(|e| {
            shutdown_child(&shared_child);
            format!("failed to create WebKitGTK WebView: {e}")
        })?
    };

    if let Some(smoke_ms) = opts.smoke_exit_ms {
        let smoke_proxy = proxy.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(smoke_ms));
            let _ = smoke_proxy.send_event(UserEvent::Shutdown);
        });
    }

    let main_window_id = window.id();
    let loop_child = Arc::clone(&shared_child);
    let loop_proxy = proxy.clone();
    let mut active_overlay: Option<ActiveOverlay> = None;
    let mut overlay_gen: u64 = 0;
    let mut tray_handle: Option<TrayHandle> = None;
    let mut window_state = TrayWindowState::new(should_hide_on_close(
        cfg!(target_os = "macos"),
        opts.smoke_exit_ms,
    ));

    event_loop.run(move |event, target, control_flow| {
        // Keep window, webview, tray handle, single-instance lock, and macOS menu alive for the loop duration.
        let _keep_window = &window;
        #[cfg(target_os = "macos")]
        let _keep_menu = &_mac_menu;

        *control_flow = ControlFlow::Wait;

        match event {
            Event::NewEvents(StartCause::Init) if tray_handle.is_none() => {
                match install_tray_icon() {
                    Ok(handle) => tray_handle = Some(handle),
                    Err(err) => eprintln!("warning: {err}"),
                }
            }
            Event::WindowEvent {
                window_id,
                event: WindowEvent::CloseRequested,
                ..
            } if window_id == main_window_id => {
                let cmd = window_state.on_window_close_requested();
                apply_window_command(
                    cmd,
                    &window,
                    &mut active_overlay,
                    &mut tray_handle,
                    &mut instance_lock,
                    &loop_child,
                    control_flow,
                );
            }
            Event::Reopen { .. } => {
                let cmd = window_state.on_show_window();
                apply_window_command(
                    cmd,
                    &window,
                    &mut active_overlay,
                    &mut tray_handle,
                    &mut instance_lock,
                    &loop_child,
                    control_flow,
                );
            }
            Event::UserEvent(UserEvent::ToggleWindow) => {
                let cmd = window_state.on_toggle_window(window.is_visible(), window.is_minimized());
                apply_window_command(
                    cmd,
                    &window,
                    &mut active_overlay,
                    &mut tray_handle,
                    &mut instance_lock,
                    &loop_child,
                    control_flow,
                );
            }
            Event::UserEvent(UserEvent::CloseWindow) => {
                let cmd = window_state.on_close_shortcut();
                apply_window_command(
                    cmd,
                    &window,
                    &mut active_overlay,
                    &mut tray_handle,
                    &mut instance_lock,
                    &loop_child,
                    control_flow,
                );
            }
            Event::UserEvent(UserEvent::DragWindow) => {
                let _ = window.drag_window();
            }
            Event::UserEvent(UserEvent::ToggleMaximize) => {
                window.set_maximized(!window.is_maximized());
            }
            Event::UserEvent(UserEvent::CheckPermissions(req_id)) => {
                let snap = check_permissions();
                resolve_ipc_js(&_webview, req_id, &snap.to_json());
            }
            Event::UserEvent(UserEvent::RequestScreenRecording(req_id)) => {
                let (snap, opened) = request_screen_recording();
                resolve_ipc_js(&_webview, req_id, &snap.to_action_json(opened));
            }
            Event::UserEvent(UserEvent::RequestAccessibility(req_id)) => {
                let (snap, opened) = request_accessibility();
                resolve_ipc_js(&_webview, req_id, &snap.to_action_json(opened));
            }
            Event::UserEvent(UserEvent::RelaunchApp(req_id)) => {
                resolve_ipc_js(&_webview, req_id, r#"{"ok":true,"relaunching":true}"#);
                if let Some(ov) = active_overlay.take() {
                    ov.dismiss();
                }
                tray_handle.take();
                shutdown_child(&loop_child);
                if let Some(ref emo_bin) = resolved_emo_bin {
                    stop_daemon_best_effort(emo_bin);
                }
                instance_lock.take();
                if let Err(err) = spawn_detached_relaunch() {
                    eprintln!("warning: {err}");
                }
                *control_flow = ControlFlow::Exit;
            }
            Event::UserEvent(UserEvent::FlashRect(req)) => {
                if let Some(prev) = active_overlay.take() {
                    prev.dismiss();
                }
                overlay_gen = overlay_gen.wrapping_add(1);
                let generation = overlay_gen;
                if let Ok(ov) = spawn_overlay(target, &req, generation) {
                    active_overlay = Some(ov);
                    let clear_proxy = loop_proxy.clone();
                    let sleep_ms = req.duration_ms.saturating_add(OVERLAY_DISMISS_BUFFER_MS);
                    thread::spawn(move || {
                        thread::sleep(Duration::from_millis(sleep_ms));
                        let _ = clear_proxy.send_event(UserEvent::ClearOverlay(generation));
                    });
                }
            }
            Event::UserEvent(UserEvent::ClearOverlay(generation)) => {
                if active_overlay
                    .as_ref()
                    .is_some_and(|ov| ov.generation == generation)
                    && let Some(ov) = active_overlay.take()
                {
                    ov.dismiss();
                }
            }
            Event::UserEvent(UserEvent::Shutdown) => {
                let cmd = window_state.on_quit_requested();
                apply_window_command(
                    cmd,
                    &window,
                    &mut active_overlay,
                    &mut tray_handle,
                    &mut instance_lock,
                    &loop_child,
                    control_flow,
                );
            }
            Event::LoopDestroyed => {
                if let Some(ov) = active_overlay.take() {
                    ov.dismiss();
                }
                tray_handle.take();
                shutdown_child(&loop_child);
                instance_lock.take();
            }
            _ => {}
        }
    });
}
