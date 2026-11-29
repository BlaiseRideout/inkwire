# inkwire-host

Linux side of Inkwire: creates a virtual monitor sized for the tablet,
streams it to the Android app, and turns pen/touch from the tablet into
virtual input devices. Works on **Hyprland** and **Sway** (wlroots).

## Build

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

The host finds `libpyrowave-shared.so.1` via the normal library path (add
`$HOME/.local/lib` to `LD_LIBRARY_PATH`), or pass `--pyrowave-lib PATH`.
Encoding needs a Vulkan 1.3 GPU (any recent NVIDIA/AMD/Intel driver).

### Input permissions

The host creates uinput devices, so your user needs write access to
`/dev/uinput`:

```sh
echo 'KERNEL=="uinput", GROUP="input", MODE="0660", OPTIONS+="static_node=uinput"' | sudo tee /etc/udev/rules.d/60-inkwire-uinput.rules
sudo usermod -aG input $USER   # then log out and back in
sudo udevadm control --reload && sudo udevadm trigger
```

## Run

Plug in the tablet with USB debugging enabled, open the Inkwire app, then:

```sh
inkwire-host                         # adb over USB, tablet's native size and refresh
inkwire-host --pan space --redo ctrl+y   # Clip Studio Paint style gestures
inkwire-host --via tcp --addr 192.168.1.50   # Wi-Fi
inkwire-host --help
```

The virtual monitor appears to the right of your other monitors (`--position X,Y`
to change) and is removed when the host exits.

Hyprland: the monitor is `INKWIRE-1`; you can add rules for it in
`hyprland.conf` (e.g. `workspace = 9, monitor:INKWIRE-1`). The pen, touch and
pointer devices are mapped to it automatically (`device[inkwire-pen]:output`).

## Disconnects, sleep and ending a session

- **Tray icon** (StatusNotifierItem: Waybar's `tray` module, KDE, GNOME with
  AppIndicator). It shows the link and offers *End session…* and
  *Quit Inkwire…*, each behind a confirmation submenu. `--no-tray` disables it.
- **Unplugging / dropping Wi-Fi.** Either side drops a link after 3 s without
  data (pings go every second). The host keeps the virtual monitor and windows
  for 30 s and reconnects over whatever link is left (USB first, then the
  tablet's Wi-Fi addresses), resuming the same session.
- **Replugging.** While on Wi-Fi the host checks `adb get-state` every 2 s and
  moves the session back to USB as soon as the tablet is plugged in.
- **Tablet sleep.** Frames pause; if the link drops while the tablet sleeps, the
  monitor is kept for 10 minutes.
- **Desktop suspend.** The host takes a logind delay inhibitor, tells the
  tablet (BYE 4), and reconnects after resume.
- **Ending on purpose** (tray, the tablet's end gesture, or Ctrl+C) removes the
  monitor right away.

## Test without a tablet

```sh
inkwire-sim --size 2200x1440 --dump /tmp/fb.png &
inkwire-host --via tcp --addr 127.0.0.1 --no-input
```

`inkwire-sim` implements the device side of the protocol and writes what it
received to the PNG.
