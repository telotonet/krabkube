#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")"
KRAB=${KRAB:?path to krab binary}
IMAGE=${K3S_IMAGE:-rancher/k3s:latest}
BB=${BENCH_IMAGE:-public.ecr.aws/docker/library/busybox@sha256:5b0da975d434fb4475a57a353c505122dffbe8b066b7414a3a4391e20bc41028}
NODE=static-bench
NODE_IP=${NODE_IP:-$(hostname -I | awk '{print $1}')}
TMP=$(mktemp -d)
chmod 700 "$TMP"
SP=$TMP/static
mkdir -p "$SP"
TOKEN=$(openssl rand -hex 16)
APID=
APPROVER=
kc() { docker exec krab-static-server kubectl "$@"; }
cleanup() {
  [ -n "$APPROVER" ] && kill "$APPROVER" 2>/dev/null || true
  [ -n "$APID" ] && kill "$APID" 2>/dev/null || true
  sleep 1
  docker rm -f krab-static-server >/dev/null 2>&1 || true
  docker network rm krab-static-net >/dev/null 2>&1 || true
  docker ps -aq --filter label=krab.io/managed=true --filter "label=krab.io/node=$NODE" | xargs -r docker rm -f >/dev/null 2>&1 || true
  rm -rf "$TMP"
}
trap cleanup EXIT
wait_until() {
  local deadline=$((SECONDS + 180))
  until "$@"; do
    if [ "$SECONDS" -ge "$deadline" ]; then
      echo "Timed out waiting for $*" >&2
      kc get pods -A -o wide >&2 || true
      kc get pods -o 'jsonpath={range .items[*]}{.metadata.name} {.metadata.annotations}{"\n"}{end}' >&2 || true
      docker ps -a --format 'table {{.Names}}\t{{.CreatedAt}}\t{{.Status}}' >&2 || true
      grep -vE 'kubelet-serving certificate installed|waiting for approval of kubelet-serving' \
        "$TMP/agent.log" >&2 || true
      return 1
    fi
    sleep 2
  done
}
docker network create krab-static-net >/dev/null
docker run -d --name krab-static-server --privileged --network krab-static-net \
  -p 127.0.0.1:16454:6443 --label krab.io/bench=1 -e K3S_TOKEN="$TOKEN" "$IMAGE" server \
  --disable=traefik --disable=servicelb --disable=metrics-server --disable=local-storage \
  --disable=coredns --disable-agent --egress-selector-mode=disabled \
  --write-kubeconfig-mode=644 >/dev/null
until kc get --raw /readyz >/dev/null 2>&1; do sleep 2; done
docker cp krab-static-server:/etc/rancher/k3s/k3s.yaml "$TMP/kubeconfig" >/dev/null
chmod 600 "$TMP/kubeconfig"
sed -i 's#https://127.0.0.1:6443#https://127.0.0.1:16454#' "$TMP/kubeconfig"
cat > "$SP/alpha.yaml" <<EOY
apiVersion: v1
kind: Pod
metadata:
  name: alpha
spec:
  containers:
  - name: c
    image: $BB
    command: ["sh", "-c", "echo static-alpha; sleep 300"]
EOY
cat > "$SP/gamma.yaml" <<EOY
apiVersion: v1
kind: Pod
metadata:
  name: gamma
spec:
  hostNetwork: true
  containers:
  - name: c
    image: $BB
    command: ["sleep", "300"]
EOY
"$KRAB" agent --kubeconfig "$TMP/kubeconfig" --node-name "$NODE" --node-ip "$NODE_IP" \
  --runtime docker --network krab-static-net --volume-root "$TMP/volumes" \
  --allow-host-network --serving-dir "$TMP/serving" --static-pods "$SP" > "$TMP/agent.log" 2>&1 &
APID=$!
(for _ in $(seq 90); do kc get csr -o name 2>/dev/null | xargs -r -n1 docker exec krab-static-server kubectl certificate approve >/dev/null 2>&1; sleep 2; done) &
APPROVER=$!
alpha_running() {
  [ "$(kc get pod alpha -o jsonpath='{.status.phase}' 2>/dev/null)" = Running ] &&
    [ "$(kc get pod alpha -o jsonpath='{.metadata.annotations.kubernetes\.io/config\.source}' 2>/dev/null)" = file ] &&
    [ "$(kc get pod alpha -o jsonpath='{.spec.nodeName}' 2>/dev/null)" = "$NODE" ]
}
wait_until alpha_running
logs_alpha() { [ "$(kc logs alpha 2>/dev/null | tr -d '\n')" = static-alpha ]; }
wait_until logs_alpha
echo "Passed the mirror Pod of a static manifest: Running over the agent node with kubectl logs"
exec_alpha() { [ "$(kc exec alpha -- echo static-exec 2>/dev/null)" = static-exec ]; }
wait_until exec_alpha
HASH1=$(kc get pod alpha -o jsonpath='{.metadata.annotations.kubernetes\.io/config\.hash}')
[ -n "$HASH1" ]
gamma_live() {
  [ "$(kc get pod gamma -o jsonpath='{.status.phase}' 2>/dev/null)" = Running ] &&
    [ -n "$(docker ps -q --filter label=krab.io/pod=gamma --filter "label=krab.io/node=$NODE")" ]
}
wait_until gamma_live
echo "Passed the hostNetwork static Pod: mirrored and running on an upstream control plane"
sed -i 's/echo static-alpha/echo static-alpha-v2/' "$SP/alpha.yaml"
logs_v2() { [ "$(kc logs alpha 2>/dev/null | tr -d '\n')" = static-alpha-v2 ]; }
wait_until logs_v2
HASH2=$(kc get pod alpha -o jsonpath='{.metadata.annotations.kubernetes\.io/config\.hash}')
[ -n "$HASH2" ] && [ "$HASH2" != "$HASH1" ]
echo "Passed the manifest edit: the container was recreated and the mirror republished under a new hash"
CID=$(docker ps -q --filter label=krab.io/pod=alpha --filter "label=krab.io/node=$NODE")
[ -n "$CID" ]
kc delete pod alpha --wait=true >/dev/null
mirror_back() {
  [ "$(kc get pod alpha -o jsonpath='{.status.phase}' 2>/dev/null)" = Running ] &&
    [ "$(docker ps -q --filter label=krab.io/pod=alpha --filter "label=krab.io/node=$NODE")" = "$CID" ]
}
wait_until mirror_back
echo "Passed kubectl delete of the mirror: the Pod kept running and the mirror returned"
rm "$SP/alpha.yaml"
alpha_gone() {
  ! kc get pod alpha >/dev/null 2>&1 &&
    [ -z "$(docker ps -q --filter label=krab.io/pod=alpha --filter "label=krab.io/node=$NODE")" ]
}
wait_until alpha_gone
echo "Passed deleting the manifest: the Pod stopped and the mirror was removed"
