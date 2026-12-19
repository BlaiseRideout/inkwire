# Inkwire wire protocol

Version **0.1** (draft, unstable until 1.0). Owner: desktop host. The Android
app and the desktop host must both implement exactly what is written here; if
code and this document disagree, fix one of them in the same change.

The C header [`protocol/inkwire_proto.h`](../protocol/inkwire_proto.h) mirrors
the constants and fixed-size structs below. The Rust host uses
`host/src/proto.rs`.

## 1. Roles and transport

- **Host**: the Linux desktop. Captures a virtual output, encodes it, injects input.
- **Device**: the Android tablet. Decodes and shows frames, sends touch/pen/key input.

The protocol runs over **one reliable, ordered, full-duplex byte stream**.
Bindings, in order of preference:

| Binding | How the stream is made | Notes |
|---|---|---|
| `aoa` | Host puts the device into Android Open Accessory mode (manufacturer `Inkwire`, model `InkwireDesktop`, version `0.1`). The stream is the accessory's bulk IN/OUT endpoint pair. | No adb, no TCP overhead. Fastest on USB 2.0. |
| `adb` | Device app listens on TCP `127.0.0.1:47820`. Host asks the adb server (`127.0.0.1:5037`) for `host:transport-usb` then `tcp:47820`, and the socket becomes the stream (same as `adb forward`, without a local port). | Default during development. |
| `tcp` | Device listens on TCP `0.0.0.0:47820` when the user enables Wi-Fi connections, and advertises mDNS/DNS-SD service `_inkwire._tcp` (TXT `v=0.1`, `name=<device name>`, `host=<host id>`, §1.2). Host connects to it. | Wi-Fi-only mode: the full protocol (video + input) runs over it when USB is absent. |

**Link selection.** The host prefers USB (`aoa`, then `adb`) as the primary
stream. If no USB device is present it uses `tcp` as the primary (Wi-Fi
only). When the primary is USB and the device is also reachable over Wi-Fi,
the host opens the Wi-Fi link as an auxiliary stream (§8): it carries
refinement and a copy of the input, and takes over as the primary, without a
new handshake, if USB drops. Without an aux stream, a primary that drops is
replaced by reconnecting over the other link (full handshake, `FULL` frame;
§1.1).

Exactly one session per stream. Either side closing the stream ends the
session; the device returns to its "waiting for host" screen.

### 1.1 Liveness, link loss and ending a session

- **Heartbeat.** The host sends `PING` every 1 s on the primary stream, even
  when no frames are flowing; the device answers each with `PONG`. If the
  host sees no message at all from the device for **3 s**, or the device sees
  no message at all from the host for **3 s**, that side treats the link as
  lost and closes the stream. (USB unplug usually shows up sooner as a read
  error or AOA detach; Wi-Fi loss usually only shows up as silence.)
- **Link lost (not ended).** A stream that closes without a `BYE` is a lost
  link, not the end of the session. The host keeps its virtual monitor and
  input devices for a **grace period (30 s)** and reconnects over any
  available link (USB first, then Wi-Fi); the device keeps showing its last
  frame dimmed with a "reconnecting" overlay and accepts a new connection.
  A reconnect is a new handshake followed by a `FULL` frame. After the grace
  period the host removes the monitor and devices and the device goes back
  to "waiting for host".
- **Link switching (degrade and upgrade).** When the host reconnects within
  the grace period, `HELLO_HOST.session_id` equals the previous one. The
  device then keeps its framebuffer on screen (no "waiting" screen) until the
  new stream's `FULL` frame arrives. This is how the host moves a live
  session to another link:
  - *Degrade:* USB unplugged → host reconnects over Wi-Fi using the
    addresses from `HELLO_DEVICE.wifi_addrs`.
  - *Upgrade:* while the primary is Wi-Fi, the host checks for the tablet on
    USB every 2 s. When it appears, the host opens a new primary over USB
    (the device must accept a second connection while one is active), and
    once the USB handshake completes, sends `BYE` reason 5 on the old Wi-Fi
    stream and closes it, or keeps it as the aux link via `AUX_OFFER`.
    A device that receives a `HELLO_HOST` with the current `session_id` on a
    new stream switches to that stream and drops the old one when it
    receives `BYE` 5 (or after 3 s).
  The new link's throughput is measured at its handshake, so quality ramps
  up (or down) to match it.
- **Aux link lost.** If only the Wi-Fi aux stream drops, nothing else
  changes; refinement continues over the primary, and the host offers a new
  aux stream later.
- **Primary lost with an aux link up.** The host promotes the aux stream to
  primary with `AUX_PROMOTE` (§8.2) instead of reconnecting: same session,
  no handshake, no throughput probe, no `FULL` frame.
- **Ending a session on purpose** is always a `BYE` with reason 1, after
  which both sides tear down immediately (no grace period, no reconnect until
  the user starts a new session). Both UIs must make this hard to trigger by
  accident (confirmation step or press-and-hold), since it removes the
  monitor and moves its windows.
- **Sleep.** The device sends `DEVICE_EVENT` 1 when its screen turns off or
  the app leaves the foreground, and 2 when it is back; in between the host
  sends no frames (pings continue while the device is awake enough to answer;
  if it stops answering, the link-lost rules apply, with a **10 min** grace
  period instead of 30 s because the device said it was going to sleep).
  Sleep is **not** a `BYE`: a `BYE` removes the monitor and moves the
  user's windows, which must not happen every time the tablet dozes. When the desktop is
  about to suspend, the host sends `BYE` reason 4 and closes; when it resumes
  it reconnects as after a lost link if the device is still waiting.

On TCP bindings both sides set `TCP_NODELAY`.

### 1.2 Discovery on Wi-Fi

Nobody types addresses. Both sides use mDNS/DNS-SD on the local network:

- The **host** advertises `_inkwire-host._tcp` (port 47820, unused) with TXT
  `v=0.1`, `id=<host id>` (16 hex digits, random, kept across restarts) and
  `name=<host name>`.
- The **device** browses `_inkwire-host._tcp` and picks one host: the one the
  user chose or used last, otherwise the only one it sees. It never switches
  to another host on its own. It puts the pick in its own `_inkwire._tcp`
  TXT as `host=<id>` (empty while it has none) and re-advertises when it
  changes.
- The host browses `_inkwire._tcp` and connects only to devices whose `host`
  equals its own id, so several computers on one network don't take each
  other's tablet. The device's `HELLO_DEVICE.wifi_addrs` and a manually given
  address remain fallbacks.

## 2. Encoding rules

- All integers are **little-endian**. `f32` is IEEE-754 binary32, little-endian.
- No implicit padding: structs are packed exactly as listed, offsets given.
- **Forward compatibility**: a reader must ignore bytes after the fields it
  knows (payloads may grow in minor versions), and must skip messages whose
  `type` it does not know, using `length`.
- Strings are `u16 byte_len` + UTF-8 bytes, no terminator.
- Timestamps are **microseconds** on the sender's `CLOCK_MONOTONIC`
  (Android: `SystemClock.uptimeNanos()/1000` is *not* monotonic across deep
  sleep; use `System.nanoTime()/1000` or `MotionEvent.getEventTimeNanos()/1000`,
  both `CLOCK_MONOTONIC`). Clocks are aligned with PING/PONG (§6).

## 3. Message framing

Every message is an 8-byte header followed by `length` payload bytes.

| Off | Type | Field |
|---|---|---|
| 0 | u16 | `type` |
| 2 | u16 | `flags` (per-type; 0 if unused) |
| 4 | u32 | `length` — payload bytes, max 32 MiB |

### Message types

| Type | Name | Direction |
|---|---|---|
| 0x0001 | `HELLO_DEVICE` | D→H |
| 0x0002 | `HELLO_HOST` | H→D |
| 0x0003 | `CONFIGURE` | H→D |
| 0x0004 | `CONFIGURE_ACK` | D→H |
| 0x0005 | `PING` | H→D |
| 0x0006 | `PONG` | D→H |
| 0x0007 | `BYE` | both |
| 0x0008 | `STATS` | D→H |
| 0x0009 | `SET_REFRESH` | H→D |
| 0x000A | `PREFERENCES` | both |
| 0x000B | `DISPLAY_MODES` | D→H |
| 0x000C | `HOST_STATS` | H→D |
| 0x0010 | `FRAME_BEGIN` | H→D |
| 0x0011 | `TILE` | H→D |
| 0x0012 | `PYROWAVE` | H→D |
| 0x0013 | `FRAME_END` | H→D |
| 0x0014 | `FRAME_ACK` | D→H |
| 0x0015 | `FILL` | H→D |
| 0x0016 | `COPY` | H→D |
| 0x0017 | `HALF_TILE` | H→D |
| 0x0020 | `TOUCH` | D→H |
| 0x0021 | `PEN` | D→H |
| 0x0022 | `KEY` | D→H |
| 0x0023 | `DEVICE_EVENT` | D→H |
| 0x0024 | `MOUSE` | D→H |
| 0x0030 | `AUX_OFFER` | H→D (primary) |
| 0x0031 | `AUX_HELLO` | D→H (aux) |
| 0x0032 | `REFINE` | H→D (aux) |
| 0x0033 | `AUX_PROMOTE` | H→D (aux) |
| 0x0034 | `STRIPE` | H→D (aux) |
| 0x0035 | `STRIPE_LATE` | D→H |

## 4. Handshake

```
Device                         Host
  |  <---- stream opens ---->   |
  |-- HELLO_DEVICE ------------>|
  |<----------- HELLO_HOST -----|
  |<------------ CONFIGURE -----|
  |-- CONFIGURE_ACK ----------->|
  |<-- PING / frames ...        |
```

The device sends `HELLO_DEVICE` as soon as the stream opens, and nothing
else (no input, stats or preferences) until it has accepted `CONFIGURE`. The host
replies with `HELLO_HOST`, then `CONFIGURE`. Major-version mismatch: the
side that notices sends `BYE` (reason 2) and closes.

USB accessory mode has no hang-up: a host that quit or restarted looks to the
device like a quiet stream, and the device may still be sending on the old
session when a new host opens the accessory. A host that reads anything other
than `HELLO_DEVICE` first sends `BYE` reason 5 (replaced) once and skips messages
until `HELLO_DEVICE` arrives; the device ends that stream quietly, opens the
accessory again and starts over with `HELLO_DEVICE`. After any accessory session
ends, the device opens the accessory again right away and waits (without an idle
timeout until `HELLO_HOST`) with its `HELLO_DEVICE` queued, so the host can start
the next session whenever it likes.

Header flag bit 0 on `HELLO_DEVICE` (`USER_OPENED`): the user just opened the
app (started it, or brought it to the front while no session ran), as opposed
to the automatic reopen after a session. A host with no session running (ended
on purpose) may keep the accessory open, read `HELLO_DEVICE`s, and on this
flag ask the desktop user whether to start a session; if yes it continues on
that stream with `HELLO_HOST`. A `HELLO_DEVICE` without the flag is kept for
when the user starts a session, since the device doesn't repeat it.

### 4.1 `HELLO_DEVICE` (D→H)

| Off | Type | Field |
|---|---|---|
| 0 | u8[4] | magic `"INKW"` |
| 4 | u16 | `proto_major` = 0 |
| 6 | u16 | `proto_minor` = 1 |
| 8 | u32 | `panel_width` — physical pixels, in the orientation the app will display (landscape for the MovinkPad 11) |
| 12 | u32 | `panel_height` |
| 16 | u32 | `physical_width_um` — active area width in micrometres (0 = unknown) |
| 20 | u32 | `physical_height_um` |
| 24 | u32 | `codecs` — bitmask, §4.4 |
| 28 | u32 | `input_caps` — bitmask, §4.5 |
| 32 | u16 | `max_touch_points` |
| 34 | u16 | `pen_max_tilt_deg` (0 = no tilt) |
| 36 | u32 | `max_rx_kbps` — device's estimate of what it can receive (0 = unknown) |
| 40 | u8 | `num_refresh` (N ≤ 16) |
| 41 | u8[3] | reserved, 0 |
| 44 | u32[N] | refresh rates supported by the panel at its resolution, **millihertz** (e.g. 90000). **`[0]` is the native target**: the highest rate the tablet's display setting currently allows (a MovinkPad set to 60 Hz sends `[60000, 90000]`). The host streams at `[0]` unless the user caps it lower. |
| 44+4N | string | device name, e.g. `"Wacom MovinkPad 11"` |
| … | string | app version |
| … | string | `wifi_addrs` — comma-separated `ip:port` the device listens on over Wi-Fi, empty if Wi-Fi connections are off (lets the host fall back to Wi-Fi after USB is unplugged) |

### 4.2 `HELLO_HOST` (H→D)

| Off | Type | Field |
|---|---|---|
| 0 | u8[4] | magic `"INKW"` |
| 4 | u16 | `proto_major` |
| 6 | u16 | `proto_minor` |
| 8 | string | host name |
| … | string | host version |
| … | u8[16] | `session_id` — random per desktop session; the same value on every reconnect or link switch of that session |

### 4.3 `CONFIGURE` (H→D)

May be sent again at any time (e.g. the user changes refresh rate). The device
must finish/discard the current frame, apply it, reply `CONFIGURE_ACK`, and
treat its framebuffer as undefined until the next frame with
`FRAME_BEGIN.flags & FULL`.

| Off | Type | Field |
|---|---|---|
| 0 | u32 | `config_id` — increments every CONFIGURE |
| 4 | u32 | `width` — stream width in pixels |
| 8 | u32 | `height` |
| 12 | u32 | `refresh_mhz` — target refresh, millihertz |
| 16 | u32 | `codecs` — subset of the device's mask the host may use |
| 20 | u16 | `tile_size` — damage grid, pixels (64) |
| 22 | u8 | `color` — 0 = sRGB full range, 8-bit |
| 23 | u8 | `scale_mode` — 0 = stream equals panel, 1 = scale to fit (letterbox) |
| 24 | u32 | `link_budget_kbps` — what the host plans to send at most |

If `width`×`height` differ from the panel, the device scales (mode 1) with
linear filtering and keeps aspect ratio.

`CONFIGURE_ACK` (D→H): `u32 config_id`, `u32 status` (0 = OK, 1 = unsupported
size, 2 = unsupported codec, 3 = other).

### 4.4 Codec bits

| Bit | Name | Meaning |
|---|---|---|
| 0 | `TILE_RAW` | `TILE` with encoding 0 (uncompressed) |
| 1 | `TILE_LZ4` | `TILE` with encoding 1 (LZ4 block format) |
| 2 | `TILE_ZSTD` | `TILE` with encoding 2 (zstd frame) |
| 3 | `PYROWAVE_420` | `PYROWAVE` with 4:2:0 chroma |
| 4 | `PYROWAVE_444` | `PYROWAVE` with 4:4:4 chroma |
| 5 | `TILE_HALF` | `HALF_TILE` (§5.10), with any tile encoding the device supports |
| 6 | `TILE_GDIFF` | `TILE` and `HALF_TILE` with format 1 (`GDIFF`, §5.3) |

`TILE_RAW` and `TILE_LZ4` are mandatory for devices.

### 4.5 Input capability bits

| Bit | Name |
|---|---|
| 0 | `TOUCH` |
| 1 | `PEN` |
| 2 | `PEN_PRESSURE` |
| 3 | `PEN_TILT` |
| 4 | `PEN_HOVER` |
| 5 | `PEN_ERASER` — distinct eraser tool (Android `TOOL_TYPE_ERASER`) |
| 6 | `PEN_BUTTONS` — barrel button(s) |
| 7 | `KEYBOARD` — external keyboard (`KEY`); devices may set it with none connected yet |
| 8 | `MOUSE` — external mouse or touchpad (`MOUSE`); likewise |

### 4.6 `SET_REFRESH` (H→D)

`u32 refresh_mhz`: the rate the host now streams at, one of the rates from
`HELLO_DEVICE` / `DISPLAY_MODES`. **Informational only.** Unlike `CONFIGURE`
it keeps the framebuffer valid, and the device never changes its panel mode
in response: the tablet's display setting is the user's, and the host adapts
to it, not the other way round. The device may log it or show it in its
stats. The host does not wait for any reply; it simply sends frames at the
new rate (e.g. 60 Hz into a 90 Hz panel under prefer quality), and the
device presents each frame on the next vsync.

The host's rate follows the tablet: `HELLO_DEVICE.refresh[0]`, then each
`DISPLAY_MODES`, then any change in `STATS.refresh_mhz` (the panel's actual
rate), capped by the host's `--refresh` limit and lowered by prefer quality
(§4.7).

### 4.7 `PREFERENCES` (both)

| Off | Type | Field |
|---|---|---|
| 0 | u8 | `preset` — 0 = prefer responsiveness, 1 = prefer quality |
| 1 | u8 | `flags` (host to device; the device sends 0 and the host ignores it) |
| 2 | u8[2] | reserved, 0 |

`flags` bit 0, `PANEL_FOLLOWS`: the panel may follow `SET_REFRESH` to a
lower rate while the host streams below native, but only if the device can
switch its display mode without blanking (Android:
`Display.Mode.getAlternativeRefreshRates()` lists the rate, and the vote uses
`CHANGE_FRAME_RATE_ONLY_IF_SEAMLESS`). Otherwise, and whenever the bit is
clear, the panel stays at its rate. The device reports the panel's actual
rate in `STATS` as usual.

- **Prefer responsiveness** (default): stay at the highest refresh; when a
  frame doesn't fit the per-frame budget, compress it (PyroWave) and refine
  to lossless later (§5).
- **Prefer quality**: when lossless frames don't fit at the current refresh,
  first stream at the next lower rate the panel offers (announced with
  `SET_REFRESH`; the panel itself stays at its rate, and so does the host's
  virtual monitor: only how often frames are captured and sent drops, so
  input and the desktop's apps keep running at the native rate),
  never below 60 Hz (or the panel's lowest rate, if that is above 60 Hz).
  Only at that floor does the host compress. It steps back up when frames
  would fit at the higher rate again.

  How it steps down is a host setting:
  - *pace60* (default): as above. 60 fps on a 90 Hz panel lands on an uneven
    2-1 vsync cadence.
  - *half*: the only lower rate is exactly half the native rate (45 Hz on
    90 Hz), which `SET_REFRESH` may announce although the panel doesn't offer
    it. The host requests each capture so it lands on every other vsync of
    its virtual monitor, so frames are evenly spaced.
  - *panel* (experimental): as pace60, but the host sets `PANEL_FOLLOWS`, so
    the panel switches to the lower rate when it can do so seamlessly. Once
    `STATS` shows the panel there, the host's virtual monitor follows too
    (unless the host setting `panel_switch_monitor = off`), and both return
    to native when the host steps back up. A panel that can't switch
    seamlessly stays at native and the host paces as in pace60.

The device sends it right after `HELLO_DEVICE` and whenever the user changes
it on the tablet; the host sends it after `CONFIGURE` and whenever the user
changes it on the desktop. The most recent change from either side wins;
neither side echoes a value it received.

### 4.8 `DISPLAY_MODES` (D→H)

`u8 num_refresh`, `u8[3]` reserved, `u32 refresh_mhz[num_refresh]`: the same
list as in `HELLO_DEVICE`, `[0]` again the native target. Sent when the user
changes the tablet's refresh setting mid-session. The host answers with
`SET_REFRESH` to the new target (or, under prefer quality, the rate its
step-down logic picks from the new list, still not below 60 Hz).

### 4.9 Link throughput

Nothing assumes a USB version. The host measures throughput with `FILL` at
connect and keeps re-estimating it from `FRAME_ACK.received_us` of large
frames, so a faster link (USB 3 via AOA, a better Wi-Fi channel) raises the
per-frame budget mid-session. `max_rx_kbps` is a hint only.

## 5. Video

### 5.1 Model

The device keeps a **persistent framebuffer** of `width`×`height` RGB pixels.
Each frame is a set of rectangle updates applied to it, then the whole
framebuffer is presented. A frame is:

```
FRAME_BEGIN, (TILE | PYROWAVE | HALF_TILE)*, FRAME_END
```

Updates inside a frame never overlap, so they may be decoded in parallel and
in any order. The device presents at `FRAME_END` (or at the next vsync after
it). Frames are never interleaved.

Pixels sent as `PYROWAVE` or `HALF_TILE` are **lossy**; the host later
re-sends the same area as lossless `TILE`s once it stops changing
("refinement"). The device doesn't need to track this.

When a frame's changes don't fit the link's per-frame budget as full-res
lossless tiles, the host (non-normative) steps the costliest regions down a
tier until it fits: regions that kept changing over the previous frames go
`PYROWAVE`; others go full-res lossless packed harder (zstd, and `GDIFF`
where it's smaller, if the device has them: about half the size of LZ4 RGB
for UI and text); regions that just changed (a dialog opening) and still
don't fit go `HALF_TILE`, which keeps text readable until refinement lands a
few frames later; a `HALF_TILE` region still far over budget goes `PYROWAVE`
too. Text comes first: tiles that pack small (text and flat UI, at most 0.8
bytes per pixel as LZ4, where pictures take 1.3 and up) go lossless before
anything else steps down, if they take at most 80% of the budget, and only
the rest goes through the tiers. If the text alone is too big, blocks of a
`HALF_TILE` region that pack well losslessly still go back to full-res
`TILE`s with whatever budget the step down left over.

### 5.2 `FRAME_BEGIN` (H→D)

`flags` bit 0 `FULL`: this frame covers the whole framebuffer.

| Off | Type | Field |
|---|---|---|
| 0 | u32 | `frame_id` — increments by 1 per frame, wraps |
| 4 | u32 | `config_id` the frame was encoded for (drop frames for an old config) |
| 8 | u64 | `capture_us` — host clock, when the compositor finished the frame |
| 16 | u32 | `num_updates` — number of TILE + PYROWAVE + HALF_TILE messages that follow on this stream |
| 20 | u32 | `aux_updates` — number of this frame's updates sent as `STRIPE` on the aux stream (§8.3); 0 = none |
| 24 | u32 | `aux_wait_us` — how long the device waits for them after this stream's `FRAME_END` |
| 28 | u16×4 × `aux_updates` | `x, y, w, h` of each striped update |

The device counts the striped areas as written by this frame even when their
`STRIPE` misses the deadline, so a `REFINE` based on an earlier frame never paints
older pixels over them (the per-cell rule in §8).

### 5.3 `TILE` (H→D) — lossless rectangle

| Off | Type | Field |
|---|---|---|
| 0 | u16 | `x` |
| 2 | u16 | `y` |
| 4 | u16 | `w` |
| 6 | u16 | `h` |
| 8 | u8 | `encoding` — 0 raw, 1 LZ4, 2 zstd |
| 9 | u8 | `format` — 0 = `RGB888` (bytes R,G,B), rows tightly packed, top to bottom; 1 = `GDIFF` (below, only with `TILE_GDIFF`) |
| 10 | u16 | reserved, 0 |
| 12 | u32 | `raw_len` — decompressed size, must equal `w*h*3` |
| 16 | … | data (`length - 16` bytes) |

`GDIFF` is three planes of `w*h` bytes each, pixels in the same order as
`RGB888`: G, then R−G, then B−G (each mod 256). The device adds G back
(R = plane1 + G, B = plane2 + G, mod 256). UI text with grayscale
antialiasing has R = G = B, so two of the planes are all zero and the tile
packs to about half its `RGB888` size; the host (non-normative) packs a tile
both ways and sends the smaller.

LZ4 is the plain LZ4 **block** format (no frame header), as produced by
`LZ4_compress_default` / `lz4_flex::compress`. The host usually sends
`tile_size`-aligned rectangles, but any rectangle inside the framebuffer is
valid.

### 5.4 `PYROWAVE` (H→D) — lossy rectangle

| Off | Type | Field |
|---|---|---|
| 0 | u16 | `x` |
| 2 | u16 | `y` |
| 4 | u16 | `w` — even |
| 6 | u16 | `h` — even |
| 8 | u8 | `chroma` — 0 = 4:2:0, 1 = 4:4:4. With both PyroWave bits in `CONFIGURE.codecs` the host may change it from frame to frame: it uses 4:2:0 while the device's decode time or the link budget can't afford 4:4:4 at full motion (refinement still ends lossless) |
| 9 | u8[3] | reserved |
| 12 | u32 | `num_packets` |
| 16 | … | `num_packets` × (`u32 size` + `size` bytes): the packets of one PyroWave frame for a `w`×`h` image, as produced by `pyrowave_encoder_packetize` |
| … | u8[⌈n/8⌉] | `mask` — one bit per tile of the `CONFIGURE` tile grid that the rectangle overlaps: columns `⌊x/tile⌋ … ⌈(x+w)/tile⌉−1`, rows likewise, row-major, LSB first, `n` = columns × rows |

The device decodes the whole rectangle but **writes only the tiles whose
mask bit is set** (each clipped to the rectangle). The other tiles keep the
pixels the device already has, so unchanged content inside the rectangle
stays lossless. The host encodes whole regions (it groups nearby changed
tiles into up to 4 rectangles per frame and sends one `PYROWAVE` per
rectangle) because the wavelet does better on a continuous region than on
separate tiles, and uses the mask so only changed tiles turn lossy.

The device feeds each packet to `pyrowave_decoder_push_packet` in order, then
decodes once `pyrowave_decoder_decode_is_ready(dec, false)` is true (it will
be after the last packet, since the stream is reliable). A decoder is created
per distinct `w`×`h`×`chroma`; the device should cache a few, and give two
rectangles of the same size in one frame (the two bands of a striped region)
a decoder each: one decoder reused within a frame showed the second
rectangle's picture in both places on a Mali GPU. The host keeps
the set of rectangle sizes small: widths and heights are multiples of 128 (or
the full stream size), and it keeps **one encoder per (w, h, chroma)**,
because each decoder tracks its encoder's sequence counter and drops frames
that look older.

A device that cannot run PyroWave (it needs Vulkan 1.3 with
`subgroupSizeControl`) clears both PyroWave bits in `HELLO_DEVICE`; the host
then sends lossless tiles only and lets the frame rate drop on large motion.

Colour: BT.709 matrix, full range, sRGB transfer (also signalled in the
PyroWave sequence header). The device decodes to RGB and writes the masked tiles.

### 5.5 `FRAME_END` (H→D)

| Off | Type | Field |
|---|---|---|
| 0 | u32 | `frame_id` |
| 4 | u32 | `bytes` — total payload bytes of this frame's updates (for stats) |

### 5.6 `FRAME_ACK` (D→H)

Sent for every frame, right after it is presented, or, on a device that
presents on a separate thread, as soon as its updates are applied and queued
(the next present shows them). Header `flags` bit 0:
the device reports what it does with this frame's late striped updates
(`STRIPE_LATE`, §8.3); set only when `aux_missing > 0`.

| Off | Type | Field |
|---|---|---|
| 0 | u32 | `frame_id` |
| 4 | u32 | `aux_missing` — striped updates (§8.3) that hadn't arrived by the deadline |
| 8 | u64 | `received_us` — device clock, when `FRAME_END` was read |
| 16 | u64 | `decoded_us` — when all updates were applied |
| 24 | u64 | `presented_us` — when the buffer was handed to the display (`eglSwapBuffers`/`vkQueuePresent` return; or Choreographer frame time); with a separate presenting thread, when the frame was queued for it |
| 32 | u64 | `aux_done_us` — when the frame's last striped update arrived; 0 if it had none or some missed the deadline |

### 5.7 Flow control

The host keeps **at most 2 frames unacknowledged**. When the limit is
reached it does not encode; damage keeps accumulating and goes into the next
frame. This bounds queueing latency to about one frame time when the link
is the bottleneck, and the effective frame rate drops instead of latency
growing.

The host estimates link throughput from `FRAME_ACK.received_us` deltas and
frame sizes, and sizes PyroWave frames to fit
`throughput / refresh` bytes (minus margin for lossless tiles).

### 5.8 `FILL` (H→D)

Payload is ignored. The host may use it to probe throughput at session start
(e.g. 4 MiB in 256 KiB messages, followed by a `PING`). Devices just discard it.

### 5.9 `COPY` (H→D) — move pixels the device already has

| Off | Type | Field |
|---|---|---|
| 0 | u16 | `src_x` |
| 2 | u16 | `src_y` |
| 4 | u16 | `w` |
| 6 | u16 | `h` |
| 8 | i16 | `dx` |
| 10 | i16 | `dy` |

Inside a frame (between `FRAME_BEGIN` and `FRAME_END`), and applied in
order with the other updates: copy the `w`×`h` rectangle at
(`src_x`, `src_y`) of the device's current picture to
(`src_x + dx`, `src_y + dy`). Source and destination may overlap, so copy as
if through a temporary buffer (memmove semantics). Both rectangles lie
inside the stream. The host sends at most one per frame, before that frame's
`TILE`/`PYROWAVE` updates.

The host uses it for panning and scrolling: when a large damaged area is
the previous picture shifted by whole pixels (found by matching row segments
within ±256 px and then checking tile by tile for exact equality; at least 80% must match), it sends
one `COPY` and then only the tiles that still differ (the newly exposed strip,
anything that changed meanwhile). This is lossless and costs 20 bytes
instead of the area's pixels. Lossy pixels move with it and are refined
later like any other lossy tile.

### 5.10 `HALF_TILE` (H→D) — half-resolution rectangle

Only if `TILE_HALF` is in `CONFIGURE.codecs`. A block of the stream's
**half-res grid**, sent losslessly, which the device upscales 2x into a
rectangle. Half pixel (u, v) of the grid stands for stream pixels
2u…2u+1 × 2v…2v+1; the grid is ⌈`width`/2⌉ × ⌈`height`/2⌉.

| Off | Type | Field |
|---|---|---|
| 0 | u16 | `x` — stream rectangle to write |
| 2 | u16 | `y` |
| 4 | u16 | `w` |
| 6 | u16 | `h` |
| 8 | u8 | `encoding` — as `TILE` (§5.3) |
| 9 | u8 | `format` — as `TILE` (§5.3) |
| 10 | u16 | reserved, 0 |
| 12 | u16 | `sx` — carried block in the half-res grid |
| 14 | u16 | `sy` |
| 16 | u16 | `sw` |
| 18 | u16 | `sh` |
| 20 | u32 | `raw_len` — must equal `sw*sh*3` |
| 24 | … | data: the block's `sw`×`sh` half pixels, rows top to bottom (planes, for `GDIFF`) |

The block lies inside the half-res grid and covers every half pixel under the
rectangle (`sx ≤ ⌊x/2⌋`, `⌊(x+w−1)/2⌋ < sx+sw`, likewise vertically); a
device ignores a `HALF_TILE` that doesn't. The host includes 3 half pixels of
context around them where the grid has them, so neighbouring blocks join
without seams.

The device writes each stream pixel (X, Y) of the rectangle as follows
(integer arithmetic, so every implementation gets the same bytes; the host's
`host/src/half.rs` is the reference and has a test vector):

- weights `Wt = [8, −34, 228, 69, −17, 2]` (Lanczos-3 at ¼-pixel offsets, sum 256);
- column taps k = 0…5: with i = ⌊X/2⌋, u_k = i + k − 2 if X is odd, i + 2 − k
  if X is even, clamped to `sx … sx+sw−1`; row taps v_k likewise from Y,
  clamped to `sy … sy+sh−1`;
- per channel, S = Σ_j Wt[j] · Σ_k Wt[k] · B(u_k, v_j) with B the block's
  value (no rounding between the two sums), and the pixel is
  `clamp((S + 32768) >> 16, 0, 255)` (arithmetic shift).

The host makes the block with a 2×2 box filter (non-normative; it keeps flat
UI exactly flat, so LZ4 packs it well) and marks the rectangle lossy, so
refinement re-sends it as full-res `TILE`s. Re-sending the residual against
the upscale instead was measured: with LZ4 (and zstd) it came out 2–3 times
bigger than the full-res tile, since LZ4 only packs exact repeats.

## 6. Clock sync and stats

`PING` (H→D): `u32 seq`, `u32 reserved`, `u64 host_us`.
`PONG` (D→H): `u32 seq`, `u32 reserved`, `u64 host_us` (echoed), `u64 device_us` (when PING was read).

The host sends PING once a second, keeps the sample with the smallest round
trip from the last 16, and computes `offset = device_us - (host_send + rtt/2)`.
Device timestamps in input events and acks are converted with it.

`STATS` (D→H), optional, about once a second:

| Off | Type | Field |
|---|---|---|
| 0 | u32 | frames presented since last STATS |
| 4 | u32 | mean decode time, µs |
| 8 | u32 | max decode time, µs |
| 12 | u32 | `refresh_mhz` — the panel's actual refresh, millihertz. Sent in a `STATS` right after `CONFIGURE` and again whenever the panel rate changes (e.g. the user changes the display setting), besides the periodic ones |
| 16 | u32 | `frames_presented` |
| 20 | u32 | `latency_mean_us` — capture to present, using `HOST_STATS.clock_offset_us` (0 until the first `HOST_STATS`) |
| 24 | u32 | `latency_max_us` |
| 28 | u32 | `primary_rx_kbps` |
| 32 | u32 | `aux_rx_kbps` |
| 36 | u32 | `pyrowave_gpu_us` — GPU time of this window's PyroWave decodes (decode and colour conversion), µs |
| 40 | u32 | `pyrowave_kpx` — pixels of the PyroWave rects those decodes covered, thousands. The host picks 4:2:0 or 4:4:4 (§5.4) from the ratio |

Each `STATS` covers the window since the previous one. Fields from offset 16
were added later; a receiver treats missing trailing fields as 0 and ignores
extra ones (this holds for `HOST_STATS` too).

### 6.1 `HOST_STATS` (H→D)

About once a second, for the tablet's debug overlay; window since the
previous one. 56 bytes.

| Off | Type | Field |
|---|---|---|
| 0 | u32 | `primary_budget_kbps` — live link estimate × 0.85 |
| 4 | u32 | `aux_budget_kbps` |
| 8 | u32 | `rtt_us` — best PING round trip |
| 12 | u32 | `frames_captured` |
| 16 | i64 | `clock_offset_us` — device clock minus host clock |
| 24 | u32 | `frames_sent` |
| 28 | u32 | `frames_skipped` — captured with nothing to send |
| 32 | u32 | `encode_mean_us` — capture to last byte queued |
| 36 | u32 | `input_mean_us` — device input `time_us` to host injection |
| 40 | u32 | `primary_tx_kbps` |
| 44 | u32 | `aux_tx_kbps` |
| 48 | u32 | `compressed_frames` — frames that used PyroWave |
| 52 | u32 | `refresh_mhz` — rate the host is streaming at |
| 56 | u32 | `encode_cpu_us` — mean encoder time per frame (the part of `encode_mean_us` before sending) |
| 60 | u32 | `pan_us` — of which pan/scroll search |
| 64 | u32 | `lossless_us` — of which lossless compression |
| 68 | u32 | `pyrowave_us` — of which PyroWave encoding |

`BYE` (both): `u32 reason`, then a string message. Reasons: 0 normal,
1 user ended the session, 2 version mismatch, 3 error, 4 host suspending
(device should keep waiting and accept a reconnect), 5 replaced by a newer
session.

## 7. Input (D→H)

All coordinates are **stream pixel coordinates** as `f32` (subpixel
precision), already mapped through any letterboxing, origin top-left. Points
outside the stream are clamped by the host.

**Sequence numbers.** The header `flags` of every `TOUCH`, `PEN`, `KEY` and `MOUSE`
is an input sequence number: a u16, one counter per session (for the
primary and its aux stream together), +1 per input message, wrapping. With
an aux stream the device writes each input message to **both** streams
(the aux one first, without blocking: if it can't take the whole message at
once the device closes the aux stream), so input arrives by whichever link
is faster at that moment, and keeps arriving while the cable is stalled or
being pulled. The host injects a message only if its number comes after the
last one it injected (serial-number arithmetic) and drops it otherwise: each
stream is ordered and complete, so this injects every message once, in
order. Input never waits for video: it goes the other way (D→H), and the
host reads and injects it on its own thread.

Devices should send every historical sample from Android's batched
`MotionEvent`s (`getHistorical*`) as its own message, with its own
timestamp, and call `View.requestUnbufferedDispatch()` so events are not
vsync-batched.

### 7.1 `TOUCH`

The full state of all touch contacts at one instant. A contact that lifted
appears once with `state = 0` and is then dropped.

| Off | Type | Field |
|---|---|---|
| 0 | u64 | `time_us` — device clock |
| 8 | u8 | `count` (≤ 16) |
| 9 | u8[3] | reserved |
| 12 | contact[count] | 20 bytes each: |

Contact:

| Off | Type | Field |
|---|---|---|
| 0 | u16 | `id` — Android pointer id, stable while down |
| 2 | u8 | `state` — 1 down/moving, 0 lifted, 2 cancelled (palm rejected: host must lift without a click; Android `FLAG_CANCELED`) |
| 3 | u8 | reserved |
| 4 | f32 | `x` |
| 8 | f32 | `y` |
| 12 | f32 | `pressure` 0..1 (1 if unknown) |
| 16 | f32 | `major` — contact major axis, pixels (0 if unknown) |

**Palm rejection is the device's job**, per contact, from its size and shape
(`TOOL_TYPE_PALM`, touch major/minor, `FLAG_CANCELED`), not from pen
proximity, so fingers keep working between strokes and a palm left on the
screen after the pen lifts stays rejected. A contact judged a palm before it
was ever sent is simply not sent (or sent only with `state = 2`, which the
host ignores for an id it hasn't seen). A contact judged a palm after it was
sent as down is sent once with `state = 2`; the host lifts it
(a plain lift: some compositors don't end a touch on a libinput touch cancel)
and ignores that id until it is
reused by a new down.

Separately, the host turns touch off while the pen is **touching** the
screen (`PEN` bit1), not while it hovers: on pen-down it lifts active
touches as palms and ignores contacts that are down during the stroke until
each lifts. Touch is back the moment the pen lifts, with no holdoff, so new
contacts after the stroke work right away.

### 7.2 `PEN`

| Off | Type | Field |
|---|---|---|
| 0 | u64 | `time_us` |
| 8 | u8 | `tool` — 0 none/out of range, 1 pen, 2 eraser |
| 9 | u8 | `buttons` — bit0 `IN_RANGE` (hovering or touching), bit1 `TOUCHING`, bit2 barrel button 1 (primary), bit3 barrel button 2, bit4 barrel button 3 |
| 10 | u16 | reserved |
| 12 | f32 | `x` |
| 16 | f32 | `y` |
| 20 | f32 | `pressure` 0..1 (0 while hovering) |
| 24 | f32 | `tilt_x_deg` −90..90, positive = pen top toward +x |
| 28 | f32 | `tilt_y_deg` −90..90, positive = pen top toward +y |
| 32 | f32 | `distance` hover distance 0..1, −1 unknown |
| 36 | f32 | `rotation_deg` barrel rotation 0..360, −1 unknown |

Converting Android's `AXIS_TILT` (θ, angle from perpendicular) and
`AXIS_ORIENTATION` (φ, radians, 0 = pen top pointing "up" the screen,
positive clockwise; verify the sign on the real device) to tilt_x/tilt_y:
`tilt_x = atan(tan θ · sin φ)`, `tilt_y = −atan(tan θ · cos φ)` (degrees).
The pen leaving range is a `PEN` message with `tool = 0` and `buttons = 0`.

### 7.3 `KEY`

A key on a keyboard connected to the tablet (Bluetooth or USB). The host
injects it on its own virtual keyboard ("Inkwire Keyboard"), separate from
the pen, touch and pointer devices, and not mapped to an output.

| Off | Type | Field |
|---|---|---|
| 0 | u64 | `time_us` |
| 8 | u32 | `code` — **Linux evdev keycode** (`KEY_*`; Android passes the kernel's code through as the scan code) |
| 12 | u8 | `pressed` 1/0 |

Only presses and releases are sent, never auto-repeats: the desktop repeats
held keys itself. Devices send keys only from external keyboards; the tablet's
own buttons (volume, power) stay with the tablet.

### 7.4 `DEVICE_EVENT`

`u32 kind`: 1 = app went to background (host stops sending frames until 2),
2 = app in foreground (host sends a `FULL` frame), 3 = display rotated (host
should re-negotiate; reserved for later).

### 7.5 `MOUSE`

A mouse or touchpad connected to the tablet, as **relative** motion. The host
injects it on its own virtual mouse ("Inkwire Mouse", REL_X/REL_Y, not mapped
to an output), so it moves the desktop cursor anywhere, like any mouse; the
desktop applies its own acceleration.

| Off | Type | Field |
|---|---|---|
| 0 | u64 | `time_us` |
| 8 | u8 | `buttons` — bit0 left, bit1 right, bit2 middle, bit3 back (side), bit4 forward (extra); the full state |
| 9 | u8[3] | reserved |
| 12 | f32 | `dx` — mouse counts since the last `MOUSE` |
| 16 | f32 | `dy` |
| 20 | f32 | `wheel_v` — wheel notches, fractions allowed (hi-res wheels); positive = up |
| 24 | f32 | `wheel_h` — positive = right |

The host keeps the fractional remainders of `dx`, `dy` and the wheels, and
sends hi-res wheel events (1/120 notch) plus whole notches.

**Where devices get these.** Android gives a relative mouse only under
pointer capture (`View.requestPointerCapture`, which also hides Android's
cursor), so the device captures the pointer while a session is showing, an
external mouse is connected and the window has focus. Android keeps some
keys for itself (Home, Recents, and often Super and Alt+Tab, which matter on
a tiling desktop). A device that can read `/dev/input` (Shizuku, shell user)
may instead **grab** (`EVIOCGRAB`) external keyboards and mice and translate
their evdev events directly: then every key reaches the host and none reach
Android.

**Nothing stays held.** The device sends releases for every key and mouse
button the host has down when forwarding stops (menu opened, focus lost,
pointer capture lost, a grabbed device disconnected). The host also tracks
what it has down and releases it all when the session ends or the link is
lost, so a modifier can't stay stuck on the desktop.

**Gestures and the menu.** Keyboard and mouse never take part in the
device's own controls (four-finger hold for the menu, hold to end): those
stay on touch. While the menu is open the device stops forwarding and
releases its grab and pointer capture, so the keyboard and mouse work on the
tablet again.

## 8. Auxiliary link (optional, Wi-Fi)

While the primary stream is USB and the tablet is also on Wi-Fi, a second
**aux** stream (TCP over Wi-Fi) runs next to it. Everything
latency-sensitive in the H→D direction stays on USB; the aux stream adds
bandwidth for refinement, a second path for input, and a stand-by that
takes over at once if USB drops.

1. Host sends `AUX_OFFER` on the primary stream: `u16 port`, `u16 reserved`,
   `u8[16] token` (random), then a string with the host's IP addresses
   (comma-separated: the ones it would use to reach the device's
   `wifi_addrs`). Sent only if the host has Wi-Fi assist enabled and the
   device reported Wi-Fi addresses; again after the aux stream drops or
   fails to come up (backing off). A device with Wi-Fi assist off ignores it.
2. Device connects to one address on `port` and sends `AUX_HELLO`:
   `u8[16] token`. A wrong token closes the connection.

   2b. If the device hasn't connected after 1 s (typically a host firewall
   that drops incoming connections), the host also dials the device's
   `wifi_addrs` itself and sends `AUX_HELLO` with the same token as its
   first message. A device with a session running checks the first message
   of any new Wi-Fi connection (waiting up to 300 ms): if it is `AUX_HELLO`
   with the token of that session's last `AUX_OFFER`, and no aux stream is
   up, the connection becomes the aux stream and the device answers with
   `AUX_HELLO` (same token). Otherwise it closes it (wrong token) or treats
   it as a new primary (any other message). The host sends nothing more until
   the answer arrives, and skips anything else the device sends first (an
   older device greets every connection with `HELLO_DEVICE`, then gives up
   on it). Whichever direction comes up first is used.
3. On the aux stream:
   - H→D: `PING` once a second (device answers `PONG` on the aux stream;
     the 3 s silence rule of §1.1 applies to this stream alone), a `FILL`
     probe right after `AUX_HELLO` to measure it, `REFINE`, `STRIPE`,
     `AUX_PROMOTE`.
   - D→H: `PONG` and a copy of every input message (§7).
4. The host prefers the aux stream for refinement, so USB keeps its budget
   for new pixels; refinement still uses spare USB budget as well. It keeps
   about 150 ms of refinement queued for the aux stream and writes it from
   its own thread, so a slow or stalled Wi-Fi link never delays frames.

`REFINE` payload: `u32 base_frame_id`, `u32 config_id`, then the same 16-byte
header + data as `TILE` (§5.3). `base_frame_id` is the last frame the host
had sent on the primary when it made the refinement.

The device tracks, per `tile_size` grid cell, the `frame_id` of the last
update from the primary stream that touched it. It applies a `REFINE` only
if `config_id` matches, and only to the cells the rectangle touches that
were last updated at or before `base_frame_id`; the parts in cells updated
since are dropped (the area changed). The host counts the whole rectangle as
refined, so a device must not drop the fresh cells along with the changed
ones. (Devices before this rule dropped the whole `REFINE` if any cell had
changed, which left the others lossy.) A `REFINE` whose `base_frame_id` is newer than the last frame the
device has read waits until that frame has been read (it may still
overwrite the area), then gets the same check. Applied refinements become
visible at the next present; the device may present on its own if no frame
arrives within one refresh interval. Comparison of frame ids uses wrapping
(serial-number) arithmetic.

If the aux stream drops, the host re-sends over the primary everything it
refined over the aux stream in the last 5 s or still had queued, since it
can't know what arrived.

If the aux stream stalls (a write blocked for over 300 ms, or its throughput
under a tenth of the probe's) while still alive, the host takes back the
refinement it still had queued for it and refines over the primary instead,
until the aux stream has gone 10 s without stalling. Input copies and the
stand-by role (§8.2) continue.

### 8.1 Frames stay on the primary by default

A frame is shown only when all of it has arrived, so splitting one over both
links makes it wait for Wi-Fi's worst moments (power save, retries, other
traffic). Fresh frames therefore stay on the primary unless the host's
striping option is on (§8.3).

### 8.2 `AUX_PROMOTE` (H→D, aux) — take over from a lost primary

Empty payload. When the primary stream dies without a `BYE` (cable pulled,
USB error, 3 s silence) while the aux stream is up, the host sends
`AUX_PROMOTE` on the aux stream, and from then on that stream **is the
primary** of the same session: frames, pings, stats, acks, input and `BYE`
all go over it, the device's `CONFIGURE` stays in force and its picture
stays on screen. There is no new handshake, no throughput probe (the host
already measured the aux stream) and no `FULL` frame. Frames the host sent
on the old primary and never saw acknowledged count as lost: the host
re-sends the areas they touched losslessly (as refinement), along with any
refinement still queued for the aux stream. Frame ids and input sequence
numbers continue.

A device whose primary dies while it has an aux stream waits up to its
link timeout (3 s) for `AUX_PROMOTE` before treating the link as lost
(§1.1). If `AUX_PROMOTE` arrives while its primary read hasn't failed yet,
it abandons the primary. After a promotion there is no aux stream; when USB
comes back the host upgrades to it as in §1.1, and offers Wi-Fi assist
again on the new USB stream.

### 8.3 `STRIPE` (H→D, aux) — part of a frame over Wi-Fi

Optional, host setting (off by default). Payload: `u32 frame_id`,
`u32 config_id`, then one whole `TILE`, `PYROWAVE` or `HALF_TILE` message
(8-byte header and payload) belonging to that frame. `COPY` is never striped.

The host splits a frame's updates between the primary and the aux stream so
the frame is complete as early as possible: each update, largest first, goes
to the stream that would finish it sooner, given its throughput, half its
best round trip, how late earlier striped parts were, and what it already
has queued. Small frames therefore stay on the primary entirely. While the
aux stream has carried little lately (under 128 KiB in the last 250 ms, as
after a still screen: its TCP window has shrunk and the device's radio may
be dozing), at most 32 KiB of a frame goes on it. Since an
update goes whole over one stream, the host gives no `PYROWAVE` more bytes
than one stream delivers in a frame interval, and cuts a region bigger than
that into two rectangles (one per stream, along its longer side, at a
multiple of 128 px from its start), each with its own mask (§5.4). It queues
the aux part (ahead of any refinement) before writing the primary part, and
sends `FRAME_BEGIN.aux_updates` = the number of `STRIPE`s.

The device keeps `STRIPE`s by `frame_id` (they may arrive before or after
the frame's primary part). After reading the primary part's `FRAME_END` it
waits until all `aux_updates` have arrived or `aux_wait_us` has passed
(measured from when `FRAME_END` was read), applies what arrived together with
the primary part (same non-overlap rules as §5.1), presents, and reports
`aux_missing` and `aux_done_us` in `FRAME_ACK`. `STRIPE`s for another
`config_id` are dropped. The host re-sends the areas of a frame with
`aux_missing > 0` like fresh content: all of them in one frame on the
primary right away (or with the next captured frame), lossless if that fits
the primary's budget, else `PYROWAVE` refined later; never a tile run at a
time as refinement, which showed a lost half of a full-screen change filling
in block by block. If the aux stream drops, the striped areas of
unacknowledged frames are re-sent as refinement. A device must
not block reading the aux stream while a frame waits for its striped part.

A `STRIPE` for a frame that was already presented is *late*. A device may
drop it, or treat a late lossless `TILE` like a `REFINE` with
`base_frame_id` = its `frame_id`: applied if no frame after that one has
touched its cells, dropped otherwise. A device that does this sets bit 0 of
the frame's `FRAME_ACK` flags, and reports each late `STRIPE` of that frame
with `STRIPE_LATE` (D→H, on the primary, after that `FRAME_ACK`): `u32
frame_id`, `u8 applied` (1 = shown, 0 = dropped), `u8[3]` reserved. A late
`PYROWAVE` or `HALF_TILE` part (lossy) is reported as dropped, so the host
re-sends a missed frame's lossy areas at once. For its lossless areas, the host waits for
the reports before re-sending: once all `aux_missing` parts
are reported applied, nothing is re-sent; on the first dropped one, or if
they haven't all come within 100 ms of the `FRAME_ACK`, it re-sends the
frame's striped areas as above. (When reports are overdue, Wi-Fi is holding
parts back, so the host sends that re-send, and other refinement, over the
primary for a while.) This repairs a miss as soon as the part arrives, and
saves sending it twice.

Fallback (host): from the acks of the last 30 striped frames, if more than
three missed the deadline or the 90th percentile of `aux_done_us − received_us`
exceeds half a frame interval, the host stops striping and sends frames on
the primary alone (refinement still on the aux stream), and retries after
5 s, doubling up to 60 s (reset after 30 s of striping without trouble). A
stalling aux stream (§8) also stops striping, and striping resumes 5 s after
the stall ends.

## 9. Bandwidth notes (non-normative)

| Device | Panel | Raw RGB @ refresh | Link |
|---|---|---|---|
| MovinkPad 11 | 2200×1440 @ 90 | 6.8 Gbit/s | USB 2.0, ~280–320 Mbit/s usable |
| MovinkPad Pro 14 | 2880×1800 @ 120 (check) | 14.9 Gbit/s | check |
| Galaxy Tab S11 Ultra | 2960×1848 @ 120 | 15.8 Gbit/s | USB 3.2 Gen 1, ~3 Gbit/s usable |

Raw never fits, which is why the host sends damage only, lossless where it
fits, half-res lossless for fresh changes that don't (§5.10) and PyroWave for
ongoing motion. At ~35 MB/s and 90 Hz the per-frame
budget is ~390 KB (~1 bit per pixel for a full MovinkPad frame).

Keyboard and mouse cost next to nothing: a `KEY` is 21 bytes with its
header and a `MOUSE` 36, so even a 1000 Hz gaming mouse is ~36 KB/s
(~0.3 Mbit/s, about 0.1% of USB 2.0), and typing is a few hundred bytes a
second.
