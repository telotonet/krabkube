#!/bin/sh
set -eu

KC=/etc/kubernetes/kubelet.conf
CA=/etc/kubernetes/pki/ca.crt
CERT=/var/lib/kubelet/pki/kubelet-client-current.pem
STATE=/etc/krab/migrate
SNAPSHOT=$STATE/iptables
NATIVE=/var/lib/krab-agent/native
script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)

mode=migrate
force=
node=
cluster_cidr=
extra=
krab_bin=
youki_bin=
version=${KRAB_VERSION:-v0.2.10}

usage() {
    cat >&2 <<EOF
usage: kubeadm token create | sh $0 [options]
  --check               only run the preflight checks
  --rollback            return the node to kubelet and containerd
  --force               migrate even with an overlay CNI
  --node-name NAME      default: taken from the kubelet certificate
  --cluster-cidr CIDR   default: podSubnet from kubeadm-config
  --agent-args "ARGS"   extra krab agent flags
  --binaries KRAB YOUKI use local binaries instead of release $version
EOF
    exit 2
}

while [ $# -gt 0 ]; do
    case $1 in
        --check) mode=check ;;
        --rollback) mode=rollback ;;
        --force) force=1 ;;
        --node-name) node=${2:?}; shift ;;
        --cluster-cidr) cluster_cidr=${2:?}; shift ;;
        --agent-args) extra=${2:?}; shift ;;
        --binaries) krab_bin=${2:?}; youki_bin=${3:?}; shift 2 ;;
        *) usage ;;
    esac
    shift
done

die() { echo "migrate: $*" >&2; exit 1; }
say() { echo "migrate: $*"; }
k() { kubectl --kubeconfig="$KC" --request-timeout=20s "$@"; }

valid_ipv4_cidr() {
    printf '%s\n' "$1" | LC_ALL=C awk -v min="$2" -v max="$3" -F '[./]' '
        NR == 1 && /^[0-9]+\.[0-9]+\.[0-9]+\.[0-9]+\/[0-9]+$/ {
            for (i = 1; i <= 5; i++)
                if ($i !~ /^(0|[1-9][0-9]*)$/ || $i > (i == 5 ? max : 255))
                    next
            if ($5 < min)
                next
            address = (($1 * 256 + $2) * 256 + $3) * 256 + $4
            valid = address % (2 ^ (32 - $5)) == 0
        }
        END { exit !(NR == 1 && valid) }
    '
}

ca_pin() (
    public_key=$(openssl x509 -in "$CA" -pubkey -noout) || exit 1
    spki=$(mktemp /run/krab-migrate-ca.XXXXXX) || exit 1
    trap 'rm -f "$spki"' EXIT
    trap 'exit 1' HUP INT TERM
    printf '%s\n' "$public_key" | openssl pkey -pubin -outform der > "$spki" || exit 1
    [ -s "$spki" ] || exit 1
    digest=$(openssl dgst -sha256 < "$spki") || exit 1
    digest=${digest##* }
    case $digest in *[!0123456789abcdef]*) exit 1 ;; esac
    [ "${#digest}" -eq 64 ] || exit 1
    printf 'sha256:%s\n' "$digest"
)

agent_subnet_mode() (
    workdir=$(mktemp -d /run/krab-migrate-args.XXXXXX) || exit 1
    trap 'rm -f "$workdir/args" "$workdir/mode"; rmdir "$workdir"' EXIT
    trap 'exit 1' HUP INT TERM
    printf 'KRAB_ARGS=%s\n' "$args" > "$workdir/args" || exit 1
    systemd-run --quiet --collect --no-ask-password --service-type=oneshot \
        -p "EnvironmentFile=$workdir/args" -p "StandardOutput=file:$workdir/mode" \
        -p TimeoutStartSec=20s \
        /bin/sh -ec '
            subnet=auto
            pod6=
            while [ "$$#" -gt 1 ]; do
                case $$1:$$2 in
                    --native-subnet:--*|--native-pod6-cidr:--*) ;;
                    --native-subnet:*) subnet=$$2; shift ;;
                    --native-pod6-cidr:*) pod6=$$2; shift ;;
                esac
                shift
            done
            if [ "$$subnet" = auto ] || [ "$$pod6" = auto ]; then
                printf "auto\n"
            else
                printf "explicit\n"
            fi
        ' sh '$KRAB_ARGS' || exit 1
    cat "$workdir/mode"
)

[ "$(id -u)" -eq 0 ] || die "run as root"
[ -f "$KC" ] || die "$KC not found: this script moves kubeadm workers only"
for c in kubectl crictl openssl ip nft systemctl iptables-save iptables-restore curl; do
    command -v "$c" >/dev/null 2>&1 || die "$c is required"
done
[ -n "$node" ] || node=$(openssl x509 -in "$CERT" -noout -subject | sed -n 's/.*system:node:\([a-z0-9.-]*\).*/\1/p')
[ -n "$node" ] || die "cannot read the node name, pass --node-name"

if [ "$mode" != check ]; then
    command -v flock >/dev/null 2>&1 || die "flock is required"
    (umask 077; mkdir -p "$STATE")
    exec 9>"$STATE/lock"
    flock -n 9 || die "a migration or rollback is already running"
fi

runtime_version() { k get node "$node" -o jsonpath='{.status.nodeInfo.containerRuntimeVersion}' 2>/dev/null; }

wait_runtime() {
    i=0
    while [ "$i" -lt 60 ]; do
        if status=$(k get node "$node" -o jsonpath='{.status.nodeInfo.containerRuntimeVersion}{"|"}{.status.conditions[?(@.type=="Ready")].status}' 2>/dev/null); then
            case ${status%%|*} in
                "$1"*) [ "${status#*|}" = True ] && return 0 ;;
            esac
        fi
        i=$((i + 1))
        sleep 3
    done
    return 1
}

stage_snapshot() {
    mkdir -p "$1"
    rm -f "$1/iptables.v4" "$1/iptables.v6"
}

restore_table() {
    [ -f "$2" ] || return 0
    if [ ! -s "$2" ] || "$1" < "$2"; then
        rm -f "$2" && return 0
    fi
    say "could not restore or retire $2, retry with --rollback" >&2
    return 1
}

strip_table() {
    rules=$("$1") || return 1
    rules=$(printf '%s\n' "$rules" | sed -E "/$strip/d") || return 1
    [ -z "$rules" ] || "$2" <<EOF
$rules
EOF
}

stop_krab() {
    unit=$(systemctl show --property=LoadState --value krab-agent.service) ||
        die "could not inspect krab-agent.service"
    if [ "$unit" != not-found ]; then
        if systemctl is-active --quiet krab-agent; then
            sed -Ei '/^KRAB_ARGS=/ { /(^KRAB_ARGS=|[[:space:]])--teardown-on-exit([[:space:]]|$)/! s/$/ --teardown-on-exit/; }' /etc/krab/agent.env ||
                die "could not configure krab-agent teardown; restore writable /etc/krab/agent.env and retry with --rollback"
            systemctl restart krab-agent || die "could not restart krab-agent for teardown"
            sleep 10
        fi
        systemctl disable --now krab-agent >/dev/null ||
            die "could not disable and stop krab-agent, retry with --rollback"
    fi

    if [ -d "$NATIVE/containers" ]; then
        launch=$(find "$NATIVE/containers" -mindepth 2 -maxdepth 2 -name launch -print -quit) ||
            die "could not inspect krab launches"
        [ -z "$launch" ] ||
            die "krab launch is still pending at $launch; recover krab-agent and retry with --rollback"
    fi
    if [ -d "$NATIVE/youki" ]; then
        containers=$(/usr/local/bin/youki --root "$NATIVE/youki" list --quiet) ||
            die "could not inspect krab OCI state, retry with --rollback"
        [ -z "$containers" ] ||
            die "OCI containers remain; run '/usr/local/bin/youki --root $NATIVE/youki list' to inspect them, then resolve the remaining state and retry with --rollback"
    fi
    if [ -d "$NATIVE/net" ]; then
        /usr/local/bin/krab net-clean --native-root "$NATIVE" ||
            die "could not clean the krab network, retry with --rollback"
    fi
}

restore_kubelet() {
    stop_krab
    if ! systemctl is-active --quiet kubelet &&
        ! systemctl is-enabled --quiet kubelet &&
        [ ! -f "$SNAPSHOT/iptables.v4" ] && [ ! -f "$SNAPSHOT/iptables.v6" ]; then
        for f in iptables.v4 iptables.v6; do
            if [ -f "$SNAPSHOT.new/$f" ]; then
                if [ -s "$SNAPSHOT.new/$f" ]; then
                    mkdir -p "$SNAPSHOT"
                    mv -f "$SNAPSHOT.new/$f" "$SNAPSHOT/$f" ||
                        die "could not publish the staged firewall snapshot, retry with --rollback"
                else
                    rm -f "$SNAPSHOT.new/$f"
                fi
            fi
        done
        if [ ! -f "$SNAPSHOT/iptables.v4" ] && [ ! -f "$SNAPSHOT/iptables.v6" ] &&
            [ -f "$STATE/iptables.v4" ]; then
            stage_snapshot "$SNAPSHOT.import"
            cp "$STATE/iptables.v4" "$SNAPSHOT.import/iptables.v4"
            if [ -f "$STATE/iptables.v6" ] && [ ! "$STATE/iptables.v6" -ot "$STATE/iptables.v4" ]; then
                cp "$STATE/iptables.v6" "$SNAPSHOT.import/iptables.v6"
            fi
            mv -T "$SNAPSHOT.import" "$SNAPSHOT"
        fi
    fi
    restore_failed=
    restore_table iptables-restore "$SNAPSHOT/iptables.v4" || restore_failed=1
    restore_table ip6tables-restore "$SNAPSHOT/iptables.v6" || restore_failed=1
    systemctl enable --now containerd >/dev/null ||
        die "could not enable and start containerd, retry with --rollback"
    label_failed=
    k label node "$node" krab.io/agent- >/dev/null 2>&1 || label_failed=1
    systemctl enable --now kubelet >/dev/null ||
        die "could not enable and start kubelet, retry with --rollback"
    wait_runtime containerd:// ||
        die "kubelet did not become Ready, see journalctl -u kubelet and retry with --rollback"
    if [ -n "$label_failed" ]; then
        k label node "$node" krab.io/agent- >/dev/null ||
            die "kubelet is Ready but could not remove krab.io/agent from node $node, retry with --rollback"
    fi
}

if [ "$mode" = rollback ]; then
    umask 077
    say "returning $node to kubelet"
    restore_kubelet
    [ -z "$restore_failed" ] || die "kubelet is Ready but firewall restoration is incomplete"
    say "$node runs kubelet again. Run: kubectl uncordon $node"
    exit 0
fi

[ -f /sys/fs/cgroup/cgroup.controllers ] || die "cgroup v2 is required"
[ ! -e /etc/kubernetes/manifests/kube-apiserver.yaml ] || die "this is a control-plane node, move workers only"
runtime=$(runtime_version) || die "cannot read container runtime for node $node"
case $runtime in
    '') die "node $node has no reported container runtime" ;;
    krab-native://*) die "$node already runs krab" ;;
    containerd://?*) ;;
    *) die "node $node must report a containerd runtime with a version before migration" ;;
esac
unschedulable=$(k get node "$node" -o jsonpath='{.spec.unschedulable}') ||
    die "cannot verify whether node $node is cordoned"
[ "$unschedulable" = true ] ||
    die "drain it first: kubectl drain $node --ignore-daemonsets --delete-emptydir-data"
node_pods=$(k get pods -A --field-selector "spec.nodeName=$node" \
    -o jsonpath='{range .items[*]}{.metadata.namespace}/{.metadata.name} {.status.phase} {.metadata.ownerReferences[?(@.controller==true)].kind}{"\n"}{end}') ||
    die "cannot list pods on $node to verify the drain"
left=$(printf '%s\n' "$node_pods" |
    awk '$2 != "Succeeded" && $2 != "Failed" && $3 != "DaemonSet" && $3 != "Node" { print $1 }')
[ -z "$left" ] || die "pods are still on the node, drain it first: $(echo $left)"
k auth can-i list endpointslices.discovery.k8s.io >/dev/null 2>&1 ||
    die "run once on the cluster: kubectl apply -f deploy/cluster/krab-agent-rbac.yaml && sh deploy/cluster/exclude-kube-proxy.sh"
cni_configs=$(ls -1 /etc/cni/net.d/) || die "cannot list CNI configurations in /etc/cni/net.d"
overlay=$(printf '%s\n' "$cni_configs" | grep -Ei 'cilium|weave|antrea|canal' || true)
flannel=
calico=
if printf '%s\n' "$cni_configs" | grep -qi flannel; then
    if ip link show flannel.1 >/dev/null 2>&1 && [ -e /run/flannel/subnet.env ]; then
        flannel=1
    else
        overlay="$overlay flannel-config-without-flannel.1"
    fi
fi
if printf '%s\n' "$cni_configs" | grep -qi calico; then
    if ip link show tunl0 >/dev/null 2>&1; then
        calico=1
    else
        calico_containers=$(crictl ps --name calico-node -q) ||
            die "cannot list running calico-node containers with crictl"
        if [ -n "$calico_containers" ]; then
            calico=1
        else
            overlay="$overlay calico-config-without-calico-node"
        fi
    fi
fi
for vxlan_iface in vxlan.calico vxlan-v6.calico; do
    if ip link show dev "$vxlan_iface" >/dev/null 2>&1; then
        overlay="$overlay Calico-VXLAN($vxlan_iface)"
    fi
done
if [ -n "$overlay" ] && [ -z "$force" ]; then
    die "unsupported overlay CNI found ($(echo $overlay)). krab joins live Flannel VXLAN (flannel.1 + /run/flannel/subnet.env) and Calico with BGP routes. See docs/AGENT.md"
fi

if [ -z "$cluster_cidr" ]; then
    kubeadm_config=$(k -n kube-system get configmap kubeadm-config -o jsonpath='{.data.ClusterConfiguration}') ||
        die "cannot read kubeadm-config to determine the pod CIDR, pass --cluster-cidr"
    cluster_cidr=$(printf '%s\n' "$kubeadm_config" | sed -n 's/^ *podSubnet: *//p' | cut -d, -f1)
fi
[ -n "$cluster_cidr" ] || die "cannot read the pod CIDR, pass --cluster-cidr"
valid_ipv4_cidr "$cluster_cidr" 0 32 ||
    die "cluster pod CIDR must be an IPv4 network address in CIDR notation, check podSubnet or --cluster-cidr"
server=$(k config view --minify -o jsonpath='{.clusters[0].cluster.server}') ||
    die "cannot read the API server from the current context in $KC"
case $server in
    https://?*) ;;
    *) die "the current context in $KC must specify an HTTPS API server" ;;
esac
hash=$(ca_pin) || die "cannot compute the discovery CA pin from $CA"
host=${server#https://}
host=${host%:*}
api_ip=$(getent ahostsv4 "$host" | awk 'NR == 1 { print $1 }')
node_ips=$(k get node "$node" -o jsonpath='{.status.addresses[?(@.type=="InternalIP")].address}') ||
    die "cannot read InternalIP for node $node"
node_ip=$(printf '%s\n' "$node_ips" | awk 'NR == 1 { print $1 }')
[ -n "$node_ip" ] || die "node $node has no InternalIP"
args="--node-name $node --node-ip $node_ip"
[ -z "$api_ip" ] || args="$args --native-allow-cidr $api_ip/32"
[ -z "$flannel" ] || args="$args --native-ingress-iface flannel.1"
[ -z "$calico" ] || args="$args --native-trust-cidr $cluster_cidr"
if [ -n "$calico" ] && ip link show tunl0 >/dev/null 2>&1; then
    args="$args --native-ingress-iface tunl0"
fi
krab_nodes=$(k get nodes -l krab.io/agent=true -o name) ||
    die "cannot list krab nodes to determine whether WireGuard is required"
if [ -n "$krab_nodes" ]; then
    command -v wg >/dev/null 2>&1 || die "wireguard-tools is required: the cluster already has krab nodes"
    args="$args --wireguard"
fi
[ -z "$extra" ] || args="$args $extra"

case $args in
    *'
'*) die "agent arguments must be on one line" ;;
esac
subnet_mode=auto
if [ -n "$extra" ]; then
    subnet_mode=$(agent_subnet_mode) || die "cannot resolve agent arguments with systemd-run"
fi
case $subnet_mode in
    auto)
        node_cidrs=$(k get node "$node" -o jsonpath='{.spec.podCIDR}{"|"}{.spec.podCIDRs[*]}') ||
            die "cannot read assigned pod CIDRs for node $node"
        legacy_cidr=${node_cidrs%%|*}
        primary_cidr=${node_cidrs#*|}
        primary_cidr=${primary_cidr%% *}
        [ -n "$primary_cidr" ] || primary_cidr=$legacy_cidr
        case $primary_cidr in
            '') die "node $node has no assigned pod CIDRs; check kube-controller-manager --allocate-node-cidrs" ;;
            *:*) die "node $node has an IPv6-primary pod CIDR; krab requires an IPv4 primary" ;;
        esac
        [ -z "$legacy_cidr" ] || [ "$legacy_cidr" = "$primary_cidr" ] ||
            die "node $node has conflicting spec.podCIDR and spec.podCIDRs[0]"
        valid_ipv4_cidr "$primary_cidr" 8 29 ||
            die "node $node primary pod CIDR must be an IPv4 network address with prefix /8 through /29"
        ;;
    explicit) ;;
    *) die "cannot determine the agent subnet mode" ;;
esac

[ ! -e "$SNAPSHOT/iptables.v4" ] && [ ! -e "$SNAPSHOT/iptables.v6" ] ||
    die "firewall snapshots are pending, run --rollback before migrating again"
say "checks passed: node $node, server $server, pod CIDR $cluster_cidr"
if [ -n "$flannel" ]; then
    say "flannel.1 found: krab keeps it and takes the pod subnet; remote pods arrive over flannel.1"
    case " $extra " in
        *--allow-privileged*) ;;
        *) say "note: the kube-flannel pod must keep running here: pass --allow-privileged --allow-host-network --allow-host-path /run/flannel --allow-host-path /run/xtables.lock --allow-host-path /etc/cni/net.d --allow-host-path /opt/cni/bin --allow-capability NET_ADMIN --allow-capability NET_RAW in --agent-args" ;;
    esac
fi
if [ -n "$calico" ]; then
    say "calico found: krab accepts pod traffic from $cluster_cidr from any interface; keep calico-node running here so felix and bird stay current"
    case " $extra " in
        *--allow-privileged*) ;;
        *) say "note: the calico-node pod must keep running here: pass --allow-privileged --allow-host-network plus an exact --allow-host-path for every hostPath volume of the calico-node Pod (calico.yaml v3.29: /etc/cni/net.d /opt/cni/bin /run/xtables.lock /var/run/calico /var/lib/calico /var/lib/cni/networks /var/log/calico/cni /var/run/nodeagent /lib/modules /proc /sys/fs /sys/fs/bpf) in --agent-args, and drop the mount-bpffs init container (it asks for all of /sys/fs)" ;;
    esac
    say "note: krab keeps the pod gateway address on its bridge and bird re-advertises that interface route, so the node pod CIDR itself reaches the cluster: keep calico-node running here, and check no Calico IPAM block covers the node pod CIDR (calicoctl ipam show --show-blocks), which would let pods on other nodes collide with krab's"
    say "note: pin calico-node's node address (IP_AUTODETECTION_METHOD=kubernetes-internal-ip on the DaemonSet): its default first-found picks the last interface, and after the move that is krab0 with the pod subnet gateway, which would replace the node's BGP address and break every peering"
fi
[ "$mode" = migrate ] || exit 0

token=${KRAB_JOIN_TOKEN:-}
if [ -z "$token" ]; then
    [ ! -t 0 ] || echo "paste the join token (kubeadm token create):" >&2
    read -r token || true
fi
echo "$token" | grep -Eq '^[a-z0-9]{6}\.[a-z0-9]{16}$' || die "no valid join token, nothing changed"

if [ -n "$krab_bin" ]; then
    sh "$script_dir/install-agent.sh" "$krab_bin" "$youki_bin" >/dev/null
else
    KRAB_VERSION="$version" TMPDIR=/var/tmp sh "$script_dir/install.sh" >/dev/null
fi

umask 077
cat > /etc/krab/agent.env <<EOF
KRAB_SERVER=$server
KRAB_CA_HASH=$hash
KRAB_CLUSTER_CIDR=$cluster_cidr
KRAB_ARGS=$args
EOF
trap 'rm -f /etc/krab/join-token' EXIT
trap 'exit 130' INT TERM HUP
printf '%s' "$token" > /etc/krab/join-token

stage_snapshot "$SNAPSHOT.new"
say "stopping kubelet and containerd"
trap 'echo "migrate: failed, restoring kubelet" >&2; rm -f /etc/krab/join-token; restore_kubelet; [ -z "$restore_failed" ] || die "kubelet restored but firewall restoration is incomplete"; echo "migrate: kubelet restored" >&2' EXIT
stop_result=$(systemctl show kubelet -p Result --value 2>/dev/null || true)
systemctl stop kubelet >/dev/null ||
    die "could not stop kubelet, see journalctl -u kubelet and retry with --rollback"
if [ "$(systemctl show kubelet -p Result --value 2>/dev/null || true)" = timeout ] &&
    [ "$stop_result" != timeout ]; then
    die "could not stop kubelet: systemd timed out stopping it, see journalctl -u kubelet and retry with --rollback"
fi
if systemctl is-active --quiet kubelet; then
    die "kubelet is still active, see journalctl -u kubelet and retry with --rollback"
fi
systemctl disable kubelet >/dev/null 2>&1

iptables-save > "$SNAPSHOT.new/iptables.v4" || die "could not save IPv4 firewall rules"
if command -v ip6tables-save >/dev/null 2>&1; then
    if ! ip6tables-save > "$SNAPSHOT.new/iptables.v6"; then
        rm -f "$SNAPSHOT.new/iptables.v6"
        say "could not save IPv6 firewall rules, leaving them in place"
    fi
fi
mv -T "$SNAPSHOT.new" "$SNAPSHOT"
pods=$(crictl pods -q) || die "could not list containerd pod sandboxes"
if [ -n "$pods" ]; then
    crictl stopp $pods >/dev/null 2>&1 || true
    crictl rmp -f $pods >/dev/null || die "could not remove containerd pod sandboxes"
fi
systemctl is-active --quiet docker || systemctl disable --now containerd >/dev/null 2>&1
if [ -n "$flannel" ]; then
    echo 0 > /proc/sys/net/ipv4/conf/flannel.1/rp_filter
    echo 1 > /proc/sys/net/ipv4/conf/flannel.1/forwarding
fi
if [ -n "$calico" ] && ip link show tunl0 >/dev/null 2>&1; then
    echo 0 > /proc/sys/net/ipv4/conf/tunl0/rp_filter
    echo 1 > /proc/sys/net/ipv4/conf/tunl0/forwarding
fi
for link in cni0 kube-ipvs0; do
    ip link delete "$link" >/dev/null 2>&1 || true
done
[ -n "$flannel" ] || ip link delete flannel.1 >/dev/null 2>&1 || true
strip='KUBE-|CNI-'
[ -n "$flannel" ] || strip="$strip|FLANNEL"
strip_table iptables-save iptables-restore || die "could not clean IPv4 firewall rules"
if [ -s "$SNAPSHOT/iptables.v6" ] && ! strip_table ip6tables-save ip6tables-restore; then
    say "could not clean IPv6 firewall rules"
fi

say "starting krab"
systemctl enable --now krab-agent >/dev/null 2>&1
wait_runtime krab-native:// || die "krab did not become Ready, see journalctl -u krab-agent"

trap - EXIT
rm -f /etc/krab/join-token
say "$node now runs krab"
say "on the cluster: sh deploy/cluster/approve-serving-csr.sh $node && kubectl uncordon $node"
