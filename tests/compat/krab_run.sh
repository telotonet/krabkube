#!/usr/bin/env bash
set -u
BIN=${1:?usage: krab_run.sh /path/to/krab [port=16431]}
PORT=${2:-16431}
D=$(mktemp -d)
cleanup() {
  [ -f $D/pid ] && kill $(cat $D/pid) 2>/dev/null
  sleep 1
  docker ps -aq --filter label=krab.io/managed=true | xargs -r docker rm -f >/dev/null 2>&1
  docker network rm krab >/dev/null 2>&1
  rm -rf $D
}
trap cleanup EXIT
"$BIN" serve --listen 127.0.0.1:$PORT --insecure-http --data-dir $D --volume-root $D/vol >$D/log 2>&1 &
echo $! > $D/pid
sleep 4
bash "$(dirname "$0")/run.sh" http://127.0.0.1:$PORT krab
awk '/VmRSS|VmHWM/{printf "%s %.1f MiB\n", $1, $2/1024}' /proc/$(cat $D/pid)/status
