# Inkwire Android app

Turns an Android tablet (first target: Wacom MovinkPad 11) into a display, pen
and touch surface for the Linux desktop host. See `../docs/PROTOCOL.md` for the
wire protocol.

## Layout

| Path | What |
|---|---|
| `native/` | Platform-neutral C++17 client core: protocol engine (`session.cpp`), lossless tile decode (`tile_codec.cpp`), Vulkan compositor and swapchain (`compositor.cpp`, `targets.cpp`), PyroWave GPU decode (`pyrowave_stage_impl.cpp`). Built into the app and on Linux for tests. |
| `app/src/main/cpp/` | JNI bridge (Android surface, session thread). |
| `app/src/main/java/.../` | Kotlin: `MainActivity` (surface, panel-rate reporting, settings overlay), `InputCapture` (pen/touch/keys to PEN/TOUCH/KEY), `RawTouch`/`RawTouchService` (optional touchscreen and pen node reading through Shizuku), `CalibrationView`/`Calibration` (touch and pen calibration), `Connections` (AOA, adb, Wi-Fi + mDNS), `HostDiscovery` (finds hosts on the network), `DeviceProbe` (capabilities for HELLO_DEVICE). |
| `third_party/` | Submodules built from source: PyroWave, Granite (volk, Vulkan backend for PyroWave), LZ4, zstd. No prebuilt binaries. |

## How a frame gets to the screen

1. The session thread reads a `FRAME_BEGIN` and its updates from the link (AOA, adb or Wi-Fi fd).
2. `TILE`s are decompressed (LZ4/zstd) straight into a mapped staging buffer as RGBX
   (`GDIFF` tiles, planes G, R−G, B−G, are turned back into RGB on the way).
   `PYROWAVE` rects are decoded on the GPU by PyroWave into Y/Cb/Cr planes, then a compute
   pass writes RGB into the canvas. `HALF_TILE` blocks are decompressed into staging at half
   resolution and upscaled 2x into the canvas by a compute shader (`upscale_half.comp`, integer
   Lanczos-3, bit-exact with the host's reference).
3. At `FRAME_END` one command buffer copies the tiles into the persistent canvas and blits the
   canvas into the swapchain image (1:1 is a bit-exact copy), and the frame is presented right away
   (MAILBOX when available). Then `FRAME_ACK` goes back with receive, decode and present times.

Refinement tiles arriving on the optional Wi-Fi aux link are decoded on their own thread and
applied only if the 64 px cells they cover have not changed since (§8). Input goes over both
links with one sequence number, and if USB drops the host promotes the Wi-Fi link to primary
(`AUX_PROMOTE`) without a new handshake. While a session runs on a tablet that allows Wi-Fi, the
app holds a low-latency Wi-Fi lock so the radio stays out of power save.

## Build

```sh
git submodule update --init --recursive android/third_party/{pyrowave,lz4,zstd}
git -C android/third_party/granite submodule update --init third_party/volk third_party/khronos/vulkan-headers
cd android && ./gradlew assembleDebug
```

To judge speed on a tablet, build `./gradlew assembleFast` instead (CI uploads it as
`inkwire-fast-apk`). It is optimised like a release and not debuggable, so ART compiles the
Kotlin fully. It's signed with the same public debug key, so it installs over a debug build.
Debug builds also compile the native code optimised (`RelWithDebInfo`).

Native tests on Linux (software Vulkan via lavapipe):

```sh
cmake -S android/native -B build -G Ninja -DINKWIRE_BUILD_TESTS=ON -DINKWIRE_WITH_PYROWAVE=ON
cmake --build build && VK_ICD_FILENAMES=/usr/share/vulkan/icd.d/lvp_icd.x86_64.json ./build/inkwire_tests
```

The PyroWave encode/decode round trip needs a real GPU (`INKWIRE_TEST_PYROWAVE=1`); PyroWave's
own tests also crash on lavapipe.

## Running against the host

- USB, development: `adb forward tcp:47820 tcp:47820`, open the app, start the host.
- USB, accessory mode: plug in; the host switches the tablet into AOA and Android offers to open Inkwire.
- Wi-Fi only: start the host (e.g. from the tray at login) and open the app. It lists the
  computers running Inkwire on the network and picks the last one used, or the only one
  (tap another to switch). "Allow Wi-Fi connections" turns on by itself the first time a
  computer is found, unless you've set it. The app advertises `_inkwire._tcp` with the
  picked host's id, and that host connects.

## Raw touch (optional, Shizuku)

Some tablets (the MovinkPad) stop delivering touch to apps while the pen hovers, although
the kernel still reports it (`adb shell getevent -lt`). The setting "Read touch straight from
the touchscreen" reads the touchscreen's `/dev/input/event*` node instead, through a
[Shizuku](https://shizuku.rikka.app/) user service running as the shell user
(`RawTouchService`, found with `getevent -p`). Inkwire is then the only palm rejection: the
size/shape check is always on, stricter while the pen is near. Needs Shizuku installed and
started (wireless debugging or adb), and its permission for Inkwire.

Raw touch also rejects resting knuckles (`KnuckleParams` in `PalmClassifier.kt`, tuned
from finger and knuckle captures on the MovinkPad). New touches are held back 40 ms while
they're checked. A resting knuckle shows up as a chain of short contacts that the panel
keeps losing and picking up a few millimetres on, so a contact is dropped when it lands
within 60 ms and 12 mm of one that just lifted, or lifts within 40 ms itself. On the
MovinkPad's panel a fingertip's size reads 4..7 in its first 40 ms and a knuckle's 1..3 or
8 and up (that band is set per panel by name; other panels skip it). And a contact that
landed less than 500 ms before the pen touched is the drawing hand: it is cancelled and stays
rejected until it lifts. On the two captures this kept 82 of 84 finger contacts and rejected
143 of 163 knuckle contacts before counting the pen rule, which catches most of the rest.
Thresholds are tuned in the settings as `key=value` pairs (the line under the field shows
those in use). "Log every contact…" writes one line per contact (size, movement, verdict) to
`Android/data/<package>/files/touchlog/` for tuning:
`adb pull /sdcard/Android/data/<package>/files/touchlog/`.

To tune against the tablet's own (Wacom) palm rejection, turn on "Record touch sessions…"
with raw touch off and draw as usual, then turn it off. Inkwire reads the raw touchscreen
alongside and writes both streams to `files/touchlog/session-*.txt`. `android/tools/touchsession.py`
labels each raw contact by what the tablet did with it (delivered as a finger, flagged as a
palm, or dropped) and scores the knuckle rules against those labels (`--params` to try
other thresholds, `--csv` for a per-contact table).

Shizuku 13.6.0 can't start user services on some MediaTek tablets, the MovinkPad included
(the helper crashes in `LoadedApk.makeApplicationInner`; Shizuku issue #1198; 13.5.4 works).
If the helper hasn't connected after 5 s, Inkwire runs `RawTouchService` in its own process
and reads the nodes through Shizuku shell processes (`cat /dev/input/eventN`). Raw touch and
the calibration pen stream still work; grabbing a Bluetooth/USB keyboard and mouse doesn't,
and the settings status line says so.

## Touch and pen calibration

Settings > "Calibrate touch and pen…" (`CalibrationView`, maths in `Calibration`). Touch each
target (99 per pass in the full run: two rows inside the outer 10 mm, then a 35 mm grid) and
hold still; no cursor is drawn, so you can't steer towards the reported point. For the pen, the
tilt test follows: at five spots, keep the nib planted and lean the pen all the way round. The
position shift against `sin(tilt)` is fitted as a 2 x 2 matrix and removed before the rest.

With Shizuku, the raw touchscreen and pen nodes are recorded for the same contacts, so the
report compares the kernel's positions with Android's: an affine fit (scale, rotation, offset),
then a cross-validated smooth map of what's left. A non-linear remainder means something
between the kernel and apps corrects positions; corrections inside the digitizer firmware are
in both streams and can't be seen.

The report gives errors per region and by distance from the edge, per axis against ±0.5 mm
(Wacom's centre figure for its pen displays; none is published for the MovinkPad 11) and ±1-2 mm
in the edge band (a rule of thumb). It fits a thin-plate spline from reported to true position
(smoothing picked by leaving targets out) and samples it on a grid; "Use these corrections"
saves it and Inkwire then corrects pen (including tilt) and touch before sending. Reports,
samples (CSV) and `dumpsys input` go to `Android/data/io.github.blaiserideout.inkwire/files/calibration/`.

## Status / to verify on the device

- Pen side switch mapping on the MovinkPad (logged as `pen buttonState=...` in logcat).
- Whether the Mali-G57 driver exposes Vulkan 1.3 subgroup size control (PyroWave). If not, the
  app reports lossless-only and the host adapts.
- AOA throughput on USB 2.0.
