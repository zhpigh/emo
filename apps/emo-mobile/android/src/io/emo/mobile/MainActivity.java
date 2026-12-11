package io.emo.mobile;

import android.annotation.SuppressLint;
import android.app.Activity;
import android.content.Intent;
import android.graphics.Color;
import android.net.Uri;
import android.os.Build;
import android.os.Bundle;
import android.util.Log;
import android.view.HapticFeedbackConstants;
import android.view.View;
import android.view.ViewGroup;
import android.view.Window;
import android.view.WindowInsetsController;
import android.view.WindowManager;
import android.webkit.ConsoleMessage;
import android.webkit.CookieManager;
import android.webkit.WebChromeClient;
import android.webkit.WebResourceRequest;
import android.webkit.WebResourceResponse;
import android.webkit.WebSettings;
import android.webkit.WebStorage;
import android.webkit.WebView;
import android.webkit.WebViewClient;
import android.widget.FrameLayout;

import java.io.ByteArrayInputStream;
import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.nio.charset.StandardCharsets;
import java.util.HashMap;
import java.util.Locale;
import java.util.Map;
import java.util.concurrent.atomic.AtomicReference;

/**
 * Native Android host Activity for {@code emo}.
 *
 * <p>Architecture & Privacy Invariants:
 * <ul>
 *   <li>Loads the real ARM64 Rust shared core ({@code libemo_mobile_core_jni.so}) via
 *       {@link EmoRustCore}.</li>
 *   <li>Serves bundled {@code assets/index.html} and {@code assets/mobile-bridge.js} from
 *       an isolated in-memory virtual origin ({@code https://emo.local/}) with zero file/content
 *       URL access.</li>
 *   <li>Enforces zero-disk WebView privacy: {@code LOAD_NO_CACHE}, database disabled,
 *       DOM storage disabled, cookies disabled, cache wiped on pause and destroy.</li>
 * </ul>
 */
public final class MainActivity extends Activity {
    private static final String TAG = "EmoMainActivity";
    private static final String APP_ORIGIN_HOST = "emo.local";
    private static final String APP_INDEX_URL = "https://" + APP_ORIGIN_HOST + "/index.html";

    // Pre-script polyfill for older Android System WebViews (e.g. Android 8.1 Chromium ~66)
    // where Element.prototype.replaceChildren is not yet defined.
    private static final String ANDROID_PRELUDE_JS =
            "(function(){\n"
            + "  if (typeof Element !== 'undefined' && !Element.prototype.replaceChildren) {\n"
            + "    Element.prototype.replaceChildren = function() {\n"
            + "      while (this.firstChild) { this.removeChild(this.firstChild); }\n"
            + "      for (var i = 0; i < arguments.length; i++) {\n"
            + "        var arg = arguments[i];\n"
            + "        this.appendChild(typeof arg === 'string' ? document.createTextNode(arg) : arg);\n"
            + "      }\n"
            + "    };\n"
            + "  }\n"
            + "})();\n";

    // Post-script adapter that identifies the Android Rust JNI runtime, exposes LAN nativeFetch,
    // syncs Light/Dark Android system bars, triggers subtle haptics, and handles emo-pair:// intents.
    private static final String ANDROID_POSTLUDE_JS =
            "\n;(function(global){\n"
            + "  'use strict';\n"
            + "  var bridge = global.EmoMobileBridge;\n"
            + "  var nativeApi = global.emoAndroid;\n"
            + "  if (!bridge || !nativeApi) return;\n"
            + "  bridge.detectRuntime = function() { return 'android-jni'; };\n"
            + "  bridge.runtimeInfo = function() {\n"
            + "    var ver = '0.3.0';\n"
            + "    try { ver = nativeApi.coreVersion() || ver; } catch (_) {}\n"
            + "    return { platform: 'android-jni', coreVersion: ver, zeroDiskBody: true };\n"
            + "  };\n"
            + "  bridge.zeroDiskStatus = function() {\n"
            + "    return Promise.resolve(JSON.parse(nativeApi.zeroDiskStatus()));\n"
            + "  };\n"
            + "  bridge.nativeFetch = function(url, opts) {\n"
            + "    opts = opts || {};\n"
            + "    var method = opts.method || 'GET';\n"
            + "    var headersJson = opts.headers ? JSON.stringify(opts.headers) : '';\n"
            + "    var body = opts.body != null ? String(opts.body) : '';\n"
            + "    return Promise.resolve(JSON.parse(nativeApi.nativeFetch(String(url), method, headersJson, body)));\n"
            + "  };\n"
            + "  bridge.haptic = function(style) {\n"
            + "    try { nativeApi.haptic(style || 'light'); } catch (_) {}\n"
            + "  };\n"
            + "  bridge.setTheme = function(theme) {\n"
            + "    try { nativeApi.setTheme(theme || 'light'); } catch (_) {}\n"
            + "  };\n"
            + "  bridge.openExternalUrl = function(url) {\n"
            + "    try { nativeApi.openExternalUrl(String(url)); } catch (_) {}\n"
            + "  };\n"
            + "  function syncNativeTheme() {\n"
            + "    var t = (document.documentElement && document.documentElement.getAttribute('data-theme')) || 'light';\n"
            + "    bridge.setTheme(t);\n"
            + "  }\n"
            + "  if (typeof MutationObserver !== 'undefined' && document.documentElement) {\n"
            + "    new MutationObserver(syncNativeTheme).observe(document.documentElement, {\n"
            + "      attributes: true, attributeFilter: ['data-theme']\n"
            + "    });\n"
            + "  }\n"
            + "  global.addEventListener('DOMContentLoaded', function() {\n"
            + "    syncNativeTheme();\n"
            + "    document.addEventListener('click', function(ev) {\n"
            + "      var el = ev.target;\n"
            + "      while (el && el !== document) {\n"
            + "        if (el.tagName === 'BUTTON' || (el.className && String(el.className).indexOf('roster-row') !== -1)) {\n"
            + "          bridge.haptic(el.id === 'sheetApprove' ? 'confirm' : (el.id === 'sheetReject' || el.id === 'btnWipeRam' ? 'reject' : 'light'));\n"
            + "          break;\n"
            + "        }\n"
            + "        el = el.parentNode;\n"
            + "      }\n"
            + "    }, true);\n"
            + "    try {\n"
            + "      var pending = nativeApi.takePendingPairingUri();\n"
            + "      if (pending && global.__emoReceivePairingUri) { global.__emoReceivePairingUri(pending); }\n"
            + "    } catch (_) {}\n"
            + "  });\n"
            + "  global.__emoReceivePairingUri = function(uri) {\n"
            + "    if (!uri) return;\n"
            + "    var input = document.getElementById('pairUriInput');\n"
            + "    if (input) { input.value = uri; }\n"
            + "    var pairTab = document.querySelector('.tab-btn[data-tab=\"security\"]');\n"
            + "    if (pairTab) { pairTab.click(); }\n"
            + "    var verifyBtn = document.getElementById('btnPairParse');\n"
            + "    if (verifyBtn) { verifyBtn.click(); }\n"
            + "  };\n"
            + "})(window);\n";

    private WebView webView;
    private final AtomicReference<String> pendingPairingUri = new AtomicReference<>(null);

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);

        // Verify real Rust JNI native library at startup and log non-secret status.
        String zeroDiskJson = EmoRustCore.zeroDiskStatus();
        Log.i(TAG, "emo Android startup: rustLoaded=" + EmoRustCore.isLoaded()
                + " coreVersion=" + EmoRustCore.version()
                + " zeroDiskStatus=" + zeroDiskJson);

        capturePairingIntent(getIntent());
        applyTheme("light");

        FrameLayout root = new FrameLayout(this);
        root.setLayoutParams(new ViewGroup.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.MATCH_PARENT));

        webView = new WebView(this);
        webView.setLayoutParams(new FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.MATCH_PARENT));
        webView.setBackgroundColor(Color.parseColor("#F6F6F8"));
        webView.setOverScrollMode(View.OVER_SCROLL_NEVER);

        configureZeroDiskWebView(webView);

        EmoJsBridge jsBridge = new EmoJsBridge(this);
        webView.addJavascriptInterface(jsBridge, "emoAndroid");
        webView.addJavascriptInterface(jsBridge, "emoNative");

        webView.setWebViewClient(new EmoAssetWebViewClient());
        webView.setWebChromeClient(new WebChromeClient() {
            @Override
            public boolean onConsoleMessage(ConsoleMessage consoleMessage) {
                if (consoleMessage == null) {
                    return true;
                }
                // Log only console level, source line, and error class — never log untrusted user bodies.
                if (consoleMessage.messageLevel() == ConsoleMessage.MessageLevel.ERROR) {
                    Log.e(TAG, "WebView JS error at line " + consoleMessage.lineNumber()
                            + ": " + consoleMessage.message());
                }
                return true;
            }
        });

        root.addView(webView);
        setContentView(root);
        webView.loadUrl(APP_INDEX_URL);
    }

    @SuppressLint("SetJavaScriptEnabled")
    private void configureZeroDiskWebView(WebView wv) {
        WebSettings s = wv.getSettings();
        s.setJavaScriptEnabled(true);
        s.setCacheMode(WebSettings.LOAD_NO_CACHE);
        s.setDatabaseEnabled(false);
        s.setDomStorageEnabled(false);
        s.setSaveFormData(false);
        s.setGeolocationEnabled(false);
        s.setAllowFileAccess(false);
        s.setAllowContentAccess(false);
        s.setAllowFileAccessFromFileURLs(false);
        s.setAllowUniversalAccessFromFileURLs(false);
        s.setSupportZoom(false);
        s.setBuiltInZoomControls(false);
        s.setDisplayZoomControls(false);
        s.setMixedContentMode(WebSettings.MIXED_CONTENT_NEVER_ALLOW);

        CookieManager cookies = CookieManager.getInstance();
        cookies.setAcceptCookie(false);
        cookies.setAcceptThirdPartyCookies(wv, false);
        cookies.removeAllCookies(null);
        WebStorage.getInstance().deleteAllData();
        wv.clearCache(true);
        wv.clearFormData();
        wv.clearHistory();
    }

    @Override
    protected void onNewIntent(Intent intent) {
        super.onNewIntent(intent);
        setIntent(intent);
        capturePairingIntent(intent);
        String uri = takePendingPairingUri();
        if (uri != null && webView != null) {
            final String jsLiteral = toJsStringLiteral(uri);
            webView.post(() -> webView.evaluateJavascript(
                    "if (window.__emoReceivePairingUri) { window.__emoReceivePairingUri(" + jsLiteral + "); }",
                    null));
        }
    }

    private void capturePairingIntent(Intent intent) {
        if (intent == null) {
            return;
        }
        Uri data = intent.getData();
        if (data != null && "emo-pair".equalsIgnoreCase(data.getScheme())) {
            pendingPairingUri.set(data.toString());
        }
    }

    String takePendingPairingUri() {
        return pendingPairingUri.getAndSet(null);
    }

    @Override
    protected void onPause() {
        super.onPause();
        if (webView != null) {
            webView.clearCache(true);
            webView.clearFormData();
        }
    }

    @Override
    protected void onDestroy() {
        if (webView != null) {
            webView.stopLoading();
            webView.clearCache(true);
            webView.clearHistory();
            webView.clearFormData();
            CookieManager.getInstance().removeAllCookies(null);
            WebStorage.getInstance().deleteAllData();
            webView.removeJavascriptInterface("emoAndroid");
            webView.removeJavascriptInterface("emoNative");
            webView.destroy();
            webView = null;
        }
        // Wipe RAM message bodies and ephemeral session keys cleanly on activity teardown.
        EmoRustCore.clearMemory(true);
        super.onDestroy();
    }

    @Override
    public void onBackPressed() {
        if (webView == null) {
            super.onBackPressed();
            return;
        }
        webView.evaluateJavascript(
                "(function(){ return (typeof window.emoMobileHandleBack === 'function' && window.emoMobileHandleBack()) ? '1' : '0'; })()",
                value -> {
                    if ("\"1\"".equals(value) || "1".equals(value)) {
                        return;
                    }
                    if (webView != null && webView.canGoBack()) {
                        webView.goBack();
                    } else {
                        finish();
                    }
                });
    }

    void applyTheme(final String theme) {
        runOnUiThread(() -> {
            boolean dark = "dark".equalsIgnoreCase(theme);
            int statusColor = Color.parseColor(dark ? "#111B21" : "#F6F6F8");
            int navColor = Color.parseColor(dark ? "#182229" : "#FFFFFF");

            Window w = getWindow();
            w.addFlags(WindowManager.LayoutParams.FLAG_DRAWS_SYSTEM_BAR_BACKGROUNDS);
            w.setStatusBarColor(statusColor);
            w.setNavigationBarColor(navColor);

            if (webView != null) {
                webView.setBackgroundColor(statusColor);
            }

            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                WindowInsetsController controller = w.getInsetsController();
                if (controller != null) {
                    int lightFlags = WindowInsetsController.APPEARANCE_LIGHT_STATUS_BARS
                            | WindowInsetsController.APPEARANCE_LIGHT_NAVIGATION_BARS;
                    controller.setSystemBarsAppearance(dark ? 0 : lightFlags, lightFlags);
                }
            } else {
                View decor = w.getDecorView();
                int flags = decor.getSystemUiVisibility();
                if (dark) {
                    flags &= ~View.SYSTEM_UI_FLAG_LIGHT_STATUS_BAR;
                    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                        flags &= ~View.SYSTEM_UI_FLAG_LIGHT_NAVIGATION_BAR;
                    }
                } else {
                    flags |= View.SYSTEM_UI_FLAG_LIGHT_STATUS_BAR;
                    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                        flags |= View.SYSTEM_UI_FLAG_LIGHT_NAVIGATION_BAR;
                    }
                }
                decor.setSystemUiVisibility(flags);
            }
        });
    }

    void performHaptic(final String style) {
        runOnUiThread(() -> {
            if (webView == null) {
                return;
            }
            int feedback = HapticFeedbackConstants.KEYBOARD_TAP;
            if ("confirm".equalsIgnoreCase(style) && Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                feedback = HapticFeedbackConstants.CONFIRM;
            } else if ("reject".equalsIgnoreCase(style) && Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                feedback = HapticFeedbackConstants.REJECT;
            }
            webView.performHapticFeedback(feedback);
        });
    }

    void openExternalUrl(final String rawUrl) {
        if (rawUrl == null) {
            return;
        }
        String trimmed = rawUrl.trim();
        String lower = trimmed.toLowerCase(Locale.US);
        if (!lower.startsWith("https://") && !lower.startsWith("http://")) {
            return;
        }
        runOnUiThread(() -> {
            try {
                Intent intent = new Intent(Intent.ACTION_VIEW, Uri.parse(trimmed));
                intent.addCategory(Intent.CATEGORY_BROWSABLE);
                startActivity(intent);
            } catch (Exception e) {
                Log.w(TAG, "Unable to open external URL: " + e.getMessage());
            }
        });
    }

    private byte[] readAssetBytes(String assetPath) throws IOException {
        try (InputStream in = getAssets().open(assetPath);
             ByteArrayOutputStream out = new ByteArrayOutputStream()) {
            byte[] buf = new byte[8192];
            int n;
            while ((n = in.read(buf)) != -1) {
                out.write(buf, 0, n);
            }
            return out.toByteArray();
        }
    }

    private static String toJsStringLiteral(String s) {
        StringBuilder sb = new StringBuilder(s.length() + 2);
        sb.append('"');
        for (int i = 0; i < s.length(); i++) {
            char c = s.charAt(i);
            switch (c) {
                case '\\': sb.append("\\\\"); break;
                case '"': sb.append("\\\""); break;
                case '\n': sb.append("\\n"); break;
                case '\r': sb.append("\\r"); break;
                case '\u2028': sb.append("\\u2028"); break;
                case '\u2029': sb.append("\\u2029"); break;
                default: sb.append(c);
            }
        }
        sb.append('"');
        return sb.toString();
    }

    private final class EmoAssetWebViewClient extends WebViewClient {
        @Override
        public WebResourceResponse shouldInterceptRequest(WebView view, WebResourceRequest request) {
            Uri url = request.getUrl();
            if (url == null || !APP_ORIGIN_HOST.equalsIgnoreCase(url.getHost())) {
                return emptyResponse(403, "Forbidden");
            }
            String path = url.getPath();
            if (path == null || "/".equals(path) || "/index.html".equals(path)) {
                return assetResponse("index.html", "text/html", false);
            }
            if ("/mobile-bridge.js".equals(path)) {
                return assetResponse("mobile-bridge.js", "application/javascript", true);
            }
            return emptyResponse(404, "Not Found");
        }

        @Override
        public boolean shouldOverrideUrlLoading(WebView view, WebResourceRequest request) {
            Uri url = request.getUrl();
            if (url == null) {
                return true;
            }
            if (APP_ORIGIN_HOST.equalsIgnoreCase(url.getHost())) {
                return false;
            }
            String scheme = url.getScheme() == null ? "" : url.getScheme().toLowerCase(Locale.US);
            if ("http".equals(scheme) || "https".equals(scheme)) {
                openExternalUrl(url.toString());
            }
            return true;
        }

        private WebResourceResponse assetResponse(String assetName, String mimeType, boolean wrapAndroidBridge) {
            try {
                byte[] raw = readAssetBytes(assetName);
                byte[] payload;
                if (wrapAndroidBridge) {
                    ByteArrayOutputStream combined = new ByteArrayOutputStream(raw.length + 2048);
                    combined.write(ANDROID_PRELUDE_JS.getBytes(StandardCharsets.UTF_8));
                    combined.write(raw);
                    combined.write(ANDROID_POSTLUDE_JS.getBytes(StandardCharsets.UTF_8));
                    payload = combined.toByteArray();
                } else {
                    payload = raw;
                }
                Map<String, String> headers = new HashMap<>();
                headers.put("Cache-Control", "no-store, no-cache, must-revalidate");
                headers.put("Pragma", "no-cache");
                return new WebResourceResponse(
                        mimeType,
                        "utf-8",
                        200,
                        "OK",
                        headers,
                        new ByteArrayInputStream(payload));
            } catch (IOException e) {
                Log.e(TAG, "Failed to read bundled asset " + assetName + ": " + e.getMessage());
                return emptyResponse(500, "Asset Read Error");
            }
        }

        private WebResourceResponse emptyResponse(int statusCode, String reason) {
            return new WebResourceResponse(
                    "text/plain",
                    "utf-8",
                    statusCode,
                    reason,
                    null,
                    new ByteArrayInputStream(new byte[0]));
        }
    }
}
