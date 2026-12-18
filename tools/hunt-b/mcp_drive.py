"""Drive `trees.exe --mcp` over stdio. Usage: python -I mcp_drive.py <trees.exe> <cases.json> [cfgdir]
cases.json: list of [label, method, params]. Prints label, seconds, reply size, and a preview."""
import json, os, subprocess, sys, time, threading

exe, cases_file = sys.argv[1], sys.argv[2]
env = dict(os.environ)
if len(sys.argv) > 3:
    env["TREES_CONFIG_DIR"] = sys.argv[3]
    env["TOBE_SHARED_DIR"] = sys.argv[3]
cases = json.load(open(cases_file, encoding="utf-8"))
p = subprocess.Popen([exe, "--mcp"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=env)
print("pid", p.pid, flush=True)
lines = []
cv = threading.Condition()
def reader():
    for ln in p.stdout:
        with cv:
            lines.append(ln)
            cv.notify_all()
threading.Thread(target=reader, daemon=True).start()
def send(obj, raw=None, timeout=200):
    data = raw if raw is not None else (json.dumps(obj) + "\n").encode("utf-8")
    t0 = time.time()
    with cv:
        n = len(lines)
    p.stdin.write(data); p.stdin.flush()
    if obj is not None and "id" not in obj:
        time.sleep(0.3)
        with cv:
            return time.time() - t0, None if len(lines) == n else lines[n]
    with cv:
        ok = cv.wait_for(lambda: len(lines) > n, timeout)
        return time.time() - t0, (lines[n] if ok else None)
i = 0
for label, method, params in cases:
    i += 1
    if method == "RAW":
        dt, r = send(None, raw=params.encode("utf-8"), timeout=5)
    elif method == "NOTIFY":
        dt, r = send({"jsonrpc": "2.0", "method": params})
    else:
        msg = {"jsonrpc": "2.0", "id": i, "method": method}
        if params is not None:
            msg["params"] = params
        dt, r = send(msg)
    if r is None:
        print(f"=== {label}: {dt:.2f}s NO REPLY", flush=True)
        continue
    size = len(r)
    try:
        j = json.loads(r)
        if "result" in j and isinstance(j["result"], dict) and "content" in j["result"]:
            txt = j["result"]["content"][0]["text"]
            err = j["result"].get("isError", False)
            prev = txt[:700].replace("\n", "\n    ")
            print(f"=== {label}: {dt:.2f}s {size}B isError={err}\n    {prev}", flush=True)
        else:
            print(f"=== {label}: {dt:.2f}s {size}B {r[:500].decode('utf-8', 'replace')}", flush=True)
    except Exception as e:
        print(f"=== {label}: {dt:.2f}s {size}B unparsable {e}: {r[:300]!r}", flush=True)
p.stdin.close()
try:
    p.wait(10)
except Exception:
    p.kill()
err = p.stderr.read().decode("utf-8", "replace")
print("exit", p.returncode, "stderr:", err[-2000:])
