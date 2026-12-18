import json, os, subprocess, sys, time
exe = r"F:\dev\trees-hunt-b-target\release\trees.exe"
env = dict(os.environ, TREES_CONFIG_DIR=r"F:\dev\scratch\hunt-b-mcpcfg", TOBE_SHARED_DIR=r"F:\dev\scratch\hunt-b-mcpcfg")
tool = sys.argv[1]
for remaining in [int(x) for x in sys.argv[2:]]:
    p = r"F:\dev\scratch\hunt-b-files\deep" + "".join(f"\\d{i}" for i in range(400 - remaining))
    args = {"path": p, "depth": 2, "format": "text", "rescan": True}
    if tool == "compression_estimate":
        args = {"paths": [p], "format": "text"}
    req = json.dumps({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": tool, "arguments": args}}) + "\n"
    t0 = time.time()
    r = subprocess.run([exe, "--mcp"], input=req.encode(), capture_output=True, env=env, timeout=600)
    print(f"{tool} {remaining} levels below: exit {r.returncode:#x} reply={b'result' in r.stdout} {time.time()-t0:.1f}s {r.stderr.decode(errors='replace').strip()[:80]}", flush=True)
