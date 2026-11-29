cmake_minimum_required(VERSION 3.22)
project(inkwire_client_core CXX C)

# Platform-neutral client core: protocol engine, tile decoding, Vulkan
# compositor. Built into the Android app (via app/src/main/cpp) and on Linux for
# tests (lavapipe gives a software Vulkan device in CI).

set(CMAKE_CXX_STANDARD 17)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_POSITION_INDEPENDENT_CODE ON)

option(INKWIRE_WITH_PYROWAVE "Build PyroWave GPU decode (needs third_party/pyrowave + Granite)" OFF)
option(INKWIRE_BUILD_TESTS "Build Linux tests" OFF)
set(INKWIRE_THIRD_PARTY "${CMAKE_CURRENT_LIST_DIR}/../third_party" CACHE PATH "Vendored sources (git submodules)")

include(cmake/granite.cmake)

# --- zstd and lz4 from vendored sources (F-Droid: no prebuilts) -------------
set(LZ4_DIR "${INKWIRE_THIRD_PARTY}/lz4/lib")
set(ZSTD_DIR "${INKWIRE_THIRD_PARTY}/zstd/lib")
set(INKWIRE_CODEC_DEFS "")
set(INKWIRE_CODEC_LIBS "")
if(EXISTS "${LZ4_DIR}/lz4.c")
  add_library(inkwire_lz4 STATIC "${LZ4_DIR}/lz4.c")
  target_include_directories(inkwire_lz4 PUBLIC "${LZ4_DIR}")
  list(APPEND INKWIRE_CODEC_LIBS inkwire_lz4)
  list(APPEND INKWIRE_CODEC_DEFS INKWIRE_WITH_LZ4=1)
else()
  find_path(LZ4_INCLUDE lz4.h)
  find_library(LZ4_LIB lz4)
  if(LZ4_INCLUDE AND LZ4_LIB)
    add_library(inkwire_lz4 INTERFACE)
    target_include_directories(inkwire_lz4 INTERFACE "${LZ4_INCLUDE}")
    target_link_libraries(inkwire_lz4 INTERFACE "${LZ4_LIB}")
    list(APPEND INKWIRE_CODEC_LIBS inkwire_lz4)
    list(APPEND INKWIRE_CODEC_DEFS INKWIRE_WITH_LZ4=1)
  else()
    message(FATAL_ERROR "LZ4 is mandatory (protocol §4.4): init third_party/lz4")
  endif()
endif()
if(EXISTS "${ZSTD_DIR}/zstd.h")
  file(GLOB ZSTD_SRC "${ZSTD_DIR}/common/*.c" "${ZSTD_DIR}/decompress/*.c")
  add_library(inkwire_zstd STATIC ${ZSTD_SRC})
  target_include_directories(inkwire_zstd PUBLIC "${ZSTD_DIR}")
  target_compile_definitions(inkwire_zstd PRIVATE ZSTD_DISABLE_ASM=1 ZSTD_LEGACY_SUPPORT=0)
  list(APPEND INKWIRE_CODEC_LIBS inkwire_zstd)
  list(APPEND INKWIRE_CODEC_DEFS INKWIRE_WITH_ZSTD=1)
else()
  find_path(ZSTD_INCLUDE zstd.h)
  find_library(ZSTD_LIB zstd)
  if(ZSTD_INCLUDE AND ZSTD_LIB)
    add_library(inkwire_zstd INTERFACE)
    target_include_directories(inkwire_zstd INTERFACE "${ZSTD_INCLUDE}")
    target_link_libraries(inkwire_zstd INTERFACE "${ZSTD_LIB}")
    list(APPEND INKWIRE_CODEC_LIBS inkwire_zstd)
    list(APPEND INKWIRE_CODEC_DEFS INKWIRE_WITH_ZSTD=1)
  endif()
endif()

add_library(inkwire_core STATIC
  src/stream_io.cpp
  src/tile_codec.cpp
  src/vk_context.cpp
  src/compositor.cpp
  src/targets.cpp
  src/session.cpp
  src/pyrowave_stage.cpp
)
target_include_directories(inkwire_core PUBLIC include shaders "${CMAKE_CURRENT_LIST_DIR}/../../protocol")
target_compile_definitions(inkwire_core PRIVATE ${INKWIRE_CODEC_DEFS})
target_link_libraries(inkwire_core PUBLIC granite-volk granite-volk-headers ${INKWIRE_CODEC_LIBS})
if(NOT ANDROID)
  find_package(Threads REQUIRED)
  target_link_libraries(inkwire_core PUBLIC Threads::Threads)
endif()
target_compile_options(inkwire_core PRIVATE -Wall -Wextra -Wno-missing-field-initializers)

if(INKWIRE_WITH_PYROWAVE)
  include(cmake/pyrowave.cmake)
  target_link_libraries(inkwire_core PUBLIC inkwire_pyrowave_c)
  target_compile_definitions(inkwire_core PRIVATE INKWIRE_WITH_PYROWAVE=1)
  target_sources(inkwire_core PRIVATE src/pyrowave_stage_impl.cpp)
endif()

if(INKWIRE_BUILD_TESTS)
  enable_testing()
  add_executable(inkwire_tests tests/test_main.cpp)
  target_link_libraries(inkwire_tests PRIVATE inkwire_core ${INKWIRE_CODEC_LIBS})
  if(TARGET inkwire_zstd AND EXISTS "${ZSTD_DIR}/compress")
    # The app only decompresses; tests also need the compressor.
    file(GLOB ZSTD_CSRC "${ZSTD_DIR}/compress/*.c")
    add_library(inkwire_zstd_compress STATIC ${ZSTD_CSRC})
    target_include_directories(inkwire_zstd_compress PUBLIC "${ZSTD_DIR}" "${ZSTD_DIR}/common")
    target_link_libraries(inkwire_tests PRIVATE inkwire_zstd_compress inkwire_zstd)
  endif()
  target_compile_definitions(inkwire_tests PRIVATE ${INKWIRE_CODEC_DEFS})
  if(INKWIRE_WITH_PYROWAVE)
    target_compile_definitions(inkwire_tests PRIVATE INKWIRE_WITH_PYROWAVE=1)
  endif()
  add_test(NAME inkwire_tests COMMAND inkwire_tests)
endif()
