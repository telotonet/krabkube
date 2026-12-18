#!/usr/bin/env bash
set -euo pipefail
BIN=${1:?usage: debug-ephemeral.sh /path/to/krab [port=16453]}
PORT=${2:-16453}
IMAGE=${BENCH_IMAGE:-ghcr.io/telotonet/krab-busybox:1.37}
source "$(dirname "$0")/ghcr-cred.sh"
URL=http://127.0.0.1:$PORT
K=(kubectl --server="$URL")
D=$(mktemp -d)
KPID=
cleanup() {
  [ -n "$KPID" ] && kill "$KPID" 2>/dev/null || true
  sleep 1
  docker ps -aq --filter label=krab.io/managed=true | xargs -r docker rm -f >/dev/null 2>&1 || true
  docker network rm krab >/dev/null 2>&1 || true
  rm -rf "$D"
}
trap cleanup EXIT
"$BIN" serve --listen "127.0.0.1:$PORT" --insecure-http --poll-secs 2 --data-dir "$D" --volume-root "$D/vol" >"$D/log" 2>&1 &
KPID=$!
wait_until() {
  local deadline=$((SECONDS + 180))
  until "$@"; do
    if ! kill -0 "$KPID" 2>/dev/null; then
      echo "krab exited while waiting for $*" >&2
      tail -60 "$D/log" >&2 || true
      return 1
    fi
    if [ "$SECONDS" -ge "$deadline" ]; then
      echo "Timed out waiting for $*" >&2
      "${K[@]}" --request-timeout=5s get pod dbg -o yaml >&2 || true
      if [[ "$*" == *logs_ok* && -n "${DBG:-}" ]]; then
        echo "--- kubectl logs main ---" >&2
        "${K[@]}" --request-timeout=15s logs dbg -c c >&2 || true
        echo "--- kubectl logs ephemeral ---" >&2
        "${K[@]}" --request-timeout=15s logs dbg -c "$DBG" >&2 || true
        echo "--- docker ps ---" >&2
        docker ps -a --format '{{.ID}} {{.Names}} {{.Status}}' >&2 || true
        for c in $(docker ps -aq --filter label=krab.io/managed=true); do
          echo "--- docker logs $c ---" >&2
          docker logs --tail 20 "$c" 2>&1 || true
        done
      fi
      tail -60 "$D/log" >&2 || true
      return 1
    fi
    sleep 2
  done
}
api_ready() { "${K[@]}" --request-timeout=5s get --raw /readyz >/dev/null 2>&1; }
wait_until api_ready
bench_cred "${K[*]}" default
"${K[@]}" apply -f - >/dev/null <<EOY
apiVersion: v1
kind: Pod
metadata: {name: dbg}
spec:
  imagePullSecrets: [{name: krab-bench-registry}]
  containers:
  - name: c
    image: $IMAGE
    command: ["httpd", "-f", "-p", "8080", "-h", "/etc"]
EOY
phase_running() { [ "$("${K[@]}" get pod dbg -o jsonpath='{.status.phase}' 2>/dev/null)" = Running ]; }
wait_until phase_running
"${K[@]}" debug pod/dbg --profile=baseline --image="$IMAGE" --attach=false -q -- sh -c 'echo ephemeral-hello; sleep 300'
DBG=$("${K[@]}" get pod dbg -o jsonpath='{.spec.ephemeralContainers[0].name}')
[ -n "$DBG" ]
eph_running() {
  local entry
  entry=$("${K[@]}" get pod dbg -o jsonpath='{.status.ephemeralContainerStatuses[0]}' 2>/dev/null)
  [[ "$entry" == *"$DBG"* && "$entry" == *'"running"'* ]]
}
wait_until eph_running
logs_ok() { "${K[@]}" logs dbg -c "$DBG" 2>/dev/null | grep -q ephemeral-hello; }
wait_until logs_ok
out=$("${K[@]}" exec dbg -c "$DBG" -- echo ephemeral-exec)
[ "$out" = ephemeral-exec ]
POD_IP=$("${K[@]}" get pod dbg -o jsonpath='{.status.podIP}')
[ -n "$POD_IP" ]
EXPECT=$("${K[@]}" exec dbg -c c -- cat /etc/hostname)
out=$("${K[@]}" exec dbg -c "$DBG" -- wget -qO- -T 5 "http://$POD_IP:8080/hostname")
[ "$out" = "$EXPECT" ]
echo "Passed kubectl debug on the native control plane: running once, logs and exec by name, pod workload reachable"
"${K[@]}" debug pod/dbg --profile=baseline --image="$IMAGE" --attach=false -q --target=c -- sleep 1
eph_rejected() {
  local entry
  entry=$("${K[@]}" get pod dbg -o jsonpath='{.status.ephemeralContainerStatuses[1]}' 2>/dev/null)
  [[ "$entry" == *CreateContainerConfigError* && "$entry" == *targetContainerName* ]]
}
wait_until eph_rejected
[ "$("${K[@]}" get pod dbg -o jsonpath='{.status.phase}')" = Running ]
echo "Passed rejection of targetContainerName with the pod left running"
