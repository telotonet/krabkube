# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- The built-in cluster DNS limits UDP requests per source IP to 100 per
  second with a burst of 300. Requests over budget are dropped without a
  reply.
- New native container IDs include a digest of pod identity, so a replacement
  pod can reuse its name without colliding with an old container ID. Running
  containers keep their IDs and cgroups when the agent is upgraded.
- `krab agent --cluster-cidr6 CIDR` routes pod IPv6 across krab workers:
  each peer's `Node.spec.podCIDRs[1]` joins the WireGuard tunnel
  (allowed-ips and routes), the supernet crosses the forward chain and stays
  un-masqueraded, and NetworkPolicy keeps matching the traffic. The flag is
  required when `--wireguard` runs with `--native-pod6-cidr`; without it the
  mesh stays IPv4-only, as before.
- `/metrics/cadvisor` on the agent answers in cAdvisor metric names for
  Grafana and Lens dashboards: machine CPU and memory, per-container CPU,
  memory and start time, and node CPU, memory working set and filesystem
  series under `id="/"`. It uses the same `nodes/metrics` authorization as
  `/metrics`.
- `/stats/summary` on the agent carries the node root filesystem in the
  kubelet Summary API `fs` section: capacity, available and used bytes and
  inode counters. Filesystem counters exist only there, as on kubelet.
- An agent started with `--kubelet-listen off` posts a `KubeletAPIDisabled`
  event on its node object. Use `kubectl describe node` to diagnose
  missing metrics and connection failures from `kubectl logs` and `exec`.
- The kubelet API caches a definitive `TokenReview` denial for two minutes,
  as kubelet's webhook token cache does. A replayed rejected bearer token gets
  401 without a new review, so token floods no longer amplify into TokenReview
  requests on the control plane. Transient review failures stay uncached.
- `krab agent --native-ingress-iface NAME` (repeatable) accepts pod traffic
  into the pod subnet from another interface, such as `flannel.1`, beside the
  WireGuard tunnel.
- Dependency checks run in CI (`deps` workflow, weekly and on every
  `Cargo.lock` change): `cargo deny` rejects RustSec advisories, yanked
  crates, licenses outside the allow list, wildcard versions and sources
  other than crates.io. The rules live in `deny.toml`.
- `deploy/migrate.sh` moves a Flannel (vxlan) worker instead of refusing: it
  keeps `flannel.1`, its routes and peers, and lets pods talk to the cluster
  over it. The kube-flannel pod keeps running on the node with `--agent-args
  "--allow-privileged --allow-host-network --allow-host-path ...
  --allow-capability NET_ADMIN --allow-capability NET_RAW"`.
- `deploy/migrate.sh` moves a Calico worker too: it keeps felix and bird
  running (bird re-advertises the node pod CIDR from the interface route of
  krab's bridge; check no Calico IPAM block covers that range)
  and accepts pod traffic from the cluster
  CIDR from any interface with `--native-trust-cidr`. A live `tunl0` becomes
  the declared ingress interface. calico-node must pin its node address
  (`IP_AUTODETECTION_METHOD=kubernetes-internal-ip`), or it would take over the
  krab0 bridge's pod-gateway address as its BGP identity and lose every peering.
  Cilium and other overlays still refuse without `--force`.
- `krab serve --allow-capability NAME` (repeatable) lets the API admit pods
  and ephemeral containers that add exactly those capabilities. Every other
  capability add stays rejected, so `kubectl debug` with the default profile
  on Kubernetes v1.39+ (which adds `SYS_PTRACE`) works with
  `--allow-capability SYS_PTRACE`. Names are case-insensitive and the `CAP_`
  prefix is optional.
- `krab serve` serves `discovery.k8s.io/v1` EndpointSlices. A built-in
  controller mirrors each Service's `Endpoints` into slices of at most 100
  endpoints per address family and port set, labelled
  `kubernetes.io/service-name` and
  `endpointslice.kubernetes.io/managed-by=endpointslice-controller.k8s.io`.
  Mirrored endpoints carry `hostname`, `nodeName` and `targetRef`, mirrored
  ports keep only `name`, `port`, `protocol` and `appProtocol` (as upstream
  drops `hostPort`), and slice names carry a deterministic 5-character
  suffix from the same alphabet as upstream generated names. An `Endpoints`
  object carrying the `endpointslice.kubernetes.io/skip-mirror=true` label,
  an `Endpoints` used for leader election (annotated
  `control-plane.alpha.kubernetes.io/leader`, as upstream keeps those out of
  service endpoints), and slices without the `krab.io/managed-by` annotation
  stay untouched: the controller never adopts or rewrites a slice another
  owner holds. The agent's service proxy and cluster DNS pointed at native
  serve now build DNAT and DNS records instead of retrying a 404.

### Changed

- The worker allocates fewer temporary copies of pod specs and metadata
  when it synchronizes pods from the API.
- `krab agent join --token TOKEN` and `krab serve --token TOKEN` now warn on
  stderr that the value is readable in the process list while the process
  runs. Pass `--token-file` or `KRAB_JOIN_TOKEN` to join, and `KRAB_TOKEN` to
  serve, to keep the token out of `ps`.
- A disrupted pod the agent finalizes before its local statuses terminate no
  longer shows containers as `running` under the `Failed` phase until the
  object is deleted: the terminal eviction status converts every unterminated
  container status to `Terminated` with exit code `137` and reason
  `ContainerStatusUnknown` (init containers only inside the initialized
  prefix), the same defaults kubelet's `TerminatePod` applies.
- Removing a container's memory limit through in-place Pod resize now raises
  `memory.max` to `max` without restarting the container, as upstream does.
  Before, removing the limit was refused for in-place resize and replaced the
  container. Swap returns to `memory.swap.max` `max` when the kernel exposes
  the file.
- A Pod with `shareProcessNamespace: true` now runs: its containers (init and
  ephemeral included) share one PID namespace, held open by a small `krab
  pause` holder process that is PID 1 of the namespace, the role the pause
  container plays upstream. 0.2.10 rejected such a Pod with
  `UnexpectedAdmissionError`; before 0.2.10 the field was silently ignored.
- `krab agent --cpu-cfs-quota-period MS` (1 to 1000, the same range kubelet's
  `--cpu-cfs-quota-period` accepts) sets the CFS period CPU quota enforcement
  uses, instead of the fixed 100 ms default. The quota written for a CPU
  limit scales with the period the same way kubelet's `MilliCPUToQuota`
  does; with the flag absent the values are unchanged.

### Fixed

- A missing subPath now follows the mount type kubelet uses: a volumeMount
  whose `mountPath` has no trailing `/` gets an empty file at the subPath
  (parents stay directories), and only a trailing `/` creates the whole path
  as a directory. Before, krab always created a directory, so a configMap
  subPath of an absent key hit "subPath mount target has the wrong type"
  against a file mount target and the pod refused to start where kubelet
  starts it with an empty file.
- `migrate.sh` rollback now picks the firewall source by files, not by
  directories: a crash between staging and publishing the snapshot used to
  leave an empty `iptables.new` that blocked the operator backup import and
  `restore_kubelet` silently restored nothing. Non-empty staged files are now
  published by the rollback, unusable empty ones are discarded, and the
  `/etc/krab/migrate/iptables.v4` backup is imported whenever no usable
  snapshot file exists.
- `migrate.sh` no longer continues moving a kubeadm worker when kubelet could
  not be stopped: a `systemctl stop kubelet` failure aborts the migration into
  its automatic rollback, a stop systemd force-terminated after
  `TimeoutStopSec` is caught through the unit's `Result` property (systemd
  still exits 0 and reports the unit inactive after killing a hung ExecStop),
  and a post-check refuses to proceed while the unit is still active. A stuck
  stop (a timed-out CNI teardown, say) used to let the move print success
  while the old kubelet kept reporting `containerd://` next to krab and
  kube-proxy brought the stripped firewall chains back.
- Accepted API connections (agent kubelet API, `serve` HTTP and HTTPS) now
  enable TCP keepalive with a 60-second idle time and 10-second probes: a
  half-open `kubectl exec` or port-forward session is torn down in about two
  minutes and releases its streaming seat, instead of holding one of the 64
  seats for the full four-hour idle timeout.
- The agent caps SPDY stream data buffered for unread streams at 64 MiB per
  exec or port-forward session: frames past the cap reset the offending
  stream instead of buffering, a stream whose reader stalls is dropped after
  30 seconds, and unaccepted streams left over by session setup are released
  right away. A client with exec rights can no longer inflate the agent heap
  by roughly 2 GiB in one session.
- The README and the agent docs no longer list `kubectl attach` as
  supported: the streaming endpoints answer `attach` with a `NotImplemented`
  failure on the error channel, as they always did. Use `kubectl exec`.
- The agent's kubelet API answers `HEAD` on `/metrics`, `/metrics/resource`,
  `/metrics/cadvisor`, `/configz`, `/stats/summary` and `/pods` with
  `200` and no body, as kubelet does, instead of `404`.
- The agent's kubelet API token and authorization caches evict expired
  entries and then the oldest one when full, instead of dropping the whole
  cache at 256 entries, so a client replaying fresh tokens can no longer
  force a webhook review for every other cached client.
- `/metrics` and `/metrics/cadvisor` escape carriage returns in Prometheus
  label values as `\r`, as the text format requires.
- Worker migration stops during preflight if checking for a running Calico
  container fails on a worker without `tunl0`, even with `--force`.
- Worker migration takes the HTTPS API server address from the current kubelet
  kubeconfig context and stops during preflight if that lookup fails.
- Worker migration stops during preflight if it cannot compute the discovery
  CA pin from the kubeadm CA certificate.
- Worker migration rejects invalid IPv4 cluster CIDRs during preflight,
  before stopping kubelet.
- Worker migration validates the assigned IPv4 primary pod CIDR before
  stopping kubelet when krab uses automatic subnet selection.
- Worker migration `--check` reports firewall snapshots left by an
  incomplete rollback and directs the operator to retry `--rollback`.

- Worker pod and container memory working sets exclude inactive file cache
  for `kubectl top`, Prometheus and the kubelet Summary API. The cAdvisor and
  Summary API usage fields still report total memory consumption.

- Agent Cluster DNS forwards out-of-zone queries only to ready kube-dns
  endpoints or a resolver configured on the node. With neither available,
  it returns `REFUSED` for those queries.

- The docker backend only treats the network named `krab` and objects with
  the `krab_` name prefix as its own. A docker socket client could label any
  network or volume `krab.io/managed=true` under a name like `krabnet`, and
  agent teardown deleted or refused it by name prefix alone; now only the
  names krab itself creates pass the guard, matching container management.
- The WireGuard mesh no longer routes two peers whose pod CIDRs overlap:
  only the widest prefix keeps its route (an equal claim is settled by the
  peer key) and the loser is named once in the agent log. A node that
  published a prefix nested inside another node's range used to capture that
  node's pod traffic, because the more specific route wins.
- Native network cleanup continues if the host veth disappears when the kernel
  finishes tearing down its pod network namespace.
- When the agent cannot delete its bootstrap token or bootstrap kubeconfig
  after the client certificate is issued, it now says so in its log and names
  the file instead of staying silent: while the token is still valid, a reader
  of that file can request a client certificate, so the operator can remove it.
- The kubelet API no longer trusts the CA that verifies the API server as a
  fallback client CA when `--client-ca` is not passed and the
  `extension-apiserver-authentication` ConfigMap cannot be read. On clusters
  where those CAs differ, any certificate signed by that CA (serving ones
  included) could authenticate to the node as a subject its holder picked.
  The agent now trusts only the CA named by `--client-ca` or by the
  ConfigMap; with neither readable the kubelet API serves bearer tokens only
  until a source answers. `deploy/cluster/krab-agent-rbac.yaml` grants the
  nodes group `get` on that one ConfigMap.
- Before the agent installs a client certificate, at join and at every
  renewal, it checks the certificate's subject CN and refuses one signed for
  another identity than its own `system:node:<name>`. A misconfigured CSR
  approver can no longer hand the node another node's certificate silently.
- The agent's kubelet API keeps a container name taken from the exec and
  attach path from injecting extra query parameters: the name is
  percent-encoded when the bridge rewrites the stream request, so a segment
  like `x%26stdin%3dtrue` can no longer flip the flags of the request.
- A ServiceAccount token request the API server rejects (HTTP 4xx, for
  example an audience the server does not allow) no longer repeats on every
  projection refresh. The agent waits the same minute it uses for failed
  token rotations, then issues again; a successful request clears the wait.
- When two static Pod manifest files claim the same namespace and name, the
  last file in sorted file-name order now owns the Pod and the superseded
  file is reported, as under kubelet's file source; before, the first file
  won and the later one was ignored.
- The static Pod config hash now covers the Pod spec instead of the raw
  manifest bytes. Editing a comment, the key
  order, the whitespace, the file format or the manifest's own status block
  no longer recreates the Pod and no longer resets its published status.
  Mirrors published with the older whole-file hash are adopted unchanged and
  move to the spec hash at their first real spec edit.
- Static mirror Pods no longer keep a dangling owner after the agent
  re-registers its Node. The node object can be deleted and recreated under
  the same name (for example by the node lifecycle controller after a long
  NotReady window), and the mirror's `ownerReference` used to stay pinned to
  the UID captured at creation, so no garbage collector would ever clean the
  mirrors if the node left for good. The agent now publishes the live UID into
  its local store on re-registration and repoints an owned mirror's owner to
  it.
- A write to a `.../status` subresource no longer erases the stored status
  when the request body omits `status` or sends it as `null`; such a request
  is rejected with a `422` naming `status`. A wiped status could make a
  finished Pod start again, and no real client sends a status update that
  carries no status.
- A Pod created against a claim whose deletion is in flight is now rejected
  on `krab serve` with `persistentvolumeclaim "x" is being deleted`: the
  claim record survives until krab sees that no Pod uses it, so a Pod let in
  during that window could never mount it. This is the standalone pair of the
  upstream scheduler gate. A Pod referencing a claim that is already gone
  still starts and waits on its volume, as before.
- A standalone claim with `spec.volumeName` set by hand now posts one
  `ProvisioningSkipped` warning event per value instead of staying `Pending`
  in silence: krab binds only volumes it provisions itself. Clearing the
  field lets the provisioner bind the claim on the next pass.
- Controller and agent object updates now merge over the stored object
  atomically: a concurrent `kubectl` or controller write can no longer be
  silently overwritten by a status update that read the object earlier. The
  loser of the race retries against the fresh state instead of losing its
  change until the next sync pass.
- The endpoints controller manages a Service with an empty `spec.selector:
  {}`: an empty selector selects every Pod in the namespace, as upstream
  reads it. Only a missing selector leaves the Endpoints out of band.
- The endpoints controller keeps a terminating Service's Endpoints until the
  Service object itself is gone, as upstream does. A Service stuck with
  finalizers no longer drops its backends the moment deletion starts.
- The standalone deployment controller now settles the `Progressing`
  condition to `False` with reason `NewReplicaSetAvailable` once the rollout
  has fully progressed, as upstream does. It stays `True` only while the
  deployment is actually progressing or, with `False` and reason
  `DeploymentPaused`, while paused.
- The standalone deployment controller clamps a negative `maxSurge` or
  `maxUnavailable` percentage to zero, as it already did for plain integers.
  A negative surge no longer pushes the rollout ceiling below the replica
  count and stalls the update.
- Projected service account tokens granted a shorter lifetime than requested
  rotate near the end of that lifetime, avoiding repeated TokenRequests on
  every refresh tick.
- Keep a pod's local memory-pressure eviction decision across updates from
  the API server while the pod UID stays the same.
- The agent skips redundant deletes when a stale static Pod mirror is already
  terminating with zero grace and waiting for finalizers.
- When the agent misses a static Pod removal notification, cleanup uses the
  mirror's API UID as the deletion precondition.
- The standalone `krab serve` node controller publishes the host addresses
  with the Node it registers: `status.addresses` carries the internal IPv4
  and IPv6 at creation and backfills nodes whose list is empty, so pod
  `status.hostIP` and `status.hostIPs` are no longer empty forever.
- A WireGuard peer whose announced pod CIDR falls outside the cluster
  supernet or overlaps this node's own subnet is now named once in the agent
  log instead of being dropped silently, so a misconfigured `podCIDR`
  annotation no longer blackholes that peer's mesh route with no clue.
- The standalone `krab serve` node heartbeat bounds its container-runtime
  list to eight seconds: a hung runtime now makes the node `Ready=False`
  and recovers on a later tick when the runtime answers, instead of freezing
  with the last status forever.
- The node-address watcher drops cached warnings when nodes or their
  unsupported internal addresses disappear from the API.
- Recurring Kubernetes Events are published again with the current count and
  timestamp after the API server expires their previous record. A create
  conflict schedules an update to the existing Event. The agent releases
  cached publication keys when events leave the local journal.
- A Pod status version the API server rejects with `400`, `415` or `422` is
  retried on the agent's regular retry schedule instead of being marked as
  published. Before, the rejected version was silently missing from the API
  until the Pod's next status change.
- A Pod status the agent owns is published even when it carries no `phase`:
  conditions like `Initialized` or the `PodResizeInProgress` retraction reach
  the API before the Pod reaches its first phase instead of waiting for one.
  A status with no phase and no conditions stays unpublished, as before.
- An edit to a static Pod manifest's labels or annotations now follows into
  the store and into the API mirror Pod: the agent republishes the mirror
  copy, so label selectors and readers see the change at once instead of
  waiting for a spec edit. kubelet counts such an edit as a new config and
  restarts the Pod; krab keeps the containers running and replaces only the
  API-side copy.
- A transient failure while generating the kubelet-serving certificate request
  is retried after a minute instead of ending the renewal task forever, so the
  node keeps renewing its serving certificate past a self-signed expiry.
- Static Pod scans limit each manifest to 1 MiB. An oversized edit keeps the
  last valid manifest and other files continue to load.
- The API rejects ephemeral container names that are not lowercase RFC 1123
  labels with `Invalid`, on the `pods/ephemeralcontainers` subresource and in
  Pod specs alike, as kube-apiserver does. Such names used to be stored even
  though no worker could ever run or attach to that container.
- A volume refresh removes files its sources stopped supplying at any depth,
  for projected, ConfigMap and Secret volumes alike, and a path that switches
  between being a file and a directory updates instead of blocking the refresh.
- Projected volumes rotate each active `serviceAccountToken` path before expiry,
  preserve `fsGroup` access, and apply the current source's mode when a path
  changes source. A failed rotation request keeps the existing token file and
  waits at least 60 seconds before retrying.
- Native container launches can wait for image garbage collection without
  blocking other tasks on the same executor thread. Network setup and removal
  of stale container directories leave the image mount lock available.
- A replacement pod with `shareProcessNamespace` waits for the previous
  pod UID's PID namespace to be released, including with `hostNetwork`.
- DNS replies keep the question section for exactly-253-character query
  names: the response encoder and the query parser now share one name limit,
  so an NXDOMAIN for a maximum-length name is no longer sent as a bare header.
- A stuck in-place memory resize no longer posts a new event and a Pod
  status patch on every retry: the agent retries at most once every 10 s,
  repeats the first failure message, and repeated failures bump the count
  of the container's `FailedResize` event. Each container keeps its own retry
  delay and error, so another container's rollback cannot hide the error.
- A regular init container clears its pending resize error when it exits
  successfully, allowing the Pod to drop `PodResizeInProgress` when no
  other resize errors remain.
- Restarting the agent preserves active node pressure conditions through
  the normal recovery window.
- Node condition transition times follow the status accepted by the API
  server. If it rejects a NotReady update and the runtime recovers, the
  next Ready heartbeat keeps the previously published transition time.
- A node whose kernel is booted with `ipv6.disable=1` keeps reconciling its
  WireGuard mesh for IPv4: an unreadable IPv6 route table reads as empty, and
  IPv6 routes are applied after every IPv4 peer and route, so a configured
  `--cluster-cidr6` fails the pass visibly without freezing the IPv4 mesh.
- A node started with `--kubelet-listen off` no longer advertises its kubelet
  endpoint on port 10250: it reports the port it really listens on, `0`, as
  kubelet does with a zero port. `--kubelet-listen ADDR:0` is now rejected
  with that hint instead of opening an ephemeral port.
- `deploy/migrate.sh` restores and consumes the firewall snapshots from the
  current move on rollback. A failed restore can be retried. User rules with
  `KUBE-`/`CNI-` marks come back after rollback, and later rollbacks preserve
  rules added after the restore.
- `deploy/migrate.sh` keeps kubelet stopped and preserves the network and
  firewall snapshots if container cleanup is incomplete during rollback.
  The agent removes completed OCI containers during shutdown so their
  state no longer blocks rollback.
- `deploy/migrate.sh` stops before installing krab if the node's current
  container runtime cannot be read from the API.
- `deploy/migrate.sh` requires a successful API response confirming the node
  is cordoned before it proceeds with the migration.
- `deploy/migrate.sh` stops if reading `kubeadm-config` fails while inferring
  the pod CIDR. Passing `--cluster-cidr` skips that lookup.
- `deploy/migrate.sh` confirms the expected runtime and Ready condition in one
  successful Node status read before reporting migration or rollback complete.
- Worker migration applies filtered firewall rules only after a successful
  read. A failed IPv4 cleanup triggers rollback and a failed IPv6 read skips
  IPv6 cleanup.
- Worker migration requires a versioned containerd runtime in the Node status
  before switching the worker.
- Worker migration reports containerd and kubelet startup failures during
  rollback and starts kubelet only after containerd starts successfully.
- Worker migration retries a failed `krab.io/agent` label removal after
  kubelet is Ready and reports incomplete rollback if removal still fails.
- Worker migration stops if listing `/etc/cni/net.d` fails during preflight,
  including when `--force` is set.
- Automatic worker migration rollback waits for a successful Node status read
  reporting containerd and Ready before reporting that kubelet is restored.
- Worker migration checks the pod's controlling owner when verifying the
  drain, so another owner listed before its DaemonSet no longer blocks the move.

## [0.2.10] - 2026-12-08

### Added

- The agent can project ClusterTrustBundles into a Pod volume by name or by
  signer and label selector.
  It refreshes the PEM bundle from the control plane and creates an empty
  file when an optional bundle is absent.
- Native Linux agents can issue and refresh ECDSAP256 PodCertificate bundles
  through the Kubernetes v1 PodCertificateRequest API. A private read-only
  tmpfs volume can also project ClusterTrustBundles beside the credential.
- Linux native workers can mount cached OCI image layers as read-only,
  non-executable Pod image volumes.

- `--service-proxy` now DNATs NodePorts on the node's own addresses
  (`fib daddr type local`), both address families, TCP and UDP: `Cluster`
  (the default policy) balances across every ready endpoint and
  masquerades the connection so remote endpoints answer through this
  node, while `Local` DNATs only the endpoints running on this node and
  keeps the client address. A NodePort with no endpoint to serve is refused
  or dropped like kube-proxy's does, never left to the host stack; headless
  Services publishing a nodePort are covered too. This is
  the `[Conformance]` "functioning NodePort service" path on clusters
  where kube-proxy runs on no krab worker.
- The agent now honours `spec.hostnameOverride`: it takes precedence over
  `spec.hostname` and the Pod name, is validated as a lowercase RFC 1123
  subdomain (invalid values fail the Pod with a clear message, like the
  kubelet check), is capped at 63 characters without a trailing `-` or `.`
  the way kubelet truncates hostnames, and it clears the `spec.subdomain`
  hostname domain, so the container's hostname and its managed `/etc/hosts`
  line both carry exactly the override value. This matches the kubelet
  behaviour the `[NodeConformance]` "Override hostname of Pod" tests exercise.
- Cluster DNS now serves a per-endpoint address record for headless Services:
  each ready endpoint answers `A`/`AAAA` at `<hostname>.<service>.<namespace>.svc.<domain>`
  (or at its dotted-dashed address when the endpoint has no `hostname`), the
  same naming CoreDNS uses. This makes `dig A <hostname>.<subdomain>.<namespace>.svc.cluster.local`
  succeed for a Pod that selects into its subdomain's headless Service, the
  `[Conformance]` "DNS for pods for Subdomain" test, and lets the `SRV`
  targets of headless Services resolve to addresses.
- A Pod that sets both `spec.hostname` and `spec.subdomain` now gets its
  fully qualified name in the managed `/etc/hosts`: the Pod's address line
  reads `<pod IP>\t<hostname>.<subdomain>.<namespace>.svc.cluster.local\t<hostname>`,
  exactly like the file kubelet writes, so `getent hosts` on the FQDN
  succeeds inside the Pod. The `[Conformance]` "DNS for pods for Hostname"
  test exercises this entry.
- The agent now honours every `dnsPolicy` and merges `dnsConfig` with it the
  way kubelet does: for every policy the Pod's `dnsConfig` nameservers,
  searches and options are appended to the base the policy provides
  (cluster DNS and cluster search domains for `ClusterFirst` and
  `ClusterFirstWithHostNet`, the node's resolver — search and options lines
  included — for `Default`), duplicates are dropped, option values override
  by name (so `ndots` is replaced, not doubled), and the merged lists keep
  the kubelet limits (3 nameservers, 32 search domains, 2048 search
  characters). `None` still builds the resolver purely from `dnsConfig`,
  and an empty one yields an empty `resolv.conf`. Nameserver addresses are
  validated, malformed configs are rejected with a clear message, and an
  unknown policy fails the Pod instead of silently falling back. This closes
  the gap the `[Conformance]` "should support configurable pod DNS
  nameservers" test exercises.
- krab-dns answers `CNAME` queries for ExternalName Services: a query for
  `<service>.<namespace>.svc.<domain>` over UDP and TCP returns the
  `spec.externalName` target. An `A`/`AAAA` query for that name carries the
  CNAME first and then the target's addresses, flattened in one answer the
  way CoreDNS resolves the alias chain inside the server: the target is
  followed through in-zone records and CNAME chains first, then looked up
  once through the upstream resolver. Removing the Service or switching it
  to ClusterIP removes the CNAME and the name resolves as before. This
  closes the gaps the `[Conformance]` "DNS for ExternalName services" test
  and the `[Serial][Slow]` "Forward external name lookup" test exercise.
- krab-dns answers `PTR` queries for Service ClusterIPs: a reverse lookup of
  a ClusterIP (IPv4 `in-addr.arpa`, IPv6 `ip6.arpa`) over UDP and TCP returns
  the Service FQDN, matching the `kubernetes cluster.local in-addr.arpa
  ip6.arpa` zone that kubeadm's CoreDNS runs for the `[Conformance]` "DNS for
  services" tests. Reverse names krab has no record for keep falling through
  to the upstream resolver.
- krab-dns answers `SRV` queries for Services with named ports (RFC 2782):
  `_http._tcp.<service>.<namespace>.svc.<domain>` over both UDP and TCP.
  A ClusterIP Service answers with the Service FQDN as target and its
  service port; a headless Service answers with one record per ready
  endpoint (target `<endpoint-hostname>.<service-fqdn>`, or the dashed Pod
  IP when the endpoint carries no hostname) and the endpoint port, with
  weights normalized like CoreDNS. A query for the bare Service name lists
  every named port. This closes a gap the `[Conformance]` "DNS for
  services" tests exercise.

- `--allow-host-path` accepts an exact file path in addition to a directory
  prefix, and only an exact-path entry opens a volume under a system
  directory: `--allow-host-path /etc/hosts` lets a Pod hostPath-mount the
  node's `/etc/hosts` (what the `KubeletManagedEtcHosts` conformance test
  requires), while a prefix like `--allow-host-path /etc` still admits
  nothing under `/etc`. krab still serves the kubelet-managed hosts file to
  every container that does not mount `/etc/hosts` itself, and the node's
  own file to `hostNetwork` pods, as before. An entry may name `/` itself to
  allow mounting exactly `/` (node log collectors such as the Sonobuoy
  systemd-logs plugin); a `/` entry never opens other paths as a prefix.

- `krab agent --static-pods DIR` (opt-in, ADR 0016): every `v1/Pod` manifest
  file in the directory runs on this node without the API server being
  involved, like kubelet static Pods. Edits to a manifest recreate the Pod
  through the regular spec-hash path, removing the file stops it, restarts
  adopt the containers (the uid is derived from node, namespace/name and
  path), and a malformed manifest is reported without blocking the others.
  The Pod object is annotated `krab.io/source=static`; the agent's local
  reconcile, probes, gates and memory eviction budgets apply as usual.
  Each static Pod is mirrored in the API like kubelet does: a Pod with the
  same namespace and name, `kubernetes.io/config.source=file`,
  `kubernetes.io/config.mirror` set to the static uid and the node as owner,
  so `kubectl get pods` sees it and its live status, and `kubectl logs`,
  `exec`, `attach` and `port-forward` reach the containers of the manifest
  Pod; on a served API the built-in server resolves those containers through
  `kubernetes.io/config.mirror`. Deleting the mirror
  does not stop the Pod — like kubelet the agent finalizes the API deletion
  (so `kubectl delete pod` of a mirror completes instead of hanging on a
  terminating object) and recreates the mirror within 15 s — while deleting
  the manifest file stops the Pod and removes the mirror. A
  manifest edit republishes the mirror under the new content hash
  (`kubernetes.io/config.hash`). Mirrors of removed manifests, and API
  Pods wearing a manifest's name, are reclaimed. The scan runs every 2 s,
  so RSS is untouched when the flag is unset. The manifest lifecycle —
  mirror, logs and exec through it, an edit, a mirror delete, a manifest
  delete and a hostNetwork Pod — is a CI bench against a k3s control plane
  (`bench/static-pods.sh`), and the worker-memory bench has a `static_pods`
  pair step for the RSS comparison on one runner.

- Opt-in dual-stack for the native worker (ADR 0011): `krab agent
  --native-pod6-cidr CIDR|auto` (`auto` adopts the IPv6 pod CIDR assigned to
  the Node) gives each pod one address per family in `status.podIPs` with
  IPv4 primary, routes IPv6 egress through the pod bridge gateway with the
  same reserved-range containment IPv4 gets, and NetworkPolicy matches IPv6
  peers. With `--service-proxy` the proxy DNATs the IPv6 ClusterIP of
  dual-stack Services, and with `--cluster-dns` pods get a second
  `nameserver` in resolv.conf (IPv4 first) and resolve both `A` and `AAAA`.
  `krab serve --native-svc6-cidr CIDR` allocates the second ClusterIP of
  dual-stack Services from that range. The mode is IPv4-primary: IPv6-only
  nodes and IPv6 hostPort are not supported, and IPv6 between pods on
  different workers is not routed yet. A disabled flag costs nothing: no
  IPv6 allocation map or rules. RSS pairs with the flag on ran on one runner
  (worker-memory `pod6` and `dual_rss` steps) and the live dual-stack
  Services/DNS scenario runs on a kubeadm VM bench (`DUAL_STACK`/`DUAL_SVC`
  in `bench/vm-worker.sh`).

- The built-in API server serves the `pods/ephemeralcontainers` subresource
  (GET, PUT and strategic-merge PATCH — the verbs `kubectl debug` uses — with
  add-only validation and the Pod object as the response, like upstream
  kube-apiserver; listed in API discovery for pods), the API half of
  `kubectl debug` on native clusters. The worker starts added ephemeral
  containers once, publishes `ephemeralContainerStatuses`, and `kubectl exec`
  and `kubectl logs` reach them by name; requests for privileged containers
  or process-namespace sharing (`--target`) are rejected with a clear message,
  and added capabilities follow the node's `--allow-capability` policy like
  regular containers.

- `kubectl port-forward` to Pods works end-to-end through the API server:
  the kubelet `portforward` subresource now accepts the WebSocket upgrade
  that current kubectl negotiates, offered as the `v4.channel.k8s.io` or
  `v4.base64.channel.k8s.io` subprotocol (SPDY/3.1 keeps working under its
  own `portforward.k8s.io` protocol), takes the forwarded port from the
  `port` parameter the API server sends per stream (kubectl's own `ports=`
  still parses), no longer requires the target to be a declared
  `containerPort` — the kubelet does not either — and dials the port from
  inside the Pod's network namespace, loopback first and then the Pod IP,
  like the kubelet's tunnel. The `[Conformance]` "Kubectl Port forwarding"
  suite passes 10/10 on native workers, and a nightly CI job keeps running
  it.

- Native workers pull images from private registries: `imagePullSecrets`
  `.dockerconfigjson` credentials drive Basic authentication and a Bearer
  issuer on the registry's own HTTPS host and port (Docker Hub also supports
  its separate `auth.docker.io` issuer). Credentials stay bound to their
  origin: the `Authorization` header goes to the registry's host and port
  only, and a 401 challenge or redirect reaching another origin never
  carries them.

- The worker serves node, Pod and container CPU and memory metrics for
  Prometheus on the kubelet endpoint's `/metrics`, in text format without
  sample timestamps and collected on each scrape, and the same values with
  timestamps on `/metrics/resource` for `metrics-server`. Both require a
  service account token with `get` on the `nodes/metrics` subresource, like
  the kubelet.

- Experimental filesystem volumes through a CSI driver: build on Linux with
  `--features csi` and pass `--csi-driver` and `--csi-socket` to a native
  worker. The agent implements the CSI Node service for one explicitly
  configured driver whose `CSIDriver` sets `attachRequired: false`: bound
  filesystem claims with `ReadWriteOnce` (read-only publication supported),
  verified mount identity before any reuse, and recovery state persisted
  under the volume root so driver and agent restarts keep live Pods
  mounted. Attachment, credentials, volume attributes and mount options are
  outside this scope.

- Experimental graceful node shutdown: build on Linux with
  `--features logind` and run the worker with `--shutdown-grace SECONDS`.
  The agent holds a logind shutdown delay inhibitor while it runs; on
  `PrepareForShutdown` it closes Pod admission, reports `Ready=False` with
  reason `NodeShutdownInProgress`, and stops running Pods within the shared
  budget — preStop hooks inside their termination grace, regular Pods first
  with two thirds of the budget, critical Pods after them with the rest.
  A Pod assigned during the shutdown never starts; a cancelled shutdown
  reacquires the inhibitor and reopens admission.

### Changed

- A Pod with `shareProcessNamespace: true` is now rejected at admission with
  `UnexpectedAdmissionError` and a `shareProcessNamespace is not supported on
  this node` message plus a Warning event. Before, the field was silently
  ignored and the Pod started with containers in separate PID namespaces,
  misleading workloads that expect to see and signal each other's processes.
- Service-name container aliases are now opt-in via `--service-aliases`
  (`krab agent` and `krab serve`, off by default). The kubelet used to derive
  `<svc>` and `<svc>.<ns>.svc.<domain>` aliases from Endpoints for any Pod
  listed in a Service's `addresses` and apply them as Docker network aliases
  and managed `/etc/hosts` entries; those names then resolved straight to
  endpoint Pod IPs, shadowing cluster DNS answers, bypassing ClusterIP
  balancing and the `port → targetPort` mapping. On the agent the mechanism
  never engaged anyway: the agent did not watch `Endpoints`. With the flag
  set, `krab agent` mirrors core/v1 `Endpoints` into its store and the alias
  path works on both backends, as documented for Docker-backend Service
  discovery; leave it off wherever cluster DNS (CoreDNS, `--cluster-dns`)
  serves the Services. `krab serve` single-host clusters without cluster DNS
  need the flag to keep the Docker built-in DNS discovery.
- The agent compatibility matrix covers Kubernetes 1.35, 1.36 and 1.37: the
  nightly k3s suite (two native agents, pod and Service traffic) runs on
  `v1.35.11`/`v1.36.7`/`v1.37.3` and the kubeadm behaviour checks on
  `v1.35.8`/`v1.36.4`/`v1.37.0`, all passing without product changes; the
  node-authorizer, security-case and 20-Pod RSS gates now run on 1.37 next
  to 1.34. The certified-conformance stand defaults to `v1.37.0`, the
  version window CNCF currently accepts submissions for.

### Fixed

- Container names are validated as lowercase RFC 1123 labels on every
  admission path (API validation, static pods, ephemeral containers), matching
  upstream validation. The kubelet only derives a container's termination-log
  file from a validated name, so a pod spec can no longer point that file
  outside the pod's volume directory.
- The SPDY exec resize channel stops buffering instead of growing with the
  stream when the input is not resize JSON beyond a 4 KiB window.
- Transient `accept()` failures no longer stop the API server listeners or the
  agent's kubelet API endpoint; the listeners retry with a bounded backoff.
  A single accept error previously took the whole process or node agent down.
- The agent's bearer-token authentication cache is keyed by the token's
  SHA-256 digest and holds only successfully authenticated identities, so
  unauthenticated traffic can no longer evict real clients' entries, and raw
  tokens are not retained in memory.
- The kubelet API client CA is re-read about every 60 seconds: after a CA
  rotation the new CA is trusted without an agent restart, and certificates
  signed by a revoked CA stop being accepted.
- Queued Pod deletions and mirror-conflict retakes now back off per entry:
  0.3 s, 0.6 s, 1.2 s ... up to 30 s with a per-entry jitter. A Lagged
  retention or resync that enqueues hundreds of orphan mirrors against a
  degraded API no longer retries every 300 ms (~hundreds of requests/s); the
  "does not mirror this manifest, reclaiming" log line is deduplicated per
  Pod like the other mirror-sync messages.

- The Node republishes its address after the container start when the machine's
  IP changes (DHCP renew, uplink flap). The status loop re-probes the address
  every 10 s, adopts a different one only after two matching samples, and
  updates the published addresses, the WireGuard endpoint annotation (an
  explicit `--endpoint` stays put), the local node mirror and therefore
  `status.hostIP` for Pods. Before, the boot IP was carried forever and mesh
  peers kept sending to the stale endpoint.
- A static Pod recreated under a manifest name whose old mirror Pod was still
  terminating is retaken on the next 300 ms retry. Before, the conflicting
  create left the Pod without a mirror and without status in the API until the
  15 s periodic mirror sync.
- The Node starts with `Ready=Unknown` and turns `Ready=True` only after the
  first container-runtime check. Before, registration advertised the node as
  Ready while the agent was still waiting for its pod CIDR and opening the
  network, so the scheduler could bind work to a node whose runtime could not
  answer yet.
- Reclaiming a static mirror Pod whose manifest is gone no longer blocks the
  Pod watch: the grace recheck runs in the background. Before, every orphaned
  mirror (and every mirror event after a resync) paused the watch for five
  seconds, delaying the kubelet endpoint and the admission of ordinary Pods.
- The Node `Ready` condition is now debounced: the agent only publishes
  `KubeletNotReady` after three consecutive container-runtime probe failures
  (about 30 seconds) and returns to `Ready` on the first successful probe.
  Before, a single slow or timed-out runtime call flipped a healthy node to
  NotReady, and the control plane could evict Pods from it after the
  not-ready toleration expired.

- Decreasing a running container's memory limit below its current usage now
  reports the `PodResizeInProgress` condition with reason `Error` and a
  `memory limit (N) below current usage (M)` message, the way kubelet does,
  and the condition is removed once a viable resize lands. Before, the agent
  already refused to write such a limit to the cgroup but retried silently,
  so the control plane never saw the resize fail.
- Changing resources of a running native sidecar (restartable init container)
  now updates its cgroups in place like a regular container. Before, any such
  change killed and recreated the sidecar even when its resize policy said
  no restart was required.
- Containers now start with the kubelet's OOM score adjustment: -997 for
  Guaranteed and node-critical Pods, 1000 for BestEffort, and a value
  proportional to the effective memory request for Burstable Pods. Before,
  native containers inherited score 0 and Docker containers the daemon
  default, so the host OOM killer could pick a workload over the kubelet's
  intended victim order.
- When the Node object was deleted while the agent ran, re-registration now
  publishes the agent's current state (readiness, pressure conditions and
  their transition times) instead of a fresh Ready report, so the recreated
  Node never contradicts what the agent keeps patching afterwards.
- A container killed by a failing liveness or startup probe is now stopped
  with the probe's own `terminationGracePeriodSeconds` override when it is
  set, and with the Pod's period otherwise, exactly like the kubelet. Before,
  the probe-level override was ignored, so a probe kill on a Pod with a long
  `terminationGracePeriodSeconds` kept the container (and the Pod's whole
  reconcile loop) blocked for the full Pod period before the restart — the
  behaviour the `[NodeConformance]` "override timeoutGracePeriodSeconds"
  tests check.
- Restartable init containers (native sidecars) now run their startup and
  liveness probes like every other container: a failed probe stops the
  container with the probe's own `terminationGracePeriodSeconds` override
  and restarts it, `started` is published only once the startup probe has
  passed, and app containers wait for that before they start. Before, only
  the readiness probe ran for a sidecar, so a sidecar with a failing
  startup or liveness probe was never restarted — the behaviour the
  `[NodeConformance]` "Probing restartable init container" tests check.

- A running container that needs no probe result is reported ready in the
  same status that first reports it running, restartable init containers
  included. Before, the tick that restarted a container showed a probe-less
  container as not ready until the next reconcile and held the Pod's
  `Ready`/`ContainersReady` down for that tick, delaying the Pod's return
  to Service endpoints after a crash.

- Honor `sessionAffinity: ClientIP` on ClusterIP traffic the way kube-proxy's
  nft backend does: instead of a random endpoint for every new connection, the
  client address is recorded in a kernel set per service port and endpoint
  (`sessionAffinityConfig.clientIP.timeoutSeconds`, the apiserver default
  10800 s) and later connections go to the same endpoint. The records survive
  rule reconciles and agent restarts, and reset when the endpoint is removed,
  the timeout changes, or affinity is switched off, as kube-proxy resets its
  affinity tables then. NodePort traffic is still load-balanced per
  connection.

- Clear the NodePort masquerade mark from every marked packet as it leaves
  the agent's ruleset, the way kube-proxy's masquerade chain does (clearing
  multicast-destined packets that are marked but not masqueraded too), so the
  mark cannot collide with fwmark users on the host.

- Mount a native container's root filesystem under the image-GC lock, so
  disk pressure can no longer delete image layers between the GC snapshot
  and the overlay mount of a container being created. Layers of a finished
  mount are already protected through the mount table, like image volumes.

- Order memory-eviction victims by `spec.priority`, then QoS class, then
  newest first. This static order approximates the kubelet's ranking, which
  additionally weighs each workload's usage against its memory request
  before priority.

- Format WireGuard endpoints for nodes with an IPv6 address in bracket form
  so the peer is configured instead of silently dropped, prefer the node's
  IPv4 address when it has both, and log a peer dropped for an unusable
  endpoint or pod CIDR once until the node annotation is fixed. A node
  InternalIP that cannot cross the forward chain is now reported once too.

- Reject (no ready endpoint at all) or drop (`externalTrafficPolicy: Local`
  with endpoints only on other nodes) NodePort traffic that has no endpoint to
  DNAT to, as kube-proxy's `@no-endpoint-nodeports` map does. Before this the
  packet fell through to the host stack and a process listening on that port
  answered instead of the service.

- Delete UDP flows a NodePort still sticks to although that endpoint no longer
  serves the service, as upstream's `CleanStaleEntries` does: matched by port
  alone against the service's ready endpoints, traffic policies ignored so a
  policy change does not kill live flows. Flows of a service without a ready
  endpoint keep aging out on their own.

- Honour `spec.publishNotReadyAddresses` for NodePorts too: not-ready
  endpoints become DNAT targets and count as serving for the UDP conntrack
  reconcile, as in the ClusterIP path.

- Re-apply the service proxy's nftables rules every 30 seconds, so a table
  flushed by an external actor (a `firewalld` reload, a manual `nft flush`) is
  rebuilt without waiting for the next Service or EndpointSlice event.

- Fail a Pod with `UnexpectedAdmissionError` when a hostPort is already taken
  instead of retrying the container forever, so owning controllers recreate it.

- Derive container CPU shares from the request, then the limit, and use
  minimum shares when both are absent.
- Report startup CPU and memory allocations for native containers after
  verifying their configured limits and CPU weight in cgroup v2.
- Resize CPU and memory requests and add or change CPU and memory limits in
  place for regular native containers when their resize policy allows it.
  Adding or lowering a memory limit is deferred while live usage is at or
  above the new limit. The agent checks the live cgroup values before
  publishing the allocation.
- Realign the whole committed startup contract (CPU weight and quota, memory
  limit) to the checkpoint after an agent restart, including a kill between
  writing the cgroup and persisting the checkpoint, and repair files an
  outside writer tampered with. A rolled-back request then converges to the
  committed spec, and allocations stay hidden while the readback still
  disagrees.

- Publish a terminal Pod phase after tearing down an evicted workload so
  controllers can process the disruption and continue cleanup.

- Expand `subPathExpr` from container environment variables and mount the
  selected directory within the same native EmptyDir volume. Missing variables
  and paths that could escape the volume block container creation.

- `kubectl logs --limit-bytes` now caps the streamed response in bytes and
  ends a followed log stream when it reaches the limit.

- With `--wireguard`, the agent now relaxes the kernel's reverse-path filter
  (`rp_filter` on the tunnel interface and on `all`) for the lifetime of the
  tunnel and restores it on exit (ADR 0017): a connection opened from a
  cluster node arrives decrypted on the tunnel with a source that routes out
  the default interface, and strict filtering dropped it before any firewall
  rule could see it, so the `[Conformance]` "node-pod communication" flows
  timed out without a trace. WireGuard's per-peer allowed-ips whitelist
  already authenticates every inner source by key.
- The answer a Pod sends to a connection opened by another cluster node is
  no longer masqueraded: the cluster node addresses join the masquerade
  exclusion, so the reply carries the Pod's own address and the initiating
  node's socket accepts it instead of seeing a foreign source and letting the
  flow die half-open. With `--wireguard` this completes the node-to-Pod path
  across the mesh. The Pod's reply to a node address is likewise no longer
  dropped by the forward chain's blocked private ranges: traffic addressed to
  cluster node addresses is accepted ahead of those drops, so node-originated
  flows get their answer back.
- Every Pod status update now mirrors `metadata.generation` into
  `status.observedGeneration`, the way the kubelet reports progress: the
  `[Conformance]` Pod generation checks see the agent converge on each spec
  change instead of reading zero.
- With `--wireguard`, deleting a `Node` object now releases its pinned peer
  key on every event path: a node recreated under the same name can announce
  a fresh key again instead of being ignored forever until someone edits
  `wg-pins.json` by hand.
- With `--wireguard`, connections opened from a cluster node now reach Pods on
  another worker across the mesh too: the agent pins each peer's own node
  address into its allowed-ips, so node-originated packets pass the
  WireGuard source check instead of being dropped silently before the
  forward chain ever sees them.
- Pods now accept connections opened from other cluster nodes, the way every
  kubelet node allows: the agent watches the cluster's `Node` objects and
  publishes their internal IPv4 addresses into its forward chain, so
  node-to-Pod traffic (the `[Conformance]` "node-pod communication" checks
  and kubelet-style probes across nodes) reaches the Pod instead of hitting
  the default-deny forward rule. Addresses are re-published as nodes join and
  leave; the opt-in `--native-trust-cidr` sources keep working unchanged.
- A Service with `publishNotReadyAddresses` now counts its not-ready endpoints
  in DNAT rules and in headless DNS records, as kube-proxy and CoreDNS do, so
  the members of a database or etcd cluster can resolve and reach each other
  while starting. Services without the flag keep routing to ready endpoints
  only.
- A ClusterIP whose Service has no ready endpoints now refuses connections
  immediately (`Connection refused`, as kube-proxy's REJECT does) instead of
  silently blackholing them: the request SYN previously found no DNAT rule,
  was routed via the node's default gateway and left masqueraded, so the
  client timed out after the full connect timeout. Any packet that still
  carries a Service IP after the DNAT phase — a port with no endpoints, an
  undeclared port, or another protocol — is now rejected at the input,
  forward and output hooks, for both address families.
- After an agent restart, a probe's `initialDelaySeconds` for an adopted
  running container is measured from the container's own start again, the way
  the kubelet does it: a Pod that was Ready before the restart re-probes
  immediately instead of waiting out the delay from the restart, and a
  liveness failure is noticed in the same window.
- A Pod whose `initContainers` were removed from its spec in place — which
  static Pod file edits and `krab serve` allow, while a real API server
  rejects it — no longer keeps the removed init containers in
  `.status.initContainerStatuses` (and the same for
  `.status.ephemeralContainerStatuses`): the agent clears a field once the
  Pod has no such containers, the way the kubelet's whole-status update
  replaces it.
- A projected volume whose `items[]` reference a key the `ConfigMap` or
  `Secret` does not have now fails the mount with the kubelet's own reason —
  `volume <name>: configmap references non-existent config key: <key>`
  (the same wording for a missing `Secret` key and for an unknown
  `downwardAPI` `fieldPath`, which previously produced an empty file) —
  instead of silently omitting the file and reporting the Pod as running.
  Keys found only in a `ConfigMap`'s `binaryData` project correctly now, and
  a subscripted `metadata.labels['key']` / `metadata.annotations['key']`
  path carries the label value, empty when the label is absent, as the
  kubelet writes it. `optional` sources keep skipping missing keys silently.
- A projected volume whose `ConfigMap` or `Secret` source does not exist on
  the API server now says which source is missing: the `FailedMount` reads
  `volume <name>: configmaps "<name>" not found`, the error the kubelet
  reports for the same spec. A source the agent cannot fetch just now — the
  API server is unreachable or answers an error — keeps the generic
  "projected source is not available yet" until it resolves, instead of
  falsely naming it missing.
- Mounted bound ServiceAccount tokens are refreshed on the lifetime the
  API server actually granted, not the requested one: on clusters capped by
  `--service-account-max-token-expiration` the agent kept serving the expired
  token until 80% of the requested duration had passed, so workloads got
  `401 Unauthorized` until the next reschedule. The schedule now anchors on
  the API server's `status.expirationTimestamp` and refreshes in its final
  fifth, as the kubelet's token manager does.
- The kubelet API authorizes streaming endpoints (`exec`, `attach`,
  `portForward`, `run`) like the kubelet does: the `SubjectAccessReview`
  verb follows the HTTP method — a WebSocket upgrade arrives as `GET`, so
  `get` on `nodes/proxy` — and the API server still enforces `pods/exec`
  `create` on the proxy path before the request reaches the node. The
  previous hardening required `create` on every streaming request, which
  rejected valid RBAC configurations that work against a real kubelet, and
  accepted the inverse. `/spec` now authorizes as `nodes/proxy` too, where
  the kubelet has no dedicated subresource for it.
- Listing and inspecting containers works again on daemons that answer
  `"Networks": null` (older or forked Docker builds): the network settings
  deserialized that field as a map, so a single detached container — not
  even a krab one — failed the whole `docker ps`/`inspect` parse, the same
  class as the `Aliases` fix in 0.2.9. `null` now reads as "no networks",
  like a missing key.
- `status.containerStatuses[].containerID` now carries the running runtime's
  scheme (`docker://` with Docker, `native://` with the built-in runtime)
  instead of always claiming `docker://`.
- A Pod that started before the sysctl safe list existed (agents before
  0.2.9) and is rejected by the `SysctlForbidden` gate after an upgrade now
  has its containers terminated: the rejection wrote `Failed` without
  teardown, so the container — still running with the forbidden sysctl —
  stayed alive under the terminal Pod forever.
- HTTP probes no longer misjudge a server that sends `1xx` informational
  responses: `100 Continue` and `103 Early Hints` lines (with their headers)
  are skipped and the probe is judged on the final status, as the Go client
  behind the kubelet does. Before, the first status line decided the result,
  so an Early Hints in front of a `200` failed the liveness probe and could
  drive a restart cycle.
- Recreating a Pod under the same name after a force delete no longer cuts
  the old instance's termination short: a name collision with a container
  owned by a different Pod UID used to force-remove that container, so the
  terminating Pod lost its shutdown and the two instances fought over one
  container. The new Pod now waits with a `CreateContainerError` reason and
  the usual backoff until the old UID's container is gone — removed either
  by its own terminating owner or by the node's orphaned-container sweep.
- Crash-loop restart backoff decays now: after 10 minutes without a restart
  event the recorded rank resets, so rare crashes of a long-running container
  no longer accumulate toward the 300 s ceiling (the kubelet expires its
  backoff entries the same way); only crashes closer than 10 minutes apart
  escalate the delay as before.
- `terminationGracePeriodSeconds` is honored in full again. Every normal
  termination path (Pod deletion, spec change, probe-driven restart) capped
  the grace at 30 s, so a preStop hook or a slow-shutting-down container was
  SIGKILLed on the 30th second no matter what the Pod asked for; the
  kubelet-style behavior is kept: graceful deletion uses
  `deletionGracePeriodSeconds` (else the spec period) without a cap, the
  preStop hook gets the time remaining in that period instead of a forced
  30 s timeout (and is skipped once the deadline passed, as on force
  delete), while node-shutdown termination stays bounded by the shutdown
  phases as before.
- An in-zone `A`/`AAAA` query whose name hits a CNAME no longer blocks the
  whole node's DNS behind the upstream lookup: the ExternalName flattening
  that reaches outside the zone now runs like every other forward — bounded
  by the same concurrency limit (SERVFAIL on exhaustion) and off the UDP
  receive loop — so one unreachable upstream at the end of a CNAME chain
  costs that Pod's resolver a slow answer instead of stalling every other
  lookup on the node for the upstream timeout.
- A crashed native sidecar (a restartable init container) now rolls the Pod
  out of `Ready`: like the kubelet, the `Ready`/`ContainersReady` conditions
  count sidecars that are not running-and-ready among the unready containers
  (`containers with unready status: [<sidecar>]`), so a dead sidecar's Pod is
  removed from Service endpoints instead of keeping traffic, and `Ready`
  returns when the restarted sidecar passes. A sidecar's `readinessProbe` now
  actually runs: a running sidecar whose readiness probe fails reports
  `initContainerStatuses[].ready=false` and holds the Pod not ready without
  restarting it, and `Ready` waits for the probe to pass.
- `krab logs`, `exec` and container listing work again on the Docker
  backend: the endpoint-aliases field introduced this cycle deserialized
  `Networks.*.Aliases` as a list, while Docker reports `null` (the default
  bridge, detached endpoints), which failed the whole `docker inspect`/
  `containers/json` parse with a BadRequest and hid logs behind a retry
  loop. `null` now reads as "no aliases", like a missing key.
- krab-dns no longer spins on a permanently failing UDP socket: after a few
  consecutive `recv_from` errors it sleeps with a bounded exponential backoff
  (reset by the next successful read) instead of burning a CPU on the agent's
  single-threaded runtime forever.
- The node resolver lookup accepts what glibc accepts: a tab (or any
  whitespace) between `nameserver` and the address, and IPv6 addresses, so an
  IPv6-only node forwards out-of-cluster names to its own resolver instead of
  falling back to `1.1.1.1:53` and blackholing them without a v4 route.
  Scoped addresses (`fe80::1%eth0`) stay skipped.
- An agent restart no longer interrupts Pod networking on the Docker
  backend. Service aliases were not restored during adoption, so the first
  sync after every restart force-disconnected and reconnected every Pod's
  network endpoint, dropping established connections and possibly changing
  the Pod IP. The agent now reads the live endpoint's aliases from the
  runtime and leaves the connection untouched when they already match what
  the Pod needs, the way the kubelet preserves Pod networking across
  restarts; a real change (a Service added or removed while the agent was
  down) still reconnects the Pod.
- On a cluster that runs its own cluster DNS (kubeadm keeps CoreDNS), pods
  scheduled on krab now actually use it: with `--cluster-dns`, out-of-zone
  queries are forwarded to the `kube-system/kube-dns` Service's ready
  endpoints while it has them, and to the node's own resolver otherwise.
  Before, krab-dns always forwarded to the node resolver, so a changed
  CoreDNS configuration (forwards, stub domains) had no effect on krab pods
  and the `DNS configMap nameserver` tests failed while every other node in
  the cluster saw the change.
- Non-root containers can bind ports below 1024 inside the Pod network
  namespace: the agent applies the containerd CRI defaults
  `net.ipv4.ip_unprivileged_port_start=0` and
  `net.ipv4.ping_group_range=0 2147483647` to every pod netns (except
  `hostNetwork`), the same way containerd 2.x, Docker, kind and k3s do. The
  krab-native runtime used to leave the kernel default of 1024, so a non-root
  CoreDNS (the kubeadm manifest runs it without root) crashed with
  `bind: permission denied` on :53 and the whole cluster lost DNS. A pod that
  sets either sysctl explicitly overrides the default.
- A UDP Service kept delivering packets to a removed Pod until conntrack
  timed the flow out (hours), and a reused Pod address turned those flows into
  cross-talk to the wrong Pod: the service proxy now deletes exactly the UDP
  flows NATed from a Service ClusterIP:port to an endpoint it no longer
  serves (the same k-tuple filter kube-proxy applies), and reconciles the UDP
  flows of the ClusterIPs it serves against the current endpoints after a
  restart. TCP flows stay untouched. This is best effort by the `conntrack`
  tool: without it the agent logs one notice and the flows age out as before.
- A Pod admitted before the node had synced Services no longer starts with a
  half-empty environment: the Pod worker waits up to a minute for the
  cluster's `kubernetes` Service to appear, so injected variables like
  `KUBERNETES_SERVICE_HOST` are never missing (a CoreDNS Pod started during
  cluster bootstrap crash-looped without it and the whole bring-up timed
  out). After the wait the Pod starts anyway, as before.
- Image references of the form `repository:tag@sha256:digest` use the digest
  when the worker pulls the image.
- Pod `dnsConfig.searches` honors Kubernetes' limit of 32 domains and counts
  separating spaces toward the 2048-character limit.
- `krab agent --cluster-domain` now applies the configured DNS suffix to Pod
  search domains, managed hostnames, and Service names used in aliases and
  environment variables.
- The DNS TCP listener is bounded: it accepted an unlimited number of
  concurrent keepalive connections and never timed an idle one out, so Pods
  on the node could pile up thousands of parked sockets and tasks. The
  listener now caps concurrent connections at 256 (excess connections are
  closed immediately) and closes a connection whose read or write stays
  idle for 30 seconds; active keepalive clients are unaffected.
- A headless Service whose addresses did not fit in the 512-byte UDP answer
  returned a truncated list as if it were complete: `ANCOUNT` counted only
  the included records and the TC bit stayed clear, so resolvers never
  retried and a Pod could see a deterministic subset of the endpoints forever
  (and krab-dns had no TCP path to retry over at all). A truncated UDP answer
  now sets TC, and krab-dns accepts the retry on the same port over TCP
  (length-prefixed, keepalive, full answer).
- Cluster DNS stayed responsive while the upstream resolver stalled: krab-dns
  used to forward out-of-zone queries inline, so every in-zone lookup (every
  service name a Pod resolves) waited out the 3 s upstream timeout whenever
  the upstream address was slow or a black hole. Out-of-zone queries are now
  forwarded concurrently — up to 64 in flight, with immediate `SERVFAIL`
  beyond that — and in-zone answers never wait for the upstream.
- An edit that added, removed or renamed a container in a live Pod was
  silently ignored: the worker fixed its container slots once at Pod creation,
  so an added container never started and a removed or renamed one lived
  forever while the mirrored object already showed the new list. A change of
  the container or initContainer list now restarts the Pod like kubelet does
  (containers are stopped and removed, slots rebuilt from the new spec, the
  Pod IP and volumes are kept), and an agent restart drops managed containers
  whose name has left the spec.
- An edit that changed a container's definition beyond the image (`command`,
  `args`, ports, probes, resources, …) never reached the running container:
  only an image change recreated it, so a static Pod manifest edit kept the
  old process until an agent restart. A container is now recreated whenever
  its definition differs from the Pod object, as kubelet's SyncPod does.
- A pod connecting to the IPv6 ClusterIP of a Service whose endpoint runs on
  the same worker: the endpoint replied pod-to-pod with its own address, so
  the connection never completed; v6 DNAT replies now hairpin through the node
  like the IPv4 path already did.
- An image update replaces an unfinished init container and resets its
  restart back-off.

## [0.2.9] - 2026-12-03

### Added

- `--allow-probe-host`: probes and lifecycle hooks may set `host`, limited to
  running pods on the same worker inside `--cluster-cidr`. With NetworkPolicy
  enabled, overrides require a current policy snapshot and are refused across
  isolated pod directions.
- NodeConformance workflow (`.github/workflows/conformance.yml`).

### Changed

- A `host` in a probe or hook that the node does not allow now fails the probe
  with a message. It used to be ignored and the pod's own address was probed.
- A pod with a sysctl outside the safe list now fails with reason
  `SysctlForbidden`, as with kubelet.

### Fixed

- HTTPS probes and hooks only opened a TCP connection and never sent the
  request. They now do a TLS request and check the status (the certificate is
  not verified, as with kubelet).
- A pod container's updated image replaces the old container and resets the
  restart back-off.
- The NodeConformance workflow fails when Ginkgo fails or no specs run and
  retains the JUnit report for inspection.
- NetworkPolicy admission runs before container restarts and checks that the
  pod UID owns the local IP recorded in policy.
- HTTP probes validate request paths and headers and send a single Host
  header with agent-managed framing.

## [0.2.8] - 2026-12-03

### Added

- NetworkPolicy: named ports in egress rules.

### Fixed

- NetworkPolicy: a new pod could send and receive unfiltered traffic until the
  API reported its IP. The kubelet now starts it only after its rules are in
  place, and retries if they cannot be applied.
- NetworkPolicy: IPv6 between pods on the bridge is now always passed to
  nftables, which drops it, instead of depending on the host sysctl.

## [0.2.7] - 2026-12-02

### Added

- NetworkPolicy for the native runtime (`--network-policy`): ingress and
  egress, pod, namespace and `ipBlock` peers, ports and port ranges. Needs the
  `br_netfilter` module and `deploy/cluster/krab-agent-netpol-rbac.yaml`.

## [0.2.6] - 2026-12-02

### Fixed

- `securityContext.capabilities.drop` (including `ALL`) was silently ignored,
  so such containers kept the default capability set. Additions outside the
  default set are now rejected unless allowed with `--allow-capability`.

### Added

- Privileged containers, opt-in with `--allow-privileged`; without it they are
  rejected instead of silently running unprivileged.
- `hostNetwork` pods, opt-in per node with `--allow-host-network`; without it
  such pods are now rejected with `CreateContainerConfigError` instead of
  silently running in the pod network.

## [0.2.5] - 2026-12-02

### Fixed

- Upgrading the agent by starting a binary from another path no longer treats
  the running shims as dead and restarts every pod.

## [0.2.4] - 2026-12-02

### Added

- Pod readiness gates and legacy `channel.k8s.io` WebSocket exec through kube-apiserver.
- Untargeted ephemeral debug containers (`kubectl debug`): they run once, never
  restart and never affect pod readiness; ConfigMap and Secret environment
  references are hydrated, logs and exec reuse the existing kubelet endpoints,
  and the container is adopted across agent restarts and cleaned up with the
  pod. `targetContainerName`, process-namespace sharing and any privilege
  request are refused with `CreateContainerConfigError`.

### Fixed

- Preserve the final bytes of kubelet logs when kube-apiserver streams them over WebSocket.
- The kubelet worker is now the sole owner of container restarts. Adopted native
  and Docker containers no longer self-restart at the runtime layer (the Docker
  engine policy becomes `no` on adoption), so restart counters and Kubernetes
  back-off stay correct and the Slow back-off cap spec passes.
- Keep native memory-backed `emptyDir` data across container and systemd service
  restarts. The shared tmpfs is mounted `noexec` with mode `1777` (setgid `2770`
  and `gid` with `fsGroup`), like kubelet.

## [0.2.3] - 2026-12-02

### Changed

- Stopping or restarting the agent (SIGTERM, Ctrl+C) no longer stops pods or
  tears the network down, like kubelet; `--teardown-on-exit` restores the old
  behaviour.

### Fixed

- Pod status updates failed with HTTP 422 when a pod's IP changed, because
  `podIPs` was merged instead of replaced.

### Added

- `examples/site`: Postgres, Redis, Rust services and nginx as a full site on
  one small node, and `examples/dash`, a small single-file node dashboard.
- Measurements on a small cloud VM in `bench/RESULTS.md`.

## [0.2.2] - 2026-12-02

### Added

- `fsGroup`, `supplementalGroups`, `runAsGroup` and safe sysctls.
- `terminationMessagePolicy: FallbackToLogsOnError`.
- Live updates for projected and downwardAPI volumes; `hostAliases` in
  `/etc/hosts`; `PodInitializing` reason and accurate `Initialized` message.

### Fixed

- Keys removed from a ConfigMap or Secret, and deleted optional objects,
  now disappear from the mounted volume.
- Watch log reduced from 4 MiB to 64 KiB, removing steady RSS growth.

## [0.2.1] - 2026-12-01

### Fixed

- Native runtime: a container over its memory limit now gets OOM-killed
  (reported as `OOMKilled`) instead of thrashing in swap; swap is limited to
  the memory limit, like kubelet without swap.
- `status.podIP` in env, `terminationMessagePath`, and the `OOMKilled`
  termination reason.

### Added

- Eviction under memory pressure, honest Memory/Disk/PID pressure conditions,
  unused image garbage collection, live ConfigMap and Secret updates, a
  per-IP connection limit on the kubelet API.

## [0.2.0] - 2026-12-01

### Added

- `krab agent`: a lightweight kubelet for a real Kubernetes control plane
  (k3s, kubeadm 1.30 to 1.34), 5 to 8 MiB of RAM. Node registration and Lease,
  pods through youki or Docker, probes, hooks, volumes (ConfigMap, Secret,
  projected, downwardAPI, local-path) with live updates, projected
  ServiceAccount tokens, kubelet API (logs, exec, attach, port-forward,
  metrics, stats), WireGuard pod network, ClusterIP and DNS.
- `krab agent join`: TLS bootstrap with a bootstrap token and CA hash, node
  client certificate and automatic rotation.
- Honest node pressure conditions, eviction under memory pressure, image
  garbage collection, per-IP connection limit on the kubelet API.
- `deploy/install.sh` and a systemd unit, `docs/AGENT.md`.
- `krab-crypt` and `krab-dns` are published as crates.

### Changed

- Unreleased notes about the agent in 0.1.0 are replaced by the list above.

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
  [--youki PATH] [--native-root DIR]`): own Registry v2 image client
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
