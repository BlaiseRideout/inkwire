// Linux tests for the client core. Runs a fake host over a socketpair against
// the real Session + Vulkan compositor (lavapipe in CI) and checks pixels.
#include <sys/eventfd.h>
#include <sys/socket.h>
#include <unistd.h>

#include <chrono>
#include <cstdio>
#include <algorithm>
#include <atomic>
#include <cmath>
#include <cstdlib>
#include <cstring>
#include <functional>
#include <string>
#include <thread>
#include <vector>

#include <lz4.h>
#if INKWIRE_WITH_ZSTD
#include <zstd.h>
#endif

#include "inkwire/log.h"
#include "inkwire/pyrowave_stage.h"
#include "inkwire/session.h"
#include "inkwire/stream_io.h"
#include "inkwire/targets.h"
#include "inkwire/tile_codec.h"
#include "inkwire_proto.h"
#if INKWIRE_WITH_PYROWAVE
#include "pyrowave.h"
#endif

using namespace inkwire;

static int g_failures = 0;
#define CHECK(c)                                                              \
    do {                                                                      \
        if (!(c)) {                                                           \
            std::fprintf(stderr, "CHECK failed %s:%d: %s\n", __FILE__, __LINE__, #c); \
            g_failures++;                                                     \
        }                                                                     \
    } while (0)

// ---------- helpers: a tiny host ----------
struct FakeHost {
    int fd;
    FdWriter w;
    FdReader r;
    explicit FakeHost(int f) : fd(f), w(f), r(f, 4096) {}

    uint16_t last_flags = 0;  // header flags of the last message read
    bool read_msg(uint16_t &type, std::vector<uint8_t> &p) {
        inkw_header h;
        if (!r.read_exact(&h, sizeof(h))) return false;
        p.resize(h.length);
        type = h.type;
        last_flags = h.flags;
        return r.read_exact(p.data(), h.length);
    }
    // Reads until a message of `want` arrives (other messages are skipped).
    bool expect(uint16_t want, std::vector<uint8_t> &p) {
        uint16_t t;
        while (read_msg(t, p))
            if (t == want) return true;
        return false;
    }
    void hello_and_configure(uint32_t cfg, uint32_t w_, uint32_t h_,
                             uint32_t codecs = INKW_CODEC_TILE_RAW | INKW_CODEC_TILE_LZ4) {
        std::vector<uint8_t> hh(sizeof(inkw_hello_host));
        inkw_hello_host h{};
        std::memcpy(h.magic, INKW_MAGIC, 4);
        h.proto_major = INKW_PROTO_MAJOR;
        h.proto_minor = INKW_PROTO_MINOR;
        std::memcpy(hh.data(), &h, sizeof(h));
        const char *name = "testhost";
        hh.push_back(uint8_t(std::strlen(name)));
        hh.push_back(0);
        hh.insert(hh.end(), name, name + std::strlen(name));
        hh.push_back(0);
        hh.push_back(0);
        w.send(INKW_HELLO_HOST, hh.data(), uint32_t(hh.size()));
        inkw_configure c{cfg, w_, h_, 90000, codecs, 64, 0, 0, 300000};
        w.send(INKW_CONFIGURE, &c, sizeof(c));
    }
    static std::vector<uint8_t> tile_msg(uint16_t x, uint16_t y, uint16_t tw, uint16_t th, uint8_t enc,
                                         const std::vector<uint8_t> &rgb) {
        std::vector<uint8_t> payload;
        if (enc == INKW_ENC_RAW) {
            payload = rgb;
        } else if (enc == INKW_ENC_LZ4) {
            payload.resize(LZ4_compressBound(int(rgb.size())));
            int n = LZ4_compress_default(reinterpret_cast<const char *>(rgb.data()),
                                         reinterpret_cast<char *>(payload.data()), int(rgb.size()),
                                         int(payload.size()));
            payload.resize(size_t(n));
        }
        inkw_tile t{x, y, tw, th, enc, INKW_FMT_RGB888, 0, uint32_t(rgb.size())};
        std::vector<uint8_t> m(sizeof(t));
        std::memcpy(m.data(), &t, sizeof(t));
        m.insert(m.end(), payload.begin(), payload.end());
        return m;
    }
    // A frame of (type, payload) updates.
    void send_frame_msgs(uint32_t id, uint32_t cfg, const std::vector<std::pair<uint16_t, std::vector<uint8_t>>> &ups,
                         uint32_t aux_updates = 0, uint32_t aux_wait_us = 0) {
        inkw_frame_begin fb{id, cfg, 0, uint32_t(ups.size()), aux_updates, aux_wait_us};
        w.send(INKW_FRAME_BEGIN, &fb, sizeof(fb));
        uint32_t bytes = 0;
        for (auto &u : ups) {
            w.send(u.first, u.second.data(), uint32_t(u.second.size()));
            bytes += uint32_t(u.second.size());
        }
        inkw_frame_end fe{id, bytes};
        w.send(INKW_FRAME_END, &fe, sizeof(fe));
    }
    void send_frame(uint32_t id, uint32_t cfg, const std::vector<std::vector<uint8_t>> &tiles,
                    uint64_t capture_us = 0, uint32_t aux_updates = 0, uint32_t aux_wait_us = 0) {
        inkw_frame_begin fb{id, cfg, capture_us, uint32_t(tiles.size()), aux_updates, aux_wait_us};
        w.send(INKW_FRAME_BEGIN, &fb, sizeof(fb));
        uint32_t bytes = 0;
        for (auto &t : tiles) {
            w.send(INKW_TILE, t.data(), uint32_t(t.size()));
            bytes += uint32_t(t.size());
        }
        inkw_frame_end fe{id, bytes};
        w.send(INKW_FRAME_END, &fe, sizeof(fe));
    }
};

static std::vector<uint8_t> solid_rgb(uint32_t w, uint32_t h, uint8_t r, uint8_t g, uint8_t b) {
    std::vector<uint8_t> v(size_t(w) * h * 3);
    for (size_t i = 0; i < v.size(); i += 3) {
        v[i] = r;
        v[i + 1] = g;
        v[i + 2] = b;
    }
    return v;
}

static std::vector<uint8_t> gradient_rgb(uint32_t w, uint32_t h) {
    std::vector<uint8_t> v(size_t(w) * h * 3);
    for (uint32_t y = 0; y < h; y++)
        for (uint32_t x = 0; x < w; x++) {
            uint8_t *p = &v[(size_t(y) * w + x) * 3];
            p[0] = uint8_t(x * 4);
            p[1] = uint8_t(y * 4);
            p[2] = uint8_t((x ^ y) * 7);
        }
    return v;
}

static const uint8_t *px(const std::vector<uint8_t> &rgba, uint32_t W, uint32_t x, uint32_t y) {
    return &rgba[(size_t(y) * W + x) * 4];
}


// ---------- HALF_TILE (§5.10) helpers ----------
// A stream-wide half-res picture (pseudo-random) and HALF_TILE messages cut
// from it the way the host does: the rect's half pixels plus a 3-pixel apron.
struct HalfPicture {
    uint32_t W, H, hw, hh;
    std::vector<uint8_t> px;
    HalfPicture(uint32_t w, uint32_t h, uint32_t seed) : W(w), H(h), hw((w + 1) / 2), hh((h + 1) / 2) {
        px.resize(size_t(hw) * hh * 3);
        for (auto &b : px) {
            seed = seed * 1103515245u + 12345u;
            b = uint8_t(seed >> 16);
        }
    }
    inkw_half_tile header(uint16_t x, uint16_t y, uint16_t w, uint16_t h) const {
        uint32_t x0 = x / 2 > 3 ? x / 2 - 3 : 0, y0 = y / 2 > 3 ? y / 2 - 3 : 0;
        uint32_t x1 = std::min((x + w - 1u) / 2 + 4, hw), y1 = std::min((y + h - 1u) / 2 + 4, hh);
        return inkw_half_tile{x, y, w, h, INKW_ENC_LZ4, INKW_FMT_RGB888, 0, uint16_t(x0), uint16_t(y0),
                              uint16_t(x1 - x0), uint16_t(y1 - y0), (x1 - x0) * (y1 - y0) * 3};
    }
    std::vector<uint8_t> block(const inkw_half_tile &t) const {
        std::vector<uint8_t> b;
        for (uint32_t v = t.sy; v < uint32_t(t.sy + t.sh); v++)
            b.insert(b.end(), px.begin() + (size_t(v) * hw + t.sx) * 3, px.begin() + (size_t(v) * hw + t.sx + t.sw) * 3);
        return b;
    }
    std::vector<uint8_t> msg(uint16_t x, uint16_t y, uint16_t w, uint16_t h) const {
        inkw_half_tile t = header(x, y, w, h);
        auto raw = block(t);
        std::vector<uint8_t> z(LZ4_compressBound(int(raw.size())));
        z.resize(size_t(LZ4_compress_default(reinterpret_cast<const char *>(raw.data()),
                                             reinterpret_cast<char *>(z.data()), int(raw.size()), int(z.size()))));
        std::vector<uint8_t> m(sizeof(t));
        std::memcpy(m.data(), &t, sizeof(t));
        m.insert(m.end(), z.begin(), z.end());
        return m;
    }
    // What the device must show in the rect (the CPU reference).
    std::vector<uint8_t> expected(uint16_t x, uint16_t y, uint16_t w, uint16_t h) const {
        inkw_half_tile t = header(x, y, w, h);
        auto raw = block(t);
        std::vector<uint8_t> out(size_t(w) * h * 3);
        upscale_half_rgb(t, raw.data(), out.data());
        return out;
    }
};

// Number of canvas pixels in the rect that differ from expected RGB.
static size_t canvas_diff(const std::vector<uint8_t> &canvas, uint32_t W, uint32_t x, uint32_t y, uint32_t w,
                          uint32_t h, const std::vector<uint8_t> &rgb) {
    size_t bad = 0;
    for (uint32_t yy = 0; yy < h; yy++)
        for (uint32_t xx = 0; xx < w; xx++) {
            const uint8_t *c = px(canvas, W, x + xx, y + yy);
            const uint8_t *e = &rgb[(size_t(yy) * w + xx) * 3];
            bad += c[0] != e[0] || c[1] != e[1] || c[2] != e[2];
        }
    return bad;
}

// The C++ reference reproduces the host's test vector (host/src/half.rs,
// cross_language_vector): same LCG block, same rect, same FNV-1a.
static void test_half_vector() {
    const uint32_t sw = 37, sh = 23;
    std::vector<uint8_t> half(size_t(sw) * sh * 3);
    uint32_t state = 12345;
    for (auto &b : half) {
        state = state * 1103515245u + 12345u;
        b = uint8_t(state >> 16);
    }
    inkw_half_tile t{5, 3, 66, 40, 0, 0, 0, 1, 0, sw, sh, sw * sh * 3};
    CHECK(half_tile_valid(t, 80, 50));
    std::vector<uint8_t> out(66 * 40 * 3);
    upscale_half_rgb(t, half.data(), out.data());
    uint64_t hash = 0xcbf29ce484222325ull;
    for (uint8_t b : out) hash = (hash ^ b) * 0x100000001b3ull;
    CHECK(hash == 0x2e442b5f971234f9ull);
    // Validation: a block that misses the rect's last half column is refused.
    inkw_half_tile bad = t;
    bad.sw = 34;
    bad.raw_len = 34 * sh * 3;
    CHECK(!half_tile_valid(bad, 80, 50));
    std::printf("half vector ok\n");
}

// HALF_TILE in an ordinary frame: the GPU upscale matches the reference bit
// for bit (odd origin, clamped at the stream edges), unmasked areas untouched.
static void test_half(VkContext &ctx) {
    int sv[2];
    CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, sv) == 0);
    DeviceInfo info;
    info.panel_width = 200;
    info.panel_height = 130;
    info.refresh_mhz = {90000};
    info.name = "half";
    info.app_version = "0.0";
    info.idle_timeout_ms = 2000;
    Session session(&ctx, info, {});
    OffscreenTarget target;
    CHECK(target.create(&ctx, 200, 130));
    session.set_target(&target);
    std::thread client([&] { session.run_primary(sv[0]); });
    FakeHost host(sv[1]);
    std::vector<uint8_t> p;
    CHECK(host.expect(INKW_HELLO_DEVICE, p));
    inkw_hello_device hd{};
    std::memcpy(&hd, p.data(), sizeof(hd));
    CHECK(hd.codecs & INKW_CODEC_TILE_HALF);
    host.hello_and_configure(2, 200, 130, INKW_CODEC_TILE_RAW | INKW_CODEC_TILE_LZ4 | INKW_CODEC_TILE_HALF);
    CHECK(host.expect(INKW_CONFIGURE_ACK, p));
    inkw_configure_ack ca{};
    std::memcpy(&ca, p.data(), sizeof(ca));
    CHECK(ca.status == 0);
    host.send_frame(1, 2, {FakeHost::tile_msg(0, 0, 200, 130, INKW_ENC_RAW, solid_rgb(200, 130, 9, 9, 9))});
    CHECK(host.expect(INKW_FRAME_ACK, p));

    HalfPicture hp(200, 130, 77);
    // Interior with odd origin, and one at the bottom-right edge (clamped).
    host.send_frame_msgs(2, 2, {{INKW_HALF_TILE, hp.msg(5, 3, 93, 61)}, {INKW_HALF_TILE, hp.msg(128, 64, 72, 66)}});
    CHECK(host.expect(INKW_FRAME_ACK, p));
    std::vector<uint8_t> canvas;
    CHECK(session.compositor()->read_canvas(canvas));
    CHECK(canvas_diff(canvas, 200, 5, 3, 93, 61, hp.expected(5, 3, 93, 61)) == 0);
    CHECK(canvas_diff(canvas, 200, 128, 64, 72, 66, hp.expected(128, 64, 72, 66)) == 0);
    CHECK(px(canvas, 200, 4, 3)[0] == 9 && px(canvas, 200, 98, 3)[0] == 9 && px(canvas, 200, 5, 64)[0] == 9);
    // Refinement replaces it with the full-res tile.
    host.send_frame(3, 2, {FakeHost::tile_msg(0, 0, 128, 64, INKW_ENC_LZ4, gradient_rgb(128, 64))});
    CHECK(host.expect(INKW_FRAME_ACK, p));
    CHECK(session.compositor()->read_canvas(canvas));
    CHECK(canvas_diff(canvas, 200, 0, 0, 128, 64, gradient_rgb(128, 64)) == 0);

    session.stop();
    client.join();
    target.destroy();
    close(sv[0]);
    close(sv[1]);
    std::printf("half ok\n");
}

// ---------- tests ----------
// Wi-Fi alongside USB (§7, §8): input copies on both links with one sequence,
// PING/PONG on the aux link, a REFINE that waits for its base frame, and the
// aux link taking over the session when the primary dies (AUX_PROMOTE).
// The host dials the tablet for the aux link (§8 step 2b): a connection whose
// first message is AUX_HELLO with the offered token joins the running session.
static void test_aux_dialled(VkContext &ctx) {
    int sv[2];
    CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, sv) == 0);
    DeviceInfo info;
    info.panel_width = 128;
    info.panel_height = 64;
    info.refresh_mhz = {90000};
    info.name = "dialled";
    info.app_version = "0.0";
    info.idle_timeout_ms = 2000;
    info.wifi_assist = true;
    SessionCallbacks cb;
    Session session(&ctx, info, cb);
    OffscreenTarget target;
    CHECK(target.create(&ctx, 128, 64));
    session.set_target(&target);
    std::thread client([&] { session.run_primary(sv[0]); });
    FakeHost host(sv[1]);
    std::vector<uint8_t> p;
    CHECK(host.expect(INKW_HELLO_DEVICE, p));
    host.hello_and_configure(3, 128, 64);
    CHECK(host.expect(INKW_CONFIGURE_ACK, p));

    // A connection that isn't AUX_HELLO is left untouched (a new primary).
    {
        int v[2];
        CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, v) == 0);
        uint8_t tok[16];
        CHECK(!Session::read_aux_hello(v[0], 20, tok));  // nothing sent
        FdWriter(v[1]).send(INKW_PING, "12345678", 8);
        CHECK(!Session::read_aux_hello(v[0], 20, tok));
        char b[16];
        CHECK(recv(v[0], b, sizeof(b), MSG_DONTWAIT) == 16);  // still all there
        close(v[0]);
        close(v[1]);
    }
    uint8_t token[16] = {4, 2};
    auto dial = [&](const uint8_t *t, bool want) {
        int v[2];
        CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, v) == 0);
        FdWriter(v[1]).send(INKW_AUX_HELLO, t, 16);
        uint8_t got[16];
        CHECK(Session::read_aux_hello(v[0], 200, got));
        CHECK(std::memcmp(got, t, 16) == 0);
        CHECK(session.accept_aux(v[0], got) == want);
        return v[1];
    };
    // Before any AUX_OFFER: refused.
    close(dial(token, false));
    // AUX_OFFER with no address we can reach (the host's firewall).
    {
        inkw_aux_offer off{1, 0, {}};
        std::memcpy(off.token, token, 16);
        std::vector<uint8_t> m(sizeof(off));
        std::memcpy(m.data(), &off, sizeof(off));
        m.push_back(0);
        m.push_back(0);  // empty address list
        host.w.send(INKW_AUX_OFFER, m.data(), uint32_t(m.size()));
    }
    std::this_thread::sleep_for(std::chrono::milliseconds(50));
    uint8_t wrong[16] = {7};
    close(dial(wrong, false));
    int hfd = dial(token, true);
    FakeHost auxhost(hfd);
    CHECK(auxhost.expect(INKW_AUX_HELLO, p));  // the answer the host waits for
    CHECK(p.size() == 16 && std::memcmp(p.data(), token, 16) == 0);
    for (int i = 0; i < 100 && !session.aux_connected(); i++) std::this_thread::sleep_for(std::chrono::milliseconds(5));
    CHECK(session.aux_connected());
    inkw_ping ping{8, 0, 777};
    auxhost.w.send(INKW_PING, &ping, sizeof(ping));
    CHECK(auxhost.expect(INKW_PONG, p));
    // A second one while it's up: refused.
    close(dial(token, false));

    // A REFINE over two cells, one of which a newer frame changed: the other
    // cell is still refined (§8).
    host.send_frame(1, 3, {FakeHost::tile_msg(0, 0, 128, 64, INKW_ENC_RAW, solid_rgb(128, 64, 10, 10, 10))});
    CHECK(host.expect(INKW_FRAME_ACK, p));
    host.send_frame(2, 3, {FakeHost::tile_msg(0, 0, 64, 64, INKW_ENC_RAW, solid_rgb(64, 64, 20, 20, 20))});
    CHECK(host.expect(INKW_FRAME_ACK, p));
    {
        auto t = FakeHost::tile_msg(0, 0, 128, 64, INKW_ENC_LZ4, solid_rgb(128, 64, 30, 30, 30));
        inkw_refine rf{1, 3};
        std::vector<uint8_t> m(sizeof(rf));
        std::memcpy(m.data(), &rf, sizeof(rf));
        m.insert(m.end(), t.begin(), t.end());
        auxhost.w.send(INKW_REFINE, m.data(), uint32_t(m.size()));
    }
    for (int i = 0; i < 100 && session.refines_applied() == 0; i++)
        std::this_thread::sleep_for(std::chrono::milliseconds(5));
    CHECK(session.refines_applied() == 1);
    host.send_frame(3, 3, {});
    CHECK(host.expect(INKW_FRAME_ACK, p));
    std::vector<uint8_t> canvas;
    CHECK(session.compositor()->read_canvas(canvas));
    CHECK(px(canvas, 128, 5, 5)[0] == 20);   // the newer frame's
    CHECK(px(canvas, 128, 70, 5)[0] == 30);  // refined

    ::shutdown(sv[1], SHUT_RDWR);
    ::shutdown(hfd, SHUT_RDWR);
    client.join();
    target.destroy();
    close(sv[1]);
    close(hfd);
}

static void test_dual_link(VkContext &ctx) {
    int sv[2], av[2];
    CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, sv) == 0);
    CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, av) == 0);
    DeviceInfo info;
    info.panel_width = 128;
    info.panel_height = 64;
    info.refresh_mhz = {90000};
    info.name = "dual";
    info.app_version = "0.0";
    info.input_caps = INKW_INPUT_PEN;
    info.idle_timeout_ms = 2000;
    int ended = -1;
    SessionCallbacks cb;
    cb.on_ended = [&](int kind, const std::string &) { ended = kind; };
    Session session(&ctx, info, cb);
    OffscreenTarget target;
    CHECK(target.create(&ctx, 128, 64));
    session.set_target(&target);
    std::thread client([&] { session.run_primary(sv[0]); });
    FakeHost host(sv[1]);
    std::vector<uint8_t> p;
    CHECK(host.expect(INKW_HELLO_DEVICE, p));
    host.hello_and_configure(3, 128, 64);
    CHECK(host.expect(INKW_CONFIGURE_ACK, p));
    host.send_frame(1, 3, {FakeHost::tile_msg(0, 0, 64, 64, INKW_ENC_RAW, solid_rgb(64, 64, 50, 50, 50))});
    CHECK(host.expect(INKW_FRAME_ACK, p));

    uint8_t token[16] = {9};
    std::thread aux([&] {
        if (!session.run_aux(av[0], token)) ::close(av[0]);
    });
    FakeHost auxhost(av[1]);
    CHECK(auxhost.expect(INKW_AUX_HELLO, p));
    for (int i = 0; i < 100 && !session.aux_connected(); i++) std::this_thread::sleep_for(std::chrono::milliseconds(5));
    CHECK(session.aux_connected());

    // PING on the aux link is answered there.
    inkw_ping ping{7, 0, 555};
    auxhost.w.send(INKW_PING, &ping, sizeof(ping));
    CHECK(auxhost.expect(INKW_PONG, p));
    inkw_pong pong;
    std::memcpy(&pong, p.data(), sizeof(pong));
    CHECK(pong.seq == 7 && pong.host_us == 555);

    // Input goes over both links with the same sequence number in flags.
    auto read_input = [](FakeHost &h, uint16_t &flags) {
        inkw_header hd;
        std::vector<uint8_t> pl;
        while (h.r.read_exact(&hd, sizeof(hd))) {
            pl.resize(hd.length);
            if (!h.r.read_exact(pl.data(), hd.length)) return false;
            if (hd.type == INKW_PEN) {
                flags = hd.flags;
                return true;
            }
        }
        return false;
    };
    uint8_t pen[40] = {};
    for (int i = 0; i < 2; i++) CHECK(session.send(INKW_PEN, pen, sizeof(pen)));
    uint16_t f1 = 0, f2 = 0, a1 = 0, a2 = 0;
    CHECK(read_input(host, f1) && read_input(host, f2));
    CHECK(read_input(auxhost, a1) && read_input(auxhost, a2));
    CHECK(f1 == a1 && f2 == a2 && uint16_t(f2 - f1) == 1);

    // A REFINE based on frame 2, which hasn't arrived: it waits for frame 2
    // (which doesn't touch its tile) and is applied with it, not before.
    {
        auto t = FakeHost::tile_msg(64, 0, 64, 64, INKW_ENC_LZ4, solid_rgb(64, 64, 1, 2, 3));
        inkw_refine rf{2, 3};
        std::vector<uint8_t> m(sizeof(rf));
        std::memcpy(m.data(), &rf, sizeof(rf));
        m.insert(m.end(), t.begin(), t.end());
        auxhost.w.send(INKW_REFINE, m.data(), uint32_t(m.size()));
    }
    std::this_thread::sleep_for(std::chrono::milliseconds(100));  // > one refresh: aux may self-present
    CHECK(session.refines_applied() == 0);
    host.send_frame(2, 3, {FakeHost::tile_msg(0, 0, 64, 64, INKW_ENC_RAW, solid_rgb(64, 64, 60, 60, 60))});
    CHECK(host.expect(INKW_FRAME_ACK, p));
    CHECK(session.refines_applied() == 1);

    // The primary dies; the host promotes the aux link and carries on over it.
    ::shutdown(sv[1], SHUT_RDWR);
    auxhost.w.send(INKW_AUX_PROMOTE, nullptr, 0);
    auxhost.send_frame(3, 3, {FakeHost::tile_msg(0, 0, 64, 64, INKW_ENC_RAW, solid_rgb(64, 64, 200, 0, 0))});
    CHECK(auxhost.expect(INKW_FRAME_ACK, p));
    inkw_frame_ack fa;
    std::memcpy(&fa, p.data(), sizeof(fa));
    CHECK(fa.frame_id == 3);
    CHECK(session.promotions() == 1);
    CHECK(session.connected());
    CHECK(ended == -1);
    std::vector<uint8_t> canvas;
    CHECK(session.compositor()->read_canvas(canvas));
    CHECK(px(canvas, 128, 5, 5)[0] == 200);  // frame over the promoted link
    CHECK(px(canvas, 128, 70, 5)[0] == 1);   // refinement kept
    // Input now goes once, over the promoted link, sequence continuing.
    CHECK(session.send(INKW_PEN, pen, sizeof(pen)));
    uint16_t f3 = 0;
    CHECK(read_input(auxhost, f3));
    CHECK(uint16_t(f3 - f2) == 1);

    // Ending: the promoted link closes, the session ends as lost.
    ::shutdown(av[1], SHUT_RDWR);
    client.join();
    aux.join();
    CHECK(ended == END_LOST);
    target.destroy();
    close(sv[0]);
    close(sv[1]);
    close(av[1]);
}

// Striped frames (§8.3): a frame's Wi-Fi part may arrive before or after its
// USB part; the frame waits for it until the deadline, a REFINE on the same
// link doesn't block it, and a part that misses the deadline is reported in
// FRAME_ACK, then shown when it turns up unless a newer frame touched its
// area, and reported with STRIPE_LATE either way.
static void test_striped(VkContext &ctx) {
    int sv[2], av[2];
    CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, sv) == 0);
    CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, av) == 0);
    DeviceInfo info;
    info.panel_width = 192;
    info.panel_height = 64;
    info.refresh_mhz = {90000};
    info.name = "stripe";
    info.app_version = "0.0";
    info.idle_timeout_ms = 2000;
    Session session(&ctx, info, {});
    OffscreenTarget target;
    CHECK(target.create(&ctx, 192, 64));
    session.set_target(&target);
    std::thread client([&] { session.run_primary(sv[0]); });
    FakeHost host(sv[1]);
    std::vector<uint8_t> p;
    CHECK(host.expect(INKW_HELLO_DEVICE, p));
    host.hello_and_configure(4, 192, 64);
    CHECK(host.expect(INKW_CONFIGURE_ACK, p));
    host.send_frame(1, 4, {FakeHost::tile_msg(0, 0, 64, 64, INKW_ENC_RAW, solid_rgb(64, 64, 10, 10, 10))});
    CHECK(host.expect(INKW_FRAME_ACK, p));
    uint8_t token[16] = {3};
    std::thread aux([&] {
        if (!session.run_aux(av[0], token)) ::close(av[0]);
    });
    FakeHost auxhost(av[1]);
    CHECK(auxhost.expect(INKW_AUX_HELLO, p));
    for (int i = 0; i < 100 && !session.aux_connected(); i++) std::this_thread::sleep_for(std::chrono::milliseconds(5));

    auto stripe = [&](uint32_t frame, uint16_t x, uint8_t v) {
        auto t = FakeHost::tile_msg(x, 0, 64, 64, INKW_ENC_LZ4, solid_rgb(64, 64, v, v, v));
        inkw_stripe st{frame, 4};
        inkw_header ih{INKW_TILE, 0, uint32_t(t.size())};
        std::vector<uint8_t> m(sizeof(st) + sizeof(ih));
        std::memcpy(m.data(), &st, sizeof(st));
        std::memcpy(m.data() + sizeof(st), &ih, sizeof(ih));
        m.insert(m.end(), t.begin(), t.end());
        auxhost.w.send(INKW_STRIPE, m.data(), uint32_t(m.size()));
    };
    auto ack = [&](inkw_frame_ack &a) {
        bool ok = host.expect(INKW_FRAME_ACK, p);
        CHECK(ok && p.size() >= sizeof(a));
        if (ok) std::memcpy(&a, p.data(), sizeof(a));
        return ok;
    };
    auto pixel = [&](uint32_t x) {
        std::vector<uint8_t> canvas;
        CHECK(session.compositor()->read_canvas(canvas));
        return canvas.empty() ? -1 : int(px(canvas, 192, x, 5)[0]);
    };
    inkw_frame_ack a{};

    // Wi-Fi part first.
    stripe(2, 64, 20);
    std::this_thread::sleep_for(std::chrono::milliseconds(30));
    host.send_frame(2, 4, {FakeHost::tile_msg(0, 0, 64, 64, INKW_ENC_RAW, solid_rgb(64, 64, 21, 0, 0))}, 0, 1,
                    200000);
    CHECK(ack(a) && a.frame_id == 2 && a.aux_missing == 0 && a.aux_done_us != 0);
    CHECK(pixel(5) == 21 && pixel(70) == 20);

    // Wi-Fi part after the USB part, behind a REFINE on the same link: the
    // frame waits for it (and the aux thread isn't blocked by the waiting frame).
    host.send_frame(3, 4, {FakeHost::tile_msg(0, 0, 64, 64, INKW_ENC_RAW, solid_rgb(64, 64, 31, 0, 0))}, 0, 1,
                    500000);
    std::this_thread::sleep_for(std::chrono::milliseconds(40));
    {
        auto t = FakeHost::tile_msg(128, 0, 64, 64, INKW_ENC_LZ4, solid_rgb(64, 64, 33, 3, 3));
        inkw_refine rf{3, 4};
        std::vector<uint8_t> m(sizeof(rf));
        std::memcpy(m.data(), &rf, sizeof(rf));
        m.insert(m.end(), t.begin(), t.end());
        auxhost.w.send(INKW_REFINE, m.data(), uint32_t(m.size()));
    }
    stripe(3, 64, 30);
    CHECK(ack(a) && a.frame_id == 3 && a.aux_missing == 0);
    CHECK(a.aux_done_us > a.received_us);
    CHECK(pixel(5) == 31 && pixel(70) == 30);

    auto late_report = [&](inkw_stripe_late &l) {
        bool ok = host.expect(INKW_STRIPE_LATE, p);
        CHECK(ok && p.size() >= sizeof(l));
        if (ok) std::memcpy(&l, p.data(), sizeof(l));
        return ok;
    };
    inkw_stripe_late l{};

    // Missed deadline: shown without it, and the ack says late parts get
    // reported. When it comes, nothing newer has touched its area: shown.
    host.send_frame(4, 4, {FakeHost::tile_msg(0, 0, 64, 64, INKW_ENC_RAW, solid_rgb(64, 64, 41, 0, 0))}, 0, 1,
                    20000);
    CHECK(ack(a) && a.frame_id == 4 && a.aux_missing == 1 && a.aux_done_us == 0);
    CHECK(host.last_flags & INKW_ACK_REPORTS_LATE);
    CHECK(pixel(5) == 41 && pixel(70) == 30);
    stripe(4, 64, 40);
    CHECK(late_report(l) && l.frame_id == 4 && l.applied == 1);
    CHECK(session.stripes_late() == 1 && session.stripes_late_shown() == 1);
    CHECK(pixel(5) == 41 && pixel(70) == 40);

    // Missed again, but frame 6 changes that area before the part comes: dropped.
    host.send_frame(5, 4, {FakeHost::tile_msg(0, 0, 64, 64, INKW_ENC_RAW, solid_rgb(64, 64, 51, 0, 0))}, 0, 1,
                    20000);
    CHECK(ack(a) && a.frame_id == 5 && a.aux_missing == 1);
    host.send_frame(6, 4, {FakeHost::tile_msg(64, 0, 64, 64, INKW_ENC_RAW, solid_rgb(64, 64, 66, 0, 0))});
    CHECK(ack(a) && a.frame_id == 6 && a.aux_missing == 0 && !(host.last_flags & INKW_ACK_REPORTS_LATE));
    stripe(5, 64, 50);
    CHECK(late_report(l) && l.frame_id == 5 && l.applied == 0);
    CHECK(session.stripes_late() == 2 && session.stripes_late_shown() == 1);
    CHECK(pixel(5) == 51 && pixel(70) == 66);

    // HALF_TILE as a striped part (§5.10, §8.3). On time: applied with the
    // frame, bit-exact with the reference.
    HalfPicture hp(192, 64, 5);
    auto stripe_msg = [&](uint32_t frame, uint16_t type, const std::vector<uint8_t> &body) {
        inkw_stripe st{frame, 4};
        inkw_header ih{type, 0, uint32_t(body.size())};
        std::vector<uint8_t> m(sizeof(st) + sizeof(ih));
        std::memcpy(m.data(), &st, sizeof(st));
        std::memcpy(m.data() + sizeof(st), &ih, sizeof(ih));
        m.insert(m.end(), body.begin(), body.end());
        auxhost.w.send(INKW_STRIPE, m.data(), uint32_t(m.size()));
    };
    stripe_msg(7, INKW_HALF_TILE, hp.msg(64, 0, 128, 64));
    host.send_frame_msgs(7, 4, {{INKW_HALF_TILE, hp.msg(0, 0, 64, 64)}}, 1, 200000);
    CHECK(ack(a) && a.frame_id == 7 && a.aux_missing == 0);
    {
        std::vector<uint8_t> canvas;
        CHECK(session.compositor()->read_canvas(canvas));
        CHECK(canvas_diff(canvas, 192, 0, 0, 64, 64, hp.expected(0, 0, 64, 64)) == 0);
        CHECK(canvas_diff(canvas, 192, 64, 0, 128, 64, hp.expected(64, 0, 128, 64)) == 0);
    }
    // Late: a lossy part is never shown late; reported dropped, so the host
    // re-sends it at once.
    host.send_frame(8, 4, {FakeHost::tile_msg(0, 0, 64, 64, INKW_ENC_RAW, solid_rgb(64, 64, 81, 0, 0))}, 0, 1,
                    20000);
    CHECK(ack(a) && a.frame_id == 8 && a.aux_missing == 1 && (host.last_flags & INKW_ACK_REPORTS_LATE));
    const int before = pixel(70);
    stripe_msg(8, INKW_HALF_TILE, HalfPicture(192, 64, 6).msg(64, 0, 128, 64));
    CHECK(late_report(l) && l.frame_id == 8 && l.applied == 0);
    CHECK(pixel(5) == 81 && pixel(70) == before);

    session.stop();
    client.join();
    aux.join();
    target.destroy();
    close(sv[0]);
    close(sv[1]);
    close(av[1]);
}

static void test_tile_codec() {
    const uint32_t w = 37, h = 5;  // odd width exercises the scalar tail
    auto rgb = gradient_rgb(w, h);
    std::vector<uint8_t> out(size_t(w) * h * 4);
    CHECK(decode_tile_rgbx(INKW_ENC_RAW, INKW_FMT_RGB888, rgb.data(), rgb.size(), w, h, uint32_t(rgb.size()),
                           out.data(), w * 4));
    bool same = true;
    for (size_t i = 0; i < size_t(w) * h; i++)
        same &= out[i * 4] == rgb[i * 3] && out[i * 4 + 1] == rgb[i * 3 + 1] && out[i * 4 + 2] == rgb[i * 3 + 2] &&
                out[i * 4 + 3] == 0xff;
    CHECK(same);

    auto lz = FakeHost::tile_msg(0, 0, w, h, INKW_ENC_LZ4, rgb);
    std::fill(out.begin(), out.end(), 0);
    CHECK(decode_tile_rgbx(INKW_ENC_LZ4, INKW_FMT_RGB888, lz.data() + sizeof(inkw_tile), lz.size() - sizeof(inkw_tile),
                           w, h, uint32_t(rgb.size()), out.data(), w * 4));
    CHECK(out[4 * 10] == rgb[3 * 10] && out[4 * 10 + 2] == rgb[3 * 10 + 2]);

#if INKWIRE_WITH_ZSTD
    std::vector<uint8_t> z(ZSTD_compressBound(rgb.size()));
    z.resize(ZSTD_compress(z.data(), z.size(), rgb.data(), rgb.size(), 3));
    std::fill(out.begin(), out.end(), 0);
    CHECK(decode_tile_rgbx(INKW_ENC_ZSTD, INKW_FMT_RGB888, z.data(), z.size(), w, h, uint32_t(rgb.size()), out.data(),
                           w * 4));
    CHECK(out[4 * 50 + 1] == rgb[3 * 50 + 1]);
#endif
    // GDIFF (planes G, R-G, B-G): exact, raw and compressed, packed RGB and RGBX.
    {
        const size_t n = size_t(w) * h;
        std::vector<uint8_t> planes(n * 3);
        for (size_t i = 0; i < n; i++) {
            planes[i] = rgb[i * 3 + 1];
            planes[n + i] = uint8_t(rgb[i * 3] - rgb[i * 3 + 1]);
            planes[2 * n + i] = uint8_t(rgb[i * 3 + 2] - rgb[i * 3 + 1]);
        }
        std::vector<uint8_t> back(n * 3);
        CHECK(decode_tile_rgb(INKW_ENC_RAW, INKW_FMT_GDIFF, planes.data(), planes.size(), w, h,
                              uint32_t(planes.size()), back.data()));
        CHECK(back == rgb);
        std::fill(out.begin(), out.end(), 0);
        CHECK(decode_tile_rgbx(INKW_ENC_RAW, INKW_FMT_GDIFF, planes.data(), planes.size(), w, h,
                               uint32_t(planes.size()), out.data(), w * 4));
        bool ok = true;
        for (size_t i = 0; i < n; i++)
            ok &= out[i * 4] == rgb[i * 3] && out[i * 4 + 1] == rgb[i * 3 + 1] && out[i * 4 + 2] == rgb[i * 3 + 2];
        CHECK(ok);
#if INKWIRE_WITH_ZSTD
        std::vector<uint8_t> zp(ZSTD_compressBound(planes.size()));
        zp.resize(ZSTD_compress(zp.data(), zp.size(), planes.data(), planes.size(), 1));
        std::fill(back.begin(), back.end(), 0);
        CHECK(decode_tile_rgb(INKW_ENC_ZSTD, INKW_FMT_GDIFF, zp.data(), zp.size(), w, h, uint32_t(planes.size()),
                              back.data()));
        CHECK(back == rgb);
#endif
        CHECK(supported_tile_codecs() & INKW_CODEC_TILE_GDIFF);
        CHECK(!decode_tile_rgb(INKW_ENC_RAW, 7, planes.data(), planes.size(), w, h, uint32_t(planes.size()),
                               back.data()));
    }
    // Malformed: wrong raw_len and truncated LZ4 must fail, not crash.
    CHECK(!decode_tile_rgbx(INKW_ENC_RAW, INKW_FMT_RGB888, rgb.data(), rgb.size(), w, h, 12, out.data(), w * 4));
    CHECK(!decode_tile_rgbx(INKW_ENC_LZ4, INKW_FMT_RGB888, lz.data() + sizeof(inkw_tile), 3, w, h,
                            uint32_t(rgb.size()), out.data(), w * 4));
}

static void test_session(VkContext &ctx) {
    int sv[2];
    CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, sv) == 0);
    DeviceInfo info;
    info.panel_width = 256;
    info.panel_height = 128;
    info.refresh_mhz = {60000, 90000};
    info.name = "test device";
    info.app_version = "0.0";
    info.input_caps = INKW_INPUT_TOUCH | INKW_INPUT_PEN;
    uint32_t cfg_w = 0, cfg_refresh = 0;
    SessionCallbacks cb;
    cb.on_configure = [&](uint32_t w, uint32_t, uint32_t r) {
        cfg_w = w;
        cfg_refresh = r;
    };
    Session session(&ctx, info, cb);
    OffscreenTarget exact, letterbox;
    CHECK(exact.create(&ctx, 256, 128));
    CHECK(letterbox.create(&ctx, 256, 256));
    session.set_target(&exact);
    std::thread client([&] { session.run_primary(sv[0]); });

    FakeHost host(sv[1]);
    std::vector<uint8_t> p;
    CHECK(host.expect(INKW_HELLO_DEVICE, p));
    inkw_hello_device hd;
    std::memcpy(&hd, p.data(), sizeof(hd));
    CHECK(std::memcmp(hd.magic, "INKW", 4) == 0);
    CHECK(hd.panel_width == 256 && hd.num_refresh == 2);
    CHECK((hd.codecs & (INKW_CODEC_TILE_RAW | INKW_CODEC_TILE_LZ4)) == (INKW_CODEC_TILE_RAW | INKW_CODEC_TILE_LZ4));
    uint32_t r1;
    std::memcpy(&r1, p.data() + sizeof(hd) + 4, 4);
    CHECK(r1 == 90000);

    host.hello_and_configure(7, 256, 128);
    CHECK(host.expect(INKW_CONFIGURE_ACK, p));
    inkw_configure_ack ca;
    std::memcpy(&ca, p.data(), sizeof(ca));
    CHECK(ca.config_id == 7 && ca.status == 0);
    CHECK(cfg_w == 256 && cfg_refresh == 90000);

    // PING outside a frame
    inkw_ping ping{42, 0, 123456};
    host.w.send(INKW_PING, &ping, sizeof(ping));
    CHECK(host.expect(INKW_PONG, p));
    inkw_pong pong;
    std::memcpy(&pong, p.data(), sizeof(pong));
    CHECK(pong.seq == 42 && pong.host_us == 123456 && pong.device_us > 0);

    // Frame 1: red 64x64 at (0,0) raw, gradient 64x64 at (64,64) LZ4, plus FILL noise.
    std::vector<uint8_t> fill(1000, 0xAB);
    host.w.send(INKW_FILL, fill.data(), uint32_t(fill.size()));
    auto grad = gradient_rgb(64, 64);
    host.send_frame(1, 7,
                    {FakeHost::tile_msg(0, 0, 64, 64, INKW_ENC_RAW, solid_rgb(64, 64, 255, 0, 0)),
                     FakeHost::tile_msg(64, 64, 64, 64, INKW_ENC_LZ4, grad)});
    CHECK(host.expect(INKW_FRAME_ACK, p));
    inkw_frame_ack fa;
    std::memcpy(&fa, p.data(), sizeof(fa));
    CHECK(fa.frame_id == 1);
    CHECK(fa.received_us <= fa.decoded_us && fa.decoded_us <= fa.presented_us);

    std::vector<uint8_t> canvas, out;
    CHECK(session.compositor()->read_canvas(canvas));
    CHECK(px(canvas, 256, 10, 10)[0] == 255 && px(canvas, 256, 10, 10)[1] == 0);
    CHECK(px(canvas, 256, 64 + 5, 64 + 3)[0] == uint8_t(5 * 4) && px(canvas, 256, 64 + 5, 64 + 3)[1] == uint8_t(3 * 4));
    CHECK(px(canvas, 256, 200, 10)[0] == 0 && px(canvas, 256, 200, 10)[3] == 255);  // cleared black

    // Offscreen target is BGRA: red pixel => B=0,G=0,R=255. 1:1 blit must be exact.
    CHECK(exact.read(out));
    CHECK(out[(10 * 256 + 10) * 4 + 2] == 255 && out[(10 * 256 + 10) * 4 + 0] == 0);
    const uint8_t *g = &out[((64 + 3) * 256 + 64 + 5) * 4];
    CHECK(g[2] == uint8_t(5 * 4) && g[1] == uint8_t(3 * 4) && g[0] == uint8_t((5 ^ 3) * 7));
    CHECK(exact.presents() == 1);

    // Stale config frame is dropped (no ack, canvas unchanged); next frame acks.
    host.send_frame(2, 6, {FakeHost::tile_msg(0, 0, 64, 64, INKW_ENC_RAW, solid_rgb(64, 64, 0, 255, 0))});

    // Letterbox target: 256x128 stream in 256x256 => bars top/bottom.
    session.set_target(&letterbox);
    host.send_frame(3, 7, {FakeHost::tile_msg(128, 0, 64, 64, INKW_ENC_RAW, solid_rgb(64, 64, 0, 0, 255))});
    CHECK(host.expect(INKW_FRAME_ACK, p));
    std::memcpy(&fa, p.data(), sizeof(fa));
    CHECK(fa.frame_id == 3);
    CHECK(letterbox.read(out));
    CHECK(out[(10 * 256 + 10) * 4 + 2] == 0);           // top bar black
    CHECK(out[((64 + 10) * 256 + 10) * 4 + 2] == 255);  // red tile, shifted down 64
    CHECK(session.compositor()->read_canvas(canvas));
    CHECK(px(canvas, 256, 10, 10)[0] == 255 && px(canvas, 256, 10, 10)[1] == 0);  // frame 2 dropped

    // ---- Aux link / REFINE (§8) ----
    int av[2];
    CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, av) == 0);
    uint8_t token[16] = {1, 2, 3};
    std::thread aux([&] { session.run_aux(av[0], token); });
    FakeHost auxhost(av[1]);
    CHECK(auxhost.expect(INKW_AUX_HELLO, p));
    CHECK(std::memcmp(p.data(), token, 16) == 0);
    auto refine = [&](uint32_t base, uint32_t cfg, uint16_t x, uint16_t y, uint8_t r, uint8_t gg, uint8_t b) {
        auto t = FakeHost::tile_msg(x, y, 64, 64, INKW_ENC_LZ4, solid_rgb(64, 64, r, gg, b));
        inkw_refine rf{base, cfg};
        std::vector<uint8_t> m(sizeof(rf));
        std::memcpy(m.data(), &rf, sizeof(rf));
        m.insert(m.end(), t.begin(), t.end());
        auxhost.w.send(INKW_REFINE, m.data(), uint32_t(m.size()));
    };
    // Cell (0,0) was last updated in frame 1. base 0 => stale => dropped.
    refine(0, 7, 0, 0, 1, 2, 3);
    // base 1 => applies. Cell (2,0) updated in frame 3, base 3 applies too.
    refine(1, 7, 0, 0, 10, 20, 30);
    // wrong config => dropped
    refine(5, 99, 0, 64, 9, 9, 9);
    // Then a primary frame drains anything queued.
    for (int i = 0; i < 100 && session.refines_applied() + session.refines_dropped() < 3; i++)
        std::this_thread::sleep_for(std::chrono::milliseconds(10));
    host.send_frame(4, 7, {FakeHost::tile_msg(192, 64, 64, 64, INKW_ENC_RAW, solid_rgb(64, 64, 7, 7, 7))});
    CHECK(host.expect(INKW_FRAME_ACK, p));
    CHECK(session.refines_applied() == 1);
    CHECK(session.refines_dropped() == 2);
    CHECK(session.compositor()->read_canvas(canvas));
    CHECK(px(canvas, 256, 5, 5)[0] == 10 && px(canvas, 256, 5, 5)[1] == 20 && px(canvas, 256, 5, 5)[2] == 30);
    CHECK(px(canvas, 256, 200, 70)[0] == 7);

    // Shutdown: host closes, client returns.
    ::shutdown(av[1], SHUT_RDWR);
    aux.join();
    ::shutdown(sv[1], SHUT_RDWR);
    client.join();
    CHECK(!session.connected());
    exact.destroy();
    letterbox.destroy();
    close(sv[0]);
    close(sv[1]);
    close(av[0]);
    close(av[1]);
}

// Link loss / intentional end / host suspend (PROTOCOL.md §1.1).
static void test_lifecycle(VkContext &ctx) {
    // 1) A blocked read on a non-socket fd (like AOA) is released by the wake fd.
    {
        int pfd[2];
        CHECK(pipe(pfd) == 0);
        int wfd = eventfd(0, EFD_CLOEXEC);
        FdReader r(pfd[0], 4096, 0, wfd);
        auto t0 = std::chrono::steady_clock::now();
        std::thread waker([&] {
            std::this_thread::sleep_for(std::chrono::milliseconds(50));
            uint64_t one = 1;
            CHECK(write(wfd, &one, 8) == 8);
        });
        uint8_t b;
        CHECK(!r.read_exact(&b, 1));
        waker.join();
        CHECK(std::chrono::steady_clock::now() - t0 < std::chrono::seconds(2));
        close(pfd[0]);
        close(pfd[1]);
        close(wfd);
    }
    auto run = [&](int timeout_ms, const std::function<void(FakeHost &, Session &)> &script, int want_kind) {
        int sv[2];
        CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, sv) == 0);
        DeviceInfo info;
        info.panel_width = 64;
        info.panel_height = 64;
        info.idle_timeout_ms = timeout_ms;
        info.wifi_addrs = "192.168.1.5:47820";
        int got_kind = -1;
        SessionCallbacks cb;
        cb.on_ended = [&](int k, const std::string &) { got_kind = k; };
        Session session(&ctx, info, cb);
        std::thread client([&] { session.run_primary(sv[0]); });
        FakeHost host(sv[1]);
        std::vector<uint8_t> p;
        CHECK(host.expect(INKW_HELLO_DEVICE, p));
        // trailing wifi_addrs string after name + version
        size_t off = sizeof(inkw_hello_device);
        for (int i = 0; i < 2; i++) off += 2 + (p[off] | (p[off + 1] << 8));
        uint16_t n = uint16_t(p[off] | (p[off + 1] << 8));
        CHECK(std::string(reinterpret_cast<char *>(&p[off + 2]), n) == "192.168.1.5:47820");
        host.hello_and_configure(1, 64, 64);
        CHECK(host.expect(INKW_CONFIGURE_ACK, p));
        script(host, session);
        client.join();
        CHECK(got_kind == want_kind);
        close(sv[0]);
        close(sv[1]);
    };
    // 2) Silence for longer than the idle timeout => LOST.
    auto t0 = std::chrono::steady_clock::now();
    run(300, [](FakeHost &, Session &) {}, END_LOST);
    CHECK(std::chrono::steady_clock::now() - t0 < std::chrono::seconds(3));
    // 3) Host suspend BYE => HOST_SUSPEND.
    run(0, [](FakeHost &h, Session &) {
        uint8_t bye[6] = {4, 0, 0, 0, 0, 0};
        h.w.send(INKW_BYE, bye, sizeof(bye));
    }, END_HOST_SUSPEND);
    // 4) Device ends the session: BYE reason 1 reaches the host, kind ENDED.
    run(0, [](FakeHost &h, Session &s) {
        s.end(INKW_BYE_USER, "bye");
        std::vector<uint8_t> p;
        CHECK(h.expect(INKW_BYE, p));
        uint32_t reason;
        std::memcpy(&reason, p.data(), 4);
        CHECK(reason == INKW_BYE_USER);
    }, END_ENDED);
    // 5) Preset is announced after HELLO; SET_REFRESH reaches the app; report_refresh
    //    sends STATS with the new rate; set_preset sends PREFERENCES.
    {
        int sv[2];
        CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, sv) == 0);
        DeviceInfo info;
        info.panel_width = 64;
        info.panel_height = 64;
        info.preset = 1;
        uint32_t asked = 0;
        std::atomic<int> got_preset{-1}, got_flags{-1};
        SessionCallbacks cb;
        cb.on_preset = [&](uint8_t v, uint8_t f) {
            got_flags = f;
            got_preset = v;
        };
        Session *sp = nullptr;
        cb.on_refresh = [&](uint32_t mhz) {
            asked = mhz;
            sp->report_refresh(mhz);  // as the app does once the panel switched
        };
        Session session(&ctx, info, cb);
        sp = &session;
        std::thread client([&] { session.run_primary(sv[0]); });
        FakeHost host(sv[1]);
        std::vector<uint8_t> p;
        CHECK(host.expect(0x000A, p));
        CHECK(p.size() == 4 && p[0] == 1);
        host.hello_and_configure(1, 64, 64);
        CHECK(host.expect(INKW_CONFIGURE_ACK, p));
        uint32_t mhz = 60000;
        host.w.send(0x0009, &mhz, 4);
        CHECK(host.expect(INKW_STATS, p));
        inkw_stats st;
        std::memcpy(&st, p.data(), sizeof(st));
        CHECK(asked == 60000 && st.refresh_mhz == 60000);
        session.set_preset(0);
        CHECK(host.expect(0x000A, p));
        CHECK(p[0] == 0);
        uint8_t pref[4] = {1, 1, 0, 0};  // host-side tray toggle, panel may follow
        host.w.send(0x000A, pref, 4);
        for (int i = 0; i < 100 && got_preset != 1; i++) std::this_thread::sleep_for(std::chrono::milliseconds(5));
        CHECK(got_preset == 1 && got_flags == 1);
        session.set_display_modes({60000, 90000});  // user picked 60 Hz in Android settings
        CHECK(host.expect(0x000B, p));
        CHECK(p.size() == 12 && p[0] == 2);
        uint32_t first;
        std::memcpy(&first, p.data() + 4, 4);
        CHECK(first == 60000);
        ::shutdown(sv[1], SHUT_RDWR);
        client.join();
        close(sv[0]);
        close(sv[1]);
    }
    // 7) Debug stats: HOST_STATS gives the clock offset, so capture-to-present
    //    latency shows up in the extended STATS and in the overlay snapshot.
    run(5000, [](FakeHost &h, Session &s) {
        const int64_t offset = 1000;  // device clock 1 ms ahead of the host
        uint8_t hs[56] = {};
        uint32_t streaming = 90000;
        std::memcpy(hs + 52, &streaming, 4);
        uint32_t budget = 300000, rtt = 2500;
        std::memcpy(hs, &budget, 4);
        std::memcpy(hs + 8, &rtt, 4);
        std::memcpy(hs + 16, &offset, 8);
        h.w.send(0x000C, hs, sizeof(hs));
        auto tile = FakeHost::tile_msg(0, 0, 64, 64, INKW_ENC_LZ4, solid_rgb(64, 64, 1, 2, 3));
        auto host_now = [&] { return now_ns() / 1000 - uint64_t(offset); };
        std::vector<uint8_t> p;
        for (uint32_t i = 1; i <= 3; i++) {
            h.send_frame(i, 1, {tile}, host_now() - 5000);  // captured 5 ms ago
            CHECK(h.expect(INKW_FRAME_ACK, p));
            std::this_thread::sleep_for(std::chrono::milliseconds(600));
        }
        CHECK(h.expect(INKW_STATS, p));
        CHECK(p.size() >= 36);
        uint32_t f[9];
        std::memcpy(f, p.data(), 36);
        CHECK(f[4] >= 1);                       // frames_presented
        CHECK(f[5] >= 5000 && f[5] < 1000000);  // latency_mean_us
        CHECK(f[7] > 0);                        // primary_rx_kbps
        DebugStats d = s.debug_stats();
        CHECK(d.valid && d.host_valid && d.latency_mean_ms >= 5.f && d.lossless_share > 0.99f);
        CHECK(d.lossless_ratio > 10.f && d.rtt_ms == 2.5f && d.host_refresh_hz == 90.f);
        std::string text = format_debug_stats(d);
        CHECK(text.find("Latency capture to screen") != std::string::npos);
        std::printf("%s\n", text.c_str());
        ::shutdown(h.fd, SHUT_RDWR);
    }, END_LOST);
    // 6) PINGs keep a session alive past the idle timeout.
    run(300, [](FakeHost &h, Session &s) {
        for (int i = 0; i < 6; i++) {
            std::this_thread::sleep_for(std::chrono::milliseconds(100));
            inkw_ping ping{uint32_t(i), 0, 1};
            h.w.send(INKW_PING, &ping, sizeof(ping));
        }
        CHECK(s.connected());
        ::shutdown(h.fd, SHUT_RDWR);
    }, END_LOST);
}

#if INKWIRE_WITH_PYROWAVE
// Encodes a synthetic image with PyroWave (separate device, CPU input path),
// sends it as a PYROWAVE update and checks the decoded canvas is close.
static void test_pyrowave(VkContext &ctx) {
    const uint32_t W = 256, H = 128, RW = 128, RH = 64, RX = 64, RY = 32;
    pyrowave_device enc_dev;
    CHECK(pyrowave_create_default_device(&enc_dev) == PYROWAVE_SUCCESS);
    pyrowave_encoder enc;
    pyrowave_encoder_create_info eci{enc_dev, int(RW), int(RH), PYROWAVE_CHROMA_SUBSAMPLING_444};
    CHECK(pyrowave_encoder_create(&eci, &enc) == PYROWAVE_SUCCESS);

    // Smooth RGB test pattern -> BT.709 full-range YCbCr 4:4:4 planes.
    std::vector<uint8_t> rgb(size_t(RW) * RH * 3), planes[3];
    for (auto &p : planes) p.resize(size_t(RW) * RH);
    for (uint32_t y = 0; y < RH; y++)
        for (uint32_t x = 0; x < RW; x++) {
            size_t i = size_t(y) * RW + x;
            float r = x / float(RW - 1), g = y / float(RH - 1), b = 0.5f + 0.4f * ((x + y) % 32 < 16 ? 1 : -1) * 0.2f;
            rgb[i * 3] = uint8_t(r * 255 + 0.5f);
            rgb[i * 3 + 1] = uint8_t(g * 255 + 0.5f);
            rgb[i * 3 + 2] = uint8_t(b * 255 + 0.5f);
            float Y = 0.2126f * r + 0.7152f * g + 0.0722f * b;
            float Cb = (b - Y) / 1.8556f + 0.5f, Cr = (r - Y) / 1.5748f + 0.5f;
            planes[0][i] = uint8_t(Y * 255 + 0.5f);
            planes[1][i] = uint8_t(Cb * 255 + 0.5f);
            planes[2][i] = uint8_t(Cr * 255 + 0.5f);
        }
    pyrowave_cpu_buffer cb{};
    for (int i = 0; i < 3; i++) {
        cb.data[i] = planes[i].data();
        cb.row_stride_in_bytes[i] = RW;
        cb.plane_size_in_bytes[i] = planes[i].size();
    }
    cb.width = int(RW);
    cb.height = int(RH);
    cb.format = PYROWAVE_CPU_BUFFER_FORMAT_YUV444P;
    pyrowave_rate_control rc{size_t(RW) * RH * 2};  // generous: near-lossless
    CHECK(pyrowave_encoder_encode_cpu(enc, &cb, &rc) == PYROWAVE_SUCCESS);
    size_t npk = 0;
    const size_t boundary = 64 * 1024;
    CHECK(pyrowave_encoder_compute_num_packets(enc, boundary, &npk) == PYROWAVE_SUCCESS);
    std::vector<pyrowave_packet> pk(npk);
    std::vector<uint8_t> bits(npk * boundary);
    size_t out = 0;
    CHECK(pyrowave_encoder_packetize(enc, pk.data(), boundary, &out, bits.data(), bits.size()) == PYROWAVE_SUCCESS);

    inkw_pyrowave pw{uint16_t(RX), uint16_t(RY), uint16_t(RW), uint16_t(RH), 1, {0, 0, 0}, uint32_t(out)};
    std::vector<uint8_t> msg(sizeof(pw));
    std::memcpy(msg.data(), &pw, sizeof(pw));
    for (size_t i = 0; i < out; i++) {
        uint32_t sz = uint32_t(pk[i].size);
        const uint8_t *b = reinterpret_cast<const uint8_t *>(&sz);
        msg.insert(msg.end(), b, b + 4);
        msg.insert(msg.end(), bits.begin() + pk[i].offset, bits.begin() + pk[i].offset + pk[i].size);
    }
    pyrowave_encoder_destroy(enc);
    pyrowave_device_destroy(enc_dev);

    int sv[2];
    CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, sv) == 0);
    DeviceInfo info;
    info.panel_width = W;
    info.panel_height = H;
    info.refresh_mhz = {90000};
    Session session(&ctx, info, {});
    std::thread client([&] { session.run_primary(sv[0]); });
    FakeHost host(sv[1]);
    std::vector<uint8_t> p;
    CHECK(host.expect(INKW_HELLO_DEVICE, p));
    inkw_hello_device hd;
    std::memcpy(&hd, p.data(), sizeof(hd));
    CHECK(hd.codecs & INKW_CODEC_PYROWAVE_444);
    host.hello_and_configure(1, W, H);
    CHECK(host.expect(INKW_CONFIGURE_ACK, p));
    // Send the same rect in 3 frames to exercise decoder reuse across frames.
    for (uint32_t f = 1; f <= 3; f++) {
        inkw_frame_begin fb{f, 1, 0, 1};
        host.w.send(INKW_FRAME_BEGIN, &fb, sizeof(fb));
        host.w.send(INKW_PYROWAVE, msg.data(), uint32_t(msg.size()));
        inkw_frame_end fe{f, uint32_t(msg.size())};
        host.w.send(INKW_FRAME_END, &fe, sizeof(fe));
        CHECK(host.expect(INKW_FRAME_ACK, p));
    }
    std::vector<uint8_t> canvas;
    CHECK(session.compositor()->read_canvas(canvas));
    double err = 0;
    int maxerr = 0;
    for (uint32_t y = 0; y < RH; y++)
        for (uint32_t x = 0; x < RW; x++)
            for (int c = 0; c < 3; c++) {
                int d = std::abs(int(px(canvas, W, RX + x, RY + y)[c]) - int(rgb[(size_t(y) * RW + x) * 3 + c]));
                err += d;
                maxerr = std::max(maxerr, d);
            }
    err /= double(RW) * RH * 3;
    std::fprintf(stderr, "PyroWave round trip: mean abs err %.3f, max %d (%zu packets, %zu bytes)\n", err, maxerr,
                 out, msg.size());
    CHECK(err < 2.0);
    CHECK(px(canvas, W, 10, 10)[0] == 0);  // outside the rect untouched
    ::shutdown(sv[1], SHUT_RDWR);
    client.join();
    close(sv[0]);
    close(sv[1]);
}
#endif

// COPY (§5.9): an overlapping move with memmove semantics, applied before the
// frame's tiles.
static void test_copy(VkContext &ctx) {
    int sv[2];
    CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, sv) == 0);
    DeviceInfo info;
    info.panel_width = 128;
    info.panel_height = 64;
    SessionCallbacks cb;
    Session session(&ctx, info, cb);
    // The screen copy is updated from damage only after the first frame; it
    // must always equal the canvas.
    OffscreenTarget screen;
    CHECK(screen.create(&ctx, 128, 64));
    session.set_target(&screen);
    auto screen_matches_canvas = [&] {
        std::vector<uint8_t> c, o;
        CHECK(session.compositor()->read_canvas(c));
        CHECK(screen.read(o));
        for (size_t i = 0; i < c.size(); i += 4)
            if (c[i] != o[i + 2] || c[i + 1] != o[i + 1] || c[i + 2] != o[i]) return false;  // RGBA vs BGRA
        return true;
    };
    std::thread client([&] { session.run_primary(sv[0]); });
    FakeHost host(sv[1]);
    std::vector<uint8_t> p;
    CHECK(host.expect(INKW_HELLO_DEVICE, p));
    host.hello_and_configure(1, 128, 64);
    CHECK(host.expect(INKW_CONFIGURE_ACK, p));
    // Frame 1: red channel = x, so a shift is easy to check.
    std::vector<uint8_t> grad(128 * 64 * 3);
    for (uint32_t y = 0; y < 64; y++)
        for (uint32_t x = 0; x < 128; x++) {
            uint8_t *px = &grad[(y * 128 + x) * 3];
            px[0] = uint8_t(x);
            px[1] = uint8_t(y);
            px[2] = 7;
        }
    host.send_frame(1, 1, {FakeHost::tile_msg(0, 0, 128, 64, INKW_ENC_RAW, grad)});
    CHECK(host.expect(INKW_FRAME_ACK, p));
    CHECK(screen_matches_canvas());
    // Frame 2: COPY 0,0 96x64 right by 32 (overlapping), then a tile on the
    // exposed strip x 0..32.
    inkw_frame_begin fb{2, 1, 0, 1};
    host.w.send(INKW_FRAME_BEGIN, &fb, sizeof(fb));
    inkw_copy cp{0, 0, 96, 64, 32, 0};
    host.w.send(INKW_COPY, &cp, sizeof(cp));
    auto strip = FakeHost::tile_msg(0, 0, 32, 64, INKW_ENC_RAW, solid_rgb(32, 64, 200, 0, 0));
    host.w.send(INKW_TILE, strip.data(), uint32_t(strip.size()));
    inkw_frame_end fe{2, 0};
    host.w.send(INKW_FRAME_END, &fe, sizeof(fe));
    CHECK(host.expect(INKW_FRAME_ACK, p));
    std::vector<uint8_t> px;
    CHECK(session.compositor()->read_canvas(px));
    auto at = [&](uint32_t x, uint32_t y) { return &px[(y * 128 + x) * 4]; };
    CHECK(at(5, 3)[0] == 200);                        // exposed strip, new tile
    CHECK(at(32, 10)[0] == 0 && at(32, 10)[1] == 10);  // moved from x 0
    CHECK(at(100, 20)[0] == 68 && at(127, 63)[0] == 95 && at(127, 63)[1] == 63);
    CHECK(screen_matches_canvas());
    // Frame 3: one small LZ4 tile at an odd offset (packed RGB unpack on the GPU).
    host.send_frame(3, 1, {FakeHost::tile_msg(37, 11, 13, 7, INKW_ENC_LZ4, solid_rgb(13, 7, 1, 2, 250))});
    CHECK(host.expect(INKW_FRAME_ACK, p));
    CHECK(session.compositor()->read_canvas(px));
    CHECK(at(37, 11)[2] == 250 && at(49, 17)[0] == 1 && at(50, 17)[2] != 250 && at(37, 18)[2] != 250);
    CHECK(screen_matches_canvas());
    session.set_target(nullptr);
    ::shutdown(sv[1], SHUT_RDWR);
    client.join();
    close(sv[0]);
    close(sv[1]);
    screen.destroy();
    std::printf("copy ok\n");
}

// PYROWAVE tile mask (§5.4): only set tiles are written, clipped to the rect.
static void test_pyrowave_mask() {
    // Rect 32,64 160x64 on a 64 px grid: columns 0..2 (x 32..192), row 1 => 3 bits.
    inkw_pyrowave pw{32, 64, 160, 64, 1, {0, 0, 0}, 1};
    std::vector<uint8_t> d = {3, 0, 0, 0, 0xAA, 0xBB, 0xCC};  // one 3-byte packet
    auto none = pyrowave_regions(pw, d.data(), d.size(), 64);
    CHECK(none.size() == 1 && none[0].w == 160 && none[0].h == 64);  // no mask: whole rect
    d.push_back(0b101);  // columns 0 and 2
    auto r = pyrowave_regions(pw, d.data(), d.size(), 64);
    CHECK(r.size() == 2);
    CHECK(r[0].x == 0 && r[0].w == 32 && r[0].y == 0 && r[0].h == 64);   // canvas 32..64, clipped
    CHECK(r[1].x == 96 && r[1].w == 64 && r[1].y == 0 && r[1].h == 64);  // canvas 128..192
    d.back() = 0b111;  // all set: one merged run
    auto all = pyrowave_regions(pw, d.data(), d.size(), 64);
    CHECK(all.size() == 1 && all[0].x == 0 && all[0].w == 160);
    // Two rows: 0,0 128x128, tiles 2x2, mask 0b1001 (top-left, bottom-right).
    inkw_pyrowave pw2{0, 0, 128, 128, 1, {0, 0, 0}, 0};
    std::vector<uint8_t> m = {0b1001};
    auto r2 = pyrowave_regions(pw2, m.data(), m.size(), 64);
    CHECK(r2.size() == 2);
    CHECK(r2[0].x == 0 && r2[0].y == 0 && r2[0].w == 64 && r2[0].h == 64);
    CHECK(r2[1].x == 64 && r2[1].y == 64 && r2[1].w == 64 && r2[1].h == 64);
    std::printf("pyrowave mask ok\n");
}

// Presenting on its own thread (DeviceInfo::async_present): frames are acked
// while the screen image is unavailable, and the next present shows the
// newest canvas.
static void test_async_present(VkContext &ctx) {
    struct GatedTarget : PresentTarget {
        OffscreenTarget inner;
        std::mutex mu;
        std::condition_variable cv;
        bool open = true;
        std::atomic<int> waiting{0};
        bool acquire(TargetImage &out) override {
            std::unique_lock<std::mutex> l(mu);
            waiting++;
            cv.wait(l, [&] { return open; });
            waiting--;
            return inner.acquire(out);
        }
        bool present(VkQueue q, const TargetImage &img) override { return inner.present(q, img); }
        void set(bool o) {
            std::lock_guard<std::mutex> l(mu);
            open = o;
            cv.notify_all();
        }
    };
    int sv[2];
    CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, sv) == 0);
    DeviceInfo info;
    info.panel_width = 64;
    info.panel_height = 32;
    info.refresh_mhz = {60000};
    info.name = "async";
    info.app_version = "0.0";
    info.idle_timeout_ms = 2000;
    info.async_present = true;
    Session session(&ctx, info, SessionCallbacks{});
    GatedTarget target;
    CHECK(target.inner.create(&ctx, 64, 32));
    session.set_target(&target);
    std::thread client([&] { session.run_primary(sv[0]); });
    FakeHost host(sv[1]);
    std::vector<uint8_t> p;
    CHECK(host.expect(INKW_HELLO_DEVICE, p));
    host.hello_and_configure(1, 64, 32);
    CHECK(host.expect(INKW_CONFIGURE_ACK, p));
    auto wait_presents = [&](uint64_t n) {
        for (int i = 0; i < 200 && session.frames_presented() < n; i++)
            std::this_thread::sleep_for(std::chrono::milliseconds(5));
        return session.frames_presented() >= n;
    };
    host.send_frame(1, 1, {FakeHost::tile_msg(0, 0, 64, 32, INKW_ENC_RAW, solid_rgb(64, 32, 200, 0, 0))});
    CHECK(host.expect(INKW_FRAME_ACK, p));
    CHECK(wait_presents(1));
    std::vector<uint8_t> img;
    CHECK(target.inner.read(img));
    CHECK(px(img, 64, 10, 10)[2] == 200);  // the target is BGRA

    // No screen image available: frames are still decoded and acked.
    target.set(false);
    host.send_frame(2, 1, {FakeHost::tile_msg(0, 0, 64, 32, INKW_ENC_RAW, solid_rgb(64, 32, 0, 100, 0))});
    CHECK(host.expect(INKW_FRAME_ACK, p));
    for (int i = 0; i < 200 && target.waiting == 0; i++) std::this_thread::sleep_for(std::chrono::milliseconds(5));
    CHECK(target.waiting == 1);
    host.send_frame(3, 1, {FakeHost::tile_msg(0, 0, 32, 32, INKW_ENC_RAW, solid_rgb(32, 32, 0, 0, 150))});
    CHECK(host.expect(INKW_FRAME_ACK, p));
    const uint64_t before = session.frames_presented();
    target.set(true);
    // The blocked present shows frame 3 too (it was in the canvas by then).
    CHECK(wait_presents(before + 1));
    std::this_thread::sleep_for(std::chrono::milliseconds(50));
    CHECK(session.frames_presented() <= before + 2);
    CHECK(target.inner.read(img));
    CHECK(px(img, 64, 10, 10)[0] == 150);  // frame 3
    CHECK(px(img, 64, 40, 10)[1] == 100);  // frame 2

    ::shutdown(sv[1], SHUT_RDWR);
    client.join();
    session.set_target(nullptr);
    target.inner.destroy();
    close(sv[1]);
}

int main() {
    test_tile_codec();
    test_half_vector();
    test_pyrowave_mask();
    VkContext ctx;
    if (!ctx.init({}, false)) {
        std::fprintf(stderr, "no Vulkan device; set VK_ICD_FILENAMES to lavapipe\n");
        return 2;
    }
    test_session(ctx);
    test_lifecycle(ctx);
    test_copy(ctx);
    test_dual_link(ctx);
    test_aux_dialled(ctx);
    test_striped(ctx);
    test_half(ctx);
    test_async_present(ctx);
#if INKWIRE_WITH_PYROWAVE
    // PyroWave's own C test crashes on lavapipe (software Vulkan), so the
    // round trip only runs where a real GPU is available: INKWIRE_TEST_PYROWAVE=1.
    if (std::getenv("INKWIRE_TEST_PYROWAVE")) test_pyrowave(ctx);
    else std::fprintf(stderr, "skipping PyroWave round trip (set INKWIRE_TEST_PYROWAVE=1 on a real GPU)\n");
#endif
    ctx.destroy();
    if (g_failures) {
        std::fprintf(stderr, "%d check(s) failed\n", g_failures);
        return 1;
    }
    std::fprintf(stderr, "all tests passed\n");
    return 0;
}
