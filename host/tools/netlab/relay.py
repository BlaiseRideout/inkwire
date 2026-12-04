"""Temporary TCP relay for Inkwire Wi-Fi tests (run on another LAN machine).
   relay.py PORT=HOST:PORT ...   static forward
   relay.py PORT=dynamic         client's first line is "host:port\n"
Exits after --ttl seconds (default 4 h) so nothing is left running.
Socket buffers are kept small (--buf, default 64 KiB each way), so the relay
doesn't absorb megabytes the far end hasn't received: the host's sender
must see the Wi-Fi link's pace, as it would talking to the tablet directly."""
import socket, sys, threading, time, os
def pipe(a, b):
    try:
        while True:
            d = a.recv(16384)
            if not d: break
            b.sendall(d)
    except OSError: pass
    for s in (a, b):
        try: s.shutdown(socket.SHUT_RDWR)
        except OSError: pass
def line(s):
    out = b''
    while not out.endswith(b'\n') and len(out) < 256:
        c = s.recv(1)
        if not c: raise OSError('closed')
        out += c
    return out.decode().strip()
def serve(port, target):
    l = socket.socket(); l.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    l.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, buf)  # inherited by accepted sockets
    l.bind(('0.0.0.0', port)); l.listen(16)
    while True:
        c, peer = l.accept()
        def go(c=c, peer=peer):
            try:
                t = line(c) if target == 'dynamic' else target
                h, p = t.rsplit(':', 1)
                u = socket.socket()
                u.setsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF, buf)
                u.settimeout(5); u.connect((h, int(p))); u.settimeout(None)
                c.setsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF, buf)
                u.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, buf)
                for s in (c, u): s.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
                print(f'{port}: {peer[0]} -> {t}', flush=True)
                threading.Thread(target=pipe, args=(c, u), daemon=True).start()
                pipe(u, c)
            except OSError as e:
                print(f'{port}: {e}', flush=True); c.close()
        threading.Thread(target=go, daemon=True).start()
ttl = 4 * 3600
buf = 64 * 1024
args = [a for a in sys.argv[1:] if not a.startswith('--')]
for a in sys.argv[1:]:
    if a.startswith('--ttl='): ttl = int(a[6:])
    if a.startswith('--buf='): buf = int(a[6:])
for a in args:
    p, t = a.split('=', 1)
    threading.Thread(target=serve, args=(int(p), t), daemon=True).start()
print('relay up', args, 'pid', os.getpid(), flush=True)
time.sleep(ttl)
