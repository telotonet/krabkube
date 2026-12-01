#!/usr/bin/env python3
import json, os, ssl, sys, threading, time, urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

PORT = int(os.environ.get("DASH_PORT", "18080"))
CG = os.environ.get("KRAB_CGROUP", "/sys/fs/cgroup/krab")
API = os.environ.get("KRAB_API", "https://127.0.0.1:16410")
PKI = os.environ.get("KRAB_PKI", "")
NODE = os.environ.get("KRAB_NODE", "")
UNIT = os.environ.get("KRAB_UNIT", "/sys/fs/cgroup/system.slice/krab-test-agent.service")
KEEP = 720
STEP = 5

lock = threading.Lock()
history = []
pods_api = {"at": 0, "items": {}, "ok": False}
prev = {}


def rd(p, default=""):
    try:
        with open(p) as f:
            return f.read()
    except OSError:
        return default


def ints(p):
    out = {}
    for line in rd(p).splitlines():
        k, _, v = line.partition(" ")
        if v.strip().lstrip("-").isdigit():
            out[k] = int(v)
    return out


def cpu_times():
    f = rd("/proc/stat").splitlines()[0].split()[1:]
    v = list(map(int, f))
    return sum(v), v[3] + v[4]


def meminfo():
    m = {}
    for line in rd("/proc/meminfo").splitlines():
        k, _, v = line.partition(":")
        m[k] = int(v.split()[0]) * 1024
    return m


def net_bytes():
    rx = tx = 0
    for line in rd("/proc/net/dev").splitlines()[2:]:
        name, _, rest = line.partition(":")
        if name.strip() == "lo":
            continue
        c = rest.split()
        rx += int(c[0])
        tx += int(c[8])
    return rx, tx


def disk():
    s = os.statvfs("/")
    return s.f_blocks * s.f_frsize, (s.f_blocks - s.f_bfree) * s.f_frsize


def proc_top(n=8):
    out = []
    for pid in os.listdir("/proc"):
        if not pid.isdigit():
            continue
        st = rd(f"/proc/{pid}/status")
        if not st:
            continue
        name = rss = None
        for line in st.splitlines():
            if line.startswith("Name:"):
                name = line.split()[1]
            elif line.startswith("VmRSS:"):
                rss = int(line.split()[1]) * 1024
        if rss:
            out.append({"pid": int(pid), "name": name, "rss": rss})
    out.sort(key=lambda x: -x["rss"])
    return out[:n]


def fetch_pods():
    if not PKI or not NODE:
        return
    try:
        ctx = ssl.create_default_context()
        ctx.check_hostname = False
        ctx.verify_mode = ssl.CERT_NONE
        ctx.load_cert_chain(f"{PKI}/client.crt", f"{PKI}/client.key")
        url = f"{API}/api/v1/pods?fieldSelector=spec.nodeName%3D{NODE}"
        with urllib.request.urlopen(url, context=ctx, timeout=4) as r:
            data = json.load(r)
        items = {}
        for p in data.get("items", []):
            m = p["metadata"]
            cs = p.get("status", {}).get("containerStatuses", [])
            items[f"{m['namespace']}_{m['name']}"] = {
                "phase": p.get("status", {}).get("phase", ""),
                "ready": sum(1 for c in cs if c.get("ready")),
                "total": len(p["spec"].get("containers", [])),
                "restarts": sum(c.get("restartCount", 0) for c in cs),
                "ip": p.get("status", {}).get("podIP", ""),
                "reason": next(
                    (
                        (c.get("state", {}).get("waiting") or c.get("state", {}).get("terminated") or {}).get("reason", "")
                        for c in cs
                        if not c.get("ready")
                    ),
                    "",
                ),
            }
        pods_api.update(at=time.time(), items=items, ok=True)
    except Exception:
        pods_api["ok"] = False


def pod_stats(now):
    out = []
    try:
        names = [d for d in os.listdir(CG) if os.path.isdir(f"{CG}/{d}")]
    except OSError:
        return out
    for d in names:
        base = f"{CG}/{d}"
        mem = int(rd(f"{base}/memory.current", "0") or 0)
        mx = rd(f"{base}/memory.max", "max").strip()
        if mx == "max":
            subs = [
                rd(f"{base}/{c}/memory.max", "max").strip()
                for c in os.listdir(base)
                if os.path.isdir(f"{base}/{c}")
            ]
            if subs and all(x.isdigit() for x in subs):
                mx = str(sum(map(int, subs)))
        cpu = ints(f"{base}/cpu.stat").get("usage_usec", 0)
        ev = ints(f"{base}/memory.events")
        pids = int(rd(f"{base}/pids.current", "0") or 0)
        key = d
        p = prev.get(key)
        rate = 0.0
        if p and now > p[0]:
            rate = max(0.0, (cpu - p[1]) / 1e6 / (now - p[0]) * 100)
        prev[key] = (now, cpu)
        api = pods_api["items"].get(d, {})
        ns, _, name = d.partition("_")
        out.append(
            {
                "ns": ns,
                "name": name,
                "mem": mem,
                "limit": None if mx == "max" else int(mx),
                "cpu": round(rate, 1),
                "pids": pids,
                "oom": ev.get("oom_kill", 0),
                "phase": api.get("phase", ""),
                "ready": f"{api.get('ready', 0)}/{api.get('total', 0)}" if api else "",
                "restarts": api.get("restarts", 0),
                "ip": api.get("ip", ""),
                "reason": api.get("reason", ""),
            }
        )
    out.sort(key=lambda x: (x["ns"], x["name"]))
    return out


def agent_stats():
    pid = rd(f"{UNIT}/cgroup.procs").split()
    rss = 0
    if pid:
        for line in rd(f"/proc/{pid[0]}/status").splitlines():
            if line.startswith("VmRSS:"):
                rss = int(line.split()[1]) * 1024
    return {
        "rss": rss,
        "unit": int(rd(f"{UNIT}/memory.current", "0") or 0),
        "limit": rd(f"{UNIT}/memory.max", "max").strip(),
        "active": bool(pid),
    }


def sampler():
    last_cpu = cpu_times()
    last_net = net_bytes()
    last_t = time.time()
    n = 0
    while True:
        time.sleep(STEP)
        now = time.time()
        n += 1
        if n % 3 == 1:
            fetch_pods()
        t, idle = cpu_times()
        dt, di = t - last_cpu[0], idle - last_cpu[1]
        cpu = 100.0 * (1 - di / dt) if dt else 0.0
        rx, tx = net_bytes()
        el = max(now - last_t, 1e-6)
        m = meminfo()
        total, used = disk()
        pods = pod_stats(now)
        snap = {
            "t": now,
            "cpu": round(cpu, 1),
            "load": [float(x) for x in rd("/proc/loadavg").split()[:3]],
            "mem_total": m["MemTotal"],
            "mem_avail": m["MemAvailable"],
            "swap_used": m.get("SwapTotal", 0) - m.get("SwapFree", 0),
            "swap_total": m.get("SwapTotal", 0),
            "disk_total": total,
            "disk_used": used,
            "rx": int((rx - last_net[0]) / el),
            "tx": int((tx - last_net[1]) / el),
            "uptime": int(float(rd("/proc/uptime", "0").split()[0])),
            "agent": agent_stats(),
            "top": proc_top(),
            "pods": pods,
            "api_ok": pods_api["ok"],
            "pods_mem": sum(p["mem"] for p in pods),
        }
        last_cpu, last_net, last_t = (t, idle), (rx, tx), now
        with lock:
            history.append(snap)
            del history[:-KEEP]


class H(BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def send(self, code, body, ctype):
        b = body if isinstance(body, bytes) else body.encode()
        self.send_response(code)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(b)))
        self.send_header("Cache-Control", "no-store")
        self.end_headers()
        self.wfile.write(b)

    def do_GET(self):
        if self.path == "/api/state":
            with lock:
                h = list(history)
            self.send(200, json.dumps({"now": h[-1] if h else None, "series": [
                {"t": s["t"], "cpu": s["cpu"], "mem": s["mem_total"] - s["mem_avail"], "mem_total": s["mem_total"],
                 "pods": s["pods_mem"], "rx": s["rx"], "tx": s["tx"], "agent": s["agent"]["rss"]} for s in h]}), "application/json")
        elif self.path in ("/", "/index.html"):
            self.send(200, PAGE, "text/html; charset=utf-8")
        elif self.path == "/healthz":
            self.send(200, "ok", "text/plain")
        else:
            self.send(404, "not found", "text/plain")


PAGE = open(os.path.join(os.path.dirname(os.path.abspath(__file__)), "index.html")).read()

if __name__ == "__main__":
    threading.Thread(target=sampler, daemon=True).start()
    ThreadingHTTPServer(("127.0.0.1", PORT), H).serve_forever()
