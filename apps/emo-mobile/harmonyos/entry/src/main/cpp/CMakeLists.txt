cmake_minimum_required(VERSION 3.16)
project(emo_mobile_napi LANGUAGES CXX)

set(CMAKE_CXX_STANDARD 17)
set(CMAKE_CXX_STANDARD_REQUIRED ON)

set(EMO_CORE_INCLUDE_DIR "${CMAKE_CURRENT_SOURCE_DIR}/../../../../../core/include")
set(EMO_RUST_LIB_DIR "${CMAKE_CURRENT_SOURCE_DIR}/../../../libs/${OHOS_ARCH}")

add_library(emo_mobile_core SHARED IMPORTED)
set_target_properties(emo_mobile_core PROPERTIES
    IMPORTED_LOCATION "${EMO_RUST_LIB_DIR}/libemo_mobile_core.so"
)

add_library(emo_mobile_napi SHARED
    napi_bridge.cpp
)

target_include_directories(emo_mobile_napi PRIVATE
    "${EMO_CORE_INCLUDE_DIR}"
    "${CMAKE_CURRENT_SOURCE_DIR}/include"
)

target_link_libraries(emo_mobile_napi PUBLIC
    ace_napi.z
    emo_mobile_core
)
