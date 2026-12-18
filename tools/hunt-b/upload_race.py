"""Two phone uploads that each fit, but not together: does the second get 507?
Usage: python -I upload_race.py <host> <port> <key> <downloads dir>"""
import shutil, socket, sys, time
host, port, key, dl = sys.argv[1], int(sys.argv[2]), sys.argv[3], sys.argv[4]
free = shutil.disk_usage(dl).free
reserve = 512 * 1024 * 1024
L = free - reserve - 64 * 1024 * 1024  # each one alone fits, with 64 MB to spare
print(f"free {free/1e9:.1f} GB; each upload claims {L/1e9:.1f} GB; together {2*L/1e9:.1f} GB")
def start(name):
    s = socket.create_connection((host, port), timeout=3)
    s.sendall(f"PUT /api/upload?name={name} HTTP/1.1\r\nHost: x\r\nX-Trees-Key: {key}\r\nContent-Length: {L}\r\n\r\n".encode() + b"x" * 1024)
    return s
a = start("race-a.bin")
time.sleep(0.5)
b = start("race-b.bin")
for name, s in (("A", a), ("B", b)):
    try:
        r = s.recv(200)
        print(name, "answered at once:", r[:60])
    except socket.timeout:
        print(name, "no answer within 3 s: accepted and waiting for its", f"{L/1e9:.0f} GB body")
for s in (a, b):
    s.close()
time.sleep(1)
import os
print("left in Downloads:", [n for n in os.listdir(dl) if "race" in n or n.endswith(".trees-upload")])
