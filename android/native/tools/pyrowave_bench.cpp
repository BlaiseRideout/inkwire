// PyroWave decode benchmark for a tablet's GPU, run from adb:
//
//   adb push inkwire_pyrowave_bench /data/local/tmp/
//   adb shell /data/local/tmp/inkwire_pyrowave_bench [frames] [bytes]
//
// Encodes a synthetic screen-like picture on the device's GPU (with the
// encoder Inkwire's host uses), then decodes it `frames` times (default 300)
// for each size, chroma format and decode path (fragment, as Inkwire uses on
// Mali and Adreno, and compute), and prints GPU time per decode from Vulkan
// timestamps, split into PyroWave's own stages (dequantize, inverse DWT), plus
// CPU time to parse, record and submit each decode. Each path also runs paced
// at 90 Hz (one decode per frame, GPU idle in between, as while streaming);
// back to back, frames overlap on the GPU and the timestamps overstate each
// decode. Runs on the fastest cores, like the app's frame threads. `bytes` is the encoded size per frame
// (default 230000: a 90 Hz frame on the MovinkPad's USB 2.0 link).
//
// Nothing here is Inkwire-specific beyond the synthetic picture, so numbers
// from it can back a change proposed to PyroWave upstream.
#include "pyrowave_c.cpp"  // PyroWave's C API, for its device and encoder internals

#include <sched.h>
#include <sys/resource.h>

#include <algorithm>
#include <chrono>
#include <cmath>
#include <cstdio>
#include <cstdlib>
#include <string>
#include <thread>
#include <vector>

namespace {

// A painting-app-like screen: soft gradients, a fine paper grain, brush
// strokes with hard and soft edges, and UI-like flat panels with text-like
// detail. BT.709 full range, written straight as Y/Cb/Cr planes.
void make_picture(int w, int h, bool c420, std::vector<uint8_t> planes[3]) {
    const int cw = c420 ? w / 2 : w, ch = c420 ? h / 2 : h;
    planes[0].resize(size_t(w) * h);
    planes[1].resize(size_t(cw) * ch);
    planes[2].resize(size_t(cw) * ch);
    auto hash = [](uint32_t x, uint32_t y) {
        uint32_t v = x * 374761393u + y * 668265263u;
        v = (v ^ (v >> 13)) * 1274126177u;
        return v ^ (v >> 16);
    };
    for (int y = 0; y < h; y++)
        for (int x = 0; x < w; x++) {
            float v = 200.f + 30.f * float(x) / float(w) - 20.f * float(y) / float(h);
            v += float(hash(uint32_t(x), uint32_t(y)) & 7) - 3.5f;  // paper grain
            // Brush strokes: sine bands, hard-edged near the middle.
            float s = std::sin(float(x) * 0.013f + std::sin(float(y) * 0.007f) * 3.f);
            if (s > 0.8f) v -= 120.f * (s - 0.8f) * 5.f;
            if (std::fabs(float(y) - float(h) * 0.5f - 80.f * std::sin(float(x) * 0.01f)) < 6.f) v = 30.f;
            // UI panel down the left with text-like detail.
            if (x < w / 8) v = ((y / 14) % 3 == 0 && (hash(uint32_t(x / 3), uint32_t(y / 3)) & 3) == 0) ? 40.f : 60.f;
            planes[0][size_t(y) * w + x] = uint8_t(std::min(255.f, std::max(0.f, v)));
        }
    for (int y = 0; y < ch; y++)
        for (int x = 0; x < cw; x++) {
            planes[1][size_t(y) * cw + x] = uint8_t(128 + 40.f * std::sin(float(x) * 6.f / float(cw)));
            planes[2][size_t(y) * cw + x] = uint8_t(128 + 30.f * std::cos(float(y) * 4.f / float(ch)));
        }
}

struct Encoded {
    std::vector<std::vector<uint8_t>> packets;
    size_t bytes = 0;
};

bool encode(pyrowave_device dev, int w, int h, bool c420, size_t target, Encoded &out) {
    pyrowave_encoder enc;
    pyrowave_encoder_create_info eci{dev, w, h,
                                     c420 ? PYROWAVE_CHROMA_SUBSAMPLING_420 : PYROWAVE_CHROMA_SUBSAMPLING_444};
    if (pyrowave_encoder_create(&eci, &enc) != PYROWAVE_SUCCESS) {
        std::fprintf(stderr, "encoder create failed\n");
        return false;
    }
    std::vector<uint8_t> planes[3];
    make_picture(w, h, c420, planes);
    pyrowave_cpu_buffer cb{};
    for (int i = 0; i < 3; i++) {
        cb.data[i] = planes[i].data();
        cb.row_stride_in_bytes[i] = size_t(i && c420 ? w / 2 : w);
        cb.plane_size_in_bytes[i] = planes[i].size();
    }
    cb.width = w;
    cb.height = h;
    cb.format = c420 ? PYROWAVE_CPU_BUFFER_FORMAT_YUV420P : PYROWAVE_CPU_BUFFER_FORMAT_YUV444P;
    pyrowave_rate_control rc{target};
    bool ok = pyrowave_encoder_encode_cpu(enc, &cb, &rc) == PYROWAVE_SUCCESS;
    if (!ok) std::fprintf(stderr, "encode failed\n");
    // Packets of up to 64 KiB, as Inkwire's host sends them.
    const size_t boundary = 64 * 1024;
    size_t n = 0;
    ok = ok && pyrowave_encoder_compute_num_packets(enc, boundary, &n) == PYROWAVE_SUCCESS;
    std::vector<pyrowave_packet> pk(n);
    std::vector<uint8_t> bits(n * boundary);
    size_t got = 0;
    ok = ok && pyrowave_encoder_packetize(enc, pk.data(), boundary, &got, bits.data(), bits.size()) ==
                   PYROWAVE_SUCCESS;
    for (size_t i = 0; ok && i < got; i++) {
        out.packets.emplace_back(bits.begin() + long(pk[i].offset), bits.begin() + long(pk[i].offset + pk[i].size));
        out.bytes += pk[i].size;
    }
    pyrowave_encoder_destroy(enc);
    return ok && got > 0;
}

void bench(Device &device, int w, int h, bool c420, bool fragment, bool paced, const Encoded &e, unsigned frames) {
    const char *what = fragment ? (paced ? "fragment, 90 Hz" : "fragment") : (paced ? "compute, 90 Hz" : "compute");
    Decoder dec;
    if (!dec.init(&device, w, h, c420 ? ChromaSubsampling::Chroma420 : ChromaSubsampling::Chroma444, fragment)) {
        std::printf("  %s path: decoder init failed\n", what);
        return;
    }
    ImageHandle planes[3];
    ViewBuffers views = {};
    for (int i = 0; i < 3; i++) {
        auto info = ImageCreateInfo::immutable_2d_image(uint32_t(i && c420 ? w / 2 : w),
                                                        uint32_t(i && c420 ? h / 2 : h), VK_FORMAT_R8_UNORM);
        info.usage = VK_IMAGE_USAGE_SAMPLED_BIT | (fragment ? VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT
                                                            : VK_IMAGE_USAGE_STORAGE_BIT);
        info.initial_layout = VK_IMAGE_LAYOUT_UNDEFINED;
        planes[i] = device.create_image(info);
        views.planes[i] = &planes[i]->get_view();
    }
    device.timestamp_log_reset();
    using clk = std::chrono::steady_clock;
    auto us = [](clk::time_point a, clk::time_point b) {
        return std::chrono::duration<double, std::micro>(b - a).count();
    };
    double parse_us = 0, record_us = 0, submit_us = 0;
    for (unsigned f = 0; f < frames; f++) {
        auto t0 = clk::now();
        dec.clear();
        for (auto &p : e.packets) dec.push_packet(p.data(), p.size());
        if (!dec.decode_is_ready(false)) {
            std::printf("  %s path: incomplete frame\n", what);
            return;
        }
        auto t1 = clk::now();
        auto cmd = device.request_command_buffer();
        cmd->begin_barrier_batch();
        for (auto &img : planes) {
            if (fragment)
                cmd->image_barrier(*img, VK_IMAGE_LAYOUT_UNDEFINED, VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL,
                                   VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT, 0,
                                   VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT,
                                   VK_ACCESS_2_COLOR_ATTACHMENT_WRITE_BIT);
            else
                cmd->image_barrier(*img, VK_IMAGE_LAYOUT_UNDEFINED, VK_IMAGE_LAYOUT_GENERAL,
                                   VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT, 0, VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,
                                   VK_ACCESS_2_SHADER_STORAGE_WRITE_BIT);
        }
        cmd->end_barrier_batch();
        auto start = cmd->write_timestamp(VK_PIPELINE_STAGE_ALL_COMMANDS_BIT);
        dec.decode(*cmd, views);
        auto end = cmd->write_timestamp(VK_PIPELINE_STAGE_ALL_COMMANDS_BIT);
        device.register_time_interval("GPU", std::move(start), std::move(end), "Overall decode");
        auto t2 = clk::now();
        device.submit(cmd);
        auto t3 = clk::now();
        parse_us += us(t0, t1);
        record_us += us(t1, t2);
        submit_us += us(t2, t3);
        device.next_frame_context();
        if (paced) {
            // One decode per 90 Hz frame, as while streaming: the GPU idles
            // between frames, and its clock governor may run it slower.
            device.wait_idle();
            std::this_thread::sleep_until(t0 + std::chrono::microseconds(11111));
        }
    }
    device.wait_idle();
    for (int i = 0; i < 4; i++) device.next_frame_context();
    std::printf("  %s path: CPU per decode: parse %.0f us, record %.0f us, submit %.0f us\n", what,
                parse_us / frames, record_us / frames, submit_us / frames);
    device.timestamp_log([](const std::string &tag, const TimestampIntervalReport &r) {
        std::printf("    GPU %-16s %8.0f us\n", tag.c_str(), r.time_per_frame_context * 1e6);
    });
}

// Like the app's frame threads (session.cpp): display priority, fastest cores.
void boost() {
    setpriority(PRIO_PROCESS, 0, -8);
    long top = 0;
    std::vector<long> cap;
    for (int c = 0; c < CPU_SETSIZE; c++) {
        char path[96];
        std::snprintf(path, sizeof(path), "/sys/devices/system/cpu/cpu%d/cpu_capacity", c);
        FILE *f = std::fopen(path, "re");
        if (!f) break;
        long v = 0;
        if (std::fscanf(f, "%ld", &v) != 1) v = 0;
        std::fclose(f);
        cap.push_back(v);
        top = std::max(top, v);
    }
    cpu_set_t set;
    CPU_ZERO(&set);
    int n = 0;
    for (size_t c = 0; c < cap.size(); c++)
        if (top > 0 && cap[c] * 5 >= top * 4) {
            CPU_SET(int(c), &set);
            n++;
        }
    if (n && size_t(n) < cap.size() && sched_setaffinity(0, sizeof(set), &set) == 0)
        std::printf("on the %d fastest of %zu cores\n", n, cap.size());
}

}  // namespace

int main(int argc, char **argv) {
    boost();
    const unsigned frames = argc > 1 ? unsigned(std::atoi(argv[1])) : 300;
    const size_t bytes = argc > 2 ? size_t(std::atol(argv[2])) : 230000;
    Util::register_thread_index(0);
    pyrowave_device dev;
    if (pyrowave_create_default_device(&dev) != PYROWAVE_SUCCESS) {
        std::fprintf(stderr, "no Vulkan device\n");
        return 1;
    }
    Device &device = dev->device;
    // Granite's own log (timestamps for each stage are reported through it).
    Util::set_thread_logging_interface(nullptr);
    std::printf("%s (driver %u), %u decodes each, %zu bytes per frame\n", device.get_gpu_properties().deviceName,
                unsigned(device.get_device_features().driver_id), frames, bytes);
    const struct {
        int w, h;
    } sizes[] = {{2200, 1440}, {1024, 896}, {512, 512}};
    for (auto s : sizes)
        for (bool c420 : {true, false}) {
            Encoded e;
            if (!encode(dev, s.w, s.h, c420, bytes * size_t(s.w) * s.h / (2200 * 1440), e)) {
                std::printf("%dx%d %s: encode failed\n", s.w, s.h, c420 ? "4:2:0" : "4:4:4");
                continue;
            }
            std::printf("%dx%d %s, %zu bytes in %zu packets\n", s.w, s.h, c420 ? "4:2:0" : "4:4:4", e.bytes,
                        e.packets.size());
            for (bool fragment : {true, false})
                for (bool paced : {false, true}) bench(device, s.w, s.h, c420, fragment, paced, e, frames);
        }
    pyrowave_device_destroy(dev);
    return 0;
}
