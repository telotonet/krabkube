#!/bin/sh
set -eu

usage() {
    echo "usage: $0 /path/to/krab /path/to/youki" >&2
    exit 2
}

[ $# -eq 2 ] || usage

krab_bin=$1
youki_bin=$2

[ "$(id -u)" -eq 0 ] || { echo "run as root" >&2; exit 1; }
[ -f "$krab_bin" ] && [ -x "$krab_bin" ] || { echo "krab not found or not executable: $krab_bin" >&2; exit 1; }
[ -f "$youki_bin" ] && [ -x "$youki_bin" ] || { echo "youki not found or not executable: $youki_bin" >&2; exit 1; }

script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
unit_src="$script_dir/krab-agent.service"
[ -f "$unit_src" ] || { echo "unit not found: $unit_src" >&2; exit 1; }

install -m 0755 "$krab_bin" /usr/local/bin/krab
install -m 0755 "$youki_bin" /usr/local/bin/youki
install -d -m 0700 /etc/krab /var/lib/krab-agent
chmod 0700 /etc/krab /var/lib/krab-agent

if [ ! -e /etc/krab/agent.env ]; then
    umask 077
    cat > /etc/krab/agent.env <<'EOENV'
KRAB_SERVER=https://CONTROL_PLANE_HOST:6443
KRAB_CA_HASH=sha256:REPLACE_WITH_CA_CERT_HASH
KRAB_CLUSTER_CIDR=10.244.0.0/16
KRAB_ARGS=--node-name REPLACE_WITH_NODE_NAME
EOENV
fi

install -m 0644 "$unit_src" /etc/systemd/system/krab-agent.service
systemctl daemon-reload

echo "installed /usr/local/bin/krab, /usr/local/bin/youki, /etc/systemd/system/krab-agent.service"
echo "next:"
echo "  1. edit /etc/krab/agent.env (server, CA hash, cluster CIDR, extra flags)"
echo "  2. write the bootstrap token to /etc/krab/join-token (mode 0600, no trailing text)"
echo "  3. systemctl enable --now krab-agent"
