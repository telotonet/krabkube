#!/usr/bin/env bash
set -euo pipefail
BIN=${1:?usage: rss.sh /path/to/krab [pods=20] [port=16443]}
PODS=${2:-20}
PORT=${3:-16443}
IMAGE=${BENCH_IMAGE:-ghcr.io/telotonet/krab-busybox:1.37}
source "$(dirname "$0")/ghcr-cred.sh"
URL=http://127.0.0.1:$PORT
K="kubectl --server=$URL"
D=$(mktemp -d)
status() { awk -v k="$2" '$1==k":"{print $2}' /proc/$1/status; }
mib() { awk -v v="$1" 'BEGIN{printf "%.1f", v/1024}'; }
cleanup() {
  [ -n "${WPID:-}" ] && kill "$WPID" 2>/dev/null || true
  [ -n "${KPID:-}" ] && kill "$KPID" 2>/dev/null || true
  sleep 1
  docker ps -aq --filter label=krab.io/managed=true | xargs -r docker rm -f >/dev/null 2>&1 || true
  docker network rm krab >/dev/null 2>&1 || true
  rm -rf "$D"
}
trap cleanup EXIT
"$BIN" serve --listen 127.0.0.1:$PORT --insecure-http --poll-secs 2 --data-dir "$D" --volume-root "$D/vol" ${KRAB_EXTRA:-} >"$D/log" 2>&1 &
KPID=$!
sleep 6
IDLE=$(status $KPID VmRSS)
FOREIGN=$($K get pods -A --no-headers | wc -l)
bench_cred "$K" default
cat <<YAML | $K apply -f - >/dev/null
apiVersion: apps/v1
kind: Deployment
metadata: {name: bench, namespace: default}
spec:
  replicas: $PODS
  selector: {matchLabels: {app: bench}}
  template:
    metadata: {labels: {app: bench}}
    spec:
      imagePullSecrets: [{name: krab-bench-registry}]
      containers:
      - {name: c, image: "$IMAGE", command: [sleep, "3600"]}
YAML
for _ in $(seq 1 90); do
  R=$($K get deploy bench -o jsonpath='{.status.readyReplicas}' 2>/dev/null || true)
  [ "${R:-0}" = "$PODS" ] && break
  sleep 2
done
sleep 4
WITHPODS=$(status $KPID VmRSS)
$K get pods -w >/dev/null 2>&1 &
WPID=$!
START=$(date +%s)
for _ in $(seq 1 500); do
  curl -s "$URL/api/v1/pods" >/dev/null
  curl -s -H 'Accept: application/json;as=Table;g=meta.k8s.io;v=v1' "$URL/api/v1/pods" >/dev/null
done
ELAPSED=$(( $(date +%s) - START ))
LOADPEAK=$(status $KPID VmHWM)
sleep 10
AFTER=$(status $KPID VmRSS)
BINSIZE=$(stat -c %s "$BIN" 2>/dev/null || stat -f %z "$BIN")
echo "| commit | binary MiB | idle RSS MiB | +$PODS managed pods RSS MiB | peak under load MiB | after load RSS MiB | 1000 req s | pods visible |"
echo "|---|---|---|---|---|---|---|---|"
echo "| ${GIT_REV:-local} | $(awk -v v=$BINSIZE 'BEGIN{printf "%.2f", v/1048576}') | $(mib $IDLE) | $(mib $WITHPODS) | $(mib $LOADPEAK) | $(mib $AFTER) | $ELAPSED | $FOREIGN foreign + $PODS |"
