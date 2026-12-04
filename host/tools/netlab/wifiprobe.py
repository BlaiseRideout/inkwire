"""Raw Wi-Fi jitter over TCP: wifiprobe.py ECHO_ADDR VIA_ADDR SECONDS
Runs an echo/sink/source server bound to wlan0 at ECHO_ADDR, and a client
that reaches it through VIA_ADDR (the relay), so every byte crosses the air
once each way. Phases: idle round trips; with bulk downlink (to wlan0, like
frames to the tablet); with bulk uplink."""
import socket, sys, threading, time, struct
echo_addr, via, secs = sys.argv[1], sys.argv[2], float(sys.argv[3])
eh, ep = echo_addr.rsplit(':', 1); vh, vp = via.rsplit(':', 1)
SO_BINDTODEVICE = 25
l = socket.socket(); l.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
l.setsockopt(socket.SOL_SOCKET, SO_BINDTODEVICE, b'wlan0')
l.bind((eh, int(ep))); l.listen(8)
stats = {}
def server():
    while True:
        c, _ = l.accept(); c.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        def h(c=c):
            kind = c.recv(1)
            try:
                if kind == b'E':
                    while True:
                        d = c.recv(64)
                        if not d: break
                        c.sendall(d)
                elif kind == b'D':  # sink: downlink bulk
                    n = 0; t0 = time.time()
                    while True:
                        d = c.recv(1 << 20)
                        if not d: break
                        n += len(d)
                    stats['down'] = n * 8 / (time.time() - t0) / 1e6
                elif kind == b'U':  # source: uplink bulk
                    buf = b'\0' * (1 << 16); t_end = time.time() + struct.unpack('d', c.recv(8))[0]
                    while time.time() < t_end: c.sendall(buf)
                    c.close()
            except OSError: pass
        threading.Thread(target=h, daemon=True).start()
threading.Thread(target=server, daemon=True).start()
def conn(kind):
    s = socket.create_connection((vh, int(vp))); s.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
    s.sendall(kind); return s
def pct(v, p): v = sorted(v); return v[min(len(v)-1, int(p/100*(len(v)-1)))]
def rtts(label, dur, hz=500):
    e = conn(b'E'); r = []; t_end = time.time() + dur; nxt = time.perf_counter()
    while time.time() < t_end:
        t = time.perf_counter(); e.sendall(b'x' * 32); got = 0
        while got < 32: got += len(e.recv(64))
        r.append((time.perf_counter() - t) * 1e3)
        nxt += 1 / hz; time.sleep(max(0, nxt - time.perf_counter()))
    e.close()
    spikes = sum(1 for x in r if x > 20)
    print(f'{label:>14}: n={len(r)} rtt ms p50 {pct(r,50):.2f} p90 {pct(r,90):.2f} p99 {pct(r,99):.2f} '
          f'p99.9 {pct(r,99.9):.1f} max {max(r):.1f}  >20ms: {spikes} ({spikes*100/len(r):.2f}%)', flush=True)
    return r
out = {'idle': rtts('idle', secs)}
d = conn(b'D'); stop = time.time() + secs + 0.5
def down():
    buf = b'\0' * (1 << 20)
    try:
        while time.time() < stop: d.sendall(buf)
    finally: d.close()
t = threading.Thread(target=down); t.start(); time.sleep(0.5)
out['down'] = rtts('downlink load', secs); t.join(); time.sleep(1)
print(f'  downlink bulk: {stats.get("down", 0):.0f} Mbit/s', flush=True)
u = conn(b'U'); u.sendall(struct.pack('d', secs + 0.5)); n = [0]
def up():
    t0 = time.time()
    while True:
        b = u.recv(1 << 20)
        if not b: break
        n[0] += len(b)
    stats['up'] = n[0] * 8 / (time.time() - t0) / 1e6
t = threading.Thread(target=up); t.start(); time.sleep(0.5)
out['up'] = rtts('uplink load', secs); t.join()
print(f'  uplink bulk: {stats.get("up", 0):.0f} Mbit/s', flush=True)
import json; json.dump(out, open(sys.argv[4] if len(sys.argv) > 4 else 'wifiprobe.json', 'w'))
