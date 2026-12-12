cmake_minimum_required(VERSION 3.22)
project(inkwire_jni CXX C)

# The platform-neutral core lives in android/native and is also built on
# Linux for tests.
add_subdirectory(${CMAKE_CURRENT_LIST_DIR}/../../../../native ${CMAKE_BINARY_DIR}/core)

add_library(inkwire SHARED jni_bridge.cpp)
target_compile_definitions(inkwire PRIVATE VK_USE_PLATFORM_ANDROID_KHR=1)
target_link_libraries(inkwire PRIVATE inkwire_core android log)
target_compile_options(inkwire PRIVATE -Wall -Wextra -Wno-missing-field-initializers)
# 16 KB page size support (required for new apps on Android 15+ devices).
target_link_options(inkwire PRIVATE "-Wl,-z,max-page-size=16384")

add_library(inkwire_evdev SHARED evdev_grab.cpp)
target_compile_options(inkwire_evdev PRIVATE -Wall -Wextra)
target_link_options(inkwire_evdev PRIVATE "-Wl,-z,max-page-size=16384")
