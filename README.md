# Inkwire

Use an Android pen tablet (first target: Wacom MovinkPad 11) as a low-latency
display, touchscreen and pen tablet for a Linux Wayland desktop, over USB-C
and/or Wi-Fi.

Instead of h264, Inkwire sends only the parts of the screen that changed:
lossless (LZ4) where the link has room; for a big change that doesn't fit
(a dialog opening), lossless at half resolution with a sharp Lanczos upscale
on the tablet; and the
[PyroWave](https://github.com/Themaister/pyrowave) intra-only wavelet codec
for large ongoing motion. Lossy areas are sharpened back to lossless once
they settle. Pen (pressure,
tilt, hover, eraser, buttons) and multitouch come back as virtual uinput
devices mapped to the tablet's output.

## Layout

| Path | What |
|---|---|
| `docs/PROTOCOL.md` | Wire protocol (normative) |
| `protocol/inkwire_proto.h` | C header for the protocol, shared by both sides |
| `host/` | Linux desktop host (Rust): Wayland capture, encoder, input injection |
| `android/` | Android app (Gradle project; `android/native/` holds the C++ client core) |

Status: early development.
