#!/bin/bash
set -euo pipefail
cd "$(dirname "$0")"
KRAB=${KRAB:?path to krab binary}
YOUKI=${YOUKI:?path to youki binary}
IMAGE=${K3S_IMAGE:-rancher/k3s:v1.34.1-k3s1}
JOIN_ARGS=""
[[ "${JOIN:-0}" == 1 ]] && JOIN_ARGS="--kube-apiserver-arg=enable-bootstrap-token-auth=true"
[[ "${TOP:-0}" == 1 ]] && JOIN_ARGS="$JOIN_ARGS --kube-apiserver-arg=enable-aggregator-routing=true"
BB=${BENCH_IMAGE:-public.ecr.aws/docker/library/busybox@sha256:5b0da975d434fb4475a57a353c505122dffbe8b066b7414a3a4391e20bc41028}
KEEP=${KEEP:-}
RSS_PODS=${RSS_PODS:-0}
NODEAUTH=${NODEAUTH:-0}
JOIN=${JOIN:-0}
TOP=${TOP:-0}
HA=${HA:-0}
CSI_BENCH=${CSI_BENCH:-}
REGISTRY_BENCH=${REGISTRY_BENCH:-}
PCR_BENCH=${PCR_BENCH:-0}
DUAL6=${DUAL6:-0}
[[ "$RSS_PODS" =~ ^(0|[1-9][0-9]?)$ ]]
if [[ "$DUAL6" != [01] ]]; then echo "DUAL6 must be 0 or 1" >&2; exit 1; fi
if [[ "$DUAL6" == 1 && ( "$JOIN" == 1 || "$TOP" == 1 || "$HA" == 1 || "$NODEAUTH" == 1 || -n "$CSI_BENCH" || -n "$REGISTRY_BENCH" || "$PCR_BENCH" == 1 || "$RSS_PODS" != 0 || "${SECURITY_CASES:-0}" == 1 ) ]]; then
  echo "DUAL6 runs standalone on plain kubeconfig credentials" >&2
  exit 1
fi
SERVER=krab-net-server-$$
NETWORK=krab-net-test-$$
NODE=krab-net-node-$$
PROM=${NODE}-prometheus
HAP=krab-net-ha-$$
S2=${SERVER}-2
S3=${SERVER}-3
ENDPOINT=$SERVER
HAPROXY_IMAGE=${HAPROXY_IMAGE:-haproxy:3.0-alpine}
TMP=$(mktemp -d)
chmod 700 "$TMP"
TOKEN=$(openssl rand -hex 16)
KUBECTL_SERVER=$SERVER
kube_args=()
kc() { docker exec "$KUBECTL_SERVER" kubectl "${kube_args[@]}" "$@"; }
kci() { docker exec -i "$KUBECTL_SERVER" kubectl "${kube_args[@]}" "$@"; }
rss() {
  local pid=1
  if [[ ( -n "$CSI_BENCH" || "$PCR_BENCH" == 1 ) && "$1" == "${NODE}-a" ]]; then
    pid=$(docker exec "$1" cat /data/agent-fixture.pid)
  fi
  docker exec "$1" awk '$1 == "VmRSS:" { print $2 }' "/proc/$pid/status"
}
record_rss() {
  local phase=$1 limit=$2 value
  value=$(rss "${NODE}-a")
  [[ "$value" =~ ^[1-9][0-9]*$ ]]
  printf 'RSS node-a %s: %s KiB\n' "$phase" "$value"
  printf 'NODE node-a %s: memory.current %s KiB, anon %s KiB\n' "$phase" "$(docker exec "${NODE}-a" awk '{print int($1/1024)}' /sys/fs/cgroup/memory.current)" "$(docker exec "${NODE}-a" awk '$1 == "anon" {print int($2/1024)}' /sys/fs/cgroup/memory.stat)"
  if (( value > limit )); then
    echo "RSS budget exceeded for $phase ($limit KiB)" >&2
    return 1
  fi
}

cleanup() {
  local status=$? n
  if (( status != 0 )); then
    for n in a b off; do
      if docker inspect --type container "${NODE}-$n" >/dev/null 2>&1; then
        echo "node-$n agent log" >&2
        docker logs --tail 40 "${NODE}-$n" >&2 || true
      fi
    done
    if [[ "$CSI_BENCH" == mounted ]]; then
      docker exec "${NODE}-a" cat /data/csi-fixture/driver.log >&2 || true
      kc get pvc,pv,pods -o wide >&2 || true
      kc get events --sort-by .metadata.creationTimestamp | tail -25 >&2 || true
      for pod in csi-rw csi-ro; do
        kc logs "$pod" --tail=20 >&2 || true
      done
      docker exec "${NODE}-a" sh -ec '
        for log in /data/native/logs/*csi*.log; do
          [ -f "$log" ] || continue
          echo "$log"
          tail -10 "$log"
        done
      ' >&2 || true
    fi
    if docker inspect --type container "$HAP" >/dev/null 2>&1; then
      echo "haproxy log" >&2
      docker logs --tail 40 "$HAP" >&2 || true
    fi
    if [[ "$TOP" == 1 ]]; then
      docker logs --tail 40 "$PROM" >&2 || true
    fi
    if [[ -n "$REGISTRY_BENCH" ]] && docker inspect --type container "${REG:-none}" >/dev/null 2>&1; then
      echo "registry log" >&2
      docker logs --tail 30 "$REG" >&2 || true
      docker logs --tail 30 "${REG_BEARER:-none}" >&2 || true
      kc get pods -o wide >&2 || true
      kc get events --sort-by .metadata.creationTimestamp | tail -20 >&2 || true
    fi
  fi
  [ -n "${APPROVER:-}" ] && kill "$APPROVER" 2>/dev/null || true
  [ -n "$KEEP" ] && return 0
  if [[ -n "$REGISTRY_BENCH" ]]; then
    docker rm -fv "${REG_BEARER:-none}" "${REG:-none}" >/dev/null 2>&1 || true
  fi
  docker rm -fv "${NODE}-a" "${NODE}-b" "${NODE}-off" "$S2" "$S3" "$HAP" "$PROM" "$SERVER" >/dev/null 2>&1 || true
  docker volume rm ${NODE}-a-data ${NODE}-b-data >/dev/null 2>&1 || true
  docker network rm $NETWORK >/dev/null 2>&1 || true
  rm -rf "$TMP"
}
trap cleanup EXIT
trap 'exit 130' INT TERM HUP
mkdir -p "$TMP"
chmod 700 "$TMP"

csi_packages=
[[ "$CSI_BENCH" == mounted ]] && csi_packages="mount umount"
docker build -q -t krab-node:dev - >/dev/null <<EOD
FROM alpine:latest
RUN apk add --no-cache nftables iproute2 wireguard-tools conntrack-tools ca-certificates busybox-extras $csi_packages
EOD
net_args=()
[[ "$TOP" == 1 ]] && net_args=(--subnet 172.31.77.0/24)
[[ -n "$REGISTRY_BENCH" && "$TOP" != 1 ]] && net_args=(--subnet 172.31.60.0/24)
docker network create "${net_args[@]}" $NETWORK >/dev/null
server_args=(--disable=traefik --disable=servicelb --disable=metrics-server --disable=local-storage --disable=coredns --disable-agent --egress-selector-mode=disabled --tls-san "$SERVER" --write-kubeconfig-mode=600)
if [[ "$HA" == 1 ]]; then
  server_args+=(--tls-san "$HAP")
fi
[[ -n "$JOIN_ARGS" ]] && server_args+=($JOIN_ARGS)
if [[ "$DUAL6" == 1 ]]; then
  server_args+=(--cluster-cidr=10.42.0.0/16,fd00:10:244::/63 --service-cidr=10.43.0.0/16,fd00:10:96::/112)
fi
[[ -n "${K3S_EXTRA:-}" ]] && server_args+=($K3S_EXTRA)
server_cmd=(server "${server_args[@]}")
if [[ "$HA" == 1 ]]; then
  server_cmd+=(--cluster-init)
fi
docker run -d --name $SERVER --privileged --network $NETWORK --label krab.io/bench=1 -e K3S_TOKEN="$TOKEN" "$IMAGE" "${server_cmd[@]}" >/dev/null
wait_until() {
  local deadline=$((SECONDS + 120))
  until "$@"; do
    if [ "$SECONDS" -ge "$deadline" ]; then
      echo "Timed out waiting for $*" >&2
      return 1
    fi
    sleep 2
  done
}
server_ready() { kc get --raw /readyz >/dev/null 2>&1; }
wait_until server_ready
API_IP=$(docker inspect "$SERVER" -f "{{(index .NetworkSettings.Networks \"$NETWORK\").IPAddress}}")
[ -n "$API_IP" ]
CP_IPS="$API_IP"
if [[ "$HA" == 1 ]]; then
  server_on() { docker exec "$1" kubectl get --raw /readyz >/dev/null 2>&1; }
  ha_ready() { docker exec "$S3" kubectl --server="https://$HAP:6443" get --raw /readyz >/dev/null 2>&1; }
  for s in $S2 $S3; do
    docker run -d --name "$s" --privileged --network $NETWORK --label krab.io/bench=1 -e K3S_TOKEN="$TOKEN" "$IMAGE" server --server "https://$SERVER:6443" "${server_args[@]}" >/dev/null
    ip=$(docker inspect "$s" -f "{{(index .NetworkSettings.Networks \"$NETWORK\").IPAddress}}")
    [ -n "$ip" ]
    CP_IPS="$CP_IPS $ip"
    wait_until server_on "$s"
  done
  cat >"$TMP/haproxy.cfg" <<EOH
global
    log stdout format raw local0 warning
defaults
    mode tcp
    timeout connect 5s
    timeout client 30m
    timeout server 30m
    timeout check 3s
frontend apiserver
    bind :6443
    default_backend apiservers
backend apiservers
    option tcp-check
    server s1 $SERVER:6443 check inter 2s fall 3 rise 2
    server s2 $S2:6443 check inter 2s fall 3 rise 2
    server s3 $S3:6443 check inter 2s fall 3 rise 2
EOH
  docker run -d --name $HAP --network $NETWORK --label krab.io/bench=1 -v "$TMP/haproxy.cfg:/usr/local/etc/haproxy/haproxy.cfg:ro" "$HAPROXY_IMAGE" >/dev/null
  ip=$(docker inspect $HAP -f "{{(index .NetworkSettings.Networks \"$NETWORK\").IPAddress}}")
  [ -n "$ip" ]
  CP_IPS="$CP_IPS $ip"
  wait_until server_ready
  wait_until ha_ready
  ENDPOINT=$HAP
  echo "Passed embedded etcd HA control plane with HAProxy endpoint"
fi
control_args=()
for ip in $CP_IPS; do
  control_args+=(--native-allow-cidr "$ip/32")
done
docker cp $SERVER:/etc/rancher/k3s/k3s.yaml "$TMP/kubeconfig" >/dev/null
sed "s#https://127.0.0.1:6443#https://$ENDPOINT:6443#" "$TMP/kubeconfig" > "$TMP/config"
mv "$TMP/config" "$TMP/kubeconfig"
chmod 600 "$TMP/kubeconfig"

(
  while true; do
    while read -r csr signer; do
      case "$csr:$signer" in
        csr-krab-node-a-*:kubernetes.io/kubelet-serving|csr-krab-node-b-*:kubernetes.io/kubelet-serving)
          kc certificate approve "$csr" >/dev/null 2>&1 || true
          ;;
      esac
    done < <(kc get csr --no-headers -o 'custom-columns=NAME:.metadata.name,SIGNER:.spec.signerName' 2>/dev/null)
    sleep 2
  done
) &
APPROVER=$!

if [[ "$JOIN" == 1 ]]; then
  JOIN_ID=$(openssl rand -hex 3)
  JOIN_SECRET=$(openssl rand -hex 8)
  kci apply -f - >/dev/null <<EOY
apiVersion: v1
kind: Secret
type: bootstrap.kubernetes.io/token
metadata: {name: bootstrap-token-$JOIN_ID, namespace: kube-system}
stringData:
  token-id: "$JOIN_ID"
  token-secret: "$JOIN_SECRET"
  usage-bootstrap-authentication: "true"
  usage-bootstrap-signing: "true"
  auth-extra-groups: system:bootstrappers:krab
---
apiVersion: rbac.authorization.k8s.io/v1
kind: ClusterRoleBinding
metadata: {name: krab-bootstrap-create}
roleRef: {apiGroup: rbac.authorization.k8s.io, kind: ClusterRole, name: system:node-bootstrapper}
subjects: [{apiGroup: rbac.authorization.k8s.io, kind: Group, name: "system:bootstrappers:krab"}]
---
apiVersion: rbac.authorization.k8s.io/v1
kind: ClusterRoleBinding
metadata: {name: krab-bootstrap-approve}
roleRef: {apiGroup: rbac.authorization.k8s.io, kind: ClusterRole, name: "system:certificates.k8s.io:certificatesigningrequests:nodeclient"}
subjects: [{apiGroup: rbac.authorization.k8s.io, kind: Group, name: "system:bootstrappers:krab"}]
---
apiVersion: rbac.authorization.k8s.io/v1
kind: ClusterRoleBinding
metadata: {name: krab-node-renew}
roleRef: {apiGroup: rbac.authorization.k8s.io, kind: ClusterRole, name: "system:certificates.k8s.io:certificatesigningrequests:selfnodeclient"}
subjects: [{apiGroup: rbac.authorization.k8s.io, kind: Group, name: "system:nodes"}]
EOY
  docker cp "$SERVER:/var/lib/rancher/k3s/server/tls/server-ca.crt" "$TMP/server-ca.crt" >/dev/null
  JOIN_HASH=$(openssl x509 -in "$TMP/server-ca.crt" -pubkey -noout | openssl pkey -pubin -outform der | openssl dgst -sha256 | awk '{print $NF}')
  [[ ${#JOIN_HASH} == 64 ]]
fi

certificate_ready() { [[ -n "$(kc get csr "$1" -o jsonpath='{.status.certificate}')" ]]; }
node_credentials() {
  local node=$1 cfg=$2 request csr
  csr="krab-client-$node"
  mkdir -m 700 "$cfg"
  openssl ecparam -name prime256v1 -genkey -noout -out "$cfg/node.key"
  request=$(openssl req -new -key "$cfg/node.key" -subj "/O=system:nodes/CN=system:node:$node" | openssl base64 -A)
  kci create -f - >/dev/null <<EOY
apiVersion: certificates.k8s.io/v1
kind: CertificateSigningRequest
metadata: {name: $csr}
spec:
  request: $request
  signerName: kubernetes.io/kube-apiserver-client-kubelet
  usages: [digital signature, key encipherment, client auth]
EOY
  kc certificate approve "$csr" >/dev/null
  wait_until certificate_ready "$csr"
  kc get csr "$csr" -o jsonpath='{.status.certificate}' > "$cfg/cert.b64"
  openssl base64 -A -in "$cfg/node.key" > "$cfg/key.b64"
  awk -v cert="$cfg/cert.b64" -v key="$cfg/key.b64" '
    /client-certificate-data:/ { getline value < cert; $0 = "    client-certificate-data: " value }
    /client-key-data:/ { getline value < key; $0 = "    client-key-data: " value }
    { print }
  ' "$TMP/kubeconfig" > "$cfg/kubeconfig"
  chmod 600 "$cfg/kubeconfig"
  rm "$cfg"/{node.key,cert.b64,key.b64}
  docker cp "$SERVER:/var/lib/rancher/k3s/server/tls/client-ca.crt" "$cfg/client-ca.crt" >/dev/null
}

if [[ "$NODEAUTH" == 1 || "$JOIN" == 1 ]]; then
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
subjects:
- {apiGroup: rbac.authorization.k8s.io, kind: User, name: "system:node:node-a"}
- {apiGroup: rbac.authorization.k8s.io, kind: User, name: "system:node:node-b"}
EOY
fi

if [[ -n "$REGISTRY_BENCH" ]]; then
  source ./registry-pull.sh
  setup_registry
fi

for n in a b; do
  cfg="$TMP"
  auth_args=()
  mode_args=(--kubeconfig /cfg/kubeconfig)
  if [[ "$JOIN" == 1 ]]; then
    cfg="$TMP/node-$n"
    mkdir -m 700 "$cfg"
    printf '%s.%s' "$JOIN_ID" "$JOIN_SECRET" > "$cfg/token"
    chmod 644 "$cfg/token"
    docker cp "$SERVER:/var/lib/rancher/k3s/server/tls/client-ca.crt" "$cfg/client-ca.crt" >/dev/null
    auth_args=(--client-ca /cfg/client-ca.crt)
    mode_args=(join --server "https://$ENDPOINT:6443" --token-file /cfg/token --ca-hash "sha256:$JOIN_HASH" --data-dir /data/agent)
  elif [[ "$NODEAUTH" == 1 ]]; then
    cfg="$TMP/node-$n"
    node_credentials "node-$n" "$cfg"
    auth_args=(--client-ca /cfg/client-ca.crt)
  fi
  top_args=()
  if [[ "$TOP" == 1 ]]; then
    for ip in $CP_IPS; do
      top_args+=(--native-trust-cidr "$ip/32")
    done
    top_args+=(--native-pod-host-port 10250 --native-allow-cidr 172.31.77.3/32 --native-allow-cidr 172.31.77.4/32)
  fi
  csi_mount=()
  csi_args=()
  dual6_args=()
  if [[ "$DUAL6" == 1 ]]; then
    dual6_args=(--native-pod6-cidr auto --cluster-cidr6 fd00:10:244::/63 --network-policy)
  fi
  if [[ "$CSI_BENCH" == mounted && "$n" == a ]]; then
    csi_mount=(-v "${CSI_DRIVER_BINARY:?path to CSI hostpathplugin}:/usr/local/bin/hostpathplugin:ro")
    csi_args=(--csi-driver hostpath.csi.k8s.io --csi-socket /data/csi-fixture/driver.sock)
  fi
  reg_mount=()
  if [[ -n "$REGISTRY_BENCH" && "$n" == a ]]; then
    reg_mount=(-v "$TMP/reg-ca.pem:/data/reg-ca.pem:ro")
  fi
  agent_entry='mkdir /sys/fs/cgroup/agent; echo "$$" > /sys/fs/cgroup/agent/cgroup.procs; exec "$@"'
  if [[ ( -n "$CSI_BENCH" || "$PCR_BENCH" == 1 ) && "$n" == a ]]; then
    agent_entry='
      mkdir /sys/fs/cgroup/agent
      echo "$$" > /sys/fs/cgroup/agent/cgroup.procs
      while :; do
        "$@" &
        agent=$!
        echo "$agent" > /data/agent-fixture.pid
        wait "$agent"
        while [ -e /data/agent-fixture.hold ]; do sleep 0.1; done
      done
    '
  fi
  if [[ -n "$REGISTRY_BENCH" && "$n" == a ]]; then
    agent_entry='cat /etc/ssl/certs/ca-certificates.crt /data/reg-ca.pem > /data/ca-bundle.pem
export SSL_CERT_FILE=/data/ca-bundle.pem
'"$agent_entry"
  fi
  docker run -d --name ${NODE}-$n --privileged --cgroupns=private --network $NETWORK --hostname node-$n --label krab.io/bench=1 \
    -v "$cfg":/cfg:ro -v "$KRAB":/usr/local/bin/krab:ro -v "$YOUKI":/usr/local/bin/youki:ro -v ${NODE}-$n-data:/data "${csi_mount[@]}" "${reg_mount[@]}" krab-node:dev \
    sh -ec "$agent_entry" sh \
    krab agent "${mode_args[@]}" --node-name node-$n --runtime native --youki /usr/local/bin/youki \
    --native-root /data/native --volume-root /data/volumes --serving-dir /data/serving "${auth_args[@]}" \
    "${control_args[@]}" "${top_args[@]}" "${dual6_args[@]}" "${csi_args[@]}" --native-subnet auto --cluster-cidr 10.42.0.0/16 --wireguard --service-proxy --cluster-dns >/dev/null
done
node_registered() { kc get node "$1" >/dev/null 2>&1; }
for n in a b; do
  wait_until node_registered "node-$n"
  kc wait --for=condition=Ready "node/node-$n" --timeout=120s
done
csr_issued() { [[ -n "$(kc get csr --no-headers -o custom-columns=N:.metadata.name | grep "csr-krab-client-node-$1")" ]]; }
peer_ready() { docker exec "${NODE}-$1" wg show wg-krab peers 2>/dev/null | grep -q .; }
for n in a b; do
  wait_until peer_ready "$n"
  if [[ "$JOIN" == 1 ]]; then
    wait_until csr_issued "$n"
    echo "node-$n joined with bootstrap token: $(kc get csr -o custom-columns=NAME:.metadata.name,REQ:.spec.username --no-headers | grep "csr-krab-client-node-$n" | head -1)"
  elif [[ "$NODEAUTH" == 1 ]]; then
    if result=$(kci --kubeconfig=/dev/stdin get secrets -A -o name < "$TMP/node-$n/kubeconfig" 2>&1); then
      echo "node-$n could list Secrets across namespaces" >&2
      exit 1
    fi
    if [[ "$result" != *Forbidden* ]]; then
      echo "node-$n Secret access check failed before authorization" >&2
      exit 1
    fi
    echo "node-$n cluster-wide Secret list denied"
  fi
done
kc get nodes -o custom-columns=NAME:.metadata.name,CIDR:.spec.podCIDR,IP:.status.addresses[0].address
if [[ -z "$CSI_BENCH" ]]; then
  record_rss idle 10240
fi
configz_ready() {
  local output
  output=$(kc get --raw /api/v1/nodes/node-a/proxy/configz 2>/dev/null) || return 1
  [[ "$output" == *'"kind":"KubeletConfiguration"'* && "$output" == *'"mode":"Webhook"'* ]]
}
wait_until configz_ready
kubelet_healthz() { kc get --raw "/api/v1/nodes/$1/proxy/healthz" >/dev/null 2>&1; }
for n in node-a node-b; do
  wait_until kubelet_healthz "$n"
done
if [[ -n "$CSI_BENCH" ]]; then
  source ./csi-agent.sh
  exit
fi
if [[ -n "$REGISTRY_BENCH" ]]; then
  run_registry_cases
  exit
fi
if [[ "$PCR_BENCH" == 1 ]]; then
  source ./pod-certificate-restart.sh
fi

kci apply -f - >/dev/null <<EOY
apiVersion: v1
kind: Pod
metadata: {name: web, labels: {app: web}}
spec:
  nodeSelector: {kubernetes.io/hostname: node-b}
  containers:
  - name: c
    image: $BB
    command: ["httpd", "-f", "-p", "8080", "-h", "/etc"]
    resources: {requests: {cpu: "100m", memory: "100M"}, limits: {memory: "200M"}}
    ports: [{containerPort: 8080, name: http}]
---
apiVersion: v1
kind: Pod
metadata: {name: web2, labels: {app: web, endpoint: local}}
spec:
  nodeSelector: {kubernetes.io/hostname: node-a}
  containers:
  - name: c
    image: $BB
    command: ["httpd", "-f", "-p", "8080", "-h", "/etc"]
    resources: {requests: {cpu: "750m"}}
    ports: [{containerPort: 8080, name: http}]
---
apiVersion: v1
kind: Pod
metadata: {name: client}
spec:
  nodeSelector: {kubernetes.io/hostname: node-a}
  containers:
  - name: c
    image: $BB
    command: ["sleep", "3600"]
---
apiVersion: v1
kind: Service
metadata: {name: web}
spec:
  selector: {app: web}
  ports: [{name: http, port: 80, targetPort: http}]
---
apiVersion: v1
kind: Service
metadata: {name: web-local}
spec:
  selector: {app: web, endpoint: local}
  ports: [{name: http, port: 80, targetPort: http}]
---
apiVersion: v1
kind: Service
metadata: {name: web-hl}
spec:
  clusterIP: None
  selector: {app: web}
  ports: [{name: http, port: 80, targetPort: http}]
EOY
kc wait --for=condition=Ready pod/web pod/web2 pod/client --timeout=240s
if [[ "$NODEAUTH" == 1 ]]; then
  lower=$(kc exec web -- cat /sys/fs/cgroup/cpu.weight)
  higher=$(kc exec web2 -- cat /sys/fs/cgroup/cpu.weight)
  if [[ ! "$lower" =~ ^[0-9]+$ || ! "$higher" =~ ^[0-9]+$ || "$lower" -ge "$higher" ]]; then
    echo "Expected CPU weight to increase with the request (100m=$lower, 750m=$higher)" >&2
    exit 1
  fi
  echo "Passed CPU request weights: 100m=$lower, 750m=$higher"
  if [[ "$IMAGE" == *:v1.37.* ]]; then
    for pair in web:100m web2:750m; do
      pod=${pair%:*}
      request=${pair#*:}
      reported=$(kc get pod "$pod" -o 'jsonpath={.status.containerStatuses[0].resources.requests.cpu}/{.status.containerStatuses[0].allocatedResources.cpu}')
      if [[ "$reported" != "$request/$request" ]]; then
        echo "Expected $pod to report applied and allocated CPU of $request, got $reported" >&2
        exit 1
      fi
    done
    echo "Passed startup CPU resource status: web=100m, web2=750m"
    reported=$(kc get pod web -o 'jsonpath={.status.containerStatuses[0].resources.requests.memory}/{.status.containerStatuses[0].allocatedResources.memory}/{.status.containerStatuses[0].resources.limits.memory}')
    if [[ "$reported" != "100M/100M/200M" ]]; then
      echo "Expected web to request and allocate 100M with a 200M limit, got $reported" >&2
      exit 1
    fi
    memmax=$(kc exec web -- cat /sys/fs/cgroup/memory.max)
    if [[ ! "$memmax" =~ ^[0-9]+$ ]] || (( memmax < 150000000 || memmax > 210000000 )); then
      echo "Expected web memory.max near the 200M limit rather than the 100M request, got $memmax" >&2
      exit 1
    fi
    echo "Passed startup memory resource status: web=100M request/200M limit page-unaligned, memory.max=$memmax"
    original_id=$(kc get pod web -o 'jsonpath={.status.containerStatuses[0].containerID}')
    test -n "$original_id"
    resize_observed() {
      local request=$1 limit=${2:-} current generation observed id reported restarts
      current=$(kc get pod web -o 'jsonpath={.metadata.generation} {.status.observedGeneration} {.status.containerStatuses[0].containerID} {.status.containerStatuses[0].resources.requests.cpu}/{.status.containerStatuses[0].allocatedResources.cpu}/{.status.containerStatuses[0].resources.limits.cpu} {.status.containerStatuses[0].restartCount}') || return
      read -r generation observed id reported restarts <<<"$current"
      [[ "$generation" == "$observed" && "$id" == "$original_id" && "$reported" == "$request/$request/$limit" && "$restarts" == 0 ]]
    }
    for pair in "750m:$higher" "100m:$lower"; do
      request=${pair%:*}
      weight=${pair#*:}
      kc patch pod web --subresource=resize --type=strategic \
        -p "{\"spec\":{\"containers\":[{\"name\":\"c\",\"resources\":{\"requests\":{\"cpu\":\"$request\"}}}]}}" >/dev/null
      wait_until resize_observed "$request"
      actual=$(kc exec web -- cat /sys/fs/cgroup/cpu.weight)
      if [[ "$actual" != "$weight" ]]; then
        echo "Expected resized CPU weight of $weight for $request, got $actual" >&2
        exit 1
      fi
    done
    echo "Passed CPU resize 100m → 750m → 100m on the original container without restarts"
    for pair in 150m:15000 250m:25000 150m:15000; do
      limit=${pair%:*}
      quota=${pair#*:}
      kc patch pod web --subresource=resize --type=strategic \
        -p "{\"spec\":{\"containers\":[{\"name\":\"c\",\"resources\":{\"limits\":{\"cpu\":\"$limit\"}}}]}}" >/dev/null
      wait_until resize_observed 100m "$limit"
      actual=$(kc exec web -- cat /sys/fs/cgroup/cpu.max)
      if [[ "$actual" != "$quota 100000" ]]; then
        echo "Expected resized CPU quota $quota 100000 for $limit, got $actual" >&2
        exit 1
      fi
    done
    echo "Passed CPU limit resize from unlimited to 150m → 250m → 150m without restarts"
    original_mem_id=$(kc get pod web2 -o 'jsonpath={.status.containerStatuses[0].containerID}')
    test -n "$original_mem_id"
    swapmax=$(kc exec web2 -- cat /sys/fs/cgroup/memory.swap.max)
    if [[ "$swapmax" != max ]]; then
      echo "Expected unlimited memory.swap.max before resize, got $swapmax" >&2
      exit 1
    fi
    memory_resize_observed() {
      local current generation observed id reported restarts
      current=$(kc get pod web2 -o 'jsonpath={.metadata.generation} {.status.observedGeneration} {.status.containerStatuses[0].containerID} {.status.containerStatuses[0].resources.requests.memory}/{.status.containerStatuses[0].allocatedResources.memory}/{.status.containerStatuses[0].resources.limits.memory} {.status.containerStatuses[0].restartCount}') || return
      read -r generation observed id reported restarts <<<"$current"
      [[ "$generation" == "$observed" && "$id" == "$original_mem_id" && "$reported" == "30Mi/30Mi/50Mi" && "$restarts" == 0 ]]
    }
    kc patch pod web2 --subresource=resize --type=strategic \
      -p '{"spec":{"containers":[{"name":"c","resources":{"requests":{"memory":"30Mi"},"limits":{"memory":"50Mi"}}}]}}' >/dev/null
    wait_until memory_resize_observed
    memmax=$(kc exec web2 -- cat /sys/fs/cgroup/memory.max)
    if [[ "$memmax" != 52428800 ]]; then
      echo "Expected resized memory.max of 52428800 bytes, got $memmax" >&2
      exit 1
    fi
    swapmax=$(kc exec web2 -- cat /sys/fs/cgroup/memory.swap.max)
    if [[ "$swapmax" != 0 ]]; then
      echo "Expected resized memory.swap.max of 0 bytes, got $swapmax" >&2
      exit 1
    fi
    echo "Passed memory limit resize from unlimited to 50Mi with memory.swap.max max → 0 and no restarts"
  fi
fi
kc get pods -o wide
sleep 5
BIP=$(kc get pod web -o jsonpath='{.status.podIP}')
probe() {
  local expected=$1
  shift
  local output
  if ! output=$(kc exec client -- "$@"); then
    echo "Probe failed: $*" >&2
    return 1
  fi
  if [[ "$output" != *"$expected"* ]]; then
    echo "Unexpected result from $*: $output" >&2
    return 1
  fi
}

wait_until probe web wget -qO- -T 5 "http://$BIP:8080/hostname"
VIP=$(kc get svc web -o jsonpath='{.spec.clusterIP}')
wait_until probe "$VIP" nslookup web.default.svc.cluster.local
wait_until probe web2 wget -qO- -T 5 http://web-local.default.svc.cluster.local/hostname
probe web wget -qO- -T 5 http://web/hostname
probe "$BIP" nslookup web-hl.default.svc.cluster.local
probe example.com nslookup example.com
seen=""
for _ in $(seq 20); do
  hostname=$(kc exec client -- wget -qO- -T 5 http://web.default.svc.cluster.local/hostname)
  seen="$seen $hostname "
done
if [[ "$seen" != *" web "* || "$seen" != *" web2 "* ]]; then
  echo "Expected responses from web and web2, got:$seen" >&2
  exit 1
fi
GW=$(docker network inspect "$NETWORK" -f '{{(index .IPAM.Config 0).Gateway}}')
NB=$(docker inspect "${NODE}-b" -f "{{(index .NetworkSettings.Networks \"$NETWORK\").IPAddress}}")
for url in "http://$GW/" "http://$NB:51820/"; do
  if kc exec client -- wget -qO- -T 3 "$url"; then
    echo "Unexpected response from $url" >&2
    exit 1
  fi
done
# Any HTTP status line proves the round trip through the masquerade: a blocked
# egress gives a timeout or a refusal, never a status line. The example.com CDN
# answers some runner addresses with 403, so the body stays a bonus.
egress_probe() {
  local out status='HTTP/[0-9.]+ [0-9]{3}'
  out=$(kc exec client -- sh -c 'wget -qO- -T 5 http://example.com 2>&1 || true')
  if [[ "$out" != *"Example Domain"* && ! "$out" =~ $status ]]; then
    echo "No HTTP response from example.com through NAT: $out" >&2
    return 1
  fi
}
wait_until egress_probe
echo "Passed two-node application traffic and DNS checks"
for n in a b; do echo "RSS node-$n during network checks: $(rss ${NODE}-$n) KiB"; done
# sessionAffinity: ClientIP pins a client to one backend for the timeout window:
# 20 new connections from the one client pod must answer from a single hostname,
# where the numgen spread above needed both. The [Conformance] "switch session
# affinity" specs exercise this nft path through the agent's service chains.
kci apply -f - >/dev/null <<'EOY'
apiVersion: v1
kind: Service
metadata: {name: web-aff}
spec:
  selector: {app: web}
  sessionAffinity: ClientIP
  ports: [{name: http, port: 80, targetPort: http}]
EOY
AFFVIP=$(kc get svc web-aff -o jsonpath='{.spec.clusterIP}')
aff=""
for _ in $(seq 20); do
  aff="$aff$(kc exec client -- wget -qO- -T 5 "http://$AFFVIP/hostname")"$'\n'
done
backend=$(printf '%s' "$aff" | sort -u | tr '\n' ' ')
if [[ "$backend" != "web " && "$backend" != "web2 " ]]; then
  echo "Expected session affinity to one backend, got: $backend" >&2
  kc describe svc web-aff >&2 || true
  exit 1
fi
# kube-proxy keys affinity by the ServicePort, not by the address the client
# used, so the same service reached through a NodePort must keep the clients
# the ClusterIP path recorded. The agent applies its ruleset as one atomic
# transaction: once the first NodePort connection answers, the membership
# rules are in place and every connection continues to the same backend.
kci apply -f - >/dev/null <<'EOY'
apiVersion: v1
kind: Service
metadata: {name: web-aff}
spec:
  type: NodePort
  selector: {app: web}
  sessionAffinity: ClientIP
  ports: [{name: http, port: 80, targetPort: http, nodePort: 30080}]
EOY
NA=$(docker inspect "${NODE}-a" -f "{{(index .NetworkSettings.Networks \"$NETWORK\").IPAddress}}")
nodeport_ready() { kc exec client -- wget -qO- -T 5 "http://$NA:30080/hostname" >/dev/null; }
wait_until nodeport_ready
aff=""
for _ in $(seq 20); do
  aff="$aff$(kc exec client -- wget -qO- -T 5 "http://$NA:30080/hostname")"$'\n'
done
np_backend=$(printf '%s' "$aff" | sort -u | tr '\n' ' ')
if [[ "$np_backend" != "$backend" ]]; then
  echo "Expected the NodePort path to keep the backend '$backend' the ClusterIP path recorded, got: '$np_backend'" >&2
  kc describe svc web-aff >&2 || true
  exit 1
fi
kc delete svc web-aff --wait=true
echo "Passed sessionAffinity ClientIP stickiness over 20 connections from one client, shared with the NodePort path"
if ! reply=$(kc exec client -- wget -qO- -T 5 --no-check-certificate https://kubernetes.default.svc.cluster.local/healthz 2>&1); then
  if [[ "$reply" != *"HTTP/1.1 401 Unauthorized"* ]]; then
    echo "Kubernetes API Service probe failed: $reply" >&2
    exit 1
  fi
fi
probe APIVersions sh -ec '
  token=$(cat /var/run/secrets/kubernetes.io/serviceaccount/token)
  wget -qO- -T 5 --no-check-certificate --header "Authorization: Bearer $token" \
    https://kubernetes.default.svc.cluster.local/api
'
echo "Passed authenticated Kubernetes API Service check"

dump_net_state() {
  local n
  for n in a b; do
    if docker inspect --type container "${NODE}-$n" >/dev/null 2>&1; then
      echo "node-$n net state:"
      docker exec "${NODE}-$n" sh -c 'ip -4 addr show; ip -4 route show; ip -6 addr show; ip -6 route show; wg show; nft list ruleset' 2>&1 \
        | sed "s/^/[node-$n] /"
      echo "node-$n reverse-path filters and counters:"
      docker exec "${NODE}-$n" sh -c \
        'for d in all default wg-krab krab0 eth0; do for k in rp_filter accept_local; do v=$(cat /proc/sys/net/ipv4/conf/$d/$k 2>/dev/null) || continue; echo "$d.$k=$v"; done; done; grep "^Ip:" /proc/net/snmp; ip -s link show wg-krab 2>/dev/null | tail -4; dmesg 2>/dev/null | tail -8' 2>&1 \
        | sed "s/^/[node-$n] /"
    fi
  done
}

# The scratch k3s image carries no tcpdump, so capture from the host into
# each worker's network namespace (nsenter -n keeps the host mount ns).
CAP_PIDS=()
capture_flows() {
  local src=$1 dst=$2 tip=$3 n pid
  for n in "$src" "$dst"; do
    pid=$(docker inspect -f '{{.State.Pid}}' "${NODE}-$n" 2>/dev/null) || continue
    sudo -n nsenter -n -t "$pid" timeout 12 tcpdump -nn -q -l -i any \
      "host $tip or udp port 51820" -c 80 \
      >"$TMP/tcpdump-$src-$n.txt" 2>&1 &
    CAP_PIDS+=("$!")
  done
  sleep 1
}

collect_captures() {
  local src=$1 pid n
  for pid in "${CAP_PIDS[@]}"; do wait "$pid" 2>/dev/null || true; done
  CAP_PIDS=()
  for n in a b; do
    if [ -f "$TMP/tcpdump-$src-$n.txt" ]; then
      echo "tcpdump node-$n while probing from node-$src:"
      sed "s/^/[node-$n] /" "$TMP/tcpdump-$src-$n.txt"
    fi
  done
}

# Node to pod across workers: a connection opened from one worker's host must
# reach a pod running on the other, the [Conformance] "node-pod communication"
# checks. Before the agent published the cluster Node addresses into its
# forward chain such flows died on the default-deny rule.
for src in a b; do
  dst=$([ "$src" = a ] && echo b || echo a)
  tpod=$(kc get pods -l app=web --field-selector "spec.nodeName=node-$dst" -o jsonpath='{.items[0].metadata.name}')
  tip=$(kc get pod "$tpod" -o jsonpath='{.status.podIP}')
  node_to_pod() {
    [[ "$(docker exec "${NODE}-$src" wget -qO- -T 5 "http://$tip:8080/hostname" 2>/dev/null)" == "$tpod" ]]
  }
  if ! WAIT=${WAIT:-60} wait_until node_to_pod; then
    echo "node_to_pod failed: node-$src -> $tip ($tpod on node-$dst)" >&2
    capture_flows "$src" "$dst" "$tip"
    docker exec "${NODE}-$src" wget -qO- -T 5 "http://$tip:8080/hostname" 2>&1 \
      | sed "s/^/[node-$src] /" >&2 || true
    collect_captures "$src"
    dump_net_state
    exit 1
  fi
done
echo "Passed node-to-pod connectivity between the krab workers"

# NodePorts must answer on the node's own addresses on both workers: with
# kube-proxy removed from krab nodes the agent's DNAT is the only one there.
# web runs on node-b, web2 on node-a, so Cluster policy answers from either
# node with either pod and Local policy answers only with the local pod.
kci apply -f - >/dev/null <<EOY
apiVersion: v1
kind: Service
metadata: {name: web-np}
spec:
  type: NodePort
  selector: {app: web}
  ports: [{name: http, port: 80, targetPort: http, nodePort: 31313}]
EOY
NPA=$(kc get node node-a -o jsonpath='{.status.addresses[?(@.type=="InternalIP")].address}')
NPB=$(kc get node node-b -o jsonpath='{.status.addresses[?(@.type=="InternalIP")].address}')
np_answer() {
  local output
  if ! output=$(docker exec "${NODE}-$1" wget -qO- -T 5 "$2" 2>&1); then
    echo "node-$1 -> $2 failed: $output" >&2
    return 1
  fi
  if [[ "$output" != *"$3"* ]]; then
    echo "node-$1 -> $2 answered '$output', want '$3'" >&2
    return 1
  fi
}
np_refused() {
  local output
  if output=$(docker exec "${NODE}-$1" wget -qO- -T 5 "$2" 2>&1); then
    echo "node-$1 -> $2 answered despite Local policy: $output" >&2
    return 1
  fi
  if [[ "$output" != *"Connection refused"* ]]; then
    echo "node-$1 -> $2 did not refuse: $output" >&2
    return 1
  fi
}
np_timeout() {
  local output
  if output=$(docker exec "${NODE}-$1" wget -qO- -T 5 "$2" 2>&1); then
    echo "node-$1 -> $2 answered despite no local endpoint: $output" >&2
    return 1
  fi
  if [[ "$output" != *"timed out"* ]]; then
    echo "node-$1 -> $2 did not time out: $output" >&2
    return 1
  fi
}
np_gate() {
  if ! WAIT=${WAIT:-60} wait_until "$@"; then
    echo "NodePort gate failed: node-$2 -> $3 (want $4)" >&2
    kc describe svc web-np >&2 || true
    dump_net_state
    exit 1
  fi
}
np_gate np_answer a "http://$NPA:31313/hostname" web
np_gate np_answer a "http://$NPB:31313/hostname" web
np_gate np_answer b "http://$NPA:31313/hostname" web
np_gate np_answer b "http://$NPB:31313/hostname" web
probe web wget -qO- -T 5 "http://$NPA:31313/hostname" || {
  echo "NodePort failed: in-cluster client to node-a" >&2
  exit 1
}
kc patch svc web-np -p '{"spec":{"externalTrafficPolicy":"Local"}}' >/dev/null
np_gate np_answer a "http://$NPA:31313/hostname" web2
np_gate np_answer b "http://$NPB:31313/hostname" web
# Local filters endpoints by the served node's locality, not the client's:
# node-a answers every client with its local web2, like kube-proxy.
np_gate np_answer b "http://$NPA:31313/hostname" web2
# The endpoint:local label selects only web2, which runs on node-a. A node
# without a ready local endpoint drops the NodePort there, as upstream's
# no-endpoint-nodeports map does, and a process listening on the node must
# not answer in its place: busybox httpd takes the port on node-b.
kc patch svc web-np -p '{"spec":{"selector":{"app":"web","endpoint":"local"}}}' >/dev/null
np_gate np_answer a "http://$NPA:31313/hostname" web2
docker exec "${NODE}-b" httpd -p 31313 -h /etc
np_gate np_timeout b "http://$NPB:31313/hostname" _
# With no ready endpoint left anywhere the verdict flips to reject: the node
# answers with RST, while the httpd on the same port still gets nothing.
kc patch svc web-np -p '{"spec":{"selector":{"app":"web","endpoint":"none"}}}' >/dev/null
np_gate np_refused b "http://$NPB:31313/hostname" _
docker exec "${NODE}-b" killall httpd
kc delete svc web-np --wait=true
echo "Passed NodePort DNAT on the krab workers"

# A ClusterIP whose Service has no ready endpoints must refuse connections at
# once (kube-proxy REJECT), not time out: without the reject rule the SYN is
# routed via the default gateway and leaves the node masqueraded.
kc delete pod web web2 --wait=true
refused() {
  local output
  if output=$(kc exec client -- wget -qO- -T 5 "http://$VIP/hostname" 2>&1); then
    echo "Endpoint-free VIP $VIP answered: $output" >&2
    return 1
  fi
  if [[ "$output" != *"Connection refused"* ]]; then
    echo "Endpoint-free VIP $VIP did not refuse: $output" >&2
    return 1
  fi
}
wait_until refused
echo "Passed endpoint-free ClusterIP rejection"
kci apply -f - >/dev/null <<EOY
apiVersion: v1
kind: Pod
metadata: {name: web, labels: {app: web}}
spec:
  nodeSelector: {kubernetes.io/hostname: node-b}
  containers:
  - name: c
    image: $BB
    command: ["httpd", "-f", "-p", "8080", "-h", "/etc"]
    ports: [{containerPort: 8080, name: http}]
---
apiVersion: v1
kind: Pod
metadata: {name: web2, labels: {app: web, endpoint: local}}
spec:
  nodeSelector: {kubernetes.io/hostname: node-a}
  containers:
  - name: c
    image: $BB
    command: ["httpd", "-f", "-p", "8080", "-h", "/etc"]
    ports: [{containerPort: 8080, name: http}]
EOY
kc wait --for=condition=Ready pod/web pod/web2 --timeout=240s

# UDP service flows follow endpoint removal: the agent clears the conntrack NAT
# entry to a removed endpoint while it is still being refreshed, so traffic can
# never stick to a dead (or reused) Pod IP; the live endpoint's flows and other
# services are untouched.
kci apply -f - >/dev/null <<EOY
apiVersion: v1
kind: Pod
metadata: {name: udp1, labels: {app: udpsrv}}
spec:
  containers:
  - name: c
    image: $BB
    command: ["sleep", "3600"]
---
apiVersion: v1
kind: Pod
metadata: {name: udp2, labels: {app: udpsrv}}
spec:
  containers:
  - name: c
    image: $BB
    command: ["sleep", "3600"]
---
apiVersion: v1
kind: Service
metadata: {name: udp}
spec:
  selector: {app: udpsrv}
  ports: [{name: q, port: 9999, protocol: UDP, targetPort: 9999}]
EOY
kc wait --for=condition=Ready pod/udp1 pod/udp2 --timeout=240s
UDPVIP=$(kc get svc udp -o jsonpath='{.spec.clusterIP}')
UDP1=$(kc get pod udp1 -o jsonpath='{.status.podIP}')
UDP2=$(kc get pod udp2 -o jsonpath='{.status.podIP}')
CNODE="${NODE}-a" # client is pinned to node-a, its NAT flows live there
udp_flow() { docker exec "$CNODE" conntrack -L -p udp 2>/dev/null | grep "dst=$UDPVIP "; }
udp_seen() { udp_flow | grep -q .; }
# One client socket refreshes one NAT flow per second, so the flow cannot age
# out on its own while the endpoint is removed; only the agent can clear it.
kc exec client -- sh -c "for i in \$(seq 120); do echo ping; sleep 1; done | nc -u $UDPVIP 9999" >/dev/null 2>&1 &
PUMP=$!
wait_until udp_seen
if udp_flow | grep -q "src=$UDP1 "; then
  DEAD=$UDP1
  LIVE=$UDP2
else
  DEAD=$UDP2
  LIVE=$UDP1
fi
if [ "$DEAD" = "$UDP1" ]; then DEADPOD=udp1; else DEADPOD=udp2; fi
kc delete pod "$DEADPOD" --wait=true
udp_stale() { udp_flow | grep -q "src=$DEAD "; }
udp_live() { udp_flow | grep -q "src=$LIVE "; }
deadline=$((SECONDS + 45))
while udp_stale; do
  if [ "$SECONDS" -ge "$deadline" ]; then
    echo "Stale UDP flow to the removed endpoint $DEAD survived conntrack cleanup" >&2
    udp_flow >&2 || true
    exit 1
  fi
  sleep 2
done
deadline=$((SECONDS + 45))
while ! udp_live; do
  if [ "$SECONDS" -ge "$deadline" ]; then
    echo "No UDP flow to the remaining endpoint $LIVE after the stale flow was cleaned" >&2
    udp_flow >&2 || true
    exit 1
  fi
  sleep 2
done
wait_until probe web wget -qO- -T 5 http://web/hostname
kc exec client -- pkill -f "nc -u $UDPVIP" || true
wait "$PUMP" || true
kc delete pod udp1 udp2 --ignore-not-found --wait=true
kc delete svc/udp --ignore-not-found --wait=true
echo "Passed UDP service flow cleanup when an endpoint is removed"

if [[ "$DUAL6" == 1 ]]; then
  for n in a b; do
    cidr6=$(kc get node "node-$n" -o jsonpath='{.spec.podCIDRs[1]}')
    [[ -n "$cidr6" ]] || {
      echo "node-$n has no IPv6 pod CIDR in spec.podCIDRs" >&2
      kc get node "node-$n" -o jsonpath='{.spec.podCIDR} {.spec.podCIDRs}' >&2
      exit 1
    }
    echo "node-$n pod CIDRs: $(kc get node "node-$n" -o jsonpath='{.spec.podCIDR} {.spec.podCIDRs}')"
  done

  # The agent refuses --wireguard with a pod IPv6 subnet but no cluster IPv6
  # supernet, and refuses the supernet without the mesh. Both gates must exit 2
  # before the agent registers the Node or opens any netns.
  gate_rejects() {
    local desc=$1 rc=0 out
    shift
    out=$(docker exec "${NODE}-a" /usr/local/bin/krab agent "$@" 2>&1) || rc=$?
    if [[ "$rc" != 2 || "$out" != *"--cluster-cidr6"* ]]; then
      echo "$desc: expected exit 2 mentioning --cluster-cidr6, got exit $rc" >&2
      echo "$out" >&2
      exit 1
    fi
    echo "Passed the startup gate: $desc"
  }
  gate_rejects "WireGuard pod IPv6 without --cluster-cidr6" \
    --kubeconfig /cfg/kubeconfig --node-name dual6-gate --runtime native \
    --youki /usr/local/bin/youki --native-root /data/dual6-gate --native-subnet 10.42.99.0/24 \
    --native-pod6-cidr fd00:10:244:fe00::/64 --cluster-cidr 10.42.99.0/24 --wireguard
  gate_rejects "--cluster-cidr6 without --wireguard" \
    --kubeconfig /cfg/kubeconfig --node-name dual6-gate --runtime native \
    --youki /usr/local/bin/youki --native-root /data/dual6-gate --native-subnet 10.42.99.0/24 \
    --cluster-cidr 10.42.99.0/24 --cluster-cidr6 fd00:10:244::/63 --service-proxy

  kci apply -f - >/dev/null <<EOY
apiVersion: v1
kind: Pod
metadata: {name: web6, labels: {app: web6}}
spec:
  nodeSelector: {kubernetes.io/hostname: node-b}
  containers:
  - name: c
    image: $BB
    command: ["sh", "-c", "nc -lk -p 8080 -e echo web6 & while :; do timeout 15 nc -u -l -p 9091 -e head -n 1; done"]
---
apiVersion: v1
kind: Pod
metadata: {name: client6, labels: {app: client6}}
spec:
  nodeSelector: {kubernetes.io/hostname: node-a}
  containers:
  - name: c
    image: $BB
    command: ["sleep", "3600"]
EOY
  kc wait --for=condition=Ready pod/web6 pod/client6 --timeout=240s
  WEB6=$(kc get pod web6 -o jsonpath='{.status.podIPs[1].ip}')
  CLIENT6=$(kc get pod client6 -o jsonpath='{.status.podIPs[1].ip}')
  if [[ "$WEB6" != *:* || "$CLIENT6" != *:* ]]; then
    echo "web6 and client6 must publish a secondary IPv6 podIP, got '$WEB6' and '$CLIENT6'" >&2
    exit 1
  fi
  if [[ "$(kc get pod web6 -o jsonpath='{.status.podIP}')" != "$(kc get pod web6 -o jsonpath='{.status.podIPs[0].ip}')" ]]; then
    echo "IPv4 must stay the primary podIP of a dual-stack Pod" >&2
    exit 1
  fi
  RB6=$(kc get node node-b -o jsonpath='{.spec.podCIDRs[1]}')
  RA6=$(kc get node node-a -o jsonpath='{.spec.podCIDRs[1]}')
  # grep -q must not early-exit a docker-exec pipe: pipefail would turn the
  # SIGPIPE death of iproute into a false missing-route verdict.
  routes=$(docker exec "${NODE}-a" ip -6 route show)
  if ! grep -qF "${RB6%%/*}" <<<"$routes"; then
    echo "node-a has no pod IPv6 route for $RB6:" >&2
    echo "$routes" >&2
    exit 1
  fi
  routes=$(docker exec "${NODE}-b" ip -6 route show)
  if ! grep -qF "${RA6%%/*}" <<<"$routes"; then
    echo "node-b has no pod IPv6 route for $RA6:" >&2
    echo "$routes" >&2
    exit 1
  fi
  for n in a b; do
    echo "node-$n wg allowed-ips: $(docker exec "${NODE}-$n" wg show wg-krab allowed-ips | tr '\n' ' ')"
  done
  echo "Cross-node IPv6 probe: client6 $CLIENT6 -> web6 $WEB6"
  # busybox nc has no -6: the family follows the literal address, and -l binds
  # [::] via AF_UNSPEC. The UDP listener releases the peer after one reply.
  v6_probe() {
    local pod=$1 expected=$2 answer=$3 input=$4 port=$5 result
    shift 5
    if ! result=$(kc exec "$pod" -- sh -c '
      answer=$1 input=$2
      shift 2
      status=0
      reply=$(printf "%s\n" "$input" | nc -w 3 "$@") || status=$?
      case "$status:$reply" in
        0:"$answer"|1:"$answer") echo reply ;;
        1:) echo no-reply ;;
        0:) [ "$1" = -u ] && echo no-reply || exit 1 ;;
        *) printf "Unexpected netcat status %s and reply %s\n" "$status" "$reply" >&2; exit 1 ;;
      esac
    ' sh "$answer" "$input" "$@" "$WEB6" "$port"); then
      echo "IPv6 probe from $pod to $WEB6 port $port failed to run" >&2
      return 1
    fi
    [[ "$result" == "$expected" ]]
  }
  v6_tcp() { v6_probe "${1:-client6}" "${2:-reply}" web6 '' 8080; }
  v6_udp() { v6_probe "${1:-client6}" "${2:-reply}" PING PING 9091 -u; }
  wait_until v6_tcp || { kc logs web6 --tail=30 >&2; exit 1; }
  wait_until v6_udp || { kc logs web6 --tail=30 >&2; exit 1; }
  # The reply only reaches the client when the answer goes back to the pod's own
  # IPv6, but capture the arrival on the destination to prove the mesh neither
  # SNATs nor tunnels pod IPv6 through a foreign source.
  pid=$(docker inspect -f '{{.State.Pid}}' "${NODE}-b")
  sudo -n nsenter -n -t "$pid" timeout 15 tcpdump -nn -q -l -i any "ip6 and (tcp port 8080 or udp port 9091)" -c 40 >"$TMP/tcpdump-v6.txt" 2>&1 &
  sleep 1
  wait_until v6_tcp
  wait_until v6_udp
  wait $! || true
  if ! grep -q "IP6 $CLIENT6\." "$TMP/tcpdump-v6.txt"; then
    echo "No web6 request arrived on node-b from the client pod address $CLIENT6:" >&2
    sed "s/^/[node-b] /" "$TMP/tcpdump-v6.txt" >&2
    exit 1
  fi
  foreign=$(grep -oE 'IP6 [0-9a-f:]+[0-9a-f]' "$TMP/tcpdump-v6.txt" | awk '{print $2}' | sort -u | grep -v -e "^$CLIENT6$" -e "^$WEB6$" || true)
  if [[ -n "$foreign" ]]; then
    echo "Pod IPv6 reached the peer node rewritten as: $foreign" >&2
    sed "s/^/[node-b] /" "$TMP/tcpdump-v6.txt" >&2
    exit 1
  fi
  echo "Passed cross-node pod TCP and UDP over IPv6 from the honest pod address"
  kci apply -f - >/dev/null <<'EOY'
apiVersion: networking.k8s.io/v1
kind: NetworkPolicy
metadata: {name: web6-isolated}
spec:
  podSelector: {matchLabels: {app: web6}}
  policyTypes: [Ingress]
EOY
  v6_down() {
    v6_tcp client6 no-reply && v6_udp client6 no-reply &&
      v6_tcp web6 && v6_udp web6
  }
  wait_until v6_down
  kci apply -f - >/dev/null <<'EOY'
apiVersion: networking.k8s.io/v1
kind: NetworkPolicy
metadata: {name: web6-from-client6}
spec:
  podSelector: {matchLabels: {app: web6}}
  policyTypes: [Ingress]
  ingress:
  - from: [{podSelector: {matchLabels: {app: client6}}}]
    ports: [{port: 8080, protocol: TCP}, {port: 9091, protocol: UDP}]
EOY
  wait_until v6_tcp
  wait_until v6_udp
  kc delete networkpolicy web6-isolated web6-from-client6 --wait=true
  wait_until v6_tcp
  echo "Passed the NetworkPolicy enforcement of pod IPv6 traffic: deny cut the cross-node path, allow restored it"
  WBIP=$(kc get pod web -o jsonpath='{.status.podIP}')
  v4_web() { [[ "$(kc exec client -- wget -qO- -T 5 "http://$WBIP:8080/hostname")" == web ]]; }
  if ! wait_until v4_web; then
    echo "The cross-node IPv4 Pod path regressed next to the IPv6 mesh" >&2
    kc get pod web client -o wide >&2
    kc logs web --tail=30 >&2
    exit 1
  fi
  node_v4_web() { [[ "$(docker exec "${NODE}-a" wget -qO- -T 5 "http://$WBIP:8080/hostname" 2>/dev/null)" == web ]]; }
  if ! wait_until node_v4_web; then
    echo "The node-to-pod IPv4 path regressed next to the IPv6 mesh" >&2
    kc get pod web -o wide >&2
    exit 1
  fi
  echo "Passed the IPv4 path next to the pod IPv6 mesh"
  for n in a b; do echo "RSS node-$n after IPv6 checks: $(rss ${NODE}-$n) KiB"; done
fi

if [[ "$TOP" == 1 ]]; then
  source ./prometheus-scrape.sh
  check_prometheus_scrape
  for n in a b; do
    cidr=$(kc get node "node-$n" -o jsonpath='{.spec.podCIDR}')
    nip=$(docker inspect "${NODE}-$n" -f "{{(index .NetworkSettings.Networks \"$NETWORK\").IPAddress}}")
    docker exec "$SERVER" ip route replace "$cidr" via "$nip"
  done
  kci apply -f - >/dev/null <<EOY
apiVersion: v1
kind: ServiceAccount
metadata: {name: metrics-server, namespace: kube-system}
---
apiVersion: rbac.authorization.k8s.io/v1
kind: ClusterRole
metadata: {name: system:metrics-server}
rules:
- apiGroups: [""]
  resources: [nodes/metrics]
  verbs: [get]
- apiGroups: [""]
  resources: [pods, nodes, namespaces, configmaps]
  verbs: [get, list, watch]
---
apiVersion: rbac.authorization.k8s.io/v1
kind: ClusterRoleBinding
metadata: {name: system:metrics-server}
roleRef: {apiGroup: rbac.authorization.k8s.io, kind: ClusterRole, name: system:metrics-server}
subjects: [{kind: ServiceAccount, name: metrics-server, namespace: kube-system}]
---
apiVersion: rbac.authorization.k8s.io/v1
kind: ClusterRoleBinding
metadata: {name: metrics-server:system:auth-delegator}
roleRef: {apiGroup: rbac.authorization.k8s.io, kind: ClusterRole, name: system:auth-delegator}
subjects: [{kind: ServiceAccount, name: metrics-server, namespace: kube-system}]
---
apiVersion: rbac.authorization.k8s.io/v1
kind: RoleBinding
metadata: {name: metrics-server-auth-reader, namespace: kube-system}
roleRef: {apiGroup: rbac.authorization.k8s.io, kind: Role, name: extension-apiserver-authentication-reader}
subjects: [{kind: ServiceAccount, name: metrics-server, namespace: kube-system}]
---
apiVersion: v1
kind: Service
metadata: {name: metrics-server, namespace: kube-system}
spec:
  selector: {k8s-app: metrics-server}
  ports: [{name: https, port: 443, targetPort: https}]
---
apiVersion: apiregistration.k8s.io/v1
kind: APIService
metadata: {name: v1beta1.metrics.k8s.io}
spec:
  service: {name: metrics-server, namespace: kube-system}
  group: metrics.k8s.io
  version: v1beta1
  insecureSkipTLSVerify: true
  groupPriorityMinimum: 100
  versionPriority: 100
---
apiVersion: apps/v1
kind: Deployment
metadata: {name: metrics-server, namespace: kube-system}
spec:
  replicas: 1
  selector: {matchLabels: {k8s-app: metrics-server}}
  template:
    metadata: {labels: {k8s-app: metrics-server}}
    spec:
      serviceAccountName: metrics-server
      nodeSelector: {kubernetes.io/hostname: node-a}
      containers:
      - name: metrics-server
        image: ${METRICS_SERVER_IMAGE:-registry.k8s.io/metrics-server/metrics-server:v0.8.0}
        args:
        - --cert-dir=/tmp
        - --secure-port=10250
        - --kubelet-preferred-address-types=InternalIP
        - --kubelet-use-node-status-port
        - --metric-resolution=15s
        ports: [{name: https, containerPort: 10250, protocol: TCP}]
        readinessProbe: {httpGet: {path: /readyz, port: https, scheme: HTTPS}, periodSeconds: 10}
        securityContext: {readOnlyRootFilesystem: true, runAsNonRoot: true, runAsUser: 1000, allowPrivilegeEscalation: false}
        volumeMounts: [{name: tmp, mountPath: /tmp}]
      volumes: [{name: tmp, emptyDir: {}}]
EOY
  kc -n kube-system rollout status deployment/metrics-server --timeout=240s
  api_available() { [[ "$(kc get apiservice v1beta1.metrics.k8s.io -o jsonpath='{.status.conditions[?(@.type=="Available")].status}')" == True ]]; }
  wait_until api_available
  top_nodes_ready() { local out; out=$(kc top nodes --no-headers 2>/dev/null) && [[ "$out" == *node-a* && "$out" == *node-b* && "$out" != *"<unknown>"* ]]; }
  wait_until top_nodes_ready
  kc top nodes
  top_pods_ready() { local out; out=$(kc top pods -A --no-headers 2>/dev/null) && [[ "$out" == *client* && "$out" == *metrics-server* ]]; }
  wait_until top_pods_ready
  kc top pods -A
  summary=$(kc get --raw /api/v1/nodes/node-a/proxy/stats/summary)
  node_fs=$(jq -ce '
    .node
    | select(.nodeName == "node-a")
    | select(.cpu.usageCoreNanoSeconds | numbers | . > 0)
    | select(.memory.workingSetBytes | numbers | . > 0)
    | .fs
    | select(.capacityBytes | numbers | . > 0)
    | select(.availableBytes | numbers | . >= 0)
    | select(.usedBytes | numbers | . >= 0)
    | select(.availableBytes + .usedBytes <= .capacityBytes)
  ' <<<"$summary") || { echo "stats/summary has invalid node-a CPU, memory or filesystem counters" >&2; exit 1; }
  echo "Node fs on node-a: $node_fs"
  echo "Passed kubectl top nodes and pods with metrics-server"
  for n in a b; do echo "RSS node-$n after top: $(rss ${NODE}-$n) KiB"; done

  node_credentials node-off "$TMP/node-off"
  docker run -d --name "${NODE}-off" --privileged --cgroupns=private --network "$NETWORK" --hostname node-off --label krab.io/bench=1 \
    -v "$TMP/node-off:/cfg:ro" -v "$KRAB:/usr/local/bin/krab:ro" -v "$YOUKI:/usr/local/bin/youki:ro" krab-node:dev \
    krab agent --kubeconfig /cfg/kubeconfig --node-name node-off --runtime native --youki /usr/local/bin/youki \
    --native-root /data/native --volume-root /data/volumes --native-subnet auto --kubelet-listen off >/dev/null
  wait_until node_registered node-off
  node_uid=$(kc get node node-off -o jsonpath='{.metadata.uid}')
  [[ -n "$node_uid" ]]
  kubelet_disabled_event_ready() {
    local event
    event=$(kc -n default get event node-off.kubelet-api-disabled -o json 2>/dev/null) || return 1
    jq -e --arg uid "$node_uid" '
      .reason == "KubeletAPIDisabled" and
      .involvedObject.kind == "Node" and
      .involvedObject.name == "node-off" and
      .involvedObject.uid == $uid and
      (.message | contains("--kubelet-listen off"))
    ' <<<"$event" >/dev/null
  }
  wait_until kubelet_disabled_event_ready
  kc wait --for=condition=Ready node/node-off --timeout=120s
  port=$(kc get node node-off -o jsonpath='{.status.daemonEndpoints.kubeletEndpoint.Port}')
  [[ "$port" == 0 ]] || { echo "node-off published kubelet port '$port', expected 0" >&2; exit 1; }
  listeners=$(docker exec "${NODE}-off" ss -H -ltn 'sport = :10250')
  [[ -z "$listeners" ]] || { echo "node-off is listening on kubelet port 10250" >&2; exit 1; }
  echo "Passed disabled kubelet API diagnostics on node-off"
fi

if (( RSS_PODS > 0 )); then
  kc delete pod web web2 client --timeout=120s
  kci apply -f - >/dev/null <<EOY
apiVersion: apps/v1
kind: Deployment
metadata: {name: rss}
spec:
  replicas: $RSS_PODS
  selector:
    matchLabels: {app: rss}
  template:
    metadata:
      labels: {app: rss}
    spec:
      nodeSelector: {kubernetes.io/hostname: node-a}
      containers:
      - name: c
        image: $BB
        command: [sleep, "3600"]
EOY
  kc rollout status deployment/rss --timeout=240s
  record_rss "$RSS_PODS pods" 15360
fi

if [[ "${SECURITY_CASES:-0}" == 1 ]]; then
  kci apply -f - >/dev/null <<EOY
apiVersion: v1
kind: Pod
metadata: {name: requires-seccomp}
spec:
  nodeSelector: {kubernetes.io/hostname: node-a}
  securityContext:
    seccompProfile: {type: RuntimeDefault}
  containers:
  - name: c
    image: $BB
    command: [sleep, "3600"]
EOY
  rejected_seccomp() {
    local status
    status=$(kc get pod requires-seccomp -o jsonpath='{.status.containerStatuses[0].state.waiting.message}') || return 1
    [[ "$status" == *'seccompProfile type "RuntimeDefault" is not supported'* ]]
  }
  wait_until rejected_seccomp
  echo "Passed rejection of an unsupported seccomp profile"
fi

if [[ "$HA" == 1 ]]; then
  docker stop -t 15 "$SERVER" >/dev/null
  echo "Stopped the initial control-plane server"
  wait_until ha_ready
  KUBECTL_SERVER=$S2
  kube_args=(--server="https://$HAP:6443")
  ha_pod_ready() { [[ "$(kc get pod "ha-$1" -o jsonpath='{.spec.nodeName},{.status.conditions[?(@.type=="Ready")].status}')" == "node-$1,True" ]]; }
  for n in a b; do
    kci apply -f - >/dev/null <<EOY
apiVersion: v1
kind: Pod
metadata: {name: ha-$n, labels: {app: web, endpoint: ha}}
spec:
  nodeSelector: {kubernetes.io/hostname: node-$n}
  containers:
  - name: c
    image: $BB
    command: ["httpd", "-f", "-p", "8080", "-h", "/etc"]
    ports: [{containerPort: 8080, name: http}]
EOY
  done
  for n in a b; do
    wait_until ha_pod_ready "$n"
  done
  echo "Passed two new pinned pods on both krab workers after failover"
  wait_until probe web2 wget -qO- -T 5 http://web-local.default.svc.cluster.local/hostname
  wait_until probe "$VIP" nslookup web.default.svc.cluster.local
  seen=""
  for _ in $(seq 40); do
    hostname=$(kc exec client -- wget -qO- -T 5 http://web.default.svc.cluster.local/hostname) || hostname=""
    seen="$seen $hostname "
    if [[ "$seen" == *" web "* && "$seen" == *" web2 "* && "$seen" == *" ha-a "* && "$seen" == *" ha-b "* ]]; then
      break
    fi
    sleep 2
  done
  if [[ "$seen" != *" web "* || "$seen" != *" web2 "* || "$seen" != *" ha-a "* || "$seen" != *" ha-b "* ]]; then
    echo "Expected web, web2, ha-a and ha-b through the Service after failover, got:$seen" >&2
    exit 1
  fi
  echo "Passed Service connectivity to all endpoints after control-plane failover"
fi
