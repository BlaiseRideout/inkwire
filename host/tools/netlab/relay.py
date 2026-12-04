"""Temporary TCP relay for Inkwire Wi-Fi tests (run on another LAN machine).
   relay.py PORT=HOST:PORT ...   static forward
   relay.py PORT=dynamic         client's first line is "host:port\n"
Exits after --ttl seconds (default 4 h) so nothing is left running."""
import socket, sys, threading, time, os
def pipe(a, b):
    try:
        while True:
            d = a.recv(1 << 16)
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
    l.bind(('0.0.0.0', port)); l.listen(16)
    while True:
        c, peer = l.accept()
        def go(c=c, peer=peer):
            try:
                t = line(c) if target == 'dynamic' else target
                h, p = t.rsplit(':', 1)
                u = socket.create_connection((h, int(p)), timeout=5); u.settimeout(None)
                for s in (c, u): s.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
                print(f'{port}: {peer[0]} -> {t}', flush=True)
                threading.Thread(target=pipe, args=(c, u), daemon=True).start()
                pipe(u, c)
            except OSError as e:
                print(f'{port}: {e}', flush=True); c.close()
        threading.Thread(target=go, daemon=True).start()
ttl = 4 * 3600
args = [a for a in sys.argv[1:] if not a.startswith('--ttl=')]
for a in sys.argv[1:]:
    if a.startswith('--ttl='): ttl = int(a[6:])
for a in args:
    p, t = a.split('=', 1)
    threading.Thread(target=serve, args=(int(p), t), daemon=True).start()
print('relay up', args, 'pid', os.getpid(), flush=True)
time.sleep(ttl)
