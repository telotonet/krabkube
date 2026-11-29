#!/usr/bin/env bash
set -u
BIN=${1:?usage: exec_pf.sh /path/to/krab [port=16431]}
PORT=${2:-16431}
D=$(mktemp -d)
K="kubectl --server=http://127.0.0.1:$PORT"
fails=0
check() { local n=$1; shift; if eval "$@" >/dev/null 2>&1; then echo "PASS $n"; else echo "FAIL $n"; fails=$((fails+1)); fi; }
cleanup() {
  [ -f $D/pfpid ] && kill $(cat $D/pfpid) 2>/dev/null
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
$K run web --image=${E2E_IMAGE:-nginx:1.27-alpine} --port=80 >/dev/null
for i in $(seq 1 40); do $K get pod web -o jsonpath='{.status.phase}' 2>/dev/null | grep -q Running && break; sleep 2; done
check pod-running "$K get pod web -o jsonpath='{.status.phase}' | grep -q Running"
check exec-simple "$K exec web -- nginx -v"
check exec-stdout "[ \"\$($K exec web -- echo hello)\" = hello ]"
check exec-stderr "$K exec web -- sh -c 'echo err 1>&2' 2>&1 | grep -q err"
check exec-exit-code "$K exec web -- sh -c 'exit 3'; [ \$? -eq 3 ]"
check exec-stdin "[ \"\$(echo piped | $K exec -i web -- cat)\" = piped ]"
check exec-large-output "[ \$($K exec web -- sh -c 'head -c 300000 /dev/zero | base64' | wc -c) -ge 400000 ]"
check logs "$K logs web --tail=3"
($K port-forward pod/web 18081:80 >$D/pf.log 2>&1 & echo $! > $D/pfpid)
sleep 3
check port-forward-http "curl -s -m 5 http://127.0.0.1:18081/ | grep -qi nginx"
check port-forward-repeat "for i in 1 2 3 4 5; do curl -s -m 5 http://127.0.0.1:18081/ >/dev/null || exit 1; done"
echo "fails=$fails"
exit $fails
