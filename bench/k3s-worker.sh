#!/bin/bash
set -euo pipefail
cd "$(dirname "$0")"
OUT=${OUT:-$PWD/k3s-worker-samples.jsonl}
IMAGE=${K3S_IMAGE:-rancher/k3s:latest}
BB=${BENCH_IMAGE:-public.ecr.aws/docker/library/busybox@sha256:5b0da975d434fb4475a57a353c505122dffbe8b066b7414a3a4391e20bc41028}
SETTLE=${SETTLE:-60}
RUNS=${RUNS:-3}
TOKEN=$(openssl rand -hex 16)
kc() { docker exec krab-k3s-server kubectl "$@"; }

cleanup() {
  docker rm -f krab-k3s-agent krab-k3s-server >/dev/null 2>&1 || true
  docker network rm krab-k3s-net >/dev/null 2>&1 || true
}
trap cleanup EXIT
cleanup
: > "$OUT"
docker network create krab-k3s-net >/dev/null
docker run -d --name krab-k3s-server --privileged --network krab-k3s-net -p 127.0.0.1:16401:6443 --label krab.io/bench=1 -e K3S_TOKEN="$TOKEN" "$IMAGE" server --disable=traefik --disable=servicelb --disable=metrics-server --disable=local-storage --disable=coredns --disable-agent --write-kubeconfig-mode=644 >/dev/null
until kc get --raw /readyz >/dev/null 2>&1; do sleep 2; done

for run in $(seq 1 "$RUNS"); do
  node=bench$run
  docker run -d --name krab-k3s-agent --privileged --network krab-k3s-net --label krab.io/bench=1 -e K3S_TOKEN="$TOKEN" -e K3S_URL=https://krab-k3s-server:6443 "$IMAGE" agent --node-name $node >/dev/null
  until kc get node $node 2>/dev/null | grep -q ' Ready'; do sleep 2; done
  sleep "$SETTLE"
  python3 k3s-worker-sample.py sample krab-k3s-agent 0 "$run" >> "$OUT"
  kc create deployment bb --image="$BB" --replicas=5 -- sleep 3600 >/dev/null
  for n in 5 20; do
    kc scale deployment bb --replicas=$n >/dev/null
    kc rollout status deployment/bb --timeout=300s >/dev/null
    sleep "$SETTLE"
    python3 k3s-worker-sample.py sample krab-k3s-agent $n "$run" >> "$OUT"
  done
  kc delete deployment bb >/dev/null
  docker rm -f krab-k3s-agent >/dev/null
  kc delete node $node >/dev/null
done
python3 k3s-worker-sample.py summary "$OUT"
