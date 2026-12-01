# Measurements

All numbers are measured, not estimated. Host: Ubuntu 24.04, kernel 7.0, cgroup v2, 16 CPU (a shared dev machine; only memory is compared). Workload: busybox 1.37 `sleep 3600` pods. Control plane: k3s v1.34.1 without kubelet, in a container.

## Whole worker node, 20 pods (2026-12-01)

Memory of the node container cgroup (`memory.current`, `memory.stat anon`), the same method for both.

| | krab agent | k3s agent |
| --- | --- | --- |
| idle, `memory.current` | 12.2 MiB | 94.4 MiB |
| 20 pods, `memory.current` | 42.3 MiB | 267.5 MiB |
| 20 pods, anon | 9.8 MiB | 204.1 MiB |

krab: `krab agent --runtime native` (agent, WireGuard, ClusterIP, DNS, youki shims, pods), run with `RSS_PODS=20 bench/cluster-net.sh`. k3s: `k3s agent` in its own container (kubelet, kube-proxy, flannel, containerd, shims, pods), median of 3, `docs` baseline run on 2026-11-30.

## Real 1 GB machine (2026-12-02)

Oracle Cloud x86_64, 2 vCPU, 952 MiB RAM, Ubuntu 24.04, kernel 7.0, `krab` 0.2.2 joined a k3s 1.34 control plane with a bootstrap token (`bench/oracle-cp.sh`), unit limited to `MemoryMax=300M`, 10 busybox pods with 32 MiB limits, neighbours (nginx, other services) running on the same host.

| Metric | Value |
|---|---|
| Agent `VmRSS` | 7.1 MiB (HWM 7.3 MiB) |
| Unit `MemoryCurrent` (agent, youki, containers) | 23.5 MiB |
| Host `used` before / after 10 pods | 269 / 275 MiB |

### Full site on the same machine

`examples/site`: Postgres 16 (shared_buffers 16 MB), Redis 7, two Rust API replicas, a Rust worker and nginx, 16 pods in total with the 10 busybox ones left running, DNS and ClusterIP served by the agent. 6000 requests through nginx, Redis and Postgres at 16 parallel clients.

| Metric | Before load | After load |
|---|---|---|
| Agent `VmRSS` | 9.0 MiB | 8.8 MiB (HWM 11.0 MiB) |
| Unit `MemoryCurrent` (agent, youki, all containers) | 72 MiB | 71.6 MiB |
| Host `used` | 340 MiB | 341 MiB |
| Pod restarts, OOM kills | 0 | 0 |

5935 of 6000 requests returned 200; the other 65 timed out on the single-threaded demo API, not on the node.

### Eviction and image GC on 0.2.3

A second agent on the same host used a 256 MiB cgroup and private network and mount namespaces. The test allocated 168720 KiB in the cgroup and supplied its remaining memory to the agent through the private `/proc/meminfo` mount. The agent reported `MemoryPressure=True` and evicted the newer BestEffort pod, the older BestEffort pod, and then the Burstable pod. The Guaranteed pod stayed Running. `MemoryPressure` returned to False after releasing the allocation. The host retained at least 427352 KiB available. Both the host and fixture OOM kill counters stayed at zero.

A separate 192 MiB ext4 image store reached 13% free. The next GC cycle removed the aged, unused Redis image, leaving 38% free. The aged BusyBox image used by the surviving pod and the fresh demo image were retained along with their layers. Across 55 samples, the agent's `VmRSS` ranged from 5884 to 6068 KiB.

## Agent process RSS (`VmRSS`, without youki and containers)

| Scenario | idle | 20 pods | script |
| --- | --- | --- | --- |
| Docker backend, k3s, median of 3 | 4.8 to 5.2 MiB | 6.2 to 6.8 MiB | `bench/agent-k3s.sh` |
| after the security fixes (bigger buffers, connection pool) | 5.2 MiB | 8.0 MiB | `bench/agent-k3s.sh` |
| native backend, 1 GB Oracle VM, one run | 5.1 MiB | 6.8 MiB | manual, `systemd-run` MemoryMax |
| native backend, two nodes, WireGuard + ClusterIP | 6.1 MiB | 8.7 MiB | `bench/cluster-net.sh` |
| arm64 (Colima VM on a Mac), median of 3 | 4.9 MiB | 6.5 MiB | `bench/agent-k3s.sh` |
| about 24 pods at once, full node-checks run | | 10.2 MiB | `bench/node-checks.sh` |
| 30 minutes, a rollout every minute (after shrinking the store watch log) | 3.7 to 4.0 MiB (peak 7.7) | | `SOAK=2700 SOAK_CHURN=1 bench/agent-k3s.sh` |
| 281 minutes, a rollout every 10 minutes, before the fix | 6.1 growing to 8.9 MiB (the 4 MiB store watch log was filling) | | `SOAK=86400 bench/agent-k3s.sh` |

Budget: 10 MiB idle, 15 MiB with 20 pods. Any regression is a bug.

## k3s worker side, by process (20 pods, RssAnon)

| Process | MiB |
| --- | --- |
| `k3s` + `exe` (kubelet, kube-proxy, flannel) | 73.2 |
| `containerd` | 48.4 |
| worker total without shims | 121.4 |
| containerd shims (sum) | 79.4 |

## Binary size

krab static musl: about 6 MiB. k3s: about 200 MiB.

## Full NodeConformance (0.2.3, commit 6ee0d91, 2026-12-02)

kubeadm v1.34.0 control plane, krab worker `krab1`, `E2E_FOCUS='\[NodeConformance\]' bench/kubeadm-mixed.sh`. 166 specs, 4 parallel, 37m17s: 148 passed, 18 failed. Worker agent RSS at the end of the run: 10708 KiB.

15 of the 18 failures are the intended policy gaps: lifecycle http/https hooks targeting the node host (SSRF guard, 4 specs), ephemeral containers (2), privileged pod and `allowPrivilegeEscalation` (2), hostPath volumes and the `KubeletManagedEtcHosts` spec, which mounts hostPath `/etc/hosts` (4), unsafe sysctls (1), the Slow back-off cap spec (krab caps at 2m5s, the test expects 5m0s, 1). Two failures are addressed by follow-up work: pod readiness gates (the first run without gate support) and the two websocket exec/logs specs (the kubelet now serves the legacy `channel.k8s.io` protocol). One failure is open: `should run with the expected status` waits up to 300s for `Ready=True` on a container that exits 0 every run under `RestartPolicy=Always` (restarts 2 to 5 were observed), and krab never exposed a ready window.

## Not comparable

The k3s process figures include containerd and kube-proxy, the krab agent RSS excludes the per-container youki shim (small, about 0.4 MiB each) and the containers. Use the whole-node table for a like-for-like comparison.
