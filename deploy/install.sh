#!/bin/sh
set -eu

usage() {
    echo "usage: $0 /path/to/krab [/path/to/youki]" >&2
    exit 2
}

[ $# -ge 1 ] || usage

krab_bin=$1
youki_bin=${2:-}

[ "$(id -u)" -eq 0 ] || { echo "run as root" >&2; exit 1; }
[ -f "$krab_bin" ] && [ -x "$krab_bin" ] || { echo "krab not found or not executable: $krab_bin" >&2; exit 1; }

script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
unit_src="$script_dir/krab.service"
[ -f "$unit_src" ] || { echo "unit not found: $unit_src" >&2; exit 1; }

install -m 0755 "$krab_bin" /usr/local/bin/krab

if [ -n "$youki_bin" ]; then
    [ -f "$youki_bin" ] && [ -x "$youki_bin" ] || { echo "youki not found or not executable: $youki_bin" >&2; exit 1; }
    install -m 0755 "$youki_bin" /usr/local/bin/youki
fi

[ -e /var/lib/krab ] || install -d -m 0700 /var/lib/krab
chmod 0700 /var/lib/krab

install -m 0644 "$unit_src" /etc/systemd/system/krab.service
systemctl daemon-reload

echo "installed:"
echo "  /usr/local/bin/krab"
if [ -n "$youki_bin" ]; then
    echo "  /usr/local/bin/youki"
fi
echo "  /etc/systemd/system/krab.service"
echo "next:"
echo "  systemctl enable --now krab"
echo "  krab kubeconfig --server https://127.0.0.1:16443 --data-dir /var/lib/krab --out /root/krab.kubeconfig"
