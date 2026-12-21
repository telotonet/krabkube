#!/bin/bash
set -euo pipefail
cd "$(dirname "$0")/.."
NODE_IMAGE=${KIND_NODE_IMAGE:-kindest/node:v1.34.0}
BB=${BENCH_IMAGE:-ghcr.io/telotonet/krab-busybox:1.37}
source "$(dirname "$0")/ghcr-cred.sh"
CNI=${CNI:-ptp}
FLANNEL_MANIFEST=${FLANNEL_MANIFEST:-https://raw.githubusercontent.com/flannel-io/flannel/v0.28.11/Documentation/kube-flannel.yml}
CALICO_MANIFEST=${CALICO_MANIFEST:-https://raw.githubusercontent.com/projectcalico/calico/v3.29.0/manifests/calico.yaml}
PFX=krab-migrate-$$
NET=$PFX-net
CP=$PFX-cp
W=$PFX-w1
SUBNET=172.33.88
POD_SUBNET=${POD_SUBNET:-10.42.0.0/16}
kc() { docker exec "$CP" kubectl --kubeconfig=/etc/kubernetes/admin.conf "$@"; }
kci() { docker exec -i "$CP" kubectl --kubeconfig=/etc/kubernetes/admin.conf "$@"; }

cleanup() {
  local status=$?
  if (( status != 0 )); then
    docker exec "$W" journalctl -u krab-agent -u kubelet --no-pager -n 60 >&2 || true
    docker exec "$W" /usr/local/bin/youki --root /var/lib/krab-agent/native/youki list >&2 || true
    if [[ $CNI == flannel ]]; then
      for n in "$CP" "$W"; do
        for c in $(docker exec "$n" crictl ps -a --name kube-flannel -q 2>/dev/null | head -2); do
          docker exec "$n" crictl inspect "$c" 2>/dev/null | grep -oE '"(exitCode|reason)": "?[A-Za-z0-9]+"?' | head -2 >&2 || true
          docker exec "$n" crictl logs "$c" 2>&1 | tail -20 >&2 || true
        done
      done
      kc -n kube-flannel get pods -o wide >&2 || true
      fp=$(kc -n kube-flannel get pods -o wide --no-headers | awk '$7=="w1" { print $1; exit }') || fp=
      [[ -z $fp ]] || kc -n kube-flannel describe pod "$fp" | tail -25 >&2 || true
    fi
    if [[ $CNI == calico ]]; then
      kc -n kube-system get pods -o wide --no-headers 2>/dev/null | grep calico >&2 || true
      for n in "$CP" "$W"; do
        for c in $(docker exec "$n" crictl ps -a --name calico-node -q 2>/dev/null | head -2); do
          docker exec "$n" crictl logs "$c" 2>&1 | tail -20 >&2 || true
        done
      done
      fp=$(kc -n kube-system get pods -o wide --no-headers | awk '$7=="w1" && $1 ~ /^calico-node/ { print $1; exit }') || fp=
      [[ -z $fp ]] || kc -n kube-system describe pod "$fp" | tail -25 >&2 || true
    fi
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
if [[ $CNI == flannel ]]; then
  # flannel exits when /proc/sys/net/bridge is missing; the module is host-global.
  for n in "$CP" "$W"; do docker exec "$n" modprobe br_netfilter; done
fi
if [[ $CNI == flannel || $CNI == calico ]]; then
  # kindest/node ships ptp/host-local only; the CNI conflists delegate bridge, portmap, bandwidth.
  for n in "$CP" "$W"; do
    docker exec "$n" sh -c 'curl -fsSL --retry 3 \
      https://github.com/containernetworking/plugins/releases/download/v1.8.0/cni-plugins-linux-amd64-v1.8.0.tgz -o /tmp/cni-plugins.tgz &&
      echo "ab3bda535f9d90766cccc90d3dddb5482003dd744d7f22bcf98186bf8eea8be6  /tmp/cni-plugins.tgz" | sha256sum -c - &&
      tar -xzf /tmp/cni-plugins.tgz -C /opt/cni/bin && rm /tmp/cni-plugins.tgz'
  done
fi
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
networking: {podSubnet: $POD_SUBNET, serviceSubnet: 10.43.0.0/16}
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
if [[ $CNI == flannel ]]; then
  # kube-flannel.yml ships net-conf 10.244.0.0/16; its lease must contain the podSubnet.
  curl -fsSL "$FLANNEL_MANIFEST" | sed "s|10.244.0.0/16|$POD_SUBNET|" | kci apply -f -
  wait_until kc -n kube-flannel rollout status daemonset/kube-flannel-ds --timeout=30s
elif [[ $CNI == calico ]]; then
  # Calico for kubeadm: the IPAM pool must contain the podSubnet; IPIP stays off on
  # one L2 subnet (direct BGP routing). mount-bpffs wants all of /sys/fs: dropped,
  # felix runs in its default iptables mode. Cross-node routes to the moved node
  # come from bird re-advertising the node podCIDR through krab's bridge route,
  # not from the node's IPAM block (bgp_evidence below prints both sides).
  # The commented pool keeps "# - name" and "#   value" shapes: strip the hash and
  # exactly one space, or the value line loses its two-space indent and the DaemonSet
  # stops parsing ("yaml: did not find expected '-' indicator").
  curl -fsSL "$CALICO_MANIFEST" |
    sed -e '/CALICO_IPV4POOL_CIDR/,+1 s/# //' -e "s|\"192.168.0.0/16\"|\"$POD_SUBNET\"|" \
        -e '/CALICO_IPV4POOL_IPIP/,+1 s/"Always"/"Never"/' | kci apply -f -
  # Pin the BGP node address to the node InternalIP: calico's first-found
  # iterates interfaces in reverse and picks the last one with a usable address,
  # so the krab0 bridge (created after the move, holding the pod subnet gateway)
  # would take over the node's BGP identity and every peer session breaks.
  kc -n kube-system get daemonset calico-node -o json |
    python3 -c 'import json,sys; d=json.load(sys.stdin); s=d["spec"]["template"]["spec"]; s["initContainers"]=[c for c in s["initContainers"] if c["name"]!="mount-bpffs"]; [c["env"].append({"name":"IP_AUTODETECTION_METHOD","value":"kubernetes-internal-ip"}) for c in s["containers"] if c["name"]=="calico-node"]; json.dump(d,sys.stdout)' |
    kci apply -f -
  wait_until kc -n kube-system rollout status daemonset/calico-node --timeout=30s
  wait_until kc -n kube-system rollout status deployment/calico-kube-controllers --timeout=30s
else
  cni cp "$CP"
  cni w1 "$W"
fi
kc wait --for=condition=Ready node/cp node/w1 --timeout=180s
route() { docker exec "$1" ip route replace "$(kc get node "$2" -o jsonpath='{.spec.podCIDR}')" via "$3"; }
routes() { route "$CP" w1 $SUBNET.3; route "$W" cp $SUBNET.2; }
if [[ $CNI == ptp ]]; then routes; fi

kci apply -f - < deploy/cluster/krab-agent-rbac.yaml
bench_cred kc default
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

if [[ $CNI == flannel || $CNI == calico ]]; then
  kci apply -f - <<EOY
apiVersion: apps/v1
kind: Deployment
metadata: {name: web-c}
spec:
  replicas: 1
  selector: {matchLabels: {app: web-c}}
  template:
    metadata: {labels: {app: web-c}}
    spec:
      nodeSelector: {kubernetes.io/hostname: cp}
      tolerations:
      - {key: node-role.kubernetes.io/control-plane, operator: Exists, effect: NoSchedule}
      containers:
      - name: c
        image: $BB
        command: ["sh", "-c", "echo up; httpd -f -p 8080 -h /etc"]
        readinessProbe: {httpGet: {path: /hostname, port: 8080}, periodSeconds: 3}
---
apiVersion: apps/v1
kind: Deployment
metadata: {name: web-w}
spec:
  replicas: 1
  selector: {matchLabels: {app: web-w}}
  template:
    metadata: {labels: {app: web-w}}
    spec:
      nodeSelector: {kubernetes.io/hostname: w1}
      containers:
      - name: c
        image: $BB
        command: ["sh", "-c", "echo up; httpd -f -p 8080 -h /etc"]
        readinessProbe: {httpGet: {path: /hostname, port: 8080}, periodSeconds: 3}
EOY
  kc rollout status deployment/web-c --timeout=180s
  kc rollout status deployment/web-w --timeout=180s
fi

cross() {
  local from=$1 to=$2 ip
  local deadline=$((SECONDS + 180))
  until {
    ip=$(kc get pods -l app="$to" -o jsonpath='{.items[0].status.podIP}')
    [[ -n $ip ]] && kc exec "deploy/$from" -- wget -qO- -T 5 "http://$ip:8080/hostname"
  }; do
    (( SECONDS < deadline )) || { echo "Timed out waiting for pod-to-pod $from -> $to" >&2; return 1; }
    sleep 3
  done
}
crosses() {
  if [[ $CNI == ptp ]]; then return 0; fi
  cross web-c web-w
  cross web-w web-c
}

check_app() {
  kc rollout status deployment/web --timeout=240s
  kc logs deployment/web | grep -q up
  wait_until kc exec deployment/web -- wget -qO- -T 5 http://web.default.svc.cluster.local/hostname
}
drain() { kc drain w1 --ignore-daemonsets --delete-emptydir-data --force --timeout=180s >/dev/null; }
runtime() { kc get node w1 -o jsonpath='{.status.nodeInfo.containerRuntimeVersion}'; }

check_app
crosses
echo "Passed baseline on kubelet"

if docker exec "$W" sh /opt/deploy/migrate.sh --check; then
  echo "an undrained node passed the checks" >&2
  exit 1
fi

AA=()
if [[ $CNI == flannel ]]; then
  BIN=${KRAB_BENCH_BIN:-}
  [[ -n $BIN && -x $BIN/krab && -x $BIN/youki ]] || { echo "CNI=flannel needs KRAB_BENCH_BIN=/dir/with/krab-and-youki" >&2; exit 2; }
  docker exec "$W" mkdir -p /opt/krab-bin
  docker cp "$BIN/krab" "$W:/opt/krab-bin/krab"
  docker cp "$BIN/youki" "$W:/opt/krab-bin/youki"
  # kube-flannel adds NET_ADMIN and NET_RAW, both outside krab's default set.
  AA=(--binaries /opt/krab-bin/krab /opt/krab-bin/youki
      --agent-args "--allow-privileged --allow-host-network --allow-host-path /run/flannel --allow-host-path /run/xtables.lock --allow-host-path /etc/cni/net.d --allow-host-path /opt/cni/bin --allow-capability NET_ADMIN --allow-capability NET_RAW")
fi
if [[ $CNI == calico ]]; then
  BIN=${KRAB_BENCH_BIN:-}
  [[ -n $BIN && -x $BIN/krab && -x $BIN/youki ]] || { echo "CNI=calico needs KRAB_BENCH_BIN=/dir/with/krab-and-youki" >&2; exit 2; }
  docker exec "$W" mkdir -p /opt/krab-bin
  docker cp "$BIN/krab" "$W:/opt/krab-bin/krab"
  docker cp "$BIN/youki" "$W:/opt/krab-bin/youki"
  # krab checks every hostPath volume of the Pod, including the ones only the
  # dropped mount-bpffs init container mounts (/sys/fs, /proc) and policysync's
  # /var/run/nodeagent: name all twelve exact calico.yaml paths, or the pod
  # sits in Init:ContainerCreating.
  AA=(--binaries /opt/krab-bin/krab /opt/krab-bin/youki
      --agent-args "--allow-privileged --allow-host-network --allow-host-path /etc/cni/net.d --allow-host-path /opt/cni/bin --allow-host-path /run/xtables.lock --allow-host-path /var/run/calico --allow-host-path /var/lib/calico --allow-host-path /var/lib/cni/networks --allow-host-path /var/log/calico/cni --allow-host-path /var/run/nodeagent --allow-host-path /lib/modules --allow-host-path /proc --allow-host-path /sys/fs --allow-host-path /sys/fs/bpf")
fi

drain
if [[ $CNI == calico ]]; then
  docker exec "$W" mkdir -p /opt/migrate-preflight
  docker exec -i "$W" sh -c 'cat > /opt/migrate-preflight/ip && chmod +x /opt/migrate-preflight/ip' <<'EOS'
#!/bin/sh
[ "$*" != "link show tunl0" ] || exit 1
exec "$IP_REAL" "$@"
EOS
  docker exec -i "$W" sh -c 'cat > /opt/migrate-preflight/crictl && chmod +x /opt/migrate-preflight/crictl' <<'EOS'
#!/bin/sh
if [ "$*" = "ps --name calico-node -q" ]; then
    [ "$CRI_CASE" != partial ] || printf '%s\n' 0123456789ab
    exit 1
fi
exec "$CRICTL_REAL" "$@"
EOS
  for scenario in empty partial; do
    for flags in '' --force; do
      if out=$(docker exec "$W" sh -ec '
        IP_REAL=$(command -v ip)
        CRICTL_REAL=$(command -v crictl)
        export PATH=/opt/migrate-preflight:$PATH IP_REAL CRICTL_REAL CRI_CASE="$1"
        [ "$(command -v ip)" = /opt/migrate-preflight/ip ]
        [ "$(command -v crictl)" = /opt/migrate-preflight/crictl ]
        shift
        sh /opt/deploy/migrate.sh --check "$@"
      ' sh "$scenario" ${flags:+"$flags"} 2>&1) ||
          [[ "$out" != *"cannot list running calico-node containers with crictl"* ]]; then
        printf 'Expected migration preflight to reject a failed Calico CRI listing, got:\n%s\n' "$out" >&2
        exit 1
      fi
    done
  done
  docker exec "$W" rm /opt/migrate-preflight/{ip,crictl}
  echo "Passed migration preflight refusal on failed Calico CRI listings"
  for vxlan_iface in vxlan.calico vxlan-v6.calico; do
    docker exec "$W" ip link add "$vxlan_iface" type vxlan id 4095 dstport 4789
    if out=$(docker exec "$W" sh /opt/deploy/migrate.sh --check 2>&1) ||
        [[ "$out" != *"Calico-VXLAN($vxlan_iface)"* ]]; then
      printf 'Expected migration preflight to reject %s, got:\n%s\n' "$vxlan_iface" "$out" >&2
      exit 1
    fi
    docker exec "$W" sh /opt/deploy/migrate.sh --check --force
    docker exec "$W" ip link delete "$vxlan_iface"
  done
  docker exec "$W" systemctl is-active --quiet kubelet
  echo "Passed migration preflight with Calico VXLAN interfaces"
fi
# A user chain whose name carries the KUBE- mark: the migration strips it and
# only the saved-snapshot restore brings it back.
for fw in iptables ip6tables; do
  docker exec "$W" "$fw" -N KUBE-KEEP-TEST
  docker exec "$W" "$fw" -A KUBE-KEEP-TEST -p tcp --dport 12345 -j DROP
  docker exec "$W" "$fw" -I INPUT -j KUBE-KEEP-TEST
done
check_firewall_rule() {
  docker exec "$W" "$1" -C INPUT -j KUBE-KEEP-TEST
  docker exec "$W" "$1" -C KUBE-KEEP-TEST -p tcp --dport 12345 -j DROP
}
migrate_cmd=(sh /opt/deploy/migrate.sh)
if [[ $CNI == ptp ]]; then
  kc -n kube-system rollout status daemonset/kube-proxy --timeout=60s
  proxy=$(kc -n kube-system get pods -l k8s-app=kube-proxy --field-selector spec.nodeName=w1 -o name)
  config_uid=$(kc -n kube-system get configmap kube-proxy -o jsonpath='{.metadata.uid}')
  kc -n kube-system patch "$proxy" --type=json -p \
    "[{\"op\":\"add\",\"path\":\"/metadata/ownerReferences/0\",\"value\":{\"apiVersion\":\"v1\",\"kind\":\"ConfigMap\",\"name\":\"kube-proxy\",\"uid\":\"$config_uid\"}}]"
  [[ $(kc -n kube-system get "$proxy" -o jsonpath='{.metadata.ownerReferences[0].kind}') == ConfigMap ]]
  docker exec "$W" sh /opt/deploy/migrate.sh --check
  kc -n kube-system patch "$proxy" --type=json -p '[{"op":"remove","path":"/metadata/ownerReferences/0"}]'
  echo "Passed migration preflight with a DaemonSet controller after another pod owner"

  docker exec "$W" mkdir -p /opt/migrate-preflight
  docker exec -i "$W" sh -c 'cat > /opt/migrate-preflight/kubeconfig' <<'EOS'
apiVersion: v1
kind: Config
clusters:
- name: inactive
  cluster:
    server: https://127.0.0.1:6443
- name: active
  cluster:
    server: 'https://127.0.0.1:7443'
contexts:
- name: active-context
  context:
    cluster: active
current-context: active-context
EOS
  docker exec -i "$W" sh -c 'cat > /opt/migrate-preflight/kubectl && chmod +x /opt/migrate-preflight/kubectl' <<'EOS'
#!/bin/sh
case "$*" in
  *'jsonpath={.status.nodeInfo.containerRuntimeVersion}')
    case "$PREFLIGHT_CASE" in
      runtime-error) exit 1 ;;
      partial-runtime-error) printf 'containerd://'; exit 1 ;;
      missing-runtime) exit 0 ;;
      already-krab) printf 'krab-native://fixture'; exit 0 ;;
      cri-o-runtime) printf 'cri-o://1.35.0'; exit 0 ;;
      docker-runtime) printf 'docker://28.0.0'; exit 0 ;;
      missing-containerd-version) printf 'containerd://'; exit 0 ;;
    esac
    ;;
  *'jsonpath={.spec.unschedulable}')
    case "$PREFLIGHT_CASE" in
      cordon-error) exit 1 ;;
      partial-cordon-error) printf true; exit 1 ;;
      uncordoned) printf false; exit 0 ;;
      missing-cordon) exit 0 ;;
    esac
    ;;
  *'get pods -A --field-selector spec.nodeName=w1 '*)
    if [ "$PREFLIGHT_CASE" = pod-list-error ]; then
      echo "simulated pod list timeout" >&2
      exit 1
    fi
    ;;
  *'get configmap kubeadm-config -o jsonpath={.data.ClusterConfiguration}')
    case "$PREFLIGHT_CASE" in
      kubeadm-config-error) exit 1 ;;
      partial-kubeadm-config-error) printf 'networking:\n  podSubnet: 10.42.0.0/16\n'; exit 1 ;;
      missing-pod-subnet) printf 'networking:\n'; exit 0 ;;
      invalid-pod-subnet) printf 'networking:\n  podSubnet: 10.42.0.1/16\n'; exit 0 ;;
      dual-stack-pod-subnet) printf 'networking:\n  podSubnet: 10.42.0.0/16,fd42::/56\n'; exit 0 ;;
    esac
    ;;
  *'config view --minify -o jsonpath={.clusters[0].cluster.server}')
    case "$PREFLIGHT_CASE" in
      kubeconfig-error) exit 1 ;;
      partial-kubeconfig-error) printf 'https://127.0.0.1:7443'; exit 1 ;;
      missing-server) exit 0 ;;
      http-server) printf 'http://127.0.0.1:7443'; exit 0 ;;
      current-context-server)
        shift
        exec "$KUBECTL_REAL" --kubeconfig=/opt/migrate-preflight/kubeconfig "$@"
        ;;
    esac
    ;;
  *'jsonpath={.spec.podCIDR}{"|"}{.spec.podCIDRs[*]}')
    case "$PREFLIGHT_CASE" in
      node-cidr-error) exit 1 ;;
      partial-node-cidr-error) printf '10.42.1.0/24|'; exit 1 ;;
      missing-node-cidr) printf '|'; exit 0 ;;
      legacy-node-cidr) printf '10.42.1.0/24|'; exit 0 ;;
      list-node-cidr) printf '|10.42.1.0/24 fd42:1::/64'; exit 0 ;;
      matching-node-cidrs) printf '10.42.1.0/29|10.42.1.0/29 fd42:1::/64'; exit 0 ;;
      broad-node-cidr) printf '10.0.0.0/7|'; exit 0 ;;
      narrow-node-cidr) printf '|10.42.1.0/30'; exit 0 ;;
      host-node-cidr) printf '|10.42.1.1/24'; exit 0 ;;
      conflicting-node-cidrs) printf '10.42.1.0/24|10.42.2.0/24 fd42:1::/64'; exit 0 ;;
      ipv6-primary-node-cidr) printf '|fd42:1::/64 10.42.1.0/24'; exit 0 ;;
    esac
    ;;
  *'get nodes -l krab.io/agent=true -o name'*)
    case "$PREFLIGHT_CASE" in
      krab-node-list-error) exit 1 ;;
      partial-krab-node-list-error) echo node/krab-peer; exit 1 ;;
    esac
    ;;
  *'jsonpath={.status.addresses['*)
    case "$PREFLIGHT_CASE" in
      missing-ip) exit 0 ;;
      unreadable-ip) exit 1 ;;
    esac
    ;;
esac
exec "$KUBECTL_REAL" "$@"
EOS
  docker exec -i "$W" sh -c 'cat > /opt/migrate-preflight/ls && chmod +x /opt/migrate-preflight/ls' <<'EOS'
#!/bin/sh
case "$PREFLIGHT_CASE:$*" in
    cni-list-error:*/etc/cni/net.d|cni-list-error:*/etc/cni/net.d/) exit 1 ;;
    partial-cni-list-error:*/etc/cni/net.d|partial-cni-list-error:*/etc/cni/net.d/)
        printf '%s\n' 10-ptp.conflist
        exit 1
        ;;
esac
exec /usr/bin/ls "$@"
EOS
  docker exec -i "$W" sh -c 'cat > /opt/migrate-preflight/openssl && chmod +x /opt/migrate-preflight/openssl' <<'EOS'
#!/bin/sh
case "$PREFLIGHT_CASE:$*" in
    missing-ca:x509\ -in\ /etc/kubernetes/pki/ca.crt\ *)
        exec "$OPENSSL_REAL" x509 -in /opt/migrate-preflight/missing-ca.crt -pubkey -noout
        ;;
    partial-ca-key:x509\ -in\ /etc/kubernetes/pki/ca.crt\ *|partial-key-der:pkey\ *)
        "$OPENSSL_REAL" "$@"
        exit 1
        ;;
    empty-key-der:pkey\ *) exit 0 ;;
    partial-ca-digest:dgst\ *)
        "$OPENSSL_REAL" "$@"
        exit 1
        ;;
    invalid-ca-digest:dgst\ *) printf 'SHA2-256(stdin)= invalid\n'; exit 0 ;;
esac
exec "$OPENSSL_REAL" "$@"
EOS
  check_preflight() {
    docker exec "$W" sh -ec '
      KUBECTL_REAL=$(command -v kubectl)
      OPENSSL_REAL=$(command -v openssl)
      export PATH=/opt/migrate-preflight:$PATH KUBECTL_REAL PREFLIGHT_CASE="$1"
      export OPENSSL_REAL
      export DBUS_SYSTEM_BUS_ADDRESS=unix:path=/run/krab-preflight-no-system-bus
      if [ "$(command -v kubectl)" != /opt/migrate-preflight/kubectl ]; then
        echo "Migration test kubectl wrapper is missing from PATH" >&2
        exit 1
      fi
      shift
      sh /opt/deploy/migrate.sh --check "$@"
    ' sh "$@"
  }
  reject_preflight() {
    local scenario=$1 expected=$2 out
    shift 2
    if out=$(check_preflight "$scenario" "$@" 2>&1) || [[ "$out" != *"$expected"* ]]; then
      printf 'Expected migration preflight to fail with %s, got:\n%s\n' "$expected" "$out" >&2
      return 1
    fi
  }
  reject_preflight runtime-error 'cannot read container runtime for node w1'
  reject_preflight partial-runtime-error 'cannot read container runtime for node w1'
  reject_preflight missing-runtime 'node w1 has no reported container runtime'
  reject_preflight already-krab 'w1 already runs krab'
  for scenario in cri-o-runtime docker-runtime missing-containerd-version; do
    reject_preflight "$scenario" 'node w1 must report a containerd runtime with a version before migration'
  done
  reject_preflight cordon-error 'cannot verify whether node w1 is cordoned'
  reject_preflight partial-cordon-error 'cannot verify whether node w1 is cordoned'
  reject_preflight uncordoned 'drain it first: kubectl drain w1'
  reject_preflight missing-cordon 'drain it first: kubectl drain w1'
  reject_preflight pod-list-error 'cannot list pods on w1 to verify the drain'
  reject_preflight kubeadm-config-error 'cannot read kubeadm-config to determine the pod CIDR'
  reject_preflight partial-kubeadm-config-error 'cannot read kubeadm-config to determine the pod CIDR'
  reject_preflight missing-pod-subnet 'cannot read the pod CIDR, pass --cluster-cidr'
  reject_preflight invalid-pod-subnet 'cluster pod CIDR must be an IPv4 network address'
  reject_preflight invalid-pod-subnet 'cluster pod CIDR must be an IPv4 network address' --force
  for cidr in 10.256.0.0/16 10.42.0.0/33 fd42::/56 10.42.0.0; do
    reject_preflight kubeadm-config-error 'cluster pod CIDR must be an IPv4 network address' --cluster-cidr "$cidr"
  done
  check_preflight dual-stack-pod-subnet
  reject_preflight kubeconfig-error 'cannot read the API server from the current context'
  reject_preflight partial-kubeconfig-error 'cannot read the API server from the current context' --force
  for scenario in missing-server http-server; do
    reject_preflight "$scenario" 'must specify an HTTPS API server'
  done
  out=$(check_preflight current-context-server)
  [[ "$out" == *'server https://127.0.0.1:7443,'* ]] || {
    printf 'Expected the API server from the current kubeconfig context, got:\n%s\n' "$out" >&2
    exit 1
  }
  for scenario in missing-ca partial-ca-key partial-key-der empty-key-der partial-ca-digest invalid-ca-digest; do
    reject_preflight "$scenario" 'cannot compute the discovery CA pin'
  done
  reject_preflight missing-ca 'cannot compute the discovery CA pin' --force
  reject_preflight node-cidr-error 'cannot read assigned pod CIDRs for node w1'
  reject_preflight partial-node-cidr-error 'cannot read assigned pod CIDRs for node w1'
  reject_preflight missing-node-cidr 'node w1 has no assigned pod CIDRs' --cluster-cidr "$POD_SUBNET"
  reject_preflight missing-node-cidr 'node w1 has no assigned pod CIDRs' \
    --agent-args '--native-subnet 10.42.1.0/24 --native-pod6-cidr auto'
  reject_preflight missing-node-cidr 'node w1 has no assigned pod CIDRs' \
    --agent-args '--native-subnet 10.42.1.0/24 --native-subnet auto'
  reject_preflight missing-node-cidr 'node w1 has no assigned pod CIDRs' \
    --agent-args "--native-subnet 10.42.1.0/24 --native-pod6-cidr 'auto'"
  reject_preflight missing-node-cidr 'node w1 has no assigned pod CIDRs' \
    --agent-args "--native-subnet 10.42.1.0/24 --native-seccomp-profile '--native-subnet' --native-pod6-cidr auto"
  reject_preflight missing-node-cidr 'node w1 has no assigned pod CIDRs' \
    --agent-args "--native-seccomp-profile '/etc/profiles/test --native-subnet 10.42.1.0/24 profile.json'"
  reject_preflight ipv6-primary-node-cidr 'node w1 has an IPv6-primary pod CIDR'
  for scenario in broad-node-cidr narrow-node-cidr host-node-cidr; do
    reject_preflight "$scenario" 'node w1 primary pod CIDR must be an IPv4 network address with prefix /8 through /29'
  done
  reject_preflight conflicting-node-cidrs 'node w1 has conflicting spec.podCIDR and spec.podCIDRs[0]'
  reject_preflight narrow-node-cidr 'node w1 primary pod CIDR must be an IPv4 network address with prefix /8 through /29' --force
  reject_preflight node-cidr-error 'agent arguments must be on one line' \
    --agent-args $'--native-subnet 10.42.1.0/24\n--cluster-dns'
  check_preflight node-cidr-error --agent-args '--native-subnet 10.42.1.0/24'
  check_preflight node-cidr-error --agent-args "'--native-subnet' '10.42.1.0/24'"
  check_preflight node-cidr-error --agent-args "--native-subnet 10.42.1.0/24 --native-seccomp-profile '/etc/profiles/test --native-pod6-cidr auto profile.json'"
  check_preflight legacy-node-cidr
  check_preflight list-node-cidr
  check_preflight matching-node-cidrs
  reject_preflight missing-ip 'node w1 has no InternalIP'
  reject_preflight unreadable-ip 'cannot read InternalIP for node w1'
  reject_preflight krab-node-list-error 'cannot list krab nodes to determine whether WireGuard is required'
  reject_preflight partial-krab-node-list-error 'cannot list krab nodes to determine whether WireGuard is required'
  for scenario in cni-list-error partial-cni-list-error; do
    reject_preflight "$scenario" 'cannot list CNI configurations in /etc/cni/net.d'
    reject_preflight "$scenario" 'cannot list CNI configurations in /etc/cni/net.d' --force
  done
  out=$(check_preflight kubeadm-config-error --cluster-cidr "$POD_SUBNET")
  [[ "$out" == *"pod CIDR $POD_SUBNET"* ]] || {
    printf 'Expected explicit pod CIDR %s, got:\n%s\n' "$POD_SUBNET" "$out" >&2
    exit 1
  }
  docker exec "$W" rm /opt/migrate-preflight/{kubeconfig,kubectl,ls,openssl}
  docker exec "$W" systemctl is-active --quiet kubelet
  echo "Passed migration preflight checks for the API server in the current kubeconfig context"
  echo "Passed migration preflight refusal on a failed CNI listing"
  echo "Passed migration preflight refusal when the discovery CA pin cannot be computed"
  echo "Passed migration preflight checks for runtime, cordon status, cluster and node pod CIDRs, InternalIP, and pod and node lists"

  docker exec "$W" mkdir -p /etc/krab/agent.env
  if out=$(echo abcdef.0123456789abcdef | docker exec -i "$W" sh /opt/deploy/migrate.sh "${AA[@]}" 2>&1) ||
      [[ "$out" != *'/etc/krab/agent.env'* || "$out" == *'stopping kubelet'* ]]; then
    printf 'Expected migration to fail while writing agent.env, got:\n%s\n' "$out" >&2
    exit 1
  fi
  docker exec "$W" rmdir /etc/krab/agent.env
  docker exec "$W" systemctl is-active --quiet kubelet
  for fw in iptables ip6tables; do
    docker exec "$W" "$fw" -A KUBE-KEEP-TEST -p tcp --dport 12347 -j DROP
  done
  docker exec "$W" sh /opt/deploy/migrate.sh --rollback
  for fw in iptables ip6tables; do
    docker exec "$W" "$fw" -C KUBE-KEEP-TEST -p tcp --dport 12347 -j DROP
    docker exec "$W" "$fw" -D KUBE-KEEP-TEST -p tcp --dport 12347 -j DROP
  done
  echo "Passed rollback after failed migration preparation"

  docker exec -i "$W" sh -c 'cat > /opt/migrate-preflight/crictl && chmod +x /opt/migrate-preflight/crictl' <<'EOS'
#!/bin/sh
case "$CRI_FAILURE:$*" in
  list:pods\ -q) echo partial-sandbox-id; exit 1 ;;
  list:stopp\ *|list:rmp\ *) touch /opt/migrate-preflight/cri-cleanup-attempted; exit 1 ;;
  remove:stopp\ *) exit 0 ;;
  remove:rmp\ -f\ *) exit 1 ;;
esac
exec "$CRICTL_REAL" "$@"
EOS
  docker exec -i "$W" sh -c 'cat > /opt/migrate-preflight/kubectl && chmod +x /opt/migrate-preflight/kubectl' <<'EOS'
#!/bin/sh
case "$*" in
  *'label node w1 krab.io/agent-')
    if [ "$CRI_FAILURE" = list ]; then
      if [ ! -f /opt/migrate-preflight/rollback-label-error ]; then
        touch /opt/migrate-preflight/rollback-label-error
        exit 1
      fi
      test -f /opt/migrate-preflight/rollback-status-retried || exit 1
      touch /opt/migrate-preflight/rollback-label-retried
    fi
    ;;
  *'jsonpath={.status.nodeInfo.containerRuntimeVersion}{"|"}'*)
    case "$CRI_FAILURE" in
      list)
        if [ ! -f /opt/migrate-preflight/rollback-status-error ]; then
          touch /opt/migrate-preflight/rollback-status-error
          printf 'containerd://fixture|True'
          exit 1
        fi
        touch /opt/migrate-preflight/rollback-status-retried
        ;;
      remove)
        printf 'containerd://fixture|False'
        exit 0
        ;;
    esac
    ;;
esac
exec "$KUBECTL_REAL" "$@"
EOS
  docker exec -i "$W" sh -c 'cat > /opt/migrate-preflight/sleep && chmod +x /opt/migrate-preflight/sleep' <<'EOS'
#!/bin/sh
[ "$CRI_FAILURE:$*" = remove:3 ] || exec "$SLEEP_REAL" "$@"
EOS
  for failure in list remove; do
    if out=$(echo abcdef.0123456789abcdef | docker exec -i -e CRI_FAILURE="$failure" "$W" sh -ec '
      CRICTL_REAL=$(command -v crictl)
      KUBECTL_REAL=$(command -v kubectl)
      SLEEP_REAL=$(command -v sleep)
      export PATH=/opt/migrate-preflight:$PATH CRICTL_REAL KUBECTL_REAL SLEEP_REAL
      [ "$(command -v crictl)" = /opt/migrate-preflight/crictl ]
      exec sh /opt/deploy/migrate.sh "$@"
    ' sh "${AA[@]}" 2>&1) ||
        [[ "$out" != *"could not $failure containerd pod sandboxes"* || "$out" == *"starting krab"* ]]; then
      printf 'Expected migration to roll back on CRI sandbox %s failure, got:\n%s\n' "$failure" "$out" >&2
      exit 1
    fi
    if [[ $failure == list ]]; then
      docker exec "$W" test -f /opt/migrate-preflight/rollback-status-retried
      docker exec "$W" test -f /opt/migrate-preflight/rollback-label-retried
      grep -q 'kubelet restored' <<<"$out"
    elif [[ "$out" != *"kubelet did not become Ready"* || "$out" == *"kubelet restored"* ]]; then
      printf 'Expected automatic rollback to report that kubelet readiness could not be confirmed, got:\n%s\n' "$out" >&2
      exit 1
    fi
    docker exec "$W" test ! -e /opt/migrate-preflight/cri-cleanup-attempted
    docker exec "$W" test ! -e /etc/krab/join-token
    wait_until docker exec "$W" systemctl is-active --quiet kubelet
    docker exec "$W" systemctl is-active --quiet containerd
    check_firewall_rule iptables
    check_firewall_rule ip6tables
    echo "Passed automatic rollback with a failed CRI sandbox $failure"
  done
  docker exec "$W" rm /opt/migrate-preflight/{crictl,kubectl,sleep,rollback-status-error,rollback-status-retried,rollback-label-error,rollback-label-retried}
  echo "Passed automatic rollback readiness checks after failed and non-Ready Node status reads"
  echo "Passed automatic rollback after retrying a failed node label removal"

  docker exec -i "$W" sh -c 'cat > /opt/migrate-preflight/iptables-save && chmod +x /opt/migrate-preflight/iptables-save' <<'EOS'
#!/bin/sh
set -e
"$IPTABLES_SAVE_REAL" "$@"
if [ -f /etc/krab/migrate/iptables/iptables.v4 ]; then
  exit 1
fi
EOS
  if out=$(echo abcdef.0123456789abcdef | docker exec -i "$W" sh -ec '
    IPTABLES_SAVE_REAL=$(command -v iptables-save)
    export PATH=/opt/migrate-preflight:$PATH IPTABLES_SAVE_REAL
    [ "$(command -v iptables-save)" = /opt/migrate-preflight/iptables-save ]
    exec sh /opt/deploy/migrate.sh "$@"
  ' sh "${AA[@]}" 2>&1) ||
      [[ "$out" != *"could not clean IPv4 firewall rules"* ||
         "$out" != *"kubelet restored"* || "$out" == *"starting krab"* ]]; then
    printf 'Expected migration to roll back on firewall cleanup read failure, got:\n%s\n' "$out" >&2
    exit 1
  fi
  docker exec "$W" rm /opt/migrate-preflight/iptables-save
  docker exec "$W" test ! -e /etc/krab/migrate/iptables/iptables.v4
  docker exec "$W" test ! -e /etc/krab/join-token
  wait_until docker exec "$W" systemctl is-active --quiet kubelet
  docker exec "$W" systemctl is-active --quiet containerd
  check_firewall_rule iptables
  check_firewall_rule ip6tables
  echo "Passed automatic rollback with a failed IPv4 firewall cleanup read"

  docker exec "$W" iptables -A KUBE-KEEP-TEST -p tcp --dport 12349 -j DROP
  docker exec "$W" sh -ec 'mkdir -p /etc/krab/migrate && iptables-save > /etc/krab/migrate/iptables.v4'
  docker exec "$W" iptables -D KUBE-KEEP-TEST -p tcp --dport 12349 -j DROP
  docker exec -i "$W" sh -c 'cat > /opt/migrate-preflight/iptables-save && chmod +x /opt/migrate-preflight/iptables-save' <<'EOS'
#!/bin/sh
exit 1
EOS
  if out=$(echo abcdef.0123456789abcdef | docker exec -i "$W" sh -ec '
    export PATH=/opt/migrate-preflight:$PATH
    [ "$(command -v iptables-save)" = /opt/migrate-preflight/iptables-save ]
    exec sh /opt/deploy/migrate.sh "$@"
  ' sh "${AA[@]}" 2>&1) ||
      [[ "$out" != *"could not save IPv4 firewall rules"* || "$out" != *"kubelet restored"* ||
         "$out" == *"starting krab"* ]]; then
    printf 'Expected migration to roll back on a failed IPv4 snapshot save, got:\n%s\n' "$out" >&2
    exit 1
  fi
  docker exec "$W" rm /opt/migrate-preflight/iptables-save
  docker exec "$W" test ! -e /etc/krab/join-token
  docker exec "$W" test ! -e /etc/krab/migrate/iptables/iptables.v4
  wait_until docker exec "$W" systemctl is-active --quiet kubelet
  docker exec "$W" systemctl is-active --quiet containerd
  docker exec "$W" iptables -C KUBE-KEEP-TEST -p tcp --dport 12349 -j DROP
  check_firewall_rule iptables
  check_firewall_rule ip6tables
  docker exec "$W" rm /etc/krab/migrate/iptables.v4
  docker exec "$W" iptables -D KUBE-KEEP-TEST -p tcp --dport 12349 -j DROP
  echo "Passed rollback importing the operator firewall backup after a failed IPv4 snapshot save"

  docker exec -i "$W" sh -c \
    'mkdir -p /etc/systemd/system/kubelet.service.d && cat > /etc/systemd/system/kubelet.service.d/99-stop-hang.conf && systemctl daemon-reload' <<'EOS'
[Service]
ExecStop=/bin/sleep 600
TimeoutStopSec=10
EOS
  if out=$(docker exec "$CP" kubeadm token create | docker exec -i "$W" sh /opt/deploy/migrate.sh "${AA[@]}" 2>&1); then
    echo "migration with a kubelet stop that timed out succeeded" >&2
    exit 1
  fi
  echo "$out"
  grep -q 'could not stop kubelet: systemd timed out' <<<"$out"
  grep -q 'kubelet restored' <<<"$out"
  [[ "$out" != *"starting krab"* ]]
  docker exec "$W" test ! -e /etc/krab/join-token
  docker exec "$W" rm -f /etc/systemd/system/kubelet.service.d/99-stop-hang.conf
  docker exec "$W" systemctl daemon-reload
  [[ $(runtime) == containerd://* ]]
  wait_until docker exec "$W" systemctl is-active --quiet kubelet
  docker exec "$W" systemctl is-active --quiet containerd
  check_firewall_rule iptables
  check_firewall_rule ip6tables
  echo "Passed automatic rollback with a kubelet stop that timed out"

  docker exec -i "$W" sh -c 'cat > /opt/migrate-preflight/systemctl && chmod +x /opt/migrate-preflight/systemctl' <<'EOS'
#!/bin/sh
if [ "$*" = "is-active --quiet kubelet" ]; then
  printf 'active\n'
  exit 0
fi
exec "$SYSTEMCTL_REAL" "$@"
EOS
  if out=$(echo abcdef.0123456789abcdef | docker exec -i "$W" sh -ec '
    SYSTEMCTL_REAL=$(command -v systemctl)
    export PATH=/opt/migrate-preflight:$PATH SYSTEMCTL_REAL
    [ "$(command -v systemctl)" = /opt/migrate-preflight/systemctl ]
    exec sh /opt/deploy/migrate.sh "$@"
  ' sh "${AA[@]}" 2>&1) ||
      [[ "$out" != *"kubelet is still active"* || "$out" != *"kubelet restored"* ||
         "$out" == *"starting krab"* ]]; then
    printf 'Expected migration to abort with kubelet still active after stop, got:\n%s\n' "$out" >&2
    exit 1
  fi
  docker exec "$W" rm /opt/migrate-preflight/systemctl
  docker exec "$W" test ! -e /etc/krab/join-token
  [[ $(runtime) == containerd://* ]]
  wait_until docker exec "$W" systemctl is-active --quiet kubelet
  docker exec "$W" systemctl is-active --quiet containerd
  check_firewall_rule iptables
  check_firewall_rule ip6tables
  echo "Passed automatic rollback with kubelet still active after stop"

  docker exec -i "$W" sh -c 'cat > /opt/migrate-preflight/systemctl && chmod +x /opt/migrate-preflight/systemctl' <<'EOS'
#!/bin/sh
set -e
"$SYSTEMCTL_REAL" "$@"
if [ "$*" = "stop kubelet" ]; then
  for fw in iptables ip6tables; do
    "$fw" -A KUBE-KEEP-TEST -p tcp --dport 12348 -j DROP
  done
fi
EOS
  docker exec -i "$W" sh -c 'cat > /opt/migrate-preflight/kubectl && chmod +x /opt/migrate-preflight/kubectl' <<'EOS'
#!/bin/sh
set -e
case "$*" in
  *'jsonpath={.status.nodeInfo.containerRuntimeVersion}{"|"}'*)
    if [ ! -f /opt/migrate-preflight/status-error-seen ]; then
      touch /opt/migrate-preflight/status-error-seen
      printf 'krab-native://fixture|True'
      exit 1
    fi
    ;;
esac
exec "$KUBECTL_REAL" "$@"
EOS
  migrate_cmd=(sh -ec '
    SYSTEMCTL_REAL=$(command -v systemctl)
    KUBECTL_REAL=$(command -v kubectl)
    export PATH=/opt/migrate-preflight:$PATH SYSTEMCTL_REAL KUBECTL_REAL
    [ "$(command -v systemctl)" = /opt/migrate-preflight/systemctl ]
    [ "$(command -v kubectl)" = /opt/migrate-preflight/kubectl ]
    exec sh /opt/deploy/migrate.sh "$@"
  ' sh)
fi
if out=$(echo abcdef.0123456789abcdef | docker exec -i "$W" "${migrate_cmd[@]}" "${AA[@]}" 2>&1); then
  echo "migration with a bad token succeeded" >&2
  exit 1
fi
echo "$out"
grep -q "stopping kubelet" <<<"$out"
grep -q "starting krab" <<<"$out"
grep -q "kubelet restored" <<<"$out"
[[ $(runtime) == containerd://* ]]
wait_until docker exec "$W" systemctl is-active --quiet kubelet
check_firewall_rule iptables
check_firewall_rule ip6tables
if [[ $CNI == ptp ]]; then
  docker exec "$W" test -f /opt/migrate-preflight/status-error-seen
  grep -q 'krab did not become Ready' <<<"$out"
  docker exec "$W" rm /opt/migrate-preflight/systemctl /opt/migrate-preflight/kubectl /opt/migrate-preflight/status-error-seen
  for fw in iptables ip6tables; do
    docker exec "$W" "$fw" -C KUBE-KEEP-TEST -p tcp --dport 12348 -j DROP
    docker exec "$W" "$fw" -D KUBE-KEEP-TEST -p tcp --dport 12348 -j DROP
  done
  echo "Passed automatic rollback with firewall changes during kubelet shutdown"
  echo "Passed migration readiness check with a failed Node status read"
fi
echo "Passed automatic rollback"

# Containers krab creates after the move start after this timestamp; a kubelet
# status written before it (possibly stale "Running") can never pass the gates.
MIG_MIN=$(date -u +%Y-%m-%dT%H:%M:%SZ)
if [[ $CNI == ptp ]]; then
  docker exec "$W" sh -ec 'ip6tables-save > /etc/krab/migrate/iptables.v6'
  docker exec -i "$W" sh -c 'cat > /opt/migrate-preflight/ip6tables-save && chmod +x /opt/migrate-preflight/ip6tables-save' <<'EOS'
#!/bin/sh
echo "incomplete snapshot"
exit 1
EOS
  migration=$(docker exec "$CP" kubeadm token create | docker exec -i "$W" sh -ec '
    export PATH=/opt/migrate-preflight:$PATH
    [ "$(command -v ip6tables-save)" = /opt/migrate-preflight/ip6tables-save ]
    sh /opt/deploy/migrate.sh "$@"
  ' sh "${AA[@]}")
  echo "$migration"
  grep -q 'could not save IPv6 firewall rules' <<<"$migration"
  docker exec "$W" test ! -e /etc/krab/migrate/iptables/iptables.v6
  check_firewall_rule ip6tables
  docker exec "$W" ip6tables -A KUBE-KEEP-TEST -p tcp --dport 12346 -j DROP
else
  docker exec "$CP" kubeadm token create | docker exec -i "$W" sh /opt/deploy/migrate.sh "${AA[@]}"
  if docker exec "$W" ip6tables -S KUBE-KEEP-TEST; then
    echo "Expected the IPv6 chain to be removed during migration" >&2
    exit 1
  fi
fi
[[ $(runtime) == krab-native://* ]]
if docker exec "$W" iptables -S KUBE-KEEP-TEST; then
  echo "Expected the IPv4 chain to be removed during migration" >&2
  exit 1
fi
approve() {
  local csr
  csr=$(kc get csr --no-headers -o custom-columns=N:.metadata.name,S:.spec.signerName,C:.status.conditions |
    awk '$1 ~ /^csr-krab-w1-/ && $2 == "kubernetes.io/kubelet-serving" && $3 == "<none>" { print $1 }')
  [[ -n $csr ]] && kc certificate approve $csr
}
wait_until approve
if [[ $CNI == ptp ]]; then routes; fi
kc uncordon w1
# Ready=True with the named container running since MIG_MIN: proves the pod is
# live under krab, not a kubelet status left over from before the move.
cni_ready() {
  kc -n "$1" get pods -o json --field-selector spec.nodeName=w1 2>/dev/null |
    jq -e --arg c "$2" --arg t "$MIG_MIN" '
      [.items[] | select(any(.status.containerStatuses[]?; .name == $c))] |
      length == 1 and
      ((.[0].status.containerStatuses | map(select(.name == $c))[0].state.running.startedAt // "") > $t) and
      (([.[0].status.conditions[] | select(.type == "Ready")][0].status // "") == "True")
    ' >/dev/null
}
if [[ $CNI == flannel ]]; then
  wait_until cni_ready kube-flannel kube-flannel
  echo "Passed kube-flannel under krab"
fi
if [[ $CNI == calico ]]; then
  wait_until cni_ready kube-system calico-node
  echo "Passed calico-node under krab"
  # Honest gate for the BGP advertisement: cp must learn w1's pod subnet from
  # bird (via w1's eth0), not from the docker bridge default route; crosses
  # alone would pass either way.
  pod_cidr=$(kc get node w1 -o jsonpath='{.spec.podCIDR}')
  bgp_route() { docker exec "$CP" ip route show "$pod_cidr" | grep -qE "via $SUBNET\.3"; }
  # Self-proof for the log: the exact cp route line plus w1's bird master
  # table, printed on success and on failure alike, so the run shows the
  # direct interface route bird really re-advertises. birdcl is the v3.29
  # client, birdc4 the old name.
  bgp_evidence() {
    echo "BGP evidence: cp ip route show $pod_cidr: $(docker exec "$CP" ip route show "$pod_cidr" 2>&1)" >&2
    local p
    p=$(kc -n kube-system get pods -o name --field-selector spec.nodeName=w1 2>/dev/null | grep calico-node | head -1) || p=
    if [[ -n $p ]]; then
      kc -n kube-system exec "${p#pod/}" -c calico-node -- sh -c \
        'birdcl show route || birdc4 show route' 2>&1 | head -80 >&2 || true
    fi
    return 0
  }
  if wait_until bgp_route; then bgp_evidence; echo "Passed BGP route for the krab pod subnet"
  else bgp_evidence; exit 1; fi
fi
check_app
crosses
echo "Passed migration to krab"

drain
if [[ $CNI == ptp ]]; then
  docker exec "$W" systemctl is-active --quiet krab-agent
  docker exec "$W" mv /etc/krab/agent.env /etc/krab/agent.env.saved
  rollback_status=0
  rollback=$(docker exec "$W" sh /opt/deploy/migrate.sh --rollback 2>&1) || rollback_status=$?
  docker exec "$W" mv /etc/krab/agent.env.saved /etc/krab/agent.env
  if [[ $rollback_status == 0 || "$rollback" != *"restore writable /etc/krab/agent.env and retry with --rollback"* ]]; then
    printf 'Expected rollback to report the missing agent.env, got:\n%s\n' "$rollback" >&2
    exit 1
  fi
  docker exec "$W" sh -ec '
    systemctl is-active --quiet krab-agent
    if systemctl is-active --quiet kubelet || systemctl is-active --quiet containerd; then
      echo "Rollback started the old runtime without configuring krab teardown" >&2
      exit 1
    fi
    ip link show krab0
    test -s /etc/krab/migrate/iptables/iptables.v4
  '
  echo "Passed rollback refusal without agent.env"

  docker exec "$W" systemctl stop krab-agent
  docker exec "$W" ip link show krab0
  marker=/var/lib/krab-agent/native/containers/krab_default_pending_app/launch
  docker exec "$W" mkdir -p "${marker%/*}"
  docker exec "$W" touch "$marker"
  if rollback=$(docker exec "$W" sh /opt/deploy/migrate.sh --rollback 2>&1) ||
      [[ "$rollback" != *"krab launch is still pending"* ]]; then
    printf 'Expected rollback to preserve the pending launch, got:\n%s\n' "$rollback" >&2
    exit 1
  fi
  docker exec "$W" sh -ec '
    if systemctl is-active --quiet kubelet || systemctl is-active --quiet containerd; then
      echo "Rollback started the old runtime while krab had a pending launch" >&2
      exit 1
    fi
    ip link show krab0
    test -s /etc/krab/migrate/iptables/iptables.v4
    test -f "$1"
    rm "$1"
    rmdir "${1%/*}"
    systemctl start krab-agent
  ' sh "$marker"
  echo "Passed rollback refusal with a pending launch"

  docker exec -i "$W" sh -c 'cat > /opt/migrate-preflight/iptables-restore && chmod +x /opt/migrate-preflight/iptables-restore' <<'EOS'
#!/bin/sh
exit 1
EOS
  docker exec -i "$W" sh -c 'cat > /opt/migrate-preflight/systemctl && chmod +x /opt/migrate-preflight/systemctl' <<'EOS'
#!/bin/sh
if [ "$*" = "enable --now $FAIL_START" ]; then
    exit 1
fi
if [ "$*" = 'enable --now kubelet' ]; then
    echo 'unexpected kubelet start after containerd failure' >&2
    exit 1
fi
exec "$SYSTEMCTL_REAL" "$@"
EOS
  for service in containerd kubelet; do
    if rollback=$(docker exec "$W" sh -ec '
      SYSTEMCTL_REAL=$(command -v systemctl)
      export PATH=/opt/migrate-preflight:$PATH SYSTEMCTL_REAL FAIL_START="$1"
      sh /opt/deploy/migrate.sh --rollback
    ' sh "$service" 2>&1) ||
        [[ "$rollback" != *"could not enable and start $service, retry with --rollback"* ||
           "$rollback" == *"unexpected kubelet start after containerd failure"* ]]; then
      printf 'Expected rollback to report failure starting %s, got:\n%s\n' "$service" "$rollback" >&2
      exit 1
    fi
    docker exec "$W" test -s /etc/krab/migrate/iptables/iptables.v4
    echo "Passed rollback with a failed $service start"
  done
  docker exec "$W" rm /opt/migrate-preflight/systemctl
  if rollback=$(docker exec "$W" sh -ec '
    export PATH=/opt/migrate-preflight:$PATH
    [ "$(command -v iptables-restore)" = /opt/migrate-preflight/iptables-restore ]
    sh /opt/deploy/migrate.sh --rollback
  ' 2>&1) || [[ "$rollback" != *"kubelet is Ready but firewall restoration is incomplete"* ]]; then
    printf 'Expected the IPv4 restore to fail with kubelet Ready, got:\n%s\n' "$rollback" >&2
    exit 1
  fi
  docker exec "$W" test -s /etc/krab/migrate/iptables/iptables.v4
  for flags in '' --force; do
    if out=$(docker exec "$W" sh /opt/deploy/migrate.sh --check ${flags:+"$flags"} 2>&1) ||
        [[ "$out" != *"firewall snapshots are pending, run --rollback before migrating again"* ]]; then
      printf 'Expected preflight to require a rollback retry, got:\n%s\n' "$out" >&2
      exit 1
    fi
  done
  echo "Passed preflight refusal with a pending firewall snapshot"
  docker exec -i "$W" sh -c 'cat > /opt/migrate-preflight/kubectl && chmod +x /opt/migrate-preflight/kubectl' <<'EOS'
#!/bin/sh
case "$*" in
  *'label node w1 krab.io/agent-') exit 1 ;;
esac
exec "$KUBECTL_REAL" "$@"
EOS
  kc label node w1 krab.io/agent=true --overwrite
  if rollback=$(docker exec "$W" sh -ec '
    KUBECTL_REAL=$(command -v kubectl)
    export PATH=/opt/migrate-preflight:$PATH KUBECTL_REAL
    sh /opt/deploy/migrate.sh --rollback
  ' 2>&1) || [[ "$rollback" != *"kubelet is Ready but could not remove krab.io/agent"* || "$rollback" == *"kubectl uncordon"* ]]; then
    printf 'Expected rollback to report the failed node label removal, got:\n%s\n' "$rollback" >&2
    exit 1
  fi
  kc get node w1 -o json | jq -e '.metadata.labels["krab.io/agent"] == "true" and .spec.unschedulable' >/dev/null
  docker exec "$W" rm /opt/migrate-preflight/kubectl
elif [[ $CNI == flannel ]]; then
  docker exec "$W" sh -ec '
    cd /etc/krab/migrate
    mv iptables/iptables.v4 iptables/iptables.v6 .
    rmdir iptables
  '
fi
docker exec "$W" sh /opt/deploy/migrate.sh --rollback
[[ $(runtime) == containerd://* ]]
kc get node w1 -o json | jq -e '.metadata.labels | has("krab.io/agent") | not' >/dev/null
check_firewall_rule iptables
check_firewall_rule ip6tables
if [[ $CNI == ptp ]]; then
  docker exec "$W" sh /opt/deploy/migrate.sh --check
  docker exec "$W" ip6tables -C KUBE-KEEP-TEST -p tcp --dport 12346 -j DROP
  echo "Passed retried IPv4 restore and rollback without an IPv6 snapshot"
  echo "Passed rollback retry after restoring node label updates"
elif [[ $CNI == flannel ]]; then
  echo "Passed rollback with legacy IPv4 and IPv6 snapshots"
fi
for fw in iptables ip6tables; do
  docker exec "$W" "$fw" -A KUBE-KEEP-TEST -p tcp --dport 12347 -j DROP
done
docker exec "$W" sh /opt/deploy/migrate.sh --rollback
for fw in iptables ip6tables; do
  check_firewall_rule "$fw"
  docker exec "$W" "$fw" -C KUBE-KEEP-TEST -p tcp --dport 12347 -j DROP
done
echo "Passed repeated rollback with new firewall rules"
if [[ $CNI == ptp ]]; then routes; fi
kc uncordon w1
if [[ $CNI == flannel ]]; then
  wait_until kc -n kube-flannel rollout status daemonset/kube-flannel-ds --timeout=30s
fi
if [[ $CNI == calico ]]; then
  wait_until kc -n kube-system rollout status daemonset/calico-node --timeout=30s
fi
check_app
crosses
check_firewall_rule iptables
check_firewall_rule ip6tables
echo "Passed rollback to kubelet"
