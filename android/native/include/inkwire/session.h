#pragma once
#include <array>
#include <atomic>
#include <condition_variable>
#include <cstdint>
#include <deque>
#include <functional>
#include <memory>
#include <mutex>
#include <string>
#include <thread>
#include <unordered_map>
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
    // Accept AUX_OFFER and open the Wi-Fi link next to USB (PROTOCOL.md §8):
    // refinement, a copy of the input, and a stand-by that takes over if USB drops.
    bool wifi_assist = false;
    // End the session if the primary link is silent this long. The host PINGs
    // once a second, so silence means the cable, Wi-Fi or host is gone.
    int idle_timeout_ms = 3000;
    // "ip:port,..." where the host can reach us over Wi-Fi (empty if disabled).
    std::string wifi_addrs;
    // 0 = prefer responsiveness, 1 = prefer quality (drop refresh before going lossy).
    uint8_t preset = 0;
    // How this stream reached us ("USB (accessory)", "Wi-Fi 192.168.1.5"), for the stats overlay.
    // The user just opened the app (HELLO_DEVICE flag USER_OPENED, §4).
    bool user_opened = false;
    // Present on a thread of its own (the app): frames are decoded, queued and
    // acked without waiting for a screen image, and each present shows the
    // newest canvas. Off (tests): every frame is presented before its ack.
    bool async_present = false;
    std::string link_name;
};

// One second of measurements for the debug overlay (and the host via STATS).
// Rates are per second over the last completed window. -1 means unknown.
struct DebugStats {
    bool valid = false;
    std::string link;
    bool aux_connected = false;
    float window_s = 0;
    float fps_received = 0, fps_presented = 0, refresh_hz = 0;
    float decode_mean_ms = 0, decode_max_ms = 0;
    // Host capture to present on the tablet (needs HOST_STATS clock offset).
    float latency_mean_ms = -1, latency_max_ms = -1;
    // First byte of the frame received to present, measured on the tablet alone.
    float receive_to_present_ms = 0;
    float primary_rx_mbps = 0, aux_rx_mbps = 0;
    // Updates by kind: bitrate and share of updated pixels.
    float lossless_mbps = 0, lossless_ratio = 0, lossless_share = 0;
    float pyrowave_mbps = 0, pyrowave_share = 0;
    float refine_mbps = 0, refines_per_s = 0;
    // Striped frames (§8.3): per second, and parts that missed the deadline
    // or arrived after their frame was shown.
    float striped_fps = 0;
    uint32_t stripe_missed = 0, stripe_late = 0;
    // Where "receive to screen" went, per presented frame, ms: waiting for a
    // free frame slot (GPU behind), reading the frame's bytes off the link,
    // waiting for its Wi-Fi part, waiting for a screen image, the submit and
    // present calls; and the GPU's own time per frame (-1 = not measured).
    float slot_wait_ms = 0, data_wait_ms = 0, aux_wait_ms = 0, acquire_ms = 0, present_ms = 0;
    float gpu_ms = -1, gpu_pyrowave_ms = -1;
    // From HOST_STATS.
    bool host_valid = false;
    float budget_primary_mbps = 0, budget_aux_mbps = 0, rtt_ms = 0;
    float host_capture_fps = 0, host_skipped_fps = 0, encode_ms = 0, input_ms = -1;
    float host_tx_primary_mbps = 0, host_tx_aux_mbps = 0;
    float host_compressed_fps = 0, host_refresh_hz = 0;
    // Host encoder time per frame and its parts (-1 = host doesn't say).
    float host_encode_cpu_ms = -1, host_pan_ms = 0, host_lossless_ms = 0, host_pyrowave_ms = 0;
};

// Multi-line text for the overlay.
std::string format_debug_stats(const DebugStats &s);

struct SessionCallbacks {
    // CONFIGURE arrived: the app should switch the panel to refresh_mhz.
    std::function<void(uint32_t w, uint32_t h, uint32_t refresh_mhz)> on_configure;
    // Human-readable status for the UI ("connected to <host>", "disconnected").
    std::function<void(const std::string &)> on_status;
    // SET_REFRESH: the host wants a different panel refresh rate (live, no reset).
    std::function<void(uint32_t refresh_mhz)> on_refresh;
    // PREFERENCES from the host (tray toggle): keep the tablet menu in sync.
    std::function<void(uint8_t preset, uint8_t flags)> on_preset;
    // The session is over. kind is an EndKind; message is for the UI.
    std::function<void(int kind, const std::string &message)> on_ended;
    // Per frame, on the receive thread: time from the frame's first byte to its
    // present (for the platform's CPU performance hints).
    std::function<void(uint64_t work_ns)> on_frame_work;
};

// How a session ended (PROTOCOL.md §1.1). LOST means the link went away
// without BYE: the host keeps the monitor and reconnects, so the device keeps
// the last frame on screen (dimmed) and waits.
enum EndKind {
    END_LOST = 0,
    END_ENDED = 1,         // BYE from either side: intentional end
    END_HOST_SUSPEND = 4,  // host going to sleep; it reconnects after resume
    END_REPLACED = 5,      // a newer session took over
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
    // Asks the session to stop; unblocks the receive threads.
    void stop();
    // Sends BYE (PROTOCOL.md §6) and stops. reason: INKW_BYE_*.
    void end(uint32_t reason, const std::string &message);
    // Why the session ended, for the UI.
    std::string end_reason() const;
    int end_kind() const;
    // HELLO_HOST session_id (all zero until received). Equal ids across streams
    // mean the same desktop session reconnected (PROTOCOL.md §1.1).
    std::array<uint8_t, 16> host_session_id() const;

    // Surface lifecycle (UI thread). Target may be null while there is no surface.
    void set_target(PresentTarget *target);
    // Present the current canvas again (e.g. after surface recreation).
    void redraw();

    // Sends an input or device message (payload in wire layout) on the primary
    // link. Input (TOUCH/PEN/KEY) gets a sequence number and also goes over the
    // Wi-Fi aux link when there is one, so it arrives by whichever is faster.
    bool send(uint16_t type, const void *payload, uint32_t len);
    bool connected() const {
        std::lock_guard<std::mutex> lock(writer_mu_);
        return writer_ != nullptr;
    }
    // The panel is now running at mhz (after SET_REFRESH or any mode change):
    // reported to the host in STATS right away and in later STATS.
    void report_refresh(uint32_t mhz);
    // User changed the quality/responsiveness preset on the tablet.
    void set_preset(uint8_t preset);
    // Tells the host the user changed the tablet's refresh setting (DISPLAY_MODES,
    // [0] = native target). The host answers with SET_REFRESH.
    void set_display_modes(const std::vector<uint32_t> &refresh_mhz);

    // Latest completed one-second window (any thread).
    DebugStats debug_stats() const;

    // Test hooks.
    Compositor *compositor() { return compositor_.get(); }
    uint64_t frames_presented() const { return frames_presented_; }
    uint64_t refines_applied() const { return refines_applied_; }
    uint64_t refines_dropped() const { return refines_dropped_; }
    uint64_t stripes_late() const { return stripes_late_; }
    // Late striped parts shown like a refinement (§8.3).
    uint64_t stripes_late_shown() const { return stripes_late_shown_; }
    // Runs an aux link (normally started internally from AUX_OFFER). Returns
    // true if it was promoted to primary (AUX_PROMOTE): the primary thread then
    // owns fd and closes it.
    bool run_aux(int fd, const uint8_t token[16]);
    // The host may dial the tablet for the aux link instead (§8 step 2b): a
    // connection whose first message is AUX_HELLO. Waits up to timeout_ms
    // for one; if it is, reads it and fills token. Otherwise reads nothing.
    static bool read_aux_hello(int fd, int timeout_ms, uint8_t token[16]);
    // Runs such a connection as this session's aux link, on its own thread,
    // if token matches the last AUX_OFFER and no aux link is up. Takes
    // ownership of fd (closed if refused).
    bool accept_aux(int fd, const uint8_t token[16]);
    uint64_t promotions() const { return promotions_; }
    bool aux_connected() const { return aux_connected_; }

private:
    struct PendingRefine {
        uint32_t base_frame_id, config_id;
        uint32_t x, y, w, h;
        std::vector<uint8_t> rgb;
        // A late striped part (§8.3) rather than a REFINE: reported with
        // STRIPE_LATE. drop: not shown whatever the cells (PyroWave).
        bool late = false, drop = false;
    };

    // How serve() ended: the stream died (maybe recoverable by promoting the
    // aux link), or the session is over (BYE, protocol error, stop()).
    enum class Served { LOST, ENDED };
    Served serve(FdReader &reader);
    // After the primary died: waits for the host to promote the aux link.
    // Returns its reader (and sets writer_), or null.
    std::unique_ptr<FdReader> await_promotion();
    std::shared_ptr<FdWriter> writer() const {
        std::lock_guard<std::mutex> lock(writer_mu_);
        return writer_;
    }
    bool handshake(FdWriter &w);
    // Wakes every blocked read and wait so the session winds down; stop() also
    // shuts the sockets down.
    void wake_all();
    std::vector<uint8_t> bye_;  // BYE to send as the session closes (end()); guarded by reason_mu_
    bool handle_configure(const uint8_t *p, uint32_t len);
    bool read_frame(FdReader &r, const uint8_t *begin, uint32_t len, uint16_t flags);
    void mark_cells(uint32_t x, uint32_t y, uint32_t w, uint32_t h, uint32_t frame_id);
    bool cells_older_or_equal(uint32_t x, uint32_t y, uint32_t w, uint32_t h, uint32_t base) const;
    // Applies the parts of r in cells no newer frame has touched.
    bool apply_fresh_cells(Compositor::Slot *slot, const PendingRefine &r);
    void drain_refines(Compositor::Slot *slot);  // frame_mu_ held
    // Sends the STRIPE_LATE reports drain_refines collected (frame_mu_ held,
    // so they follow the frame's FRAME_ACK on the wire).
    void send_late_reports();
    // Aux thread: presents waiting refinement once a refresh interval has
    // passed since the last present, unless the primary is mid-frame.
    bool present_refines(uint64_t interval_ns);

    // One update of a striped frame that came over Wi-Fi (§8.3). Tiles are
    // decoded on the aux thread (rgb); PyroWave keeps its message payload.
    struct StripedUpdate {
        uint16_t type;
        uint32_t x, y, w, h;
        std::vector<uint8_t> data;
    };
    struct StripeSet {
        uint32_t config_id = 0;
        std::vector<StripedUpdate> ups;
        uint64_t done_us = 0;  // when the latest one arrived
    };
    // Waits until frame_id's n striped updates have arrived or deadline_us
    // passes, then takes what arrived. Later arrivals for it are dropped.
    StripeSet take_stripes(uint32_t frame_id, uint32_t n, uint64_t deadline_us);
    void handle_stripe(const uint8_t *p, uint32_t len);
    bool commit(Compositor::Slot *slot, uint64_t *present_ns, Compositor::PresentInfo *info = nullptr);
    void start_aux(const uint8_t *p, uint32_t len);
    void maybe_send_stats();

    VkContext *ctx_;
    DeviceInfo info_;
    SessionCallbacks cb_;
    std::unique_ptr<Compositor> compositor_;
    std::unique_ptr<PyroWaveStage> pyrowave_;
    mutable std::mutex writer_mu_;
    std::shared_ptr<FdWriter> writer_;
    // Wi-Fi aux link (§8): writer for input copies and PONGs, its fd (to close
    // it when it can't keep up), and the hand-over to the primary thread.
    std::mutex aux_mu_;
    std::shared_ptr<FdWriter> aux_writer_;
    int aux_fd_ = -1;
    // Token of the last AUX_OFFER (for a host that dials us, §8 step 2b).
    uint8_t offered_token_[16] = {};
    bool offered_ = false;
    std::condition_variable promote_cv_;
    std::unique_ptr<FdReader> promoted_reader_;
    int promoted_fd_ = -1;
    std::atomic<uint64_t> promotions_{0};
    // Input sequence (header flags), one counter for both links.
    std::mutex input_mu_;
    uint16_t input_seq_ = 0;
    void drop_aux();
    std::mutex target_mu_;
    PresentTarget *target_ = nullptr;
    // Presenting thread (DeviceInfo::async_present). present_wait_mu_ guards
    // present_want_ (latest canvas frame to show).
    std::thread presenter_;
    std::mutex present_wait_mu_;
    std::condition_variable present_cv_;
    uint64_t present_want_ = 0;
    void present_loop();
    void request_present(uint64_t frame);
    // Frames waiting to be shown, for latency stats, and what presents
    // measured since the last stats window; present_stats_mu_.
    struct Unshown {
        uint64_t canvas_frame, first_us, capture_us;
    };
    struct PresentAcc {
        uint32_t presents = 0, frames = 0, lat_n = 0, lat_max = 0;
        uint64_t acquire_sum = 0, call_sum = 0, local_sum = 0, lat_sum = 0;
    };
    std::mutex present_stats_mu_;
    std::deque<Unshown> unshown_;
    PresentAcc present_acc_;

    // Current configuration.
    std::atomic<uint32_t> config_id_{0};
    uint32_t width_ = 0, height_ = 0, refresh_mhz_ = 0, tile_size_ = 64;
    bool configured_ = false;
    // CONFIGURE accepted: input may go out. Before that the host still reads
    // the handshake and would take input as a broken HELLO_DEVICE.
    std::atomic<bool> input_ready_{false};

    // Per-cell frame id of the last primary update (REFINE staleness, §8).
    std::mutex frame_mu_;
    uint32_t cells_x_ = 0, cells_y_ = 0;
    std::vector<uint32_t> cell_frame_;
    std::deque<PendingRefine> refines_;
    // REFINEs from the aux thread, moved into refines_ under frame_mu_. (The
    // aux thread never blocks on frame_mu_: the primary may hold it while it
    // waits for a frame's striped part from that same thread.)
    std::mutex refine_in_mu_;
    std::deque<PendingRefine> refine_inbox_;
    // Striped parts by frame id, and the last frame whose parts were taken.
    std::mutex stripe_mu_;
    std::condition_variable stripe_cv_;
    std::deque<std::pair<uint32_t, StripeSet>> stripes_;
    uint32_t stripes_taken_ = 0;
    bool stripes_taken_any_ = false;
    std::atomic<uint64_t> stripes_late_{0}, stripes_late_shown_{0};
    // STRIPE_LATE reports (frame_id, applied) waiting to be sent; frame_mu_.
    std::vector<std::pair<uint32_t, bool>> late_reports_;
    // Last frame read from the primary; a REFINE based on a newer frame waits
    // for it (that frame may still be on its way and overwrite the area).
    uint32_t last_frame_id_ = 0;
    bool have_frame_ = false;
    uint64_t last_present_ns_ = 0;

    std::atomic<bool> stop_{false};
    int wake_fd_ = -1;  // eventfd signalled by stop()
    // Wakes only the primary stream's reader: the aux link was promoted while
    // the primary read was still blocked on a dead cable.
    int primary_wake_fd_ = -1;
    mutable std::mutex reason_mu_;
    std::string end_reason_;
    void set_end_reason(const std::string &r, int kind);
    int end_kind_ = END_LOST;
    std::array<uint8_t, 16> host_session_id_{};
    std::vector<int> fds_;
    std::mutex fds_mu_;
    std::vector<std::thread *> aux_threads_;

    std::atomic<uint32_t> actual_refresh_mhz_{0};
    std::atomic<uint8_t> preset_{0};
    void handle_set_refresh(const uint8_t *p, uint32_t len);
    std::atomic<uint64_t> frames_presented_{0}, refines_applied_{0}, refines_dropped_{0};
    // Stats window, owned by the primary thread; aux counters are cumulative atomics.
    struct Window {
        uint64_t t0 = 0, rx0 = 0, aux_rx0 = 0, refine_bytes0 = 0, refine_px0 = 0, refines0 = 0;
        uint32_t frames_rx = 0, frames_presented = 0;
        uint64_t decode_sum = 0;
        uint32_t decode_max = 0;
        uint64_t lat_sum = 0, local_sum = 0;
        uint32_t lat_max = 0, lat_n = 0;
        uint64_t lossless_bytes = 0, lossless_raw = 0, lossless_px = 0, pw_bytes = 0, pw_px = 0;
        uint64_t half_px = 0;  // HALF_TILE rects (§5.10)
        uint32_t striped = 0, stripe_missed = 0;
        uint64_t slot_wait_sum = 0, data_wait_sum = 0, aux_wait_sum = 0, acquire_sum = 0, present_sum = 0;
        uint64_t gpu_sum = 0, gpu_pw_sum = 0, gpu_pw_px = 0;
        uint32_t gpu_n = 0, gpu_pw_n = 0;
        uint64_t stripes_late0 = 0;
    };
    Window win_;
    // PyroWave rect pixels each compositor slot last decoded: its GPU time is
    // read when the slot comes round again, and STATS pairs the two.
    std::unordered_map<const void *, uint64_t> slot_pw_px_;
    const FdReader *primary_reader_ = nullptr;
    std::atomic<uint64_t> aux_rx_bytes_{0}, refine_bytes_{0}, refine_px_{0};
    std::atomic<bool> aux_connected_{false};
    // HOST_STATS (latest), clock offset device minus host in µs.
    std::atomic<bool> have_offset_{false};
    std::atomic<int64_t> clock_offset_us_{0};
    void handle_host_stats(const uint8_t *p, uint32_t len);
    mutable std::mutex dbg_mu_;
    DebugStats dbg_;  // published snapshot
    DebugStats host_part_;  // host fields, merged into each snapshot
};

}  // namespace inkwire
