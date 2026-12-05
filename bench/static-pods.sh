#!/usr/bin/env bash
set -euo pipefail
BIN=${1:?usage: static-pods.sh /path/to/krab [port=16454]}
PORT=${2:-16454}
IMAGE=${BENCH_IMAGE:-busybox:1.37}
D=$(mktemp -d)
SP=$D/static
K=(kubectl --kubeconfig "$D/api/kubeconfig")
APID=
WPID=
cleanup() {
  [ -n "$WPID" ] && kill "$WPID" 2>/dev/null || true
  [ -n "$APID" ] && kill "$APID" 2>/dev/null || true
  sleep 1
  docker ps -aq --filter label=krab.io/managed=true | xargs -r docker rm -f >/dev/null 2>&1 || true
  docker network rm krab >/dev/null 2>&1 || true
  rm -rf "$D"
}
trap cleanup EXIT
wait_until() {
  local deadline=$((SECONDS + 180))
  until "$@"; do
    if [ "$SECONDS" -ge "$deadline" ]; then
      echo "Timed out waiting for $*" >&2
      "${K[@]}" get pods -o wide >&2 || true
      tail -60 "$D/agent.log" >&2 || true
      tail -60 "$D/api/log" >&2 || true
      return 1
    fi
    sleep 2
  done
}
mkdir -p "$D/api" "$SP"
"$BIN" serve --listen "127.0.0.1:$PORT" --poll-secs 2 --data-dir "$D/api" --volume-root "$D/vol" --node-name bench-cp >"$D/api/log" 2>&1 &
APID=$!
"${K[@]}" get --raw /readyz >/dev/null
cat > "$SP/alpha.yaml" <<EOY
apiVersion: v1
kind: Pod
metadata:
  name: alpha
spec:
  containers:
  - name: c
    image: $IMAGE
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
    image: $IMAGE
    command: ["sleep", "300"]
EOY
"$BIN" agent --kubeconfig "$D/api/kubeconfig" --node-name bench-worker --runtime docker \
  --allow-host-network --volume-root "$D/vol-agent" --static-pods "$SP" >"$D/agent.log" 2>&1 &
WPID=$!
alpha_running() {
  [ "$("${K[@]}" get pod alpha -o jsonpath='{.status.phase}' 2>/dev/null)" = Running ] &&
    [ "$("${K[@]}" get pod alpha -o jsonpath='{.metadata.annotations.kubernetes\.io/config\.source}' 2>/dev/null)" = file ] &&
    [ "$("${K[@]}" get pod alpha -o jsonpath='{.spec.nodeName}' 2>/dev/null)" = bench-worker ]
}
wait_until alpha_running
LOGS=$("${K[@]}" logs alpha)
[ "${LOGS//$'\n'/}" = static-alpha ]
echo "Passed the mirror Pod of a static manifest: Running over the agent node with kubectl logs"
out=$("${K[@]}" exec alpha -- echo static-exec)
[ "$out" = static-exec ]
HASH1=$("${K[@]}" get pod alpha -o jsonpath='{.metadata.annotations.kubernetes\.io/config\.hash}')
[ -n "$HASH1" ]
gamma_live() {
  [ -n "$(docker ps -q --filter label=krab.io/pod=gamma --filter label=krab.io/managed=true)" ] &&
    ! "${K[@]}" get pod gamma >/dev/null 2>&1
}
wait_until gamma_live
echo "Passed hostNetwork: the Pod runs from its manifest while the mirror stays refused by admission"
sed -i 's/echo static-alpha/echo static-alpha-v2/' "$SP/alpha.yaml"
logs_v2() { [ "$("${K[@]}" logs alpha 2>/dev/null)" = static-alpha-v2 ]; }
wait_until logs_v2
HASH2=$("${K[@]}" get pod alpha -o jsonpath='{.metadata.annotations.kubernetes\.io/config\.hash}')
[ -n "$HASH2" ] && [ "$HASH2" != "$HASH1" ]
echo "Passed the manifest edit: the container was recreated and the mirror republished under a new hash"
CID=$(docker ps -q --filter label=krab.io/pod=alpha --filter label=krab.io/managed=true)
[ -n "$CID" ]
"${K[@]}" delete pod alpha --wait=true >/dev/null
mirror_back() {
  [ "$("${K[@]}" get pod alpha -o jsonpath='{.status.phase}' 2>/dev/null)" = Running ] &&
    [ "$(docker ps -q --filter label=krab.io/pod=alpha --filter label=krab.io/managed=true)" = "$CID" ]
}
wait_until mirror_back
echo "Passed kubectl delete of the mirror: the Pod kept running and the mirror returned"
rm "$SP/alpha.yaml"
alpha_gone() {
  ! "${K[@]}" get pod alpha >/dev/null 2>&1 &&
    [ -z "$(docker ps -q --filter label=krab.io/pod=alpha --filter label=krab.io/managed=true)" ]
}
wait_until alpha_gone
echo "Passed deleting the manifest: the Pod stopped and the mirror was removed"
