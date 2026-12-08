#!/bin/bash
set -euo pipefail
cd "$(dirname "$0")/.."
NODE_IMAGE=${KIND_NODE_IMAGE:-kindest/node:v1.34.0}
BB=${BENCH_IMAGE:-busybox:1.37}
PFX=krab-migrate-$$
NET=$PFX-net
CP=$PFX-cp
W=$PFX-w1
SUBNET=172.33.88
kc() { docker exec "$CP" kubectl --kubeconfig=/etc/kubernetes/admin.conf "$@"; }
kci() { docker exec -i "$CP" kubectl --kubeconfig=/etc/kubernetes/admin.conf "$@"; }

cleanup() {
  local status=$?
  if (( status != 0 )); then
    docker exec "$W" journalctl -u krab-agent -u kubelet --no-pager -n 60 >&2 || true
    kc get nodes,pods -A -o wide >&2 || true
  fi
  docker rm -fv "$W" "$CP" >/dev/null 2>&1 || true
  docker network rm "$NET" >/dev/null 2>&1 || true
}
trap cleanup EXIT

wait_until() {
  local deadline=$((SECONDS + 180))
  until "$@"; do
    (( SECONDS < deadline )) || { echo "Timed out waiting for $*" >&2; return 1; }
    sleep 3
  done
}

docker network create --subnet $SUBNET.0/24 "$NET" >/dev/null
start() {
  docker run -d --name "$1" --hostname "$2" --privileged --cgroupns=private \
    --security-opt seccomp=unconfined --security-opt apparmor=unconfined \
    --tmpfs /tmp --tmpfs /run --volume /var -v /lib/modules:/lib/modules:ro \
    --network "$NET" --ip "$3" "$NODE_IMAGE" >/dev/null
  wait_until docker exec "$1" systemctl is-active --quiet containerd
}
start "$CP" cp $SUBNET.2
start "$W" w1 $SUBNET.3
docker exec "$W" sh -c 'apt-get update -qq && apt-get install -y -qq nftables openssl curl >/dev/null'
docker cp deploy "$W:/opt/deploy"

docker exec -i "$CP" sh -c 'cat > /root/kubeadm.yaml' <<EOY
apiVersion: kubeadm.k8s.io/v1beta4
kind: InitConfiguration
nodeRegistration:
  name: cp
  kubeletExtraArgs:
  - {name: node-ip, value: $SUBNET.2}
localAPIEndpoint: {advertiseAddress: $SUBNET.2, bindPort: 6443}
---
apiVersion: kubeadm.k8s.io/v1beta4
kind: ClusterConfiguration
networking: {podSubnet: 10.42.0.0/16, serviceSubnet: 10.43.0.0/16}
---
apiVersion: kubelet.config.k8s.io/v1beta1
kind: KubeletConfiguration
cgroupDriver: systemd
failSwapOn: false
localStorageCapacityIsolation: false
imageGCHighThresholdPercent: 100
evictionHard: {"nodefs.available": "0%", "nodefs.inodesFree": "0%", "imagefs.available": "0%"}
---
apiVersion: kubeproxy.config.k8s.io/v1alpha1
kind: KubeProxyConfiguration
conntrack: {maxPerCore: 0}
EOY
docker exec "$CP" kubeadm init --config /root/kubeadm.yaml --skip-phases=preflight >/dev/null 2>&1
wait_until kc get --raw /readyz
JOIN=$(docker exec "$CP" kubeadm token create --print-join-command)
docker exec "$W" $JOIN --node-name w1 --ignore-preflight-errors=all >/dev/null 2>&1

cni() {
  local cidr=
  node_cidr() { cidr=$(kc get node "$1" -o jsonpath='{.spec.podCIDR}' 2>/dev/null); [[ -n $cidr ]]; }
  wait_until node_cidr "$1"
  docker exec -i "$2" sh -c 'mkdir -p /etc/cni/net.d && cat > /etc/cni/net.d/10-ptp.conflist' <<EOC
{"cniVersion": "0.4.0", "name": "ptp", "plugins": [
  {"type": "ptp", "ipMasq": true, "ipam": {"type": "host-local", "ranges": [[{"subnet": "$cidr"}]], "routes": [{"dst": "0.0.0.0/0"}]}},
  {"type": "portmap", "capabilities": {"portMappings": true}}
]}
EOC
}
cni cp "$CP"
cni w1 "$W"
kc wait --for=condition=Ready node/cp node/w1 --timeout=180s
route() { docker exec "$1" ip route replace "$(kc get node "$2" -o jsonpath='{.spec.podCIDR}')" via "$3"; }
routes() { route "$CP" w1 $SUBNET.3; route "$W" cp $SUBNET.2; }
routes

kci apply -f - < deploy/cluster/krab-agent-rbac.yaml
kc -n kube-system patch daemonset kube-proxy --type merge -p '{"spec":{"template":{"spec":{"affinity":{"nodeAffinity":{"requiredDuringSchedulingIgnoredDuringExecution":{"nodeSelectorTerms":[{"matchExpressions":[{"key":"krab.io/agent","operator":"DoesNotExist"}]}]}}}}}}}'
kci apply -f - <<EOY
apiVersion: apps/v1
kind: Deployment
metadata: {name: web}
spec:
  replicas: 2
  selector: {matchLabels: {app: web}}
  template:
    metadata: {labels: {app: web}}
    spec:
      containers:
      - name: c
        image: $BB
        command: ["sh", "-c", "echo up; httpd -f -p 8080 -h /etc"]
        readinessProbe: {httpGet: {path: /hostname, port: 8080}, periodSeconds: 3}
---
apiVersion: v1
kind: Service
metadata: {name: web}
spec:
  selector: {app: web}
  ports: [{port: 80, targetPort: 8080}]
EOY
kc rollout status deployment/web --timeout=180s

check_app() {
  kc rollout status deployment/web --timeout=240s
  kc logs deployment/web | grep -q up
  wait_until kc exec deployment/web -- wget -qO- -T 5 http://web.default.svc.cluster.local/hostname
}
drain() { kc drain w1 --ignore-daemonsets --delete-emptydir-data --force --timeout=180s >/dev/null; }
runtime() { kc get node w1 -o jsonpath='{.status.nodeInfo.containerRuntimeVersion}'; }

check_app
echo "Passed baseline on kubelet"

if docker exec "$W" sh /opt/deploy/migrate.sh --check; then
  echo "an undrained node passed the checks" >&2
  exit 1
fi

drain
if out=$(echo abcdef.0123456789abcdef | docker exec -i "$W" sh /opt/deploy/migrate.sh 2>&1); then
  echo "migration with a bad token succeeded" >&2
  exit 1
fi
echo "$out"
grep -q "stopping kubelet" <<<"$out"
grep -q "kubelet restored" <<<"$out"
[[ $(runtime) == containerd://* ]]
wait_until docker exec "$W" systemctl is-active --quiet kubelet
echo "Passed automatic rollback"

docker exec "$CP" kubeadm token create | docker exec -i "$W" sh /opt/deploy/migrate.sh
[[ $(runtime) == krab-native://* ]]
approve() {
  local csr
  csr=$(kc get csr --no-headers -o custom-columns=N:.metadata.name,S:.spec.signerName,C:.status.conditions |
    awk '$1 ~ /^csr-krab-w1-/ && $2 == "kubernetes.io/kubelet-serving" && $3 == "<none>" { print $1 }')
  [[ -n $csr ]] && kc certificate approve $csr
}
wait_until approve
routes
kc uncordon w1
check_app
echo "Passed migration to krab"

drain
docker exec "$W" sh /opt/deploy/migrate.sh --rollback
[[ $(runtime) == containerd://* ]]
routes
kc uncordon w1
check_app
echo "Passed rollback to kubelet"
