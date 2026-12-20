#!/bin/bash
set -euo pipefail
source "$(dirname "$0")/ghcr-cred.sh"
cd "$(dirname "$0")"
VARIANT=${VARIANT:?kubeadm, k3s or krab}
KRAB_VERSION=${KRAB_VERSION:-v0.2.10}
K8S_MINOR=${K8S_MINOR:-v1.34}
KIND_NODE_IMAGE=${KIND_NODE_IMAGE:-kindest/node:v1.34.0}
K3S_VERSION=${K3S_VERSION:-v1.34.1+k3s1}
FLANNEL_VERSION=${FLANNEL_VERSION:-v0.28.11}
BUSYBOX_IMAGE='ghcr.io/telotonet/krab-busybox:1.37'
PODS=${PODS:-20}
SETTLE=${SETTLE:-180}
PF_RSS=${PF_RSS:-0}
PF_CONNECTIONS=12
CSI_SYSTEMD_DRIVER=${CSI_SYSTEMD_DRIVER:-}
SHUTDOWN_LOGIND=${SHUTDOWN_LOGIND:-0}
SHUTDOWN_GRACE=${SHUTDOWN_GRACE:-40}
POD6_CIDR=${POD6_CIDR:-}
DUAL_STACK=${DUAL_STACK:-0}
KRAB=${KRAB:-}
if [[ -n $KRAB ]]; then
  [[ $VARIANT == krab ]] || { echo "KRAB is only supported for the krab variant" >&2; exit 1; }
  [[ $KRAB = /* && -f $KRAB && -x $KRAB ]] || { echo "KRAB must be an absolute path to an executable: $KRAB" >&2; exit 1; }
fi
if [[ $PF_RSS != [01] ]]; then echo "PF_RSS must be 0 or 1" >&2; exit 1; fi
if [[ $PF_RSS == 1 ]]; then
  [[ $VARIANT == krab ]] || { echo "PF_RSS is only supported for the krab variant" >&2; exit 1; }
  [[ $PODS =~ ^[1-9][0-9]*$ && $PODS -ge $PF_CONNECTIONS ]] ||
    { echo "PF_RSS requires at least $PF_CONNECTIONS pods" >&2; exit 1; }
fi
if [[ -n $CSI_SYSTEMD_DRIVER ]]; then
  [[ $VARIANT == krab && -n $KRAB && $CSI_SYSTEMD_DRIVER = /* && -x $CSI_SYSTEMD_DRIVER && $PF_RSS == 0 ]] ||
    { echo "CSI_SYSTEMD_DRIVER requires a CSI-enabled KRAB, an absolute driver executable path, and PF_RSS=0" >&2; exit 1; }
  source ./csi-systemd.sh
fi
if [[ $SHUTDOWN_LOGIND != [01] ]]; then echo "SHUTDOWN_LOGIND must be 0 or 1" >&2; exit 1; fi
if [[ $SHUTDOWN_LOGIND == 1 ]]; then
  [[ $VARIANT == krab && -n $KRAB && $PF_RSS == 0 && -z $CSI_SYSTEMD_DRIVER ]] ||
    { echo "SHUTDOWN_LOGIND requires a logind-enabled KRAB, no CSI_SYSTEMD_DRIVER, and PF_RSS=0" >&2; exit 1; }
  [[ $SHUTDOWN_GRACE =~ ^[0-9]+$ && $SHUTDOWN_GRACE -ge 30 ]] ||
    { echo "SHUTDOWN_GRACE must be a whole number of seconds of at least 30" >&2; exit 1; }
  SHUTDOWN_INHIBIT_MAX=$((SHUTDOWN_GRACE * 2))
  source ./shutdown-logind.sh
fi
if [[ -n $POD6_CIDR ]]; then
  [[ $VARIANT == krab ]] || { echo "POD6_CIDR is only supported for the krab variant" >&2; exit 1; }
fi
DUAL_SVC=${DUAL_SVC:-0}
if [[ $DUAL_STACK != [01] ]]; then echo "DUAL_STACK must be 0 or 1" >&2; exit 1; fi
if [[ $DUAL_SVC != [01] ]]; then echo "DUAL_SVC must be 0 or 1" >&2; exit 1; fi
if [[ $DUAL_SVC == 1 && $DUAL_STACK != 1 ]]; then echo "DUAL_SVC requires DUAL_STACK" >&2; exit 1; fi
if [[ $DUAL_STACK == 1 ]]; then
  [[ $VARIANT == krab && -n $KRAB && -z $POD6_CIDR && -z $CSI_SYSTEMD_DRIVER && $SHUTDOWN_LOGIND == 0 && $PF_RSS == 0 ]] ||
    { echo "DUAL_STACK requires a candidate KRAB for the krab variant and no other feature toggles" >&2; exit 1; }
fi
STATIC_PODS=${STATIC_PODS:-0}
if [[ $STATIC_PODS != [01] ]]; then echo "STATIC_PODS must be 0 or 1" >&2; exit 1; fi
if [[ $STATIC_PODS == 1 ]]; then
  [[ $VARIANT == krab && -n $KRAB && -z $POD6_CIDR && -z $CSI_SYSTEMD_DRIVER && $SHUTDOWN_LOGIND == 0 && $PF_RSS == 0 && $DUAL_STACK == 0 ]] ||
    { echo "STATIC_PODS requires a candidate KRAB for the krab variant and no other feature toggles" >&2; exit 1; }
fi
CHURN=${CHURN:-0}
if [[ ! $CHURN =~ ^[0-9]+$ ]]; then echo "CHURN must be a whole number of rolling restarts" >&2; exit 1; fi
if (( CHURN > 0 )); then
  [[ $VARIANT == krab && -z $POD6_CIDR && -z $CSI_SYSTEMD_DRIVER && $SHUTDOWN_LOGIND == 0 && $PF_RSS == 0 && $DUAL_STACK == 0 && $STATIC_PODS == 0 ]] ||
    { echo "CHURN requires the krab variant and no other feature toggles" >&2; exit 1; }
fi
SMAPS=${SMAPS:-0}
CHURN_PHASES=${CHURN_PHASES:-0}
CHURN_FAULTS=${CHURN_FAULTS:-off}
if [[ $SMAPS != [01] ]]; then echo "SMAPS must be 0 or 1" >&2; exit 1; fi
if [[ $CHURN_PHASES != [01] ]]; then echo "CHURN_PHASES must be 0 or 1" >&2; exit 1; fi
if [[ $CHURN_PHASES == 1 && $SMAPS != 1 ]]; then echo "CHURN_PHASES requires SMAPS" >&2; exit 1; fi
case $CHURN_FAULTS in
  off) ;;
  control|record)
    [[ $CHURN_PHASES == 1 && $CHURN =~ ^([1-9]|1[0-9]|2[0-4])$ ]] ||
      { echo "CHURN_FAULTS requires CHURN_PHASES and 1 to 24 rollouts" >&2; exit 1; } ;;
  *) echo "CHURN_FAULTS must be off, control or record" >&2; exit 1 ;;
esac
CHURN_HEAP=${CHURN_HEAP:-off}
case $CHURN_HEAP in
  off) ;;
  control|record)
    [[ $CHURN_PHASES == 1 && $CHURN_FAULTS == off && $PODS == 20 &&
       $CHURN =~ ^([1-9]|1[0-9]|2[0-4])$ && ${HEAP_PROBE:-} = /* && -f $HEAP_PROBE ]] ||
      { echo "CHURN_HEAP requires CHURN_PHASES, 20 pods, 1 to 24 rollouts, HEAP_PROBE and no fault trace" >&2; exit 1; } ;;
  *) echo "CHURN_HEAP must be off, control or record" >&2; exit 1 ;;
esac
if [[ $SMAPS == 1 ]]; then
  [[ $CHURN -gt 0 && -n $KRAB ]] ||
    { echo "SMAPS requires CHURN and a local KRAB binary" >&2; exit 1; }
  BUSYBOX_IMAGE='ghcr.io/telotonet/krab-busybox@sha256:aa0fa572d0630601cc88d8f42cd617c4703cef2448bef4a1dbfdcd7c64c39e8a'
fi
INSTALL_LIFECYCLE=${INSTALL_LIFECYCLE:-0}
if [[ $INSTALL_LIFECYCLE != [01] ]]; then echo "INSTALL_LIFECYCLE must be 0 or 1" >&2; exit 1; fi
if [[ $INSTALL_LIFECYCLE == 1 ]]; then
  [[ $VARIANT == krab && -n $KRAB && $PODS == 1 && -z $POD6_CIDR && -z $CSI_SYSTEMD_DRIVER && $SHUTDOWN_LOGIND == 0 && $PF_RSS == 0 && $DUAL_STACK == 0 && $STATIC_PODS == 0 && $CHURN == 0 ]] ||
    { echo "INSTALL_LIFECYCLE requires a candidate KRAB, one Pod, no churn and no other feature toggles" >&2; exit 1; }
  [[ $KRAB_VERSION =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]] ||
    { echo "INSTALL_LIFECYCLE requires a published release tag in KRAB_VERSION" >&2; exit 1; }
fi
KUBELET_PROXY=0
if [[ $PF_RSS == 1 || -n $CSI_SYSTEMD_DRIVER || $SHUTDOWN_LOGIND == 1 || $DUAL_STACK == 1 || $INSTALL_LIFECYCLE == 1 ]]; then KUBELET_PROXY=1; fi
VM_MEM=${VM_MEM:-1024}
OUT=${OUT:-$PWD/vm-$VARIANT.txt}
NODE=worker-1gb
CP=krab-vm-cp
NET=krab-vm-net
CPIP=172.32.89.2
NETGW=172.32.89.1
POD_SUBNET=10.244.0.0/16
SERVICE_SUBNET=10.96.0.0/12
if [[ $DUAL_STACK == 1 ]]; then
  POD_SUBNET=10.244.0.0/16,fd00:10:244::/63
  SERVICE_SUBNET=10.96.0.0/12,fd00:10:96::/112
fi
TMP=$(mktemp -d)
chmod 700 "$TMP"

kc() { docker exec "$CP" kubectl "$@"; }
kci() { docker exec -i "$CP" kubectl "$@"; }
vm() { ssh -q -i "$TMP/key" -p 2222 -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o ServerAliveInterval=15 ubuntu@127.0.0.1 "$@"; }
RSS_CMD='pid=$(systemctl show -p MainPID --value krab-agent); test "$pid" -gt 0 && grep -E "^(VmRSS|RssAnon|RssFile):" "/proc/$pid/status"'

cleanup() {
  local status=$? j
  for j in $(jobs -p); do kill "$j" 2>/dev/null || true; done
  if (( status != 0 )); then
    kc get nodes,pods -A -o wide >&2 || true
    kc get events -A --sort-by=.lastTimestamp 2>/dev/null | tail -40 >&2 || true
    vm 'sudo journalctl --no-pager -n 60 -u kubelet -u k3s-agent -u krab-agent' >&2 || true
    if [[ -n $CSI_SYSTEMD_DRIVER ]]; then
      vm 'sudo journalctl --no-pager -n 40 -u krab-csi-fixture' >&2 || true
    fi
    if [[ $SHUTDOWN_LOGIND == 1 ]]; then
      vm 'sudo journalctl --no-pager -n 40 -u systemd-logind -u krab-agent' >&2 || true
    fi
    sudo tail -30 "$TMP/serial.log" >&2 || true
  fi
  [ -f "$TMP/qemu.pid" ] && sudo kill "$(sudo cat "$TMP/qemu.pid")" 2>/dev/null || true
  docker rm -fv "$CP" >/dev/null 2>&1 || true
  docker network rm "$NET" >/dev/null 2>&1 || true
  sudo rm -rf "$TMP"
}
trap cleanup EXIT

wait_until() {
  local deadline=$((SECONDS + ${WAIT:-300}))
  until "$@" >/dev/null 2>&1; do
    [ "$SECONDS" -lt "$deadline" ] || { echo "Timed out waiting for $*" >&2; return 1; }
    sleep 3
  done
}

base=https://cloud-images.ubuntu.com/noble/current
img=noble-server-cloudimg-amd64.img
curl -fsSL --retry 3 "$base/$img" -o "$TMP/$img"
curl -fsSL --retry 3 "$base/SHA256SUMS" | grep " \*$img\$" | (cd "$TMP" && sha256sum --check)
qemu-img create -q -f qcow2 -b "$TMP/$img" -F qcow2 "$TMP/disk.qcow2" 12G
ssh-keygen -q -t ed25519 -N '' -f "$TMP/key"
cat > "$TMP/user-data" <<EOC
#cloud-config
hostname: $NODE
ssh_authorized_keys: ["$(cat "$TMP/key.pub")"]
EOC
echo "instance-id: $NODE" > "$TMP/meta-data"
cloud-localds "$TMP/seed.img" "$TMP/user-data" "$TMP/meta-data"
qemu_net='user,id=n0,hostfwd=tcp:127.0.0.1:2222-:22'
krab_args=''
if [[ $KUBELET_PROXY == 1 ]]; then
  docker network create --subnet 172.32.89.0/24 --gateway "$NETGW" "$NET" >/dev/null
  qemu_net+=",hostfwd=tcp:$NETGW:10250-:10250"
  krab_args=" --node-ip $NETGW"
fi
sudo qemu-system-x86_64 -enable-kvm -cpu host -smp 2 -m "$VM_MEM" \
  -drive "file=$TMP/disk.qcow2,if=virtio" -drive "file=$TMP/seed.img,if=virtio,format=raw" \
  -netdev "$qemu_net" -device virtio-net-pci,netdev=n0 \
  -display none -serial "file:$TMP/serial.log" -pidfile "$TMP/qemu.pid" -daemonize
wait_until vm true
vm 'sudo cloud-init status --wait' >/dev/null || true
if [[ $CHURN_FAULTS != off ]]; then
  vm 'sudo timeout 120 apt-get -o Acquire::Retries=3 update &&
    sudo timeout 120 apt-get -o DPkg::Lock::Timeout=60 install -y --no-install-recommends "linux-tools-$(uname -r)"'
  vm 'perf version'
fi
if [[ $CHURN_HEAP != off ]]; then
  vm 'sudo timeout 120 apt-get -o Acquire::Retries=3 update &&
    sudo timeout 120 apt-get -o DPkg::Lock::Timeout=60 install -y --no-install-recommends libjemalloc2'
fi
sleep "$SETTLE"

printf '### workload image %s\n' "$BUSYBOX_IMAGE" > "$OUT"
[[ -z $POD6_CIDR ]] || printf '### pod6 %s\n' "$POD6_CIDR" >> "$OUT"
[[ $DUAL_STACK == 0 ]] || echo '### dual-stack' >> "$OUT"
[[ $DUAL_SVC == 0 ]] || echo '### dual-stack services and DNS' >> "$OUT"
[[ $STATIC_PODS == 0 ]] || echo '### static Pods' >> "$OUT"
show() { printf '$ %s\n' "$1" >> "$OUT"; vm "$1" >> "$OUT"; echo >> "$OUT"; }
agent_pid() { vm 'systemctl show -p MainPID --value krab-agent'; }
smaps_pid=
snapshot() {
  local pid
  echo "### $1" >> "$OUT"
  vm 'sudo systemctl stop packagekit 2>/dev/null; sync; echo 3 | sudo tee /proc/sys/vm/drop_caches' >/dev/null
  sleep 5
  show 'free -m'
  show 'ps -eo rss,comm --sort=-rss | head -n 16'
  if [[ $VARIANT == krab && $1 != clean ]]; then
    if [[ $SMAPS == 1 ]]; then
      pid=$(agent_pid)
      [[ $pid =~ ^[1-9][0-9]*$ && $pid == "${smaps_pid:-$pid}" ]] ||
        { echo "smaps $1: expected the same running krab-agent" >&2; return 1; }
      smaps_pid=$pid
    fi
    show "$RSS_CMD"
    if [[ $SMAPS == 1 ]]; then
      printf 'smaps pid=%s\n' "$smaps_pid" >> "$OUT"
      vm "sudo awk -f - /proc/$smaps_pid/smaps" < worker-smaps.awk >> "$OUT"
      [[ $(agent_pid) == "$smaps_pid" ]] ||
        { echo "smaps $1: krab-agent restarted during the snapshot" >&2; return 1; }
      echo >> "$OUT"
    fi
  fi
  echo "### $1 totals" >> "$OUT"
  show "sudo awk '/^(MemTotal|MemAvailable|AnonPages|Slab):/' /proc/meminfo"
  show "ps -eo comm= | grep -c shim || true"
}
snapshot clean

if [[ $KUBELET_PROXY == 0 ]]; then
  docker network create --subnet 172.32.89.0/24 "$NET" >/dev/null
fi
node_ready() { [[ "$(kc get node "$NODE" -o jsonpath='{.status.conditions[?(@.type=="Ready")].status}')" == True ]]; }
apt_k8s() {
  vm "sudo mkdir -p /etc/apt/keyrings && curl -fsSL https://pkgs.k8s.io/core:/stable:/$K8S_MINOR/deb/Release.key | sudo gpg --dearmor -o /etc/apt/keyrings/k8s.gpg && echo 'deb [signed-by=/etc/apt/keyrings/k8s.gpg] https://pkgs.k8s.io/core:/stable:/$K8S_MINOR/deb/ /' | sudo tee /etc/apt/sources.list.d/k8s.list >/dev/null && sudo apt-get update -qq && sudo DEBIAN_FRONTEND=noninteractive apt-get install -y -qq $* >/dev/null"
}

if [[ $VARIANT == k3s ]]; then
  TOKEN=$(openssl rand -hex 16)
  docker run -d --name "$CP" --privileged --network "$NET" --ip $CPIP -e K3S_TOKEN="$TOKEN" "rancher/k3s:${K3S_VERSION/+/-}" server \
    --disable=traefik --disable=servicelb --disable=metrics-server --disable=local-storage --disable=coredns \
    --disable-agent --egress-selector-mode=disabled --advertise-address=$CPIP --tls-san=$CPIP >/dev/null
  wait_until kc get --raw /readyz
  vm "curl -fsSL --retry 3 https://github.com/k3s-io/k3s/releases/download/${K3S_VERSION/+/%2B}/k3s -o k3s && sudo install -m 755 k3s /usr/local/bin/k3s && rm k3s"
  printf 'K3S_URL=https://%s:6443\nK3S_TOKEN=%s\n' "$CPIP" "$TOKEN" | vm 'sudo sh -c "umask 077; cat > /etc/k3s-agent.env"'
  vm 'sudo systemd-run --unit k3s-agent -p EnvironmentFile=/etc/k3s-agent.env -p Delegate=yes -p KillMode=process /usr/local/bin/k3s agent' >/dev/null
else
  docker run -d --name "$CP" --hostname cp --privileged --cgroupns=private --security-opt seccomp=unconfined --security-opt apparmor=unconfined \
    --tmpfs /tmp --tmpfs /run --volume /var -v /lib/modules:/lib/modules:ro -e KUBECONFIG=/etc/kubernetes/admin.conf \
    --network "$NET" --ip $CPIP "$KIND_NODE_IMAGE" >/dev/null
  wait_until docker exec "$CP" systemctl is-active containerd
  docker exec -i "$CP" sh -c 'cat > /tmp/kubeadm.yaml' <<EOY
apiVersion: kubeadm.k8s.io/v1beta4
kind: InitConfiguration
nodeRegistration:
  name: cp
  criSocket: unix:///run/containerd/containerd.sock
  kubeletExtraArgs:
  - {name: node-ip, value: $CPIP}
localAPIEndpoint: {advertiseAddress: $CPIP, bindPort: 6443}
---
apiVersion: kubeadm.k8s.io/v1beta4
kind: ClusterConfiguration
networking: {podSubnet: "$POD_SUBNET", serviceSubnet: "$SERVICE_SUBNET"}
apiServer: {certSANs: ["$CPIP"]}
---
apiVersion: kubelet.config.k8s.io/v1beta1
kind: KubeletConfiguration
cgroupDriver: systemd
failSwapOn: false
localStorageCapacityIsolation: false
imageGCHighThresholdPercent: 100
evictionHard: {"nodefs.available": "0%", "nodefs.inodesFree": "0%", "imagefs.available": "0%"}
EOY
  docker exec "$CP" kubeadm init --config /tmp/kubeadm.yaml --skip-phases=preflight,addon/coredns >"$TMP/init.log" 2>&1 || { tail -30 "$TMP/init.log" >&2; exit 1; }
  wait_until kc get --raw /readyz
  JOIN=$(docker exec "$CP" kubeadm token create --print-join-command 2>/dev/null)
  TOKEN=$(sed -n 's/.*--token \([^ ]*\).*/\1/p' <<<"$JOIN")
  HASH=$(sed -n 's/.*--discovery-token-ca-cert-hash \(sha256:[0-9a-f]*\).*/\1/p' <<<"$JOIN")
  patch_affinity() {
    kc -n "$1" patch daemonset "$2" --type merge -p '{"spec":{"template":{"spec":{"affinity":{"nodeAffinity":{"requiredDuringSchedulingIgnoredDuringExecution":{"nodeSelectorTerms":[{"matchExpressions":[{"key":"krab.io/agent","operator":"DoesNotExist"}]}]}}}}}}}' >/dev/null
  }
  curl -fsSL --retry 3 "https://github.com/flannel-io/flannel/releases/download/$FLANNEL_VERSION/kube-flannel.yml" | kci apply -f - >/dev/null
  if [[ $VARIANT == kubeadm ]]; then
    vm 'sudo modprobe br_netfilter overlay; printf "br_netfilter\noverlay\n" | sudo tee /etc/modules-load.d/k8s.conf >/dev/null; printf "net.ipv4.ip_forward=1\nnet.bridge.bridge-nf-call-iptables=1\n" | sudo tee /etc/sysctl.d/k8s.conf >/dev/null; sudo sysctl -q --system'
    apt_k8s containerd kubelet kubeadm
    vm 'sudo mkdir -p /etc/containerd && containerd config default | sed "s/SystemdCgroup = false/SystemdCgroup = true/; s#bin_dir = \"/usr/lib/cni\"#bin_dir = \"/opt/cni/bin\"#; s#bin_dirs = \[\"/usr/lib/cni\"\]#bin_dirs = [\"/opt/cni/bin\"]#" | sudo tee /etc/containerd/config.toml >/dev/null && sudo systemctl restart containerd'
    vm "sudo kubeadm join $CPIP:6443 --token $TOKEN --discovery-token-ca-cert-hash $HASH --node-name $NODE" >"$TMP/join.log" 2>&1 || { tail -30 "$TMP/join.log" >&2; exit 1; }
  else
    patch_affinity kube-system kube-proxy
    patch_affinity kube-flannel kube-flannel-ds
    kci apply -f - >/dev/null < ../deploy/cluster/krab-agent-rbac.yaml
    tar -C .. -czf - deploy | vm 'tar -xzf -'
    vm "sudo DEBIAN_FRONTEND=noninteractive sh -c 'command -v nft >/dev/null || { apt-get update -qq && apt-get install -y -qq nftables >/dev/null; }' && sudo KRAB_VERSION=$KRAB_VERSION sh deploy/install.sh >/dev/null"
    if [[ -n $CSI_SYSTEMD_DRIVER ]]; then
      install_csi_systemd_driver
      krab_args+=" --csi-driver hostpath.csi.k8s.io --csi-socket /var/lib/krab-csi-fixture/driver.sock"
    fi
    if [[ $SHUTDOWN_LOGIND == 1 ]]; then
      krab_args+=" --allow-host-path /var/lib/krab-shutdown --shutdown-grace $SHUTDOWN_GRACE"
      install_logind_shutdown
    fi
    if [[ -n $POD6_CIDR ]]; then
      krab_args+=" --native-pod6-cidr $POD6_CIDR"
    fi
    if [[ $DUAL_STACK == 1 ]]; then
      krab_args+=' --native-pod6-cidr auto'
    fi
    if [[ $STATIC_PODS == 1 ]]; then
      krab_args+=' --static-pods /var/lib/krab-agent/static-pods'
      vm 'sudo mkdir -p /var/lib/krab-agent/static-pods'
      for n in static-a static-b; do
        vm "sudo tee /var/lib/krab-agent/static-pods/$n.yaml >/dev/null" <<EOY
apiVersion: v1
kind: Pod
metadata:
  name: $n
spec:
  containers:
  - name: c
    image: $BUSYBOX_IMAGE
    command: ["sleep", "infinity"]
EOY
      done
    fi
    printf 'KRAB_SERVER=https://%s:6443\nKRAB_CA_HASH=%s\nKRAB_CLUSTER_CIDR=10.244.0.0/16\nKRAB_ARGS=--node-name %s --native-allow-cidr %s/32%s\n' "$CPIP" "$HASH" "$NODE" "$CPIP" "$krab_args" | vm 'sudo sh -c "umask 077; cat > /etc/krab/agent.env"'
    printf '%s' "$TOKEN" | vm 'sudo sh -c "umask 077; cat > /etc/krab/join-token"'
    if [[ -n $KRAB && $INSTALL_LIFECYCLE == 0 ]]; then
      candidate_hash=$(sha256sum < "$KRAB")
      installed_hash=$(vm 'sudo tee /usr/local/bin/krab >/dev/null && sha256sum < /usr/local/bin/krab' < "$KRAB")
      [[ "$candidate_hash" == "$installed_hash" ]] || { echo "Candidate binary checksum mismatch" >&2; exit 1; }
      printf '### krab candidate\n%s\n' "$installed_hash" >> "$OUT"
    fi
    if [[ $CHURN_HEAP != off ]]; then
      vm 'sudo tee /usr/local/lib/krab-worker-heap.so >/dev/null' < "$HEAP_PROBE"
      vm 'sudo tee /usr/local/lib/krab-worker-heap-sample.py >/dev/null' < worker-heap-sample.py
      vm 'sudo mkdir -p /etc/systemd/system/krab-agent.service.d'
      active=false
      if [[ $CHURN_HEAP == record ]]; then active=true; fi
      malloc_conf="abort_conf:true,narenas:1,tcache:false,dirty_decay_ms:0,muzzy_decay_ms:0"
      malloc_conf+=",prof:true,prof_active:$active,prof_accum:true,lg_prof_sample:18"
      vm 'sudo tee /etc/systemd/system/krab-agent.service.d/heap.conf >/dev/null' <<EOH
[Service]
RuntimeDirectory=krab-churn-heap
RuntimeDirectoryMode=0700
Environment=KRAB_CHURN_HEAP=$CHURN_HEAP
Environment=LD_PRELOAD=libjemalloc.so.2:/usr/local/lib/krab-worker-heap.so
Environment=MALLOC_CONF=$malloc_conf
EOH
      vm 'sudo systemctl daemon-reload'
      printf 'churn-heap mode=%s malloc_conf=%s\n' "$CHURN_HEAP" "$malloc_conf" >> "$OUT"
      show "dpkg-query -W libjemalloc2"
    fi
    vm 'sudo systemctl enable -q --now krab-agent'
  fi
fi

WAIT=420 wait_until node_ready
bench_cred kc default
if [[ $KUBELET_PROXY == 1 ]]; then
  approve_serving_csr() {
    local csr
    csr=$(kc get csr --no-headers -o 'custom-columns=NAME:.metadata.name,SIGNER:.spec.signerName,USER:.spec.username' |
      awk -v node="$NODE" '$2 == "kubernetes.io/kubelet-serving" && $3 == "system:node:" node && index($1, "csr-krab-" node "-") == 1 {print $1; exit}')
    [[ -n $csr ]] && kc certificate approve "$csr"
  }
  WAIT=120 wait_until approve_serving_csr
  WAIT=60 wait_until kc get --raw "/api/v1/nodes/$NODE/proxy/healthz"
fi
if [[ $STATIC_PODS == 1 ]]; then
  static_mirror_running() {
    local x
    for n in static-a static-b; do
      x=$(kc get pod "$n" -o jsonpath='{.status.phase} {.metadata.annotations.kubernetes\.io/config\.source} {.spec.nodeName}' 2>/dev/null)
      [[ $x == "Running file $NODE" ]] || return 1
    done
  }
  WAIT=420 wait_until static_mirror_running
  echo "Passed static Pod manifests mirrored to the API: Running with config.source=file on $NODE" >> "$OUT"
fi
sleep "$SETTLE"
snapshot idle
if [[ -n $CSI_SYSTEMD_DRIVER ]]; then
  run_csi_systemd | tee -a "$OUT"
  exit
fi
if [[ $SHUTDOWN_LOGIND == 1 ]]; then
  run_shutdown_logind | tee -a "$OUT"
  exit
fi

run_pod6_dual() {
  echo '### dual-stack diagnostics'
  kc get node cp "$NODE" -o jsonpath='{range .items[*]}{.metadata.name}: {.spec.podCIDR} {.spec.podCIDRs}{"\n"}{end}'
  kc -n kube-system get pod kube-controller-manager-cp -o jsonpath='{.spec.containers[0].command}' |
    tr ',' '\n' | grep -E 'cluster-cidr|allocate-node-cidrs|node-cidr-mask' || true
  kc -n kube-system get pod kube-apiserver-cp -o jsonpath='{.spec.containers[0].command}' |
    tr ',' '\n' | grep -E 'service-cluster-ip-range|feature-gates' || true
  kc -n kube-system logs ds/kube-proxy --tail=8 --all-containers || true
  kc -n kube-flannel logs ds/kube-flannel-ds --tail=8 --all-containers || true
  vm 'sudo cat /var/lib/krab-agent/native/net/ipam.json' || true
  kci apply -f - >/dev/null <<EOY
apiVersion: v1
kind: Pod
metadata: {name: p6a}
spec:
  nodeSelector: {kubernetes.io/hostname: $NODE}
  terminationGracePeriodSeconds: 1
  containers:
  - name: c
    image: $BUSYBOX_IMAGE
    command: ["sh", "-c", "nc -l -p 8080 -e cat; exec sleep infinity"]
    ports: [{containerPort: 8080}]
---
apiVersion: v1
kind: Pod
metadata: {name: p6b}
spec:
  nodeSelector: {kubernetes.io/hostname: $NODE}
  terminationGracePeriodSeconds: 1
  containers:
  - name: c
    image: $BUSYBOX_IMAGE
    command: ["sleep", "infinity"]
EOY
  p6_running() {
    [[ "$(kc get pod p6a -o jsonpath='{.status.phase}')" == Running &&
      "$(kc get pod p6b -o jsonpath='{.status.phase}')" == Running ]]
  }
  WAIT=420 wait_until p6_running
  local a4 a6 b6
  a4=$(kc get pod p6a -o jsonpath='{.status.podIP}')
  a6=$(kc get pod p6a -o jsonpath='{.status.podIPs[1].ip}')
  b6=$(kc get pod p6b -o jsonpath='{.status.podIPs[1].ip}')
  [[ $a4 == 10.244.* ]] || { echo "podIP lost the v4 primary: $a4" >&2; return 1; }
  local p6net
  p6net=$(kc get node "$NODE" -o jsonpath='{.spec.podCIDRs[1]}')
  for x in "$a6" "$b6"; do
    python3 -c 'import ipaddress,sys; sys.exit(0 if ipaddress.ip_address(sys.argv[1]) in ipaddress.ip_network(sys.argv[2]) else 1)' "$x" "$p6net" ||
      { echo "pod v6 $x outside the node podCIDRs[1] $p6net" >&2; return 1; }
  done
  [[ $a6 != "$b6" ]] ||
    { echo "podIPs missing distinct v6 addresses from the pod CIDR: $a6 $b6" >&2; return 1; }
  echo 'Passed dual-stack kubeadm assigns podCIDRs[1] to the agent and publishes podIPs with a v4 primary'
  local p6gw_hex
  p6gw_hex=$(kc get node "$NODE" -o jsonpath='{.spec.podCIDRs[1]}' |
    python3 -c 'import ipaddress,sys; print(format(int(ipaddress.ip_network(sys.stdin.read()).network_address) + 1, "032x"))')
  echo "pod gateway hex: $p6gw_hex"
  kc exec p6a -- sh -c "grep -qi $p6gw_hex /proc/net/ipv6_route" ||
    { echo "p6a has no IPv6 route through the pod gateway" >&2; return 1; }
  WAIT=60 wait_until kc exec p6b -- nc -w 3 -z "$a6" 8080
  echo 'Passed pods reach each other over IPv6 inside the node'
  vm 'sudo cat /var/lib/krab-agent/native/net/ipam.json' || true
  vm 'sudo journalctl --no-pager -u krab-agent' || true
}
run_dual_service() {
  kci apply -f - >/dev/null <<EOY
apiVersion: v1
kind: Pod
metadata: {name: p6c, labels: {dual-target: "1"}}
spec:
  nodeSelector: {kubernetes.io/hostname: $NODE}
  terminationGracePeriodSeconds: 1
  containers:
  - name: c
    image: $BUSYBOX_IMAGE
    command: ["sh", "-c", "while :; do nc -l -p 8080 -e sh -c 'printf svc-hit'; done"]
    ports: [{containerPort: 8080}]
---
apiVersion: v1
kind: Service
metadata: {name: dual}
spec:
  ipFamilyPolicy: PreferDualStack
  selector: {dual-target: "1"}
  ports: [{name: http, protocol: TCP, port: 8080, targetPort: 8080}]
EOY
  dual_ready() {
    [[ "$(kc get pod p6c -o jsonpath='{.status.phase}')" == Running ]] &&
      [[ -n "$(kc get svc dual -o jsonpath='{.spec.clusterIPs[1]}')" ]]
  }
  WAIT=120 wait_until dual_ready
  local vip4 vip6 v4gw gw6
  vip4=$(kc get svc dual -o jsonpath='{.spec.clusterIP}')
  vip6=$(kc get svc dual -o jsonpath='{.spec.clusterIPs[1]}')
  next_ip() {
    python3 -c 'import ipaddress,sys; print(ipaddress.ip_network(sys.argv[1]).network_address + 1)' "$1"
  }
  v4gw=$(next_ip "$(kc get node "$NODE" -o jsonpath='{.spec.podCIDR}')")
  gw6=$(next_ip "$(kc get node "$NODE" -o jsonpath='{.spec.podCIDRs[1]}')")
  echo "dual service clusterIPs: $vip4 $vip6; pod gateways: $v4gw $gw6"
  resolv=$(kc exec p6b -- cat /etc/resolv.conf)
  nameservers=$(printf '%s\n' "$resolv" | grep '^nameserver' || true)
  [[ "$nameservers" == "nameserver $v4gw
nameserver $gw6" ]] ||
    { echo "pod resolv.conf must list the v4 then the v6 cluster DNS, got: $resolv" >&2; return 1; }
  svc_hit() {
    local out
    out=$(kc exec p6b -- sh -c "nc -w 2 $1 8080" 2>/dev/null || true)
    [[ $out == *svc-hit* ]]
  }
  WAIT=120 wait_until svc_hit "$vip4"
  echo "Passed the IPv4 ClusterIP DNATs to the ready endpoint ($vip4:8080 -> the Pod)"
  WAIT=120 wait_until svc_hit "$vip6"
  echo "Passed the IPv6 ClusterIP DNATs to the ready endpoint ($vip6:8080 -> the Pod)"
  dns_answer() {
    local out
    out=$(kc exec p6b -- nslookup "-type=$2" dual.default.svc.cluster.local "$1" 2>/dev/null || true)
    [[ $out == *"$3"* ]]
  }
  WAIT=60 wait_until dns_answer "$v4gw" a "$vip4"
  echo "Passed the v4 cluster DNS answers A for the dual service"
  WAIT=60 wait_until dns_answer "$gw6" a "$vip4"
  WAIT=60 wait_until dns_answer "$gw6" aaaa "$vip6"
  echo "Passed the v6 gateway DNS answers AAAA for the dual service"
}
if [[ $DUAL_STACK == 1 ]]; then
  run_pod6_dual | tee -a "$OUT"
  if [[ $DUAL_SVC == 1 ]]; then
    run_dual_service | tee -a "$OUT"
    sleep "$SETTLE"
    snapshot idle-proxy
  else
    exit
  fi
fi

pod_workload='command: ["sleep", "infinity"]'
if [[ $PF_RSS == 1 ]]; then
  pod_workload='command: ["sh", "-c", "nc -l -p 8080 -e cat; exec sleep infinity"]
        ports: [{containerPort: 8080}]'
fi
kci apply -f - >/dev/null <<EOY
apiVersion: apps/v1
kind: Deployment
metadata: {name: bb}
spec:
  replicas: $PODS
  selector: {matchLabels: {app: bb}}
  template:
    metadata: {labels: {app: bb}}
    spec:
      nodeSelector: {kubernetes.io/hostname: $NODE}
      terminationGracePeriodSeconds: 1
      containers:
      - name: c
        image: $BUSYBOX_IMAGE
        $pod_workload
EOY
kc rollout status deployment/bb --timeout=420s >/dev/null
sleep "$SETTLE"
snapshot pods
if [[ $INSTALL_LIFECYCLE == 1 ]]; then
  source ./agent-install-lifecycle.sh
  exit
fi
if (( CHURN > 0 )); then
  churn_pid=$(agent_pid)
  [[ $churn_pid =~ ^[1-9][0-9]*$ && $churn_pid == "${smaps_pid:-$churn_pid}" ]] ||
    { echo "churn needs the same running krab-agent" >&2; exit 1; }
  churn_status="grep -E '^(VmRSS|VmHWM):' /proc/$churn_pid/status"
  if [[ $CHURN_FAULTS != off ]]; then
    churn_status="python3 -c 'import time; print(time.monotonic_ns())' && $churn_status"
    printf 'churn-faults mode=%s pid=%s\n' "$CHURN_FAULTS" "$churn_pid" >> "$OUT"
  fi
  if [[ $CHURN_FAULTS == record ]]; then
    vm "sudo systemd-run --unit=krab-churn-perf --property=Type=exec --property=RemainAfterExit=yes \
      --property=RuntimeMaxSec=55min --property=UMask=0077 \
      /usr/bin/perf record -e minor-faults:u -c 1 --call-graph fp,32 --clockid CLOCK_MONOTONIC --no-inherit \
      --max-size=64M -p $churn_pid -o /var/tmp/krab-churn-perf.data"
    WAIT=15 wait_until vm 'sudo test -s /var/tmp/krab-churn-perf.data &&
      test "$(systemctl show -p SubState --value krab-churn-perf)" = running'
  fi
  heap_sequence=0
  churn_sample() {
    local rollout=$1 phase=$2 sample rss hwm
    if [[ $CHURN_HEAP == off ]]; then
      sample=$(vm "$churn_status") || return 1
    else
      if [[ $CHURN_HEAP == record ]]; then heap_sequence=$((heap_sequence + 1)); fi
      sample=$(vm "sudo python3 /usr/local/lib/krab-worker-heap-sample.py $churn_pid $heap_sequence") || return 1
      if [[ $CHURN_HEAP == record ]]; then
        printf 'churn-heap %s %s %s\n' "$rollout" "$phase" "${sample##*$'\n'}" >> "$OUT"
      fi
    fi
    rss=$(sed -n 's/^VmRSS:[[:space:]]*\([0-9][0-9]*\) kB$/\1/p' <<<"$sample")
    hwm=$(sed -n 's/^VmHWM:[[:space:]]*\([0-9][0-9]*\) kB$/\1/p' <<<"$sample")
    [[ -n $rss && -n $hwm ]] ||
      { echo "churn $rollout $phase: no RSS sample for pid $churn_pid" >&2; return 1; }
    if [[ $CHURN_FAULTS != off || $CHURN_HEAP != off ]]; then
      [[ ${sample%%$'\n'*} =~ ^[0-9]+$ ]] || return 1
      printf 'churn-clock %s %s monotonic_ns=%s\n' "$rollout" "$phase" "${sample%%$'\n'*}" >> "$OUT"
    fi
    if [[ $phase == settled ]]; then
      if (( rss > max_rss )); then max_rss=$rss; fi
      printf 'churn %s rss=%s hwm=%s\n' "$rollout" "$rss" "$hwm" | tee -a "$OUT"
      printf '%s %s\n' "$rollout" "$rss" >> "$TMP/churn.tsv"
    else
      printf 'churn-phase %s %s rss=%s hwm=%s\n' "$rollout" "$phase" "$rss" "$hwm" >> "$OUT"
    fi
  }
  : > "$TMP/churn.tsv"
  max_rss=0
  for i in $(seq 1 "$CHURN"); do
    if [[ $CHURN_PHASES == 1 ]]; then churn_sample "$i" before-restart; fi
    kc rollout restart deployment/bb >/dev/null
    kc rollout status deployment/bb --timeout=300s >/dev/null
    if [[ $CHURN_PHASES == 1 ]]; then churn_sample "$i" ready; fi
    sleep 15
    [[ $(agent_pid) == "$churn_pid" ]] ||
      { echo "krab-agent restarted during the churn soak" >&2; exit 1; }
    churn_sample "$i" settled
  done
  if [[ $CHURN_FAULTS == record ]]; then
    vm 'test "$(systemctl show -p SubState --value krab-churn-perf)" = running &&
      sudo systemctl kill --signal=SIGINT krab-churn-perf' ||
      { vm 'sudo journalctl --no-pager -n 20 -u krab-churn-perf' >&2; exit 1; }
    WAIT=30 wait_until vm 'test "$(systemctl show -p SubState --value krab-churn-perf)" = exited &&
      test "$(systemctl show -p Result --value krab-churn-perf)" = success' ||
      { vm 'sudo journalctl --no-pager -n 20 -u krab-churn-perf' >&2; exit 1; }
    vm 'sudo journalctl --no-pager -o cat -u krab-churn-perf' >> "$OUT"
    vm 'sudo perf script -i /var/tmp/krab-churn-perf.data --ns --show-lost-events -F comm,pid,tid,time,event,ip,sym,dso' \
      > "$TMP/churn-faults.txt"
    grep -Eq 'minor-faults(:u)?:' "$TMP/churn-faults.txt"
    mv "$TMP/churn-faults.txt" "${OUT%.txt}-faults.txt"
    if ! loss=$(vm 'sudo env LC_ALL=C perf script -D -i /var/tmp/krab-churn-perf.data' | awk '
      /\]: PERF_RECORD_SAMPLE([[:space:]]|\(|:|$)/ { samples++ }
      /\]: PERF_RECORD_LOST(:|[[:space:]]|$)/ {
        if (sub(/^.*: lost:/, "") && /^[0-9]+$/) lost += $0
        else invalid = 1
      }
      /\]: PERF_RECORD_LOST_SAMPLES(:|[[:space:]]|$)/ {
        if (sub(/^.*: lost samples :/, "") && /^[0-9]+$/) lost_samples += $0
        else invalid = 1
      }
      END {
        if (invalid || !samples) exit 1
        printf "%.0f %.0f\n", lost, lost_samples
      }
    '); then
      echo "Cannot audit churn fault losses from perf data" >&2
      exit 1
    fi
    read -r lost lost_samples <<<"$loss"
    printf 'churn-faults loss PERF_RECORD_LOST=%s PERF_RECORD_LOST_SAMPLES=%s\n' \
      "$lost" "$lost_samples" | tee -a "$OUT"
    if [[ $lost != 0 || $lost_samples != 0 ]]; then
      echo "Churn fault trace has losses" >&2
      exit 1
    fi
    vm 'sudo rm /var/tmp/krab-churn-perf.data'
  fi
  if [[ $CHURN_HEAP == record ]]; then
    vm "sudo bash -ec 'cd /run/krab-churn-heap; profiles=(*.heap)
      test \"\${#profiles[@]}\" = $heap_sequence
      tar -czf - -- \"\${profiles[@]}\"'" > "$TMP/churn-heap.tar.gz"
    mv "$TMP/churn-heap.tar.gz" "${OUT%.txt}-heap.tar.gz"
  fi
  churn_restarts=$(kc get pods --field-selector "spec.nodeName=$NODE" -l app=bb -o jsonpath='{range .items[*]}{.status.containerStatuses[0].restartCount}{"\n"}{end}' | awk '{s+=$1} END {print s+0}')
  slope=$(awk 'NR <= 4 { next } { n++; x[n]=$1; y[n]=$2 } END {
      if (n < 4) { print "na"; exit }
      sx=0; sy=0; sxx=0; sxy=0
      for (i = 1; i <= n; i++) { sx += x[i]; sy += y[i]; sxx += x[i]*x[i]; sxy += x[i]*y[i] }
      printf "%.1f", (n*sxy - sx*sy) / (n*sxx - sx*sx)
    }' "$TMP/churn.tsv")
  churn_peak_budget=15360
  churn_slope_budget=40.0
  if [[ $CHURN_HEAP != off ]]; then
    churn_peak_budget=20480
    churn_slope_budget=128.0
  fi
  if (( churn_restarts != 0 )); then
    echo "Churn soak left $churn_restarts container restarts" >&2
    exit 1
  fi
  budget_error=
  if (( max_rss > churn_peak_budget )); then
    budget_error="Churn soak peak rss $max_rss KiB exceeds the 20-Pod budget $churn_peak_budget KiB"
  elif [[ $slope != na ]] && ! awk -v s="$slope" -v budget="$churn_slope_budget" 'BEGIN { exit !(s <= budget) }'; then
    budget_error="Churn soak rss grows $slope KiB per rolling restart, over the $churn_slope_budget KiB budget"
  fi
  if [[ -n $budget_error ]]; then
    printf '%s\n' "$budget_error" | tee -a "$OUT" >&2
    if [[ $CHURN_HEAP == control && -n ${GITHUB_OUTPUT:-} ]]; then
      printf 'heap_budget_exceeded=true\n' >> "$GITHUB_OUTPUT"
    fi
    exit 1
  fi
  echo "Passed churn: $CHURN rolling restarts, peak rss $max_rss KiB, slope $slope KiB/rollout, restarts $churn_restarts" | tee -a "$OUT"
  snapshot churn
fi
if [[ $DUAL_SVC == 1 ]]; then
  vm 'sudo systemctl stop krab-agent && sudo nft list table ip6 krab_svc >/dev/null'
  kc delete service dual --wait=true >/dev/null
  vm 'sudo systemctl start krab-agent'
  no_stale_service_table() {
    local tables
    tables=$(vm 'sudo nft list tables') || return 1
    ! grep -Fxq 'table ip6 krab_svc' <<< "$tables"
  }
  WAIT=120 wait_until no_stale_service_table
  echo 'Passed agent restart removes the stale IPv6 service table' | tee -a "$OUT"
fi
if [[ $PF_RSS == 1 ]]; then
  pid=$(vm 'systemctl show -p MainPID --value krab-agent')
  [[ $pid =~ ^[1-9][0-9]*$ ]]
  pf_log=$TMP/pf.log
  docker exec -i "$CP" timeout --kill-after=5 240 bash -s "$PODS" "$PF_CONNECTIONS" >"$pf_log" 2>&1 <<'EOS' &
set -euo pipefail
export KUBECTL_PORT_FORWARD_WEBSOCKETS=false
dir=$(mktemp -d)
pids=() fds=()
trap 'for pid in "${pids[@]}"; do kill "$pid" 2>/dev/null || true; done; rm -rf "$dir"' EXIT
names=$(kubectl get pods -l app=bb -o 'jsonpath={range .items[*]}{.metadata.name}{"\n"}{end}')
mapfile -t pods <<< "$names"
[[ ${#pods[@]} == "$1" ]] || { echo "Expected $1 Pods, got ${#pods[@]}" >&2; exit 1; }
pods=("${pods[@]:0:$2}")
for pod in "${pods[@]}"; do
  kubectl port-forward --address 127.0.0.1 "pod/$pod" :8080 >"$dir/$pod" 2>&1 &
  pids+=("$!")
done
deadline=$((SECONDS + 45))
for pod in "${pods[@]}"; do
  until port=$(sed -n 's/^Forwarding from 127\.0\.0\.1:\([0-9]*\) -> 8080$/\1/p' "$dir/$pod") && [[ -n $port ]]; do
    (( SECONDS < deadline )) || { cat "$dir/$pod" >&2; exit 1; }
    sleep 1
  done
  exec {fd}<>"/dev/tcp/127.0.0.1/$port"
  fds+=("$fd")
done
for round in 1 2 3 4; do
  for fd in "${fds[@]}"; do
    printf '%s\n' "$round" >&"$fd"
  done
  for fd in "${fds[@]}"; do
    if ! IFS= read -r -t 5 answer <&"$fd" || [[ $answer != "$round" ]]; then
      echo "Missing TCP echo in round $round" >&2
      exit 1
    fi
  done
  echo "PF_SAMPLE $round"
  sleep 15
done
EOS
  pf_pid=$!
  echo "### port-forward RSS (SPDY, $PF_CONNECTIONS connections, $PODS pods)" >>"$OUT"
  for round in 1 2 3 4; do
    deadline=$((SECONDS + 90))
    until grep -qx "PF_SAMPLE $round" "$pf_log"; do
      if ! kill -0 "$pf_pid" 2>/dev/null || (( SECONDS >= deadline )); then
        cat "$pf_log" >&2
        exit 1
      fi
      sleep 1
    done
    rss=$(vm "$RSS_CMD")
    [[ $(vm 'systemctl show -p MainPID --value krab-agent') == "$pid" ]]
    printf 'sample %s %s\n' "$round" "$rss" >>"$OUT"
  done
  wait "$pf_pid" || { cat "$pf_log" >&2; exit 1; }
  sleep 10
  rss=$(vm "$RSS_CMD")
  [[ $(vm 'systemctl show -p MainPID --value krab-agent') == "$pid" ]]
  printf 'after close %s\n' "$rss" >>"$OUT"
fi

{
  echo "### cluster"
  echo '$ kubectl get nodes -o wide'
  kc get nodes -o wide
  echo
  echo "\$ kubectl get pods -A -o wide --field-selector spec.nodeName=$NODE"
  kc get pods -A -o wide --field-selector "spec.nodeName=$NODE"
  echo
  echo "restarts: $(kc get pods -A --field-selector "spec.nodeName=$NODE" -o jsonpath='{range .items[*]}{.status.containerStatuses[0].restartCount}{"\n"}{end}' | awk '{s+=$1} END {print s+0}')"
} >> "$OUT"

cat "$OUT"
