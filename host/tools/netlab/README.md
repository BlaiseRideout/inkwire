# netlab: link tests without the tablet

Runs the real host against `inkwire-sim` inside a private headless Sway (your
desktop's outputs are never touched: `--no-input`, `--no-discovery`), over
emulated USB 2.0 (`inkwire-linkemu --adb`, so the host takes it for USB),
emulated Wi-Fi, or real Wi-Fi through this machine's wlan0.

    cargo build --release --bins
    tools/netlab/run.sh NAME usb|wifi|usb+wifi video|scroll|bursty|idle SECONDS
    python3 tools/netlab/analyze.py /tmp/inkwire-netlab/NAME --rate 300

Env: `USB_EVENTS="6:cut,12:restore"` (cable pull; also `freeze`/`thaw`),
`SIM_ARGS="--pen-hz 240"` (`--no-late-stripes`: drop late striped parts like
an older tablet), `USB_PROF`/`WIFI_PROF` (linkemu options), `REAL_WIFI=1`,
`BURST="0.05 0.5"` (`bursty`: seconds of video, then of still picture).

Real Wi-Fi: traffic between two of this machine's own addresses never leaves
it, so a relay on another wired LAN machine sends it over the air once each way:

    scp relay.py uhnet: && ssh uhnet python3 relay.py 47930=WLAN_IP:47901 47931=dynamic 47932=WLAN_IP:47940 47933=WLAN_IP:47820
    python3 wifiprobe.py WLAN_IP:47940 192.168.0.4:47932 30   # raw TCP jitter, idle/down/up load

With wired and Wi-Fi on the same subnet, Linux answers ARP for the Wi-Fi
address on the wired port too, so the relay's traffic would skip the air.
After each reboot: `sudo sysctl -w net.ipv4.conf.all.arp_ignore=1
net.ipv4.conf.all.arp_announce=2`. A firewall must let the relay machine in
(`sudo ufw allow from 192.168.0.4`). `AUX_BLOCKED=1` tests a host whose
firewall blocks the tablet: the host dials the sim through port 47933.
