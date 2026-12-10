//! `emo-desktop` — ultra-lightweight, zero-Electron, cross-platform standalone
//! native window host for `emo` (`tao` + `wry`).

mod cli;
mod desktop_js;
mod lifecycle;
#[cfg(target_os = "macos")]
mod menu;
mod overlay;
mod security;

use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use tao::dpi::LogicalSize;
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tao::window::WindowBuilder;
use wry::{NewWindowResponse, WebViewBuilder};

use crate::cli::{CliAction, LaunchOptions, parse_args, usage_text};
use crate::desktop_js::{build_init_script, current_platform, uses_native_titlebar};
use crate::lifecycle::{
    DEFAULT_UI_STARTUP_TIMEOUT, UiChildGuard, ensure_daemon_running, resolve_emo_binary,
    spawn_emo_ui,
};
use crate::overlay::{ActiveOverlay, FlashRequest, parse_ipc_flash_message, spawn_overlay};
use crate::security::{
    AllowedOrigin, NavigationDecision, classify_navigation, open_external_url,
    parse_loopback_origin,
};

const OVERLAY_DISMISS_BUFFER_MS: u64 = 80;

#[derive(Debug, Clone)]
pub enum UserEvent {
    Shutdown,
    FlashRect(FlashRequest),
    ClearOverlay(u64),
}

fn shutdown_child(shared: &Arc<Mutex<Option<UiChildGuard>>>) {
    if let Ok(mut slot) = shared.lock()
        && let Some(mut guard) = slot.take()
    {
        guard.terminate();
    }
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
    let (target_url, allowed_origin, child_guard): (String, AllowedOrigin, Option<UiChildGuard>) =
        match opts.url.clone() {
            Some(url) => {
                let origin = parse_loopback_origin(&url)?;
                (url, origin, None)
            }
            None => {
                let emo_bin = resolve_emo_binary()?;
                ensure_daemon_running(&emo_bin)?;
                let (url, origin, guard) = spawn_emo_ui(&emo_bin, DEFAULT_UI_STARTUP_TIMEOUT)?;
                (url, origin, Some(guard))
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
    let _mac_menu = menu::install_macos_menu(proxy.clone())?;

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
    let window_builder = window_builder.with_decorations(true);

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
        .with_initialization_script(init_script)
        .with_ipc_handler(move |req| {
            // Fail closed: only accept IPC messages from the exact bound loopback origin.
            let origin_uri = req.uri().to_string();
            if classify_navigation(&origin_uri, &ipc_origin) != NavigationDecision::AllowInWebView {
                return;
            }
            if let Ok(Some(flash_req)) = parse_ipc_flash_message(req.body()) {
                let _ = ipc_proxy.send_event(UserEvent::FlashRect(flash_req));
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

    event_loop.run(move |event, target, control_flow| {
        // Keep window, webview, and macOS menu alive for the duration of the loop.
        let _keep_window = &window;
        let _keep_webview = &_webview;
        #[cfg(target_os = "macos")]
        let _keep_menu = &_mac_menu;

        *control_flow = ControlFlow::Wait;

        match event {
            Event::WindowEvent {
                window_id,
                event: WindowEvent::CloseRequested,
                ..
            } if window_id == main_window_id => {
                if let Some(ov) = active_overlay.take() {
                    ov.dismiss();
                }
                shutdown_child(&loop_child);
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
                if let Some(ov) = active_overlay.take() {
                    ov.dismiss();
                }
                shutdown_child(&loop_child);
                *control_flow = ControlFlow::Exit;
            }
            Event::LoopDestroyed => {
                if let Some(ov) = active_overlay.take() {
                    ov.dismiss();
                }
                shutdown_child(&loop_child);
            }
            _ => {}
        }
    });
}
