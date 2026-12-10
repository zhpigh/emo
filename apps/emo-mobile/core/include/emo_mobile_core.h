/*
 * emo_mobile_core.h — C-ABI surface for libemo_mobile_core (iOS / Android / HarmonyOS NEXT).
 *
 * All functions are thread-safe and never unwind across the FFI boundary.
 * Returned heap strings from emo_mobile_dispatch_json MUST be freed with
 * emo_mobile_free_string.
 */

#ifndef EMO_MOBILE_CORE_H
#define EMO_MOBILE_CORE_H

#ifdef __cplusplus
extern "C" {
#endif

/**
 * Dispatch a UTF-8 JSON-RPC request into the shared emo mobile engine.
 *
 * Supported methods:
 *   - pair_parse
 *   - handshake_init
 *   - encrypt_frame
 *   - decrypt_frame
 *   - state_snapshot
 *   - roster_filter
 *   - approval_decide
 *   - clear_memory
 *   - sync_apply
 *   - export_metadata
 *
 * @param request_json NUL-terminated UTF-8 JSON string (must not be NULL).
 * @return Newly allocated NUL-terminated UTF-8 JSON response string, or NULL
 *         only on catastrophic allocation failure. Caller MUST release with
 *         emo_mobile_free_string().
 */
char *emo_mobile_dispatch_json(const char *request_json);

/**
 * Release a string previously returned by emo_mobile_dispatch_json().
 * Passing NULL is a safe no-op.
 */
void emo_mobile_free_string(char *ptr);

/**
 * Return a static NUL-terminated semantic version string for emo-mobile-core.
 * Do NOT pass the returned pointer to emo_mobile_free_string().
 */
const char *emo_mobile_version(void);

#ifdef __cplusplus
}
#endif

#endif /* EMO_MOBILE_CORE_H */
