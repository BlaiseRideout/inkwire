import socket, threading, time, sys, statistics as st
# Server: sink bulk on conn 1, echo on conn 2.
port_up = int(sys.argv[1]); port_emu = int(sys.argv[2]); secs = float(sys.argv[3])
ls = socket.socket(); ls.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1); ls.bind(("127.0.0.1", port_up)); ls.listen()
def serve():
    while True:
        c,_ = ls.accept(); c.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        kind = c.recv(1)
        def run(c=c, kind=kind):
            if kind == b"B":
                n=0; t0=time.time()
                while True:
                    d=c.recv(1<<20)
                    if not d: break
                    n+=len(d)
                print(f"bulk: {n*8/(time.time()-t0)/1e6:.0f} Mbit/s", flush=True)
            else:
                while True:
                    d=c.recv(64)
                    if not d: break
                    c.sendall(d)
        threading.Thread(target=run, daemon=True).start()
threading.Thread(target=serve, daemon=True).start()
def rtts(n, label):
    e=socket.create_connection(("127.0.0.1",port_emu)); e.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1); e.sendall(b"E")
    r=[]
    for i in range(n):
        t=time.perf_counter(); e.sendall(b"x"*32); e.recv(64); r.append((time.perf_counter()-t)*1e3); time.sleep(0.002)
    r.sort(); print(f"{label}: rtt p50 {r[len(r)//2]:.2f} p99 {r[int(len(r)*.99)]:.2f} max {r[-1]:.2f} ms", flush=True)
rtts(300, "idle")
b=socket.create_connection(("127.0.0.1",port_emu)); b.sendall(b"B")
stop=time.time()+secs
def bulk():
    buf=b"\0"*(1<<20)
    while time.time()<stop: b.sendall(buf)
    b.close()
t=threading.Thread(target=bulk); t.start(); time.sleep(0.3)
rtts(300, "under bulk load")
t.join(); time.sleep(0.5)
