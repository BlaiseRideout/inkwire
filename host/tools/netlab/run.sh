#!/bin/bash
# One measured run: private headless Sway + host + sim + emulated/real links.
#
#   run.sh NAME MODE WORKLOAD SECONDS [extra host args...]
#
# MODE:
#   usb        primary over emulated USB 2.0 (fake adb), no Wi-Fi assist
#   wifi       primary over Wi-Fi only (emulated, or real with REAL_WIFI=1)
#   usb+wifi   USB 2.0 primary + Wi-Fi assist
# Env:
#   USB_EVENTS   linkemu events for the USB link, e.g. "8:cut,16:restore"
#   WIFI_PROF    linkemu options for emulated Wi-Fi (default --profile wifi)
#   USB_PROF     linkemu options for USB (default --profile usb2)
#   REAL_WIFI=1  Wi-Fi via the relay on uhnet and this machine's wlan0
#   SIM_ARGS     extra sim args
#   AUX_BLOCKED=1  the sim never connects to the host for Wi-Fi assist (as if
#                the host's firewall dropped it); the host has to dial the
#                sim's Wi-Fi listener instead (usb+wifi only)
set -u
NAME=$1 MODE=$2 WORKLOAD=$3 SECS=$4; shift 4
SP=$(cd "$(dirname "$0")" && pwd)
BIN=$SP/../../target/release
WORK=${NETLAB_OUT:-/tmp/inkwire-netlab}
OUT=$WORK/$NAME; rm -rf "$OUT"; mkdir -p "$OUT"
# Test clip: 40 s mandelbrot zoom (smooth, video-like, too big for lossless on USB 2.0).
[ -f $WORK/video.mkv ] || ffmpeg -hide_banner -loglevel error -y -f lavfi -i "mandelbrot=s=1100x720:rate=30:end_pts=1e9" -t 40 -c:v libx264 -preset veryfast -crf 14 -pix_fmt yuv420p $WORK/video.mkv
# Private config too: the host must not pick up (or change) your tray settings.
export XDG_CONFIG_HOME=$WORK/config; mkdir -p $XDG_CONFIG_HOME
export XDG_RUNTIME_DIR=$WORK/rt WLR_BACKENDS=headless WLR_LIBINPUT_NO_DEVICES=1 WLR_RENDERER=pixman
unset HYPRLAND_INSTANCE_SIGNATURE SWAYSOCK WAYLAND_DISPLAY
mkdir -p $XDG_RUNTIME_DIR; chmod 700 $XDG_RUNTIME_DIR
PIDS=()
cleanup() { for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null; done; wait 2>/dev/null; }
trap cleanup EXIT

rm -f $XDG_RUNTIME_DIR/sway-ipc.*
sway -c $SP/sway.conf >"$OUT/sway.log" 2>&1 & PIDS+=($!)
for i in $(seq 50); do S=$(ls $XDG_RUNTIME_DIR/sway-ipc.*.sock 2>/dev/null | tail -1); [ -n "$S" ] && break; sleep 0.1; done
export SWAYSOCK=$S
export WAYLAND_DISPLAY=$(cd $XDG_RUNTIME_DIR && ls | grep -E '^wayland-[0-9]+$' | sort | tail -1)

USB_PROF=${USB_PROF:---profile usb2}
WIFI_PROF=${WIFI_PROF:---profile wifi}
SIM=(--listen 127.0.0.1:47901 --csv "$OUT/sim.csv" --dump "$OUT/tablet.png" ${SIM_ARGS:-})
HOST=(--no-input --no-discovery --no-tray --once --stats)
if [ "${REAL_WIFI:-0}" = 1 ]; then
  WLAN_IP=$(ip -4 -br addr show wlan0 | awk '{print $3}' | cut -d/ -f1)
  ETH_IP=$(ip -4 -br addr show enp4s0 | awk '{print $3}' | cut -d/ -f1)
  [ -n "$WLAN_IP" ] || { echo "wlan0 has no address"; exit 1; }
  # relay.py on uhnet: 47930 -> $WLAN_IP:47901 (primary), 47931 dynamic (aux)
  RELAY=192.168.0.4:47930; RELAY_AUX=192.168.0.4:47931
fi

case $MODE in
  usb|usb+wifi)
    $BIN/inkwire-linkemu --adb 127.0.0.1:5038 --to 127.0.0.1:47901 $USB_PROF --events "${USB_EVENTS:-}" --stats >"$OUT/usb.log" 2>&1 & PIDS+=($!)
    export ADB_SERVER_SOCKET=tcp:127.0.0.1:5038
    HOST+=(--via adb)
    if [ $MODE = usb+wifi ]; then
      if [ "${REAL_WIFI:-0}" = 1 ]; then
        if [ "${AUX_BLOCKED:-0}" = 1 ]; then
          # host → wire → uhnet relay (47933) → AP → air → wlan0 → sim
          SIM+=(--wifi-addr 192.168.0.4:47933 --wifi-listen $WLAN_IP:47820 --aux-blocked --bind-dev wlan0)
        else
          SIM+=(--wifi-addr $WLAN_IP:47820 --aux-via $RELAY_AUX --aux-host $ETH_IP --bind-dev wlan0)
        fi
      else
        $BIN/inkwire-linkemu --listen 127.0.0.1:47911 --dynamic $WIFI_PROF --events "${WIFI_EVENTS:-}" --stats >"$OUT/wifi.log" 2>&1 & PIDS+=($!)
        # Not loopback: the host offers only addresses it could reach a tablet on.
        ETH_IP=$(ip -4 -br addr show enp4s0 | awk '{print $3}' | cut -d/ -f1)
        if [ "${AUX_BLOCKED:-0}" = 1 ]; then
          # The host dials the sim through emulated Wi-Fi.
          $BIN/inkwire-linkemu --listen $ETH_IP:47913 --to 127.0.0.1:47820 $WIFI_PROF --stats >"$OUT/wifi-in.log" 2>&1 & PIDS+=($!)
          SIM+=(--wifi-addr $ETH_IP:47913 --wifi-listen 127.0.0.1:47820 --aux-blocked)
        else
          SIM+=(--wifi-addr $ETH_IP:47820 --aux-via 127.0.0.1:47911)
        fi
      fi
    else
      HOST+=(--no-wifi-assist)
    fi
    ;;
  wifi)
    if [ "${REAL_WIFI:-0}" = 1 ]; then
      # host → wire → uhnet relay → AP → air → wlan0 → sim
      SIM=(--listen $WLAN_IP:47901 --bind-dev wlan0 --csv "$OUT/sim.csv" --dump "$OUT/tablet.png" ${SIM_ARGS:-})
      HOST+=(--via tcp --addr $RELAY)
      echo "relay must forward to $WLAN_IP:47901"
    else
      $BIN/inkwire-linkemu --listen 127.0.0.1:47912 --to 127.0.0.1:47901 $WIFI_PROF --stats >"$OUT/wifi.log" 2>&1 & PIDS+=($!)
      HOST+=(--via tcp --addr 127.0.0.1:47912)
    fi
    ;;
esac

$BIN/inkwire-sim "${SIM[@]}" >"$OUT/sim.log" 2>&1 & PIDS+=($!)
sleep 0.3
$BIN/inkwire-host "${HOST[@]}" "$@" >"$OUT/host.log" 2>&1 & HOSTPID=$!; PIDS+=($HOSTPID)
for i in $(seq 100); do swaymsg -t get_outputs 2>/dev/null | grep -q HEADLESS-2 && break; sleep 0.1; done
swaymsg 'focus output HEADLESS-2' >/dev/null
case $WORKLOAD in
  scroll) swaymsg "exec foot -o font=monospace:size=12 sh -c 'i=0; while true; do i=\$((i+1)); echo \"\$i \$(date +%N) the quick brown fox jumps over the lazy dog 0123456789\"; done'" >/dev/null ;;
  video)  swaymsg "exec mpv --vo=wlshm --hwdec=no --fs --loop --no-audio --really-quiet --input-ipc-server=$WORK/mpv.sock $WORK/video.mkv" >/dev/null ;;
  # Video for 3 s, then a still picture for 3 s, repeated: how fast quality
  # settles. BURST="ON OFF" changes the seconds (e.g. "0.1 0.4": big changes
  # followed by a still screen, so a missed part isn't hidden by the next frame).
  bursty) swaymsg "exec mpv --vo=wlshm --hwdec=no --fs --loop --no-audio --really-quiet --input-ipc-server=$WORK/mpv.sock $WORK/video.mkv" >/dev/null
          python3 -I $SP/mpvpause.py $WORK/mpv.sock ${BURST:-3 3} & PIDS+=($!) ;;
  idle) ;;
esac
sleep "$SECS"
# Settle, then check the tablet's picture against the screen: pause any
# video, give lost or missed areas time to be re-sent, and compare.
kill %python3 2>/dev/null; pkill -f "mpvpause.py $WORK" 2>/dev/null
[ -S $WORK/mpv.sock ] && python3 -I -c "import socket;s=socket.socket(socket.AF_UNIX);s.connect('$WORK/mpv.sock');s.send(b'{\"command\":[\"set_property\",\"pause\",true]}\n')" 2>/dev/null
sleep 2
grim -o HEADLESS-2 "$OUT/screen.png" 2>/dev/null
kill -INT $HOSTPID 2>/dev/null
sleep 1.5
swaymsg exit >/dev/null 2>&1
