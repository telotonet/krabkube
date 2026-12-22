#!/bin/bash
set -uo pipefail
KC=${KC:?kubectl command prefix, for example "kubectl --kubeconfig f"}
NODE=${NODE:?node name}
BB=${BENCH_IMAGE:-ghcr.io/telotonet/krab-busybox:1.37}
source "$(dirname "$0")/ghcr-cred.sh"
NS=nc
RESULTS=${RESULTS:-/tmp/node-checks.txt}
: > "$RESULTS"
kc() { $KC "$@"; }

jp() { kc -n $NS get pod "$1" -o "jsonpath=$2" 2>/dev/null; }
until_true() {
  local timeout=$1
  shift
  local deadline=$((SECONDS + timeout))
  until "$@"; do
    [ "$SECONDS" -ge "$deadline" ] && return 1
    sleep 2
  done
}
phase_is() { [[ "$(jp "$1" '{.status.phase}')" == "$2" ]]; }
logs_have() { kc -n $NS logs "$1" 2>/dev/null | grep -qF -- "$2"; }
check() {
  local name=$1
  shift
  if "$@"; then
    echo "PASS $name" | tee -a "$RESULTS"
  else
    echo "FAIL $name" | tee -a "$RESULTS"
  fi
}

with_pod_diagnostics() {
  local pod=$1
  shift
  if "$@"; then
    return 0
  fi
  {
    kc --request-timeout=5s -n "$NS" describe pod "$pod"
    kc --request-timeout=5s -n "$NS" logs "$pod"
  } 2>&1 | tee -a "$RESULTS"
  return 1
}

until [[ "$(kc get namespace $NS -o jsonpath='{.status.phase}' 2>/dev/null)" == Active ]]; do
  kc create namespace $NS >/dev/null 2>&1
  sleep 2
done
bench_cred "$KC" $NS
kc -n $NS create configmap cm1 --from-literal=k=cmval --from-literal=a=aval >/dev/null
kc -n $NS create secret generic sec1 --from-literal=k=secval --from-literal=pw=s3cret >/dev/null
kc -n $NS create configmap token-overlay --from-literal=first=overlay >/dev/null

pod() {
  local name=$1 policy=$2 extra=$3 cmd=$4 more=${5:-}
  cat <<EOY
---
apiVersion: v1
kind: Pod
metadata: {name: $name, namespace: $NS, labels: {app: $name, tier: check}, annotations: {note: hello}}
spec:
  nodeName: $NODE
  restartPolicy: $policy
$extra
  containers:
  - name: c
    image: $BB
    command: $cmd
$more
EOY
}

{
pod p-ok Never "" '["sh","-c","echo hi-ok"]'
pod p-pvc Never '  volumes: [{name: work, persistentVolumeClaim: {claimName: missing}}]' '["true"]' '    volumeMounts: [{name: work, mountPath: /work}]'
pod p-false Never "" '["false"]'
pod p-tty Never "" '["sh","-c","test -t 1 || exit 99; exit 7"]' '    tty: true'
pod p-onfail OnFailure "" '["sh","-c","echo run; exit 1"]'
pod p-crash Always "" '["sh","-c","exit 3"]'
pod p-env Never "" '["env"]' '    resources: {limits: {memory: 64Mi, cpu: 200m}, requests: {memory: 32Mi}}
    env:
    - {name: A, value: lit}
    - {name: PNAME, valueFrom: {fieldRef: {fieldPath: metadata.name}}}
    - {name: PIP, valueFrom: {fieldRef: {fieldPath: status.podIP}}}
    - {name: PNODE, valueFrom: {fieldRef: {fieldPath: spec.nodeName}}}
    - {name: PLBL, valueFrom: {fieldRef: {fieldPath: "metadata.labels['"'"'app'"'"']"}}}
    - {name: MEMLIM, valueFrom: {resourceFieldRef: {resource: limits.memory}}}
    - {name: CMK, valueFrom: {configMapKeyRef: {name: cm1, key: k}}}
    - {name: SECK, valueFrom: {secretKeyRef: {name: sec1, key: k}}}
    - {name: EXP, value: "$(A)-expanded"}
    envFrom:
    - {prefix: P_, configMapRef: {name: cm1}}'
pod p-vol Never '  volumes:
  - {name: ed, emptyDir: {}}
  - {name: cmv, configMap: {name: cm1, defaultMode: 0400, items: [{key: a, path: sub/a.txt}]}}
  - {name: secv, secret: {secretName: sec1}}
  - name: dw
    downwardAPI:
      items:
      - {path: name, fieldRef: {fieldPath: metadata.name}}
      - {path: labels, fieldRef: {fieldPath: metadata.labels}}
  - name: pj
    projected:
      sources:
      - configMap: {name: cm1, items: [{key: k, path: cmk}]}
      - secret: {name: sec1, items: [{key: pw, path: pw}]}' '["sh","-c","echo data > /ed/f; cat /ed/f; cat /cm/sub/a.txt; echo; stat -c %a /cm/sub/a.txt; cat /sec/pw; echo; cat /dw/name; echo; cat /dw/labels; cat /pj/cmk; echo; cat /pj/pw; echo; touch /cm/x 2>&1 || echo ro-ok; cat /one; echo; if [ -f /missfile ] && [ ! -s /missfile ]; then echo missfile-ok; fi"]' '    volumeMounts:
    - {name: ed, mountPath: /ed}
    - {name: cmv, mountPath: /one, subPath: sub/a.txt, readOnly: true}
    - {name: cmv, mountPath: /missfile, subPath: missing.txt}
    - {name: cmv, mountPath: /cm, readOnly: true}
    - {name: secv, mountPath: /sec}
    - {name: dw, mountPath: /dw}
    - {name: pj, mountPath: /pj}'
pod p-token-group Never '  automountServiceAccountToken: false
  securityContext: {runAsUser: 1234, runAsGroup: 1234, fsGroup: 2000}
  volumes:
  - name: tokens
    projected:
      defaultMode: 0400
      sources:
      - serviceAccountToken: {path: first, audience: first}
      - serviceAccountToken: {path: second, audience: second}
      - configMap: {name: token-overlay, optional: true, items: [{key: first, path: first, mode: 0644}]}' '["sh","-ec"]' '    args:
    - |
      test "$(cat /tokens/first)" = overlay
      test "$(stat -c %g:%a /tokens/first)" = 2000:644
      echo overlay-ready
      for _ in $(seq 180); do
        if [ "$(stat -c %g:%a /tokens/first 2>/dev/null)" = 2000:440 ]; then
          break
        fi
        sleep 1
      done
      for path in /tokens/first /tokens/second; do
        test -s "$path"
        test "$(stat -c %g:%a "$path")" = 2000:440
        cat "$path" >/dev/null
      done
      ! grep -qx overlay /tokens/first
    volumeMounts:
    - {name: tokens, mountPath: /tokens}'
pod p-tmpfs Never '  volumes:
  - {name: mem, emptyDir: {medium: Memory, sizeLimit: 16Mi}}' '["sh","-c","grep /mem /proc/mounts"]' '    volumeMounts: [{name: mem, mountPath: /mem}]'
pod p-init Never '  volumes: [{name: sh, emptyDir: {}}]
  initContainers:
  - {name: i1, image: '"$BB"', command: ["sh","-c","echo a > /shared/x"], volumeMounts: [{name: sh, mountPath: /shared}]}
  - {name: i2, image: '"$BB"', command: ["sh","-c","echo b >> /shared/x"], volumeMounts: [{name: sh, mountPath: /shared}]}' '["sh","-c","cat /shared/x"]' '    volumeMounts: [{name: sh, mountPath: /shared}]'
pod p-initfail Never '  initContainers:
  - {name: bad, image: '"$BB"', command: ["false"]}' '["sh","-c","echo main-ran"]'
pod p-termmsg Never "" '["sh","-c","echo -n done > /dev/termination-log"]'
pod p-deadline Always '  activeDeadlineSeconds: 8' '["sleep","3600"]'
pod p-oom Never "" '["sh","-c","tail /dev/zero"]' '    resources: {limits: {memory: 32Mi}}'
pod p-user Never '  securityContext: {runAsUser: 1234, runAsGroup: 1234}' '["sh","-c","id -u; touch /rootfile 2>&1 | head -1; echo done"]' '    securityContext: {readOnlyRootFilesystem: true}'
pod p-host Never '  hostname: myhost' '["sh","-c","hostname; cat /etc/hosts; cat /etc/resolv.conf"]'
pod p-live Always "" '["sh","-c","touch /tmp/h; sleep 5; rm /tmp/h; sleep 3600"]' '    livenessProbe: {exec: {command: [cat, /tmp/h]}, initialDelaySeconds: 1, periodSeconds: 2, failureThreshold: 1}'
pod p-live-http Always "" '["httpd","-f","-p","8080","-h","/tmp"]' '    livenessProbe: {httpGet: {path: /nope, port: 8080}, initialDelaySeconds: 1, periodSeconds: 2, failureThreshold: 1}'
pod p-ready-http Always "" '["sh","-c","mkdir -p /www; (sleep 40; echo ok > /www/ready) & httpd -f -p 8080 -h /www"]' '    readinessProbe: {httpGet: {path: /ready, port: 8080}, initialDelaySeconds: 1, periodSeconds: 2}'
pod p-ready-tcp Always "" '["sh","-c","sleep 12; httpd -f -p 9000 -h /tmp"]' '    readinessProbe: {tcpSocket: {port: 9000}, initialDelaySeconds: 1, periodSeconds: 2}'
pod p-startup Always "" '["sh","-c","sleep 10; touch /tmp/up; sleep 3600"]' '    startupProbe: {exec: {command: [cat, /tmp/up]}, periodSeconds: 2, failureThreshold: 15}
    livenessProbe: {exec: {command: [cat, /tmp/up]}, periodSeconds: 2, failureThreshold: 1}'
pod p-poststart Always "" '["sh","-c","until [ -s /tmp/ps ]; do sleep 1; done; cat /tmp/ps; exec sleep 3600"]' '    lifecycle: {postStart: {exec: {command: [sh, -c, "echo started > /tmp/ps"]}}}'
pod p-poststart-fail Always "" '["sleep","3600"]' '    lifecycle: {postStart: {exec: {command: ["false"]}}}'
pod p-sigterm Always '  terminationGracePeriodSeconds: 30' '["sh","-c","trap \"echo got-term; exit 0\" TERM; while true; do sleep 1; done"]'
pod p-ignore Always '  terminationGracePeriodSeconds: 4' '["sh","-c","trap \"\" TERM; while true; do sleep 1; done"]'
} | kc apply -f - || echo "manifest apply reported errors" >&2

sleep 14
EARLY_READY=$(jp p-ready-http '{.status.containerStatuses[0].ready}')
release_token_overlay() {
  until_true 90 logs_have p-token-group overlay-ready &&
    kc -n "$NS" delete configmap token-overlay >/dev/null &&
    until_true 120 phase_is p-token-group Succeeded
}
check "projected token replaces an optional source and preserves fsGroup access" with_pod_diagnostics p-token-group release_token_overlay
check "exit 0 container reaches Succeeded with Completed" with_pod_diagnostics p-ok bash -c "
  for _ in \$(seq 45); do [[ \"\$($KC -n $NS get pod p-ok -o jsonpath='{.status.phase}')\" == Succeeded ]] && break; sleep 2; done
  [[ \"\$($KC -n $NS get pod p-ok -o jsonpath='{.status.containerStatuses[0].state.terminated.reason}')\" == Completed ]] && $KC -n $NS logs p-ok | grep -q hi-ok"
check "exit 1 container reaches Failed with Error and exit code 1" with_pod_diagnostics p-false bash -c "
  for _ in \$(seq 45); do [[ \"\$($KC -n $NS get pod p-false -o jsonpath='{.status.phase}')\" == Failed ]] && break; sleep 2; done
  [[ \"\$($KC -n $NS get pod p-false -o jsonpath='{.status.containerStatuses[0].state.terminated.exitCode}')\" == 1 ]]"
tty_exit_is_recorded() {
  phase_is p-tty Failed &&
    [[ "$(jp p-tty '{.status.containerStatuses[0].state.terminated.exitCode}')" == 7 ]]
}
check "a short-lived TTY keeps the workload exit code" with_pod_diagnostics p-tty until_true 90 tty_exit_is_recorded
check "OnFailure restarts a failing container" with_pod_diagnostics p-onfail bash -c "
  for _ in \$(seq 45); do r=\$($KC -n $NS get pod p-onfail -o jsonpath='{.status.containerStatuses[0].restartCount}'); [ \"\${r:-0}\" -ge 1 ] && exit 0; sleep 2; done; exit 1"
check "Always shows CrashLoopBackOff and counts restarts" with_pod_diagnostics p-crash bash -c "
  for _ in \$(seq 50); do r=\$($KC -n $NS get pod p-crash -o jsonpath='{.status.containerStatuses[0].restartCount}'); [ \"\${r:-0}\" -ge 1 ] && break; sleep 2; done
  [ \"\${r:-0}\" -ge 1 ] && [[ \"\$($KC -n $NS get pod p-crash -o jsonpath='{.status.containerStatuses[0].lastState.terminated.exitCode}')\" == 3 ]]"

env_out() { until_true 90 phase_is p-env Succeeded; kc -n $NS logs p-env 2>/dev/null; }
ENV=$(env_out)
check "env literal and \$(VAR) expansion" bash -c "grep -q '^A=lit' <<<'$ENV' && grep -q '^EXP=lit-expanded' <<<'$ENV'"
check "env fieldRef name, podIP, nodeName, label" bash -c "grep -q '^PNAME=p-env' <<<'$ENV' && grep -qE '^PIP=[0-9.]+' <<<'$ENV' && grep -q '^PNODE=$NODE' <<<'$ENV' && grep -q '^PLBL=p-env' <<<'$ENV'"
check "env resourceFieldRef limits.memory" bash -c "grep -q '^MEMLIM=67108864' <<<'$ENV'"
check "env configMapKeyRef, secretKeyRef, envFrom prefix" bash -c "grep -q '^CMK=cmval' <<<'$ENV' && grep -q '^SECK=secval' <<<'$ENV' && grep -q '^P_k=cmval' <<<'$ENV'"

until_true 90 phase_is p-vol Succeeded
VOL=$(kc -n $NS logs p-vol 2>/dev/null)
check "emptyDir shared file" bash -c "grep -q '^data' <<<'$VOL'"
check "configMap volume with items path" bash -c "grep -q '^aval' <<<'$VOL'"
check "configMap items mode from defaultMode 0400" bash -c "grep -q '^400' <<<'$VOL'"
check "secret volume" bash -c "grep -q '^s3cret' <<<'$VOL'"
check "downwardAPI volume name and labels" bash -c "grep -q '^p-vol' <<<'$VOL' && grep -q 'app=\"p-vol\"' <<<'$VOL'"
check "projected configMap and secret" bash -c "grep -q 'cmval' <<<'$VOL'"
check "readOnly mount rejects writes" bash -c "grep -q 'ro-ok' <<<'$VOL'"
check "subPath mount of a single configMap file" bash -c "[ \$(grep -c '^aval' <<<'$VOL') -ge 2 ]"
check "missing file subPath is created as an empty file" bash -c "grep -q '^missfile-ok' <<<'$VOL'"
until_true 90 phase_is p-tmpfs Succeeded
check "emptyDir medium Memory is tmpfs" bash -c "$KC -n $NS logs p-tmpfs | grep -q ' /mem tmpfs '"
until_true 90 phase_is p-init Succeeded
check "init containers run in order and share a volume" bash -c "$KC -n $NS logs p-init | tr '\n' ' ' | grep -q 'a b'"
check "failing init container with restartPolicy Never fails the pod and blocks main" bash -c "
  sleep 8; [[ \"\$($KC -n $NS get pod p-initfail -o jsonpath='{.status.phase}')\" == Failed ]] &&
  [[ \"\$($KC -n $NS get pod p-initfail -o jsonpath='{.status.initContainerStatuses[0].lastState.terminated.exitCode}{.status.initContainerStatuses[0].state.terminated.exitCode}')\" == *1* ]] &&
  ! $KC -n $NS logs p-initfail -c c 2>/dev/null | grep -q main-ran"
until_true 60 phase_is p-termmsg Succeeded
check "terminationMessagePath content in status" bash -c "[[ \"\$($KC -n $NS get pod p-termmsg -o jsonpath='{.status.containerStatuses[0].state.terminated.message}')\" == done ]]"
check "activeDeadlineSeconds fails the pod with DeadlineExceeded" bash -c "
  for _ in \$(seq 30); do [[ \"\$($KC -n $NS get pod p-deadline -o jsonpath='{.status.phase}')\" == Failed ]] && break; sleep 2; done
  [[ \"\$($KC -n $NS get pod p-deadline -o jsonpath='{.status.reason}')\" == DeadlineExceeded ]]"
reports_oom_killed() {
  if until_true 80 phase_is p-oom Failed &&
     [[ "$(jp p-oom '{.status.containerStatuses[0].state.terminated.reason}')" == OOMKilled ]]; then
    return 0
  fi
  printf 'OOM pod status: %s\n' "$(jp p-oom '{.status.phase}{" "}{.status.containerStatuses[0].state}')" | tee -a "$RESULTS"
  return 1
}
check "memory limit kills the container with OOMKilled" reports_oom_killed
until_true 60 phase_is p-user Succeeded
USR=$(kc -n $NS logs p-user 2>/dev/null)
check "runAsUser and readOnlyRootFilesystem" bash -c "grep -q '^1234' <<<'$USR' && grep -qi 'read-only' <<<'$USR'"
until_true 60 phase_is p-host Succeeded
HOSTS=$(kc -n $NS logs p-host 2>/dev/null)
check "hostname, /etc/hosts with pod IP, resolv.conf search" bash -c "grep -q '^myhost' <<<'$HOSTS' && grep -qE '^[0-9.]+[[:space:]]+myhost' <<<'$HOSTS' && grep -q 'search nc.svc' <<<'$HOSTS'"

check "exec liveness probe restarts the container" bash -c "
  for _ in \$(seq 40); do r=\$($KC -n $NS get pod p-live -o jsonpath='{.status.containerStatuses[0].restartCount}'); [ \"\${r:-0}\" -ge 1 ] && exit 0; sleep 2; done; exit 1"
check "httpGet liveness probe restarts the container" bash -c "
  for _ in \$(seq 40); do r=\$($KC -n $NS get pod p-live-http -o jsonpath='{.status.containerStatuses[0].restartCount}'); [ \"\${r:-0}\" -ge 1 ] && exit 0; sleep 2; done; exit 1"
check "httpGet readiness: not ready first, then ready" bash -c "
  [[ \"$EARLY_READY\" != true ]] || exit 1
  for _ in \$(seq 40); do [[ \"\$($KC -n $NS get pod p-ready-http -o jsonpath='{.status.containerStatuses[0].ready}')\" == true ]] && exit 0; sleep 2; done; exit 1"
check "tcpSocket readiness becomes ready after the port opens" bash -c "
  for _ in \$(seq 45); do [[ \"\$($KC -n $NS get pod p-ready-tcp -o jsonpath='{.status.containerStatuses[0].ready}')\" == true ]] && exit 0; sleep 2; done; exit 1"
check "startupProbe holds liveness until the app is up (no restart)" bash -c "
  for _ in \$(seq 40); do [[ \"\$($KC -n $NS get pod p-startup -o jsonpath='{.status.containerStatuses[0].started}')\" == true ]] && break; sleep 2; done
  [[ \"\$($KC -n $NS get pod p-startup -o jsonpath='{.status.containerStatuses[0].started}')\" == true && \"\$($KC -n $NS get pod p-startup -o jsonpath='{.status.containerStatuses[0].restartCount}')\" == 0 ]]"
reads_poststart_marker() {
  kc --request-timeout=5s -n "$NS" logs p-poststart 2>/dev/null | grep -Fx started >/dev/null
}
check "app reads the file written by the postStart exec hook" with_pod_diagnostics p-poststart until_true 40 reads_poststart_marker
check "failing postStart hook kills and restarts the container" bash -c "
  for _ in \$(seq 40); do r=\$($KC -n $NS get pod p-poststart-fail -o jsonpath='{.status.containerStatuses[0].restartCount}'); [ \"\${r:-0}\" -ge 1 ] && exit 0; sleep 2; done; exit 1"

{
pod p-prestop Always '  terminationGracePeriodSeconds: 20' '["sleep","3600"]' '    lifecycle: {preStop: {exec: {command: ["sh","-c","echo prestop-ran > /proc/1/fd/1; sleep 1"]}}}'
} | kc apply -f - >/dev/null
until_true 60 bash -c "[[ \"\$($KC -n $NS get pod p-prestop -o jsonpath='{.status.containerStatuses[0].ready}')\" == true ]]"
($KC -n $NS logs -f p-prestop > /tmp/prestop.log 2>&1 &)
sleep 2
kc -n $NS delete pod p-prestop --wait=false >/dev/null
check "preStop exec hook runs before the container stops" bash -c "
  for _ in \$(seq 20); do grep -q prestop-ran /tmp/prestop.log 2>/dev/null && exit 0; sleep 2; done; exit 1"

until_true 40 bash -c "[[ \"\$($KC -n $NS get pod p-sigterm -o jsonpath='{.status.containerStatuses[0].ready}')\" == true ]]"
T0=$SECONDS
kc -n $NS delete pod p-sigterm --timeout=60s >/dev/null 2>&1
check "SIGTERM handler lets the pod stop within 15 seconds" bash -c "[ $((SECONDS - T0)) -lt 15 ]"
until_true 40 bash -c "[[ \"\$($KC -n $NS get pod p-ignore -o jsonpath='{.status.containerStatuses[0].ready}')\" == true ]]"
T1=$SECONDS
kc -n $NS delete pod p-ignore --timeout=60s >/dev/null 2>&1
check "SIGKILL after terminationGracePeriodSeconds when SIGTERM is ignored" bash -c "[ $((SECONDS - T1)) -lt 25 ]"

kc -n $NS create configmap cm-live --from-literal=k=v1 >/dev/null
kc -n $NS apply -f - >/dev/null <<EOY
apiVersion: v1
kind: Pod
metadata: {name: p-cmlive}
spec:
  nodeName: $NODE
  containers:
  - name: c
    image: $BB
    command: ["sleep", "3600"]
    volumeMounts: [{name: v, mountPath: /cfg}]
  volumes:
  - {name: v, configMap: {name: cm-live}}
EOY
until_true 60 phase_is p-cmlive Running
kc -n $NS patch configmap cm-live -p '{"data":{"k":"v2"}}' >/dev/null
check "configMap update reaches a running pod" bash -c "
  for _ in \$(seq 80); do [[ \"\$($KC -n $NS exec p-cmlive -- cat /cfg/k 2>/dev/null)\" == v2 ]] && exit 0; sleep 3; done; exit 1"

kc -n $NS apply -f - >/dev/null <<EOY
apiVersion: v1
kind: Pod
metadata: {name: p-hostnet}
spec:
  nodeName: $NODE
  hostNetwork: true
  dnsPolicy: ClusterFirstWithHostNet
  shareProcessNamespace: true
  containers:
  - name: c
    image: $BB
    command: ["sleep", "3600"]
EOY
until_true 60 phase_is p-hostnet Running
HOSTIP=$(kc get node $NODE -o jsonpath='{.status.addresses[?(@.type=="InternalIP")].address}')
check "hostNetwork pod uses the node IP" bash -c "[[ \"\$($KC -n $NS get pod p-hostnet -o jsonpath='{.status.podIP}')\" == $HOSTIP ]] && $KC -n $NS exec p-hostnet -- ip -4 addr | grep -qF ' $HOSTIP/'"
check "hostNetwork pod keeps the node hosts file" bash -c "! $KC -n $NS exec p-hostnet -- cat /etc/hosts | grep -q 'Kubernetes-managed'"
check "ClusterFirstWithHostNet resolves cluster DNS" bash -c "$KC -n $NS exec p-hostnet -- nslookup kubernetes.default.svc.cluster.local >/dev/null"
check "hostNetwork keeps the shared PID namespace" kc -n "$NS" exec p-hostnet -- grep -qx krab /proc/1/comm

kc -n $NS apply -f - >/dev/null <<EOY
apiVersion: v1
kind: Pod
metadata: {name: p-caps}
spec:
  nodeName: $NODE
  containers:
  - name: c
    image: $BB
    command: ["sleep", "3600"]
    securityContext: {capabilities: {drop: ["ALL"]}}
---
apiVersion: v1
kind: Pod
metadata: {name: p-capadd}
spec:
  nodeName: $NODE
  containers:
  - name: c
    image: $BB
    command: ["sleep", "3600"]
    securityContext: {capabilities: {add: ["SYS_ADMIN"]}}
EOY
until_true 60 phase_is p-caps Running
check "capabilities drop ALL leaves an empty effective set" bash -c "$KC -n $NS exec p-caps -- grep -qE '^CapEff:[[:space:]]+0{16}' /proc/1/status"
check "adding SYS_ADMIN without opt-in is rejected" bash -c "
  for _ in \$(seq 20); do $KC -n $NS get pod p-capadd -o jsonpath='{.status.containerStatuses[0].state.waiting.message}' | grep -q -- --allow-capability && exit 0; sleep 3; done; exit 1"

kc -n $NS apply -f - >/dev/null <<EOY
apiVersion: v1
kind: Pod
metadata: {name: p-priv}
spec:
  nodeName: $NODE
  containers:
  - name: c
    image: $BB
    command: ["sleep", "3600"]
    securityContext: {privileged: true}
EOY
until_true 60 phase_is p-priv Running
check "privileged pod has all capabilities and the node devices" bash -c "$KC -n $NS exec p-priv -- sh -c 'grep -qE \"^CapEff:[[:space:]]+000001ffffffffff\" /proc/1/status && test -c /dev/kmsg'"

kc -n $NS apply -f - >/dev/null <<EOY
apiVersion: v1
kind: Pod
metadata: {name: p-pidns}
spec:
  nodeName: $NODE
  shareProcessNamespace: true
  containers:
  - {name: c1, image: $BB, command: ["sleep","4567"]}
  - {name: c2, image: $BB, command: ["sleep","3600"]}
---
apiVersion: v1
kind: Pod
metadata: {name: p-pidpriv}
spec:
  nodeName: $NODE
  containers:
  - {name: c, image: $BB, command: ["sleep","3600"]}
EOY
for p in p-pidns p-pidpriv; do until_true 60 phase_is $p Running; done
check "shareProcessNamespace gives the pod holder PID 1" bash -c "$KC -n $NS exec p-pidns -c c2 -- grep -q krab /proc/1/comm"
check "shareProcessNamespace shows the sibling container's process" bash -c "$KC -n $NS exec p-pidns -c c2 -- sh -c 'grep -q 4567 /proc/[0-9]*/cmdline'"
check "without shareProcessNamespace the container keeps its own PID 1" bash -c "$KC -n $NS exec p-pidpriv -- grep -q sleep /proc/1/comm"

pidns_replacement() {
  local pod=$1 hostnet=$2 old_uid new_uid
  old_uid=$(jp "$pod" '{.metadata.uid}') && [[ -n "$old_uid" ]] || return 1
  kc -n "$NS" delete pod "$pod" --timeout=60s >/dev/null || return 1
  kc -n "$NS" create -f - >/dev/null <<EOY || return 1
apiVersion: v1
kind: Pod
metadata: {name: $pod}
spec:
  nodeName: $NODE
  hostNetwork: $hostnet
  shareProcessNamespace: true
  containers:
  - {name: c, image: $BB, command: ["sleep","3600"]}
EOY
  until_true 60 phase_is "$pod" Running || return 1
  new_uid=$(jp "$pod" '{.metadata.uid}') &&
    [[ -n "$new_uid" && "$new_uid" != "$old_uid" ]] &&
    kc -n "$NS" exec "$pod" -- grep -qx krab /proc/1/comm
}
check "a recreated pod gets a shared PID namespace under its new UID" pidns_replacement p-pidns false
check "a recreated hostNetwork pod gets a shared PID namespace under its new UID" pidns_replacement p-hostnet true

kc -n $NS apply -f - >/dev/null <<EOY
apiVersion: v1
kind: Pod
metadata: {name: np-server, labels: {np: server}}
spec:
  nodeName: $NODE
  containers:
  - {name: c, image: $BB, ports: [{name: web, containerPort: 8080}], command: ["sh","-c","mkdir /www && echo np-ok > /www/index.html && httpd -f -p 8080 -h /www"]}
---
apiVersion: v1
kind: Pod
metadata: {name: np-friend, labels: {np: friend}}
spec:
  nodeName: $NODE
  containers:
  - {name: c, image: $BB, command: ["sleep","3600"]}
---
apiVersion: v1
kind: Pod
metadata: {name: np-stranger, labels: {np: stranger}}
spec:
  nodeName: $NODE
  containers:
  - {name: c, image: $BB, command: ["sleep","3600"]}
EOY
for p in np-server np-friend np-stranger; do until_true 60 phase_is $p Running; done
NPIP=$(jp np-server '{.status.podIP}')
reach() { kc -n $NS exec "$1" -- wget -qO- -T3 "http://$NPIP:8080/" 2>/dev/null | grep -q np-ok; }
unreach() { ! reach "$1"; }
both_reach() { reach np-friend && reach np-stranger; }
until_true 30 both_reach
check "without a policy both pods reach the server" both_reach
kc -n $NS apply -f - >/dev/null <<EOY
apiVersion: networking.k8s.io/v1
kind: NetworkPolicy
metadata: {name: server-from-friend}
spec:
  podSelector: {matchLabels: {np: server}}
  ingress:
  - from: [{podSelector: {matchLabels: {np: friend}}}]
    ports: [{port: 8080}, {port: 8000, endPort: 9000}]
EOY
until_true 30 unreach np-stranger
check "ingress policy blocks the unselected pod" unreach np-stranger
check "ingress policy admits the selected pod" reach np-friend
LL=$(kc -n $NS exec np-server -- ip -6 -o addr show dev eth0 scope link 2>/dev/null | awk '{sub(/\/.*/,"",$4); print $4; exit}')
unreach6() { [[ -z "$LL" ]] || ! kc -n $NS exec np-stranger -- wget -qO- -T3 "http://[$LL%eth0]:8080/" 2>/dev/null | grep -q np-ok; }
check "IPv6 link-local does not bypass the policy" unreach6
kc -n $NS apply -f - >/dev/null <<EOY
apiVersion: networking.k8s.io/v1
kind: NetworkPolicy
metadata: {name: friend-no-egress}
spec:
  podSelector: {matchLabels: {np: friend}}
  policyTypes: [Egress]
EOY
until_true 30 unreach np-friend
check "egress deny-all cuts the selected pod off" unreach np-friend
kc -n $NS apply -f - >/dev/null <<EOY
apiVersion: networking.k8s.io/v1
kind: NetworkPolicy
metadata: {name: friend-web-by-name}
spec:
  podSelector: {matchLabels: {np: friend}}
  policyTypes: [Egress]
  egress:
  - to: [{podSelector: {matchLabels: {np: server}}}]
    ports: [{port: web}]
---
apiVersion: networking.k8s.io/v1
kind: NetworkPolicy
metadata: {name: late-no-egress}
spec:
  podSelector: {matchLabels: {np: late}}
  policyTypes: [Egress]
EOY
kc -n $NS delete networkpolicy server-from-friend >/dev/null
until_true 30 reach np-friend
check "egress to a named port is admitted" reach np-friend
kc -n $NS apply -f - >/dev/null <<EOY
apiVersion: v1
kind: Pod
metadata: {name: np-late, labels: {np: late}}
spec:
  nodeName: $NODE
  restartPolicy: Never
  containers:
  - {name: c, image: $BB, command: ["sh","-c","wget -qO- -T3 http://$NPIP:8080/ || echo np-blocked; sleep 3600"]}
EOY
late_logged() { kc -n $NS logs np-late 2>/dev/null | grep -q 'np-'; }
until_true 60 late_logged
check "a new pod is filtered from its first instruction" bash -c "$KC -n $NS logs np-late | grep -q np-blocked"
if [[ ${POLICY_BURST:-0} == 1 ]]; then
  kc -n $NS apply -f - >/dev/null <<EOY
apiVersion: apps/v1
kind: Deployment
metadata: {name: np-burst}
spec:
  replicas: 20
  selector: {matchLabels: {burst: np}}
  template:
    metadata: {labels: {burst: np, np: late}}
    spec:
      nodeName: $NODE
      containers:
      - {name: c, image: $BB, command: ["sh","-c","wget -qO- -T3 http://$NPIP:8080/ || echo np-blocked; sleep 3600"]}
EOY
  burst_filtered() {
    local output
    output=$(kc -n "$NS" logs -l burst=np --tail=10 --max-log-requests=20 2>/dev/null) || return 1
    [[ $(grep -cFx np-blocked <<<"$output") -eq 20 ]]
  }
  kc -n "$NS" rollout status deployment/np-burst --timeout=90s >/dev/null
  until_true 30 burst_filtered
  check "all 20 pods in a start burst are filtered from their first request" burst_filtered
  kc -n "$NS" delete deployment np-burst --wait=false >/dev/null
fi
kc -n $NS delete networkpolicy --all >/dev/null
until_true 30 reach np-stranger
check "deleting the policies restores traffic" reach np-stranger

case $BB in
  *@sha256:*) BB_NAME=${BB%@*} ;;
  *) BB_NAME=${BB%:*} ;;
esac
BB2=${BENCH_IMAGE_ALT:-$BB_NAME:1.36}
kc -n $NS apply -f - >/dev/null <<EOY
apiVersion: v1
kind: Pod
metadata: {name: ip-keep}
spec:
  nodeName: $NODE
  restartPolicy: Always
  containers:
  - {name: c, image: $BB, command: ["sleep","3600"]}
EOY
until_true 60 bash -c "[[ \"\$($KC -n $NS get pod ip-keep -o jsonpath='{.status.containerStatuses[0].ready}')\" == true ]]"
IP0=$(jp ip-keep '{.status.podIP}')
START0=$(jp ip-keep '{.status.containerStatuses[0].state.running.startedAt}')
if [[ "$BB2" == "$BB" ]]; then
  echo "SKIP pod keeps its IP when its last container is replaced (set BENCH_IMAGE_ALT)" | tee -a "$RESULTS"
else
  ip_holds() {
    [[ -n $IP0 && "$(jp ip-keep '{.status.podIP}')" == "$IP0" ]] &&
      [[ "$(jp ip-keep '{.status.containerStatuses[0].state.running.startedAt}')" != "$START0" &&
         "$(jp ip-keep '{.status.containerStatuses[0].image}')" == "$BB2" &&
         "$(jp ip-keep '{.status.containerStatuses[0].ready}')" == true ]]
  }
  kc -n $NS patch pod ip-keep -p "{\"spec\":{\"containers\":[{\"name\":\"c\",\"image\":\"$BB2\"}]}}" >/dev/null
  until_true 150 ip_holds
  check "pod keeps its IP when its last container is replaced" ip_holds

  holds_after_failed_pull() {
    [[ "$(jp ip-keep '{.status.podIP}')" == "$IP0" && -n "$IP0" ]] &&
      [[ "$(jp ip-keep '{.status.containerStatuses[0].image}')" == "$BB2" &&
         "$(jp ip-keep '{.status.containerStatuses[0].ready}')" == true ]]
  }
  kc -n $NS patch pod ip-keep -p "{\"spec\":{\"containers\":[{\"name\":\"c\",\"image\":\"${BB_NAME}:krab-missing-tag\"}]}}" >/dev/null
  sleep 20
  kc -n $NS patch pod ip-keep -p "{\"spec\":{\"containers\":[{\"name\":\"c\",\"image\":\"$BB2\"}]}}" >/dev/null
  until_true 180 holds_after_failed_pull
  check "pod keeps its IP across a failed image pull" holds_after_failed_pull

  kc -n $NS delete pod ip-keep --wait=false >/dev/null
  kc -n $NS wait --for=delete pod/ip-keep --timeout=120s >/dev/null 2>&1
  kc -n $NS apply -f - >/dev/null <<EOY
apiVersion: v1
kind: Pod
metadata: {name: ip-keep}
spec:
  nodeName: $NODE
  restartPolicy: Always
  containers:
  - {name: c, image: $BB, command: ["sh","-c","mkdir -p /w; echo ip-ok > /w/i; httpd -f -p 8080 -h /w"]}
EOY
  until_true 90 bash -c "[[ \"\$($KC -n $NS get pod ip-keep -o jsonpath='{.status.containerStatuses[0].ready}')\" == true ]]"
  POD1=$(jp ip-keep '{.status.podIP}')
  self_http() { kc -n $NS exec ip-keep -- wget -qO- -T3 "http://$POD1:8080/i" 2>/dev/null | grep -q ip-ok; }
  until_true 60 self_http
  check "a recreated pod with the same name keeps working network" self_http
fi

kc -n $NS apply -f - >/dev/null <<EOY
apiVersion: v1
kind: Pod
metadata: {name: ip-multi}
spec:
  nodeName: $NODE
  restartPolicy: Always
  containers:
  - {name: a, image: $BB, command: ["sleep","3600"]}
  - {name: b, image: $BB, command: ["sh","-c","mkdir -p /w; echo ip-ok > /w/i; httpd -f -p 8080 -h /w"]}
EOY
ready_b() { [[ "$(jp ip-multi '{.status.containerStatuses[?(@.name=="b")].ready}')" == true ]]; }
until_true 90 ready_b
MIP=$(jp ip-multi '{.status.podIP}')
kc -n $NS exec ip-multi -c a -- kill 1 >/dev/null 2>&1
restarted_a() { [[ "$(jp ip-multi '{.status.containerStatuses[?(@.name=="a")].restartCount}')" -ge 1 ]]; }
until_true 90 restarted_a
sibling_netns_holds() {
  [[ -n $MIP && "$(jp ip-multi '{.status.podIP}')" == "$MIP" ]] &&
    [[ "$(jp ip-multi '{.status.containerStatuses[?(@.name=="a")].ready}')" == true ]] &&
    kc -n $NS exec ip-multi -c a -- wget -qO- -T3 http://127.0.0.1:8080/i 2>/dev/null | grep -q ip-ok
}
until_true 60 sibling_netns_holds
check "a restarted container keeps the network of its pod siblings" sibling_netns_holds

unsupported_pvc() {
  local events
  events=$(kc -n "$NS" get events --field-selector involvedObject.name=p-pvc,reason=FailedMount \
    -o 'jsonpath={.items[*].message}') || return 1
  [[ $events == *'volume work: persistentVolumeClaim volumes are not supported by krab agent'* ]] &&
    [[ -z $(jp p-pvc '{.status.containerStatuses[0].containerID}') ]]
}
until_true 30 unsupported_pvc
check "the agent reports unsupported PVCs as FailedMount" unsupported_pvc

kubelet_endpoint_serves_the_published_port() {
  local port ip
  port=$(kc get node "$NODE" -o jsonpath='{.status.daemonEndpoints.kubeletEndpoint.Port}')
  ip=$(kc get node "$NODE" -o jsonpath='{.status.addresses[?(@.type=="InternalIP")].address}')
  [[ $port == 10250 && -n $ip ]] &&
    [[ $(curl -sk --max-time 10 "https://$ip:$port/healthz") == ok ]]
}
check "the node advertises the kubelet port that really answers" kubelet_endpoint_serves_the_published_port

pass=$(grep -c '^PASS' "$RESULTS")
fail=$(grep -c '^FAIL' "$RESULTS")
skip=$(grep -c '^SKIP' "$RESULTS")
echo "node checks: $pass passed, $fail failed, $skip skipped"
[ -n "${KEEP_NS:-}" ] || kc delete namespace $NS --wait=false >/dev/null 2>&1
[ "$fail" -eq 0 ]
