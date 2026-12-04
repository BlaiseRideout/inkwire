import socket, sys, time
# Alternate play/pause on an mpv IPC socket: play ON s, pause OFF s.
sock, on, off = sys.argv[1], float(sys.argv[2]), float(sys.argv[3])
time.sleep(2)
def cmd(p):
    s = socket.socket(socket.AF_UNIX); s.connect(sock)
    s.send(('{"command":["set_property","pause",%s]}\n' % p).encode()); s.close()
while True:
    time.sleep(on); cmd("true"); time.sleep(off); cmd("false")
