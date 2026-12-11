package io.emo.mobile;

import org.json.JSONException;
import org.json.JSONObject;

import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.net.HttpURLConnection;
import java.net.InetAddress;
import java.net.URI;
import java.net.URL;
import java.nio.charset.StandardCharsets;
import java.util.Iterator;
import java.util.List;
import java.util.Locale;
import java.util.Map;

/**
 * Zero-disk, CORS-free native {@link HttpURLConnection} proxy for local LAN requests
 * to the desktop {@code emo} UI/pairing server.
 *
 * <p>Security invariants:
 * <ul>
 *   <li>Cleartext {@code http://} is strictly restricted to loopback and private LAN
 *       targets ({@code localhost}, {@code *.local}, {@code *.lan}, {@code *.home.arpa},
 *       RFC1918 / link-local / loopback IPs). Public cleartext is always rejected.</li>
 *   <li>Redirects are disabled to prevent redirect-to-public-cleartext downgrade.</li>
 *   <li>HTTP disk caches are disabled and response payloads are strictly bounded in RAM.</li>
 * </ul>
 */
public final class LanHttpProxy {
    private static final int CONNECT_TIMEOUT_MS = 10_000;
    private static final int READ_TIMEOUT_MS = 15_000;
    private static final int MAX_RESPONSE_BYTES = 2 * 1024 * 1024;

    private LanHttpProxy() {}

    public static String execute(String rawUrl, String method, String headersJson, String body) {
        if (rawUrl == null || rawUrl.trim().isEmpty()) {
            return errorJson("invalid_url", "URL must not be empty");
        }
        String trimmedUrl = rawUrl.trim();
        URI uri;
        try {
            uri = URI.create(trimmedUrl);
        } catch (IllegalArgumentException e) {
            return errorJson("invalid_url", "Malformed URL: " + e.getMessage());
        }

        String scheme = uri.getScheme() == null ? "" : uri.getScheme().toLowerCase(Locale.US);
        if (!"https".equals(scheme) && !"http".equals(scheme)) {
            return errorJson("unsupported_scheme", "Only http:// (LAN/localhost) and https:// are permitted");
        }

        String host = uri.getHost();
        if (host == null || host.trim().isEmpty()) {
            return errorJson("invalid_url", "URL is missing host");
        }

        if ("http".equals(scheme) && !isPermittedCleartextLanHost(host)) {
            return errorJson(
                    "cleartext_blocked",
                    "Cleartext http:// is restricted to localhost and private LAN ranges; use https:// for public hosts");
        }

        String httpMethod = (method == null || method.trim().isEmpty())
                ? "GET"
                : method.trim().toUpperCase(Locale.US);

        HttpURLConnection conn = null;
        try {
            URL url = uri.toURL();
            conn = (HttpURLConnection) url.openConnection();
            conn.setRequestMethod(httpMethod);
            conn.setConnectTimeout(CONNECT_TIMEOUT_MS);
            conn.setReadTimeout(READ_TIMEOUT_MS);
            conn.setUseCaches(false);
            conn.setDefaultUseCaches(false);
            conn.setInstanceFollowRedirects(false);
            conn.setRequestProperty("Cache-Control", "no-store");

            if (headersJson != null && !headersJson.trim().isEmpty()) {
                JSONObject hdrs = new JSONObject(headersJson);
                Iterator<String> keys = hdrs.keys();
                while (keys.hasNext()) {
                    String k = keys.next();
                    String v = hdrs.optString(k, "");
                    if (k != null && !k.trim().isEmpty() && !k.contains("\r") && !k.contains("\n")
                            && !v.contains("\r") && !v.contains("\n")) {
                        conn.setRequestProperty(k.trim(), v);
                    }
                }
            }

            if (body != null && !body.isEmpty()
                    && ("POST".equals(httpMethod) || "PUT".equals(httpMethod) || "PATCH".equals(httpMethod))) {
                byte[] outBytes = body.getBytes(StandardCharsets.UTF_8);
                conn.setDoOutput(true);
                conn.setFixedLengthStreamingMode(outBytes.length);
                try (OutputStream os = conn.getOutputStream()) {
                    os.write(outBytes);
                }
            }

            int status = conn.getResponseCode();
            String statusText = conn.getResponseMessage() == null ? "" : conn.getResponseMessage();
            InputStream stream = status >= 400 ? conn.getErrorStream() : conn.getInputStream();
            String responseBody = stream != null ? readBoundedUtf8(stream) : "";

            JSONObject respHeaders = new JSONObject();
            Map<String, List<String>> headerFields = conn.getHeaderFields();
            if (headerFields != null) {
                for (Map.Entry<String, List<String>> entry : headerFields.entrySet()) {
                    if (entry.getKey() != null && entry.getValue() != null && !entry.getValue().isEmpty()) {
                        respHeaders.put(entry.getKey().toLowerCase(Locale.US), entry.getValue().get(0));
                    }
                }
            }

            JSONObject out = new JSONObject();
            out.put("ok", status >= 200 && status < 300);
            out.put("status", status);
            out.put("statusText", statusText);
            out.put("headers", respHeaders);
            out.put("body", responseBody);
            return out.toString();
        } catch (IOException | JSONException | SecurityException e) {
            return errorJson("network_error", e.getClass().getSimpleName() + ": " + e.getMessage());
        } finally {
            if (conn != null) {
                conn.disconnect();
            }
        }
    }

    static boolean isPermittedCleartextLanHost(String rawHost) {
        String host = rawHost.trim().toLowerCase(Locale.US);
        if (host.startsWith("[") && host.endsWith("]")) {
            host = host.substring(1, host.length() - 1);
        }
        if ("localhost".equals(host)
                || "127.0.0.1".equals(host)
                || "::1".equals(host)
                || host.endsWith(".local")
                || host.endsWith(".lan")
                || host.endsWith(".home.arpa")) {
            return true;
        }
        try {
            InetAddress[] resolved = InetAddress.getAllByName(host);
            if (resolved == null || resolved.length == 0) {
                return false;
            }
            for (InetAddress addr : resolved) {
                if (!isPrivateOrLocalAddress(addr)) {
                    return false;
                }
            }
            return true;
        } catch (Exception e) {
            return false;
        }
    }

    private static boolean isPrivateOrLocalAddress(InetAddress addr) {
        if (addr.isLoopbackAddress() || addr.isSiteLocalAddress() || addr.isLinkLocalAddress()) {
            return true;
        }
        byte[] bytes = addr.getAddress();
        if (bytes.length == 16) {
            // IPv6 Unique Local Address (fc00::/7)
            int first = bytes[0] & 0xFE;
            return first == 0xFC;
        }
        return false;
    }

    private static String readBoundedUtf8(InputStream in) throws IOException {
        try (InputStream is = in; ByteArrayOutputStream baos = new ByteArrayOutputStream()) {
            byte[] buf = new byte[8192];
            int total = 0;
            int n;
            while ((n = is.read(buf)) != -1) {
                total += n;
                if (total > MAX_RESPONSE_BYTES) {
                    throw new IOException("Response body exceeded 2 MiB RAM limit");
                }
                baos.write(buf, 0, n);
            }
            return new String(baos.toByteArray(), StandardCharsets.UTF_8);
        }
    }

    private static String errorJson(String code, String message) {
        JSONObject out = new JSONObject();
        try {
            out.put("ok", false);
            JSONObject err = new JSONObject();
            err.put("code", code);
            err.put("message", message == null ? "Unknown error" : message);
            out.put("error", err);
        } catch (JSONException ignored) {
            return "{\"ok\":false,\"error\":{\"code\":\"internal_error\",\"message\":\"JSON encode error\"}}";
        }
        return out.toString();
    }
}
