"""Probe a running trees share server. Usage: python -I share_probe.py <host> <port> <key> <token-or-> [phase]"""
import socket, sys, time, json, threading

host, port, key, token = sys.argv[1], int(sys.argv[2]), sys.argv[3], sys.argv[4]
phase = sys.argv[5] if len(sys.argv) > 5 else "basic"

def raw(req: bytes, timeout=8, read_all=True):
    s = socket.create_connection((host, port), timeout=timeout)
    s.sendall(req)
    data = b""
    t0 = time.time()
    try:
        while True:
            b = s.recv(65536)
            if not b:
                break
            data += b
            if not read_all and b"\r\n\r\n" in data:
                break
    except socket.timeout:
        data += b"<<timeout>>"
    s.close()
    return data, time.time() - t0

def get(path, headers=None, method="GET", body=b"", show=300):
    h = {"Host": f"{host}:{port}", "Connection": "close"}
    h.update(headers or {})
    if body or method in ("PUT", "POST"):
        h.setdefault("Content-Length", str(len(body)))
    req = f"{method} {path} HTTP/1.1\r\n" + "".join(f"{k}: {v}\r\n" for k, v in h.items()) + "\r\n"
    data, dt = raw(req.encode("latin-1") + body)
    head, _, rest = data.partition(b"\r\n\r\n")
    status = head.split(b"\r\n")[0].decode("latin-1", "replace")
    hdrs = {}
    for line in head.split(b"\r\n")[1:]:
        k, _, v = line.decode("latin-1").partition(":")
        hdrs[k.strip().lower()] = v.strip()
    print(f"{method} {path[:90]} {dict((k, v) for k, v in (headers or {}).items() if k != 'X-Trees-Key')} -> {status} len={len(rest)} {dt:.2f}s "
          f"CR={hdrs.get('content-range')} CL={hdrs.get('content-length')} {rest[:show]!r}", flush=True)
    return status, hdrs, rest

K = {"X-Trees-Key": key}
if phase == "basic":
    get("/api/info", K)
    get("/api/links", K)
    if token != "-":
        f = f"/s/{token}/file"
        get(f"/s/{token}", show=120)
        st, h, body = get(f, show=0)
        n = len(body)
        print("full length", n)
        for r in ["bytes=0-9", "bytes=-5", f"bytes={n-1}-", f"bytes={n}-", f"bytes={n+100}-{n+200}", "bytes=5-2", "bytes=0-1,4-6", "bytes=0-9,5-15",
                  "bytes=-0", f"bytes=-{n*10}", "bytes= 3 - 4 ", "bytes=0-18446744073709551615", "bytes=18446744073709551615-", "bytes=99999999999999999999999-",
                  "items=0-1", "bytes=abc", "bytes=1-1"]:
            get(f, {"Range": r}, show=40)
        get(f, method="HEAD", show=40)
        get(f, {"Range": "bytes=0-9"}, method="HEAD", show=40)
        get(f, method="POST", show=40)
        get(f, method="DELETE", show=40)
        get(f"/s/{token}/file/extra", show=60)
        get(f"/s/{token}/", show=60)
        get(f"/s/{token.upper()}/file", show=60)
        get(f"/s/{token}/file?x=../../etc", show=10)
elif phase == "traversal":
    for p in ["/s/../share_links.json", "/s/..%2f..%2fsettings.json/file", "/s/%2e%2e/%2e%2e/file", "/s/..\\..\\settings.json/file",
              "/s/C:\\Windows\\win.ini/file", "/s/C:/Windows/win.ini/file", "/../../Windows/win.ini", "/%2e%2e/%2e%2e/Windows/win.ini",
              "/s/%00/file", "//etc/passwd", "/api/../api/info", "/API/INFO", "/api/info/", "/api/info%00", "/phone/../api/links"]:
        get(p, show=80)
elif phase == "lockout":
    # Concurrent wrong keys: does the 8-strike lockout hold when tries arrive together?
    results = []
    def one(i):
        st, h, b = get("/api/info", {"X-Trees-Key": "WRONGKEY%02d" % i}, show=0)
        results.append(st)
    ts = [threading.Thread(target=one, args=(i,)) for i in range(int(sys.argv[6]) if len(sys.argv) > 6 else 60)]
    t0 = time.time()
    for t in ts: t.start()
    for t in ts: t.join()
    from collections import Counter
    print("concurrent wrong keys:", Counter(results), f"{time.time()-t0:.1f}s")
    get("/api/info", K)
elif phase == "headers":
    # Huge header, many headers, long URL, slowloris-ish
    get("/api/info", {"X-Big": "A" * 200_000, **K}, show=80)
    get("/api/info", {**{f"X-H{i}": "v" for i in range(5000)}, **K}, show=80)
    get("/s/" + "a" * 100_000, show=80)
    # a connection that sends nothing: does the server hold a thread forever?
    socks = []
    for i in range(int(sys.argv[6]) if len(sys.argv) > 6 else 200):
        try:
            s = socket.create_connection((host, port), timeout=5)
            s.sendall(b"GET /api/info HTTP/1.1\r\nHost: x\r\n")  # never finishes
            socks.append(s)
        except Exception as e:
            print("open failed at", i, e); break
    print("idle half-open connections held:", len(socks))
    t0 = time.time()
    get("/api/info", K, show=60)
    print(f"real request while {len(socks)} idle connections are held: {time.time()-t0:.2f}s")
    for s in socks: s.close()
elif phase == "upload":
    for name in ["../../evil.txt", "..%5C..%5Cevil2.txt", "C%3A%5CWindows%5Cevil3.txt", "CON", "a%00b.txt", "%2e%2e", "", "con.txt", "x" * 400 + ".txt",
                 "trail.%20.%20", "desktop.ini", "evil.lnk", "NUL.tar.gz", "COM%C2%B9.txt", "LPT%C2%B2", "%E2%80%AEtxt.exe", ".trees-upload", "a.trees-part"]:
        get(f"/api/upload?name={name}", K, method="PUT", body=b"hello", show=200)
    # chunked (no length)
    data, dt = raw(f"PUT /api/upload?name=chunk.txt HTTP/1.1\r\nHost: x\r\nX-Trees-Key: {key}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n5\r\nhello\r\n0\r\n\r\n".encode())
    print("chunked:", data[:300])
    # length lies: claims more than sent, then closes
    s = socket.create_connection((host, port), timeout=10)
    s.sendall(f"PUT /api/upload?name=short.txt HTTP/1.1\r\nHost: x\r\nX-Trees-Key: {key}\r\nContent-Length: 1000000\r\n\r\n".encode() + b"x" * 1000)
    s.shutdown(socket.SHUT_WR)
    print("short body:", s.recv(4096)[:300]); s.close()
    # huge claimed length (more than the disk)
    get("/api/upload?name=huge.bin", {**K, "Content-Length": str(10**15)}, method="PUT", body=b"", show=200)
elif phase == "offer":
    tok = "0123456789abcdef0123456789abcdef"
    me = sys.argv[6]
    for body in [{"from": "x", "name": "a.txt", "size": 5, "url": f"http://{me}:47640/s/{tok}/file"},
                 {"from": "\u202eevil", "name": "../../a.txt", "size": 10**15, "url": f"http://{me}:1/s/{tok}/file"},
                 {"from": "x", "name": "b.txt", "size": -1, "url": f"http://{me}:47640/s/{tok}/file"},
                 {"from": "x", "name": "c.txt", "size": 5, "url": f"http://8.8.8.8:47640/s/{tok}/file"},
                 {"from": "x", "name": "d.txt", "size": 5, "url": f"http://{me}:47640/s/{tok}/file#frag"}]:
        get("/api/offer", {**K, "Content-Type": "application/json"}, method="POST", body=json.dumps(body).encode(), show=200)
