#!/bin/sh
set -eu

version=${KRAB_VERSION:-}
repo=${KRAB_REPO:-telotonet/krabkube}
youki_url=https://github.com/youki-dev/youki/releases/download/v0.8.0/youki-0.8.0-x86_64-musl.tar.gz
youki_sha=e3ec521c90b4885b8e9a32494d98cf95e742957a6f010bccac78090ed69186ca

[ "$(id -u)" -eq 0 ] || { echo "run as root" >&2; exit 1; }
[ -n "$version" ] || { echo "set KRAB_VERSION to a release tag, for example v0.1.0" >&2; exit 2; }

case "$(uname -m)" in
    x86_64) target=x86_64-unknown-linux-musl ;;
    aarch64) target=aarch64-unknown-linux-musl ;;
    *) echo "unsupported architecture $(uname -m)" >&2; exit 1 ;;
esac

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
name=krab-$version-$target
base=https://github.com/$repo/releases/download/$version

curl --fail --silent --show-error --location --retry 3 "$base/$name.tar.gz" --output "$work/$name.tar.gz"
curl --fail --silent --show-error --location --retry 3 "$base/$name.tar.gz.sha256" --output "$work/$name.tar.gz.sha256"
(cd "$work" && sha256sum --check "$name.tar.gz.sha256")
tar -xzf "$work/$name.tar.gz" -C "$work" krab

if [ -n "${YOUKI:-}" ]; then
    youki_bin=$YOUKI
elif [ "$target" = x86_64-unknown-linux-musl ]; then
    curl --fail --silent --show-error --location --retry 3 "$youki_url" --output "$work/youki.tar.gz"
    echo "$youki_sha  $work/youki.tar.gz" | sha256sum --check
    tar -xzf "$work/youki.tar.gz" -C "$work" youki
    youki_bin=$work/youki
else
    echo "no pinned youki for $target: pass YOUKI=/path/to/youki" >&2
    exit 1
fi

script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
if [ -f "$script_dir/install-agent.sh" ] && [ -f "$script_dir/krab-agent.service" ]; then
    sh "$script_dir/install-agent.sh" "$work/krab" "$youki_bin"
    exit 0
fi
echo "run this script from a checkout of the repository (deploy/install.sh)" >&2
exit 1
