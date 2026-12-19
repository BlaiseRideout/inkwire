#include "inkwire/session.h"

#include <arpa/inet.h>
#include <netinet/in.h>
#include <netinet/tcp.h>
#include <poll.h>
#include <sched.h>
#include <sys/eventfd.h>
#include <sys/resource.h>
#include <sys/socket.h>
#include <unistd.h>

#include <algorithm>
#include <cstddef>
#include <cstdio>
#include <cstring>
#include <sstream>
#include <utility>

#include "inkwire/log.h"
#include "inkwire/pyrowave_stage.h"
#include "inkwire/tile_codec.h"
#include "inkwire_proto.h"

using HostStatsWire = inkw_host_stats;
using StatsWire = inkw_stats;
static_assert(sizeof(HostStatsWire) == 72, "HOST_STATS layout");
static_assert(sizeof(StatsWire) == 44, "STATS layout");

namespace inkwire {

static inline uint64_t now_us() { return now_ns() / 1000; }

// Serial-number comparison: a <= b with wrap-around.
static inline bool seq_le(uint32_t a, uint32_t b) { return int32_t(b - a) >= 0; }

static void boost_this_thread();

static void put_string(std::vector<uint8_t> &v, const std::string &s) {
    uint16_t n = uint16_t(s.size() > 65535 ? 65535 : s.size());
    v.push_back(uint8_t(n));
    v.push_back(uint8_t(n >> 8));
    v.insert(v.end(), s.begin(), s.begin() + n);
}

Session::Session(VkContext *ctx, DeviceInfo info, SessionCallbacks cb)
    : ctx_(ctx), info_(std::move(info)), cb_(std::move(cb)) {
    pyrowave_ = PyroWaveStage::create(ctx_);
    wake_fd_ = eventfd(0, EFD_CLOEXEC | EFD_NONBLOCK);
    primary_wake_fd_ = eventfd(0, EFD_CLOEXEC | EFD_NONBLOCK);
    preset_ = info_.preset;
}

Session::~Session() {
    stop();
    for (auto *t : aux_threads_) {
        t->join();
        delete t;
    }
    if (presenter_.joinable()) presenter_.join();
    if (compositor_) compositor_->destroy();
    if (wake_fd_ >= 0) ::close(wake_fd_);
    if (primary_wake_fd_ >= 0) ::close(primary_wake_fd_);
}

static void signal_fd(int fd) {
    if (fd < 0) return;
    uint64_t one = 1;
    (void)::write(fd, &one, sizeof(one));
}

void Session::stop() {
    wake_all();
    std::lock_guard<std::mutex> lock(fds_mu_);
    for (int fd : fds_) ::shutdown(fd, SHUT_RDWR);  // sockets; AOA fds use wake_fd_
}

void Session::wake_all() {
    stop_ = true;
    signal_fd(wake_fd_);
    signal_fd(primary_wake_fd_);
    {
        std::lock_guard<std::mutex> lock(aux_mu_);
        promote_cv_.notify_all();
    }
    {
        std::lock_guard<std::mutex> lock(stripe_mu_);
        stripe_cv_.notify_all();
    }
    {
        std::lock_guard<std::mutex> lock(present_wait_mu_);
        present_cv_.notify_all();
    }
}

void Session::set_end_reason(const std::string &r, int kind) {
    std::lock_guard<std::mutex> lock(reason_mu_);
    if (end_reason_.empty()) {
        end_reason_ = r;
        end_kind_ = kind;
    }
}

void Session::report_refresh(uint32_t mhz) {
    actual_refresh_mhz_ = mhz;
    inkw_stats s{0, 0, 0, mhz};
    send(INKW_STATS, &s, sizeof(s));
}

void Session::set_preset(uint8_t preset) {
    preset_ = preset;
    uint8_t p[4] = {preset, 0, 0, 0};
    send(INKW_PREFERENCES, p, sizeof(p));
}

void Session::set_display_modes(const std::vector<uint32_t> &refresh_mhz) {
    // Same layout as HELLO_DEVICE's refresh part; [0] is the native target.
    size_t n = std::min<size_t>(refresh_mhz.size(), 255);
    std::vector<uint8_t> m(4 + 4 * n, 0);
    m[0] = uint8_t(n);
    if (n) std::memcpy(m.data() + 4, refresh_mhz.data(), 4 * n);
    MV_LOGI("DISPLAY_MODES native=%u mHz", n ? refresh_mhz[0] : 0);
    send(INKW_DISPLAY_MODES, m.data(), uint32_t(m.size()));
}

void Session::handle_set_refresh(const uint8_t *p, uint32_t len) {
    if (len < 4) return;
    uint32_t mhz;
    std::memcpy(&mhz, p, 4);
    MV_LOGI("SET_REFRESH %u mHz", mhz);
    refresh_mhz_ = mhz;
    if (cb_.on_refresh) cb_.on_refresh(mhz);
}

int Session::end_kind() const {
    std::lock_guard<std::mutex> lock(reason_mu_);
    return end_kind_;
}

std::array<uint8_t, 16> Session::host_session_id() const {
    std::lock_guard<std::mutex> lock(reason_mu_);
    return host_session_id_;
}

std::string Session::end_reason() const {
    std::lock_guard<std::mutex> lock(reason_mu_);
    return end_reason_;
}

void Session::end(uint32_t reason, const std::string &message) {
    set_end_reason(reason == INKW_BYE_USER ? "Session ended on this tablet" : message, END_ENDED);
    std::vector<uint8_t> p(4);
    std::memcpy(p.data(), &reason, 4);
    put_string(p, message);
    {
        std::lock_guard<std::mutex> lock(reason_mu_);
        bye_ = std::move(p);
    }
    // Never blocks the caller (the UI thread): the session thread wakes up,
    // sends BYE (a USB write waits for the host to read it) and closes.
    wake_all();
}

void Session::set_target(PresentTarget *target) {
    std::lock_guard<std::mutex> lock(target_mu_);
    target_ = target;
}

void Session::redraw() {
    std::lock_guard<std::mutex> f(frame_mu_);
    if (!compositor_) return;
    std::lock_guard<std::mutex> lock(target_mu_);
    if (target_) compositor_->redraw(target_);
}

static bool is_input(uint16_t type) { return type == INKW_TOUCH || type == INKW_PEN || type == INKW_KEY || type == INKW_MOUSE; }

bool Session::send(uint16_t type, const void *payload, uint32_t len) {
    if (!is_input(type)) {
        auto w = writer();
        return w && w->send(type, payload, len);
    }
    if (!input_ready_) return false;
    // One sequence for both links; the host injects each number once (§7).
    std::lock_guard<std::mutex> in(input_mu_);
    uint16_t seq = ++input_seq_;
    auto w = writer();
    std::shared_ptr<FdWriter> aw;
    {
        std::lock_guard<std::mutex> lock(aux_mu_);
        aw = aux_writer_;
    }
    bool ok = false;
    // Wi-Fi first: it never blocks, so input still gets through while the
    // cable is stalled or just unplugged.
    if (aw && aw != w) {
        if (aw->try_send(type, seq, payload, len)) {
            ok = true;
        } else {
            MV_LOGW("Wi-Fi link can't keep up with input; closing it");
            drop_aux();
        }
    }
    if (w && w->send_flags(type, seq, payload, len)) ok = true;
    return ok;
}

void Session::drop_aux() {
    std::lock_guard<std::mutex> lock(aux_mu_);
    if (aux_fd_ >= 0) ::shutdown(aux_fd_, SHUT_RDWR);
    aux_writer_.reset();
}

// HELLO_DEVICE header flag (PROTOCOL.md §4): the user just opened the app.
static constexpr uint16_t kHelloUserOpened = 1;

bool Session::handshake(FdWriter &w) {
    std::vector<uint8_t> hello(sizeof(inkw_hello_device));
    inkw_hello_device h{};
    std::memcpy(h.magic, INKW_MAGIC, 4);
    h.proto_major = INKW_PROTO_MAJOR;
    h.proto_minor = INKW_PROTO_MINOR;
    h.panel_width = info_.panel_width;
    h.panel_height = info_.panel_height;
    h.physical_width_um = info_.physical_width_um;
    h.physical_height_um = info_.physical_height_um;
    // HALF_TILE is upscaled by the compositor's own shader: always available.
    h.codecs = supported_tile_codecs() | INKW_CODEC_TILE_HALF | (pyrowave_ ? pyrowave_->codec_bits() : 0);
    h.input_caps = info_.input_caps;
    h.max_touch_points = info_.max_touch_points;
    h.pen_max_tilt_deg = info_.pen_max_tilt_deg;
    h.max_rx_kbps = info_.max_rx_kbps;
    size_t nref = info_.refresh_mhz.size() > 16 ? 16 : info_.refresh_mhz.size();
    h.num_refresh = uint8_t(nref);
    std::memcpy(hello.data(), &h, sizeof(h));
    for (size_t i = 0; i < nref; i++) {
        uint32_t v = info_.refresh_mhz[i];
        const uint8_t *b = reinterpret_cast<const uint8_t *>(&v);
        hello.insert(hello.end(), b, b + 4);
    }
    put_string(hello, info_.name);
    put_string(hello, info_.app_version);
    put_string(hello, info_.wifi_addrs);  // v0.1 trailing field (§4.1)
    MV_LOGI("HELLO_DEVICE %ux%u codecs=0x%x input=0x%x", h.panel_width, h.panel_height, h.codecs, h.input_caps);
    if (!w.send_flags(INKW_HELLO_DEVICE, info_.user_opened ? kHelloUserOpened : 0, hello.data(),
                      uint32_t(hello.size())))
        return false;
    uint8_t pref[4] = {preset_.load(), 0, 0, 0};
    return w.send(INKW_PREFERENCES, pref, sizeof(pref));
}

bool Session::handle_configure(const uint8_t *p, uint32_t len) {
    if (len < sizeof(inkw_configure)) return false;
    inkw_configure c;
    std::memcpy(&c, p, sizeof(c));
    uint32_t status = 0;
    if (c.width == 0 || c.height == 0 || c.width > 16384 || c.height > 16384) status = 1;
    uint32_t ours = supported_tile_codecs() | INKW_CODEC_TILE_HALF | (pyrowave_ ? pyrowave_->codec_bits() : 0);
    if (c.codecs & ~ours) status = 2;
    if (status == 0) {
        std::lock_guard<std::mutex> f(frame_mu_);
        bool ok;
        if (!compositor_) {
            compositor_ = std::make_unique<Compositor>();
            ok = compositor_->init(ctx_, c.width, c.height);
            if (ok && info_.async_present && !presenter_.joinable())
                presenter_ = std::thread([this] { present_loop(); });
        } else {
            ok = (c.width == width_ && c.height == height_) || compositor_->resize(c.width, c.height);
        }
        if (!ok) status = 3;
        width_ = c.width;
        height_ = c.height;
        refresh_mhz_ = c.refresh_mhz;
        tile_size_ = c.tile_size ? c.tile_size : 64;
        cells_x_ = (width_ + tile_size_ - 1) / tile_size_;
        cells_y_ = (height_ + tile_size_ - 1) / tile_size_;
        cell_frame_.assign(size_t(cells_x_) * cells_y_, 0);
        refines_.clear();
        late_reports_.clear();
        {
            std::lock_guard<std::mutex> in(refine_in_mu_);
            refine_inbox_.clear();
        }
        {
            std::lock_guard<std::mutex> st(stripe_mu_);
            stripes_.clear();
        }
        if (pyrowave_) pyrowave_->reset();
        config_id_ = c.config_id;
        configured_ = status == 0;
        input_ready_ = configured_;
    }
    MV_LOGI("CONFIGURE id=%u %ux%u @%u mHz codecs=0x%x budget=%u kbps -> %u", c.config_id, c.width, c.height,
            c.refresh_mhz, c.codecs, c.link_budget_kbps, status);
    if (status == 0 && cb_.on_configure) cb_.on_configure(c.width, c.height, c.refresh_mhz);
    inkw_configure_ack ack{c.config_id, status};
    return writer_->send(INKW_CONFIGURE_ACK, &ack, sizeof(ack));
}

void Session::mark_cells(uint32_t x, uint32_t y, uint32_t w, uint32_t h, uint32_t frame_id) {
    uint32_t x1 = (x + w - 1) / tile_size_, y1 = (y + h - 1) / tile_size_;
    for (uint32_t cy = y / tile_size_; cy <= y1 && cy < cells_y_; cy++)
        for (uint32_t cx = x / tile_size_; cx <= x1 && cx < cells_x_; cx++)
            cell_frame_[size_t(cy) * cells_x_ + cx] = frame_id;
}

bool Session::cells_older_or_equal(uint32_t x, uint32_t y, uint32_t w, uint32_t h, uint32_t base) const {
    uint32_t x1 = (x + w - 1) / tile_size_, y1 = (y + h - 1) / tile_size_;
    for (uint32_t cy = y / tile_size_; cy <= y1 && cy < cells_y_; cy++)
        for (uint32_t cx = x / tile_size_; cx <= x1 && cx < cells_x_; cx++)
            if (!seq_le(cell_frame_[size_t(cy) * cells_x_ + cx], base)) return false;
    return true;
}

bool Session::apply_fresh_cells(Compositor::Slot *slot, const PendingRefine &r) {
    const uint32_t t = tile_size_;
    const uint32_t x1 = r.x + r.w, y1 = r.y + r.h;
    bool any = false;
    for (uint32_t cy = r.y / t; cy * t < y1 && cy < cells_y_; cy++) {
        const uint32_t ry0 = std::max(r.y, cy * t), ry1 = std::min(y1, (cy + 1) * t);
        uint32_t cx = r.x / t;
        while (cx * t < x1 && cx < cells_x_) {
            if (!seq_le(cell_frame_[size_t(cy) * cells_x_ + cx], r.base_frame_id)) {
                cx++;
                continue;
            }
            uint32_t ex = cx;  // run of fresh cells in this row
            while ((ex + 1) * t < x1 && ex + 1 < cells_x_ &&
                   seq_le(cell_frame_[size_t(cy) * cells_x_ + ex + 1], r.base_frame_id))
                ex++;
            const uint32_t rx0 = std::max(r.x, cx * t), rx1 = std::min(x1, (ex + 1) * t);
            uint8_t *dst = slot->alloc_rgb(rx0, ry0, rx1 - rx0, ry1 - ry0);
            if (!dst) return any;
            const size_t row = size_t(rx1 - rx0) * 3;
            for (uint32_t yy = ry0; yy < ry1; yy++)
                std::memcpy(dst + size_t(yy - ry0) * row,
                            r.rgb.data() + (size_t(yy - r.y) * r.w + (rx0 - r.x)) * 3, row);
            any = true;
            cx = ex + 1;
        }
    }
    return any;
}

void Session::drain_refines(Compositor::Slot *slot) {
    {
        std::lock_guard<std::mutex> in(refine_in_mu_);
        for (auto &r : refine_inbox_) refines_.push_back(std::move(r));
        refine_inbox_.clear();
    }
    std::deque<PendingRefine> later;
    while (!refines_.empty()) {
        PendingRefine &r = refines_.front();
        if (r.late && (r.drop || r.config_id != config_id_)) {
            late_reports_.emplace_back(r.base_frame_id, false);
        } else if (r.config_id == config_id_ && (!have_frame_ || !seq_le(r.base_frame_id, last_frame_id_))) {
            // Based on a frame we haven't read yet: that frame may still
            // overwrite this area, so it waits until after it.
            later.push_back(std::move(r));
        } else if (r.config_id == config_id_ && cells_older_or_equal(r.x, r.y, r.w, r.h, r.base_frame_id)) {
            uint8_t *dst = slot->alloc_rgb(r.x, r.y, r.w, r.h);
            if (dst) std::memcpy(dst, r.rgb.data(), r.rgb.size());
            if (r.late) {
                late_reports_.emplace_back(r.base_frame_id, dst != nullptr);
                if (dst) stripes_late_shown_++;
            } else if (dst) {
                refines_applied_++;
            }
        } else if (r.late) {
            late_reports_.emplace_back(r.base_frame_id, false);  // a newer frame touched it
        } else if (r.config_id == config_id_) {
            // A newer frame touched some of its cells: apply it to the
            // others. (Dropping it all left them lossy for good, since the
            // host counts them as refined.)
            if (apply_fresh_cells(slot, r)) refines_applied_++;
            else refines_dropped_++;
        } else {
            refines_dropped_++;
        }
        refines_.pop_front();
    }
    refines_.swap(later);
}

void Session::send_late_reports() {
    if (late_reports_.empty()) return;
    auto w = writer();
    for (auto &[frame_id, applied] : late_reports_) {
        inkw_stripe_late m{frame_id, uint8_t(applied ? 1 : 0), {0, 0, 0}};
        if (w) w->send(INKW_STRIPE_LATE, &m, sizeof(m));
    }
    late_reports_.clear();
}

bool Session::present_refines(uint64_t interval_ns) {
    {
        std::lock_guard<std::mutex> in(refine_in_mu_);
        if (refine_inbox_.empty()) return false;
    }
    std::unique_lock<std::mutex> f(frame_mu_, std::try_to_lock);
    if (!f.owns_lock()) return false;  // primary mid-frame: applied at its FRAME_END
    if (!compositor_ || now_ns() - last_present_ns_ < interval_ns) return false;
    Compositor::Slot *slot = compositor_->acquire_slot();
    drain_refines(slot);
    commit(slot, nullptr);
    send_late_reports();
    return true;
}

bool Session::commit(Compositor::Slot *slot, uint64_t *present_ns, Compositor::PresentInfo *info) {
    Compositor::PresentInfo pi;
    if (!info) info = &pi;
    if (info_.async_present) {
        // Queue the canvas work and let the presenting thread show it: waiting
        // here for a screen image would stop reading the link meanwhile.
        compositor_->submit(slot, nullptr, present_ns, info);
        request_present(info->frame);
    } else {
        std::lock_guard<std::mutex> lock(target_mu_);
        bool ok = compositor_->submit(slot, target_, present_ns, info);
        if (!ok && target_) MV_LOGW("present failed (surface out of date?)");
    }
    last_present_ns_ = now_ns();
    return true;
}

void Session::request_present(uint64_t frame) {
    std::lock_guard<std::mutex> lock(present_wait_mu_);
    if (frame > present_want_) present_want_ = frame;
    present_cv_.notify_all();
}

void Session::present_loop() {
    boost_this_thread();
    uint64_t shown = 0;
    for (;;) {
        {
            std::unique_lock<std::mutex> l(present_wait_mu_);
            present_cv_.wait(l, [&] { return stop_ || present_want_ > shown; });
            if (stop_) return;
            shown = present_want_;
        }
        Compositor::PresentInfo pi;
        bool ok = false;
        {
            std::lock_guard<std::mutex> lock(target_mu_);
            if (!target_) continue;  // no surface: redraw() shows the canvas when it's back
            ok = compositor_->present(target_, &pi);
            if (!ok) ok = compositor_->present(target_, &pi);  // rebuilt after out-of-date
        }
        if (!ok) {
            MV_LOGW("present failed (surface out of date?)");
            continue;
        }
        if (pi.frame > shown) shown = pi.frame;  // newer frames were already in the canvas
        frames_presented_++;
        const uint64_t at_us = pi.at / 1000;
        const int64_t offset = clock_offset_us_.load();
        const bool have_offset = have_offset_;
        std::lock_guard<std::mutex> lock(present_stats_mu_);
        PresentAcc &a = present_acc_;
        a.presents++;
        a.acquire_sum += pi.acquire / 1000;
        a.call_sum += pi.call / 1000;
        while (!unshown_.empty() && unshown_.front().canvas_frame <= pi.frame) {
            const Unshown &u = unshown_.front();
            a.frames++;
            a.local_sum += at_us > u.first_us ? at_us - u.first_us : 0;
            if (have_offset) {
                int64_t lat = int64_t(at_us) - (int64_t(u.capture_us) + offset);
                if (lat >= 0 && lat < 10000000) {
                    a.lat_sum += uint64_t(lat);
                    a.lat_max = std::max(a.lat_max, uint32_t(lat));
                    a.lat_n++;
                }
            }
            unshown_.pop_front();
        }
    }
}

// The parts of a PYROWAVE rect to write (§5.4): the tiles set in the trailing
// mask, clipped to the rect, merged into horizontal runs per tile row. Without
// a mask the whole rect is written.
std::vector<PyroWaveStage::Region> pyrowave_regions(const inkw_pyrowave &pw, const uint8_t *data, size_t len,
                                                    uint32_t tile) {
    std::vector<PyroWaveStage::Region> out;
    size_t off = 0;
    for (uint32_t i = 0; i < pw.num_packets; i++) {
        uint32_t sz;
        if (off + 4 > len) return out;  // malformed: write nothing
        std::memcpy(&sz, data + off, 4);
        off += 4 + size_t(sz);
        if (off > len) return out;
    }
    if (!tile) tile = 64;
    const uint32_t c0 = pw.x / tile, c1 = (pw.x + pw.w + tile - 1) / tile;
    const uint32_t r0 = pw.y / tile, r1 = (pw.y + pw.h + tile - 1) / tile;
    const uint32_t cols = c1 - c0, rows = r1 - r0;
    const size_t mask_bytes = (size_t(cols) * rows + 7) / 8;
    if (len - off < mask_bytes || mask_bytes == 0) {
        out.push_back({0, 0, pw.w, pw.h});  // no mask
        return out;
    }
    const uint8_t *mask = data + off;
    auto bit = [&](uint32_t c, uint32_t r) {
        size_t n = size_t(r) * cols + c;
        return (mask[n / 8] >> (n % 8)) & 1;
    };
    for (uint32_t r = 0; r < rows; r++) {
        uint32_t ty0 = std::max((r0 + r) * tile, uint32_t(pw.y));
        uint32_t ty1 = std::min((r0 + r + 1) * tile, uint32_t(pw.y + pw.h));
        for (uint32_t c = 0; c < cols;) {
            if (!bit(c, r)) {
                c++;
                continue;
            }
            uint32_t start = c;
            while (c < cols && bit(c, r)) c++;
            uint32_t tx0 = std::max((c0 + start) * tile, uint32_t(pw.x));
            uint32_t tx1 = std::min((c0 + c) * tile, uint32_t(pw.x + pw.w));
            out.push_back({tx0 - pw.x, ty0 - pw.y, tx1 - tx0, ty1 - ty0});
        }
    }
    return out;
}

static bool in_bounds(uint32_t x, uint32_t y, uint32_t w, uint32_t h, uint32_t W, uint32_t H) {
    return w && h && x + w <= W && y + h <= H;
}

bool Session::read_frame(FdReader &r, const uint8_t *begin, uint32_t len, uint16_t flags) {
    (void)flags;
    if (len < offsetof(inkw_frame_begin, aux_updates)) return false;
    inkw_frame_begin fb{};  // the striping fields (§8.3) are optional
    std::memcpy(&fb, begin, std::min<size_t>(len, sizeof(fb)));
    uint64_t first_us = now_us();
    bool stale = !configured_ || fb.config_id != config_id_;

    std::unique_lock<std::mutex> f(frame_mu_);
    Compositor::Slot *slot = stale ? nullptr : compositor_->acquire_slot();
    const uint64_t slot_wait_ns = slot ? compositor_->timing().slot_wait : 0;
    const uint64_t gpu_ns = slot ? compositor_->timing().gpu : 0;
    const uint64_t gpu_pw_ns = slot ? compositor_->timing().gpu_pyrowave : 0;
    // What the slot decoded the last time round, the work gpu_pw_ns timed.
    const uint64_t slot_pw_px_prev = slot ? std::exchange(slot_pw_px_[slot], 0) : 0;
    uint64_t frame_pw_px = 0;
    const uint64_t body_start_us = now_us();
    std::vector<uint8_t> payload;
    uint32_t updates = 0;
    std::vector<uint32_t> rects;  // x,y,w,h for cell marking
    uint64_t decode_ns = 0;
    // Decodes one PYROWAVE update (§5.4) into the slot.
    auto apply_pyrowave = [&](const uint8_t *p, uint32_t n) {
        inkw_pyrowave pw;
        std::memcpy(&pw, p, sizeof(pw));
        if (!pyrowave_ || !in_bounds(pw.x, pw.y, pw.w, pw.h, width_, height_)) return;
        auto regions = pyrowave_regions(pw, p + sizeof(pw), n - sizeof(pw), tile_size_);
        frame_pw_px += uint64_t(pw.w) * pw.h;  // decoded whole, whatever the mask
        if (!pyrowave_->decode(slot, *compositor_, pw.x, pw.y, pw.w, pw.h, pw.chroma, pw.num_packets,
                               p + sizeof(pw), n - sizeof(pw), regions))
            MV_LOGW("PyroWave decode failed %ux%u", pw.w, pw.h);
        for (auto &r : regions) {
            rects.insert(rects.end(), {pw.x + r.x, pw.y + r.y, r.w, r.h});
            win_.pw_px += uint64_t(r.w) * r.h;
        }
        win_.pw_bytes += n;
    };
    // Decodes one HALF_TILE (§5.10): its half-res block goes to staging, the
    // GPU upscales it into the rect.
    auto apply_half = [&](const uint8_t *p, uint32_t n) {
        if (n < sizeof(inkw_half_tile)) return;
        inkw_half_tile ht;
        std::memcpy(&ht, p, sizeof(ht));
        if (!half_tile_valid(ht, width_, height_)) {
            MV_LOGW("bad HALF_TILE %u,%u %ux%u", ht.x, ht.y, ht.w, ht.h);
            return;
        }
        uint8_t *dst = slot->alloc_half(ht.x, ht.y, ht.w, ht.h, ht.sx, ht.sy, ht.sw, ht.sh);
        if (!dst || !decode_tile_rgb(ht.encoding, ht.format, p + sizeof(ht), n - sizeof(ht), ht.sw, ht.sh,
                                     ht.raw_len, dst))
            MV_LOGW("bad HALF_TILE data %u,%u %ux%u enc=%u", ht.x, ht.y, ht.w, ht.h, ht.encoding);
        rects.insert(rects.end(), {ht.x, ht.y, ht.w, ht.h});
        win_.half_px += uint64_t(ht.w) * ht.h;
        win_.lossless_bytes += n;
    };

    for (;;) {
        inkw_header h;
        if (!r.read_exact(&h, sizeof(h))) return false;
        if (h.length > INKW_MAX_PAYLOAD) return false;
        payload.resize(h.length);
        if (!r.read_exact(payload.data(), h.length)) return false;
        const uint8_t *p = payload.data();
        uint64_t t0 = now_ns();
        if (h.type == INKW_TILE && slot && h.length >= sizeof(inkw_tile)) {
            inkw_tile t;
            std::memcpy(&t, p, sizeof(t));
            if (in_bounds(t.x, t.y, t.w, t.h, width_, height_)) {
                uint8_t *dst = slot->alloc_rgb(t.x, t.y, t.w, t.h);
                if (!dst || !decode_tile_rgb(t.encoding, t.format, p + sizeof(t), h.length - sizeof(t), t.w, t.h,
                                             t.raw_len, dst))
                    MV_LOGW("bad tile %u,%u %ux%u enc=%u", t.x, t.y, t.w, t.h, t.encoding);
                rects.insert(rects.end(), {t.x, t.y, t.w, t.h});
                win_.lossless_bytes += h.length;
                win_.lossless_raw += uint64_t(t.w) * t.h * 3;
                win_.lossless_px += uint64_t(t.w) * t.h;
            }
            updates++;
        } else if (h.type == INKW_PYROWAVE && slot && h.length >= sizeof(inkw_pyrowave)) {
            apply_pyrowave(p, h.length);
            updates++;
        } else if (h.type == INKW_HALF_TILE && slot) {
            apply_half(p, h.length);
            updates++;
        } else if (h.type == INKW_COPY && slot && h.length >= sizeof(inkw_copy)) {
            // Lossless pan/scroll (§5.9): move our own pixels before this frame's updates.
            inkw_copy cp;
            std::memcpy(&cp, p, sizeof(cp));
            int64_t dx0 = int64_t(cp.src_x) + cp.dx, dy0 = int64_t(cp.src_y) + cp.dy;
            if (in_bounds(cp.src_x, cp.src_y, cp.w, cp.h, width_, height_) && dx0 >= 0 && dy0 >= 0 &&
                in_bounds(uint32_t(dx0), uint32_t(dy0), cp.w, cp.h, width_, height_)) {
                compositor_->record_copy(slot, cp.src_x, cp.src_y, cp.w, cp.h, cp.dx, cp.dy);
                rects.insert(rects.end(), {uint32_t(dx0), uint32_t(dy0), cp.w, cp.h});
            } else {
                MV_LOGW("COPY out of bounds %u,%u %ux%u by %d,%d", cp.src_x, cp.src_y, cp.w, cp.h, cp.dx, cp.dy);
            }
        } else if (h.type == INKW_TILE || h.type == INKW_PYROWAVE || h.type == INKW_HALF_TILE ||
                   h.type == INKW_COPY) {
            updates++;  // stale frame: skip
        } else if (h.type == INKW_FRAME_END) {
            break;
        } else if (h.type == INKW_SET_REFRESH) {
            handle_set_refresh(p, h.length);
        } else if (h.type == INKW_PING && h.length >= sizeof(inkw_ping)) {
            inkw_ping ping;
            std::memcpy(&ping, p, sizeof(ping));
            inkw_pong pong{ping.seq, 0, ping.host_us, now_us()};
            writer_->send(INKW_PONG, &pong, sizeof(pong));
        } else if (h.type == INKW_HOST_STATS) {
            handle_host_stats(p, h.length);
        } else {
            MV_LOGW("unexpected msg 0x%x inside frame %u", h.type, fb.frame_id);
        }
        decode_ns += now_ns() - t0;
    }
    // Time spent waiting for the frame's bytes (not decoding them).
    const uint64_t body_us = now_us() - body_start_us;
    const uint64_t data_wait_us = body_us > decode_ns / 1000 ? body_us - decode_ns / 1000 : 0;
    uint64_t aux_wait_us = 0;
    if (updates != fb.num_updates)
        MV_LOGW("frame %u: expected %u updates, got %u", fb.frame_id, fb.num_updates, updates);

    uint64_t received_us = now_us();
    win_.frames_rx++;
    // Striped frame (§8.3): the rest of its updates come over Wi-Fi. Wait
    // for them until the host's deadline, then show what arrived; the host
    // re-sends what missed it.
    uint32_t aux_missing = 0;
    uint64_t aux_done_us = 0;
    if (fb.aux_updates) {
        uint64_t t0 = now_ns();
        StripeSet set = take_stripes(fb.frame_id, slot ? fb.aux_updates : 0, received_us + fb.aux_wait_us);
        aux_wait_us = (now_ns() - t0) / 1000;
        win_.striped++;
        uint32_t got = 0;
        for (auto &u : set.ups) {
            if (!slot || set.config_id != fb.config_id) break;
            if (u.type == INKW_TILE) {
                uint8_t *dst = slot->alloc_rgb(u.x, u.y, u.w, u.h);
                if (dst) std::memcpy(dst, u.data.data(), u.data.size());
                rects.insert(rects.end(), {u.x, u.y, u.w, u.h});
                win_.lossless_px += uint64_t(u.w) * u.h;
            } else if (u.type == INKW_HALF_TILE) {
                apply_half(u.data.data(), uint32_t(u.data.size()));
            } else {
                apply_pyrowave(u.data.data(), uint32_t(u.data.size()));
            }
            got++;
        }
        aux_missing = fb.aux_updates > got ? fb.aux_updates - got : 0;
        if (aux_missing) {
            win_.stripe_missed++;
            MV_LOGW("frame %u: %u of %u striped updates missed the deadline", fb.frame_id, aux_missing,
                    fb.aux_updates);
        } else {
            aux_done_us = set.done_us;
        }
        decode_ns += now_ns() - t0;
    }
    if (!slot) return true;  // stale frame dropped
    slot_pw_px_[slot] = frame_pw_px;
    // Mark this frame's cells first, then apply pending refinements: a refine
    // whose cells this frame changed (tiles, PyroWave or a COPY destination) is
    // older than the new content and is dropped. Refine uploads run after the
    // frame's own writes, so applying it would overwrite the new pixels.
    // Striped areas (§8.3) count as changed by this frame even if their part
    // missed the deadline: an older REFINE must not paint over them. Their
    // late part (based on this frame) or the host's re-send still applies.
    // The rects follow the 28 wire bytes of FRAME_BEGIN (the struct is padded to 32).
    constexpr size_t kFbWire = offsetof(inkw_frame_begin, aux_wait_us) + 4;
    if (fb.aux_updates && len >= kFbWire + 8ull * fb.aux_updates) {
        const uint8_t *q = begin + kFbWire;
        for (uint32_t i = 0; i < fb.aux_updates; i++, q += 8) {
            uint16_t v[4];
            std::memcpy(v, q, 8);
            if (in_bounds(v[0], v[1], v[2], v[3], width_, height_)) rects.insert(rects.end(), {v[0], v[1], v[2], v[3]});
        }
    }
    for (size_t i = 0; i + 3 < rects.size(); i += 4) mark_cells(rects[i], rects[i + 1], rects[i + 2], rects[i + 3], fb.frame_id);
    last_frame_id_ = fb.frame_id;
    have_frame_ = true;
    drain_refines(slot);
    uint64_t decoded_us = now_us();
    uint64_t present_ns = 0;
    Compositor::PresentInfo pinfo;
    commit(slot, &present_ns, &pinfo);
    const bool async = info_.async_present;
    if (async) {
        // Latency is measured when the presenting thread shows it.
        std::lock_guard<std::mutex> lock(present_stats_mu_);
        unshown_.push_back({pinfo.frame, first_us, fb.capture_us});
        if (unshown_.size() > 64) unshown_.pop_front();
    } else {
        frames_presented_++;
    }
    // Under frame_mu_, so STRIPE_LATE reports for this frame's late parts
    // (sent under it too) follow the ack. Bit 0: we report them (§8.3).
    inkw_frame_ack ack{fb.frame_id, aux_missing, received_us, decoded_us, present_ns / 1000, aux_done_us};
    writer_->send_flags(INKW_FRAME_ACK, aux_missing ? INKW_ACK_REPORTS_LATE : 0, &ack, sizeof(ack));
    send_late_reports();
    f.unlock();

    uint64_t present_us = present_ns ? present_ns / 1000 : now_us();
    win_.frames_presented++;
    {
        win_.slot_wait_sum += (slot_wait_ns + compositor_->timing().queue_wait) / 1000;
        win_.data_wait_sum += data_wait_us;
        win_.aux_wait_sum += aux_wait_us;
        win_.acquire_sum += pinfo.acquire / 1000;
        win_.present_sum += pinfo.call / 1000;
        if (gpu_ns) {
            win_.gpu_sum += gpu_ns / 1000;
            win_.gpu_n++;
            win_.gpu_pw_sum += gpu_pw_ns / 1000;
            win_.gpu_pw_n += gpu_pw_ns ? 1 : 0;
            if (gpu_pw_ns) win_.gpu_pw_px += slot_pw_px_prev;
        }
    }
    uint32_t dec_us = uint32_t(decode_ns / 1000);
    win_.decode_sum += dec_us;
    if (dec_us > win_.decode_max) win_.decode_max = dec_us;
    win_.local_sum += present_us > first_us ? present_us - first_us : 0;
    if (cb_.on_frame_work) cb_.on_frame_work((present_us > first_us ? present_us - first_us : 0) * 1000);
    if (have_offset_ && !async) {
        int64_t lat = int64_t(present_us) - (int64_t(fb.capture_us) + clock_offset_us_.load());
        if (lat >= 0 && lat < 10000000) {
            win_.lat_sum += uint64_t(lat);
            win_.lat_max = std::max(win_.lat_max, uint32_t(lat));
            win_.lat_n++;
        }
    }
    maybe_send_stats();
    return true;
}

Session::StripeSet Session::take_stripes(uint32_t frame_id, uint32_t n, uint64_t deadline_us) {
    std::unique_lock<std::mutex> l(stripe_mu_);
    auto find = [&] {
        for (auto &e : stripes_)
            if (e.first == frame_id) return &e.second;
        return static_cast<StripeSet *>(nullptr);
    };
    auto ready = [&] {
        StripeSet *s = find();
        return stop_ || (s && s->ups.size() >= n);
    };
    if (n && !ready()) {
        uint64_t now = now_us();
        if (deadline_us > now)
            stripe_cv_.wait_for(l, std::chrono::microseconds(deadline_us - now), ready);
    }
    StripeSet out;
    if (StripeSet *s = find()) out = std::move(*s);
    // This frame and older ones are done: later parts for them are late.
    while (!stripes_.empty() && seq_le(stripes_.front().first, frame_id)) stripes_.pop_front();
    for (auto it = stripes_.begin(); it != stripes_.end();)
        it = seq_le(it->first, frame_id) ? stripes_.erase(it) : it + 1;
    stripes_taken_ = frame_id;
    stripes_taken_any_ = true;
    return out;
}

// STRIPE on the aux link (§8.3): u32 frame_id, u32 config_id, then one whole
// TILE or PYROWAVE message.
void Session::handle_stripe(const uint8_t *p, uint32_t len) {
    if (len < sizeof(inkw_stripe) + sizeof(inkw_header)) return;
    inkw_stripe st;
    inkw_header ih;
    std::memcpy(&st, p, sizeof(st));
    std::memcpy(&ih, p + sizeof(st), sizeof(ih));
    const uint8_t *q = p + sizeof(st) + sizeof(ih);
    const uint32_t n = len - uint32_t(sizeof(st) + sizeof(ih));
    if (ih.length != n || st.config_id != config_id_) return;
    StripedUpdate u{ih.type, 0, 0, 0, 0, {}};
    if (ih.type == INKW_TILE && n >= sizeof(inkw_tile)) {
        inkw_tile t;
        std::memcpy(&t, q, sizeof(t));
        if (!in_bounds(t.x, t.y, t.w, t.h, width_, height_)) return;
        u.x = t.x, u.y = t.y, u.w = t.w, u.h = t.h;
        u.data.resize(size_t(t.w) * t.h * 3);
        if (!decode_tile_rgb(t.encoding, t.format, q + sizeof(t), n - sizeof(t), t.w, t.h, t.raw_len,
                             u.data.data())) {
            MV_LOGW("bad striped tile %u,%u %ux%u", t.x, t.y, t.w, t.h);
            return;
        }
    } else if ((ih.type == INKW_PYROWAVE && n >= sizeof(inkw_pyrowave)) ||
               (ih.type == INKW_HALF_TILE && n >= sizeof(inkw_half_tile))) {
        // Decoded when its frame is applied. Late, it's dropped like a
        // PyroWave part (lossy; the host re-sends it).
        u.data.assign(q, q + n);
    } else {
        return;
    }
    std::unique_lock<std::mutex> l(stripe_mu_);
    if (stripes_taken_any_ && seq_le(st.frame_id, stripes_taken_)) {
        // Its frame was already shown (§8.3). A lossless part is shown like
        // a refinement based on that frame, if no newer frame touched its
        // cells; either way the host hears what became of it.
        stripes_late_++;
        l.unlock();
        PendingRefine pr{st.frame_id, st.config_id, u.x, u.y, u.w, u.h, std::move(u.data), true,
                         ih.type != INKW_TILE};
        std::lock_guard<std::mutex> in(refine_in_mu_);
        refine_inbox_.push_back(std::move(pr));
        return;
    }
    StripeSet *set = nullptr;
    for (auto &e : stripes_)
        if (e.first == st.frame_id) set = &e.second;
    if (!set) {
        if (stripes_.size() >= 8) stripes_.pop_front();  // frames that never came
        stripes_.emplace_back(st.frame_id, StripeSet{});
        set = &stripes_.back().second;
        set->config_id = st.config_id;
    }
    set->ups.push_back(std::move(u));
    set->done_us = now_us();
    stripe_cv_.notify_all();
}

void Session::handle_host_stats(const uint8_t *p, uint32_t len) {
    if (len < 48) return;
    HostStatsWire hs{};  // fields from compressed_frames on are optional
    std::memcpy(&hs, p, std::min<size_t>(len, sizeof(hs)));
    clock_offset_us_ = hs.clock_offset_us;
    have_offset_ = true;
    std::lock_guard<std::mutex> lock(dbg_mu_);
    DebugStats &d = host_part_;
    d.host_valid = true;
    d.budget_primary_mbps = hs.primary_budget_kbps / 1000.f;
    d.budget_aux_mbps = hs.aux_budget_kbps / 1000.f;
    d.rtt_ms = hs.rtt_us / 1000.f;
    d.host_capture_fps = float(hs.frames_captured);
    d.host_skipped_fps = float(hs.frames_skipped);
    d.encode_ms = hs.encode_mean_us / 1000.f;
    d.input_ms = hs.input_mean_us / 1000.f;
    d.host_tx_primary_mbps = hs.primary_tx_kbps / 1000.f;
    d.host_tx_aux_mbps = hs.aux_tx_kbps / 1000.f;
    d.host_compressed_fps = float(hs.compressed_frames);
    d.host_refresh_hz = hs.refresh_mhz / 1000.f;
    if (len >= 72) {
        d.host_encode_cpu_ms = hs.encode_cpu_us / 1000.f;
        d.host_pan_ms = hs.pan_us / 1000.f;
        d.host_lossless_ms = hs.lossless_us / 1000.f;
        d.host_pyrowave_ms = hs.pyrowave_us / 1000.f;
    }
}

DebugStats Session::debug_stats() const {
    std::lock_guard<std::mutex> lock(dbg_mu_);
    return dbg_;
}

// Closes the one-second window: sends STATS and publishes the overlay snapshot.
// Called after each frame and each PING, so an idle desktop still updates.
void Session::maybe_send_stats() {
    uint64_t t = now_ns();
    uint64_t rx = primary_reader_ ? primary_reader_->bytes_read() : 0;
    uint64_t aux_rx = aux_rx_bytes_, rb = refine_bytes_, rpx = refine_px_, rn = refines_applied_;
    if (!win_.t0) {
        win_.t0 = t;
        win_.rx0 = rx;
        win_.aux_rx0 = aux_rx;
        win_.refine_bytes0 = rb;
        win_.refine_px0 = rpx;
        win_.refines0 = rn;
        return;
    }
    if (t - win_.t0 < 1000000000ull) return;
    const Window &w = win_;
    float dt = float(t - w.t0) / 1e9f;
    auto mbps = [dt](uint64_t bytes) { return float(bytes) * 8.f / 1e6f / dt; };
    uint32_t refresh = actual_refresh_mhz_ ? actual_refresh_mhz_.load() : refresh_mhz_;
    // Frames applied to the canvas (decoded). With a presenting thread, what
    // was shown, and when, comes from that thread.
    uint32_t n = w.frames_presented;
    const bool async = info_.async_present;
    PresentAcc pa;
    if (async) {
        std::lock_guard<std::mutex> lock(present_stats_mu_);
        pa = present_acc_;
        present_acc_ = PresentAcc{};
    } else {
        pa.presents = pa.frames = n;
        pa.acquire_sum = w.acquire_sum;
        pa.call_sum = w.present_sum;
        pa.local_sum = w.local_sum;
        pa.lat_sum = w.lat_sum;
        pa.lat_n = w.lat_n;
        pa.lat_max = w.lat_max;
    }

    StatsWire sw{w.frames_rx,
                 n ? uint32_t(w.decode_sum / n) : 0,
                 w.decode_max,
                 refresh,
                 pa.presents,
                 pa.lat_n ? uint32_t(pa.lat_sum / pa.lat_n) : 0,
                 pa.lat_max,
                 uint32_t(float(rx - w.rx0) * 8.f / 1000.f / dt),
                 uint32_t(float(aux_rx - w.aux_rx0) * 8.f / 1000.f / dt),
                 uint32_t(w.gpu_pw_sum),
                 uint32_t(w.gpu_pw_px / 1000)};
    writer_->send(INKW_STATS, &sw, sizeof(sw));

    DebugStats d;
    {
        std::lock_guard<std::mutex> lock(dbg_mu_);
        d = host_part_;
    }
    d.valid = true;
    d.link = info_.link_name;
    d.aux_connected = aux_connected_;
    d.window_s = dt;
    d.fps_received = w.frames_rx / dt;
    d.fps_presented = pa.presents / dt;
    d.refresh_hz = refresh / 1000.f;
    d.decode_mean_ms = n ? float(w.decode_sum) / n / 1000.f : 0;
    d.decode_max_ms = w.decode_max / 1000.f;
    if (pa.lat_n) {
        d.latency_mean_ms = float(pa.lat_sum) / pa.lat_n / 1000.f;
        d.latency_max_ms = pa.lat_max / 1000.f;
    }
    d.receive_to_present_ms = pa.frames ? float(pa.local_sum) / pa.frames / 1000.f : 0;
    auto per_frame = [&](uint64_t sum) { return n ? float(sum) / n / 1000.f : 0.f; };
    d.slot_wait_ms = per_frame(w.slot_wait_sum);
    d.data_wait_ms = per_frame(w.data_wait_sum);
    d.aux_wait_ms = per_frame(w.aux_wait_sum);
    // Per present (with a presenting thread these waits no longer hold up frames).
    d.acquire_ms = pa.presents ? float(pa.acquire_sum) / pa.presents / 1000.f : 0;
    d.present_ms = pa.presents ? float(pa.call_sum) / pa.presents / 1000.f : 0;
    d.gpu_ms = w.gpu_n ? float(w.gpu_sum) / w.gpu_n / 1000.f : -1.f;
    // Mean over the frames that had PyroWave work.
    d.gpu_pyrowave_ms = w.gpu_pw_n ? float(w.gpu_pw_sum) / w.gpu_pw_n / 1000.f : -1.f;
    d.primary_rx_mbps = mbps(rx - w.rx0);
    d.aux_rx_mbps = mbps(aux_rx - w.aux_rx0);
    d.lossless_mbps = mbps(w.lossless_bytes);
    d.lossless_ratio = w.lossless_bytes ? float(w.lossless_raw) / float(w.lossless_bytes) : 0;
    d.pyrowave_mbps = mbps(w.pw_bytes);
    d.refine_mbps = mbps(rb - w.refine_bytes0);
    d.refines_per_s = float(rn - w.refines0) / dt;
    d.striped_fps = w.striped / dt;
    d.stripe_missed = w.stripe_missed;
    d.stripe_late = uint32_t(stripes_late_ - w.stripes_late0);
    uint64_t px = w.lossless_px + w.pw_px + w.half_px + (rpx - w.refine_px0);
    if (px) {
        d.lossless_share = float(w.lossless_px + (rpx - w.refine_px0)) / float(px);
        d.pyrowave_share = float(w.pw_px) / float(px);
    }
    {
        std::lock_guard<std::mutex> lock(dbg_mu_);
        dbg_ = d;
    }
    win_ = Window{};
    win_.t0 = t;
    win_.rx0 = rx;
    win_.aux_rx0 = aux_rx;
    win_.refine_bytes0 = rb;
    win_.refine_px0 = rpx;
    win_.refines0 = rn;
    win_.stripes_late0 = stripes_late_;
}

std::string format_debug_stats(const DebugStats &s) {
    if (!s.valid) return "Stats: waiting for the first second of data";
    char b[1024];
    std::string out;
    auto line = [&](const char *fmt, auto... args) {
        std::snprintf(b, sizeof(b), fmt, args...);
        out += b;
        out += '\n';
    };
    line("Link %s%s", s.link.empty() ? "?" : s.link.c_str(), s.aux_connected ? " + Wi-Fi assist" : "");
    line("Frames %.0f recv / %.0f shown at %.0f Hz", s.fps_received, s.fps_presented, s.refresh_hz);
    if (s.host_valid)
        line("Host streams at %.0f Hz: captured %.0f/s, skipped %.0f/s, compressed %.0f/s, encode %.1f ms",
             s.host_refresh_hz, s.host_capture_fps, s.host_skipped_fps, s.host_compressed_fps, s.encode_ms);
    if (s.host_valid && s.host_encode_cpu_ms >= 0)
        line("  host encoder %.1f ms (pan search %.1f, lossless %.1f, PyroWave %.1f), sending %.1f ms",
             s.host_encode_cpu_ms, s.host_pan_ms, s.host_lossless_ms, s.host_pyrowave_ms,
             s.encode_ms > s.host_encode_cpu_ms ? s.encode_ms - s.host_encode_cpu_ms : 0.f);
    if (s.latency_mean_ms >= 0)
        line("Latency capture to screen %.1f ms (max %.1f)", s.latency_mean_ms, s.latency_max_ms);
    line("Receive to screen %.1f ms, decode %.1f ms (max %.1f)", s.receive_to_present_ms, s.decode_mean_ms,
         s.decode_max_ms);
    line("  waits: GPU slot %.1f, data %.1f, Wi-Fi part %.1f ms; display: screen image %.1f, present %.1f ms",
         s.slot_wait_ms, s.data_wait_ms, s.aux_wait_ms, s.acquire_ms, s.present_ms);
    if (s.gpu_ms >= 0) {
        if (s.gpu_pyrowave_ms >= 0)
            line("  GPU time per frame %.1f ms (PyroWave frames: %.1f ms decoding)", s.gpu_ms, s.gpu_pyrowave_ms);
        else
            line("  GPU time per frame %.1f ms", s.gpu_ms);
    }
    if (s.host_valid) {
        line("Round trip %.1f ms", s.rtt_ms);
        if (s.input_ms >= 0) line("Input to desktop %.1f ms", s.input_ms);
    }
    line("Lossless %.1f Mb/s (%.1fx), %.0f%% of pixels", s.lossless_mbps, s.lossless_ratio,
         s.lossless_share * 100.f);
    line("PyroWave %.1f Mb/s, %.0f%% of pixels", s.pyrowave_mbps, s.pyrowave_share * 100.f);
    if (s.aux_connected || s.refine_mbps > 0)
        line("Refine %.1f Mb/s, %.0f tiles/s", s.refine_mbps, s.refines_per_s);
    if (s.striped_fps > 0 || s.stripe_missed || s.stripe_late)
        line("Striped %.0f frames/s, %u missed deadline, %u late parts", s.striped_fps, s.stripe_missed,
             s.stripe_late);
    if (s.host_valid) {
        line("Primary link %.1f of %.0f Mb/s", s.primary_rx_mbps, s.budget_primary_mbps);
        if (s.aux_connected || s.budget_aux_mbps > 0)
            line("Wi-Fi assist %.1f of %.0f Mb/s", s.aux_rx_mbps, s.budget_aux_mbps);
    } else {
        line("Primary link %.1f Mb/s", s.primary_rx_mbps);
        if (s.aux_connected) line("Wi-Fi assist %.1f Mb/s", s.aux_rx_mbps);
    }
    if (!out.empty()) out.pop_back();
    return out;
}

#ifdef __linux__
// The SoC's fastest cores: those within 80% of the highest cpu_capacity (or,
// without it, of the highest max clock). On the MovinkPad's Helio G99 that's
// the two Cortex-A76s; the six A55s are left to Android and the UI thread.
// False on a CPU whose cores are all alike.
static bool fast_cpus(cpu_set_t *out) {
    static const std::pair<bool, cpu_set_t> fast = [] {
        auto read_num = [](int cpu, const char *file) -> long {
            char path[96];
            std::snprintf(path, sizeof(path), "/sys/devices/system/cpu/cpu%d/%s", cpu, file);
            FILE *f = std::fopen(path, "re");
            if (!f) return -1;
            long v = -1;
            if (std::fscanf(f, "%ld", &v) != 1) v = -1;
            std::fclose(f);
            return v;
        };
        std::pair<bool, cpu_set_t> r{false, {}};
        CPU_ZERO(&r.second);
        for (const char *file : {"cpu_capacity", "cpufreq/cpuinfo_max_freq"}) {
            std::vector<long> v;
            for (int c = 0; c < CPU_SETSIZE; c++) {
                long x = read_num(c, file);
                if (x <= 0) break;
                v.push_back(x);
            }
            if (v.size() < 2) continue;
            const long top = *std::max_element(v.begin(), v.end());
            size_t n = 0;
            for (size_t c = 0; c < v.size(); c++)
                if (v[c] * 5 >= top * 4) {
                    CPU_SET(int(c), &r.second);
                    n++;
                }
            if (n == v.size()) return r;  // all alike: no pinning
            MV_LOGI("pinning frame threads to the %zu fastest of %zu cores (%s)", n, v.size(), file);
            r.first = true;
            return r;
        }
        return r;
    }();
    if (fast.first) *out = fast.second;
    return fast.first;
}
#endif

// Receive/decode and present threads run at display priority (Android's
// URGENT_DISPLAY, -8) on the fastest cores: Inkwire is the only thing the
// tablet runs while connected, so they get the big cores to themselves
// rather than being moved to a little core between bursts of work.
// Fails harmlessly where not permitted.
static void boost_this_thread() {
#ifdef __linux__
    setpriority(PRIO_PROCESS, 0, -8);
    cpu_set_t set;
    if (fast_cpus(&set)) sched_setaffinity(0, sizeof(set), &set);
#endif
}

Session::Served Session::serve(FdReader &reader) {
    std::vector<uint8_t> payload;
    while (!stop_) {
        inkw_header h;
        if (!reader.read_exact(&h, sizeof(h))) break;
        if (h.length > INKW_MAX_PAYLOAD) {
            MV_LOGE("oversized message 0x%x len %u", h.type, h.length);
            return Served::ENDED;
        }
        if (h.type == INKW_FILL) {
            if (!reader.skip(h.length)) break;
            continue;
        }
        payload.resize(h.length);
        if (!reader.read_exact(payload.data(), h.length)) break;
        const uint8_t *p = payload.data();
        switch (h.type) {
        case INKW_HELLO_HOST: {
            reader.set_timeout(info_.idle_timeout_ms);
            if (h.length < sizeof(inkw_hello_host) || std::memcmp(p, INKW_MAGIC, 4) != 0) return Served::ENDED;
            inkw_hello_host hh;
            std::memcpy(&hh, p, sizeof(hh));
            if (hh.proto_major != INKW_PROTO_MAJOR) {
                uint32_t reason = INKW_BYE_VERSION;
                writer_->send(INKW_BYE, &reason, 4);
                return Served::ENDED;
            }
            // Trailing fields: string host_name, string host_version, u8[16] session_id.
            std::string name;
            size_t off = sizeof(hh);
            auto read_str = [&](std::string &out) {
                if (off + 2 > h.length) return false;
                uint16_t n = uint16_t(p[off] | (p[off + 1] << 8));
                if (off + 2 + n > h.length) return false;
                out.assign(reinterpret_cast<const char *>(p + off + 2), n);
                off += 2 + n;
                return true;
            };
            std::string version;
            if (read_str(name) && read_str(version) && off + 16 <= h.length) {
                std::lock_guard<std::mutex> lock(reason_mu_);
                std::memcpy(host_session_id_.data(), p + off, 16);
            }
            MV_LOGI("HELLO_HOST %s v%u.%u", name.c_str(), hh.proto_major, hh.proto_minor);
            if (cb_.on_status) cb_.on_status("Connected to " + name);
            break;
        }
        case INKW_CONFIGURE:
            if (!handle_configure(p, h.length)) return Served::ENDED;
            break;
        case INKW_PING:
            if (h.length >= sizeof(inkw_ping)) {
                inkw_ping ping;
                std::memcpy(&ping, p, sizeof(ping));
                inkw_pong pong{ping.seq, 0, ping.host_us, now_us()};
                writer_->send(INKW_PONG, &pong, sizeof(pong));
                if (configured_) maybe_send_stats();
            }
            break;
        case INKW_HOST_STATS:
            handle_host_stats(p, h.length);
            break;
        case INKW_FRAME_BEGIN:
            if (!read_frame(reader, p, h.length, h.flags)) return stop_ ? Served::ENDED : Served::LOST;
            break;
        case INKW_SET_REFRESH:
            handle_set_refresh(p, h.length);
            break;
        case INKW_PREFERENCES:
            // Bidirectional: the last change from either side wins.
            if (h.length >= 1) {
                preset_ = p[0];
                // flags (host to device): bit 0 = the panel may follow
                // SET_REFRESH down when the switch is seamless.
                if (cb_.on_preset) cb_.on_preset(p[0], h.length >= 2 ? p[1] : 0);
            }
            break;
        case INKW_AUX_OFFER:
            if (info_.wifi_assist && !aux_connected_) start_aux(p, h.length);
            break;
        case INKW_BYE: {
            std::string msg;
            if (h.length >= 6) {
                uint16_t n = uint16_t(p[4] | (p[5] << 8));
                if (6u + n <= h.length) msg.assign(reinterpret_cast<const char *>(p + 6), n);
            }
            uint32_t reason = 0;
            if (h.length >= 4) std::memcpy(&reason, p, 4);
            MV_LOGI("host said BYE %u: %s", reason, msg.c_str());
            if (reason == INKW_BYE_HOST_SUSPEND)
                set_end_reason("The computer is going to sleep; waiting for it to come back", END_HOST_SUSPEND);
            else if (reason == INKW_BYE_REPLACED)
                set_end_reason("Replaced by a newer connection", END_REPLACED);
            else
                set_end_reason(msg.empty() ? "The computer ended the session"
                                           : "The computer ended the session: " + msg,
                               END_ENDED);
            return Served::ENDED;
        }
        default:
            break;  // unknown or out-of-frame update: ignore
        }
    }
    return stop_ ? Served::ENDED : Served::LOST;
}

std::unique_ptr<FdReader> Session::await_promotion() {
    std::unique_lock<std::mutex> l(aux_mu_);
    if (!aux_connected_ && !promoted_reader_) return nullptr;
    MV_LOGI("primary link lost; waiting for the host to continue over Wi-Fi");
    promote_cv_.wait_for(l, std::chrono::milliseconds(info_.idle_timeout_ms),
                         [&] { return promoted_reader_ != nullptr || !aux_connected_ || stop_; });
    if (!promoted_reader_ || stop_) return nullptr;
    {
        std::lock_guard<std::mutex> w(writer_mu_);
        writer_ = aux_writer_;
    }
    aux_writer_.reset();
    aux_fd_ = -1;
    return std::move(promoted_reader_);
}

void Session::run_primary(int fd) {
    boost_this_thread();
    {
        std::lock_guard<std::mutex> lock(fds_mu_);
        fds_.push_back(fd);
    }
    // HELLO_DEVICE must be the first message on the stream: the writer is
    // published (for input, stats, preferences from other threads) only after.
    auto w = std::make_shared<FdWriter>(fd);
    if (!handshake(*w)) return;
    {
        std::lock_guard<std::mutex> lock(writer_mu_);
        writer_ = w;
    }
    // Over USB accessory the tablet may be waiting for a host that isn't
    // running yet (after a session ended, until the tray starts a new one):
    // wait for HELLO_HOST without a timeout, then apply the idle timeout.
    bool aoa = info_.link_name.find("accessory") != std::string::npos;
    FdReader reader(fd, 256 * 1024, aoa ? 0 : info_.idle_timeout_ms, primary_wake_fd_);
    primary_reader_ = &reader;
    FdReader *rd = &reader;
    std::unique_ptr<FdReader> promoted;
    int promoted_fd = -1;
    // A dead primary with a live Wi-Fi aux link: the host promotes the aux
    // link and the session goes on over it, picture and all (§8).
    while (serve(*rd) == Served::LOST && !stop_) {
        auto next = await_promotion();
        if (!next) break;
        promoted = std::move(next);
        rd = promoted.get();
        {
            std::lock_guard<std::mutex> lock(aux_mu_);
            promoted_fd = promoted_fd_;
            promoted_fd_ = -1;
        }
        primary_reader_ = rd;
        win_.rx0 = rd->bytes_read();
        info_.link_name = "Wi-Fi (took over from " + info_.link_name + ")";
        promotions_++;
        MV_LOGI("continuing over the Wi-Fi link");
    }
    if (rd->timed_out())
        set_end_reason("Connection lost (nothing received for " + std::to_string(info_.idle_timeout_ms) + " ms)",
                       END_LOST);
    set_end_reason("Connection lost", END_LOST);
    std::vector<uint8_t> bye;
    {
        std::lock_guard<std::mutex> lock(reason_mu_);
        bye.swap(bye_);
    }
    if (!bye.empty())
        if (auto w = writer()) w->send(INKW_BYE, bye.data(), uint32_t(bye.size()));
    MV_LOGI("primary link closed after %llu bytes: %s", (unsigned long long)rd->bytes_read(), end_reason().c_str());
    stop();
    primary_reader_ = nullptr;
    {
        std::lock_guard<std::mutex> lock(writer_mu_);
        writer_.reset();
    }
    promoted.reset();
    if (promoted_fd >= 0) ::close(promoted_fd);
    int kind;
    {
        std::lock_guard<std::mutex> lock(reason_mu_);
        kind = end_kind_;
    }
    if (cb_.on_ended) cb_.on_ended(kind, end_reason());
}

void Session::start_aux(const uint8_t *p, uint32_t len) {
    if (len < sizeof(inkw_aux_offer) + 2) return;
    inkw_aux_offer off;
    std::memcpy(&off, p, sizeof(off));
    uint16_t n = uint16_t(p[sizeof(off)] | (p[sizeof(off) + 1] << 8));
    if (sizeof(off) + 2 + n > len) return;
    std::string addrs(reinterpret_cast<const char *>(p + sizeof(off) + 2), n);
    uint16_t port = off.port;
    {
        std::lock_guard<std::mutex> lock(aux_mu_);
        std::memcpy(offered_token_, off.token, 16);
        offered_ = true;
    }
    auto *t = new std::thread([this, addrs, port, off]() {
        std::stringstream ss(addrs);
        std::string a;
        while (std::getline(ss, a, ',') && !stop_) {
            sockaddr_in sa{};
            sa.sin_family = AF_INET;
            sa.sin_port = htons(port);
            if (inet_pton(AF_INET, a.c_str(), &sa.sin_addr) != 1) continue;  // IPv4 only for now
            int fd = ::socket(AF_INET, SOCK_STREAM, 0);
            if (fd < 0) continue;
            int one = 1;
            setsockopt(fd, IPPROTO_TCP, TCP_NODELAY, &one, sizeof(one));
            timeval tv{2, 0};
            setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &tv, sizeof(tv));
            if (::connect(fd, reinterpret_cast<sockaddr *>(&sa), sizeof(sa)) == 0) {
                MV_LOGI("aux link connected to %s:%u", a.c_str(), port);
                tv = {0, 0};  // the send timeout was for connecting only
                setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &tv, sizeof(tv));
                // Promoted to primary: the primary thread closes it.
                if (!run_aux(fd, off.token)) ::close(fd);
                return;
            }
            ::close(fd);
        }
        MV_LOGW("aux link: no reachable address in '%s'", addrs.c_str());
    });
    std::lock_guard<std::mutex> lock(aux_mu_);  // accept_aux adds from another thread
    aux_threads_.push_back(t);
}

bool Session::read_aux_hello(int fd, int timeout_ms, uint8_t token[16]) {
    pollfd pfd{fd, POLLIN, 0};
    if (poll(&pfd, 1, timeout_ms) != 1 || !(pfd.revents & POLLIN)) return false;
    uint8_t buf[sizeof(inkw_header) + sizeof(inkw_aux_hello)];
    ssize_t n = recv(fd, buf, sizeof(buf), MSG_PEEK | MSG_DONTWAIT);
    if (n < ssize_t(sizeof(inkw_header))) return false;
    inkw_header h;
    std::memcpy(&h, buf, sizeof(h));
    if (h.type != INKW_AUX_HELLO || h.length != sizeof(inkw_aux_hello)) return false;
    // The host sends nothing else until we answer, so the whole message is
    // here or about to be.
    size_t got = 0;
    while (got < sizeof(buf)) {
        pollfd q{fd, POLLIN, 0};
        if (poll(&q, 1, 1000) != 1) return false;
        ssize_t r = recv(fd, buf + got, sizeof(buf) - got, 0);
        if (r <= 0) return false;
        got += size_t(r);
    }
    std::memcpy(token, buf + sizeof(inkw_header), 16);
    return true;
}

bool Session::accept_aux(int fd, const uint8_t token[16]) {
    bool ok;
    {
        std::lock_guard<std::mutex> lock(aux_mu_);
        ok = info_.wifi_assist && offered_ && !aux_connected_ && !stop_ &&
             std::memcmp(token, offered_token_, 16) == 0;
    }
    if (!ok) {
        MV_LOGW("aux link: refused a connection from the host (no matching offer, or one is up)");
        ::close(fd);
        return false;
    }
    uint8_t tok[16];
    std::memcpy(tok, token, 16);
    auto *t = new std::thread([this, fd, tok]() {
        MV_LOGI("aux link: the host connected to us");
        if (!run_aux(fd, tok)) ::close(fd);
    });
    std::lock_guard<std::mutex> lock(aux_mu_);
    aux_threads_.push_back(t);
    return true;
}

bool Session::run_aux(int fd, const uint8_t token[16]) {
    boost_this_thread();
    if (aux_connected_) return false;  // the other direction got there first
    {
        std::lock_guard<std::mutex> lock(fds_mu_);
        fds_.push_back(fd);
    }
    auto w = std::make_shared<FdWriter>(fd);
    inkw_aux_hello ah;
    std::memcpy(ah.token, token, 16);
    if (!w->send(INKW_AUX_HELLO, &ah, sizeof(ah))) return false;
    // The host pings this stream too; silence means Wi-Fi is gone.
    auto r = std::make_unique<FdReader>(fd, 256 * 1024, info_.idle_timeout_ms, wake_fd_);
    {
        std::lock_guard<std::mutex> lock(aux_mu_);
        aux_writer_ = w;
        aux_fd_ = fd;
        aux_connected_ = true;
    }
    std::vector<uint8_t> payload;
    const uint64_t interval_ns = refresh_mhz_ ? 1000000000000ull / refresh_mhz_ : 11111111ull;
    auto inbox_waiting = [&] {
        std::lock_guard<std::mutex> in(refine_in_mu_);
        return !refine_inbox_.empty();
    };
    while (!stop_) {
        // Refinement or a late striped part that came too soon after the
        // last present to show at once: show it a refresh interval after
        // that present, unless more is already on the way (it then goes
        // with that). Otherwise it would wait for the next frame, which on
        // a still screen may never come.
        while (r->buffered() == 0 && !stop_ && inbox_waiting()) {
            uint64_t since = now_ns() - last_present_ns_;
            int ms = since >= interval_ns ? 1 : int((interval_ns - since + 999999) / 1000000);
            pollfd pfd{fd, POLLIN, 0};
            if (poll(&pfd, 1, ms) != 0) break;
            if (present_refines(interval_ns) || !inbox_waiting()) break;
        }
        inkw_header h;
        if (!r->read_exact(&h, sizeof(h))) break;
        if (h.length > INKW_MAX_PAYLOAD) break;
        aux_rx_bytes_ += sizeof(h) + h.length;
        if (h.type == INKW_AUX_PROMOTE) {
            // The primary (USB) is gone: this stream is the primary now. Hand
            // the reader, with anything already buffered, to the primary thread.
            MV_LOGI("host promoted the Wi-Fi link to primary");
            if (!r->skip(h.length)) break;
            {
                std::lock_guard<std::mutex> lock(aux_mu_);
                promoted_reader_ = std::move(r);
                promoted_fd_ = fd;
                aux_connected_ = false;
                promote_cv_.notify_all();
            }
            signal_fd(primary_wake_fd_);  // in case the primary read hasn't failed yet
            return true;
        }
        if (h.type != INKW_REFINE && h.type != INKW_PING && h.type != INKW_STRIPE) {
            if (!r->skip(h.length)) break;  // FILL (throughput probe) and anything unknown
            continue;
        }
        payload.resize(h.length);
        if (!r->read_exact(payload.data(), h.length)) break;
        if (h.type == INKW_PING) {
            if (h.length >= sizeof(inkw_ping)) {
                inkw_ping ping;
                std::memcpy(&ping, payload.data(), sizeof(ping));
                inkw_pong pong{ping.seq, 0, ping.host_us, now_us()};
                if (!w->send(INKW_PONG, &pong, sizeof(pong))) break;
            }
            continue;
        }
        if (h.type == INKW_STRIPE) {
            handle_stripe(payload.data(), h.length);
            present_refines(interval_ns);  // if it was late
            continue;
        }
        if (h.length < sizeof(inkw_refine) + sizeof(inkw_tile)) continue;
        inkw_refine rf;
        inkw_tile t;
        std::memcpy(&rf, payload.data(), sizeof(rf));
        std::memcpy(&t, payload.data() + sizeof(rf), sizeof(t));
        if (rf.config_id != config_id_ || !in_bounds(t.x, t.y, t.w, t.h, width_, height_)) {
            refines_dropped_++;
            continue;
        }
        refine_bytes_ += h.length;
        refine_px_ += uint64_t(t.w) * t.h;
        // Decode on this thread so the primary thread only does a memcpy.
        PendingRefine pr{rf.base_frame_id, rf.config_id, t.x, t.y, t.w, t.h, {}};
        pr.rgb.resize(size_t(t.w) * t.h * 3);
        const size_t hdr = sizeof(rf) + sizeof(t);
        if (!decode_tile_rgb(t.encoding, t.format, payload.data() + hdr, h.length - hdr, t.w, t.h, t.raw_len,
                             pr.rgb.data())) {
            refines_dropped_++;
            continue;
        }
        // Queue it. If no primary frame is in progress and we haven't presented
        // within one refresh interval, present the refinements ourselves.
        // (Never wait for frame_mu_: the primary may hold it while waiting
        // for a striped part this thread has yet to read.)
        {
            std::lock_guard<std::mutex> in(refine_in_mu_);
            refine_inbox_.push_back(std::move(pr));
        }
        present_refines(interval_ns);
    }
    // The primary session keeps running; the host refines over it instead (§8).
    {
        std::lock_guard<std::mutex> lock(aux_mu_);
        aux_writer_.reset();
        aux_fd_ = -1;
        aux_connected_ = false;
        promote_cv_.notify_all();
    }
    MV_LOGI("aux link closed");
    return false;
}

}  // namespace inkwire
