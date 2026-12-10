//! Minimal initialization script injected into the WebView to expose desktop
//! host metadata and apply lightweight macOS traffic-light spacing.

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
            " grid-template-columns: 76px 332px 1fr;",
            "}\n",
            "html.emo-desktop-macos .shell.with-inspector {",
            " grid-template-columns: 76px 332px 1fr 316px;",
            "}\n",
            "@media (max-width: 1080px) {",
            " html.emo-desktop-macos .shell.with-inspector {",
            " grid-template-columns: 76px 290px 1fr 284px;",
            " }",
            "}\n",
            "@media (max-width: 820px) {",
            " html.emo-desktop-macos .shell,",
            " html.emo-desktop-macos .shell.with-inspector {",
            " grid-template-columns: 74px 264px 1fr;",
            " }",
            "}\n",
            "html.emo-desktop-macos .rail {",
            " padding-top: 38px;",
            "}\n",
            "html.emo-desktop-macos .rail-btn.active::before {",
            " left: -15px;",
            "}\n",
            "html.emo-desktop-macos .sb-head {",
            " padding-top: 16px;",
            "}\n",
        )
    } else {
        ""
    };

    format!(
        r#"(function () {{
  try {{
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

    Object.defineProperty(window, "__EMO_DESKTOP__", {{
      value: Object.freeze({{
        platform: "{platform}",
        nativeTitlebar: {native_titlebar},
        version: "{version}",
        flashRect: flashRect
      }}),
      writable: false,
      configurable: false
    }});
  }} catch (_) {{}}

  function applyDesktopChrome() {{
    var root = document.documentElement;
    if (!root) return;
    root.classList.add("emo-desktop", "emo-desktop-{platform}");
    var css = {css_literal:?};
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
    fn macos_init_script_exposes_metadata_and_traffic_light_padding() {
        let js = build_init_script("macos", true, "0.2.0");
        assert!(js.contains("window, \"__EMO_DESKTOP__\""));
        assert!(js.contains("platform: \"macos\""));
        assert!(js.contains("nativeTitlebar: true"));
        assert!(js.contains("flashRect: flashRect"));
        assert!(js.contains("type: \"flash_rect\""));
        assert!(js.contains("window.ipc.postMessage"));
        assert!(js.contains("emo-desktop-macos"));
        assert!(js.contains("padding-top: 38px;"));
        assert!(js.contains("grid-template-columns: 76px 332px 1fr;"));
    }

    #[test]
    fn non_macos_init_script_omits_traffic_light_css() {
        let js = build_init_script("linux", false, "0.2.0");
        assert!(js.contains("platform: \"linux\""));
        assert!(js.contains("nativeTitlebar: false"));
        assert!(js.contains("emo-desktop-linux"));
        assert!(!js.contains("padding-top: 38px;"));
    }
}
