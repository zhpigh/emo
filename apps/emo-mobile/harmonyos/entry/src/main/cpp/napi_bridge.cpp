/*
 * napi_bridge.cpp — Ultra-thin HarmonyOS NEXT Node-API (NAPI) wrapper around
 * the C-ABI surface of `libemo_mobile_core.so`.
 *
 * Exposes to ArkTS (`libemo_mobile_napi.so`):
 *   - dispatchJson(requestJson: string): string
 *   - version(): string
 */

#include "napi/native_api.h"
#include "emo_mobile_core.h"

#include <cstring>
#include <memory>
#include <string>

namespace {

struct EmoStringDeleter {
    void operator()(char *ptr) const noexcept {
        if (ptr != nullptr) {
            emo_mobile_free_string(ptr);
        }
    }
};

using EmoOwnedString = std::unique_ptr<char, EmoStringDeleter>;

constexpr size_t kMaxRequestBytes = 2 * 1024 * 1024; // 2 MiB safety cap

napi_value MakeErrorJson(napi_env env, const char *code, const char *message) {
    std::string body = std::string(R"({"ok":false,"error":{"code":")") + code +
                       R"(","message":")" + message + R"("}})";
    napi_value out = nullptr;
    napi_create_string_utf8(env, body.c_str(), body.size(), &out);
    return out;
}

napi_value DispatchJson(napi_env env, napi_callback_info info) {
    size_t argc = 1;
    napi_value args[1] = {nullptr};
    if (napi_get_cb_info(env, info, &argc, args, nullptr, nullptr) != napi_ok || argc < 1) {
        return MakeErrorJson(env, "invalid_args", "dispatchJson requires 1 string argument");
    }

    napi_valuetype arg_type = napi_undefined;
    if (napi_typeof(env, args[0], &arg_type) != napi_ok || arg_type != napi_string) {
        return MakeErrorJson(env, "invalid_args", "dispatchJson argument must be a UTF-8 string");
    }

    size_t input_len = 0;
    if (napi_get_value_string_utf8(env, args[0], nullptr, 0, &input_len) != napi_ok) {
        return MakeErrorJson(env, "invalid_utf8", "failed to inspect request UTF-8 length");
    }
    if (input_len > kMaxRequestBytes) {
        return MakeErrorJson(env, "request_too_large", "request payload exceeds 2 MiB cap");
    }

    std::string request_buf(input_len + 1, '\0');
    size_t copied = 0;
    if (napi_get_value_string_utf8(env, args[0], request_buf.data(), request_buf.size(), &copied) !=
        napi_ok) {
        return MakeErrorJson(env, "invalid_utf8", "failed to read request UTF-8 bytes");
    }
    request_buf.resize(copied);

    EmoOwnedString response(emo_mobile_dispatch_json(request_buf.c_str()));
    if (!response) {
        return MakeErrorJson(env, "allocation_failed", "emo_mobile_dispatch_json returned null");
    }

    napi_value result = nullptr;
    const size_t resp_len = std::strlen(response.get());
    if (napi_create_string_utf8(env, response.get(), resp_len, &result) != napi_ok) {
        return MakeErrorJson(env, "napi_error", "failed to create ArkTS response string");
    }
    return result;
}

napi_value Version(napi_env env, napi_callback_info /*info*/) {
    const char *ver = emo_mobile_version();
    if (ver == nullptr) {
        ver = "0.0.0";
    }
    napi_value out = nullptr;
    napi_create_string_utf8(env, ver, NAPI_AUTO_LENGTH, &out);
    return out;
}

napi_value Init(napi_env env, napi_value exports) {
    napi_property_descriptor descriptors[] = {
        {"dispatchJson", nullptr, DispatchJson, nullptr, nullptr, nullptr, napi_default, nullptr},
        {"version", nullptr, Version, nullptr, nullptr, nullptr, napi_default, nullptr},
    };
    napi_define_properties(env, exports, sizeof(descriptors) / sizeof(descriptors[0]), descriptors);
    return exports;
}

napi_module g_emo_mobile_napi_module = {
    1,
    0,
    nullptr,
    Init,
    "emo_mobile_napi",
    nullptr,
    {0},
};

} // namespace

extern "C" __attribute__((constructor)) void RegisterEmoMobileNapiModule(void) {
    napi_module_register(&g_emo_mobile_napi_module);
}
