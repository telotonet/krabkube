# Measurements

All numbers are measured, not estimated. Host: Ubuntu 24.04, kernel 7.0, cgroup v2, 16 CPU (a shared dev machine; only memory is compared). Workload: busybox 1.37 `sleep 3600` pods. Control plane: k3s v1.34.1 without kubelet, in a container.

The QEMU worker fixture pins the BusyBox 1.37 index from Docker's official
Amazon ECR Public repository. Its digest matches Docker Hub's BusyBox 1.37
index. The fixture records the image reference in each measurement artifact.

## Whole worker node, 20 pods (2026-12-01)

Memory of the node container cgroup (`memory.current`, `memory.stat anon`), the same method for both.

| | krab agent | k3s agent |
| --- | --- | --- |
| idle, `memory.current` | 12.2 MiB | 94.4 MiB |
| 20 pods, `memory.current` | 42.3 MiB | 267.5 MiB |
| 20 pods, anon | 9.8 MiB | 204.1 MiB |

krab: `krab agent --runtime native` (agent, WireGuard, ClusterIP, DNS, youki shims, pods), run with `RSS_PODS=20 bench/cluster-net.sh`. k3s: `k3s agent` in its own container (kubelet, kube-proxy, flannel, containerd, shims, pods), median of 3, `docs` baseline run on 2026-11-30.

## Worker VM candidate comparison (2026-12-03)

Each GitHub Actions run used the 1024 MiB QEMU fixture, a kubeadm v1.34.0
control plane, 20 BusyBox pods and the shipped systemd unit.

| Worker binary | VM used at idle | VM used with 20 pods | Agent RSS with 20 pods | Restarts |
| --- | ---: | ---: | ---: | ---: |
| [0.2.8 release](https://github.com/telotonet/krabkube/actions/runs/47098749111) | 233 MiB | 258 MiB | 8620 KiB | 0 |
| [`37ad2b5`](https://github.com/telotonet/krabkube/actions/runs/47113406753) | 234 MiB | 281 MiB | 8776 KiB | 0 |

These are individual samples from separate runners. The candidate recorded
156 KiB more agent RSS and 23 MiB more whole-worker memory with 20 pods.
`AnonPages` was 68356 KiB on the release and 68336 KiB on the candidate.

### Paired run on one runner (2026-12-03)

[`f718e7b`](https://github.com/telotonet/krabkube/commit/f718e7b) added a
candidate mode that measures the released 0.2.8 binary and a local musl
build back to back on the same runner.
[Run 47116069129](https://github.com/telotonet/krabkube/actions/runs/47116069129)
used it with 20 BusyBox pods in each half:

| Worker binary | VM used at idle | VM used with 20 pods | Agent RSS with 20 pods | Restarts |
| --- | ---: | ---: | ---: | ---: |
| 0.2.8 release, same runner | 255 MiB | 272 MiB | 8576 KiB | 0 |
| [`f718e7b`](https://github.com/telotonet/krabkube/actions/runs/47116069129), same runner | 257 MiB | 260 MiB | 8556 KiB | 0 |

With 20 pods on the same runner the candidate measured 20 KiB less agent
RSS, 12 MiB less whole-worker memory and 76 KiB less `AnonPages` than the
released 0.2.8; `Slab` was 124 KiB higher. All 40 pods stayed Running with
zero restarts in both halves. The +156 KiB from the separate-runner sample
did not reproduce.

`f718e7b` is not the release candidate. The candidate `d382eb7` adds
`d85f6ed`, a six-line OOM status assignment in the native runtime, so the
release still waits for a paired run on `d382eb7` itself.

### Paired run on the candidate (2026-12-03)

[Run 47120722939](https://github.com/telotonet/krabkube/actions/runs/47120722939)
repeated the paired mode on `d382eb7` itself: the released 0.2.8 binary and
a local musl build of `d382eb7` measured back to back on one runner, 20
BusyBox pods in each half. The worker reported `krab-native://0.2.8` and
`krab-native://0.2.9` respectively and the candidate binary hash was
verified on the worker after install.

| Worker binary | VM used at idle | VM used with 20 pods | Agent RSS at idle | Agent RSS with 20 pods | Restarts |
| --- | ---: | ---: | ---: | ---: | ---: |
| 0.2.8 release, same runner | 240 MiB | 259 MiB | 6032 KiB | 8592 KiB | 0 |
| [`d382eb7`](https://github.com/telotonet/krabkube/actions/runs/47120722939), same runner | 252 MiB | 259 MiB | 5828 KiB | 8612 KiB | 0 |

With 20 pods the candidate measured 20 KiB more agent RSS, the same
whole-worker used memory, 24 KiB more `MemAvailable`, 4 KiB less
`AnonPages` and 248 KiB more `Slab`. At idle the candidate measured 204
KiB less agent RSS. All 40 pods stayed Running with zero restarts in both
halves. The +20 KiB is inside the run-to-run noise band (the `f718e7b`
pair measured −20 KiB), so no regression was confirmed and no memory
investigation opened.

### Paired run after 0.2.9 (2026-12-03)

[Run 47144671987](https://github.com/telotonet/krabkube/actions/runs/47144671987)
paired the released 0.2.8 binary against `b5344a9` on one runner again, 20
BusyBox pods in each half. `b5344a9` is main after 0.2.9: sidecar semantics
for restartable init containers, projected volumes that stay unpublished
while a required source is missing, the Pod IP reservation that survives
container replacement, and port-forward dialed from inside the pod network
namespace.

| Worker binary | VM used at idle | VM used with 20 pods | Agent RSS at idle | Agent RSS with 20 pods | Restarts |
| --- | ---: | ---: | ---: | ---: | ---: |
| 0.2.8 release, same runner | 233 MiB | 280 MiB | 6008 KiB | 8584 KiB | 0 |
| [`b5344a9`](https://github.com/telotonet/krabkube/actions/runs/47144671987), same runner | 235 MiB | 258 MiB | 5792 KiB | 8508 KiB | 0 |

With 20 pods the candidate measured 76 KiB less agent RSS and 22 MiB less
whole-worker memory, with 84 KiB more `MemAvailable`, 64 KiB more
`AnonPages` and 184 KiB more `Slab`. At idle it measured 216 KiB less agent
RSS. All 40 pods stayed Running with zero restarts in both halves, so there
is no regression to investigate. `bench/vm-worker.sh` pinned `v0.2.8` as the
baseline binary, so this pair and every earlier pair in this section share
the same anchor. The pin now follows the current release; until the crate
version moves for the next release both halves report `krab-native://0.2.9`,
and the halves are told apart by the candidate checksum the run prints.

### The idle shift against 0.2.9 is binary layout, not heap (run 47205777664)

The pairs 47186831091 and 47191835102 put the candidate idle about 200 KiB
above the v0.2.9 baseline, with 52 to 256 KiB scatter with 20 pods, so a
bisect on single-runner probe pairs walked `d382eb7..main`. Probes through
`ee95567` and `02343aa` measured at the baseline; the probe on `0ce09e7`
reproduced the shift (+264 KiB idle, +184 with pods) and every later main
pair carried it. The entry in the shift is therefore exactly `0ce09e7`, the
port-forward connection cancellation.

`/proc/PID/statm` sampled beside VmRSS then split the resident set. A
static musl binary counts its file-backed pages as `shared`, so `shared`
tracks the resident binary text and `resident - shared` estimates the
private heap and stacks:

| Sample | Agent VmRSS | resident pages | file-backed (shared) | private (est.) |
| --- | ---: | ---: | ---: | ---: |
| candidate at idle | 6120 KiB | 1530 | 5316 KiB | 804 KiB |
| 0.2.9 baseline at idle | 5840 KiB | 1460 | 5060 KiB | 780 KiB |
| candidate with 20 pods | 8800 KiB | 2200 | 5672 KiB | 3128 KiB |
| 0.2.9 baseline with 20 pods | 8644 KiB | 2161 | 5488 KiB | 3156 KiB |

The idle gap is +70 resident pages: +64 of them file-backed binary pages,
with the private estimate up only 6 pages. With 20 pods the private
estimate is 28 KiB below the baseline while file-backed pages grow. Host
`AnonPages` differed by 12 KiB between the halves. The cancellation code
residents about 256 KiB more binary text than the release build; the heap
stays flat, so this is a binary layout effect, not an allocation: no leak,
no code fix. The comparison crosses `0ce09e7` only until the baseline pin
moves to the next release, after which no pair straddles it.

## Small cloud VM (2026-12-02)

Cloud VM, x86_64, 2 vCPU, 952 MiB RAM, Ubuntu 24.04, kernel 7.0, `krab` 0.2.2 joined a k3s 1.34 control plane with a bootstrap token (`bench/remote-cp.sh`), unit limited to `MemoryMax=300M`, 10 busybox pods with 32 MiB limits, neighbours (nginx, other services) running on the same host.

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
| native backend, small x86_64 VM, one run | 5.1 MiB | 6.8 MiB | manual, `systemd-run` MemoryMax |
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

14 of the 18 failures reflect current policy or behavior: lifecycle HTTP/HTTPS hooks targeting the node host (SSRF guard, 4 specs), ephemeral containers (2), privileged pod and `allowPrivilegeEscalation` (2), hostPath volumes and `KubeletManagedEtcHosts` (4), unsafe sysctls (1), and the Slow back-off cap (1). The other four failures were pod readiness gates, WebSocket exec, WebSocket logs, and the expected status of a container that repeatedly exits 0 under `RestartPolicy=Always`.

## Targeted NodeConformance (commit ba32307, 2026-12-02)

On the same kubeadm benchmark, pod readiness gates and legacy WebSocket exec passed. WebSocket logs still failed because the client received an empty payload. The harness's ordinary `kubectl logs` and `kubectl exec` smoke checks passed through kube-apiserver on both workers. End-of-run worker agent RSS was 7452 KiB for this three-spec run.

After switching the kubelet log response to close-delimited HTTP, all three specs passed in 24.7 seconds with two parallel workers. Both workers also passed the ordinary log and exec smoke checks. End-of-run krab agent RSS was 7372 KiB. A separate paired diagnostic used the same two BusyBox pods and the same benchmark harness on both binaries. Before and after RSS was 7096 and 7068 KiB. The native worker returned the same 19-byte line over HTTP in both runs and over WebSocket after the fix.

## Native memory-backed emptyDir restart retention (on 79e3bec, 2026-12-02)

Memory-backed `emptyDir` is now one manager-owned tmpfs per pod volume, shared by its containers. Under the shipped systemd unit (`PrivateTmp=yes`) the agent creates transient tmpfs mount units through `systemd-mount`, verifies each mount by `statx` mount ID and expected source, and stops only the exact unit it owns. Ordinary runs mount tmpfs directly.

The kubeadm systemd fixture (`systemd/probe.sh`) ran the agent as a `PrivateTmp=yes` service. A pod with a 4 MiB memory emptyDir kept its counter through two container restarts (restartCount 2, marker 3), read the same data over a second read-only mount, and `df` reported at most 4096 KiB. `systemctl restart` of the service produced a new mount namespace and a new MainPID; the container was not replaced, the counter stayed readable, and a post-restart write reached the same manager-owned mount. After pod deletion both the volume directory and its `/proc/self/mountinfo` entry were gone and did not reappear. Ordinary `kubectl logs` and `kubectl exec` smoke passed on both workers. End-of-run worker agent RSS was 6908 KiB for this fixture run.

On the same candidate binary the four targeted NodeConformance specs (expected status of an exiting container, pod readiness gates, WebSocket exec, WebSocket logs) all passed in 54.2 seconds. End-of-run worker agent RSS was 7520 KiB. An extended fixture with read-write and read-only `subPath` mounts on the memory emptyDir then passed end to end: subPath data was shared through the manager-owned tmpfs, the binds appeared in the agent mount namespace (ns-local by design because the unit mount is shared+slave), the seed survived the service restart, and pod deletion left no directory and no mount in either view. Fixture RSS 6948 KiB. An earlier direct-mount Linux probe recorded 6868 KiB with two container restarts, shared read-only data and a 4096 KiB limit. These figures come from different workloads and are not comparable to the full-suite number.

## Full NodeConformance (commit 8107ecc, 2026-12-02)

The same kubeadm v1.34.0 benchmark on the emptyDir candidate binary (musl sha1 `80a62cee1604c3a461121048f920b93f243a7d70`, byte-identical to the build that passed the systemd fixture and the targeted specs). 166 specs, 4 parallel, 33m00s: 152 passed, 14 failed. End-of-run worker agent RSS was 9400 KiB.

The four previously open functional specs all passed: expected status of a container that exits repeatedly under `RestartPolicy=Always`, pod readiness gates, WebSocket exec, and WebSocket logs. The 14 remaining failures are exactly the intentional policy or documented behavior gaps: lifecycle HTTP/HTTPS hooks targeting the node host (SSRF guard, 4), ephemeral containers (2), privileged pod and `AllowPrivilegeEscalation` (2), HostPath mode/rw/subPath plus `KubeletManagedEtcHosts` (4, hostPath is refused without `--allow-host-path`), unsafe sysctls refused instead of launched with a warning (1), and the container back-off cap (1). No security protection was weakened for any spec.

After the emptyDir mount and cleanup hardening (`497eba4`), a repeat of all 166 specs gave 152 passes and the same 14 failures by JUnit test name. The run took 42m46s and ended at 9356 KiB worker agent RSS. The separate systemd fixture passed service restart, shared read-only and `subPath` access, the 4096 KiB volume limit, and mount cleanup. The mount had `nosuid,nodev,noexec`, and execution from the volume was denied. Fixture RSS was 7084 KiB.

## Full NodeConformance on GitHub Actions (2026-12-03)

The runs used kubeadm v1.34.0, four Ginkgo workers and a native krab worker. The conformance fixture allowed `/tmp` and `/etc` as hostPath prefixes, alongside the runtime's protected path checks. The `d83bb25` run used the exact-path opt-in instead: `/tmp` and the file `/etc/hosts`.

| Commit | Specs passed | Specs failed | Ginkgo duration | Agent RSS at end |
| --- | ---: | ---: | ---: | ---: |
| [`1d638cf`](https://github.com/telotonet/krabkube/actions/runs/47103735521) | 156/166 | 10 | 2188.404 s | 10900 KiB |
| [`6311029`](https://github.com/telotonet/krabkube/actions/runs/47104075061) | 163/166 | 3 | 2171.134 s | 11016 KiB |
| [`b024e84`](https://github.com/telotonet/krabkube/actions/runs/47111496009) | 164/166 | 2 | 2052.817 s | 11096 KiB |
| [`26b03f0`](https://github.com/telotonet/krabkube/actions/runs/47181622734) | 164/166 | 2 | 1805.491 s | 11256 KiB |
| [`d83bb25`](https://github.com/telotonet/krabkube/actions/runs/47484207294) | 165/166 | 1 | 2644.433 s | 11348 KiB |

![Full NodeConformance pass counts on kubeadm 1.34](../docs/assets/media/en/conformance.png)

With `--allow-probe-host` enabled on the fixture, all four HTTP and HTTPS lifecycle hook specs passed on `6311029`. The unsafe sysctl spec passed after the agent reported `SysctlForbidden`. The projected ConfigMap and Secret specs also passed in the second run. They failed in the first run with missing projected files. The cause of the difference remains open.

The image-update back-off spec passed after the worker started applying image
changes to active pods in `b024e84`. The two remaining specs expect access
to the host's protected `/etc/hosts` file and privilege escalation when
`allowPrivilegeEscalation` is omitted. Ginkgo totals agree with the JUnit
spec records after excluding suite hooks. The first two runs also reported
temporary report cleanup errors.

All four HTTP and HTTPS lifecycle specs passed again after probe host
validation and HTTP request hardening on [`d382eb7`](https://github.com/telotonet/krabkube/actions/runs/47117217156).

The RSS figures are single end-of-run samples from the conformance fixture.
The separate 20-pod VM comparison is recorded above. The repeat on `26b03f0`
covered the pod-UID port-forward binding, partial netns rebuild and pending
connection cancellation added since `b024e84`: the same two denied specs and
no new failures.

## k3s control-plane failover (2026-12-03)

The HA fixture ran k3s `v1.34.1+k3s1` with three embedded etcd servers, an
HAProxy API endpoint and two native krab workers. After stopping the first
control-plane server, the fixture created one new pod on each worker and
reached all four Service backends, including the two existing pods.
The agent RSS readings during the network checks before failover were
7296 KiB and 6864 KiB. [GitHub Actions run](https://github.com/telotonet/krabkube/actions/runs/47117222758/job/144291371411)

## Two-hour churn soak (commit 8107ecc, 2026-12-02)

The k3s benchmark used the verified emptyDir candidate binary (musl sha1 `80a62cee1604c3a461121048f920b93f243a7d70`, Docker runtime). Two BusyBox replicas underwent approximately one deployment rollout per minute for two hours (`SOAK=7200 SOAK_CHURN=1 PODS=20 RUNS=1`). The script scaled to 20 replicas after the soak. It recorded 118 RSS samples and exited 0. Agent RSS ranged from 4716 to 7048 KiB with a high-water mark of 7988 KiB. RSS settled around 5.0–5.3 MiB after roughly 60 minutes. The available side samples showed zero container restarts and OOM kills. Teardown reported `leftover containers after delete: 0`.

## Interrupted two-hour soak (0.2.3, 2026-12-02)

The test host ran two BusyBox replicas on the isolated 256 MiB fixture. The sampler captured 84 of 121 scheduled samples over the first 83 minutes and verified eight rollouts. Agent `VmRSS` ranged from 5832 to 6192 KiB, from 5872 KiB initially to 6164 KiB in the last successful sample. Sampled host and fixture OOM kill counters and container restarts stayed at zero. The Kubernetes API tunnel then refused connections. The remaining 37 samples and four rollouts could not be verified.

## Restart ownership (native back-off and Docker adoption, 2026-12-02)

Previously the native backend auto-restarted kubelet-owned containers on its own 60-second schedule while the worker applied Kubernetes back-off, so the two schedulers fought over the same container. The worker now owns all restarts: the runtime never auto-restarts a container that carries the kubelet management labels, and on adoption the Docker engine policy of a managed container is replaced with `no` while the running process and its PID are preserved.

Live evidence on the kubeadm v1.34.0 benchmark (candidate binary, native runtime): the previously failing Slow spec `should cap back-off at MaxContainerBackOff` passed, 1 Passed of 7132, suite 26m9s, end-of-run worker agent RSS 7036 KiB. The four targeted specs (expected status of an exiting container, pod readiness gates, WebSocket exec, WebSocket logs) passed in 54.98 seconds, end-of-run worker agent RSS 7564 KiB. On the k3s Docker-runtime fixture an agent restart adopted the running container with the PID preserved and the engine policy switched to `no`; after `SIGKILL` the kubelet restarted the container exactly once (`restartCount` 1, Ready `true`) with the Docker engine `RestartCount` 0. Fixture worker RSS 6564 KiB.

## Untargeted ephemeral debug containers (commit d77aba8 plus ephemeral patch, 2026-12-02)

`kubectl debug` style ephemeral containers now run on the krab node: run-once (`RestartPolicy=Never` at the runtime level, worker-owned), reported in `ephemeralContainerStatuses` without `lastState`, no influence on pod phase or Ready. Appended ConfigMap/Secret environment references are hydrated without disturbing projected volumes. Targeted PID sharing (`targetContainerName`, `shareProcessNamespace`) and privilege requests are refused explicitly, matching the existing security policy.

Live evidence on the merged tree (ephemeral plus restart ownership, musl build) on the kubeadm v1.34.0 benchmark: the lifecycle fixture passed end to end — one-shot exit code 17 with `restartCount` 0, the ConfigMap marker readable through `kubectl logs -c`, the main container snapshot (uid, startTime, Ready, restartCount) untouched, pod status and ephemeral logs intact across `systemctl restart` of the agent service, and pod deletion removed the container directory. Fixture worker RSS 6752 KiB. The two `[NodeConformance]` Ephemeral Containers specs plus the expected-status and WebSocket exec specs passed together: 4 Passed of 7132 in 61.98 seconds on a warm-cache stand, end-of-run worker agent RSS 7452 KiB. The Docker adoption fixture reran green on the same merged binary (engine policy `no` on adoption, exactly one kubelet-owned restart, engine `RestartCount` 0), worker RSS 6264 KiB.

## CSI filesystem volumes on native workers (commit d9c1db9, 2026-12-04)

Experimental CSI support (cargo feature `csi`, opt-in `--csi-driver` and `--csi-socket`,
native runtime only) was verified against the upstream hostpath plugin v1.16.0 pinned by
image digest. The kubectl scenario passed end to end: read-write write, read-only read with
write rejection, shared staging between two pods, driver restart and agent restart with the
surviving pod keeping its container ID and data, cleanup of the publish left by a pod deleted
while the agent was down, and no CSI mount in mountinfo after the last pod was deleted.
[CSI worker run](https://github.com/telotonet/krabkube/actions/runs/47317413568) compared
three binaries on one runner (`VmRSS` of the agent, KiB): default build 6468 idle and 9116
with 20 pods; the same CSI build with the flags off 6592 and 9288; the same CSI build with
active CSI and 20 CSI-mounted pods 6732 and 9488. The budget (10240 idle, 15360 with 20 pods)
holds in all three phases. The external driver process is not part of the agent budget:
12900 idle and 18056 with 20 pods.

The installed-service check on an Ubuntu VM with kubeadm 1.34.0 used
`krab-agent.service` with `PrivateTmp=yes`. The publish mount was visible to
the host, driver and worker, and the Pod could read and write it. The same
container process and data survived an agent restart. Pod deletion cleared the
publish mount and the driver's staging record. Agent RSS with one CSI Pod was
7280 KiB. [CSI systemd run](https://github.com/telotonet/krabkube/actions/runs/47335226612)

## Prometheus scrape (commit 46c7197, 2026-12-04)

Prometheus scraped node, Pod and container metrics on k3s 1.34.1. The fixture
verified `401` without credentials and `403` on `/stats/summary` with a token
limited to `get nodes/metrics`. `kubectl top` also passed. Agent RSS was 6344
KiB at idle and 7512 KiB after scraping two Pods.
[Agent compatibility run](https://github.com/telotonet/krabkube/actions/runs/47333861729)

The paired VM run measured 5832/8564 KiB (idle/20 Pods) for v0.2.9 and
6112/8836 KiB for 46c7197, with zero restarts on both sides. The release
comparison includes the binary layout shift recorded above. Against the
change's direct parent, idle RSS was 6348/6336 KiB (parent/candidate).
After 20 Pods settled, three readings ranged from 9384 to 9408 KiB for the
parent and from 9284 to 9296 KiB for the candidate. File-backed RSS was equal
in both phases. [Paired VM run](https://github.com/telotonet/krabkube/actions/runs/47333862118),
[direct-parent run](https://github.com/telotonet/krabkube/actions/runs/47338867002)

## Private registry authentication (2026-12-04)

The native worker pulled a private image through a TLS registry that issued
Bearer tokens at the registry's origin. The Basic-auth cases also passed,
including rejection of an anonymous pull and retry after a pull secret appeared.
Agent RSS on the k3s fixture was 6532 KiB at idle and 7432 KiB with three Pods.
[Private registry worker run](https://github.com/telotonet/krabkube/actions/runs/47339056669)

## Graceful node shutdown (2026-12-05)

One runner, kubeadm 1.34.0 VMs, opt-in `--features logind` with
`--shutdown-grace 40`: the agent held the logind delay inhibitor, an ordinary
`systemctl restart krab-agent` adopted the live Pods and reacquired the
inhibitor, a reboot stopped running Pods with reason `NodeShutdown` while a Pod
assigned during shutdown stayed closed until the node returned Ready=True, and
preStop markers confirmed regular Pods stopped before the critical Pod. Agent
RSS in the VM: release v0.2.9 5764 KiB idle and 8760 KiB with 20 Pods,
candidate default 5868 and 8896 KiB.
[Graceful shutdown worker run](https://github.com/telotonet/krabkube/actions/runs/47380232457)

The post-merge run repeated all five checks and the artifact fix kept the RSS
triples: on one runner release v0.2.9 measured 5748 idle and 8740 KiB with 20
Pods, the candidate default 5860 and 8892 KiB, and the logind-enabled agent
7112 idle and 9616 KiB, inside the same budget (10240 idle, 15360 with 20
Pods). The +1252/+724 KiB belongs to the opt-in feature only: the statically
linked D-Bus client, the subscription and the held inhibitor; the default
build has no `logind` code. The logind "pods" snapshot is taken after the
reboot scenario with the 20 busybox Pods running.
[Post-merge graceful shutdown run](https://github.com/telotonet/krabkube/actions/runs/47383944987)

## Pod IPv6 with NAT66 egress (2026-12-05)

One runner, kubeadm 1.34.0 fixture, 20 Pods, candidate on main: baseline
6116 KiB idle and 8720 KiB with 20 Pods, the same agent with
`--native-pod6-cidr fd00:10:244::/64` measured 6100 idle and 8804 KiB. The
opt-in flag stays inside the budget (10240 idle, 15360 with 20 Pods) and the
delta sits in the recorded noise band; restarts 0/0. The NAT66 data plane
itself is covered by the live netns end-to-end test in Linux CI (masqueraded
egress away from the bridge, pod-to-pod over IPv6, gateway input closed).
[IPv6 pod CIDR pair](https://github.com/telotonet/krabkube/actions/runs/47411033490),
[Linux CI run](https://github.com/telotonet/krabkube/actions/runs/47409652237)

Fresh release bases on the same tree after the IPv6 series: the krab VM ran
v0.2.9 at 5864 KiB idle and 8628 KiB with 20 Pods.
[Release matrix run](https://github.com/telotonet/krabkube/actions/runs/47410987295)

## Dual-stack Services and cluster DNS on the live worker (2026-12-05)

One runner, kubeadm 1.34.0 dual-stack fixture on a 1 GiB VM, candidate on
main with the v6 hairpin fix: the standard v4-only pair measured 6244 KiB
idle and 8924 KiB with 20 Pods against a same-job baseline of 5856/8624 KiB
(v0.2.9, restarts 0/0). The dual-stack run adds the Service DNAT for both
families, krab-dns on the v6 gateway and the pod nameserver v6: 6308 KiB
idle, 7380 KiB after the dual Service/DNS scenario (ClusterIP DNAT v4 and v6
answered by the endpoint, A over the v4 gateway and AAAA over the v6 gateway)
and 9580 KiB with 23 Pods, restarts 0. Everything sits inside the budget
(10240 idle, 15360 with Pods); the second DNS listener and the v6 DNAT rules
cost about 1 MiB in the proxy-on snapshot.
[Dual-stack RSS pair](https://github.com/telotonet/krabkube/actions/runs/47452964626)

## Static Pods and the 0.2.10 candidate pair (2026-12-05)

Pair on one runner at the same main commit (84afee9): release v0.2.9 ran
5828 KiB idle and 8616 KiB with 20 Pods, the candidate 6436 idle and
9012 KiB. The idle shift over the release matches the recorded binary
layout effect of the previous candidate pair (+516 KiB idle) and re-pins
with the 0.2.10 baseline, as noted under the layout investigation.
[Candidate RSS pair](https://github.com/telotonet/krabkube/actions/runs/47481580599)

The same commit measured twice: the plain worker (no static Pod flag) at
6424 KiB idle and 8924 KiB with 20 Pods; with `--static-pods` and the
static Pod running with its mirror published to the API, 6944 idle and
9320 KiB (+520/+396 KiB, the static Pod workload included). Both stay
inside the budget (10240 idle, 15360 with 20 Pods).
[Static Pods RSS pair](https://github.com/telotonet/krabkube/actions/runs/47481584467)

## DNS fixes candidate pair and the stale IPv6 table restart (2026-12-05)

Pair on one runner at 9595f9a: release v0.2.9 measured 5848 KiB idle and
8576 KiB with 20 Pods, the candidate 6436 idle and 9096 KiB, restarts 0/0.
The candidate idle matches the earlier 84afee9 pair exactly and the idle
shift over the release stays within the recorded binary layout effect; it
re-pins with the 0.2.10 baseline. Both sides sit inside the budget (10240
idle, 15360 with 20 Pods).
[Candidate RSS pair](https://github.com/telotonet/krabkube/actions/runs/47504339557)

The dual-stack worker at efc3121 measured 6500 KiB idle, 7640 KiB after the
dual Service/DNS scenario and 9852 KiB with 23 Pods, restarts 0, inside the
budget. The restart scenario added the stale-table check and it passed:
"Passed agent restart removes the stale IPv6 service table" confirms efc3121
removes krab_svc ip6 rules for services deleted while the agent was down.
[Dual-stack restart run](https://github.com/telotonet/krabkube/actions/runs/47504562149)

## Exact baseline for the December 6 conformance changes (2026-12-06)

The same runner measured 7032 KiB idle and 9584 KiB with 20 Pods for
`14eec23`, and 6988 KiB idle and 9596 KiB with 20 Pods for `57cab4f`.
The change was -44 KiB idle and +12 KiB under load, with zero restarts
on both sides. Both fit the idle and 20-Pod budgets. This pair measures
the commits introducing PodCertificate, startup resource status and
image volumes together.
[Exact-commit RSS pair](https://github.com/telotonet/krabkube/actions/runs/47653797651)

## Anon/file split for the December 6 growth step (2026-12-06)

Single-runner pair `ab22506` against baseline `9595f9a`, first run with the
anon/file split: the candidate measured 7128 KiB idle and 9764 KiB with 20
Pods, the baseline 6432 and 9180 KiB (+696 idle, +584 under load, restarts
0/0). The split localises the step: RssFile rose by exactly 448 KiB in both
snapshots (6084 vs 5636 idle, 6464 vs 6016 under load), the constant offset
that matches binary text growth over the 94-commit wave, the same signature
as the recorded layout effect. RssAnon rose 248 KiB idle (1044 vs 796) and
136 KiB under load (3300 vs 3164); it does not scale with the Pod count, so
it is steady-state feature state, not a leak. Both budgets hold (10240 idle,
15360 with Pods) and the baseline re-pins at the 0.2.10 release.
[Anon/file RSS pair](https://github.com/telotonet/krabkube/actions/runs/47669138877)

## Release candidate 3374b9a against the v0.2.9 baseline (2026-12-07)

The release pair on one runner: baseline v0.2.9 measured 5860 KiB idle and
8664 KiB with 20 Pods, candidate `3374b9a` 7028 and 9724 KiB, restarts 0/0.
The +1168/+1060 KiB step carries the already-localised wave: RssFile +960/+912
(binary text layout) and RssAnon +208/+148 (steady-state feature state that
does not scale with the Pod count), the same signature recorded for the
94-commit wave. Both budgets hold (10240 idle, 15360 with Pods).
[RSS release pair](https://github.com/telotonet/krabkube/actions/runs/47710409159)

## Release candidate b392218 against the v0.2.9 baseline (2026-12-07)

The second release pair, on one runner at the candidate carrying the
sidecar status fix: baseline v0.2.9 measured 5824 KiB idle and 8672 KiB
with 20 Pods, candidate `b392218` 7036 and 9644 KiB, restarts 0/0. The
step repeats the localised wave signature: RssFile +960/+912 (binary text
layout) and RssAnon +252/+60 (steady-state feature state, not scaling with
the Pod count). Both budgets hold (10240 idle, 15360 with Pods).
[RSS release pair](https://github.com/telotonet/krabkube/actions/runs/47714896326)

## Final candidate f87774b against the v0.2.9 baseline (2026-12-07)

The release pair for the final v0.2.10 SHA, on one runner: baseline v0.2.9
measured 5832 KiB idle and 8636 KiB with 20 Pods, candidate `f87774b` 6912
and 9580 KiB, restarts 0/0. The step repeats the localised wave signature:
RssFile +832/+780 (binary text layout) and RssAnon +248/+164 (steady-state
feature state, not scaling with the Pod count). Both budgets hold
(10240 idle, 15360 with Pods). The rerun of the same Rust tree measured at
b392218 (7036 and 9644 KiB) stayed inside the measurement noise.
[RSS release pair](https://github.com/telotonet/krabkube/actions/runs/47721840604)

## Resize actuation a1b883c against the v0.2.9 baseline (2026-12-07)

The release-gate pair for the live-resize wave, on one runner: baseline
v0.2.9 measured 5824 KiB idle and 8572 KiB with 20 Pods, candidate
`a1b883c` 6972 and 9576 KiB, restarts 0/0. The step keeps the localised
wave signature: RssFile +896/+784 (binary text layout) and RssAnon
+252/+220 (steady-state feature state, not scaling with the Pod count).
Against the same-tree pair measured at `7f1653a` (6940 and 9560 KiB) the
delta is +32/+16 KiB, inside the measurement noise: the CPU and memory
in-place resize acts add no measurable steady-state cost. Both budgets
hold (10240 idle, 15360 with Pods).
[RSS release pair](https://github.com/telotonet/krabkube/actions/runs/47795606908)

## CI churn soak on the released worker (v0.2.10, 2026-12-10)

First live run of the churn gate (`worker-memory.yml` with `CHURN=12`, dispatched
on commit `85b5761`, which installs the released v0.2.10 binary): twelve rolling
restarts of the 20-Pod deployment on the 1 GB QEMU worker, 3 min 37 s of churn
inside a 15 min 27 s job. The agent measured 7032 KiB idle and 9620 KiB with 20
Pods (RssAnon 3356, RssFile 6264) before the churn, and 11612 KiB after it
(RssAnon 5344, RssFile 6268). The twelve samples ran 10872 to 11636 KiB with a
high-water mark of 12076 KiB; the peak sample was 11668 KiB, inside the
existing 15360 KiB budget for 20 Pods, and the least-squares slope over samples
5 to 12 was 5.5 KiB per rollout against the 40 gate. Most of the growth lands
in the early restarts (9620 before the churn to 11220 after four) and the tail
stays in a 220 KiB band, and it is anon-dominated: +1988 RssAnon against +4
RssFile. Container restarts stayed 0 and the agent PID never moved. The
workflow schedules the same gate on the release daily at 05:00 UTC.
[churn soak run](https://github.com/telotonet/krabkube/actions/runs/48355516914)

## Main 0696ed0 against v0.2.10 with candidate churn (2026-12-10)

One QEMU CI runner measured both binaries with 20 Pods and the same 180-second
settle time. Idle VmRSS rose from 7008 to 7108 KiB (+100), with RssAnon
1052 to 1024 KiB and RssFile 5956 to 6084 KiB. With 20 Pods, VmRSS rose
from 9580 to 9748 KiB (+168), with RssAnon 3316 to 3356 KiB and RssFile
6264 to 6392 KiB. Both runs stayed within the 10240 KiB idle and 15360 KiB
loaded budgets, with zero container restarts.

The paired run exercised 36 rolling restarts on the candidate. All 36
samples were present. Sampled VmRSS ranged from 11020 to 12008 KiB, with
a process high-water mark of 12884 KiB. The least-squares slope over
rollouts 5–36 was +12.0 KiB per rollout, below the 40 KiB gate. The agent
PID stayed constant and the final deployment reported zero container
restarts. After churn, VmRSS was 11944 KiB, up 2196 KiB from the 20-Pod
snapshot (+2192 RssAnon, +4 RssFile).

The release was measured at idle and with 20 Pods in this pair. Its
12-rollout soak above ran in a separate job. A matched churn run is needed
to compare the two binaries' memory growth under rollouts.
[Paired RSS and candidate churn run](https://github.com/telotonet/krabkube/actions/runs/48477040610)

The scheduled churn soak builds the checked-out main revision and measures its
RSS over 12 rollouts. Find the samples in the `worker-krab` artifact.
The workflow installs its build and QEMU packages from the runner's Ubuntu APT
sources so a third-party package repository outage cannot block the setup.

To measure the selected ref by itself over 12 rollouts:

```sh
gh workflow run worker-memory.yml --ref main -f churn=true
```

The `worker-krab` artifact includes the checksum of the binary copied into the VM.
For manual churn, set `churn_rollouts` to a positive decimal integer without
leading zeros. Run `dual_stack`, `port_forward` and `install_lifecycle` in
separate workflow runs from churn.

To run 36 rollouts on both the released worker and main in the same job:

```sh
gh workflow run worker-memory.yml --ref main -f candidate=true -f churn=true -f churn_rollouts=36
```

The release samples are in the `worker-krab-baseline` artifact and the
candidate samples are in `worker-krab`.

To collect memory mappings at idle, with 20 Pods and after churn, build both
revisions from source and enable `smaps`:

```sh
gh workflow run worker-memory.yml --ref main -f candidate=true -f churn=true \
  -f churn_rollouts=36 -f smaps=true \
  -f baseline_sha=8aff8e89c7c5bbacad99e33e89965c1e34fd428b
```

Both artifacts record the pinned BusyBox manifest digest and the mapping
path, permissions, offset, size, RSS and anonymous RSS. Compare
`nonanonymous_kib` by path and permissions to locate the difference. Compare
the sum with `RssFile` from the adjacent status sample and record any
residual separately. The kernel reads these counters at different times,
and shared memory can also contribute to non-anonymous mapping RSS.

Each snapshot has a second table for mappings without a file path. Group its
`anonymous_kib` by label and permissions to compare `[heap]`, `[stack]`,
and unnamed or kernel-labeled mappings between snapshots. Unnamed mappings
appear as `[anonymous]`. Sum `anonymous_kib` across both tables when
comparing with `RssAnon`, since file mappings can include private anonymous
pages. The mapping labels alone do not identify the allocations responsible
for the growth.

When changing the release profile, use the unchanged source revision as
`baseline_sha` to isolate the compiler setting. Compare the executable
`LOAD` segment and `.text` section with `readelf -W -l -S` on the two Linux
binaries. These sizes describe the file and its mapped address range.
Use the QEMU samples to measure how much of that mapping becomes resident.

## Matched 36-rollout churn: main 60c20ef against v0.2.10 (2026-12-10)

One QEMU CI runner measured both binaries with the same 20-Pod deployment,
180-second settle and 36 rolling restarts in one job. The released v0.2.10
baseline measured 6964 KiB idle and 9628 KiB with 20 Pods (RssAnon 1008 and
3364, RssFile 5956 and 6264). After churn its VmRSS was 11760 KiB
(+2132 from the 20-Pod snapshot, +2128 RssAnon, +4 RssFile); all 36 samples
were present, 10780 to 11940 KiB, high-water mark 12716 KiB, and the
least-squares slope over rollouts 5–36 was 14.2 KiB per rollout.

The candidate (main at `60c20ef`) measured 7108 KiB idle and 9772 KiB with
20 Pods (RssAnon 1024 and 3380, RssFile 6084 and 6392), deltas of +144 KiB
on both snapshots. RssFile accounts for 128 KiB of the delta and RssAnon
accounts for 16 KiB. Under churn its samples ran 11120 to 12028 KiB, with
a high-water mark of 12812 KiB. The slope over rollouts 5–36 was 9.5 KiB per rollout, below the release's own
14.2 and far below the 40 gate. Post-churn VmRSS was 11940 KiB, up 2168
from its 20-Pod snapshot (+2164 RssAnon, +4 RssFile), the same shape as the
baseline. Both sides kept every budget (10240 idle, 15360 loaded, peak
sample 12028) and reported zero container restarts with a stable agent PID.

No memory-growth regression: the candidate's churn slope is lower than the
release's measured in the same job, and the steady-state delta is
dominated by RssFile, matching the earlier 7008→7108 pair. As of
2026-12-10, the workflow was active and GitHub Actions listed no runs
triggered by the daily schedule.
[Matched paired churn run](https://github.com/telotonet/krabkube/actions/runs/48483733651)

## Matched 36-rollout churn for main 2be9ddb and v0.2.10 (2026-12-11)

The same QEMU runner measured the published v0.2.10 binary first and
the candidate built from `2be9ddb` second. Both measurements used a
20-Pod Deployment, a 180-second settle, and 36 rolling restarts.

- **Idle.** VmRSS rose from 6960 to 7276 KiB (+316). RssAnon rose from
  1004 to 1064 KiB and RssFile from 5956 to 6212 KiB.
- **20 Pods before churn.** VmRSS rose from 9604 to 9876 KiB (+272).
  RssAnon rose from 3340 to 3408 KiB and RssFile from 6264 to 6468 KiB.
- **During churn.** Sampled VmRSS ranged from 10912 to 11948 KiB on
  v0.2.10 and from 11152 to 12152 KiB on the candidate. The process
  high-water marks were 12952 and 13308 KiB. Least-squares slopes over
  rollouts 5–36 were 13.3 and 13.7 KiB per rollout, both below the
  40 KiB gate.
- **After churn.** VmRSS was 11864 and 12032 KiB (+168). RssAnon was
  5596 and 5564 KiB, and RssFile was 6268 and 6468 KiB. From the 20-Pod
  snapshots to the end of churn, VmRSS grew by 2260 KiB on v0.2.10
  and 2156 KiB on the candidate.

Each measurement included all 36 samples, a stable agent PID across
the rollouts, and 20 Running Pods with zero container restarts at the
end. Both builds met the 10240 KiB idle and 15360 KiB loaded budgets.
The difference between slopes is smaller than the variation between the
two release baselines (13.3 and 14.2 KiB per rollout). RssFile accounted
for most of the idle and loaded RSS deltas in both release-first comparisons.
[Paired churn run and artifacts](https://github.com/telotonet/krabkube/actions/runs/48650066158)

### Reverse order on the same pair of builds

A second QEMU job measured `2be9ddb` first and the published v0.2.10
second, with the same workload and settings. The values below are listed
in release-to-candidate order for comparison with the first run.

- **Idle.** VmRSS was 6984 → 7244 KiB (+260), RssAnon was 1028 → 1032
  KiB and RssFile was 5956 → 6212 KiB.
- **20 Pods before churn.** VmRSS was 9648 → 9804 KiB (+156), RssAnon
  was 3384 → 3336 KiB and RssFile was 6264 → 6468 KiB.
- **During churn.** Sampled VmRSS ranged from 10976 to 11916 KiB on the
  release and from 11244 to 12104 KiB on the candidate. VmHWM was 12744 →
  12936 KiB, and slopes over rollouts 5–36 were 16.5 → 9.2 KiB per
  rollout. Both measurements passed the 40 KiB slope gate.
- **After churn.** VmRSS was 11876 → 12032 KiB (+156), RssAnon was
  5608 → 5564 KiB and RssFile was 6268 → 6468 KiB.

Both measurements passed the agent PID check and finished with 36 samples,
20 Running Pods and zero container restarts. Both builds met the idle and
loaded budgets. With either order, the candidate used 156–272 KiB more RSS
with 20 Pods and 156–168 KiB more after churn, with the largest differences
in RssFile. The slope difference changed from +0.4 to −7.3 KiB per
rollout. These two pairs leave the effect of run order on the slope
undetermined.
[Reverse-order churn run and artifacts](https://github.com/telotonet/krabkube/actions/runs/48665173260)

### Resident mappings of the worker binary

A release-first QEMU pair captured `/proc/<pid>/smaps` after the cache drop
at each snapshot. Both guests ran kernel 6.8.0-147-generic. The installed
baseline binary matched the published x86_64 v0.2.10 binary by SHA-256.
The candidate was built from `9c04b39`, which adds only measurement
code to `2be9ddb`. Values below are in KiB.

- **Idle.** VmRSS was 7000 → 7244 (+244). RssFile was 5956 → 6212 (+256),
  comprising +172 from the executable mapping and +84 from the second
  read-only mapping of `/usr/local/bin/krab`.
- **20 Pods.** VmRSS was 9620 → 9900 (+280). RssFile was 6264 → 6468 (+204),
  comprising +120 from the executable mapping and +84 from the same
  read-only mapping.
- **After 36 rollouts.** VmRSS was 11840 → 12056 (+216). RssFile was
  6268 → 6468 (+200), comprising +116 from the executable mapping and
  +84 from the same read-only mapping.

At each snapshot, the binary's mappings accounted for all but 4 KiB of
process RssFile, measured as the sum of their `Rss - Anonymous` values.
The `[vdso]` mapping accounted for the remaining 4 KiB in both builds.
The candidate's executable and second read-only ELF segments grew by
47328 and 10608 bytes on disk. The pair leaves the contributions of
source changes and the build environment unresolved.

Both builds met the 10240 KiB idle and 15360 KiB loaded budgets. Each
series had 36 samples, a stable PID and 20 Running Pods with zero
restarts. The slopes over rollouts 5–36 were 14.6 → 12.2 KiB/rollout at a
40 KiB/rollout gate.
[Paired mapping snapshots and ELF headers](https://github.com/telotonet/krabkube/actions/runs/48678816618)

### Both revisions built on the measurement runner

The QEMU job built the baseline from the v0.2.10 tag (`8aff8e8`) and
the candidate from `9c04b39` using Rust 1.100.1, the same musl toolchain,
and locked dependencies for each revision. Both builds used the same Cargo
release profile. Both guests ran kernel 6.8.0-147-generic. The job measured
the baseline first. The candidate's SHA-256 matched the earlier pair. The rebuilt
baseline had SHA-256
`ab59f1207240b2daf0f7807f7828247e55dda2747e95ba28ec1ed13ff298a61e`.

- **Idle.** VmRSS was 7064 → 7264 KiB (+200). RssFile was
  6020 → 6212 KiB (+192), with +176 in the executable mapping and
  +16 in the second read-only mapping of `krab`.
- **20 Pods.** VmRSS was 9712 → 9828 KiB (+116). RssFile was
  6328 → 6468 KiB (+140), with +124 and +16 in those mappings.
- **After 36 rollouts.** VmRSS was 12032 → 12064 KiB (+32). RssFile was
  6332 → 6468 KiB (+136), with +120 and +16 in those mappings.

The binary and the 4 KiB vDSO accounted for all RssFile in each snapshot.
The candidate's executable and second read-only ELF segments grew by
48032 and 10624 bytes. The rebuilt baseline had 64 KiB more RssFile at
each snapshot than the published binary measured in the earlier pair.
A file-backed RSS increase remained with both revisions built on the
same runner. The source and dependency changes responsible for making
those pages resident remain undetermined.

Both builds met the 10240 KiB idle and 15360 KiB loaded budgets. Each
series had 36 samples, a stable PID, and 20 Running Pods with zero
restarts. Sampled peaks were 12068 → 12172 KiB, process high-water marks
were 13084 → 12824 KiB, and slopes over rollouts 5–36 were 14.6 → 13.4
KiB per rollout at a 40 KiB gate.
[Same-runner build and mapping artifacts](https://github.com/telotonet/krabkube/actions/runs/48692989355)

### ELF growth across revisions

The release builds used Rust 1.100.1, musl 1.2.4-2, and locked dependencies.
At both ends of the nine-revision series, the binary SHA-256 and ELF load
segments matched the QEMU pair above. From `8aff8e8` to `2be9ddb`, the
executable segment grew by 48032 bytes. The largest increase between
sampled revisions was 13696 bytes from `4809f23` to `281ac7c`.
[Nine-revision ELF artifacts](https://github.com/telotonet/krabkube/actions/runs/48702887140)

A five-revision run reproduced both binaries for that range. The
executable segment changed by +640 bytes at `71e8e43`, −1088 at
`7880194`, and zero at `fe30c5a`. Preserving node pressure across agent
restarts in `281ac7c` added 14144 bytes to the executable segment and
2848 bytes to the second read-only segment. These measurements cover ELF
file sizes.
[Five-revision ELF artifacts](https://github.com/telotonet/krabkube/actions/runs/48704934972)

### Resident mappings across the largest ELF increase

A paired QEMU run measured `4809f23` first and `281ac7c` second with
kernel 6.8.0-147-generic, 20 Pods, and no rollouts. Both binary SHA-256
hashes and all four ELF load segments matched the five-revision run.
Both workers met the 10240 KiB idle and 15360 KiB loaded budgets.
Each had 20 Running Pods, zero restarts, and a stable agent PID across
the two snapshots.

- **Idle.** VmRSS was 7136 → 7320 KiB (+184). RssFile was
  6084 → 6276 KiB (+192), with +204 in the executable mapping.
- **20 Pods.** VmRSS was 9792 → 9876 KiB (+84). RssFile was
  6392 → 6532 KiB (+140), with +152 in the executable mapping.

The second read-only mapping lost 12 KiB in both snapshots. The first
read-only mapping and vDSO contributed 184 KiB and 4 KiB in each
snapshot. The four mappings accounted for all RssFile.
[Four-commit QEMU comparison](https://github.com/telotonet/krabkube/actions/runs/48703354527)

### Resident mappings before and after node pressure persistence

A second paired QEMU run measured `fe30c5a` first and its child
`281ac7c` second on kernel 6.8.0-147-generic, with 20 Pods and no
rollouts. Both binary SHA-256 hashes and all four ELF load segments
matched the five-revision run. Both workers met the RSS budgets and
had a stable agent PID, 20 Running Pods, and zero restarts.

- **Idle.** VmRSS was 7056 → 7300 KiB (+244). RssFile was
  6020 → 6276 KiB (+256), with +268 in the executable mapping.
- **20 Pods.** VmRSS was 9688 → 9864 KiB (+176). RssFile was
  6336 → 6532 KiB (+196), with +208 in the executable mapping.

The second read-only mapping lost 12 KiB in both snapshots. The first
read-only mapping and vDSO again accounted for 184 KiB and 4 KiB,
respectively, in every snapshot. The three binary mappings and vDSO
accounted for all RssFile. The single-commit comparison reproduced
the increase across the change that added node pressure persistence.
The parent ran first, and the functions behind the additional resident
pages remain unidentified.
[Parent-child QEMU comparison](https://github.com/telotonet/krabkube/actions/runs/48707088985)

### Current worker after 36 rollouts

One QEMU job measured published v0.2.10 first and `c72ab4f` second,
with 20 Pods and kernel 6.8.0-147-generic in both guests. Values below
are in KiB.

- **Idle.** VmRSS was 7000 → 7148 (+148), RssAnon was 1044 → 1064,
  and RssFile was 5956 → 6084.
- **20 Pods before churn.** VmRSS was 9560 → 9704 (+144), RssAnon was
  3296 → 3368, and RssFile was 6264 → 6336.
- **During churn.** Sampled VmRSS ranged from 11084 to 11944 on the
  release and from 10908 to 11968 on the candidate. VmHWM was 12872 →
  12684. Slopes over rollouts 5–36 were 11.9 → 12.7 KiB per rollout
  against a 40 KiB gate.
- **After churn.** VmRSS was 11776 → 11968 (+192), RssAnon was
  5508 → 5632, and RssFile was 6268 → 6336.

Both series met the 10240 KiB idle and 15360 KiB loaded budgets, passed
the agent PID check at all 36 samples, and finished with 20 Running Pods
and zero container restarts. Compared with the two earlier pairs on
`2be9ddb`, the release-to-candidate VmRSS gaps were smaller at idle and
with 20 Pods and larger after churn. RssAnon accounted for 124 of the
192 KiB post-churn gap. This pair used one run order and provides one
measurement per build.
[Paired QEMU run and artifacts](https://github.com/telotonet/krabkube/actions/runs/48724368711)

### Churn before and after consolidating node registration

One QEMU job built `08529bb` and `05b2d9c` with Rust 1.100.1, the
same musl toolchain, and locked dependencies. The worker code at
`05b2d9c` matches `c72ab4f`. Both guests ran kernel
6.8.0-147-generic, with `08529bb` measured first. Values below are in KiB.

- **Idle.** VmRSS was 7208 → 7124 (−84), RssAnon was 996 → 1040,
  and RssFile was 6212 → 6084.
- **20 Pods before churn.** VmRSS was 9896 → 9788 (−108), RssAnon
  was 3428 → 3452, and RssFile was 6468 → 6336.
- **During churn.** Sampled VmRSS ranged from 11172 to 12152 on the
  baseline and from 11080 to 12000 on the candidate. VmHWM was
  12804 → 13160. Slopes over rollouts 5–36 were 15.8 → 11.1 KiB
  per rollout against a 40 KiB gate.
- **After churn.** VmRSS was 12004 → 12000 (−4), RssAnon was
  5536 → 5664 (+128), and RssFile was 6468 → 6336 (−132).

Both series met the 10240 KiB idle and 15360 KiB loaded budgets, passed
the agent PID check at all 36 samples, and finished with 20 Running Pods
and zero container restarts. The file-backed decrease offset the anonymous
increase in the final snapshot. The pair used one run order and one
measurement per build. The candidate guest also ran `fwupd` by the
final snapshot, so the comparison uses agent process RSS.
[Parent-child QEMU churn run and artifacts](https://github.com/telotonet/krabkube/actions/runs/48735324118)

### Main afa9d0d after 36 rollouts (2026-12-18)

One QEMU job measured published v0.2.10 first and `afa9d0d` second.
Both guests ran kernel 6.8.0-155-generic and used the same pinned
BusyBox image from Amazon ECR Public. Values below are in KiB.

- **Idle.** VmRSS was 7004 → 7288 (+284), RssAnon was 1048 → 1076,
  and RssFile was 5956 → 6212.
- **20 Pods before churn.** VmRSS was 9620 → 9784 (+164), RssAnon
  was 3356 → 3324, and RssFile was 6264 → 6460.
- **During churn.** Sampled VmRSS ranged from 10864 to 11856 on
  v0.2.10 and from 11092 to 12128 on `afa9d0d`. VmHWM was
  12648 → 12828. Slopes over rollouts 5–36 were 14.6 → 15.3 KiB
  per rollout, with a limit of 40 KiB per rollout.
- **After churn.** VmRSS was 11760 → 11912 (+152), RssAnon was
  5492 → 5448, and RssFile was 6268 → 6464.

Both builds met the 10240 KiB idle and 15360 KiB loaded budgets,
passed the agent PID check at all 36 rollouts, and finished with 20
ready, running Pods and zero container restarts. File-backed memory
accounted for most of the idle gap. After churn, RssFile was 196 KiB
higher and RssAnon was 44 KiB lower.
The comparison covers one run per build with the release measured first.
[Paired QEMU run and artifacts](https://github.com/telotonet/krabkube/actions/runs/50239454424)

### Main dfd4f6b after 36 rollouts (2026-12-18)

One QEMU job built the v0.2.10 tag (`8aff8e8`) and `dfd4f6b` from
source with locked dependencies and the same musl toolchain. The baseline
ran first. Both guests ran kernel 6.8.0-155-generic and used
`ghcr.io/telotonet/krab-busybox:1.37`. The harness verified the SHA-256
of each installed binary against its runner build. All RSS values are in KiB.

- **Idle.** VmRSS was 7048 → 7212 (+164), RssAnon was 1028 → 1064,
  and RssFile was 6020 → 6148.
- **20 Pods before churn.** VmRSS was 9752 → 9800 (+48), RssAnon was
  3424 → 3404, and RssFile was 6328 → 6396.
- **During churn.** Sampled VmRSS ranged from 10996 to 11960 on v0.2.10
  and from 11296 to 12072 on `dfd4f6b`. The final sampled VmHWM was
  12868 → 12756. Slopes over rollouts 5–36 were 13.8 → 14.8 KiB per
  rollout against a limit of 40 KiB per rollout.
- **After churn.** VmRSS was 11888 → 12036 (+148), RssAnon was
  5556 → 5636, and RssFile was 6332 → 6400.

Both builds met the 10240 KiB idle and 15360 KiB loaded budgets,
kept the same agent PID throughout their 36 rollouts, and finished with
20 ready, running Pods and zero container restarts. The candidate's
148 KiB post-churn increase comprised 80 KiB of anonymous memory and
68 KiB of file-backed memory. This comparison covers one run per revision
in baseline-first order.
[Paired QEMU run and artifacts](https://github.com/telotonet/krabkube/actions/runs/50306946664)

#### Same builds in reverse order

A second QEMU job measured `dfd4f6b` first and v0.2.10 second with the
same kernel and workload image tag. Both installed binary hashes matched
their corresponding hashes from the first job. Values below are listed
in release → candidate order and are in KiB.

- **Idle.** VmRSS was 7024 → 7260 (+236), RssAnon was 1004 → 1112,
  and RssFile was 6020 → 6148.
- **20 Pods before churn.** VmRSS was 9744 → 9780 (+36), RssAnon was
  3416 → 3384, and RssFile was 6328 → 6396.
- **During churn.** Sampled VmRSS ranged from 11028 to 12036 on v0.2.10
  and from 11040 to 12072 on `dfd4f6b`. The final sampled VmHWM was
  12948 → 12960. Slopes over rollouts 5–36 were 13.6 → 16.0 KiB per
  rollout.
- **After churn.** VmRSS was 12004 → 12076 (+72), RssAnon was
  5672 → 5676, and RssFile was 6332 → 6400.

Both builds passed the RSS and slope budgets and the agent PID check
at all 36 rollouts. Each finished with 20 ready, running Pods and zero
container restarts. In both orders, file-backed RSS was 128 KiB higher
at idle and 68 KiB higher after churn. The post-churn anonymous RSS
gap was 80 KiB in the first run and 4 KiB in the reverse run. Each order
was measured once and the workload image digest was not recorded.
[Reverse-order QEMU run and artifacts](https://github.com/telotonet/krabkube/actions/runs/50322260640)

#### File-backed RSS by mapping

A third, release-first QEMU pair used kernel 6.8.0-155-generic and pinned
the BusyBox workload to manifest
`sha256:aa0fa572d0630601cc88d8f42cd617c4703cef2448bef4a1dbfdcd7c64c39e8a`.
The installed v0.2.10 and `dfd4f6b` binary hashes matched both previous
pairs. Each agent kept one PID through 36 rollouts and finished with
20 ready, running Pods and zero container restarts.

The table gives release → candidate values in KiB. File-backed RSS for
each mapping is its `Rss - Anonymous` in `smaps`.

| Phase | VmRSS | RssFile | `krab` executable (`r-xp`) | `krab` read-only (`r--p`) |
|---|---:|---:|---:|---:|
| Idle | 7092 → 7212 | 6020 → 6148 (+128) | 5284 → 5468 (+184) | 732 → 676 (−56) |
| 20 Pods before churn | 9732 → 9800 | 6328 → 6396 (+68) | 5592 → 5716 (+124) | 732 → 676 (−56) |
| After 36 rollouts | 11972 → 12072 | 6332 → 6400 (+68) | 5596 → 5720 (+124) | 732 → 676 (−56) |

The two sets of mappings for `/usr/local/bin/krab` explain the full
RssFile difference in all three snapshots. Subtracting the sum of the
captured file mappings from process RssFile leaves 4 KiB in each snapshot
on both builds. The executable mapping itself was 6372 → 6556 KiB in size.

Sampled churn VmRSS peaked at 12024 → 12084 KiB, with a slope of
12.6 → 13.2 KiB per rollout over rollouts 5–36. Both builds met the
idle, loaded, and slope limits. The final sampled VmHWM was 12672 → 12920 KiB.
[Paired QEMU run and smaps artifacts](https://github.com/telotonet/krabkube/actions/runs/50337777577)

### Main fc82b62 against published v0.2.10 after 36 rollouts (2026-12-19)

One QEMU job measured the published v0.2.10 binary first and built
`fc82b62` with locked dependencies for `x86_64-unknown-linux-musl`.
The harness verified the installed candidate binary against the runner
build by SHA-256. Both guests ran kernel 6.8.0-155-generic and used
`ghcr.io/telotonet/krab-busybox:1.37`. All memory values are in KiB.

- **Idle.** VmRSS was 6972 → 7244 (+272), RssAnon was 1016 → 1032,
  and RssFile was 5956 → 6212.
- **20 Pods before churn.** VmRSS was 9684 → 9928 (+244), RssAnon was
  3420 → 3464, and RssFile was 6264 → 6464.
- **During churn.** Sampled VmRSS ranged from 11144 to 11988 on v0.2.10
  and from 11312 to 12036 on `fc82b62`. The final sampled VmHWM was
  13204 → 12888. Slopes over rollouts 5–36 were 13.7 → 11.5 KiB per
  rollout against a limit of 40 KiB per rollout.
- **After churn.** VmRSS was 11972 → 11944 (−28), RssAnon was
  5704 → 5480, and RssFile was 6268 → 6464.

Both workers met the 10240 KiB idle and 15360 KiB loaded budgets, kept
their agent PID through all 36 rollouts, and finished with 20 ready,
running Pods and zero container restarts. File-backed memory accounted
for 256 KiB of the 272 KiB idle increase and 200 KiB of the 244 KiB
increase with 20 Pods. This comparison covers one run per build. The
workload image digest and mapping-level RSS were unrecorded.
[Paired QEMU run and artifacts](https://github.com/telotonet/krabkube/actions/runs/50403432388)

### Main caed075 against a source build of v0.2.10 (2026-12-19)

One QEMU job built v0.2.10 (`8aff8e89`) and `caed075` with locked
dependencies for `x86_64-unknown-linux-musl`, then measured v0.2.10
first. The harness verified each installed binary against its runner
build by SHA-256. Both guests ran kernel 6.8.0-155-generic and used the
BusyBox manifest `sha256:aa0fa572d0630601cc88d8f42cd617c4703cef2448bef4a1dbfdcd7c64c39e8a`.
Each agent kept its PID through all 36 rollouts and finished with 20
ready Pods and zero container restarts. Values are baseline → candidate
in KiB.

- **Idle.** VmRSS was 7112 → 7228 (+116), RssAnon 1092 → 1016,
  and RssFile 6020 → 6212 (+192).
- **20 Pods before churn.** VmRSS was 9672 → 9940 (+268), RssAnon
  3344 → 3476, and RssFile 6328 → 6464 (+136).
- **After 36 rollouts.** VmRSS was 11920 → 12116 (+196), RssAnon
  5588 → 5652, and RssFile 6332 → 6464 (+132).

In all three snapshots, the executable and read-only mappings of
`/usr/local/bin/krab` accounted for the full RssFile increase.
Executable file-backed RSS (`Rss - Anonymous` in `smaps`) increased
by 252 KiB at idle, 196 KiB with 20 Pods, and 192 KiB after churn.
Read-only file-backed RSS fell by 60 KiB in each snapshot. The
executable mapping grew from 6372 to 6560 KiB. Subtracting the
captured file mappings from process RssFile left 4 KiB in every
snapshot of both builds. This pair reproduces the direction of the
file-backed increase using source builds and locates it in the binary
mappings. The contribution of individual code changes remains unknown.

Sampled churn VmRSS peaked at 11936 → 12172 KiB, and the final sampled
VmHWM was 12772 → 13092 KiB. The slope over rollouts 5–36 was
10.7 → 8.2 KiB per rollout. Both builds stayed within 10240 KiB at idle,
15360 KiB under load and churn, and 40 KiB per rollout. This comparison
covers one run per build.
[Paired QEMU run and smaps artifacts](https://github.com/telotonet/krabkube/actions/runs/50416362934)

### Matched release profiles on ffe5277 (2026-12-19)

One Linux runner built five locked `x86_64-unknown-linux-musl` binaries
with rustc 1.100.1 (`20ddd0171`) and musl-tools 1.2.4-2. At
`opt-level = "s"`, the `.text` section grew
from 6,524,423 bytes on v0.2.10 to 6,567,783 before the serde dependency
update (`281ac7c`), then to 6,570,407 after the lockfile-only update
(`c57eeef`). The last build with `"s"` (`ffe5277`) reached 6,715,111
bytes. The dependency update accounted for 2,624 of the 190,688 added
bytes. The executable `LOAD` segment grew by the same amounts. Changing
`ffe5277` to `opt-level = "z"` cut both `.text` and the executable
segment by 1,019,152 bytes and reduced the binary from 8,721,648 to
8,013,040 bytes.
[Linux ELF run and artifacts](https://github.com/telotonet/krabkube/actions/runs/50426408827)

A separate QEMU job compared `ffe5277` with `3bf9e7b` on kernel
6.8.0-155-generic, using the release profiles `"s"` and `"z"` respectively.
Both guests used the same pinned BusyBox manifest and retained their
respective agent PIDs through 36 rollouts. Each finished with 20 ready
Pods and zero container restarts. Values are baseline → candidate in KiB.

- **Idle.** VmRSS 7252 → 7016, RssAnon 1040 → 1124, RssFile 6212 → 5892.
- **20 Pods.** VmRSS 9872 → 9512, RssAnon 3408 → 3432, RssFile 6464 → 6080.
- **After 36 rollouts.** VmRSS 12104 → 11860, RssAnon 5640 → 5780,
  RssFile 6464 → 6080.

The executable mapping shrank from 6560 to 5564 KiB. Its resident
file-backed pages fell by 420 KiB at idle and 484 KiB both with 20 Pods
and after churn. Read-only mappings added 100 KiB to RssFile in each
snapshot. The difference between RssFile and the sum of the captured
file mappings was 4 KiB in all six snapshots.

The sampled churn peak fell from 12112 to 11920 KiB and final VmHWM
fell from 13168 to 12760 KiB. The slope over rollouts 5–36 increased
from 10.8 to 17.5 KiB per rollout and stayed within the 40 KiB per
rollout budget.
[36-rollout run and smaps artifacts](https://github.com/telotonet/krabkube/actions/runs/50426408630)

A second pair used the same revisions, workload image and kernel with
48 rollouts. The SHA-256 digest of each installed binary matched its
counterpart in the first run. Both agents again kept their PIDs and
finished with 20 ready Pods and zero container restarts.

- **Idle.** VmRSS 7288 → 6924, RssAnon 1076 → 1032, RssFile 6212 → 5892.
- **20 Pods.** VmRSS 9872 → 9508, RssAnon 3408 → 3428, RssFile 6464 → 6080.
- **After 48 rollouts.** VmRSS 12308 → 11960, RssAnon 5844 → 5880,
  RssFile 6464 → 6080.

The sampled churn peak fell from 12396 to 11968 KiB and final VmHWM
fell from 13296 to 12860 KiB. In the second pair the slope was 13.8 →
14.0 KiB per rollout over rollouts 5–36 and 13.1 → 12.7 KiB per rollout
over rollouts 5–48. The reduction in RssFile matched the first pair at
all three measurement points. These runs measured memory and did not
benchmark CPU performance.
[48-rollout run and smaps artifacts](https://github.com/telotonet/krabkube/actions/runs/50435069489)

### Anonymous mappings during 36 rollouts (2026-12-19)

One QEMU job compared source builds of v0.2.10 (`8aff8e89`) and
`017b78a` on kernel 6.8.0-155-generic with the same pinned BusyBox
manifest. Each build kept its agent PID through 36 rollouts and
finished with 20 ready Pods and zero container restarts. Values below
are baseline → candidate in KiB.

- **Idle.** VmRSS 7068 → 6968, RssAnon 1048 → 1076, RssFile 6020 → 5892.
- **20 Pods.** VmRSS 9776 → 9476, RssAnon 3448 → 3396, RssFile 6328 → 6080.
- **After 36 rollouts.** VmRSS 11960 → 11868, RssAnon 5628 → 5788,
  RssFile 6332 → 6080.

The sum of anonymous RSS across both mapping tables matched RssAnon
with a 0 KiB residual in all six snapshots. From 20 Pods to the end
of churn, anonymous RSS grew by 2180 KiB on v0.2.10 and 2392 KiB on
the candidate. Unnamed private writable mappings (`[anonymous] rw-p`)
accounted for 2156 KiB and 2368 KiB of that growth, respectively.
The mapping labeled `[heap]` added 24 KiB on each build. Stack and
file-mapped anonymous pages stayed flat. The snapshots identify the
mapping type and leave allocation sites unresolved.

Peak sampled churn VmRSS was 11976 → 11876 KiB, and the slope over
rollouts 5–36 was 12.3 → 16.3 KiB per rollout. Both builds passed
the idle, load and churn budgets. This comparison covers one run per
build.
[Paired QEMU run and smaps artifacts](https://github.com/telotonet/krabkube/actions/runs/50444265943)

### Main 9751746 against v0.2.10 after 36 rollouts (2026-12-19)

One QEMU job ran source builds of v0.2.10 (`8aff8e89`) and main
(`9751746`), in that order, on kernel 6.8.0-155-generic with the same
pinned BusyBox manifest. Each agent kept its PID through all 36 rollouts
and finished with 20 ready Pods and zero container restarts. Values below
are v0.2.10 → main in KiB.

- **Idle.** VmRSS 7064 → 7008, RssAnon 1044 → 1052, RssFile 6020 → 5956.
- **20 Pods.** VmRSS 9764 → 9532, RssAnon 3436 → 3452, RssFile 6328 → 6080.
- **After 36 rollouts.** VmRSS 11956 → 11656, RssAnon 5624 → 5576,
  RssFile 6332 → 6080.

Peak sampled VmRSS during churn fell from 12072 to 11652 KiB, and final
sampled VmHWM fell from 13232 to 12508 KiB. The VmRSS slope over rollouts
5–36 fell from 14.8 to 11.5 KiB per rollout. Both builds passed the idle
(10240 KiB), load and churn (15360 KiB), and slope (40 KiB per rollout)
limits.

After churn, VmRSS was 300 KiB lower on main. File-backed executable
mappings accounted for 252 KiB of that difference. Anonymous mapping
sums matched RssAnon in all six snapshots. From 20 Pods to the end
of churn, unnamed private writable mappings added 2160 → 2100 KiB and
the mapping labeled `[heap]` added 28 → 24 KiB. This comparison covers
one run per build.
[Paired QEMU run and smaps artifacts](https://github.com/telotonet/krabkube/actions/runs/50493240083)

### Main ed5b422 against v0.2.10 after 48 rollouts (2026-12-20)

One QEMU job ran source builds of v0.2.10 (`8aff8e89`) and main
(`ed5b422`), in that order, on kernel 6.8.0-155-generic with the same
pinned BusyBox manifest. Each agent kept its PID through 48 rollouts
and finished with 20 ready Pods and zero container restarts. Values are
v0.2.10 → main in KiB.

- **Idle.** VmRSS 7096 → 6992, RssAnon 1076 → 1036, RssFile 6020 → 5956.
- **20 Pods.** VmRSS 9732 → 9520, RssAnon 3404 → 3440, RssFile 6328 → 6080.
- **After 48 rollouts.** VmRSS 12128 → 11664, RssAnon 5796 → 5584,
  RssFile 6332 → 6080.

Sampled churn VmRSS peaked at 12192 → 11676 KiB. Final VmHWM increased
from 12680 to 12736 KiB. Main first reached that high-water mark by the
eighth rollout sample. Both builds passed the idle (10240 KiB), load
and churn (15360 KiB), and slope (40 KiB per rollout) limits. The
least-squares VmRSS slope was 10.5 → 6.9 KiB per rollout over rollouts
5–36, 21.6 → 16.3 over 37–48, and 11.3 → 5.4 over 5–48. The last
12 samples still had a positive slope on both builds. The run leaves
convergence and repeatability of the VmHWM increase unresolved.

From 20 Pods to the final snapshot, `smaps` recorded anonymous RSS
growth of 2392 → 2124 KiB. Unnamed private writable mappings accounted
for 2364 → 2096 KiB of that growth and the mapping labeled `[heap]`
added 28 KiB on each build. The anonymous mapping sums matched RssAnon
in five snapshots and exceeded it by 20 KiB in the 20-Pod snapshot on
main. After churn, executable file-backed RSS was 292 KiB lower on
main and read-only file-backed RSS was 40 KiB higher, accounting for
the 252 KiB reduction in RssFile.
[Paired QEMU run and smaps artifacts](https://github.com/telotonet/krabkube/actions/runs/50555122199)

### Repeat 48-rollout comparison and 96-rollout soak (2026-12-20)

The repeat pair used the same build commits, guest kernel, and pinned
BusyBox manifest as the first pair. Both agents kept their PIDs through
48 rollouts and finished with 20 ready Pods and zero container restarts.
Values are v0.2.10 → `ed5b422` in KiB.

- **Idle.** VmRSS 7060 → 7048.
- **20 Pods.** VmRSS 9756 → 9552.
- **After 48 rollouts.** VmRSS 12004 → 11516, RssAnon 5672 → 5436,
  RssFile 6332 → 6080.

Sampled churn VmRSS peaked at 12112 → 11684 KiB. VmHWM rose from 12728
to 12908 KiB, a 180 KiB increase compared with the 56 KiB increase in
the first pair. The least-squares VmRSS slope was 12.9 → 6.6 KiB per
rollout over rollouts 5–36, 4.4 → 0.4 over 37–48, and 9.6 → 6.7 over
5–48. Both builds passed the memory budgets. VmHWM increased and
sampled VmRSS decreased in both pairs.
[Repeat paired QEMU run and smaps artifacts](https://github.com/telotonet/krabkube/actions/runs/50562430587)

A separate 96-rollout run used `ed5b422` and the BusyBox 1.37 tag.
The same agent PID served all 96 rollouts and finished with 20 ready
Pods and zero container restarts. VmRSS was 7016 KiB at idle, 9512 KiB
with 20 Pods, and 11588 KiB after churn. Sampled VmRSS peaked at
11752 KiB. VmHWM reached 12948 KiB at rollout 76 and held through
rollout 96. The VmRSS slope was 2.883 KiB per rollout over rollouts
5–96, 0.080 over 49–72, and 0.835 over 73–96. The run passed the memory
budgets and shows slower growth in the later windows. Convergence
beyond 96 rollouts remains unverified.
[96-rollout QEMU run and artifact](https://github.com/telotonet/krabkube/actions/runs/50562440126)

To locate changes in VmHWM within a rollout, set `churn_phase_sha` to
the full candidate commit in a paired `smaps` run. The workflow builds
that commit and `baseline_sha` from source and uses the pinned BusyBox
digest for both workers:

```bash
gh workflow run worker-memory.yml --ref main -f candidate=true -f churn=true \
  -f churn_rollouts=48 -f smaps=true \
  -f baseline_sha="$(git rev-parse v0.2.10^{commit})" \
  -f churn_phase_sha="$(git rev-parse ed5b422^{commit})"
```

Each artifact adds `churn-phase` records before the restart request and
after `kubectl rollout status` reports readiness. The `churn` record
still follows the 15-second settle period and feeds the existing RSS
budgets. A change in VmHWM places the process high-water mark between
two observations. VmRSS at either boundary is the resident size at that
instant, so these samples cannot identify the allocation behind a peak.

### Rollout phase comparison (2026-12-20)

One QEMU job ran v0.2.10 (`8aff8e89`) followed by `ed5b422` on guest
kernel 6.8.0-155-generic with the same pinned BusyBox digest. Each agent
kept its PID through 48 rollouts and finished with 20 ready Pods and
zero container restarts. The run recorded 144 boundary samples per
build. Values below are v0.2.10 → `ed5b422`.

- **VmRSS.** Idle 7052 → 7048 KiB, 20 Pods 9824 → 9572 KiB, and
  after churn 12132 → 11604 KiB. The sampled peak was 12552 → 12088 KiB
  across all three boundaries and 12212 → 11708 KiB after the
  15-second settle. Both builds passed the memory and slope budgets.
  The settled VmRSS slope across rollouts 5–48 was 11.0 → 3.3 KiB per
  rollout.
- **VmHWM.** The mark before the first restart was 10296 → 10096 KiB.
  It increased by 3068 → 2544 KiB across nine → four steps. Every step
  occurred between the sample before the restart request and the sample
  after readiness. The final mark was 13364 → 12640 KiB, first observed
  at readiness on rollout 45 → 10.

The candidate's final VmHWM was 724 KiB lower in this run. The two
earlier pairs without phase sampling had increases of 56 and 180 KiB.
[Paired QEMU run and phase artifacts](https://github.com/telotonet/krabkube/actions/runs/50569970374)

### Reverse-order rollout phase comparison (2026-12-20)

A second QEMU job ran `ed5b422` first and v0.2.10 second. Each build's
binary checksum matched the forward run. The guest kernel and pinned
BusyBox digest also matched. Each agent kept its PID through all 48
rollouts, recorded 144 boundary samples, and finished with 20 ready
Pods and zero container restarts. Values below are v0.2.10 → `ed5b422`.

- **VmRSS.** Idle 7112 → 6992 KiB, 20 Pods 9688 → 9528 KiB, and after
  churn 12260 → 11560 KiB. The sampled peak was 12744 → 12180 KiB
  across all three boundaries and 12276 → 11716 KiB after settling.
  Settled VmRSS grew 11.4 → 3.8 KiB per rollout over rollouts 5–48.
  Both builds passed the memory and slope budgets.
- **VmHWM.** From the sample before the first restart to the final
  sample, the mark grew by 3340 → 2808 KiB, in nine → seven steps.
  Each step appeared between the samples before the restart and after
  readiness. The final mark was 13556 → 12960 KiB, first observed at
  readiness on rollout 48 → 33.

The candidate's final VmHWM was 724 KiB lower in the forward pair and
596 KiB lower in the reverse pair. Across both pairs, all 29 increases
appeared between the samples before restart and after readiness. One
job in each order leaves the effect of order and run-to-run variability
unresolved. The samples locate the growth window and leave the
allocation source unknown.
[Reverse-order QEMU run and phase artifacts](https://github.com/telotonet/krabkube/actions/runs/50576192719)

### Sampling page faults during rollout

Enable `churn_faults` in a paired `smaps` run to compare the same binary
with and without `perf` recording. Use the full source commit for both
SHA inputs. The workflow builds once with symbols and Rust frame pointers
and runs the control first. For example:

```sh
sha=$(git rev-parse ed5b422^{commit})
gh workflow run worker-memory.yml -f candidate=true -f churn=true \
  -f churn_rollouts=24 -f smaps=true -f churn_faults=true \
  -f baseline_sha="$sha" -f churn_phase_sha="$sha"
```

The worker artifact records the agent PID, VmRSS and VmHWM at the same
phase boundaries as the paired memory benchmark. Each `churn-clock`
record adds a guest monotonic timestamp in nanoseconds. Use those times
to group the `worker-krab-faults` artifact's user-space minor-fault
stacks by rollout and phase, then inspect the windows where VmHWM rose.
Check that the two binary checksums match, the agent PID stays fixed in
each VM and both runs meet the existing budgets. The recording run
reports the loss totals from the raw perf data for `PERF_RECORD_LOST`
and `PERF_RECORD_LOST_SAMPLES`. Both totals must be zero for the run
to pass. The stack artifact is retained if the loss check fails.
Recording covers the agent threads present at attach time.
Frame-pointer stacks can be incomplete in musl or optimized code. Minor
faults identify page touches, including file-backed pages and
copy-on-write. Measuring allocation size or retention requires allocator
instrumentation. Compare the phase measurements with the control to
assess recording overhead and account for run-to-run variance and order.

Two QEMU pairs ran 24 rollouts per series with the control first. In
the first pair, peak VmRSS across phases went from 11960 to 11784 KiB
and VmHWM from 12416 to 12128 KiB. In the repeat, peak VmRSS went from
11844 to 11648 KiB and VmHWM from 12296 to 12324 KiB. Median time from
the pre-restart sample to Ready went from 3.695 to 4.082 s in the first
pair and from 4.363 to 4.958 s in the repeat. A fixed run order and the
variation between pairs limit what can be attributed to recording.
[First QEMU pair](https://github.com/telotonet/krabkube/actions/runs/50584450853)
[Repeat QEMU pair](https://github.com/telotonet/krabkube/actions/runs/50586894086)

The repeat exported all 434651 recorded faults and reported zero for
both perf loss counters. The four pre-Ready windows ending in a new
VmHWM maximum contained 56141 faults. The three most frequent allocator
frames topped 79.2% of those stacks and 79.6% of the stacks in the other
pre-Ready windows. In the first pair those shares were 79.9% and 80.2%.
The raw loss counters were unavailable for that pair. In the repeat,
81.4% of stacks in the new-maximum windows contained only one resolved
frame. These traces show frequent page touches in the allocator. The
allocation sites responsible for peak RSS remain unknown.

### Sampling allocation and retention during rollout

Run a 20-Pod pair with the same diagnostic build, the same workload
digest and jemalloc in both VMs. Both use one arena, disable thread
caches and purge unused pages immediately. Sampling is active only in
the second VM. The normal worker build continues using musl.

The first control with jemalloc's default arena, cache and purge settings
reached 18628 KiB settled RSS and 20380 KiB VmHWM at Ready, exceeding
the 15360 KiB settled RSS budget. The workflow stopped before the
profiling series. [Worker memory run 50594186468](https://github.com/telotonet/krabkube/actions/runs/50594186468)

The retuned control in [worker memory run 50596778301](https://github.com/telotonet/krabkube/actions/runs/50596778301)
reported 12240 KiB idle RSS with 10636 KiB of file-backed mappings in
the unstripped GNU build, 14756 KiB with 20 Pods, a 16564 KiB settled
peak and slopes of 56.7 KiB per rollout over all eight rollouts and
17.6 KiB per rollout over rollouts 5–8. This build cannot fit
the budgets sized for the stripped musl worker, so the jemalloc pair
uses a 20480 KiB peak RSS budget and an 80 KiB per rollout slope. The
normal musl build keeps the 15360 KiB and 40 KiB budgets.
The next control in [worker memory run 50599458330](https://github.com/telotonet/krabkube/actions/runs/50599458330)
reached 16596 KiB settled RSS. The slope was 60.6 KiB per rollout
over all eight rollouts and 86.4 over rollouts 5–8, the budget window.
It exceeded the diagnostic slope budget and stopped before the
profiling series. The workflow now collects the profiling series after
a control RSS budget failure, and the control failure still fails the
job.

The complete [QEMU pair 50601557443](https://github.com/telotonet/krabkube/actions/runs/50601557443)
used the same `ed5b422` ELF and BusyBox digest in both VMs. Each
completed eight rollouts with one agent PID, 20 Ready Pods and zero
container restarts. The control passed. Enabling profiling raised the
settled RSS peak from 16428 to 19720 KiB and the maximum observed VmHWM
from 17240 to 20584 KiB. The settled RSS slope over rollouts 5–8 rose
from −14.0 to 127.6 KiB per rollout, exceeding the 80 KiB budget and
failing the profiling step. All 24 heap profiles were collected. The
median and maximum dump delays were 10.30 and 12.77 ms. The median
before-restart to Ready sample interval was 3.74 s in the control and
3.81 s with profiling after subtracting the logged before-restart dump
delay. These intervals include the rollout command and readiness
polling.

Symbolized `jeprof` deltas estimate 69.5–89.0 MiB of cumulative
allocations per before-restart to Ready window. The
`krab_agent::mirror::admit` and `krab_agent::push::run` stacks appeared
in all eight windows, with inclusive allocation estimates of
12.6–15.0 MiB and 5.2–7.4 MiB respectively. Net live heap fell by
0.57–1.40 MiB between Ready and settled in every rollout. In rollout
5, where VmHWM rose by 988 KiB to its maximum, net live heap fell by
0.24 MiB from before-restart to Ready. The profile therefore identifies
repeated allocation traffic in the diagnostic build. These phase
snapshots leave the cause of the instantaneous RSS peak unresolved.
RSS was already higher with profiling before churn started, and the
profiling series exceeded the diagnostic growth budget. Treat the
allocation estimates as leads for measurements with lower profiling
overhead.

```sh
sha=$(git rev-parse HEAD)
gh workflow run worker-memory.yml -f candidate=true -f churn=true \
  -f churn_rollouts=8 -f smaps=true -f churn_heap=true \
  -f baseline_sha="$sha" -f churn_phase_sha="$sha"
```

The `worker-krab-heap` artifact contains the GNU binary with symbols and
the numbered jemalloc profiles. The `churn-heap` lines map each file
number to its rollout and phase and report the time from the RSS read
to the completed profile. Use the paired logs to compare RSS, VmHWM
and time to Ready. Both diagnostic VMs must meet the diagnostic churn
budgets described above.
The heap profiles follow the RSS read, so events during the logged
delay can fall on either side of the measurement boundary.

On Linux, extract the profiles and place the matching ELF beside them
as `krab` in a directory whose path contains no whitespace. Check its
SHA-256 against the paired worker logs. Point the main executable's
mappings in copies of the profiles to that ELF so jemalloc's `jeprof`
can resolve addresses in the position-independent binary. Compare
allocations between the first restart request and Ready, along with
the net change in retained bytes:

```sh
krab="$(pwd -P)/krab"
maps=$(mktemp -d)
for profile in 001.heap 002.heap; do
  KRAB_ELF="$krab" awk '
    $0 == "MAPPED_LIBRARIES:" { maps = 1 }
    maps && $NF == "/usr/local/bin/krab" {
      if ($2 ~ /^..x./) executable = 1
      $0 = substr($0, 1, length($0) - length($NF)) ENVIRON["KRAB_ELF"]
    }
    { print }
    END { if (!executable) exit 1 }
  ' "$profile" > "$maps/$profile" || exit 1
done
jeprof --text --show_bytes --alloc_space --base="$maps/001.heap" "$krab" "$maps/002.heap"
jeprof --text --show_bytes --inuse_space --base="$maps/001.heap" "$krab" "$maps/002.heap"
```

The reported runs used a 64 KiB mean sampling interval. The next pair
uses 256 KiB (`lg_prof_sample:18`) in both VM configurations to reduce
the number of samples and backtraces collected in the profiling VM.
The cumulative counts, snapshot phases and budgets are the same. The
dump validator accepts any `heap_v2/<bytes>` header and prints the
observed interval on each `heap-dump` line, so the run log records the
sampling interval of the collected profiles. The first pair at the
wider interval ([50605912271](https://github.com/telotonet/krabkube/actions/runs/50605912271))
aborted at the first dump because the validator still required the
64 KiB header; its control stayed within budgets at a settled peak of
16488 KiB, maximum VmHWM 17160 KiB and slope −5.2 KiB/rollout.

The first pair at 256 KiB ([50609884686](https://github.com/telotonet/krabkube/actions/runs/50609884686))
collected all 24 profiles with `heap_v2/262144` headers, confirming the
validator fix. The control passed at a settled peak of 16484 KiB, slope
−16.4 KiB/rollout, one PID, 20 Ready Pods and zero restarts. Profiling
raised the settled peak to 18632 KiB and the maximum VmHWM to
19156 KiB, and the slope over rollouts 5–8 reached 85.2 KiB per
rollout, again exceeding the 80 KiB diagnostic budget. Against the
64 KiB pair, wider sampling cut the profiling slope penalty from 141.6
to 101.6 KiB per rollout and the settled peak penalty from 3292 to
2148 KiB, without changing the worker build.
Measured slopes across the seven diagnostic series so far span −16.4
to 127.6 KiB per rollout, including a control at 86.4, so the 80 KiB
window budget reports measurement overhead as a regression. The
churn_heap slope budget is now 128 KiB per rollout, above every
observed control slope. The 20480 KiB diagnostic peak budget and the
musl budgets of 15360 KiB and 40 KiB per rollout are unchanged; leak
regressions are still detected by the ordinary musl series.

The confirming pair at 256 KiB ([50613795958](https://github.com/telotonet/krabkube/actions/runs/50613795958))
passed both steps under the new budget. The control settled at a peak
of 16616 KiB, maximum VmHWM 17264 KiB and slope 30.8 KiB per rollout.
Profiling raised the settled peak to 18728 KiB and the maximum VmHWM
to 19472 KiB, with a slope of 109.2 KiB per rollout, inside the
20480 KiB and 128 KiB budgets. Each series kept one PID (2770 control,
2766 profiling), 20 Ready Pods and zero restarts, and collected all
24 profiles with `heap_v2/262144` headers. The median and maximum dump
delays were 10.58 and 12.82 ms; the median before-restart to Ready
interval was 3.66 s in the control and 3.72 s with profiling, the
profile delay subtracted. The uploaded binary is byte-identical to the
first 256 KiB pair (SHA-256 ec487640...), so the two wide-interval
pairs measured the same worker build.

Replaying the jeprof recipe on the 24 profiles of this run reproduces
the attribution from the narrower interval: cumulative allocations of
71.2–83.7 MiB per before-restart to Ready window, with
`krab_agent::mirror::admit` and `krab_agent::push::run` again in all
eight windows at 8.0–14.3 and 4.5–8.0 MiB inclusive. Net live heap
moved −1.0..+1.5 MiB before Ready and −1.5..+0.5 MiB between Ready and
settled. The ranges match the 64 KiB series within 256 KiB
quantization, so the rare sampling keeps the allocation attribution.

Compare the Ready and settled profiles to see which sites release
bytes after the rollout. Correlate increases with the VmHWM observations
in the same run. The wider sampling interval reduces precision, so small
site deltas and individual rollouts can have substantial sampling
error. Report repeated sites across windows, the profile delay and
the difference from the control. Retained bytes describe live heap
allocations. VmHWM also includes allocator metadata, unused resident
pages, stacks and file mappings, and can rise between snapshots. This
pair estimates the cost of profiling on the GNU diagnostic build.
Validate any proposed fix with an ordinary musl pair.

## Matched 36-rollout churn for the Pod mirror change (2026-12-20)

The QEMU pair ran the standard x86_64 musl workers from `02cc940`
(baseline) and `40cb4bd` (candidate) on the same runner, baseline first.
Each worker used the same digest-pinned BusyBox image, kept the same
agent PID through all 36 rollouts, and finished with 20 Ready Pods and
zero container restarts.

| Measurement | Baseline | Candidate |
|---|---:|---:|
| Idle VmRSS | 7020 KiB | 7012 KiB |
| VmRSS with 20 Pods before churn | 9552 KiB | 9528 KiB |
| Settled VmRSS range during churn | 10960–11632 KiB | 10824–11560 KiB |
| Maximum VmHWM | 12696 KiB | 12380 KiB |
| VmRSS after churn | 11448 KiB | 11424 KiB |
| VmRSS slope over rollouts 5–36 | 2.2 KiB/rollout | 2.4 KiB/rollout |

Both workers passed the 15360 KiB settled peak and 40 KiB/rollout slope
budgets. The candidate's maximum VmHWM was 316 KiB lower in this pair.
The slopes were close, and post-churn RssAnon accounted for the 24 KiB
difference in the final RSS snapshot. This pair measures the change
against its immediate parent `02cc940`.

[Paired QEMU run and artifacts](https://github.com/telotonet/krabkube/actions/runs/50631391807)

## Main versus v0.2.10 after 48 rollouts (2026-12-20)

One QEMU runner measured the standard x86_64 musl build of v0.2.10
(`8aff8e8`) first and main (`430c67b`) second, using the same
digest-pinned BusyBox image. Both workers kept their agent PID throughout
48 rollouts and finished with 20 Ready Pods and zero container restarts.

| Measurement | v0.2.10 | Main |
|---|---:|---:|
| Idle VmRSS | 7004 KiB | 7032 KiB |
| VmRSS with 20 Pods before churn | 9736 KiB | 9532 KiB |
| Settled VmRSS range during churn | 10948–12280 KiB | 10872–11720 KiB |
| Maximum VmHWM | 13244 KiB | 12948 KiB |
| VmRSS after churn | 12188 KiB | 11636 KiB |
| RssAnon after churn | 5856 KiB | 5556 KiB |
| RssFile after churn | 6332 KiB | 6080 KiB |
| Settled VmRSS slope over rollouts 5–48 | 12.4 KiB/rollout | 7.5 KiB/rollout |

Both workers passed the 15360 KiB settled peak and 40 KiB/rollout slope
budgets. In this pair, main reduced peak settled VmRSS by 560 KiB and
VmHWM by 296 KiB. Of the 552 KiB reduction in final VmRSS, 300 KiB came
from anonymous pages and 252 KiB from file-backed pages. The comparison
covers the combined changes since v0.2.10 in one run order.

[Paired QEMU run and smaps artifacts](https://github.com/telotonet/krabkube/actions/runs/50637980077)

## Main versus v0.2.10 after T565 and T567 (2026-12-22)

One QEMU runner measured the standard x86_64 musl build of v0.2.10
(`8aff8e8`) first and main (`9f9aa0f`) second, using the same
digest-pinned BusyBox image. Main added the SPDY session buffer
watermark (T565) and TCP keepalive on accept (T567) since the previous
pair. Both workers kept their agent PID throughout 48 rollouts and
finished with 20 Ready Pods and zero container restarts.

| Measurement | v0.2.10 | Main |
|---|---:|---:|
| Idle VmRSS | 7108 KiB | 6844 KiB |
| VmRSS with 20 Pods before churn | 9704 KiB | 9352 KiB |
| Settled VmRSS range during churn | 11132–12216 KiB | 11100–11648 KiB |
| Maximum VmHWM | 13192 KiB | 12880 KiB |
| VmRSS after churn | 12104 KiB | 11408 KiB |
| RssAnon after churn | 5772 KiB | 5456 KiB |
| RssFile after churn | 6332 KiB | 5952 KiB |
| Settled VmRSS slope over rollouts 5–48 | 15.0 KiB/rollout | 7.3 KiB/rollout |

Both workers passed the 15360 KiB settled peak and 40 KiB/rollout slope
budgets. In this pair, main reduced peak settled VmRSS by 568 KiB,
VmHWM by 312 KiB, and final VmRSS by 696 KiB (316 KiB anonymous,
380 KiB file-backed). The v0.2.10 side drifted between runs (slope
15.0 now against 12.4 in the 430c67b pair, peak 12216 against 12280),
so same-run paired comparisons remain the valid unit. The two
agent-runtime changes since the previous pair caused no RSS regression.

[Paired QEMU run and smaps artifacts](https://github.com/telotonet/krabkube/actions/runs/50875164626)

## Not comparable

The k3s process figures include containerd and kube-proxy, the krab agent RSS excludes the per-container youki shim (small, about 0.4 MiB each) and the containers. Use the whole-node table for a like-for-like comparison.
