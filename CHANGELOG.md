# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- `krab agent`: lightweight kubelet that registers with a real Kubernetes
  control plane (ADR 0008, replaces ADR 0007). Direction agreed and first code
  landed; node registration and pod launch are not done yet.

## [0.1.0] - 2026-11-30

First release. One static musl binary `krab` that serves a
Kubernetes-compatible API (kubectl, k9s, Prometheus scraping) and drives
containers directly, with the control plane measured at 4.3 MiB idle RSS.

### Added

- Kubernetes-compatible API server in a single binary: discovery (legacy),
  Table output, watch, label selectors, `metrics.k8s.io` and `/metrics`,
  `SelfSubjectAccessReview`; controllers for Pods, Deployments, ReplicaSets,
  Endpoints; store on redb; TLS/PKI and auth (mTLS, bearer tokens,
  service-account signers, kubeconfig); recovery after `kill -9`; foreign
  Docker containers treated read-only. Verified with kubectl against
  `kubectl get`/`describe`/`logs`/`top`/`-w`/`api-resources`; k9s 0.51
  connects and passes access and metrics checks.
- Docker backend (default): talks to the Docker daemon over the unix socket,
  cgroup v2 for metrics.
- Native backend without Docker (`krab serve --runtime native
  [--youki PATH] [--native-root DIR]`, ADR 0006): own Registry v2 image client
  (anonymous Bearer auth, OCI and Docker schema2, sha256 verification, blob
  and layer caches, whiteouts to overlayfs; zstd layers not supported),
  containers run through `youki` (run/stop/kill/delete/exec), cgroups under
  `/krab`.
- Pod networking for the native backend: per-pod network namespaces, veth
  pairs into the `krab0` bridge, 10.88.0.0/16 subnet with file-backed IPAM,
  nftables-only rules (`table inet krab…`) with masquerade and hostPort DNAT,
  hostPort ownership checks, default isolation of private ranges with
  `--native-allow-cidr` exceptions; flags `--native-bridge`,
  `--native-subnet`, `--native-hostnet`; cleanup of netns/veth/bridge/sysctl
  on shutdown and `krab net-clean` for orphans.
- `exec` and `port-forward` over SPDY/3.1, working with kubectl 1.33.4
  (`tests/e2e/exec_pf.sh`, 10/10).
- Compatibility harness `tests/compat/run.sh`: 45 real kubectl 1.33.4
  scenarios; krab 45/45, k3s 44/45 on the same host.
- RSS benchmark `bench/rss.sh` and results in `bench/RESULTS.md`: idle 4.3
  MiB, 5.7 MiB with 20 pods, peak 8.0 MiB (k3s on the same host: 387 MiB
  anon).
- CI (`.github/workflows/ci.yml`): fmt, clippy, tests, musl release build and
  an RSS gate.

### Fixed

- SPDY frame version and flags, sync-flush marker for headers, accepting the
  101 response from Docker, and protection of exec against foreign
  containers.

### Security

- Security review found 34 issues; all critical and high findings are fixed
  (see `docs/SECURITY-REVIEW.md`).
