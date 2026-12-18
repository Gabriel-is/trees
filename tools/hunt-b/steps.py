import os, subprocess, sys
exe = r"F:\dev\trees-hunt-b-target\release\build\trees/d2ca15bfc87bf565\out\trees-d2ca15bfc87bf565.exe"
for step, depth in [(s, int(d)) for s, d in (a.split(":") for a in sys.argv[1:])]:
    env = dict(os.environ, HUNT_B_STEP=step, HUNT_B_DEPTH=str(depth), TREES_CONFIG_DIR=r"F:\dev\scratch\hunt-b-mcpcfg")
    test = "hunt_b_deep_steps_on_a_small_stack" if step != "flow" else "hunt_b_flow_deep_chain_on_a_small_stack"
    r = subprocess.run([exe, test, "--exact" if False else "--nocapture", "--test-threads=1"], env=env, capture_output=True, timeout=600)
    out = (r.stdout + r.stderr).decode(errors="replace")
    verdict = "OVERFLOW" if r.returncode == 0xC00000FD or "overflowed" in out else ("ok" if r.returncode == 0 else f"exit {r.returncode:#x}")
    print(f"{step} depth {depth}: {verdict}", flush=True)
