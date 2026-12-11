package io.emo.mobile;

import android.util.Log;

/**
 * JNI bindings to the shared Rust {@code emo-mobile-core} native library
 * ({@code libemo_mobile_core_jni.so}).
 *
 * <p>All pairing URI validation, X25519 + HKDF-SHA256 + ChaCha20-Poly1305 E2EE
 * handshakes, and zero-disk-body RAM state management run inside native Rust.
 */
public final class EmoRustCore {
    private static final String TAG = "EmoRustCore";
    private static final String LIB_NAME = "emo_mobile_core_jni";

    private static final boolean LOADED;
    private static final String LOAD_ERROR;
    private static final String CORE_VERSION;

    static {
        boolean loaded = false;
        String error = null;
        String version = "unloaded";
        try {
            System.loadLibrary(LIB_NAME);
            version = nativeVersion();
            loaded = true;
            Log.i(TAG, "Loaded native lib" + LIB_NAME + ".so (emo-mobile-core " + version + ")");
        } catch (Throwable t) {
            error = t.getClass().getSimpleName() + ": " + t.getMessage();
            Log.e(TAG, "Failed to load native lib" + LIB_NAME + ".so: " + error, t);
        }
        LOADED = loaded;
        LOAD_ERROR = error;
        CORE_VERSION = version;
    }

    private EmoRustCore() {}

    public static native String nativeVersion();

    public static native String nativeDispatchJson(String requestJson);

    public static native String nativeParsePairingUri(String uri, long nowMs);

    public static native String nativeHandshakeInit(String uri, String deviceKeyId, long nowMs);

    public static native String nativeZeroDiskStatus();

    public static native String nativeClearMemory(boolean keepPairingMetadata);

    public static boolean isLoaded() {
        return LOADED;
    }

    public static String loadError() {
        return LOAD_ERROR;
    }

    public static String version() {
        return CORE_VERSION;
    }

    public static String dispatchJson(String requestJson) {
        if (!LOADED) {
            return unavailableError();
        }
        String res = nativeDispatchJson(requestJson == null ? "" : requestJson);
        return res != null ? res : unavailableError();
    }

    public static String parsePairingUri(String uri, long nowMs) {
        if (!LOADED) {
            return unavailableError();
        }
        String res = nativeParsePairingUri(uri == null ? "" : uri, nowMs);
        return res != null ? res : unavailableError();
    }

    public static String handshakeInit(String uri, String deviceKeyId, long nowMs) {
        if (!LOADED) {
            return unavailableError();
        }
        String res = nativeHandshakeInit(
                uri == null ? "" : uri,
                deviceKeyId == null ? "" : deviceKeyId,
                nowMs);
        return res != null ? res : unavailableError();
    }

    public static String zeroDiskStatus() {
        if (!LOADED) {
            return unavailableError();
        }
        String res = nativeZeroDiskStatus();
        return res != null ? res : unavailableError();
    }

    public static String clearMemory(boolean keepPairingMetadata) {
        if (!LOADED) {
            return unavailableError();
        }
        String res = nativeClearMemory(keepPairingMetadata);
        return res != null ? res : unavailableError();
    }

    private static String unavailableError() {
        String msg = LOAD_ERROR != null ? LOAD_ERROR.replace("\"", "'") : "native library not loaded";
        return "{\"ok\":false,\"error\":{\"code\":\"native_unavailable\",\"message\":\"" + msg + "\"}}";
    }
}
