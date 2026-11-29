#pragma once
#include <atomic>
#include <cstdint>
#include <deque>
#include <functional>
#include <memory>
#include <mutex>
#include <string>
#include <thread>
#include <vector>

#include "inkwire/compositor.h"
#include "inkwire/stream_io.h"

namespace inkwire {

class PyroWaveStage;

struct DeviceInfo {
    uint32_t panel_width = 0, panel_height = 0;
    uint32_t physical_width_um = 0, physical_height_um = 0;
    uint32_t input_caps = 0;
    uint16_t max_touch_points = 10;
    uint16_t pen_max_tilt_deg = 0;
    uint32_t max_rx_kbps = 0;
    std::vector<uint32_t> refresh_mhz;
    std::string name, app_version;
    bool wifi_assist = false;  // accept AUX_OFFER and open the Wi-Fi refine link
};

struct SessionCallbacks {
    // CONFIGURE arrived: the app should switch the panel to refresh_mhz.
    std::function<void(uint32_t w, uint32_t h, uint32_t refresh_mhz)> on_configure;
    // Human-readable status for the UI ("connected to <host>", "disconnected").
    std::function<void(const std::string &)> on_status;
};

// Protocol engine for one host session (PROTOCOL.md v0.1). The primary link's
// receive thread decodes and presents frames directly, with no hand-off to
// another thread, which keeps the receive-to-present path short.
class Session {
public:
    Session(VkContext *ctx, DeviceInfo info, SessionCallbacks cb);
    ~Session();

    // Blocking: runs the primary link on fd until it closes. Does not close fd.
    void run_primary(int fd);
    // Asks the session to stop; unblocks by shutting down the fds.
    void stop();

    // Surface lifecycle (UI thread). Target may be null while there is no surface.
    void set_target(PresentTarget *target);
    // Present the current canvas again (e.g. after surface recreation).
    void redraw();

    // Sends an input or device message (payload in wire layout) on the primary link.
    bool send(uint16_t type, const void *payload, uint32_t len);
    bool connected() const { return writer_ != nullptr; }

    // Test hooks.
    Compositor *compositor() { return compositor_.get(); }
    uint64_t frames_presented() const { return frames_presented_; }
    uint64_t refines_applied() const { return refines_applied_; }
    uint64_t refines_dropped() const { return refines_dropped_; }
    // Runs an aux link (normally started internally from AUX_OFFER).
    void run_aux(int fd, const uint8_t token[16]);

private:
    struct PendingRefine {
        uint32_t base_frame_id, config_id;
        uint32_t x, y, w, h;
        std::vector<uint8_t> rgbx;
    };

    bool handshake();
    bool handle_configure(const uint8_t *p, uint32_t len);
    bool read_frame(FdReader &r, const uint8_t *begin, uint32_t len, uint16_t flags);
    void mark_cells(uint32_t x, uint32_t y, uint32_t w, uint32_t h, uint32_t frame_id);
    bool cells_older_or_equal(uint32_t x, uint32_t y, uint32_t w, uint32_t h, uint32_t base) const;
    void drain_refines(Compositor::Slot *slot);  // frame_mu_ held
    bool commit(Compositor::Slot *slot, uint64_t *present_ns);
    void start_aux(const uint8_t *p, uint32_t len);
    void maybe_send_stats();

    VkContext *ctx_;
    DeviceInfo info_;
    SessionCallbacks cb_;
    std::unique_ptr<Compositor> compositor_;
    std::unique_ptr<PyroWaveStage> pyrowave_;
    std::unique_ptr<FdWriter> writer_;
    std::mutex target_mu_;
    PresentTarget *target_ = nullptr;

    // Current configuration.
    std::atomic<uint32_t> config_id_{0};
    uint32_t width_ = 0, height_ = 0, refresh_mhz_ = 0, tile_size_ = 64;
    bool configured_ = false;

    // Per-cell frame id of the last primary update (REFINE staleness, §8).
    std::mutex frame_mu_;
    uint32_t cells_x_ = 0, cells_y_ = 0;
    std::vector<uint32_t> cell_frame_;
    std::deque<PendingRefine> refines_;
    uint64_t last_present_ns_ = 0;

    std::atomic<bool> stop_{false};
    std::vector<int> fds_;
    std::mutex fds_mu_;
    std::vector<std::thread *> aux_threads_;

    std::atomic<uint64_t> frames_presented_{0}, refines_applied_{0}, refines_dropped_{0};
    // STATS accumulation
    uint64_t stats_t0_ = 0;
    uint32_t stats_frames_ = 0;
    uint64_t stats_decode_sum_ = 0;
    uint32_t stats_decode_max_ = 0;
};

}  // namespace inkwire
