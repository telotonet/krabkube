#!/bin/bash
set -euo pipefail
cd "$(dirname "$0")"
KRAB=${KRAB:?path to krab binary}
YOUKI=${YOUKI:?path to youki binary}
SONOBUOY=${SONOBUOY:?path to sonobuoy binary}
SONO_VERSION=${SONO_VERSION:?sonobuoy version, e.g. v0.57.6}
SONO_IMAGE=${SONO_IMAGE:-docker.io/sonobuoy/sonobuoy:$SONO_VERSION}
NODE_IMAGE=${KIND_NODE_IMAGE:-kindest/node:v1.37.0}
BB=${BENCH_IMAGE:-public.ecr.aws/docker/library/busybox@sha256:5b0da975d434fb4475a57a353c505122dffbe8b066b7414a3a4391e20bc41028}
DEBUG_FOCUS=${DEBUG_FOCUS:-}
CONFORMANCE_METADATA_REV=1e05493f3517abe3d214022baf212152962d4708
KEEP=${KEEP:-}
PFX=krab-cert-$$
NET=$PFX-net
CP=$PFX-cp
K1=$PFX-k1
K2=$PFX-k2
NET_BASE=${NET_BASE:-172.32.89}
TMP=$(mktemp -d)
OUT=${CERTIFIED_OUT:-$PWD/certified}
chmod 700 "$TMP"
mkdir -p "$OUT"
kc() { docker exec "$CP" kubectl --kubeconfig=/etc/kubernetes/admin.conf "$@"; }
kci() { docker exec -i "$CP" kubectl --kubeconfig=/etc/kubernetes/admin.conf "$@"; }

cleanup() {
  local status=$?
  if (( status != 0 )); then
    for c in "$K1" "$K2" "$CP"; do
      if docker inspect --type container "$c" >/dev/null 2>&1; then
        echo "$c log" >&2
        docker logs --tail 30 "$c" >&2 || true
      fi
    done
    kc describe node krab1 >&2 || true
    kc describe node krab2 >&2 || true
    for c in "$K1" "$K2"; do
      echo "$c resolv.conf state" >&2
      docker exec "$c" sh -c 'echo "== agent /etc/resolv.conf"; cat /etc/resolv.conf 2>/dev/null; for f in $(find /data/native -path "*coredns*/bundle/resolv.conf" 2>/dev/null | head -4); do echo "== $f"; cat "$f"; done' >&2 || true
    done
    kc --request-timeout=15s -n sonobuoy get pods -o wide >&2 || true
    kc --request-timeout=15s -n sonobuoy get events --sort-by=.lastTimestamp >&2 || true
  fi
  [ -n "${APPROVER:-}" ] && kill "$APPROVER" 2>/dev/null || true
  [ -n "$KEEP" ] && return 0
  docker rm -fv "$K2" "$K1" "$CP" >/dev/null 2>&1 || true
  docker volume rm "$K1-data" "$K2-data" >/dev/null 2>&1 || true
  docker network rm "$NET" >/dev/null 2>&1 || true
  rm -rf "$TMP"
}
trap cleanup EXIT
trap 'exit 130' INT TERM HUP

wait_until() {
  local deadline=$((SECONDS + ${WAIT:-180}))
  until "$@"; do
    if [ "$SECONDS" -ge "$deadline" ]; then
      echo "Timed out waiting for $*" >&2
      return 1
    fi
    sleep 3
  done
}

docker build -q -t krab-certified-node:dev - >/dev/null <<'EOD'
FROM debian:trixie-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates conntrack iproute2 nftables systemd wireguard-tools \
    && journalctl -o json -a --no-pager --since '60 minutes ago' >/dev/null \
    && rm -rf /var/lib/apt/lists/*
EOD
docker network create --subnet $NET_BASE.0/24 "$NET" >/dev/null

# Pods with dnsPolicy Default receive this node's /etc/resolv.conf, like on
# kubelet. On a user-defined network Docker always writes its embedded stub
# (nameserver 127.0.0.11) into the container's /etc/resolv.conf, and --dns only
# configures that stub's forwarders — verified on the stand, see T142. The stub
# address is loopback: inside a Pod netns it answers from whatever listens on
# :53 in that Pod, so CoreDNS would detect a resolver loop and exit. The worker
# wrapper below rewrites the file with a real upstream address, making the
# node's resolver state faithful to a bare-metal node.
DNS_ARGS=(--dns 8.8.8.8 --dns 1.1.1.1)

run_kind_node() {
  docker run -d --name "$1" --hostname "$2" --privileged --cgroupns=private \
    --security-opt seccomp=unconfined --security-opt apparmor=unconfined \
    --tmpfs /tmp --tmpfs /run --volume /var -v /lib/modules:/lib/modules:ro \
    "${DNS_ARGS[@]}" --network "$NET" --ip "$3" --label krab.io/bench=1 "$NODE_IMAGE" >/dev/null
}
run_kind_node "$CP" cp $NET_BASE.2
containerd_up() { docker exec "$1" systemctl is-active containerd >/dev/null 2>&1; }
wait_until containerd_up "$CP"

MINOR=$(sed -n 's/.*:v1\.\([0-9]*\)\..*/\1/p' <<<"$NODE_IMAGE")
if (( MINOR >= 31 )); then
  KAPI=v1beta4
  KEXTRA="  - {name: node-ip, value: $NET_BASE.2}"
else
  KAPI=v1beta3
  KEXTRA="    node-ip: $NET_BASE.2"
fi
docker exec -i "$CP" sh -c 'cat > /tmp/kubeadm.yaml' <<EOY
apiVersion: kubeadm.k8s.io/$KAPI
kind: InitConfiguration
nodeRegistration:
  name: cp
  criSocket: unix:///run/containerd/containerd.sock
  kubeletExtraArgs:
$KEXTRA
localAPIEndpoint: {advertiseAddress: $NET_BASE.2, bindPort: 6443}
---
apiVersion: kubeadm.k8s.io/$KAPI
kind: ClusterConfiguration
networking: {podSubnet: 10.42.0.0/16, serviceSubnet: 10.43.0.0/16}
apiServer: {certSANs: ["$NET_BASE.2"]}
---
apiVersion: kubelet.config.k8s.io/v1beta1
kind: KubeletConfiguration
cgroupDriver: systemd
failSwapOn: false
localStorageCapacityIsolation: false
imageGCHighThresholdPercent: 100
evictionHard: {"nodefs.available": "0%", "nodefs.inodesFree": "0%", "imagefs.available": "0%"}
EOY
docker exec "$CP" kubeadm init --config /tmp/kubeadm.yaml --skip-phases=preflight >"$TMP/init.log" 2>&1 || { tail -30 "$TMP/init.log" >&2; exit 1; }
api_ready() { kc get --raw /readyz >/dev/null 2>&1; }
wait_until api_ready

# The control plane stays tainted NoSchedule: every conformance workload Pod
# must land on a krab worker. Keep coredns (DNS conformance specs) and run
# kube-proxy only on the control plane node.
taint_cp() {
  local taints
  taints=$(kc get node cp -o jsonpath='{.spec.taints[*].effect}' 2>/dev/null)
  [[ "$taints" == *NoSchedule* ]]
}
wait_until taint_cp
kci apply -f - >/dev/null < ../deploy/cluster/krab-agent-netpol-rbac.yaml
kci apply -f - >/dev/null <<'EOY'
apiVersion: rbac.authorization.k8s.io/v1
kind: ClusterRole
metadata: {name: krab-network-reader}
rules:
- apiGroups: [""]
  resources: [nodes]
  verbs: [list, watch]
- apiGroups: [discovery.k8s.io]
  resources: [endpointslices]
  verbs: [list, watch]
---
apiVersion: rbac.authorization.k8s.io/v1
kind: ClusterRoleBinding
metadata: {name: krab-network-reader}
roleRef: {apiGroup: rbac.authorization.k8s.io, kind: ClusterRole, name: krab-network-reader}
subjects: [{apiGroup: rbac.authorization.k8s.io, kind: Group, name: "system:nodes"}]
EOY
kc -n kube-system patch daemonset kube-proxy --type merge -p '{"spec":{"template":{"spec":{"affinity":{"nodeAffinity":{"requiredDuringSchedulingIgnoredDuringExecution":{"nodeSelectorTerms":[{"matchExpressions":[{"key":"krab.io/agent","operator":"DoesNotExist"}]}]}}}}}}}' >/dev/null

(
  while true; do
    while read -r csr signer; do
      case "$csr:$signer" in
        csr-krab-krab[0-9]-*:kubernetes.io/kubelet-serving) kc certificate approve "$csr" >/dev/null 2>&1 || true ;;
      esac
    done < <(kc get csr --no-headers -o 'custom-columns=NAME:.metadata.name,SIGNER:.spec.signerName' 2>/dev/null)
    sleep 2
  done
) &
APPROVER=$!

JOIN=$(docker exec "$CP" kubeadm token create --print-join-command 2>/dev/null)
TOKEN=$(sed -n 's/.*--token \([^ ]*\).*/\1/p' <<<"$JOIN")
HASH=$(sed -n 's/.*--discovery-token-ca-cert-hash \(sha256:[0-9a-f]*\).*/\1/p' <<<"$JOIN")
[[ -n "$TOKEN" && -n "$HASH" ]]

cidr_of() { local cidr; cidr=$(kc get node "$1" -o jsonpath='{.spec.podCIDR}' 2>/dev/null); [[ -n "$cidr" ]]; }

mkdir -m 700 "$TMP/cfg"
printf '%s' "$TOKEN" > "$TMP/cfg/token"
chmod 644 "$TMP/cfg/token"
python3 - "$TMP/cfg/seccomp.json" <<'EOPY'
import json, re, sys
names = sorted(set(re.findall(r"#define __NR_(\w+) ", open("/usr/include/x86_64-linux-gnu/asm/unistd_64.h").read())))
json.dump({"defaultAction": "SCMP_ACT_ERRNO", "architectures": ["SCMP_ARCH_X86_64"],
           "syscalls": [{"names": names, "action": "SCMP_ACT_ALLOW"}]}, open(sys.argv[1], "w"))
EOPY
chmod 644 "$TMP/cfg/seccomp.json"

# --allow-host-path / (exact entry, not a prefix): sonobuoy's systemd-logs
# DaemonSet — one of the two default certified-conformance plugins — mounts the
# node root at / like any node agent log collector; kubelet allows it, krab
# opens it only through the exact entry.
run_krab_worker() {
  local container=$1 name=$2 ip=$3 volume=$4
  docker run -d --name "$container" --privileged --cgroupns=private --network "$NET" --ip "$ip" --hostname "$name" --label krab.io/bench=1 \
    "${DNS_ARGS[@]}" \
    -v "$TMP/cfg":/cfg:ro -v "$KRAB":/usr/local/bin/krab:ro -v "$YOUKI":/usr/local/bin/youki:ro -v "$volume":/data krab-certified-node:dev \
    sh -ec 'mkdir /sys/fs/cgroup/agent; mkdir -p /var/lib/sonobuoy; printf "nameserver 8.8.8.8\nnameserver 1.1.1.1\n" > /etc/resolv.conf; echo "$$" > /sys/fs/cgroup/agent/cgroup.procs; exec "$@"' sh \
    krab agent join --server "https://$NET_BASE.2:6443" --token-file /cfg/token --ca-hash "$HASH" --data-dir /data/agent \
    --node-name "$name" --runtime native --youki /usr/local/bin/youki --native-root /data/native --volume-root /data/volumes \
    --serving-dir /data/serving --native-allow-cidr "$NET_BASE.2/32" --native-trust-cidr "$NET_BASE.2/32" \
    --native-subnet auto --cluster-cidr 10.42.0.0/16 --wireguard \
    --service-proxy --cluster-dns --allow-host-network --allow-privileged --allow-probe-host --network-policy \
    --native-seccomp-profile /cfg/seccomp.json --allow-host-path /tmp \
    --allow-host-path /etc/hosts --allow-host-path /var/lib/sonobuoy --allow-host-path / >/dev/null
}
docker volume create "$K1-data" >/dev/null
docker volume create "$K2-data" >/dev/null
run_krab_worker "$K1" krab1 $NET_BASE.4 "$K1-data"
run_krab_worker "$K2" krab2 $NET_BASE.5 "$K2-data"

install_cni() {
  local node=$1 container=$2 cidr
  wait_until cidr_of "$node"
  cidr=$(kc get node "$node" -o jsonpath='{.spec.podCIDR}')
  docker exec -i "$container" sh -c "mkdir -p /etc/cni/net.d && cat > /etc/cni/net.d/10-krab-ptp.conflist" <<EOC
{"cniVersion": "0.4.0", "name": "krab-ptp", "plugins": [
  {"type": "ptp", "ipMasq": true, "ipam": {"type": "host-local", "ranges": [[{"subnet": "$cidr"}]], "routes": [{"dst": "0.0.0.0/0"}]}},
  {"type": "portmap", "capabilities": {"portMappings": true}}
]}
EOC
}
install_cni cp "$CP"

node_ready() { [[ "$(kc get node "$1" -o jsonpath='{.status.conditions[?(@.type=="Ready")].status}' 2>/dev/null)" == True ]]; }
wait_until node_ready krab1
wait_until node_ready krab2
for n in krab1 krab2; do
  wait_until cidr_of "$n"
done
kc get nodes -o wide
cp_cidr=$(kc get node cp -o jsonpath='{.spec.podCIDR}')
k1_cidr=$(kc get node krab1 -o jsonpath='{.spec.podCIDR}')
k2_cidr=$(kc get node krab2 -o jsonpath='{.spec.podCIDR}')
docker exec "$CP" ip route replace "$k1_cidr" via "$NET_BASE.4"
docker exec "$CP" ip route replace "$k2_cidr" via "$NET_BASE.5"
docker exec "$K1" ip route replace "$cp_cidr" via "$NET_BASE.2"
docker exec "$K2" ip route replace "$cp_cidr" via "$NET_BASE.2"

kci apply -f - >/dev/null <<EOY
apiVersion: apps/v1
kind: Deployment
metadata: {name: spread}
spec:
  replicas: 2
  selector: {matchLabels: {app: spread}}
  template:
    metadata: {labels: {app: spread}}
    spec:
      affinity:
        podAntiAffinity:
          requiredDuringSchedulingIgnoredDuringExecution:
          - labelSelector: {matchLabels: {app: spread}}
            topologyKey: kubernetes.io/hostname
      containers:
      - name: c
        image: $BB
        command: ["sh", "-c", "echo hello-from-\$(hostname); httpd -f -p 8080 -h /etc"]
        ports: [{containerPort: 8080}]
        readinessProbe: {httpGet: {path: /hostname, port: 8080}, periodSeconds: 3}
EOY
kc rollout status deployment/spread --timeout=300s
nodes=$(kc get pods -l app=spread -o jsonpath='{range .items[*]}{.spec.nodeName}{"\n"}{end}' | sort | tr '\n' ' ')
[[ "$nodes" == "krab1 krab2 " ]] || { echo "Unexpected placement: $nodes" >&2; exit 1; }
echo "Passed two-node placement on krab workers with the control plane tainted"
pod_on() { kc get pods -l app=spread --field-selector "spec.nodeName=$1" -o jsonpath='{.items[0].metadata.name}'; }
pod_ip() { kc get pod "$1" -o jsonpath='{.status.podIP}'; }
pod_http() {
  local source=$1 target=$2 ip=$3
  [[ "$(kc --request-timeout=8s exec "$source" -- wget -T 3 -qO- "http://$ip:8080/hostname" 2>/dev/null)" == "$target" ]]
}
cp_http() {
  [[ "$(kc --request-timeout=8s get --raw "/api/v1/namespaces/default/pods/$1:8080/proxy/hostname" 2>/dev/null)" == "$1" ]]
}
pod1=$(pod_on krab1)
pod2=$(pod_on krab2)
wait_until pod_http "$pod1" "$pod2" "$(pod_ip "$pod2")"
wait_until pod_http "$pod2" "$pod1" "$(pod_ip "$pod1")"
wait_until cp_http "$pod1"
wait_until cp_http "$pod2"
echo "Passed HTTP between krab workers and from the control plane to both workers"
kc delete deployment spread --wait=true >/dev/null

SERVER_VERSION=$(kc get node cp -o jsonpath='{.status.nodeInfo.kubeletVersion}')
docker cp "$CP:/etc/kubernetes/admin.conf" "$TMP/admin.conf" >/dev/null
chmod 600 "$TMP/admin.conf"
export KUBECONFIG="$TMP/admin.conf"

minor=
if [[ -z "$DEBUG_FOCUS" ]]; then
  [[ "$SERVER_VERSION" =~ ^v([0-9]+\.[0-9]+)\.[0-9]+$ ]] || { echo "Expected a stable Kubernetes release, got $SERVER_VERSION" >&2; exit 1; }
  minor=${BASH_REMATCH[1]}
  /usr/bin/python3 -c 'import yaml'
  curl --fail --silent --show-error --location --retry 3 --max-time 60 \
    "https://raw.githubusercontent.com/kubernetes-sigs/verify-conformance/$CONFORMANCE_METADATA_REV/kodata/conformance-testdata/v$minor/conformance.yaml" \
    --output "$TMP/conformance.yaml"
fi

# sonobuoy --wait caps the client-side wait in minutes and --timeout the
# aggregator run in seconds; both cover a full run so a focused debug run is
# never cut short by the harness.
sono_args=(--wait-output=progress
  --sonobuoy-image "$SONO_IMAGE"
  --kubernetes-version "$SERVER_VERSION"
  --wait=340 --timeout=19800
  "--plugin-env=e2e.E2E_EXTRA_ARGS=--progress-report-url=http://localhost:8099/progress --non-blocking-taints=node-role.kubernetes.io/control-plane")
if [[ -n "$DEBUG_FOCUS" ]]; then
  # sonobuoy rejects --mode together with --e2e-focus; debug runs use the focus alone.
  sono_args+=(--e2e-focus "$DEBUG_FOCUS")
  echo "Debug run with focus: $DEBUG_FOCUS" >&2
else
  sono_args+=(--mode=certified-conformance)
fi

set +e
"$SONOBUOY" run "${sono_args[@]}"
sono_status=$?
timeout 30s "$SONOBUOY" status >&2 || true
timeout 5m "$SONOBUOY" retrieve "$TMP/results.tar.gz" || { echo "sonobuoy retrieve failed" >&2; exit 1; }
set -e -o pipefail
archive=$TMP/results.tar.gz
if [[ ! -f "$archive" ]]; then
  archive=$(find "$TMP/results.tar.gz" -type f -name '*.tar.gz' | head -n1)
fi
[[ -n "$archive" && -f "$archive" ]] || { echo "sonobuoy retrieve left no archive" >&2; exit 1; }
cp "$archive" "$OUT/results.tar.gz"
tar -xzf "$archive" -C "$TMP"
find "$TMP/plugins/e2e/results" -name e2e.log -exec cp {} "$OUT/e2e.log" \;
find "$TMP/plugins/e2e/results" -name junit_01.xml -exec cp {} "$OUT/junit_01.xml" \;
[[ -s "$OUT/e2e.log" && -s "$OUT/junit_01.xml" ]] || { echo "e2e.log or junit_01.xml missing from results" >&2; exit 1; }
if [[ -n "$DEBUG_FOCUS" ]]; then
  for pair in "$K1:krab1" "$K2:krab2"; do
    docker logs "${pair%%:*}" >"$OUT/${pair##*:}-agent.log" 2>&1 || true
  done
fi

/usr/bin/python3 - "$OUT/junit_01.xml" "$DEBUG_FOCUS" "$minor" "$TMP/conformance.yaml" <<'EOPY'
import html
import sys
import xml.etree.ElementTree as E

report, focus, minor, metadata = sys.argv[1:]
passed = []
failed = []
skipped = []
for case in E.parse(report).iter('testcase'):
    name = case.get('name', '')
    if case.find('failure') is not None or case.find('error') is not None:
        failed.append(name)
    elif case.find('skipped') is not None:
        skipped.append(name)
    else:
        passed.append(name)

print(f"passed {len(passed)} failed {len(failed)} skipped {len(skipped)}")
for name in failed:
    print('FAIL', name)
if focus:
    if not failed and not any(name.startswith('[It] ') for name in passed):
        raise SystemExit('Debug run did not execute any specs')
    raise SystemExit(bool(failed))

import yaml

def version(value):
    parts = [int(part) for part in value.strip().removeprefix('v').split('.')]
    return tuple((parts + [0])[:3])

with open(metadata, encoding='utf-8') as file:
    required = {
        test['codename']
        for test in yaml.safe_load(file)
        if any(version(release) <= version(minor) for release in test['release'].split(','))
    }
if not required:
    raise SystemExit(f'No required [Conformance] specs in metadata for v{minor}')

conformance_passed = {
    html.unescape(name).removeprefix('[It] ').replace("'cat /tmp/health'", '"cat /tmp/health"')
    for name in passed if '[Conformance]' in name
}
conformance_skipped = {name for name in skipped if '[Conformance]' in name}
missing = required - conformance_passed
print(f"required {len(required)} passed {len(required & conformance_passed)} missing {len(missing)}")
for name in sorted(conformance_skipped):
    print('SKIP', name)
for name in sorted(missing):
    print('MISSING', name)
raise SystemExit(bool(failed or conformance_skipped or missing))
EOPY
(( sono_status == 0 )) || exit "$sono_status"
timeout 90s "$SONOBUOY" delete --wait=1 --all >/dev/null 2>&1 || true
if [[ -n "$DEBUG_FOCUS" ]]; then
  echo "Passed focused Sonobuoy run on kubeadm CP with two krab workers"
else
  echo "Passed Sonobuoy certified-conformance on kubeadm CP with two krab workers"
fi
