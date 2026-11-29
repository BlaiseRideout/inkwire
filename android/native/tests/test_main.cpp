// Linux tests for the client core. Runs a fake host over a socketpair against
// the real Session + Vulkan compositor (lavapipe in CI) and checks pixels.
#include <sys/socket.h>
#include <unistd.h>

#include <cstdio>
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
#include "inkwire/session.h"
#include "inkwire/stream_io.h"
#include "inkwire/targets.h"
#include "inkwire/tile_codec.h"
#include "inkwire_proto.h"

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

    bool read_msg(uint16_t &type, std::vector<uint8_t> &p) {
        inkw_header h;
        if (!r.read_exact(&h, sizeof(h))) return false;
        p.resize(h.length);
        type = h.type;
        return r.read_exact(p.data(), h.length);
    }
    // Reads until a message of `want` arrives (other messages are skipped).
    bool expect(uint16_t want, std::vector<uint8_t> &p) {
        uint16_t t;
        while (read_msg(t, p))
            if (t == want) return true;
        return false;
    }
    void hello_and_configure(uint32_t cfg, uint32_t w_, uint32_t h_) {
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
        inkw_configure c{cfg, w_, h_, 90000, INKW_CODEC_TILE_RAW | INKW_CODEC_TILE_LZ4, 64, 0, 0, 300000};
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
    void send_frame(uint32_t id, uint32_t cfg, const std::vector<std::vector<uint8_t>> &tiles) {
        inkw_frame_begin fb{id, cfg, 0, uint32_t(tiles.size())};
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

// ---------- tests ----------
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

int main() {
    test_tile_codec();
    VkContext ctx;
    if (!ctx.init({}, false)) {
        std::fprintf(stderr, "no Vulkan device; set VK_ICD_FILENAMES to lavapipe\n");
        return 2;
    }
    test_session(ctx);
    ctx.destroy();
    if (g_failures) {
        std::fprintf(stderr, "%d check(s) failed\n", g_failures);
        return 1;
    }
    std::fprintf(stderr, "all tests passed\n");
    return 0;
}
