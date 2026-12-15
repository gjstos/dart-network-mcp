#!/usr/bin/env python3
"""bench.py <dart|rust> <apps> <req/s per app> <body bytes> <seconds>"""
import json, os, subprocess, sys, tempfile, time

impl, apps, rate, body, secs = sys.argv[1], int(sys.argv[2]), float(sys.argv[3]), int(sys.argv[4]), int(sys.argv[5])
here = os.path.dirname(os.path.abspath(__file__))
root = os.path.dirname(here)
tmp = tempfile.mkdtemp(prefix="dnm-bench-")
env = dict(os.environ, DART_NETWORK_MCP_DATA=tmp + "/data", DART_NETWORK_MCP_KEY_FILE=tmp + "/key",
           DART_NETWORK_MCP_IDLE_EXIT_MS="1000")
base = 30000 + (os.getpid() % 1000) * 25
fake = subprocess.Popen([root + "/target/release/fakevm", str(base), str(apps), str(rate), str(body)],
                        stdout=subprocess.PIPE, text=True)
fake.stdout.readline()
exe = os.path.expanduser("~/.local/bin/dart_network_mcp") if impl == "dart" else root + "/target/release/dnm"
srv = subprocess.Popen([exe], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True, env=env)
n = 0
def rpc(m, p=None):
    global n; n += 1
    srv.stdin.write(json.dumps({"jsonrpc": "2.0", "id": n, "method": m, "params": p or {}}) + "\n"); srv.stdin.flush()
    return json.loads(srv.stdout.readline())
def tool(name, a):
    r = rpc("tools/call", {"name": name, "arguments": a})
    return json.loads(r["result"]["content"][0]["text"])
rpc("initialize", {"protocolVersion": "2024-11-05", "capabilities": {}, "clientInfo": {"name": "b", "version": "0"}})
srv.stdin.write(json.dumps({"jsonrpc": "2.0", "method": "notifications/initialized"}) + "\n"); srv.stdin.flush()
uris = []
for i in range(apps):
    r = tool("attach_vm", {"uri": f"ws://127.0.0.1:{base+i}/tok{i}=/ws"})
    if "vmUri" not in r: sys.exit(f"attach failed: {r}")
    uris.append(r["vmUri"])
time.sleep(1.5)
def pids():
    out = [srv.pid]
    try: out.append(json.load(open(tmp + "/data/daemon.json"))["pid"])
    except Exception: pass
    return out
def sample():
    tot_rss, tot_cpu = 0, 0.0
    for p in pids():
        o = subprocess.run(["ps", "-o", "rss=,time=", "-p", str(p)], capture_output=True, text=True).stdout.split()
        if len(o) < 2: continue
        tot_rss += int(o[0]) / 1024
        m, s = o[1].split(":"); tot_cpu += int(m) * 60 + float(s)
    return tot_rss, tot_cpu
t0 = time.time(); _, c0 = sample(); peak = 0.0
while time.time() - t0 < secs:
    time.sleep(1); rss, _ = sample(); peak = max(peak, rss)
rss, c1 = sample(); wall = time.time() - t0
def total_of(u):
    r = tool("list_requests", {"vmUri": u, "limit": 1})
    if "total" not in r: print("list_requests error:", json.dumps(r)[:300], file=sys.stderr); return 0
    return r["total"]
total = sum(total_of(u) for u in uris)
sample_req = tool("list_requests", {"vmUri": uris[0], "limit": 1}).get("requests", [])
got = tool("get_request", {"vmUri": uris[0], "requestId": sample_req[0]["requestId"]}) if sample_req else {}
ok = bool(got.get("request", {}).get("responseBody"))
print(json.dumps({"impl": impl, "apps": apps, "rate": rate, "body": body, "secs": secs,
                  "rss_peak_mb": round(peak, 1), "cpu_pct": round((c1 - c0) / wall * 100, 1),
                  "persisted": total, "expected_approx": int(apps * rate * (secs + 1.5)), "get_request_ok": ok}))
srv.stdin.close()
try: srv.wait(8)
except Exception: srv.kill()
fake.kill()
if impl == "dart":
    try: os.kill(json.load(open(tmp + "/data/daemon.json"))["pid"], 15)
    except Exception: pass
try: print("daemon.log:", open(tmp + "/data/daemon.log").read()[-600:], file=sys.stderr)
except Exception: pass
subprocess.run(["rm", "-rf", tmp])
