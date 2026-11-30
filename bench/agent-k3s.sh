#!/bin/bash
set -euo pipefail
cd "$(dirname "$0")"
KRAB=${KRAB:?path to krab binary}
IMAGE=${K3S_IMAGE:-rancher/k3s:latest}
BB=${BENCH_IMAGE:-busybox:1.37}
PODS=${PODS:-20}
RUNS=${RUNS:-3}
SETTLE=${SETTLE:-20}
OUT=${OUT:-$PWD/agent-k3s-samples.txt}
NODE_IP=${NODE_IP:-$(hostname -I | awk '{print $1}')}
TMP=$(mktemp -d)
chmod 700 "$TMP"
TOKEN=$(openssl rand -hex 16)
kc() { docker exec krab-k3s-server kubectl "$@"; }
kci() { docker exec -i krab-k3s-server kubectl "$@"; }
rss() { awk -v k="$1" '$1==k":"{print $2}' /proc/"$2"/status; }

cleanup() {
  [ -n "${APID:-}" ] && kill "$APID" 2>/dev/null || true
  sleep 1
  docker rm -f krab-k3s-server >/dev/null 2>&1 || true
  docker network rm krab-k3s-net krab-agent-bench-net >/dev/null 2>&1 || true
  docker ps -aq --filter label=krab.io/managed=true --filter label=krab.io/node=krab-agent-bench | xargs -r docker rm -f >/dev/null 2>&1 || true
  rm -rf "$TMP"
}
trap cleanup EXIT
cleanup
mkdir -p "$TMP"
chmod 700 "$TMP"
: > "$OUT"
docker network create krab-k3s-net >/dev/null
docker run -d --name krab-k3s-server --privileged --network krab-k3s-net -p 127.0.0.1:16401:6443 --label krab.io/bench=1 -e K3S_TOKEN="$TOKEN" "$IMAGE" server --disable=traefik --disable=servicelb --disable=metrics-server --disable=local-storage --disable=coredns --disable-agent --egress-selector-mode=disabled --write-kubeconfig-mode=644 >/dev/null
until kc get --raw /readyz >/dev/null 2>&1; do sleep 2; done
docker cp krab-k3s-server:/etc/rancher/k3s/k3s.yaml "$TMP/kubeconfig" >/dev/null
chmod 600 "$TMP/kubeconfig"
sed -i 's#https://127.0.0.1:6443#https://127.0.0.1:16401#' "$TMP/kubeconfig"

for run in $(seq 1 "$RUNS"); do
  "$KRAB" agent --kubeconfig "$TMP/kubeconfig" --node-name krab-agent-bench --node-ip "$NODE_IP" --runtime docker --network krab-agent-bench-net --volume-root "$TMP/volumes" --serving-dir "$TMP/serving" > "$TMP/agent.log" 2>&1 &
  APID=$!
  (for _ in $(seq 90); do kc get csr -o name 2>/dev/null | xargs -r -n1 docker exec krab-k3s-server kubectl certificate approve >/dev/null 2>&1; sleep 2; done) &
  APPROVER=$!
  until kc get node krab-agent-bench 2>/dev/null | grep -q ' Ready'; do sleep 1; done
  sleep "$SETTLE"
  idle=$(rss VmRSS "$APID"); idle_hwm=$(rss VmHWM "$APID")
  kc create deployment bb --image="$BB" --replicas=2 -- sleep 3600 >/dev/null
  kc rollout status deployment/bb --timeout=180s >/dev/null
  if [ "$run" = 1 ]; then
    kc get pods -o wide
    kc get node krab-agent-bench -o wide
    kc describe pod -l app=bb | grep -A12 '^Events' | head -16
    kc get lease -n kube-node-lease
  fi
  if [ "$run" = 1 ] && [ -n "${E2E:-}" ]; then
    until grep -q "certificate installed" "$TMP/agent.log"; do sleep 1; done
    kc run logger --image="$BB" --restart=Never -- sh -c 'echo logline-1; sleep 3600' >/dev/null
    kc create deployment web --image="$BB" --port=8080 -- httpd -f -p 8080 -h /etc >/dev/null
    kc wait --for=condition=Ready pod/logger --timeout=120s
    kc rollout status deployment/web --timeout=120s >/dev/null
    pod=$(kc get pod -l app=bb -o name | head -1)
    echo "E2E logs: $(kc logs logger)"
    echo "E2E exec: $(kc exec "$pod" -- echo exec-ok)"
    kc exec "$pod" -- sh -c 'exit 3' || echo "E2E exec exit code: $?"
    echo "E2E exec stdin: $(echo stdin-ok | kci exec -i "$pod" -- cat)"
    echo "E2E port-forward: $(docker exec krab-k3s-server sh -c 'kubectl port-forward deployment/web 18080:8080 >/dev/null 2>&1 & sleep 4; wget -qO- http://127.0.0.1:18080/hostname; kill %1' | head -c 80)"
    echo "E2E metrics: $(kc get --raw /api/v1/nodes/krab-agent-bench/proxy/metrics/resource | grep -c container_memory_working_set_bytes) container series"
    kc get --raw /api/v1/nodes/krab-agent-bench/proxy/stats/summary | head -c 300; echo
    kc delete pod logger --wait=false >/dev/null
    kc delete deployment web --wait=false >/dev/null
  fi
  kc scale deployment bb --replicas="$PODS" >/dev/null
  kc rollout status deployment/bb --timeout=300s >/dev/null
  sleep "$SETTLE"
  full=$(rss VmRSS "$APID"); full_hwm=$(rss VmHWM "$APID")
  echo "run=$run idle_rss_kb=$idle idle_hwm_kb=$idle_hwm pods=$PODS rss_kb=$full hwm_kb=$full_hwm" | tee -a "$OUT"
  kc delete deployment bb --wait=true >/dev/null
  for i in $(seq 1 60); do
    n=$(docker ps -aq --filter label=krab.io/node=krab-agent-bench | wc -l)
    [ "$n" = 0 ] && break
    sleep 1
  done
  echo "leftover containers after delete: $n"
  kill "$APID" "$APPROVER" 2>/dev/null; wait "$APID" 2>/dev/null || true
  APID=
  kc delete node krab-agent-bench >/dev/null
done
