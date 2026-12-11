//! Minimal initialization script injected into the WebView to expose desktop
//! host metadata, native macOS TCC permission / relaunch IPC bridge, and
//! optically balanced 68px macOS traffic-light-wrapping chrome spacing.

pub fn current_platform() -> &'static str {
    #[cfg(target_os = "macos")]
    {
        "macos"
    }
    #[cfg(target_os = "windows")]
    {
        "windows"
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        "linux"
    }
}

pub fn uses_native_titlebar() -> bool {
    cfg!(target_os = "macos")
}

/// Build the initialization JavaScript injected via `with_initialization_script`.
pub fn build_init_script(platform: &str, native_titlebar: bool, version: &str) -> String {
    let macos_css = if native_titlebar {
        concat!(
            "html.emo-desktop-macos .shell {",
            " grid-template-columns: 68px var(--eff-list-pane-width, 312px) minmax(0, 1fr);",
            "}\n",
            "html.emo-desktop-macos .shell.with-inspector {",
            " grid-template-columns: 68px var(--eff-list-pane-width, 312px) minmax(0, 1fr) 316px;",
            "}\n",
            "html.emo-desktop-macos .shell.view-settings {",
            " grid-template-columns: 68px var(--eff-list-pane-width, 252px) minmax(0, 1fr);",
            "}\n",
            "@media (max-width: 1120px) {",
            " html.emo-desktop-macos .shell.with-inspector {",
            " grid-template-columns: 68px var(--eff-list-pane-width, 282px) minmax(0, 1fr) 292px;",
            " }",
            "}\n",
            "@media (max-width: 860px) {",
            " html.emo-desktop-macos .shell,",
            " html.emo-desktop-macos .shell.with-inspector {",
            " grid-template-columns: 68px var(--eff-list-pane-width, 264px) minmax(0, 1fr);",
            " }",
            " html.emo-desktop-macos .shell.view-settings {",
            " grid-template-columns: 68px var(--eff-list-pane-width, 236px) minmax(0, 1fr);",
            " }",
            "}\n",
            "html.emo-desktop-macos .pane-resizer {",
            " left: calc(68px + var(--eff-list-pane-width, 312px) - 3px);",
            "}\n",
            "html.emo-desktop-macos .rail {",
            " width: 68px;",
            " min-width: 68px;",
            " padding-top: 52px;",
            " border-right: none;",
            " position: relative;",
            "}\n",
            "html.emo-desktop-macos .rail::after {",
            " content: \"\";",
            " position: absolute;",
            " top: 0;",
            " right: 0;",
            " bottom: 0;",
            " width: 1px;",
            " background: var(--hairline);",
            " pointer-events: none;",
            "}\n",
            "html.emo-desktop-macos .sb-head {",
            " height: 52px;",
            " min-height: 52px;",
            " padding: 0 12px 0 16px !important;",
            "}\n",
        )
    } else {
        ""
    };

    format!(
        r#"(function () {{
  try {{
    var nextReqId = 1;
    var pending = Object.create(null);

    function callDesktopIpc(type, payload) {{
      if (!window.ipc || typeof window.ipc.postMessage !== "function") {{
        return Promise.reject(new Error("desktop IPC unavailable"));
      }}
      var id = nextReqId++;
      var msg = Object.assign({{ type: type, id: id }}, payload || {{}});
      return new Promise(function (resolve, reject) {{
        var timer = setTimeout(function () {{
          if (pending[id]) {{
            delete pending[id];
            reject(new Error("desktop IPC timeout: " + type));
          }}
        }}, 10000);
        pending[id] = {{ resolve: resolve, reject: reject, timer: timer }};
        try {{
          window.ipc.postMessage(JSON.stringify(msg));
        }} catch (err) {{
          clearTimeout(timer);
          delete pending[id];
          reject(err);
        }}
      }});
    }}

    Object.defineProperty(window, "__EMO_DESKTOP_RESOLVE__", {{
      value: function (id, result, errorMsg) {{
        var entry = pending[id];
        if (!entry) return;
        clearTimeout(entry.timer);
        delete pending[id];
        if (errorMsg) {{
          entry.reject(new Error(String(errorMsg)));
        }} else {{
          entry.resolve(result);
        }}
      }},
      writable: false,
      enumerable: false,
      configurable: false
    }});

    function flashRect(rect, label, opts) {{
      if (!rect || typeof rect !== "object") return false;
      if (!window.ipc || typeof window.ipc.postMessage !== "function") return false;
      var payload = {{
        type: "flash_rect",
        rect: {{
          x: Number(rect.x),
          y: Number(rect.y),
          width: Number(rect.width != null ? rect.width : rect.w),
          height: Number(rect.height != null ? rect.height : rect.h)
        }}
      }};
      if (typeof label === "string" && label.trim()) {{
        payload.label = label.trim();
      }}
      if (opts && typeof opts === "object") {{
        if (opts.flashes != null) payload.flashes = Number(opts.flashes);
        if (opts.duration_ms != null) payload.duration_ms = Number(opts.duration_ms);
        else if (opts.flash_ms != null) payload.duration_ms = Number(opts.flash_ms);
      }}
      window.ipc.postMessage(JSON.stringify(payload));
      return true;
    }}

    function checkPermissions() {{
      return callDesktopIpc("check_permissions");
    }}

    function requestScreenRecording() {{
      return callDesktopIpc("request_screen_recording");
    }}

    function requestAccessibility() {{
      return callDesktopIpc("request_accessibility");
    }}

    function relaunchApp() {{
      return callDesktopIpc("relaunch_app");
    }}

    function dragWindow() {{
      if (!window.ipc || typeof window.ipc.postMessage !== "function") return false;
      try {{
        window.ipc.postMessage(JSON.stringify({{ type: "drag_window" }}));
        return true;
      }} catch (_) {{
        return false;
      }}
    }}

    function toggleMaximize() {{
      if (!window.ipc || typeof window.ipc.postMessage !== "function") return false;
      try {{
        window.ipc.postMessage(JSON.stringify({{ type: "toggle_maximize" }}));
        return true;
      }} catch (_) {{
        return false;
      }}
    }}

    Object.defineProperty(window, "__EMO_DESKTOP__", {{
      value: Object.freeze({{
        platform: "{platform}",
        nativeTitlebar: {native_titlebar},
        version: "{version}",
        appBundleId: "io.emo.desktop",
        flashRect: flashRect,
        checkPermissions: checkPermissions,
        requestScreenRecording: requestScreenRecording,
        requestAccessibility: requestAccessibility,
        relaunchApp: relaunchApp,
        dragWindow: dragWindow,
        toggleMaximize: toggleMaximize
      }}),
      writable: false,
      configurable: false
    }});

    var DRAG_REGION_SELECTOR = '[data-drag-region="true"], .rail, .sb-head, .pane-header, .list-header, .chat-header, .detail-header, .main-header';
    var HEADER_DBLCLICK_SELECTOR = '[data-drag-region="true"]:not(.rail):not([data-drag-dblclick="false"]), .sb-head, .pane-header, .list-header, .chat-header, .detail-header, .main-header';
    var INTERACTIVE_SELECTOR = 'button, a, input, select, textarea, label, [role="button"], [role="switch"], [role="combobox"], [role="menuitem"], [contenteditable], .no-drag, .emo-select, .emo-select-trigger, .apple-dd, .apple-dd-trigger, .nav-btn, .rail-btn, .icon-btn, .pill-btn, .btn, .fpill, .seg-btn, .resize-handle, .pane-resizer';
    var OVERLAY_SELECTOR = '.modal-backdrop, .cmdk-backdrop, .popover, .apple-menu';

    function resolveTargetElement(target) {{
      if (!target) return null;
      return target.nodeType === 1 ? target : target.parentElement;
    }}

    if (!window.__EMO_DRAG_HANDLER_INSTALLED__) {{
      window.__EMO_DRAG_HANDLER_INSTALLED__ = true;
      document.addEventListener("mousedown", function (e) {{
        if (e.button !== 0 || e.detail !== 1) return;
        if (e.metaKey || e.ctrlKey || e.altKey || e.shiftKey) return;
        var el = resolveTargetElement(e.target);
        if (!el || typeof el.closest !== "function") return;
        if (el.closest(OVERLAY_SELECTOR)) return;
        if (!el.closest(DRAG_REGION_SELECTOR)) return;
        if (el.closest(INTERACTIVE_SELECTOR)) return;
        e.preventDefault();
        dragWindow();
      }}, false);

      document.addEventListener("dblclick", function (e) {{
        if (e.button !== 0) return;
        var el = resolveTargetElement(e.target);
        if (!el || typeof el.closest !== "function") return;
        if (el.closest(OVERLAY_SELECTOR)) return;
        if (el.closest(".rail")) return;
        if (!el.closest(HEADER_DBLCLICK_SELECTOR)) return;
        if (el.closest(INTERACTIVE_SELECTOR)) return;
        e.preventDefault();
        toggleMaximize();
      }}, false);
    }}
  }} catch (_) {{}}

  function applyDesktopChrome() {{
    var root = document.documentElement;
    if (!root) return;
    root.classList.add("emo-desktop", "emo-desktop-{platform}");
    var baseDragCss = '[data-drag-region="true"], .rail, .sb-head, .pane-header {{ -webkit-user-select: none; user-select: none; }}\n';
    var css = baseDragCss + {css_literal:?};
    if (css && !document.getElementById("emo-desktop-native-chrome")) {{
      var style = document.createElement("style");
      style.id = "emo-desktop-native-chrome";
      style.textContent = css;
      (document.head || root).appendChild(style);
    }}
  }}

  applyDesktopChrome();
  if (document.readyState === "loading") {{
    document.addEventListener("DOMContentLoaded", applyDesktopChrome, {{ once: true }});
  }}
}})();"#,
        platform = platform,
        native_titlebar = native_titlebar,
        version = version,
        css_literal = macos_css,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn macos_init_script_exposes_metadata_tcc_bridge_and_balanced_68px_rail() {
        let js = build_init_script("macos", true, env!("CARGO_PKG_VERSION"));
        assert!(js.contains("window, \"__EMO_DESKTOP__\""));
        assert!(js.contains("platform: \"macos\""));
        assert!(js.contains("nativeTitlebar: true"));
        assert!(js.contains("appBundleId: \"io.emo.desktop\""));
        assert!(js.contains("flashRect: flashRect"));
        assert!(js.contains("checkPermissions: checkPermissions"));
        assert!(js.contains("requestScreenRecording: requestScreenRecording"));
        assert!(js.contains("requestAccessibility: requestAccessibility"));
        assert!(js.contains("relaunchApp: relaunchApp"));
        assert!(js.contains("dragWindow: dragWindow"));
        assert!(js.contains("toggleMaximize: toggleMaximize"));
        assert!(js.contains("type: \"drag_window\""));
        assert!(js.contains("type: \"toggle_maximize\""));
        assert!(js.contains("data-drag-region=\"true\""));
        assert!(js.contains("e.button !== 0 || e.detail !== 1"));
        assert!(js.contains("dblclick"));
        assert!(js.contains("type: \"flash_rect\""));
        assert!(js.contains("window.ipc.postMessage"));
        assert!(js.contains("emo-desktop-macos"));
        assert!(js.contains("width: 68px;"));
        assert!(js.contains("padding-top: 52px;"));
        assert!(js.contains("top: 0;"));
        assert!(js.contains("width: 1px;"));
        assert!(js.contains(
            "grid-template-columns: 68px var(--eff-list-pane-width, 312px) minmax(0, 1fr);"
        ));
        assert!(js.contains(
            "grid-template-columns: 68px var(--eff-list-pane-width, 252px) minmax(0, 1fr);"
        ));
    }

    #[test]
    fn non_macos_init_script_omits_traffic_light_css() {
        let js = build_init_script("linux", false, env!("CARGO_PKG_VERSION"));
        assert!(js.contains("platform: \"linux\""));
        assert!(js.contains("nativeTitlebar: false"));
        assert!(js.contains("emo-desktop-linux"));
        assert!(!js.contains("padding-top: 52px;"));
    }
}
