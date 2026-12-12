# Inkwire design

Goal: an Android pen tablet (first target: Wacom MovinkPad 11) works as a
Linux Wayland display, pen tablet and touchscreen with the lowest possible
latency, exact colour, and no video-codec smearing.

## Constraints that shape everything

| | MovinkPad 11 | Galaxy Tab S11 Ultra (example future tablet) |
|---|---|---|
| Panel | 2200×1440 @ 90 Hz, 8-bit sRGB | 2960×1848 @ 120 Hz |
| Raw RGB bandwidth | 6.8 Gbit/s | 15.8 Gbit/s |
| USB-C | **USB 2.0** (~300 Mbit/s real) | USB 3.2 Gen 1 (~3 Gbit/s real) |
| Wi-Fi | Wi-Fi 5 (~150–300 Mbit/s real) | Wi-Fi 7 |
| GPU | Mali-G57 MC2 (Vulkan) | Adreno |

Raw frames are 20–50× too big for any link these tablets have, and Android
tablets can't take a video input (no DisplayPort sink), so the desktop's
USB-C capabilities (the Z690's 20 Gbit/s port, DP alt mode) don't help: the
tablet's port is the bottleneck. So we compress, but differently from h264:

1. **Send only what changed.** The compositor reports damage; the host diffs
   64×64 tiles against what it last captured and drops false damage. A pen
   stroke in a paint app changes a few tiles per frame.
2. **Lossless first.** Changed tiles go out as LZ4-compressed RGB888 (exact
   colour, ~1–3 ms for a full screen on the CPU). Desktop content
   compresses 3–10×.
3. **PyroWave when it doesn't fit.** When a frame's lossless size exceeds the
   per-frame budget (link throughput ÷ refresh), the changed area's bounding
   box (snapped to multiples of 128 px) is encoded with
   [PyroWave](https://github.com/Themaister/pyrowave) at exactly that budget.
   PyroWave is an intra-only wavelet codec in Vulkan compute (~0.1–0.2 ms
   encode, MIT): no inter-frame prediction, so no smearing or keyframe
   pumping, and 4:4:4 chroma keeps coloured edges clean.
4. **Refinement.** Areas sent lossy are re-sent losslessly once they have
   been still for 2 frames, using spare budget, so the screen always
   converges to bit-exact. With USB + Wi-Fi, refinement goes over the
   Wi-Fi link first (§8 of the protocol) so it never delays fresh frames.

## Two links at once

With USB and Wi-Fi both up, each does what it is best at (protocol §8):
USB carries fresh frames, which must arrive whole and on time; Wi-Fi carries
refinement, which may arrive late at no cost. Input goes over both and is
injected once, from whichever link delivers it first, so a stalled or pulled
cable doesn't drop a stroke. If USB goes away, Wi-Fi is promoted to primary
on the spot, keeping the session and the picture, and USB is taken back
when it returns. Splitting fresh frames across both links is deliberately
left out until Wi-Fi jitter on the real tablet has been measured.

## Latency

- Capture is paced by the compositor: the host asks for the next frame and
  blocks until the virtual output is repainted (no polling, no timers).
- At most 2 frames are unacknowledged. When the link is the bottleneck the
  host stops capturing; the compositor accumulates damage, and the next
  frame carries all of it. Frame rate drops instead of latency growing.
- Input goes the other way on the same link, ~200 bytes per pen sample,
  and is injected immediately on a dedicated thread.
- Measured in the cloud with software rendering (no GPU), 1280×800 text
  scrolling at ~78 fps: capture → decoded on the client in ~3 ms over
  loopback. On USB 2.0 the dominant cost is wire time: a 30 KB pen-stroke
  update is ~1 ms; a full-screen 390 KB PyroWave frame is ~11 ms.

## Host (Linux, Rust) — `host/`

| Module | Job | Built on |
|---|---|---|
| `compositor.rs` | Create a headless output sized to the tablet, map input devices to it, remove it on exit/SIGTERM | Hyprland request socket; `swayipc` for Sway |
| `capture.rs` | Capture that output into shared memory with damage | `wayland-client`; `ext-image-copy-capture-v1`, falling back to `wlr-screencopy-v1` |
| `encoder.rs` | Tile diff, LZ4 tiles, PyroWave rects, refinement | `lz4_flex`, `rayon` |
| `pyrowave.rs` | Runtime-loaded binding to `libpyrowave-shared` (CPU-buffer encode) | PyroWave C API |
| `input.rs` | Virtual pen (pressure, tilt, hover distance, eraser, 3 barrel buttons), multitouch, absolute pointer, gesture keys, and the tablet's Bluetooth/USB keyboard and relative mouse as their own devices | `evdev` (uinput) |
| `gestures.rs` | 2-finger tap undo, 3-finger tap redo, pinch zoom (Ctrl+wheel), 1-finger drag pan (middle-drag or Space+drag), tap click; palm cancel and pen proximity suppress touch | — |
| `session.rs` | Handshake, throughput probe, flow control, clock sync, reader thread | — |
| `aoa.rs` | USB accessory (AOA) link: switch, bulk stream | `nusb` (pure Rust) |
| `transport.rs` | adb / TCP links | adb server socket protocol (`host:transport-usb`, `tcp:P`); `adb start-server` only if the server isn't running |
| `bin/inkwire-sim.rs` | Fake tablet for testing without Android | `png` |

Pen buttons are passed through as real press/release events (`BTN_STYLUS`,
`BTN_STYLUS2`, `BTN_STYLUS3`), so "hold button to erase" bindings in Clip
Studio Paint or Krita work. Palm-rejected touches arrive cancelled and are
injected as a plain lift: `MT_TOOL_PALM` (a libinput touch cancel) left the
touch down in Hyprland, so later one-finger touches became multi-finger ones.

## Android app — `android/`

Owned by the Android thread: Kotlin app layer, C++17 native client core
(PyroWave decoder shares the app's VkDevice; fragment-shader decode path on
Mali), AOA/adb/Wi-Fi transports. See `android/README.md`.

## Next steps

1. Zero-copy capture: dmabuf from the compositor imported straight into
   PyroWave's Vulkan encoder (`pyrowave_encoder_encode_gpu_scaled`), instead
   of shm + CPU colour conversion.
2. Measure Wi-Fi jitter on the MovinkPad; decide on striping fresh frames
   across USB and Wi-Fi.
3. Small GTK4 settings window (gestures, pan mode, refresh, link choice).
4. Measure real glass-to-glass latency on the MovinkPad and tune budgets.
