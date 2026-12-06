cmake_minimum_required(VERSION 3.22)
project(paseo_et_tunnel C)

set(CPP_DIR "${CMAKE_CURRENT_SOURCE_DIR}/../cpp")
file(GLOB ZSTD_SOURCES "${CPP_DIR}/zstd/common/*.c" "${CPP_DIR}/zstd/decompress/*.c")

add_library(paseo_et_tunnel SHARED "${CPP_DIR}/paseo_zstd.c" "${CPP_DIR}/paseo_zstd_jni.c" ${ZSTD_SOURCES})
target_include_directories(paseo_et_tunnel PRIVATE "${CPP_DIR}")
target_compile_definitions(paseo_et_tunnel PRIVATE ZSTD_DISABLE_ASM=1 ZSTD_LEGACY_SUPPORT=0)
target_compile_options(paseo_et_tunnel PRIVATE -O2 -fvisibility=hidden)
target_link_options(paseo_et_tunnel PRIVATE "-Wl,-z,max-page-size=16384" "-Wl,--exclude-libs,ALL")
