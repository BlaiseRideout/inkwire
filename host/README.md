# inkwire-host

Linux side of Inkwire: creates a virtual monitor sized for the tablet,
streams it to the Android app, and turns pen/touch from the tablet into
virtual input devices. Works on **Hyprland** and **Sway** (wlroots).

## Install

```sh
./install.sh                # build, install to ~/.local/bin, add "Inkwire" to your app launcher
./install.sh --autostart    # ...and launch at login
./install.sh --uinput       # ...and give your user access to /dev/uinput (uses sudo; log out and back in)
./install.sh --uninstall
```

Needs Rust (`cargo`) and `adb` (android-tools). `--prefix DIR` installs
somewhere else.

**Updating:** run `./install.sh` again. If `inkwire-host` is already running,
it switches to the new binary by itself (same PID, same options, tray and
"Session ended" state kept): at once if no tablet session is active, otherwise
when the session ends, so an update never cuts off a session. Until then the
tray shows "Update installed: applies when this session ends". (The installer
sends it `SIGUSR1`, which you can also do yourself.)

**Launch at login** can also be switched from the tray menu or with
`inkwire-host --autostart on|off`. It writes `~/.config/autostart/inkwire.desktop`
(run by KDE, GNOME, and Hyprland/Sway configs that run `dex -a`, uwsm or
systemd's xdg-autostart). If your Hyprland config runs none of those, it also
adds one marked startup line to it: `hl.on("hyprland.start", …)  -- inkwire-autostart`
in `hyprland.lua` (Hyprland 0.55+), or `exec-once = …` in `hyprland.conf` on
older versions (editing through a symlink if your config lives in a dotfiles repo) and
removes it when turned off. Only one
`inkwire-host` runs at a time, so starting it twice is harmless. At login it
waits quietly in the tray until the tablet connects.

## Build

Needs GTK 4 development files (`libgtk-4-dev` on Debian/Ubuntu, `gtk4` on Arch)
for the "Start a session?" window.

```sh
cargo build --release
```

### PyroWave (optional, recommended)

Without it the host sends lossless tiles only, and the frame rate drops
during large motion. Build and install the shared library:

```sh
git clone https://github.com/Themaister/pyrowave && cd pyrowave
./checkout_granite.sh
cmake -B build -G Ninja -DCMAKE_BUILD_TYPE=Release -DCMAKE_INSTALL_PREFIX=$HOME/.local
ninja -C build install
```

The host finds `libpyrowave-shared.so.1` via the normal library path, then in
`lib/` next to its own `bin/` (e.g. `~/.local/lib` for an `install.sh` install),
`~/.local/lib` and `/usr/local/lib`, so the menu entry and autostart find it
without `LD_LIBRARY_PATH`. Or pass `--pyrowave-lib PATH`.
Encoding needs a Vulkan 1.3 GPU (any recent NVIDIA/AMD/Intel driver).

### Input permissions

The host creates uinput devices, so your user needs write access to
`/dev/uinput` (`./install.sh --uinput` does this):

```sh
echo 'KERNEL=="uinput", GROUP="input", MODE="0660", OPTIONS+="static_node=uinput"' | sudo tee /etc/udev/rules.d/60-inkwire-uinput.rules
sudo usermod -aG input $USER   # then log out and back in
sudo install -Dm644 data/90-inkwire-input.rules /etc/udev/rules.d/
sudo udevadm control --reload && sudo udevadm trigger
```

The second rule sets the Inkwire devices' libinput device groups. libinput
pairs a pen with the first touchscreen it sees and drops touches near the pen
while it's in range ("touch arbitration"), which covers almost the whole
tablet screen. The host makes an idle "Inkwire Pen Arbitration Decoy"
touchscreen that the rule puts in the pen's group, so the pen pairs with it
instead and touches get through during hover; Inkwire's palm rejection on the
tablet already handles palms. Re-run `./install.sh --uinput` after updating to
get the new rule.

## Run

Plug in the tablet with USB debugging enabled, open the Inkwire app, then:

```sh
inkwire-host                         # adb over USB, tablet's native size and refresh
inkwire-host --touch-gestures --pan space   # host-side gestures for apps without touch support
inkwire-host --via tcp --addr 192.168.1.50   # Wi-Fi to a fixed address (usually not needed, see below)
inkwire-host --help
```

The virtual monitor appears to the right of your other monitors (`--position X,Y`
to change) and is removed when the host exits.

Hyprland: the monitor is `INKWIRE-1`. The host sets its mode to the tablet's
and places it centred flush under the widest monitor by default. Set `position`
in `~/.config/inkwire/host.conf` (`below-left`, `below-center`, `below-right`,
or `X,Y` / `XxY`) or pass `--position X,Y` to change where it lands. You can
also give it workspaces (`hl.workspace_rule({ workspace = "9", monitor = "INKWIRE-1" })`).
Rules the host sets are applied again after every config reload. While the tablet monitor exists, Krita and
Clip Studio Paint windows are moved to its workspace, both ones already open
and new ones (set `tablet_apps = krita, clipstudio, ...` in
`~/.config/inkwire/host.conf` to change the list, or `tablet_apps = none`). The pen, touch and
pointer devices are mapped to it automatically.

Window animations are off for windows on the tablet monitor while it exists
(a `no_anim` window rule matching the `m[INKWIRE-1]` workspaces; your
other monitors keep theirs). A dialog's pop-in and fade change all of it on
every frame for a few hundred milliseconds, which the encoder can only
send as lossy PyroWave until it settles; without the animation the dialog
arrives in one frame, lossless if it fits. `tablet_animations = on` in
host.conf keeps them.

Holding the pen's lower side button turns the pen into the eraser tool, the
same as flipping a pen to its eraser end, so Clip Studio Paint, Krita and other
apps erase with it without per-app button settings. `eraser_button = 2` or `3`
in host.conf moves this to another side button; `eraser_button = off` passes
every side button through as a stylus button (`BTN_STYLUS`, `BTN_STYLUS2`, …).

Under Hyprland, tapping with the pen's (lower) barrel button held is a right
click on the tray, bars, launchers and other shell surfaces, which don't
take tablet input (layers above windows that don't cover the whole monitor;
full-screen overlays such as screen corners are click-through and ignored).
The host logs "barrel tap on …: right click" each time. In app windows the
button keeps its own meaning (the eraser, above). To get right clicks in some apps
as well, list their window classes, e.g. `barrel_right_click_apps = nautilus,
firefox`; `barrel_right_click = off` turns it off.

### Touch

Touch is passed through as a real multitouch touchscreen ("Inkwire Touch") on
the tablet's monitor, separate from the pen, so apps such as Clip Studio Paint
handle taps, pinch and pan with their own gesture bindings. Palm rejection
happens on the tablet, from each contact's size and shape: palms are dropped
or cancelled there (a cancelled touch is lifted as a palm, so no click). On
top of that, touch is off while the pen is on the screen (not while it
hovers) and back the moment it lifts, so draw, pan/zoom, draw flows without a
wait. For apps that don't read
touch input, `--touch-gestures` turns gestures into shortcuts and pointer actions
on the host instead (2-finger tap undo, 3-finger tap redo, pinch zoom, 1-finger
pan; see `--undo`, `--redo`, `--pan`).

## USB: accessory mode or adb

By default (`--via auto`) the host uses, in order:

1. **USB accessory mode (AOA)**: no USB debugging needed, less overhead than
   adb. Needs `./install.sh --usb` (a udev rule) once. When you plug in an
   Android device, the tray offers **Use <tablet> over USB**; pick it once and
   that tablet is switched to accessory mode whenever it's plugged in (saved
   in `~/.config/inkwire/host.conf`, or pass `--serial`). The first time,
   Android asks whether to open Inkwire for this accessory: tick *always*.
   While Inkwire uses it, the tablet's file transfer (MTP) is unavailable.
2. **adb** (`adb` installed, USB debugging on).
3. **Wi-Fi**, found on the network with no addresses to type: the host
   advertises itself over mDNS (`_inkwire-host._tcp`), the app lists the
   computers it sees and picks the one used last (or the only one, or the one
   you tap), and the host connects to the tablet that picked it. Also the
   addresses the tablet sent over USB, and `--addr`. `--no-discovery` turns
   the mDNS part off (it needs UDP port 5353 open in a firewall).

It moves up this list by itself when it can (replugging, pairing). `--via
aoa|adb|tcp` limits it to one (plus Wi-Fi as the fallback).

**USB and Wi-Fi together ("Wi-Fi assist").** When the tablet is on USB and
also allows Wi-Fi, the host connects over both: USB carries new frames,
Wi-Fi carries the lossless clean-up of areas sent compressed, and input
comes over both (whichever is faster wins, each event is used once). If the
cable is pulled, the session continues over Wi-Fi at once, with no
reconnect and no full repaint; plugging back in moves it back to USB. The
tablet's *Use Wi-Fi alongside USB* setting and the host's
`--no-wifi-assist` turn it off. No firewall rule is needed: if the tablet
can't connect to the host (ufw and firewalld drop incoming connections by
default), the host connects to the tablet instead. If Wi-Fi stalls (a write blocked for over
300 ms, or throughput below a tenth of what was measured), the clean-up moves
to USB's spare bandwidth until Wi-Fi has been fine for 10 s.

**Striped frames (experimental, off by default).** The tray's *Split frames
across USB and Wi-Fi* (or `--stripe on`) also sends part of each frame over
Wi-Fi during heavy motion, for more bandwidth per frame. Each update goes to
whichever link would deliver it sooner, given its measured throughput, round
trip, how far Wi-Fi has been running behind and what is already queued on
it, so small frames stay on USB. The tablet shows a striped frame once both
parts are in, or after half a frame interval. A part that missed the
deadline is shown when it arrives, unless a newer frame has changed that
area since; if it doesn't arrive within 100 ms, or the tablet drops it, the
area is re-sent losslessly (over USB if Wi-Fi is holding parts back). If Wi-Fi parts arrive late (90th percentile
over half a frame behind USB) or miss the deadline more than 3 times in 30
frames, striping pauses and the plain USB + Wi-Fi clean-up mode takes over,
retrying after 5 s, then 10, 20, 40, 60. The tray's stats show which mode
is active.

Each update travels whole over one link, so while striping no PyroWave
region gets more bytes than one link carries in a frame. A region bigger
than that (one large moving area) is cut once along its longer side into a
band per link, sized to the links' shares (25–75% in 12.5% steps, cut on a
128 px boundary so only a few PyroWave encoder and decoder sizes are ever
needed). `stripe_split = off` in `~/.config/inkwire/host.conf` keeps only
the cap, for comparison. Half-res blocks (below) are striped like any
other update; one that misses its deadline is re-sent at once, like a
PyroWave part.

### Dense lossless and half-res tiers

When a big change doesn't fit the link as full-res LZ4 in one frame, the
host doesn't go straight to PyroWave. First it packs it harder, still full
resolution and lossless: zstd instead of LZ4, and the `GDIFF` format (planes
G, R−G, B−G, PROTOCOL.md §5.3) where that's smaller. A gray UI with
grayscale-antialiased text packs to under half its LZ4 size this way;
subpixel-antialiased text, with its coloured fringes, gains less (about
20%). `--no-dense` (`dense = off`) turns this off; refinement uses it too.

Text is kept lossless first: tiles that pack small (text and flat UI; at
most 0.8 bytes per pixel as LZ4, where paintings take 1.3 and up) go
full-res lossless before anything steps down, as long as they take at most
80% of the budget, and only the other tiles (a canvas preview inside a
dialog, say) go through the tiers below. `--stats` counts the frames where
this happened.

If that still doesn't fit, a region that just changed (a dialog
opening in Clip Studio Paint) goes as lossless **half-resolution** blocks
(`HALF_TILE`, PROTOCOL.md §5.10) that the tablet upscales with a sharp
integer Lanczos-3 filter, then refines to full resolution like PyroWave
areas. Only regions that kept changing over the previous two frames (brush
strokes, video, animations) go PyroWave. A half-res region that would still
leave the frame more than 1.5× over budget falls to PyroWave too.
Blocks of 4×2 tiles whose full-res version costs little more than their
half-res one (text and flat UI, as opposed to a picture inside the dialog)
are sent full-res after all, with whatever budget the step down left over.
`--no-half` turns the tier off.

## Disconnects, sleep and ending a session

- **Tray icon** (StatusNotifierItem: Waybar's `tray` module, KDE, GNOME with
  AppIndicator). It shows the link and offers *End session…* (only
  while there is a session: connected, or the monitor is kept while
  reconnecting) and *Quit Inkwire…*, each behind a confirmation submenu. `--no-tray` disables it.
- **Unplugging / dropping Wi-Fi.** Either side drops a link after 3 s without
  data (pings go every second). The host keeps the virtual monitor and windows
  for 30 s and reconnects over whatever link is left (USB first, then the
  tablet's Wi-Fi addresses), resuming the same session.
- **Replugging.** While on Wi-Fi the host asks the adb server for USB devices every 2 s and
  moves the session back to USB as soon as the tablet is plugged in.
- **Tablet sleep.** Frames pause; if the link drops while the tablet sleeps, the
  monitor is kept for 10 minutes.
- **Desktop suspend.** The host takes a logind delay inhibitor, tells the
  tablet (BYE 4), and reconnects after resume.
- **Ending on purpose** (tray, the tablet's end gesture, or Ctrl+C) removes the
  monitor right away.
- **Starting again.** After a session was ended, *Start session* in the tray
  starts the next one. Opening the Inkwire app on a tablet that is plugged in
  (in accessory mode) also shows a small "Start a session?" window on the
  desktop; *Connect* starts it. `--no-prompt` turns that window off.

## Refresh, quality and stats

- The host streams at the tablet's **native refresh** (its current display
  setting: 60 Hz on a MovinkPad set to 60, 120 on a 120 Hz tablet) and follows
  changes live. `--refresh HZ` caps it.
- **Prefer responsiveness** (default) keeps that refresh and compresses busy
  frames with PyroWave, refining them to lossless once still. **Prefer quality**
  first sends fewer frames, down to 60 per second (never lower), and only
  compresses if lossless can't hold 60 either. The virtual monitor itself
  always stays at the native rate, so apps get and draw every pen sample at
  full rate. It steps back up after a few calm seconds. Pick it in
  the tray, on the tablet, or with `--prefer quality|responsiveness`; the last
  choice is saved in `~/.config/inkwire/host.conf`.
- Link speed is measured at connect and re-estimated from frame timing, so a
  faster link (USB 3 over AOA, better Wi-Fi) raises the budget mid-session.
  Note that `adb` forwarding itself tops out around 40 MB/s.
- **Stats** (tray submenu, or `--stats` to log every second): frame rate,
  capture-to-screen latency, encode time, PyroWave share, bitrate, link speed
  and use, round trip, and pen/touch input latency. The tablet shows the same
  in its overlay.
- **Capture** goes into GPU buffers (dma-buf) that the host allocates with
  Vulkan and copies back itself, about 0.6 ms a frame. Shared-memory capture
  made Hyprland copy every frame to the CPU inside its render loop, which held
  full-screen motion to ~40 fps on NVIDIA. If Vulkan isn't usable it tries GBM,
  then shared memory. `INKWIRE_CAPTURE=gbm` or `INKWIRE_CAPTURE=shm` forces one.
  With Vulkan capture, a compute shader finds the changed 64x64 tiles and copies
  only those back (69 KiB a frame on average while drawing, not 12 MB), and PyroWave
  encodes lossy regions straight from the GPU image. `INKWIRE_GPU_DIFF=0` and
  `INKWIRE_GPU_ENCODE=0` turn these off. `glslc` rebuilds the shader when
  installed; otherwise the committed SPIR-V is used.

### Sharing the CPU with the painting app

Clip Studio Paint's brush engine is a single thread, so the host keeps out of
its way. Encoding runs in a small pool (2 to 4 threads) at low priority
(SCHED_BATCH, nice +4) that never preempts the app. On hybrid Intel CPUs (12th
gen and later) the pool runs on the E-cores, leaving the P-cores to the app and
the compositor. Strokes of up to 16 tiles are encoded on one thread without
waking the pool, and after a pan search fails on a big brush stroke, the next
few strokes skip it (a pause or a much bigger change, like a canvas pan,
searches again at once). The threads that read the tablet's pen and touch input run
at nice -10, through rtkit when the user can't raise priority directly. The
log's `encoder:` line shows the choice. `encode_threads = N` and
`encode_cpus = auto | all | 16-23` in host.conf (or `--encode-threads`,
`--encode-cpus`) override it.

`cargo test --release brush_stroke_cost -- --ignored --nocapture` measures the
painting path.

## Config file

`~/.config/inkwire/host.conf` holds `key = value` lines (`#` starts a
comment). Besides the settings described above (`position`, `tablet_apps`,
`eraser_button`, `stripe`, `encode_threads`, …), every on/off flag can be
set there, as `on` or `off`:

| Key | Flag | Default |
|---|---|---|
| `half` | `--no-half` = `half = off` | on |
| `dense` | `--no-dense` | on |
| `pyrowave` | `--no-pyrowave` | on |
| `wifi_assist` | `--no-wifi-assist` | on |
| `discovery` | `--no-discovery` | on |
| `input` | `--no-input` | on |
| `tray` | `--no-tray` | on |
| `prompt` | `--no-prompt` | on |
| `tap_click` | `--no-tap-click` | on |
| `cursor` | `--cursor` = `cursor = on` | off |
| `wlr_screencopy` | `--wlr-screencopy` | off |
| `touch_gestures` | `--touch-gestures` | off |
| `once` | `--once` | off |
| `stats` | `--stats` | off |

`tablet_animations = on` (no flag) keeps window animations on the tablet
monitor under Hyprland (see Run). A flag given on the command line wins over the file. The file is read when
the host starts.

## Test without a tablet

```sh
inkwire-sim --size 2200x1440 --dump /tmp/fb.png &
inkwire-host --via tcp --addr 127.0.0.1 --no-input
```

`inkwire-sim` implements the device side of the protocol and writes what it
received to the PNG.
