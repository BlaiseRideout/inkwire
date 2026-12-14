#!/usr/bin/env bash
# Build and install the Inkwire desktop host for the current user.
#
#   ./install.sh                 build, install to ~/.local, add the menu entry
#   ./install.sh --autostart     ...and launch at login
#   ./install.sh --uinput        ...and give your user access to /dev/uinput (sudo)
#   ./install.sh --usb           ...and let it use tablets in USB accessory mode (sudo)
#   ./install.sh --prefix /usr/local   (needs write access there)
#   ./install.sh --uninstall
set -euo pipefail

prefix="${PREFIX:-$HOME/.local}"
autostart=""
uinput=0
usb=0
uninstall=0
while [ $# -gt 0 ]; do
    case "$1" in
        --prefix) prefix="$2"; shift 2 ;;
        --prefix=*) prefix="${1#*=}"; shift ;;
        --autostart) autostart=on; shift ;;
        --no-autostart) autostart=off; shift ;;
        --uinput) uinput=1; shift ;;
        --usb) usb=1; shift ;;
        --uninstall) uninstall=1; shift ;;
        -h|--help) sed -n '2,10s/^# \{0,1\}//p' "$0"; exit 0 ;;
        *) echo "unknown option: $1 (see --help)" >&2; exit 2 ;;
    esac
done

bin="$prefix/bin/inkwire-host"
desktop="$prefix/share/applications/inkwire.desktop"
cd "$(dirname "$(readlink -f "$0")")"

if [ "$uninstall" = 1 ]; then
    [ -x "$bin" ] && "$bin" --autostart off || true
    rm -f "$bin" "$desktop"
    command -v update-desktop-database >/dev/null && update-desktop-database -q "$prefix/share/applications" || true
    echo "Removed Inkwire from $prefix."
    exit 0
fi

command -v cargo >/dev/null || { echo "cargo not found: install Rust from https://rustup.rs" >&2; exit 1; }
echo "Building inkwire-host…"
cargo build --release --locked --bin inkwire-host

install -Dm755 target/release/inkwire-host "$bin"
# Absolute Exec so the menu entry works even if $prefix/bin isn't on PATH.
mkdir -p "$(dirname "$desktop")"
sed "s|^Exec=.*|Exec=$bin|" data/inkwire.desktop > "$desktop"
chmod 644 "$desktop"
command -v update-desktop-database >/dev/null && update-desktop-database -q "$prefix/share/applications" || true
echo "Installed $bin"
echo "Installed $desktop (Inkwire in your app launcher)"

if [ -n "$autostart" ]; then
    "$bin" --autostart "$autostart"
fi

# A host that is already running keeps the old binary until it restarts.
# Ask it to switch (SIGUSR1): it does so at once if no tablet session is
# active, otherwise when the session ends, so a session is never cut off.
switch_running_host() {
    local pid exe caught n
    for pid in $(pgrep -u "$(id -u)" -x inkwire-host 2>/dev/null); do
        exe=$(readlink "/proc/$pid/exe" 2>/dev/null) || continue
        case "$exe" in *" (deleted)") ;; *) continue ;; esac   # already current
        # Hosts from before this feature don't handle SIGUSR1 (it would
        # kill them, maybe mid-session): only signal one that catches it.
        caught=$(awk '/^SigCgt:/ {print $2}' "/proc/$pid/status" 2>/dev/null)
        if [ -z "$caught" ] || [ $(( 0x$caught & (1 << 9) )) -eq 0 ]; then
            echo "Note: the running Inkwire host is an older version that can't switch by itself."
            echo "      Quit it from the tray and start Inkwire again when no session is active."
            continue
        fi
        kill -USR1 "$pid" 2>/dev/null || continue
        for n in $(seq 50); do
            exe=$(readlink "/proc/$pid/exe" 2>/dev/null) || break
            case "$exe" in *" (deleted)") sleep 0.1 ;; *) break ;; esac
        done
        case "$exe" in
            "") echo "Note: the running Inkwire host exited instead of restarting; start Inkwire again." ;;
            *" (deleted)")
                echo "A tablet session is active, so the running host keeps the old version for now."
                echo "It switches to the new one by itself when the session ends." ;;
            *) echo "Restarted the running Inkwire host on the new version." ;;
        esac
    done
}
command -v pgrep >/dev/null && switch_running_host

if [ "$uinput" = 1 ]; then
    echo 'KERNEL=="uinput", GROUP="input", MODE="0660", OPTIONS+="static_node=uinput"' |
        sudo tee /etc/udev/rules.d/60-inkwire-uinput.rules >/dev/null
    sudo install -Dm644 data/90-inkwire-input.rules /etc/udev/rules.d/90-inkwire-input.rules
    sudo usermod -aG input "$USER"
    sudo udevadm control --reload && sudo udevadm trigger
    echo "Gave $USER access to /dev/uinput. Log out and back in for it to apply."
elif [ ! -w /dev/uinput ]; then
    echo "Note: you can't write /dev/uinput yet, so pen and touch won't work. Run: $0 --uinput"
elif ! cmp -s data/90-inkwire-input.rules /etc/udev/rules.d/90-inkwire-input.rules; then
    echo "Note: touch is dropped while the pen hovers until the input udev rule is installed. Run: $0 --uinput"
fi

if [ "$usb" = 1 ]; then
    sudo install -Dm644 data/60-inkwire-usb.rules /etc/udev/rules.d/60-inkwire-usb.rules
    sudo udevadm control --reload && sudo udevadm trigger --subsystem-match=usb
    echo "Installed the USB accessory udev rule. Replug the tablet."
elif [ ! -e /etc/udev/rules.d/60-inkwire-usb.rules ]; then
    echo "Note: for USB accessory mode (faster, no USB debugging needed), run: $0 --usb"
fi

command -v adb >/dev/null || echo "Note: adb not found. Install android-tools (adb) to connect over USB."
case ":$PATH:" in
    *":$prefix/bin:"*) ;;
    *) echo "Note: $prefix/bin is not on your PATH (the menu entry works anyway)." ;;
esac
