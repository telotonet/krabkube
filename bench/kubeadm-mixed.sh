#!/bin/bash
set -euo pipefail
cd "$(dirname "$0")"
KRAB=${KRAB:?path to krab binary}
YOUKI=${YOUKI:?path to youki binary}
NODE_IMAGE=${KIND_NODE_IMAGE:-kindest/node:v1.34.0}
BB=${BENCH_IMAGE:-public.ecr.aws/docker/library/busybox@sha256:5b0da975d434fb4475a57a353c505122dffbe8b066b7414a3a4391e20bc41028}
KEEP=${KEEP:-}
PFX=krab-kubeadm-$$
NET=$PFX-net
CP=$PFX-cp
W1=$PFX-w1
KN=$PFX-krab
SUBNET=172.32.88
TMP=$(mktemp -d)
chmod 700 "$TMP"
kc() { docker exec "$CP" kubectl --kubeconfig=/etc/kubernetes/admin.conf "$@"; }
kci() { docker exec -i "$CP" kubectl --kubeconfig=/etc/kubernetes/admin.conf "$@"; }

cleanup() {
  local status=$?
  if (( status != 0 )); then
    for c in "$KN" "$W1" "$CP"; do
      if docker inspect --type container "$c" >/dev/null 2>&1; then
        echo "$c log" >&2
        docker logs --tail 30 "$c" >&2 || true
      fi
    done
  fi
  [ -n "${APPROVER:-}" ] && kill "$APPROVER" 2>/dev/null || true
  [ -n "$KEEP" ] && return 0
  docker rm -fv "$KN" "$W1" "$CP" >/dev/null 2>&1 || true
  docker volume rm "$KN-data" >/dev/null 2>&1 || true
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

docker build -q -t krab-node:dev - >/dev/null <<EOD
FROM alpine:latest
RUN apk add --no-cache nftables iproute2 wireguard-tools conntrack-tools ca-certificates
EOD
docker network create --subnet $SUBNET.0/24 "$NET" >/dev/null

run_kind_node() {
  docker run -d --name "$1" --hostname "$2" --privileged --cgroupns=private \
    --security-opt seccomp=unconfined --security-opt apparmor=unconfined \
    --tmpfs /tmp --tmpfs /run --volume /var -v /lib/modules:/lib/modules:ro \
    --network "$NET" --ip "$3" --label krab.io/bench=1 "$NODE_IMAGE" >/dev/null
}
run_kind_node "$CP" cp $SUBNET.2
run_kind_node "$W1" w1 $SUBNET.3
containerd_up() { docker exec "$1" systemctl is-active containerd >/dev/null 2>&1; }
wait_until containerd_up "$CP"
wait_until containerd_up "$W1"

MINOR=$(sed -n 's/.*:v1\.\([0-9]*\)\..*/\1/p' <<<"$NODE_IMAGE")
if (( MINOR >= 31 )); then
  KAPI=v1beta4
  KEXTRA="  - {name: node-ip, value: $SUBNET.2}"
else
  KAPI=v1beta3
  KEXTRA="    node-ip: $SUBNET.2"
fi
docker exec -i "$CP" sh -c 'cat > /tmp/kubeadm.yaml' <<EOY
apiVersion: kubeadm.k8s.io/$KAPI
kind: InitConfiguration
nodeRegistration:
  name: cp
  criSocket: unix:///run/containerd/containerd.sock
  kubeletExtraArgs:
$KEXTRA
localAPIEndpoint: {advertiseAddress: $SUBNET.2, bindPort: 6443}
---
apiVersion: kubeadm.k8s.io/$KAPI
kind: ClusterConfiguration
networking: {podSubnet: 10.42.0.0/16, serviceSubnet: 10.43.0.0/16}
apiServer: {certSANs: ["$SUBNET.2"]}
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
subjects: [{apiGroup: rbac.authorization.k8s.io, kind: User, name: "system:node:krab1"}]
EOY
kc -n kube-system patch daemonset kube-proxy --type merge -p '{"spec":{"template":{"spec":{"affinity":{"nodeAffinity":{"requiredDuringSchedulingIgnoredDuringExecution":{"nodeSelectorTerms":[{"matchExpressions":[{"key":"krab.io/agent","operator":"DoesNotExist"}]}]}}}}}}}' >/dev/null

(
  while true; do
    while read -r csr signer; do
      case "$csr:$signer" in
        csr-krab-krab1-*:kubernetes.io/kubelet-serving) kc certificate approve "$csr" >/dev/null 2>&1 || true ;;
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

docker exec "$W1" kubeadm join $SUBNET.2:6443 --token "$TOKEN" --discovery-token-ca-cert-hash "$HASH" --node-name w1 --ignore-preflight-errors=all >"$TMP/join.log" 2>&1 || { tail -20 "$TMP/join.log" >&2; exit 1; }

install_cni() {
  local node=$1 container=$2 cidr
  node_cidr() { cidr=$(kc get node "$node" -o jsonpath='{.spec.podCIDR}' 2>/dev/null); [[ -n "$cidr" ]]; }
  wait_until node_cidr
  docker exec -i "$container" sh -c "mkdir -p /etc/cni/net.d && cat > /etc/cni/net.d/10-krab-ptp.conflist" <<EOC
{"cniVersion": "0.4.0", "name": "krab-ptp", "plugins": [
  {"type": "ptp", "ipMasq": true, "ipam": {"type": "host-local", "ranges": [[{"subnet": "$cidr"}]], "routes": [{"dst": "0.0.0.0/0"}]}},
  {"type": "portmap", "capabilities": {"portMappings": true}}
]}
EOC
}
install_cni cp "$CP"
install_cni w1 "$W1"

mkdir -m 700 "$TMP/cfg"
printf '%s' "$TOKEN" > "$TMP/cfg/token"
chmod 644 "$TMP/cfg/token"
seccomp_args=()
if [[ -n "${E2E_FOCUS:-}" ]]; then
  python3 - "$TMP/cfg/seccomp.json" <<'EOPY'
import json, re, sys
names = sorted(set(re.findall(r"#define __NR_(\w+) ", open("/usr/include/x86_64-linux-gnu/asm/unistd_64.h").read())))
json.dump({"defaultAction": "SCMP_ACT_ERRNO", "architectures": ["SCMP_ARCH_X86_64"],
           "syscalls": [{"names": names, "action": "SCMP_ACT_ALLOW"}]}, open(sys.argv[1], "w"))
EOPY
  chmod 644 "$TMP/cfg/seccomp.json"
  seccomp_args=(--native-seccomp-profile /cfg/seccomp.json --allow-host-path /tmp --allow-host-path /etc/hosts)
fi
docker run -d --name "$KN" --privileged --cgroupns=private --network "$NET" --ip $SUBNET.4 --hostname krab1 --label krab.io/bench=1 \
  -v "$TMP/cfg":/cfg:ro -v "$KRAB":/usr/local/bin/krab:ro -v "$YOUKI":/usr/local/bin/youki:ro -v "$KN-data":/data krab-node:dev \
  sh -ec 'mkdir /sys/fs/cgroup/agent; echo "$$" > /sys/fs/cgroup/agent/cgroup.procs; exec "$@"' sh \
  krab agent join --server "https://$SUBNET.2:6443" --token-file /cfg/token --ca-hash "$HASH" --data-dir /data/agent \
  --node-name krab1 --runtime native --youki /usr/local/bin/youki --native-root /data/native --volume-root /data/volumes \
  --serving-dir /data/serving --native-allow-cidr "$SUBNET.2/32" --native-subnet auto --cluster-cidr 10.42.0.0/16 \
  --service-proxy --cluster-dns --allow-host-network --allow-privileged --allow-probe-host --network-policy "${seccomp_args[@]}" >/dev/null

node_ready() { [[ "$(kc get node "$1" -o jsonpath='{.status.conditions[?(@.type=="Ready")].status}' 2>/dev/null)" == True ]]; }
wait_until node_ready w1
wait_until node_ready krab1
if [[ -n "${NODE_CHECKS:-}" ]]; then
  KC="docker exec -i $CP kubectl --kubeconfig=/etc/kubernetes/admin.conf" NODE=krab1 BENCH_IMAGE="$BB" \
    RESULTS="${NODE_CHECKS_LOG:-$PWD/node-checks.txt}" bash "$PWD/node-checks.sh" || NODE_FAILED=1
fi
kc get nodes -o wide
csr_req=$(kc get csr --no-headers -o custom-columns=N:.metadata.name,R:.spec.username | grep 'csr-krab-client-krab1' | head -1)
echo "krab1 joined via: $csr_req"
[[ "$csr_req" == *system:bootstrap:* ]]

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
        nodeAffinity:
          requiredDuringSchedulingIgnoredDuringExecution:
            nodeSelectorTerms:
            - matchExpressions:
              - {key: kubernetes.io/hostname, operator: In, values: [w1, krab1]}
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
kc get pods -l app=spread -o wide
nodes=$(kc get pods -l app=spread -o jsonpath='{range .items[*]}{.spec.nodeName}{"\n"}{end}' | sort | tr '\n' ' ')
[[ "$nodes" == "krab1 w1 " ]] || { echo "Unexpected placement: $nodes" >&2; exit 1; }
for p in $(kc get pods -l app=spread -o name); do
  node=$(kc get "$p" -o jsonpath='{.spec.nodeName}')
  out=$(kc logs "$p")
  [[ "$out" == hello-from-* ]] || { echo "logs failed on $node: $out" >&2; exit 1; }
  ex=$(kc exec "$p" -- echo exec-ok)
  [[ "$ex" == exec-ok ]] || { echo "exec failed on $node" >&2; exit 1; }
  echo "$node: logs and exec through kubeadm apiserver ok"
done
e2e_status=0
if [[ -n "${E2E_FOCUS:-}" ]]; then
  kc delete deployment spread --wait=true >/dev/null
  kc taint node w1 krab.io/e2e-skip=true:NoSchedule >/dev/null
  kc -n kube-system delete deployment/coredns daemonset/kube-proxy --wait=true >/dev/null
  docker cp "$CP:/etc/kubernetes/admin.conf" "$TMP/admin.conf" >/dev/null
  chmod 600 "$TMP/admin.conf"
  mkdir -m 700 "$TMP/e2e"
  echo "Pulling e2e image registry.k8s.io/conformance:${E2E_VERSION:-v1.34.0}"
  docker pull "registry.k8s.io/conformance:${E2E_VERSION:-v1.34.0}" 2>&1 | tail -3
  seed_args=()
  if [[ -n "${E2E_SEED:-}" ]]; then
    seed_args+=("--seed=$E2E_SEED")
  fi
  docker run --rm --user "$(id -u):$(id -g)" --network "$NET" -v "$TMP/admin.conf":/kube.conf:ro -v "$TMP/e2e":/out \
    --entrypoint /usr/local/bin/ginkgo "registry.k8s.io/conformance:${E2E_VERSION:-v1.34.0}" --procs="${E2E_PROCS:-4}" --no-color \
    --focus="$E2E_FOCUS" --skip="${E2E_SKIP:-}" --timeout="${E2E_TIMEOUT:-3h}" \
    --poll-progress-after=2m --poll-progress-interval=2m "${seed_args[@]}" /usr/local/bin/e2e.test -- \
    --kubeconfig=/kube.conf --provider=skeleton --report-dir=/out \
    ${E2E_EXTRA:-} --non-blocking-taints=node-role.kubernetes.io/control-plane,krab.io/e2e-skip 2>&1 | tee "${E2E_LOG:-$PWD/e2e-node.log}" || e2e_status=$?
  if ! cp "$TMP"/e2e/junit*.xml "${E2E_LOG:-$PWD/e2e-node.log}.xml"; then
    echo "NodeConformance JUnit report was not collected" >&2
    (( e2e_status != 0 )) || e2e_status=1
  fi
  grep -E "^Ran |^(SUCCESS|FAIL)!|Passed|Failed" "${E2E_LOG:-$PWD/e2e-node.log}" | tail -5 || true
fi
[[ -z "${NODE_FAILED:-}" ]] || { echo "Node checks failed" >&2; exit 2; }
echo "Passed kubeadm cluster with a containerd node and a krab node"
echo "RSS krab1: $(docker exec "$KN" awk '$1 == "VmRSS:" { print $2 }' /proc/1/status) KiB"
exit "$e2e_status"
