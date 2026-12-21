# krab

**A 6–7 MiB kubelet for real Kubernetes.** One static Rust binary turns a low-powered machine into a worker node of k3s or kubeadm (1.30 to 1.37). A whole node with 20 pods takes **42 MiB instead of 268 MiB**.

[![crates.io](https://img.shields.io/crates/v/krabkube)](https://crates.io/crates/krabkube) [![release](https://img.shields.io/github/v/release/telotonet/krabkube)](https://github.com/telotonet/krabkube/releases) [![license](https://img.shields.io/badge/license-MIT-blue)](LICENSE)

![memory of a whole worker node, krab vs k3s](docs/assets/agent-memory.svg)

| Worker node, 20 busybox pods | krab agent | k3s agent |
| --- | --- | --- |
| node memory (cgroup `memory.current`) | **42.3 MiB** | 267.5 MiB |
| node anonymous memory | **9.8 MiB** | 204.1 MiB |
| idle node memory | **12.2 MiB** | 94.4 MiB |
| agent process RSS, idle / 20 pods | **5 to 6 / 7 to 9 MiB** | kubelet + kube-proxy + flannel: 61 / 73 MiB |
| binary | **6–7 MiB** | 200 MiB |

krab node = agent + WireGuard + ClusterIP + DNS + youki shims + pods. k3s node = kubelet + kube-proxy + flannel + containerd + shims + pods, same method, same host, [bench/RESULTS.md](bench/RESULTS.md). The same agent measured 4.9 / 6.5 MiB on arm64 and 5.1 / 6.8 MiB on a small cloud VM; a 30-minute soak with a rollout every minute stays at 3.7 to 4.0 MiB after the allocator trims (growth under churn is about 13 KiB per rollout, being tracked).

## Install

```sh
brew install telotonet/tap/krab        # Linux; or: cargo install krabkube, or the release tarball
```
```sh
# on the worker, token from `kubeadm token create --print-join-command`
sudo KRAB_VERSION=v0.2.10 sh deploy/install.sh
sudoedit /etc/krab/agent.env                         # server, ca hash, node name
sudo sh -c 'umask 077; cat > /etc/krab/join-token'
sudo systemctl enable --now krab-agent
kubectl get nodes -o wide                            # Ready, runtime krab-native://
```
Requirements, RBAC and k3s notes: [docs/AGENT.md](docs/AGENT.md).

## Move a kubeadm worker over

The kubeadm worker must be running containerd.

```sh
kubectl drain worker1 --ignore-daemonsets --delete-emptydir-data
kubeadm token create | ssh root@worker1 'sh krabkube/deploy/migrate.sh'
sh deploy/cluster/approve-serving-csr.sh worker1 && kubectl uncordon worker1
```

The node keeps its name, address and pod CIDR. The script checks everything before it changes anything, and restores kubelet if krab does not become Ready. It saves the node's IPv4 iptables rules and any available IPv6 snapshot before the move. Rollback consumes each snapshot after restoring it successfully. To go back later, drain the node and run `migrate.sh --rollback`.

It needs pod networks that are routable between nodes. With Flannel VXLAN or Calico using BGP routes, krab takes the pod subnet and the CNI pod keeps running on the node. The preflight rejects detected unsupported overlays, including Calico VXLAN and Cilium. [Setup and limits](docs/AGENT.md#move-a-kubeadm-worker).

## What works

- **Join:** bootstrap token + CA hash, node client certificate by CSR, automatic rotation.
- **Pods:** init containers, restart policies, liveness/readiness/startup probes, postStart/preStop hooks, `activeDeadlineSeconds`, env (fieldRef, resourceFieldRef, ConfigMap, Secret), emptyDir, hostPath (allow list), ConfigMap, Secret, projected, downwardAPI, local-path PVC, ServiceAccount tokens, live ConfigMap/Secret updates, `terminationMessagePath`.
- **kubectl:** `logs`, `exec`, `port-forward`, `debug` (ephemeral containers), `top` (real metrics-server).
- **Static Pods:** `--static-pods DIR` runs local `v1/Pod` manifest files even while the API server is down, and mirrors them to the API like kubelet does.
- **Network:** pod CIDR from the node, WireGuard between krab nodes, ClusterIP via nftables, cluster DNS. Opt-in dual-stack (`--native-pod6-cidr`) gives pods IPv6 addresses, dual-stack ClusterIP and DNS on IPv4-primary nodes; with `--cluster-cidr6` the WireGuard mesh routes pod IPv6 across workers too.
- **Node health:** real Memory/Disk/PID pressure, eviction (BestEffort first), unused image GC.
- **Isolation:** youki with a default seccomp profile, privileged and host-network pods refused unless the node opts in, node authorizer, SubjectAccessReview on the kubelet API.

## Conformance

v0.2.10 passes the Kubernetes v1.37 conformance suite (Sonobuoy `certified-conformance`): 462 of 462 tests, 0 failed, in three consecutive runs on the release commit, with an upstream kubeadm control plane and two krab workers. The run turns on node opt-ins that are off by default: privileged and host-network pods, host paths including `/`, and a seccomp profile that allows every syscall. See the [reproduction guide](docs/certification/README.md).

krab is not CNCF certified yet. The results are [submitted to CNCF](https://github.com/cncf/k8s-conformance/pull/4557) and waiting for review.

## Compatibility

| Control plane | Tested |
| --- | --- |
| k3s 1.30 to 1.37 | agent suite and two-node networking on every version; join with rotation and `kubectl top` on 1.34 |
| k3s 1.34 HA | three-server embedded etcd control plane and two krab workers, API and Service traffic after one server stops |
| kubeadm 1.30 to 1.37 | containerd node next to a krab node: join, Deployment on both, logs, exec |

[bench/node-checks.sh](bench/node-checks.sh): 55 behaviour checks, including NetworkPolicy, pass on every kubeadm version above. CI runs the full matrix nightly and on tags.

## Limitations

Beta. On kubeadm 1.34, 165 of 166 `[NodeConformance]` specs passed at commit `d83bb25`. The run enabled `--allow-host-path /etc/hosts` (an exact-path opt-in), which passed the `[Conformance]`-tagged `KubeletManagedEtcHosts` spec. The single remaining failure expects privilege escalation when `allowPrivilegeEscalation` is unset — krab keeps `no-new-privileges` in that case (the `[Conformance]` variant, `allowPrivilegeEscalation: false`, passes; the unset variant is not a conformance test). On the Kubernetes v1.30–v1.33 suites one further failure is environmental: the non-conformance `should be able to pull from private registry with secret` spec pulls from `gcr.io/authenticated-image-pulling`, whose public test credentials upstream e2e ships with are retired (the baked-in key itself answers HTTP 401 from gcr.io, verified 2026-12-05); the spec was removed upstream in v1.34. See [benchmark results](bench/RESULTS.md) for run details. The project has no third-party security audit. The agent supports Linux workers; IPv6 is opt-in dual-stack on IPv4-primary nodes (pod addresses, ClusterIP and DNS on the same worker; pod IPv6 across workers is routed when `--cluster-cidr6` is passed with `--wireguard`). NetworkPolicy, `hostNetwork` and privileged pods are opt-in per node. Pods that request `shareProcessNamespace: true` run their containers in one shared PID namespace with a pause-style holder as PID 1. `kubectl attach` is not implemented: the streaming endpoints answer `attach` with a `NotImplemented` failure on the error channel; use `kubectl exec`. The `kubelet-serving` CSR requires admin approval, as with kubelet `serverTLSBootstrap`. CSI filesystem volumes are experimental and need a source build with `--features csi` (see docs).

## Standalone mode

`krab serve` also runs a tiny Kubernetes-compatible API server on a single machine (about 4 MiB). Experimental and paused; the agent is the supported way to use krab.

## Development

```sh
cargo fmt --all --check && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace
```

The shim test embeds the OCI start failure fixture at `crates/krab-runtime/tests/fixtures/youki-start-failure.sh` and writes its contents, marked executable, into a temporary directory as the OCI runtime.
The Linux OCI cleanup integration test sets `KRAB_SHIM` in a child test process so the runtime sends shim commands to the built `krab` binary.
The libFuzzer harness in `fuzz/` attacks the DNS packet parser; run a target locally with `cargo +nightly fuzz run parse_query -- -max_total_time=60`, and the `fuzz` workflow runs every target daily and on pull requests that touch the parser or the harness.

## License

MIT.
