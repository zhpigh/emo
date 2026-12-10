//! Ultra-thin Tauri v2 Mobile shell for iOS (`WKWebView`) and Android (`Android WebView`).
//!
//! All E2EE pairing/transport, bounded RAM state, and zero-disk-body enforcement live
//! inside `emo-mobile-core`. This shell only forwards JSON-RPC payloads across `invoke`
//! and restricts WebView navigation strictly to bundled local app origins.

use tauri::WebviewUrl;

/// Unified JSON-RPC command called by `apps/emo-mobile/shared-ui/mobile-bridge.js`.
#[tauri::command]
fn emo_mobile_dispatch(request_json: String) -> String {
    emo_mobile_core::handle_bridge_request(&request_json)
}

/// Allowlist strictly bundled Tauri local origins inside WKWebView & Android WebView.
fn is_allowed_webview_origin(url: &tauri::Url) -> bool {
    match url.scheme() {
        "tauri" => url.host_str() == Some("localhost"),
        "http" | "https" => url.host_str() == Some("tauri.localhost"),
        _ => false,
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .setup(|app| {
            // Ensure main window navigation is strictly pinned to the bundled local origin.
            if tauri::Manager::get_webview_window(app, "main").is_none() {
                tauri::WebviewWindowBuilder::new(app, "main", WebviewUrl::App("index.html".into()))
                    .title("emo")
                    .on_navigation(|url| is_allowed_webview_origin(url))
                    .build()?;
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![emo_mobile_dispatch])
        .run(tauri::generate_context!())
        .expect("error while running emo mobile tauri shell");
}
