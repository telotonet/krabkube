#!/bin/bash
set -euo pipefail
cd "$(dirname "$0")"
KRAB=${KRAB:?path to krab binary}
IMAGE=${K3S_IMAGE:-rancher/k3s:latest}
BB=${BENCH_IMAGE:-public.ecr.aws/docker/library/busybox@sha256:5b0da975d434fb4475a57a353c505122dffbe8b066b7414a3a4391e20bc41028}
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

AGENT_KUBECONFIG="$TMP/kubeconfig"
AGENT_EXTRA=()
if [ -n "${NODEAUTH:-}" ]; then
  openssl ecparam -name prime256v1 -genkey -noout -out "$TMP/node.key" 2>/dev/null
  openssl req -new -key "$TMP/node.key" -subj "/O=system:nodes/CN=system:node:krab-agent-bench" -out "$TMP/node.csr"
  kci apply -f - >/dev/null <<EOY
apiVersion: certificates.k8s.io/v1
kind: CertificateSigningRequest
metadata: {name: krab-node-client}
spec:
  request: $(base64 -w0 < "$TMP/node.csr")
  signerName: kubernetes.io/kube-apiserver-client-kubelet
  usages: [digital signature, key encipherment, client auth]
EOY
  kc certificate approve krab-node-client >/dev/null
  until [ -n "$(kc get csr krab-node-client -o jsonpath='{.status.certificate}')" ]; do sleep 1; done
  kc get csr krab-node-client -o jsonpath='{.status.certificate}' | base64 -d > "$TMP/node.crt"
  docker cp krab-k3s-server:/var/lib/rancher/k3s/server/tls/client-ca.crt "$TMP/client-ca.crt" >/dev/null
  sed -e "s#client-certificate-data: .*#client-certificate-data: $(base64 -w0 < "$TMP/node.crt")#" -e "s#client-key-data: .*#client-key-data: $(base64 -w0 < "$TMP/node.key")#" "$TMP/kubeconfig" > "$TMP/kubeconfig-node"
  chmod 600 "$TMP/kubeconfig-node"
  AGENT_KUBECONFIG="$TMP/kubeconfig-node"
  AGENT_EXTRA=(--client-ca "$TMP/client-ca.crt")
  echo "node cert: $(openssl x509 -in "$TMP/node.crt" -noout -subject)"
  echo "node may list secrets: $(sed 's#:16401#:6443#' "$AGENT_KUBECONFIG" | docker exec -i krab-k3s-server kubectl --kubeconfig=/dev/stdin get secrets -A 2>&1 | head -c 120)"
fi

for run in $(seq 1 "$RUNS"); do
  "$KRAB" agent --kubeconfig "$AGENT_KUBECONFIG" "${AGENT_EXTRA[@]}" --node-name krab-agent-bench --node-ip "$NODE_IP" --runtime docker --network krab-agent-bench-net --volume-root "$TMP/volumes" --serving-dir "$TMP/serving" > "$TMP/agent.log" 2>&1 &
  APID=$!
  (for _ in $(seq 90); do kc get csr -o name 2>/dev/null | xargs -r -n1 docker exec krab-k3s-server kubectl certificate approve >/dev/null 2>&1; sleep 2; done) &
  APPROVER=$!
  until kc get node krab-agent-bench 2>/dev/null | grep -q ' Ready'; do sleep 1; done
  sleep "$SETTLE"
  idle=$(rss VmRSS "$APID"); idle_hwm=$(rss VmHWM "$APID")
  kc create deployment bb --image="$BB" --replicas=2 -- sleep 3600 >/dev/null
  kc rollout status deployment/bb --timeout=180s >/dev/null
  if [ -n "${SOAK:-}" ]; then
    end=$((SECONDS + SOAK)); n=0
    while [ "$SECONDS" -lt "$end" ]; do
      sleep 60; n=$((n + 1))
      if [ $((n % ${SOAK_CHURN:-10})) -eq 0 ]; then
        kc rollout restart deployment/bb >/dev/null || true
        kc rollout status deployment/bb --timeout=180s >/dev/null || true
      fi
      echo "soak $n rss=$(rss VmRSS "$APID") hwm=$(rss VmHWM "$APID")" >> "$OUT.soak"
    done
  fi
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
    summary=$(kc get --raw /api/v1/nodes/krab-agent-bench/proxy/stats/summary)
    echo "E2E summary node fs: $(echo "$summary" | grep -o '"fs":{[^}]*}' | head -1)"
    echo "$summary" | grep -q '"capacityBytes"' || { echo "stats/summary has no node filesystem section"; exit 1; }
    kc create configmap cfg --from-literal=greeting=hello-cm >/dev/null
    kc create secret generic sec --from-literal=pw=s3cret >/dev/null
    kci apply -f - >/dev/null <<EOY
apiVersion: v1
kind: Pod
metadata:
  name: refs
spec:
  containers:
  - name: c
    image: $BB
    command: ["sleep", "3600"]
    env:
    - name: GREETING
      valueFrom: {configMapKeyRef: {name: cfg, key: greeting}}
    - name: PW
      valueFrom: {secretKeyRef: {name: sec, key: pw}}
    volumeMounts:
    - {name: cfgv, mountPath: /cfg}
    - {name: secv, mountPath: /sec}
  volumes:
  - {name: cfgv, configMap: {name: cfg}}
  - {name: secv, secret: {secretName: sec}}
EOY
    kc wait --for=condition=Ready pod/refs --timeout=120s >/dev/null
    echo "E2E env: $(kc exec refs -- sh -c 'echo $GREETING/$PW')"
    echo "E2E volumes: $(kc exec refs -- sh -c 'cat /cfg/greeting; echo -n " "; cat /sec/pw')"
    SA=/var/run/secrets/kubernetes.io/serviceaccount
    echo "E2E sa files: $(kc exec refs -- ls $SA | tr '\n' ' ') token bytes: $(kc exec refs -- cat $SA/token | wc -c) ns: $(kc exec refs -- cat $SA/namespace)"
    tok=$(kc exec refs -- cat $SA/token)
    echo "E2E sa identity: $(docker exec krab-k3s-server kubectl --kubeconfig=/dev/null --server=https://127.0.0.1:6443 --insecure-skip-tls-verify --token="$tok" auth whoami -o jsonpath='{.status.userInfo.username}' 2>&1 | tail -1)"
    kci apply -f - >/dev/null <<EOY
apiVersion: v1
kind: Pod
metadata:
  name: probe
spec:
  containers:
  - name: c
    image: $BB
    command: ["sh", "-c", "touch /tmp/healthy; sleep 6; rm /tmp/healthy; sleep 3600"]
    livenessProbe: {exec: {command: ["cat", "/tmp/healthy"]}, initialDelaySeconds: 1, periodSeconds: 2, failureThreshold: 1}
---
apiVersion: v1
kind: Pod
metadata:
  name: notready
spec:
  containers:
  - name: c
    image: $BB
    command: ["sleep", "3600"]
    readinessProbe: {exec: {command: ["cat", "/tmp/never"]}, periodSeconds: 2}
EOY
    for _ in $(seq 60); do
      r=$(kc get pod probe -o jsonpath='{.status.containerStatuses[0].restartCount}' 2>/dev/null)
      [ "${r:-0}" -ge 1 ] && break
      sleep 2
    done
    echo "E2E liveness restarts: ${r:-0}"
    sleep 6
    echo "E2E readiness: phase=$(kc get pod notready -o jsonpath='{.status.phase}') ready=$(kc get pod notready -o jsonpath='{.status.conditions[?(@.type=="Ready")].status}')"
    kc delete pod refs logger probe notready --wait=false >/dev/null
    kc delete configmap cfg >/dev/null
    kc delete secret sec >/dev/null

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
