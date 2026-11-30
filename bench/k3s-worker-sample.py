import json, os, re, statistics, subprocess, sys

def cgroup_root(container):
    pid = subprocess.check_output(["docker", "inspect", "-f", "{{.State.Pid}}", container]).decode().strip()
    rel = open(f"/proc/{pid}/cgroup").read().strip().split(":", 2)[2]
    if rel.endswith("/init"):
        rel = rel[:-5]
    return "/sys/fs/cgroup" + rel

def classify(comm):
    if comm.startswith("k3s") or comm == "exe":
        return "k3s"
    if comm == "containerd":
        return "containerd"
    if comm.startswith("containerd-shim"):
        return "shim"
    if comm == "pause":
        return "pause"
    return "payload"

def sample(container, pods, run):
    cg = cgroup_root(container)
    stat = dict(l.split() for l in open(f"{cg}/memory.stat").read().splitlines())
    out = {"run": run, "pods": pods, "current": int(open(f"{cg}/memory.current").read())}
    for k in ("anon", "file", "slab", "kernel_stack", "sock", "shmem"):
        out[k] = int(stat[k])
    procs = {}
    comms = {}
    for root, _, files in os.walk(cg):
        if "cgroup.procs" not in files:
            continue
        for pid in open(f"{root}/cgroup.procs").read().split():
            try:
                comm = open(f"/proc/{pid}/comm").read().strip()
                st = open(f"/proc/{pid}/status").read()
            except OSError:
                continue
            rss = int(re.search(r"VmRSS:\s+(\d+)", st).group(1)) * 1024
            anon = int(re.search(r"RssAnon:\s+(\d+)", st).group(1)) * 1024
            d = comms.setdefault(comm, {"n": 0, "anon": 0})
            d["n"] += 1
            d["anon"] += anon
            c = procs.setdefault(classify(comm), {"n": 0, "rss": 0, "anon": 0})
            c["n"] += 1
            c["rss"] += rss
            c["anon"] += anon
    out["procs"] = procs
    out["comms"] = comms
    return out

def mib(x):
    return x / 1048576

def summary(path):
    rows = [json.loads(l) for l in open(path)]
    for pods in sorted({r["pods"] for r in rows}):
        sel = [r for r in rows if r["pods"] == pods]
        def med(f):
            return statistics.median(f(r) for r in sel)
        def pr(r, cls, key):
            if key == "rss":
                return r["procs"].get(cls, {}).get(key, 0)
            return sum(v[key] for c, v in r["comms"].items() if classify(c) == cls)
        print(f"pods={pods} n={len(sel)}")
        print(f"  memory.current {mib(med(lambda r: r['current'])):.1f}  anon {mib(med(lambda r: r['anon'])):.1f}  file {mib(med(lambda r: r['file'])):.1f}  slab {mib(med(lambda r: r['slab'])):.1f}")
        for cls in ("k3s", "containerd", "shim", "pause", "payload"):
            print(f"  {cls:10s} n={med(lambda r: pr(r, cls, 'n')):.0f}  rss {mib(med(lambda r: pr(r, cls, 'rss'))):.1f}  rssanon {mib(med(lambda r: pr(r, cls, 'anon'))):.1f}")
        worker = lambda r: pr(r, "k3s", "anon") + pr(r, "containerd", "anon")
        print(f"  worker(k3s+containerd) rssanon {mib(med(worker)):.1f}")
        names = sorted({c for r in sel for c in r.get("comms", {})})
        for c in names:
            if c in ("sleep", "pause"):
                continue
            print(f"  comm {c:18s} n={med(lambda r: r['comms'].get(c, {}).get('n', 0)):.0f} rssanon {mib(med(lambda r: r['comms'].get(c, {}).get('anon', 0))):.1f}")
        print("  runs current:", [round(mib(r['current']), 1) for r in sel])

if __name__ == "__main__":
    if sys.argv[1] == "sample":
        print(json.dumps(sample(sys.argv[2], int(sys.argv[3]), int(sys.argv[4]))))
    else:
        summary(sys.argv[2])
