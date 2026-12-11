package io.emo.mobile;

import android.webkit.JavascriptInterface;

/**
 * WebView {@code @JavascriptInterface} bridge registered on both {@code window.emoAndroid}
 * and {@code window.emoNative} for seamless compatibility with {@code shared-ui/mobile-bridge.js}.
 *
 * <p>All cryptographic, pairing, and zero-disk RAM state operations delegate directly
 * to native Rust via {@link EmoRustCore}.
 */
public final class EmoJsBridge {
    private final MainActivity activity;

    public EmoJsBridge(MainActivity activity) {
        this.activity = activity;
    }

    /** Unified JSON-RPC dispatcher compatible with {@code window.emoNative.dispatchJson}. */
    @JavascriptInterface
    public String dispatchJson(String requestJson) {
        return EmoRustCore.dispatchJson(requestJson);
    }

    /** Direct Rust JNI pairing URI parser and validator. */
    @JavascriptInterface
    public String parsePairingUri(String uri, long nowMs) {
        return EmoRustCore.parsePairingUri(uri, nowMs);
    }

    /** Direct Rust JNI X25519 + HKDF-SHA256 + ChaCha20-Poly1305 E2EE handshake initializer. */
    @JavascriptInterface
    public String handshakeInit(String uri, String deviceKeyId, long nowMs) {
        return EmoRustCore.handshakeInit(uri, deviceKeyId, nowMs);
    }

    /** Direct Rust JNI zero-disk-body RAM boundary status report. */
    @JavascriptInterface
    public String zeroDiskStatus() {
        return EmoRustCore.zeroDiskStatus();
    }

    /** Direct Rust JNI RAM zeroization trigger. */
    @JavascriptInterface
    public String clearMemory(boolean keepPairingMetadata) {
        return EmoRustCore.clearMemory(keepPairingMetadata);
    }

    @JavascriptInterface
    public String coreVersion() {
        return EmoRustCore.version();
    }

    @JavascriptInterface
    public boolean isNativeLoaded() {
        return EmoRustCore.isLoaded();
    }

    /** CORS-free LAN/localhost native HttpURLConnection proxy (never writes to disk). */
    @JavascriptInterface
    public String nativeFetch(String url, String method, String headersJson, String body) {
        return LanHttpProxy.execute(url, method, headersJson, body);
    }

    /** Sync Android status/navigation bar colors and icon polarity with UI theme. */
    @JavascriptInterface
    public void setTheme(String theme) {
        activity.applyTheme(theme);
    }

    /** Trigger subtle native Android haptic feedback on interactive taps. */
    @JavascriptInterface
    public void haptic(String style) {
        activity.performHaptic(style);
    }

    /** Open verified external http(s) URLs in the device browser via ACTION_VIEW. */
    @JavascriptInterface
    public void openExternalUrl(String url) {
        activity.openExternalUrl(url);
    }

    /** Consume any pending {@code emo-pair://} URI received via Android Intent deep link. */
    @JavascriptInterface
    public String takePendingPairingUri() {
        return activity.takePendingPairingUri();
    }
}
