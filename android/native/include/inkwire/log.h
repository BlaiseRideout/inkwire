#pragma once
#include <cstdint>
#include <ctime>

#if defined(__ANDROID__)
#include <android/log.h>
#define MV_LOGI(...) __android_log_print(ANDROID_LOG_INFO, "inkwire", __VA_ARGS__)
#define MV_LOGW(...) __android_log_print(ANDROID_LOG_WARN, "inkwire", __VA_ARGS__)
#define MV_LOGE(...) __android_log_print(ANDROID_LOG_ERROR, "inkwire", __VA_ARGS__)
#else
#include <cstdio>
#define MV_LOGI(...) (std::fprintf(stderr, "[inkwire I] " __VA_ARGS__), std::fputc('\n', stderr))
#define MV_LOGW(...) (std::fprintf(stderr, "[inkwire W] " __VA_ARGS__), std::fputc('\n', stderr))
#define MV_LOGE(...) (std::fprintf(stderr, "[inkwire E] " __VA_ARGS__), std::fputc('\n', stderr))
#endif

namespace inkwire {
// CLOCK_MONOTONIC in ns. On Android this is the same base as MotionEvent times
// (SystemClock.uptimeMillis / getEventTimeNanos), so input and frame timestamps
// share one clock.
inline uint64_t now_ns() {
    timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return uint64_t(ts.tv_sec) * 1000000000ull + uint64_t(ts.tv_nsec);
}
}  // namespace inkwire
