# krab agent

`krab agent` replaces kubelet, kube-proxy, CNI and containerd on a small machine. Containers run through youki (`native` backend), pods get addresses from `Node.spec.podCIDR`, pods on different krab nodes talk over kernel WireGuard, and the agent serves ClusterIP and DNS itself. The control plane stays stock (kubeadm, k3s, any conformant 1.30 to 1.37).

Agent RSS (without youki and containers): 5 to 6 MiB idle, about 7 MiB with 20 pods. See [bench/RESULTS.md](../bench/RESULTS.md).

## Requirements
- Linux x86_64 or arm64, cgroup v2, root.
- `ip` (iproute2) and `nft` (nftables). With more than one krab node also `wg` (wireguard-tools) and the `wireguard` kernel module.
- Static `youki` (tested with 0.8.0) and the `krab` binary (musl).
- A host firewall that rejects INPUT (common on cloud images) must accept the pod bridge, otherwise pods cannot reach the agent's DNS and ClusterIP: `iptables -I INPUT -i krab0 -j ACCEPT`, and likewise `FORWARD` for pod egress.
- Network access to the apiserver (usually 6443); UDP 51820 between krab nodes; TCP 10250 from the apiserver to the node for `kubectl logs/exec/top`.

## Cluster side
1. `kube-controller-manager` with `--allocate-node-cidrs` and `--cluster-cidr` (kubeadm does it with `podSubnet`, k3s by default). The agent reads the pod CIDR from `Node.spec`.
2. Bootstrap token and RBAC (kubeadm already has them): token `[a-z0-9]{6}.[a-z0-9]{16}`, `enable-bootstrap-token-auth` on the apiserver, the token group bound to `system:node-bootstrapper` and `system:certificates.k8s.io:certificatesigningrequests:nodeclient`, group `system:nodes` bound to `...:selfnodeclient` for rotation.
3. `kubectl apply -f deploy/cluster/krab-agent-rbac.yaml`: a ClusterRole with `list/watch` on `nodes` and `endpointslices.discovery.k8s.io` for the nodes group, otherwise the Node authorizer answers 403 for WireGuard and ClusterIP lists, and a Role giving the nodes group `get` on the `extension-apiserver-authentication` ConfigMap, which carries the client CA for the kubelet API (see Tokens and certificates).
4. Keep `kube-proxy` off krab nodes (the agent labels the node `krab.io/agent=true`): `sh deploy/cluster/exclude-kube-proxy.sh`.
5. Approve the node's `kubernetes.io/kubelet-serving` CSR, as with kubelet `serverTLSBootstrap`: `sh deploy/cluster/approve-serving-csr.sh <node>` approves only a pending CSR requested by that node whose subject and SANs (node name and InternalIP) match the node. Until then the kubelet API uses a self-signed certificate the apiserver rejects: pods run, logs/exec/top do not work.
6. k3s only: `--kube-apiserver-arg enable-bootstrap-token-auth=true`, pass the client CA (`server/tls/client-ca.crt`) with `--client-ca`, and `--egress-selector-mode=disabled` (k3s tunnels to nodes through its own agent otherwise).
7. For aggregated APIs (metrics-server, webhooks in pods): `--native-trust-cidr <apiserver IP>/32` on the agent, a route from the control plane to the node pod CIDRs, and `enable-aggregator-routing=true` on an apiserver without CNI.

## Install and join
On the cluster:
```
kubeadm token create --print-join-command
```
Take `--server`, the token and `--discovery-token-ca-cert-hash sha256:...` (this is `--ca-hash`). Without kubeadm:
```
openssl x509 -in ca.crt -pubkey -noout | openssl pkey -pubin -outform der | openssl dgst -sha256
```
On the machine, from a checkout (downloads the release, verifies sha256, pinned youki for x86_64):
```
sudo KRAB_VERSION=v0.2.10 sh deploy/install.sh
```
or with binaries you already have: `sudo sh deploy/install-agent.sh ./krab ./youki`. Then:
```
sudoedit /etc/krab/agent.env
sudo sh -c 'umask 077; cat > /etc/krab/join-token'
sudo systemctl enable --now krab-agent
journalctl -u krab-agent -f
```
`/etc/krab/agent.env` (0600, root):
```
KRAB_SERVER=https://CONTROL_PLANE_HOST:6443
KRAB_CA_HASH=sha256:...
KRAB_CLUSTER_CIDR=10.244.0.0/16
KRAB_ARGS=--node-name worker1 --node-ip 10.0.0.30 --wireguard
```
`KRAB_ARGS` takes any `krab agent` flag: `--wireguard` (two or more krab nodes), `--native-allow-cidr <apiserver IP>/32` (pods reaching `kubernetes.default`), `--native-trust-cidr`, `--client-ca`, `--kubelet-listen off`.

Set `--cluster-domain` to the control plane's DNS domain if it differs from `cluster.local`. The agent uses this suffix for its DNS records and for the DNS search list and managed hostnames of newly created containers.

The unit uses `KillMode=process`. On an ordinary restart the agent adopts
running containers and removes orphaned pod network state. The
`--teardown-on-exit` flag stops containers and tears down the agent network on
shutdown. After a forced exit, `krab net-clean --native-root /var/lib/krab-agent/native --native-bridge krab0`
cleans up the native pod bridge, pod network namespaces and their nftables
tables.

Treat native container IDs as opaque values in scripts. The agent assigns IDs
derived from the pod UID to newly created native containers. It adopts existing
containers by their managed labels and keeps their IDs and cgroup paths. A
replacement pod may still wait for the previous pod's network to be released.
Drain and tear down native workload state before downgrading to a binary that
only understands the original name-based IDs.

### Tokens and certificates
- Never pass the bootstrap token on the command line (visible in `ps`): use `--token-file` (0600) or `KRAB_JOIN_TOKEN`. The agent never prints the token and deletes its copy after the certificate is issued. If a copy cannot be deleted, the agent names the file in its log: delete it by hand, because while the token is still valid a reader of that file can request a client certificate.
- After joining, `/etc/krab/join-token` can be deleted: while the client certificate is valid the token is not read. You need a new token only if the certificate expired while the agent was down.
- The `system:node:<name>` certificate and key live in `/var/lib/krab-agent/pki` (0600) next to `kubeconfig`. The agent renews it at 80% of its lifetime with a CSR signed by the current certificate; no restart needed. Before installing an issued certificate, at join and at each renewal, the agent checks that its subject CN is its own `system:node:<name>` and refuses any other identity.
- A client certificate you put into `--kubeconfig` by hand is never renewed: the agent rotates only the certificate it requested itself at join (the previous item), as kubelet's `--rotate-certificates` only covers certificates its CSR bootstrap flow issued. Reissue such a certificate yourself before it expires; once it expires the node loses access to the API.
- Do not copy an admin kubeconfig to the node: `system:node` rights plus item 3 are enough.
- The kubelet API verifies client certificates against the client CA from `--client-ca` or from the `extension-apiserver-authentication` ConfigMap. It never falls back to the CA that verifies the API server: where those CAs differ, that CA's other certificates (serving ones included) would otherwise authenticate as any subject their holder picked. With neither source readable the kubelet API serves bearer tokens only; the agent re-reads the source every 60 s and turns client certificates on as soon as it answers.

## Move a kubeadm worker

`deploy/migrate.sh` replaces kubelet and containerd on an existing kubeadm
worker. It reads the node name, API address, CA hash and pod CIDR from the
node, so it only needs a join token on standard input.

Once per cluster, from a checkout on the control plane:

```sh
kubectl apply -f deploy/cluster/krab-agent-rbac.yaml
sh deploy/cluster/exclude-kube-proxy.sh
```

Once per worker: `git clone https://github.com/telotonet/krabkube` in the home
directory of root, and install `nftables` (and `wireguard-tools` if the cluster
already has krab nodes). `kubectl`, `crictl`, `openssl` and `curl` must be
present. Then, from the control plane:

```sh
kubectl drain worker1 --ignore-daemonsets --delete-emptydir-data
kubeadm token create | ssh root@worker1 'sh krabkube/deploy/migrate.sh'
sh deploy/cluster/approve-serving-csr.sh worker1 && kubectl uncordon worker1
```

`sh deploy/migrate.sh --check` on the worker runs the checks and changes
nothing. The script stops if the node is not drained, is a control-plane node,
has a CNI krab cannot join, already runs krab, or has no readable container
runtime or `InternalIP` in its Node status. The reported runtime must be
`containerd://<version>` because rollback restores kubelet and containerd.
Preflight lists existing krab nodes to decide whether to enable WireGuard.
If reading the cordon status, listing pods, or listing krab nodes fails,
resolve the API error and retry the preflight before migrating.
When verifying the drain, preflight exempts completed pods and pods controlled
by a DaemonSet or by the Node itself. It finds the controller regardless of
where its reference appears in the pod's owner list.
Preflight also requires a readable `/etc/cni/net.d` to identify the worker's
CNI. If the directory is missing or listing it fails, restore the CNI
configuration directory before retrying. `--force` only bypasses the
unsupported-overlay check after preflight has identified the CNI. If the
worker has a Calico configuration and no `tunl0` interface, preflight needs
a successful `crictl ps --name calico-node -q` to check for a running
Calico container. Resolve any CRI listing error before retrying.
When inferring the pod CIDR, preflight requires a successful read of
`kubeadm-config` containing `podSubnet`. If that read fails or the field is
missing, restore access or pass the cluster's pod CIDR with `--cluster-cidr`.
The IPv4 cluster CIDR must be written as a network address with a prefix,
such as `10.42.0.0/16`. Preflight rejects invalid values from either source,
including addresses with host bits set, even with `--force`.
Preflight reads the API server address from the current context in
`/etc/kubernetes/kubelet.conf`. If that lookup fails or the address is missing
or does not use HTTPS, fix the kubeconfig before migrating.
Preflight must be able to read `/etc/kubernetes/pki/ca.crt` and compute the
discovery pin from its public key. If this fails, restore the cluster CA
certificate at that path before migrating.
With automatic subnet selection, preflight also requires an IPv4 primary
pod CIDR on the worker's Node. It must be an IPv4 network address with a
prefix from `/8` through `/29`. If both `spec.podCIDR` and `spec.podCIDRs[0]`
are present, they must agree. If the read fails or the subnet is missing,
check that kube-controller-manager has `--allocate-node-cidrs` enabled and
the node has received a subnet. This check applies to `--native-subnet auto`
(the default) and `--native-pod6-cidr auto`. Pass `--agent-args` on a single
line. Preflight runs a temporary systemd service to split these flags with the
same quoting rules as the worker service. It connects directly to the local
systemd manager and works without a separate system D-Bus daemon.
Migration and both forms of rollback require one successful Node status read
showing the expected container runtime and `Ready=True`. The script retries
failed reads while waiting for the runtime. If krab does not become Ready, it
attempts automatic rollback. If kubelet readiness cannot be confirmed after
restarting it, keep the node cordoned, check `journalctl -u kubelet`, and
retry with `--rollback`. Both forms of rollback remove `krab.io/agent` so
kube-proxy can return to the node. If removal fails, rollback retries after
kubelet is Ready. If it still fails, keep the node cordoned, resolve the API
error and rerun `--rollback`. Each migration saves the firewall rules after
stopping kubelet, before removing pod sandboxes or changing the network. The
snapshots are published under `/etc/krab/migrate/iptables` and include rules
changed during kubelet shutdown. If saving the required IPv4 snapshot fails,
the script restarts kubelet and containerd so you can fix the error and retry.
Before removing the old kube-proxy and CNI rules, the script reads the current
firewall rules again. If the IPv4 cleanup fails, migration rolls back. If the
IPv6 read fails, the script skips IPv6 cleanup and reports the error.
If the CRI sandbox list fails, the script rolls back before removing any
sandboxes. Resolve the `crictl pods` error before retrying.
If `crictl rmp -f` fails during cleanup, the script rolls back to kubelet
before starting krab. Resolve the removal error before retrying.
If saving IPv6 fails or `ip6tables-save` is missing, the script leaves the IPv6
iptables rules in place. Automatic and manual rollback stop krab-agent and
verify that its launch markers and OCI container state are clear before
cleaning krab's network or starting kubelet. Teardown removes OCI state left
by completed containers, including Flannel and Calico init containers. If krab
is running and rollback cannot update `/etc/krab/agent.env` to enable teardown,
restore the writable agent configuration and rerun `--rollback`. If krab
still owns containers or has a pending launch, the node stays cordoned and
rollback preserves the firewall snapshots. Check `journalctl -u krab-agent`
for the teardown error and any task failure that caused the agent to stop.
Start krab-agent with `systemctl start krab-agent` to recover an interrupted
launch, then retry `--rollback`. If rollback still reports OCI containers,
inspect the dedicated runtime root on the worker:

```sh
sudo /usr/local/bin/youki --root /var/lib/krab-agent/native/youki list
```

For each remaining ID, check the runtime status and its checkpoint at
`/var/lib/krab-agent/native/containers/<id>/meta.json`. Agent teardown uses
these checkpoints to identify containers. A missing checkpoint requires
manual reconciliation. Verify the container's ownership and process status
before using youki to remove the instance. Keep the node cordoned and retry
`--rollback` once the list is empty.

Rollback cleans krab's rules before restoring that migration's snapshots,
including user rules with `KUBE-`/`CNI-` marks. It starts containerd before
kubelet and reports a failure from either service. Keep the node cordoned,
check the failing service's journal, and retry with `--rollback`.
Each successful firewall restore consumes its snapshot, so a later rollback
preserves rules added after the restore. Preflight fails if an IPv4 or IPv6
snapshot remains, including when you run `--check` or pass `--force`. If
either restore fails, resolve the reported error and rerun `--rollback`
before migrating again. The script uses `flock` to serialize migration and
rollback.
For workers migrated with the previous snapshot layout, rollback imports the
old files only while kubelet is stopped and disabled and there is no staged
snapshot from a new migration. It skips an old IPv6 file whose modification
time predates the IPv4 snapshot.

A running Flannel (vxlan) is supported: the script detects `flannel.1` with
`/run/flannel/subnet.env`, keeps the device and its routes and peers, hands the
pod subnet to krab, and lets pod traffic in over `flannel.1`
(`--native-ingress-iface`). The kube-flannel pod must keep running on the node
so peers stay current (it adds `NET_ADMIN` and `NET_RAW`, which need explicit
grants): pass
its permissions through `--agent-args`, for example

```sh
kubeadm token create | ssh root@worker1 'sh krabkube/deploy/migrate.sh \
  --agent-args "--allow-privileged --allow-host-network --allow-host-path /run/flannel --allow-host-path /run/xtables.lock --allow-host-path /etc/cni/net.d --allow-host-path /opt/cni/bin --allow-capability NET_ADMIN --allow-capability NET_RAW"'
```

A running Calico with BGP routes is supported. The script detects its config
with a live `calico-node` or `tunl0`, keeps felix and bird (and their `CALI*` chains), and
accepts pod traffic from the cluster CIDR from any interface
(`--native-trust-cidr`). Cross-node routes depend on BGP, so calico-node must
keep running on the node. Pin its node address to the node's InternalIP
(`IP_AUTODETECTION_METHOD=kubernetes-internal-ip` on the DaemonSet): the default
first-found picks the last interface with an address, and after the move that is
`krab0` carrying the pod subnet gateway — calico-node would re-register that
address as its BGP identity and every peer session would break.
Bird re-advertises the node's own
pod CIDR: krab keeps the subnet's gateway address on its bridge, bird imports
that interface route (its direct protocol) and announces the subnet to every
BGP peer, which then routes the whole CIDR back to this node — the migration
gate prints both sides of that evidence. krab allocates those addresses itself
and Calico IPAM does not know them: check that no block Calico assigned to
another node covers the node's pod CIDR (`calicoctl ipam show --show-blocks`),
or pods there can collide. felix
runs in its default iptables mode; the
`mount-bpffs` init container of the kubeadm manifest asks for all of `/sys/fs`
and must be dropped (or covered by exact `--allow-host-path` grants). If pod
traffic can arrive from addresses outside the cluster pod CIDR, pass that range
as an extra `--native-trust-cidr`. The preflight rejects Calico VXLAN when it
finds `vxlan.calico` or `vxlan-v6.calico` on the worker. Verify that Calico
uses BGP routes for your pod networks before moving the node.

```sh
kubeadm token create | ssh root@worker1 'sh krabkube/deploy/migrate.sh \
  --agent-args "--allow-privileged --allow-host-network --allow-host-path /etc/cni/net.d --allow-host-path /opt/cni/bin --allow-host-path /run/xtables.lock --allow-host-path /var/run/calico --allow-host-path /var/lib/calico --allow-host-path /var/lib/cni/networks --allow-host-path /var/log/calico/cni --allow-host-path /var/run/nodeagent --allow-host-path /lib/modules --allow-host-path /proc --allow-host-path /sys/fs --allow-host-path /sys/fs/bpf"'
```

To go back, drain the node, then:

```sh
ssh root@worker1 'sh krabkube/deploy/migrate.sh --rollback'
kubectl uncordon worker1
```

Limits:

- krab joins live Flannel VXLAN and Calico with BGP routes. With Flannel it keeps
  `flannel.1`, its routes and FDB entries, and accepts pod traffic arriving
  there. Pod interfaces keep the default MTU 1500 while the VXLAN path is
  1450: TCP adapts through PMTU, large UDP datagrams must be shrunk by the
  sender. Cilium and other overlays are not joined and pods on a krab node
  reach pods on other nodes over them only via routes you provide. `--force`
  skips the check if you have arranged that yourself. After a node reboot
  `flannel.1` and its peers are gone until the kube-flannel pod runs again on
  the node.
- With Calico, felix never sees pods on the node: it has no `cali*` interfaces
  for them, so Calico NetworkPolicies do not apply to them (krab's own
  `--network-policy` applies instead). Cross-node pod routes must keep coming from BGP:
  calico-node has to keep running on the node — its bird re-advertises the
  node's pod CIDR from the interface route on krab's bridge — and Calico IPAM
  must not have assigned that range to another node. An IPIP pool makes
  krab declare `tunl0` as its ingress interface.
- DaemonSet pods that need the host network or privileges, such as CNI agents,
  do not run on the node without the matching `--allow-*` flags.
- Extra agent flags go in `--agent-args`.
- [CI](../.github/workflows/migrate.yml) runs the migration, the automatic
  restore and the rollback on kubeadm 1.34 with a plain routed CNI, with
  Flannel (pods crossing nodes over vxlan, kube-flannel running under krab)
  and with Calico (felix and bird running under krab, the pod subnet
  re-advertised by BGP). Other versions and k3s are not covered.

## Verify
```
kubectl get nodes -o wide                      # Ready, runtime krab-native://
kubectl run t --image=busybox:1.37 --overrides='{"spec":{"nodeName":"worker1"}}' -- sleep 3600
kubectl logs t; kubectl exec t -- echo ok
kubectl top nodes                              # needs metrics-server
```
Agent memory: `grep VmRSS /proc/$(systemctl show -p MainPID --value krab-agent)/status`; `systemctl show krab-agent -p MemoryCurrent` includes youki and containers.

In the kubeadm compatibility checks, the app waits for the file written by
its `postStart` exec hook because the app and hook may start in either order.
When the marker or the exit and restart-policy checks fail, the fixture records
the affected pod's status, events and container logs in `node-checks.txt`.

### Prometheus

Scrape `https://NODE_INTERNAL_IP:10250/metrics` with the CA that signed the
node's kubelet-serving certificate. Give the scraper's service account `get`
on the `nodes/metrics` subresource and use a service account token for
authentication. The endpoint reports node, pod and container CPU and memory
metrics in Prometheus text format. It collects them on each scrape. For
containers, the working set is cgroup v2 `memory.current` minus
`inactive_file` from `memory.stat`, with a floor of zero. It falls back to
`memory.current` if the inactive-file counter is unavailable. Pod working
sets sum their container working sets. Metrics-server uses these values for
`kubectl top pods`.

`GET https://NODE_INTERNAL_IP:10250/metrics/cadvisor`, same authorization,
exposes these cAdvisor series for Prometheus:
`machine_cpu_cores`, `machine_memory_bytes`, per-container
`container_cpu_usage_seconds_total`, `container_memory_working_set_bytes`,
`container_memory_usage_bytes`, `container_start_time_seconds` and node
filesystem counters under `id="/"`. The memory usage series reports the
full `memory.current` value, including inactive file cache. The node CPU
counter (`container_cpu_usage_seconds_total{cpu="total",id="/"}`) and the
node memory working set (`container_memory_working_set_bytes{id="/"}`)
use the same host counters as `/metrics/resource`. The node working set is
`MemTotal - MemAvailable`. The endpoint omits network and disk-throughput
counters and `container_spec_*` series.

For an administrative check, query cAdvisor through the Kubernetes API with
an account that already has `get` access to `nodes/proxy`.

```sh
kubectl get --raw /api/v1/nodes/worker1/proxy/metrics/cadvisor
```

The k3s compatibility check verifies node, container and filesystem series
through both the direct HTTPS scrape and the Kubernetes API proxy. It also
uses Prometheus to scrape `/metrics/cadvisor` over HTTPS and query node and
container CPU rates, memory working sets and node filesystem counters.

For Lens charts backed by Prometheus, enable Lens Metrics or select your
existing provider under the cluster's metric settings. If discovery fails,
set the Prometheus service address and select the query format for your
provider. The Lens provider's disk panels use Node Exporter
`node_filesystem_*` series.
See the [Lens metrics setup](https://docs.lenshq.io/k8slens/cluster/cluster-metrics/).

### Node summary

`GET https://NODE_INTERNAL_IP:10250/stats/summary` requires `get` on
`nodes/stats` for direct scrapes. Use the same TLS and token setup as for
Prometheus. The response includes node CPU, memory and filesystem usage under
`.node`, plus per-pod and per-container CPU and memory. Pod and container
memory includes both `usageBytes` and `workingSetBytes`. The filesystem
counters describe the filesystem containing `/var/lib`, falling back to
`/`. The agent also exports node filesystem counters through
`/metrics/cadvisor`. The image filesystem, network and volume sections are
not reported yet.

Run the agent with `--kubelet-listen off` and the node reports port `0` in
`status.daemonEndpoints.kubeletEndpoint`. The agent posts a
`KubeletAPIDisabled` event that you can see with `kubectl describe node <name>`.
The API server and metrics-server fall back to their configured kubelet port
(normally 10250) when the node reports port `0`. Expect connection errors or
timeouts from `kubectl logs` and `kubectl exec`, and missing metrics in
`kubectl top`.

The k3s compatibility check starts a worker with this setting and verifies that
the node becomes Ready, reports port `0`, has no listener on port `10250`,
and publishes the event using its node credentials.

## Upgrade and remove a worker

On the worker, set `tag` to the published release tag and rerun
`sudo KRAB_VERSION="$tag" sh deploy/install.sh`. The script downloads that
release's binary and checks its published checksum, so the checkout only hosts
the install scripts and the unit file; it does not have to be the release
itself. When using local binaries, rerun
`sudo sh deploy/install-agent.sh ./krab ./youki`.
Run `sudo systemctl restart krab-agent`. The agent reads the existing node
configuration and adopts running containers from its native state. Check the
node status and run `kubectl exec` against a pod that was running before the
upgrade. See [Verify](#verify).

To decommission a dedicated worker, drain the node from the control plane.

```sh
kubectl drain worker1 --ignore-daemonsets
```

On the worker, add `--teardown-on-exit` to `KRAB_ARGS` in
`/etc/krab/agent.env` and restart the unit. Once the agent has started with that
flag, stop and remove the unit and binary.

```sh
sudo systemctl disable --now krab-agent
sudo rm -f /etc/systemd/system/krab-agent.service /usr/local/bin/krab
sudo systemctl daemon-reload
```

The shutdown removes the native pod network and, when enabled, the agent's
WireGuard interface and Service proxy tables. Inspect with `ip link`,
`sudo ip netns list`, and `sudo nft list tables`. From the control plane, run
`kubectl delete node worker1`. The configuration in `/etc/krab` and state in
`/var/lib/krab-agent` contain node credentials and can be reused for a reinstall.

## Behaviour worth knowing
- If the API server expires a Kubernetes Event, the agent recreates it with
  the current count and last recorded timestamp when the event recurs.
  If the server already has the Event when the agent tries to create it,
  the agent updates its count and timestamp on the next retry. The agent
  forgets publication state when the event leaves its local journal. The API
  server continues to expire the published record according to its Event TTL.
- If the API server rejects a Pod status update with `400`, `415` or `422`,
  the agent keeps retrying that version and names the server's message in
  the log; the published status stays at the last accepted version until a
  retry gets through.
- The WireGuard mesh routes a peer's `Node.spec.podCIDR` only while it sits
  inside the cluster pod supernet and does not overlap this node's own subnet.
  A peer outside it (or overlapping) is named once in the agent log and stays
  unrouted until the annotation is fixed. Peers that overlap each other are
  handled the same way: only the widest prefix stays routed (an equal claim is
  settled by the peer key), so a node cannot capture a neighbour's pod traffic
  by publishing a prefix nested inside it.
- Node conditions MemoryPressure (under 100 MiB available), DiskPressure (under 10% free) and PIDPressure (over 90% of threads) are real; the control plane stops scheduling. Under memory pressure the agent evicts one pod per 30 s: BestEffort first, then Burstable, newest first; Guaranteed, `kube-system` and `system-*` priority are spared.
  The agent keeps its local eviction decision for the same pod UID across
  updates from the API server. A disrupted pod finalized before its local
  statuses terminate publishes every unterminated container as `Terminated`
  with exit code `137` and reason `ContainerStatusUnknown`, as kubelet's
  `TerminatePod` defaults do, instead of leaving them `running` under the
  `Failed` phase until the object is deleted.
  Active node pressure conditions survive agent restarts. Each clears after
  30 consecutive healthy samples in the node status loop. If the Node is
  deleted while the agent is running, the agent recreates it with the current
  readiness and pressure conditions.
- Unused native images are removed when free disk drops under 15% (down to 25% free); images younger than 10 minutes are kept.
  A container mount can wait for image cleanup while other agent tasks continue.
  Pod network setup, removal of stale container directories and preliminary disk
  checks leave the image mount lock available. A failed create reserves the
  container name until its network cleanup finishes.
- If a container has a PID but its shim disappears during native startup,
  the runtime uses any recorded exit status. Otherwise it attempts to remove
  the orphaned instance and records exit code 137 so the worker can reconcile it.
  If youki cannot confirm removal, the runtime reports the cleanup error and
  keeps the container's local state and pod network across agent restarts.
  A subsequent start, stop, or removal retries the cleanup. A replacement
  instance can start after cleanup succeeds. Only one start request at a time
  can retry cleanup and launch the replacement.
- If the shim of a running container disappears before recording an exit
  status, the runtime records exit code 137 and keeps the pod network while
  OCI cleanup is pending. During agent startup it attempts cleanup after
  saving that state. A subsequent start, stop, or removal retries cleanup.
- Removing a native container cancels any restart scheduled by the runtime.
  If cleanup fails, the removal can be retried after the reported error is resolved.
- When a native container managed outside the kubelet worker fails to launch
  during an automatic restart, the runtime retries with a delay of up to
  60 seconds. If shim publication times out, the runtime waits for publication
  to finish before retrying a failed launch. Stopping or removing the container
  cancels the retries.
  If OCI cleanup is pending, the container needs a cleanup retry before it
  can start again.
- For containers without a TTY, the shim publishes the PID after OCI start
  succeeds. If OCI start and the subsequent cleanup both fail, the shim
  records that cleanup is still needed. After an agent restart, that record
  keeps the container and its pod network available for a cleanup retry,
  even if the agent could not update the container checkpoint.
- The native runtime checkpoints a launch before starting its shim. After an
  agent restart it keeps the pod network while it waits for the shim to
  publish its identity. If the launch marker is inaccessible or the shim
  takes more than ten seconds to publish, the runtime retries while keeping
  the network reserved. It adopts a live shim or retries OCI cleanup if the
  shim disappeared before recording an exit. The shim records the OCI
  command's PID and start time under a cleanup lock before executing it.
  The runtime retains the pod's network reservation while the recorded
  command is alive, including after shim loss. The agent also records the
  identity of its own OCI delete commands. If a delete outlives the agent,
  the replacement agent waits before retrying cleanup or starting that
  container.
  For a TTY container with an init PID, cleanup can signal the container
  to let the OCI run command exit before retrying removal. The agent waits
  for youki to report a running TTY, and the shim confirms removal after
  foreground execution. If teardown cannot remove an instance, it keeps the
  node's pod network in place for recovery.
- ConfigMap and Secret updates reach running pods in 1 to 3 minutes (not `subPath`, not env vars, as in kubelet).
- With `--service-proxy`, `sessionAffinity: ClientIP` sticks ClusterIP connections to one endpoint for `sessionAffinityConfig.clientIP.timeoutSeconds` (default 10800 s) using kernel sets: the records survive rule reconciles and agent restarts, and reset when the endpoint is removed, the timeout changes or affinity is switched off, like kube-proxy's affinity tables.
- The native runtime shares memory-backed `emptyDir` volumes across containers in a pod and honors positive `sizeLimit` values, mounted `noexec` with mode `1777` (`2770` and the group with `fsGroup`), like kubelet. Existing pods that use the legacy per-container layout keep it until they are recreated.
- The shipped systemd unit uses transient tmpfs mount units to keep these volumes available across service restarts with `PrivateTmp=yes`. This uses the system D-Bus, the systemd command-line utilities and GNU `timeout`. Keep the volume root on a filesystem that propagates host mounts into the service namespace, such as the default `/var/lib/krab-agent/volumes` on a standard systemd host.
- The kubelet API accepts at most 16 connections per IP and 64 in total.
- The kubelet API remembers a definitive `TokenReview` denial for two minutes,
  like kubelet's webhook cache. Replaying a rejected bearer token answers 401
  from the cache instead of posting a new review, so a token flood cannot
  amplify onto the control plane. Transient review failures are not cached:
  the next request reviews again.
- Each kubelet API cache (token identities, authorization decisions, denial
  replays) holds at most 256 entries. At the limit it first drops expired
  entries and, if still full, evicts the oldest one, so a client replaying
  fresh keys can evict a single entry per insert instead of resetting the
  whole cache.
- `HEAD` on the read-only kubelet API endpoints (`/metrics`,
  `/metrics/resource`, `/metrics/cadvisor`, `/configz`, `/stats/summary`,
  `/pods`) answers `200` with the content type and no body, as on kubelet;
  `HEAD` on other paths answers `404` after the same authorization as `GET`.
- The kubelet-serving certificate is renewed at 80% of its lifetime with a new CSR that an admin must approve again. A failure while generating the request is retried after a minute; the node keeps serving with its current certificate meanwhile.
- Termination message files live under `<volume-root>/<pod-uid>/termlog/<container-name>` and are bind-mounted read-write into the container's `terminationMessagePath` (default `/dev/termination-log`). The agent creates them mode 0666 on purpose: the writing side is the container process, which may run as any UID, and the agent reads the file back into the terminated container's `message`. Anyone who can traverse the volume root on the node can therefore read those messages. A container name that is not a valid DNS label gets no file and no mount, and the message falls back to the container log tail.

## Private images

The native runtime reads `.dockerconfigjson` from the pod's `imagePullSecrets`.
For authenticated pulls, use a registry with Basic authentication or a Bearer
issuer on the same HTTPS host and port. Docker Hub also supports its separate
issuer at `https://auth.docker.io/token`.

A pull connects the worker to the host and port the image reference names over
HTTPS and reports a failure in the container's `ErrImagePull` waiting message
and the `Failed` event as the connection answered it: refused, timed out, a TLS
error, or an authentication rejection from the registry. That is the feedback
kubelet and containerd give for the same failures, and it means anyone allowed
to create Pods can make the worker open a connection to an arbitrary address
and read how it ended; treat permission to create Pods as able to probe
networks reachable from the node. The pull trust store is read once and
`SSL_CERT_FILE` replaces the system roots, the override the Go runtimes honor
too; controlling that environment already means root on the node.

## Experimental CSI filesystem claims

Build on Linux with `cargo build --locked --release -p krabkube --features csi`.
For a native worker, pass both `--csi-driver DRIVER_NAME` and
`--csi-socket /run/path/to/csi.sock`. The external driver runs as root
behind a root-owned Unix socket with write access limited to root. Configure
the driver and worker to see the
same mount paths under the worker's volume root, including the driver's
mounts under `.csi`.

Use a bound filesystem PV and PVC with `ReadWriteOnce`, and a matching
`CSIDriver` with `spec.attachRequired: false`. Pods can request read-only
publication. This path supports one explicitly configured driver. The
agent checks mount identity before reuse and stores recovery state under
the volume root. Delete the consumer Pods and wait for cleanup before
changing the driver or volume root.

The first driver fixture is the upstream sample hostpath plugin. Drivers
that require attachment, credentials, volume attributes, mount options,
or pod information are outside this prototype. Test mount propagation
with the service configuration on the target worker.

## Experimental graceful node shutdown

Build on Linux with `cargo build --locked --release -p krabkube --features logind`
and run the worker with `--shutdown-grace SECONDS`. The agent holds a logind
`shutdown` delay inhibitor while it runs. On `PrepareForShutdown` it closes pod
admission, reports `Ready=False` with reason `NodeShutdownInProgress`, and stops
running pods with their preStop hooks within their termination grace periods:
regular pods first, then `system-cluster-critical` and `system-node-critical`
pods once no regular pod still runs a container or the regular phase ends. Two
thirds of the budget goes to regular pods and the remaining third to critical
pods. Pods assigned to the node while admission is closed do not start. The
agent keeps the inhibitor until it exits: the node proceeds with the reboot
when the logind delay window expires, releasing the lock earlier does not
speed it up. On a cancelled shutdown the agent reacquires the inhibitor before
reopening admission. logind `InhibitDelayMaxSec` must leave 3 s for publishing
pod statuses; the agent caps a larger budget and says so in the log. An
ordinary `systemctl restart krab-agent` does not stop pods: the adoption path
stays in use.

## Static Pods

Run `krab agent --static-pods DIR`: every `*.yaml`, `*.yml` or `*.json` file in
the directory holds one `v1/Pod` manifest, and the Pod runs on this node without
the API server being involved, like kubelet static Pods. Editing the Pod spec in
a file recreates the Pod; comments, key order, whitespace and the manifest's own
status block do not, because the config hash covers the spec.
A mirror published with the older whole-file hash is adopted unchanged and
switches to the spec hash at its first real spec edit. Deleting the file stops
the Pod. Manifests may be up to 1 MiB. An oversized or malformed file is reported
without blocking other manifests, and an existing Pod keeps its last valid
manifest. The uid is derived from the node name, the namespace/name and the
file path, so restarts adopt the running containers. When several files claim
the same namespace and name the last one in sorted file-name order owns the
Pod, as under kubelet's file source, and the superseded file is reported.
`restartPolicy: Never` is
rejected, as kubelet rejects it. An edit to the manifest's labels or
annotations does not restart the Pod, unlike under kubelet, whose config hash
covers the whole manifest: krab lets the labels and annotations follow the
file in place and republishes the mirror copy in the API, so selectors and
readers see the change without waiting for a spec edit.

The derived uid is the Pod's identity: the manifest's own `metadata.uid` is
ignored, so rewriting the manifest with a different uid does not restart or
recreate the Pod.
The uid moves only with the file path or the node name — renaming or moving
the manifest file, or restarting the agent with another `--node-name`,
recreates the Pod with fresh containers and a fresh volume directory, while
kubelet derives the uid from the content and would not restart on a rename.
Resetting a terminal Pod keeps the uid: a spec edit while the Pod reads
Failed or Succeeded resets it in place, so the volume directory and its
emptyDir contents carry over, and the reset Pod can adopt the previous
incarnation's exited containers and report them terminated for a round
before starting the new ones; kubelet would hand the recreated Pod a fresh
uid and fresh volumes. Containers are matched to the Pod by their
`krab.io/*` labels, not by runtime names: a container relabelled onto a
live Pod by hand is neither adopted nor collected while that Pod keeps
running, and is only stopped when the Pod goes away, so relabelling
containers outside the agent is not supported.

While the API is reachable each static Pod appears as a mirror Pod: the same
namespace and name, `kubernetes.io/config.source=file`,
`kubernetes.io/config.mirror` (the static uid) and `kubernetes.io/config.hash`
annotations, and the Node as owner, so `kubectl get pods` and live statuses
work, and `kubectl logs`, `exec`, `attach` and `port-forward` reach the
containers of the manifest Pod. Deleting the mirror does not stop the Pod —
the agent recreates it within 15 s — while deleting the file stops the Pod and
removes the mirror. If the agent misses the removal notification, it uses the
API UID saved with the mirror's last published status. This limits the
deletion request to that instance. An API Pod wearing a manifest's name is
reclaimed. If deletion is already pending with zero grace and blocked by
finalizers, the agent retries mirror creation with backoff while the
finalizers run. If the node object itself is deleted and recreated under the
same name, the agent re-registers it and repoints each owned mirror's owner
to the new UID, so cascade deletion of the node still collects the mirrors.
A refused repoint (for example a 403 on kubeadm, where the node credential
may not patch Pods outside their status subresource) is logged once per
mirror and retried every sync round.
The agent credentials must allow creating Pods bound to this
node. The upstream node authorizer already grants that, and on the native
control plane the agent holds the admin kubeconfig. A mirror the API server
refuses (for example `hostNetwork` on the native control plane) is logged and
retried while the Pod keeps running.

The Linux CI static Pod smoke test pulls its pinned k3s control-plane image
from `mirror.gcr.io`, with Docker Hub as a fallback for the same digest.

## Dual-stack (opt-in)

Pass `--native-pod6-cidr CIDR` or `--native-pod6-cidr auto` to the agent
(`--runtime native`). `auto` adopts the IPv6 pod CIDR the control plane
assigned to this node (`Node.spec.podCIDRs[1]`); with the flag unset the
worker is IPv4-only and keeps no IPv6 allocation state. Pods then get one
address per family (`status.podIPs` stays IPv4-primary in `podIP`, a
`status.podIPs` fieldRef renders `v4,v6` like kubelet). IPv6 egress is
masqueraded through the bridge gateway; destinations in reserved ranges
(loopback, link-local, carrier-grade NAT, unique-local, multicast) are
dropped, as the private IPv4 ranges are. NetworkPolicy peers and `ipBlock`
rules match both families. With `--service-proxy` the ClusterIP DNAT covers
the IPv6 address of dual-stack Services (on `krab serve`, allocate it with
`--native-svc6-cidr CIDR`), and with `--cluster-dns` pods get two
`nameserver` lines in resolv.conf (IPv4 first) and resolve `A` and `AAAA`
from the node resolver. The mode is IPv4-primary. Between two krab workers a
Pod reaches another Pod's IPv6 address when you also pass `--cluster-cidr6
CIDR`: the cluster-wide IPv6 supernet that contains every node's pod IPv6
subnet. The agent then advertises each peer's `Node.spec.podCIDRs[1]` through
the WireGuard tunnel (allowed-ips and an `ip -6 route`), admits that supernet
across the forward chain, and leaves pod-to-pod IPv6 un-masqueraded inside it,
so a peer keeps its real address and NetworkPolicy still applies. Without
`--cluster-cidr6` the tunnel carries only IPv4 and cross-node traffic stays
IPv4, as before. `--cluster-cidr6` is refused without `--wireguard`, and an
IPv6 worker in a WireGuard mesh is refused without it, so a mesh never
silently drops the second family. Connections that a node itself opens to a
pod's IPv6 address are still not routed: the node-address watcher tracks IPv4
only. The watcher logs each IPv6 or malformed `InternalIP` once while it
remains in the node's reported addresses. IPv6-only nodes and IPv6 hostPort
are not supported (ADR 0011).

The `dual6` agent compatibility check verifies that ingress isolation blocks
cross-node TCP and UDP over IPv6 while both listeners still answer from inside
the destination Pod. Each blocked probe must report a completed attempt with
no reply. An allow policy must then restore both cross-node connections.

## NodePort

With `--service-proxy` the agent also DNATs NodePorts on the node's own
addresses (`fib daddr type local`), both families, TCP and UDP, resolving
the endpoint by the port name and `targetPort` like the ClusterIP rules.
`externalTrafficPolicy: Cluster` (the default) balances across every ready
endpoint and masquerades the connection, so an endpoint on another worker
answers through this node; `externalTrafficPolicy: Local` DNATs only the
endpoints running on this node and keeps the client address. A NodePort
with no endpoint to serve gets no rule and the kernel refuses the
connection, as an unprogrammed kube-proxy chain does. Headless Services
that publish a nodePort are covered too.

When a ServicePort claims a NodePort this node cannot serve in a family
(`externalTrafficPolicy: Local` with no local endpoint, or no ready
endpoint in that family at all), a verdict takes the place of the DNAT:
new connections to the node addresses on that port are dropped while the
Service has endpoints elsewhere in the family, and refused when none are
ready anywhere. Loopback is exempt. The rule also shadows a host process
listening on the wildcard address for the same port: traffic to a node IP
meets the verdict before the listener. kube-proxy's NodePort INPUT
verdicts do the same, so this is deliberate parity, not a bug.

## Projected service account tokens

The agent rotates a `serviceAccountToken` for each path it provides in a
projected volume. If the API grants a shorter lifetime, the agent bases the
refresh margin on the time remaining at issuance. A 600-second grant
is due for rotation about 470 seconds after receipt, before it expires.
If the API fails to issue a replacement, the agent keeps
the current token file and waits at least 60 seconds before retrying rotation
for that path. A request the API server itself rejects (HTTP 4xx, such as a
disallowed audience) waits the same minute instead of being reposted on every
projection refresh. If a later source supplies the same path, its value takes
precedence. If that source stops supplying the path, the agent requests a fresh
token when it refreshes the projection. Each refresh applies the current source's
file mode along with its contents. Token files use the projected volume's
`defaultMode` and retain group-read access for its `fsGroup`. Every refresh also
drops files the sources stopped supplying, at any depth, and replaces a path that
switches between a file and a directory.

## Limitations

- PodCertificate projection on the native Linux worker uses the v1
  PodCertificateRequest API. A projected volume can contain one ECDSAP256
  PodCertificate with a `credentialBundlePath` and ClusterTrustBundle sources
  with distinct output paths. Mount the whole volume when combining these
  sources. Separate key and chain paths, custom projection user fields,
  other key types and other source combinations are unsupported.
- Linux native workers support Pod image volumes for layered OCI container
  images, with the volume's `Always`, `IfNotPresent` and `Never` pull
  policies. They mount image content read-only with execution disabled.
- For regular native containers on Linux cgroup v2, a resize with the
  `NotRequired` policy can change CPU and memory requests and add or change
  CPU and memory limits. Adding or lowering a memory limit requires usage
  below the new limit and no active swap; while the usage stays too high the
  agent retries the resize at most once every 10 s per container without
  restarting it, repeating the first failure message. If multiple containers
  have pending errors, `PodResizeInProgress` shows the first affected regular
  container in spec order, then falls back to init containers in spec order.
  Applying or rolling back a resize clears only that container's error and
  retry delay. A regular init container also clears them when it completes
  successfully.
  Removing a memory limit raises it to unlimited in place without restarting
  the container and restores `memory.swap.max` to `max` when the kernel
  exposes it. The agent verifies the cgroup
  before publishing the allocation in Pod status, including
  `memory.swap.max` when the kernel exposes it and the container has an
  expected swap limit. If the update fails partway through, the agent rolls
  back the cgroup values it already changed and reports the first rollback
  error. Both rollback and recovery of committed settings check current
  memory usage before lowering the limit. The higher limit remains in effect
  while usage is at or above the previous limit.
  It restores the committed settings if a restart interrupts the resize.
  If restoring the settings of a running regular container fails, the agent
  retries at most once every 10 s and reuses the first failure message.
  When a resized container starts again, the runtime reapplies the saved CPU
  shares, CPU quota and memory limit to its OCI configuration.
  The k3s v1.37 compatibility check adds a 50 MiB
  memory limit to a running container and checks that `memory.swap.max`
  changes from `max` to `0` without restarting the container.
- CPU limits are enforced as a CFS quota over a 100 ms period, kubelet's
  default. `--cpu-cfs-quota-period MS` on the agent (1 to 1000, the range
  kubelet accepts) scales the quota written for CPU limits with a different
  CFS period; containers already running keep their cgroup values until the
  next resize or restart.
- Linux only. No Windows or in-tree cloud volumes. IPv6 is opt-in dual-stack on IPv4-primary native workers (see above).
- With `--native-subnet auto`, the worker reads the primary CIDR from Node
  `spec.podCIDRs` and falls back to `spec.podCIDR`. `--native-pod6-cidr auto`
  adopts the second CIDR for pod IPv6; without that flag, on an IPv4-primary
  dual-stack cluster krab uses only the IPv4 allocation.
- NetworkPolicy is off by default. Enable it with `--network-policy`, `modprobe br_netfilter` and `kubectl apply -f deploy/cluster/krab-agent-netpol-rbac.yaml` (nodes may then list all pods, namespaces and policies). A pod starts only after its rules are in place (container creation fails and is retried if they cannot be applied within 15 s); DNS to the node resolver stays allowed under egress rules; policies match source addresses, so do not combine them with pods that may forge packets (`NET_RAW`, privileged); clusters above 20000 pods are not supported.
- `--service-proxy` also clears stale UDP Service flows with the `conntrack`
  tool: after a rule update that removes a backend, it deletes exactly the UDP
  flows NATed from that ClusterIP:port to the removed endpoint (same k-tuple as
  kube-proxy, TCP flows are never cleared), and on start it reconciles the UDP
  flows of the ClusterIPs it serves against the current endpoints. The tool is
  not part of the agent; without it the agent logs one notice and those flows
  age out on their own.
- Volumes: emptyDir, hostPath (with `--allow-host-path`), ConfigMap, Secret, projected and downwardAPI. Local-path PVCs are available with `krab serve`. While a claim is being deleted the serve API rejects new Pods that reference it with `persistentvolumeclaim is being deleted`; the claim itself waits until no Pod uses it. `--allow-host-path` takes a directory prefix or an exact path; paths under system directories (`/`, `/proc`, `/sys`, `/dev`, `/etc`, `/root`, `/run`, `/var/run`, `/boot`, `/var/lib/docker`) are refused unless an entry names the exact path, e.g. `--allow-host-path /etc/hosts` for the kubelet-managed `/etc/hosts` conformance test. An entry may also name `/` itself (e.g. node log collectors such as the Sonobuoy systemd-logs plugin mount the node root); it then opens only mounting `/` exactly and never acts as a prefix.
- `hostNetwork` pods run only with `--allow-host-network` on the agent (off by default; such a pod sees the node's interfaces and loopback services). `dnsPolicy: ClusterFirstWithHostNet` gives it cluster DNS.
- `securityContext.capabilities.drop` is applied; adding a capability outside the default set needs `--allow-capability NAME` on the agent. `krab serve` rejects every capability add unless the same repeatable flag names it, including capabilities the agent grants by default; names are case-insensitive and the `CAP_` prefix is optional. Kubernetes v1.39+ `kubectl debug` without `--profile` adds `SYS_PTRACE`, so debugging against `krab serve` needs `--allow-capability SYS_PTRACE` there (or `--profile=baseline`, which adds nothing).
- A different `host` in a probe or lifecycle hook requires `--allow-probe-host` and an IP assigned to a running pod on the same worker within `--cluster-cidr`. With NetworkPolicy enabled, the override requires a current policy snapshot and is refused when the source has egress isolation or the target has ingress isolation.
- A `grpc` probe is judged by opening the TCP connection: an open socket passes. The agent does not send a `grpc.health.v1.Health/Check` request, so a gRPC server that accepts connections but hangs or reports `NOT_SERVING` passes readiness and liveness probes here, where the kubelet would fail them.
- A native sidecar (`initContainers` entry with `restartPolicy: Always`) runs its `readinessProbe` only (and counts as ready while running when it has none); a `livenessProbe` or `startupProbe` on the sidecar itself is ignored. A sidecar that is running but hung keeps running here until it exits on its own, where the kubelet would restart it on the liveness failure. Regular containers run all three probes as usual.
- Pods with a sysctl outside the safe list fail with `SysctlForbidden`. Every pod network namespace (not `hostNetwork` pods) gets the same CRI defaults containerd 2.x applies: `net.ipv4.ip_unprivileged_port_start=0` and `net.ipv4.ping_group_range=0 2147483647`, so a non-root container can bind port 53/80 and use ping without extra capabilities; a pod that sets either sysctl itself keeps its own value.
- `shareProcessNamespace: true` runs every container of the pod (including
  init and ephemeral ones) in one shared PID namespace. A small holder process
  started by the agent (`krab pause`) is PID 1 of that namespace, the role the
  pause container plays upstream; it survives agent restarts and is stopped
  with the pod. The holder belongs to the pod UID, including for
  `hostNetwork` pods. A replacement with the same name waits until the
  previous holder is released. The agent retries deferred release after
  removing the old containers. Containers started before the pod got to a
  krab worker that supports this keep their own PID namespace until they are
  recreated.
- Privileged containers run only with `--allow-privileged` (off by default; they get every capability, the node's `/dev` and no seccomp). `no-new-privileges` is applied unless the container sets `allowPrivilegeEscalation: true` or is privileged; upstream kubelet escalates when the field is unset, krab does not.
- The operator sets the seccomp profile for native pods with `--native-seccomp-profile`.
- Native disk-backed EmptyDir supports `subPath` and `subPathExpr`. The latter
  uses the container's resolved environment, including Downward API values.
- Service-name aliases (`<svc>`, `<svc>.<ns>.svc.<domain>` as Docker network aliases and managed `/etc/hosts` entries for endpoint Pods) are opt-in via `--service-aliases` (off by default): they resolve straight to endpoint Pod IPs, bypassing ClusterIP balancing and the `port → targetPort` mapping, and on native workers the `/etc/hosts` entries shadow cluster DNS answers for those names. Cluster DNS (`--cluster-dns`) is the supported discovery path. With the flag set, the agent watches core/v1 `Endpoints` and reconnects endpoint Pods with the new alias list whenever the Service endpoints change (a short network break, the address may change); without it the agent never reads `Endpoints`.
- Cluster DNS (`--cluster-dns`) answers `A`/`AAAA` for Service names (ClusterIP and headless, with the full ready-endpoint list), `SRV` for named Service ports, `PTR` for ClusterIPs and `CNAME` for ExternalName Services; an `A`/`AAAA` query for an ExternalName Service carries the target's addresses behind the CNAME, followed through in-zone records first and through the upstream resolver otherwise. Out-of-zone queries go to the `kube-system/kube-dns` Service's ready endpoints while it has them (so cluster DNS configuration — Corefile forwards, stub domains — applies to pods scheduled on krab), and to a resolver configured in the node's `/etc/resolv.conf` otherwise. When neither source provides an upstream, out-of-zone queries receive `REFUSED` and local Service records still resolve. The resolver tracks a UDP budget per source IP, with a burst of 300 queries and a refill rate of 100 queries per second. It drops queries over budget without a reply. When the 8192-entry table fills, the resolver checks for fully refilled entries at most once per second and drops queries from untracked sources until space is available. The limit applies only to UDP. Headless Services also serve per-endpoint address records: each ready endpoint answers at `<hostname>.<service>.<namespace>.svc.<domain>` (or its dotted-dashed address when the endpoint has no hostname), like CoreDNS, so a Pod's `<hostname>.<subdomain>.<namespace>.svc.<domain>` FQDN resolves both through DNS and through the managed `/etc/hosts`. Pods not published through a headless Service have no address records (CoreDNS `pods insecure`-style `<ip>.<namespace>.pod.<domain>` names are not served).
- NodePort with `externalTrafficPolicy: Cluster` is always masqueraded, so the endpoint Pod never sees the client address there (kube-proxy preserves it in-cluster); the stale UDP flow cleanup above covers ClusterIP flows only, NodePort UDP flows age out on their own; SCTP is not proxied on NodePorts, as it is not on ClusterIPs. Marked flows carry fwmark `0x4000` only during their in-host traversal and the agent clears it at postrouting on every marked packet before it leaves the node; host tooling that puts policy on the same bit shares the usual kube-proxy `--masquerade-bit` caveat. `sessionAffinity: ClientIP` sticks ClusterIP connections to one endpoint (kube-proxy does the same for NodePorts, which krab still balances per connection).
- Not CNCF-certified; see `bench/RESULTS.md` for the `[NodeConformance]` results.
