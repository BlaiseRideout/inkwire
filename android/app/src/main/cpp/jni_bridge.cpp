// JNI glue between the Kotlin app and the native client core.
//
// Threading: the Kotlin connection thread calls nativeRunSession(fd), which
// blocks while it receives, decodes and presents frames. The UI thread calls
// nativeSetSurface on SurfaceHolder callbacks and nativeSend for input.
#include <android/native_window_jni.h>
#include <dlfcn.h>
#include <fcntl.h>
#include <jni.h>
#include <unistd.h>

#include <memory>
#include <mutex>
#include <set>
#include <string>

#include "inkwire/log.h"
#include "inkwire/session.h"
#include "inkwire/targets.h"
#include "inkwire_proto.h"

using namespace inkwire;

namespace {

struct App {
    JavaVM *vm = nullptr;
    jobject bridge = nullptr;  // global ref to the Kotlin NativeBridge instance
    jmethodID on_configure = nullptr, on_status = nullptr, on_ended = nullptr, on_refresh = nullptr,
              on_preset = nullptr;

    VkContext ctx;
    DeviceInfo info;

    std::mutex mu;  // guards session pointers + surface objects
    // The session that owns the screen and sends input. A second connection
    // (e.g. USB replugged while on Wi-Fi) runs alongside until its handshake
    // completes, then takes over and the old one is dropped (PROTOCOL.md §1.1).
    Session *session = nullptr;
    std::set<Session *> sessions;
    ANativeWindow *window = nullptr;
    VkSurfaceKHR surface = VK_NULL_HANDLE;
    std::unique_ptr<SwapchainTarget> swap;
    bool low_latency = true;
};

App *from(jlong h) { return reinterpret_cast<App *>(h); }

// Android's performance hint API (ADPF, API 33+), looked up at runtime because
// minSdk is 29. Telling the scheduler how long each frame's work takes against
// the frame interval lets it move the receive thread to a big core and raise
// clocks before frames run late, which matters on a weak SoC.
class PerfHint {
public:
    explicit PerfHint(int32_t tid) {
        void *lib = dlopen("libandroid.so", RTLD_NOW | RTLD_LOCAL);
        if (!lib) return;
        auto get = reinterpret_cast<void *(*)()>(dlsym(lib, "APerformanceHint_getManager"));
        auto create = reinterpret_cast<void *(*)(void *, const int32_t *, size_t, int64_t)>(
            dlsym(lib, "APerformanceHint_createSession"));
        update_ = reinterpret_cast<int (*)(void *, int64_t)>(dlsym(lib, "APerformanceHint_updateTargetWorkDuration"));
        report_ = reinterpret_cast<int (*)(void *, int64_t)>(dlsym(lib, "APerformanceHint_reportActualWorkDuration"));
        close_ = reinterpret_cast<void (*)(void *)>(dlsym(lib, "APerformanceHint_closeSession"));
        if (!get || !create || !update_ || !report_ || !close_) return;
        void *mgr = get();
        if (mgr) session_ = create(mgr, &tid, 1, 11111111);  // 90 Hz until CONFIGURE says otherwise
        if (session_) MV_LOGI("performance hint session active");
    }
    PerfHint(const PerfHint &) = delete;
    PerfHint &operator=(const PerfHint &) = delete;
    ~PerfHint() {
        if (session_) close_(session_);
    }
    void set_refresh(uint32_t mhz) {
        if (session_ && mhz) update_(session_, int64_t(1000000000000ull / mhz));
    }
    void report(uint64_t ns) {
        if (session_ && ns) report_(session_, int64_t(ns));
    }

private:
    void *session_ = nullptr;
    int (*update_)(void *, int64_t) = nullptr;
    int (*report_)(void *, int64_t) = nullptr;
    void (*close_)(void *) = nullptr;
};

JNIEnv *env_for(JavaVM *vm, bool *attached) {
    JNIEnv *env = nullptr;
    *attached = false;
    if (vm->GetEnv(reinterpret_cast<void **>(&env), JNI_VERSION_1_6) == JNI_EDETACHED) {
#if defined(__ANDROID__)
        vm->AttachCurrentThread(&env, nullptr);
#else  // desktop JDK jni.h (syntax checks only)
        vm->AttachCurrentThread(reinterpret_cast<void **>(&env), nullptr);
#endif
        *attached = true;
    }
    return env;
}

void destroy_surface_locked(App *a) {
    // Every live session, not only the current one: each waits for its in-flight present.
    for (Session *s : a->sessions) s->set_target(nullptr);
    if (a->session) a->session->set_target(nullptr);
    if (a->swap) {
        a->swap->destroy();
        a->swap.reset();
    }
    if (a->surface) vkDestroySurfaceKHR(a->ctx.instance, a->surface, nullptr);
    a->surface = VK_NULL_HANDLE;
    if (a->window) ANativeWindow_release(a->window);
    a->window = nullptr;
}

}  // namespace

extern "C" {

JNIEXPORT jlong JNICALL Java_io_github_blaiserideout_inkwire_NativeBridge_nativeCreate(
    JNIEnv *env, jobject self, jint panel_w, jint panel_h, jint phys_w_um, jint phys_h_um, jintArray refresh_mhz,
    jint input_caps, jint max_touch, jint pen_tilt_deg, jstring name, jstring version, jboolean wifi_assist,
    jint preset) {
    auto *a = new App();
    env->GetJavaVM(&a->vm);
    a->bridge = env->NewGlobalRef(self);
    jclass cls = env->GetObjectClass(self);
    a->on_configure = env->GetMethodID(cls, "onConfigure", "(III)V");
    a->on_status = env->GetMethodID(cls, "onStatus", "(Ljava/lang/String;)V");
    a->on_ended = env->GetMethodID(cls, "onEnded", "(ILjava/lang/String;)V");
    a->on_refresh = env->GetMethodID(cls, "onRefresh", "(I)V");
    a->on_preset = env->GetMethodID(cls, "onPreset", "(I)V");

    a->info.panel_width = uint32_t(panel_w);
    a->info.panel_height = uint32_t(panel_h);
    a->info.physical_width_um = uint32_t(phys_w_um);
    a->info.physical_height_um = uint32_t(phys_h_um);
    a->info.input_caps = uint32_t(input_caps);
    a->info.max_touch_points = uint16_t(max_touch);
    a->info.pen_max_tilt_deg = uint16_t(pen_tilt_deg);
    a->info.wifi_assist = wifi_assist;
    a->info.preset = uint8_t(preset);
    jsize n = env->GetArrayLength(refresh_mhz);
    jint *r = env->GetIntArrayElements(refresh_mhz, nullptr);
    for (jsize i = 0; i < n; i++) a->info.refresh_mhz.push_back(uint32_t(r[i]));
    env->ReleaseIntArrayElements(refresh_mhz, r, JNI_ABORT);
    const char *s = env->GetStringUTFChars(name, nullptr);
    a->info.name = s;
    env->ReleaseStringUTFChars(name, s);
    s = env->GetStringUTFChars(version, nullptr);
    a->info.app_version = s;
    env->ReleaseStringUTFChars(version, s);

    if (!a->ctx.init({VK_KHR_SURFACE_EXTENSION_NAME, VK_KHR_ANDROID_SURFACE_EXTENSION_NAME}, true)) {
        MV_LOGE("Vulkan init failed");
        env->DeleteGlobalRef(a->bridge);
        delete a;
        return 0;
    }
    return reinterpret_cast<jlong>(a);
}

JNIEXPORT void JNICALL Java_io_github_blaiserideout_inkwire_NativeBridge_nativeDestroy(JNIEnv *env, jobject, jlong h) {
    App *a = from(h);
    if (!a) return;
    {
        std::lock_guard<std::mutex> lock(a->mu);
        destroy_surface_locked(a);
    }
    a->ctx.destroy();
    env->DeleteGlobalRef(a->bridge);
    delete a;
}

JNIEXPORT jboolean JNICALL Java_io_github_blaiserideout_inkwire_NativeBridge_nativeHasPyroWave(JNIEnv *, jobject,
                                                                                                jlong h) {
    return from(h)->ctx.pyrowave_capable;
}

JNIEXPORT void JNICALL Java_io_github_blaiserideout_inkwire_NativeBridge_nativeSetSurface(JNIEnv *env, jobject, jlong h,
                                                                                          jobject surface) {
    App *a = from(h);
    std::lock_guard<std::mutex> lock(a->mu);
    destroy_surface_locked(a);
    if (!surface) return;
    a->window = ANativeWindow_fromSurface(env, surface);
    auto create = reinterpret_cast<PFN_vkCreateAndroidSurfaceKHR>(
        vkGetInstanceProcAddr(a->ctx.instance, "vkCreateAndroidSurfaceKHR"));
    VkAndroidSurfaceCreateInfoKHR ci{VK_STRUCTURE_TYPE_ANDROID_SURFACE_CREATE_INFO_KHR};
    ci.window = a->window;
    if (!create || create(a->ctx.instance, &ci, nullptr, &a->surface) != VK_SUCCESS) {
        MV_LOGE("vkCreateAndroidSurfaceKHR failed");
        destroy_surface_locked(a);
        return;
    }
    a->swap = std::make_unique<SwapchainTarget>();
    if (!a->swap->create(&a->ctx, a->surface,
                         a->low_latency ? PresentPreference::LowLatency : PresentPreference::Vsync)) {
        destroy_surface_locked(a);
        return;
    }
    if (a->session) {
        a->session->set_target(a->swap.get());
        a->session->redraw();
    }
}

// Blocks for the whole session on fd (AOA accessory or TCP socket). The caller
// keeps ownership of fd and closes it afterwards.
JNIEXPORT void JNICALL Java_io_github_blaiserideout_inkwire_NativeBridge_nativeRunSession(JNIEnv *env, jobject,
                                                                                          jlong h, jint fd,
                                                                                          jstring wifi_addrs,
                                                                                          jstring link_name,
                                                                                          jboolean user_opened) {
    App *a = from(h);
    JavaVM *vm = a->vm;
    jobject bridge = a->bridge;
    jmethodID on_configure = a->on_configure, on_status = a->on_status, on_ended = a->on_ended;
    DeviceInfo info;
    {
        std::lock_guard<std::mutex> lock(a->mu);
        info = a->info;
    }
    const char *wa = env->GetStringUTFChars(wifi_addrs, nullptr);
    info.wifi_addrs = wa;
    env->ReleaseStringUTFChars(wifi_addrs, wa);
    const char *ln = env->GetStringUTFChars(link_name, nullptr);
    info.link_name = ln;
    env->ReleaseStringUTFChars(link_name, ln);
    info.user_opened = user_opened;
    info.async_present = true;

    // A Wi-Fi connection while a session runs may be the host dialling us for
    // that session's aux link (PROTOCOL.md §8 step 2b: its firewall dropped
    // ours). It says so at once with AUX_HELLO; anything else is a new primary.
    if (info.link_name.rfind("Wi-Fi", 0) == 0) {
        bool active;
        {
            std::lock_guard<std::mutex> lock(a->mu);
            active = a->session != nullptr;
        }
        uint8_t token[16];
        if (active && Session::read_aux_hello(fd, 300, token)) {
            std::lock_guard<std::mutex> lock(a->mu);
            int own = fcntl(fd, F_DUPFD_CLOEXEC, 0);  // the caller closes fd
            if (own < 0) return;
            if (a->session) a->session->accept_aux(own, token);
            else ::close(own);
            return;
        }
    }

    Session *self = nullptr;
    SessionCallbacks cb;
    PerfHint hint{int32_t(gettid())};  // run_primary runs on this thread
    cb.on_frame_work = [&hint](uint64_t ns) { hint.report(ns); };
    cb.on_configure = [&, vm, bridge, on_configure](uint32_t w, uint32_t hh, uint32_t r) {
        {
            // Handshake done on this stream: it takes over the screen.
            std::lock_guard<std::mutex> lock(a->mu);
            if (a->session != self) {
                Session *old = a->session;
                if (old) {
                    old->set_target(nullptr);
                    old->stop();
                }
                a->session = self;
                self->set_target(a->swap.get());
                MV_LOGI("new connection took over the session");
            }
        }
        hint.set_refresh(r);
        bool att;
        JNIEnv *e = env_for(vm, &att);
        e->CallVoidMethod(bridge, on_configure, jint(w), jint(hh), jint(r));
        if (att) vm->DetachCurrentThread();
    };
    cb.on_status = [=](const std::string &s) {
        bool att;
        JNIEnv *e = env_for(vm, &att);
        jstring js = e->NewStringUTF(s.c_str());
        e->CallVoidMethod(bridge, on_status, js);
        e->DeleteLocalRef(js);
        if (att) vm->DetachCurrentThread();
    };
    jmethodID on_refresh = a->on_refresh, on_preset = a->on_preset;
    auto call_int = [=](jmethodID m, int v) {
        bool att;
        JNIEnv *e = env_for(vm, &att);
        e->CallVoidMethod(bridge, m, jint(v));
        if (att) vm->DetachCurrentThread();
    };
    cb.on_refresh = [=, &hint](uint32_t mhz) {
        hint.set_refresh(mhz);  // the host's stream rate sets the frame budget
        call_int(on_refresh, int(mhz));
    };
    cb.on_preset = [=](uint8_t v, uint8_t flags) {
        {
            std::lock_guard<std::mutex> lock(a->mu);
            a->info.preset = v;  // new connections announce the latest choice
        }
        call_int(on_preset, v | (int(flags) << 8));  // Kotlin unpacks
    };
    Session session(&a->ctx, info, cb);
    self = &session;
    {
        std::lock_guard<std::mutex> lock(a->mu);
        a->sessions.insert(&session);
        if (!a->session) {
            a->session = &session;
            session.set_target(a->swap.get());
        }
    }
    session.run_primary(fd);
    bool was_current;
    {
        std::lock_guard<std::mutex> lock(a->mu);
        a->sessions.erase(&session);
        was_current = a->session == &session;
        if (was_current) a->session = nullptr;
        // Its presenting thread runs until the session is destroyed (end of this
        // function), and the surface may go away before that: once it's no longer
        // a->session, destroy_surface_locked wouldn't detach it, and a present
        // then used a destroyed swapchain (crash when the host ended the session).
        session.set_target(nullptr);
    }
    // A stream that was replaced (or never took over) ends quietly.
    int kind = was_current ? session.end_kind() : END_REPLACED;
    jstring js = env->NewStringUTF(session.end_reason().c_str());
    env->CallVoidMethod(bridge, on_ended, jint(kind), js);
    env->DeleteLocalRef(js);
}

JNIEXPORT void JNICALL Java_io_github_blaiserideout_inkwire_NativeBridge_nativeStopSession(JNIEnv *, jobject, jlong h) {
    App *a = from(h);
    std::lock_guard<std::mutex> lock(a->mu);
    for (Session *s : a->sessions) s->stop();
}

// Intentional end from the tablet: BYE reason 1, then tear down.
JNIEXPORT void JNICALL Java_io_github_blaiserideout_inkwire_NativeBridge_nativeEndSession(JNIEnv *, jobject, jlong h) {
    App *a = from(h);
    std::lock_guard<std::mutex> lock(a->mu);
    if (a->session) a->session->end(INKW_BYE_USER, "Ended on the tablet");
}

JNIEXPORT void JNICALL Java_io_github_blaiserideout_inkwire_NativeBridge_nativeReportRefresh(JNIEnv *, jobject, jlong h,
                                                                                             jint mhz) {
    App *a = from(h);
    std::lock_guard<std::mutex> lock(a->mu);
    if (a->session) a->session->report_refresh(uint32_t(mhz));
}

JNIEXPORT void JNICALL Java_io_github_blaiserideout_inkwire_NativeBridge_nativeSetPreset(JNIEnv *, jobject, jlong h,
                                                                                         jint preset) {
    App *a = from(h);
    std::lock_guard<std::mutex> lock(a->mu);
    a->info.preset = uint8_t(preset);
    if (a->session) a->session->set_preset(uint8_t(preset));
}

JNIEXPORT jstring JNICALL Java_io_github_blaiserideout_inkwire_NativeBridge_nativeDebugStats(JNIEnv *env, jobject,
                                                                                            jlong h) {
    App *a = from(h);
    std::string text;
    {
        std::lock_guard<std::mutex> lock(a->mu);
        text = a->session ? format_debug_stats(a->session->debug_stats()) : "Stats: not connected";
    }
    return env->NewStringUTF(text.c_str());
}

// The user changed the tablet's refresh setting: future HELLOs and the current
// host learn the new native target ([0]).
JNIEXPORT void JNICALL Java_io_github_blaiserideout_inkwire_NativeBridge_nativeSetDisplayModes(JNIEnv *env, jobject,
                                                                                               jlong h,
                                                                                               jintArray refresh_mhz) {
    App *a = from(h);
    std::vector<uint32_t> v;
    jsize n = env->GetArrayLength(refresh_mhz);
    jint *r = env->GetIntArrayElements(refresh_mhz, nullptr);
    for (jsize i = 0; i < n; i++) v.push_back(uint32_t(r[i]));
    env->ReleaseIntArrayElements(refresh_mhz, r, JNI_ABORT);
    std::lock_guard<std::mutex> lock(a->mu);
    a->info.refresh_mhz = v;
    if (a->session) a->session->set_display_modes(v);
}

// Sends one message whose payload the Kotlin side has laid out in a direct
// ByteBuffer (little endian, PROTOCOL.md §7).
JNIEXPORT jboolean JNICALL Java_io_github_blaiserideout_inkwire_NativeBridge_nativeSend(JNIEnv *env, jobject, jlong h,
                                                                                        jint type, jobject buf,
                                                                                        jint len) {
    App *a = from(h);
    void *p = env->GetDirectBufferAddress(buf);
    if (!p) return false;
    // Session::send is thread-safe; the session pointer is only cleared after
    // run_primary returns, under mu.
    std::lock_guard<std::mutex> lock(a->mu);
    return a->session && a->session->send(uint16_t(type), p, uint32_t(len));
}

JNIEXPORT void JNICALL Java_io_github_blaiserideout_inkwire_NativeBridge_nativeSetLowLatency(JNIEnv *, jobject, jlong h,
                                                                                             jboolean on) {
    from(h)->low_latency = on;
}

}  // extern "C"
