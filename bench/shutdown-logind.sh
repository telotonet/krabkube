#!/bin/bash

install_logind_shutdown() {
  # The Ubuntu image ships unattended-upgrades with /usr/lib/systemd/logind.conf.d/
  # unattended-upgrades-logind-maxdelay.conf setting InhibitDelayMaxSec=30. logind merges every
  # *.conf below the .d directories across /etc, /run and /usr/lib in strcmp order of the file
  # name, after the main logind.conf, so the fixture name must sort after the vendor drop-in.
  vm 'sudo install -d -m 0755 /etc/systemd/logind.conf.d'
  vm "printf '[Login]\nInhibitDelayMaxSec=%s\n' $SHUTDOWN_INHIBIT_MAX |
    sudo tee /etc/systemd/logind.conf.d/zz-krab-shutdown.conf >/dev/null"
  local want="t $((SHUTDOWN_INHIBIT_MAX * 1000000))" got=
  for _ in 1 2 3 4 5; do
    vm 'sudo systemctl restart systemd-logind' || true
    WAIT=30 wait_until vm 'test "$(sudo systemctl show -p ActiveState --value systemd-logind)" = active'
    got=$(vm 'busctl get-property org.freedesktop.login1 /org/freedesktop/login1 org.freedesktop.login1.Manager InhibitDelayMaxUSec' 2>/dev/null || true)
    [[ $got == "$want" ]] && break
  done
  [[ $got == "$want" ]] || { echo "logind InhibitDelayMaxUSec is $got, want $want" >&2; return 1; }
  vm 'sudo install -d -m 0755 /var/lib/krab-shutdown && sudo rm -f /var/lib/krab-shutdown/seq.log'
}

shutdown_inhibitor_held() {
  vm 'systemd-inhibit --list --no-legend --mode=delay' | tr '\n' ' ' |
    grep -q 'krab agent.*shutdown.*stopping Pods on a planned node shutdown'
}

# While the guest is off, the QEMU hostfwd still accepts the connect and the ssh banner wait hangs
# until sshd is back, so a bare `vm true` survives the whole reboot with exit 0 and the loop below
# never observes the node going down. The break needs a deadline: without it the loop is still
# running when the agent after the reboot starts sd-late, seconds before the node reports Ready.
vm_reachable() {
  timeout 8 ssh -q -i "$TMP/key" -p 2222 -o StrictHostKeyChecking=no \
    -o UserKnownHostsFile=/dev/null -o ServerAliveInterval=15 ubuntu@127.0.0.1 true
}

shutdown_markers_ordered() {
  vm 'sudo cat /var/lib/krab-shutdown/seq.log' | awk '
    { count++ }
    $1 == "STOP" && $2 ~ /^reg/ { regular_stops++ }
    $0 == "START crit-1" { if (regular_stops < 2) bad = 1; crit = 1 }
    $0 == "STOP crit-1" { critical_stopped = 1 }
    END { exit (bad || !crit || !critical_stopped || count != 6) ? 1 : 0 }'
}

run_shutdown_logind() {
  local agent_pid container_id container_start

  shutdown_inhibitor_held || { echo "the agent must hold a shutdown delay inhibitor" >&2; return 1; }
  echo 'Passed the agent holds a logind shutdown delay inhibitor'

  # Anonymous Docker Hub pulls from shared Actions IPs transiently return 429 (run 47744739783:
  # sd-*/ErrImagePull on busybox:1.37 ate the timed kc waits below). Pull the image through one
  # patient warm-up Pod first so the timed shutdown-ordering legs only ever hit the local cache.
  # The waits themselves stay as they were.
  kci apply -f - >/dev/null <<WARM
apiVersion: v1
kind: Pod
metadata: {name: sd-warm}
spec:
  nodeSelector: {kubernetes.io/hostname: $NODE}
  terminationGracePeriodSeconds: 0
  containers:
  - name: c
    image: busybox:1.37
    command: [sleep, "3600"]
WARM
  kc wait --for=condition=Ready pod/sd-warm --timeout=420s
  kci delete pod sd-warm >/dev/null
  sd_warm_gone() { ! kc get pod sd-warm >/dev/null 2>&1; }
  WAIT=120 wait_until sd_warm_gone
  echo 'Passed busybox:1.37 is cached on the worker before the timed legs'

  kci apply -f - >/dev/null <<YAML
apiVersion: v1
kind: Pod
metadata: {name: sd-reg-1}
spec:
  nodeSelector: {kubernetes.io/hostname: $NODE}
  terminationGracePeriodSeconds: 30
  containers:
  - name: c
    image: busybox:1.37
    command: [sleep, "3600"]
    lifecycle:
      preStop:
        exec: {command: [sh, -c, "echo START reg-1 >> /seq/seq.log; sleep 2; echo STOP reg-1 >> /seq/seq.log; sync"]}
    volumeMounts: [{name: seq, mountPath: /seq}]
  volumes:
  - name: seq
    hostPath: {path: /var/lib/krab-shutdown, type: Directory}
---
apiVersion: v1
kind: Pod
metadata: {name: sd-reg-2}
spec:
  nodeSelector: {kubernetes.io/hostname: $NODE}
  terminationGracePeriodSeconds: 30
  containers:
  - name: c
    image: busybox:1.37
    command: [sleep, "3600"]
    lifecycle:
      preStop:
        exec: {command: [sh, -c, "echo START reg-2 >> /seq/seq.log; sleep 2; echo STOP reg-2 >> /seq/seq.log; sync"]}
    volumeMounts: [{name: seq, mountPath: /seq}]
  volumes:
  - name: seq
    hostPath: {path: /var/lib/krab-shutdown, type: Directory}
---
apiVersion: v1
kind: Pod
metadata: {name: sd-crit, namespace: kube-system}
spec:
  priorityClassName: system-node-critical
  nodeSelector: {kubernetes.io/hostname: $NODE}
  terminationGracePeriodSeconds: 30
  containers:
  - name: c
    image: busybox:1.37
    command: [sleep, "3600"]
    lifecycle:
      preStop:
        exec: {command: [sh, -c, "echo START crit-1 >> /seq/seq.log; sleep 15; echo STOP crit-1 >> /seq/seq.log; sync"]}
    volumeMounts: [{name: seq, mountPath: /seq}]
  volumes:
  - name: seq
    hostPath: {path: /var/lib/krab-shutdown, type: Directory}
YAML
  kc wait --for=condition=Ready pod/sd-reg-1 --timeout=180s
  kc wait --for=condition=Ready pod/sd-reg-2 --timeout=180s
  kc wait --for=condition=Ready pod/sd-crit -n kube-system --timeout=180s

  agent_pid=$(vm 'systemctl show -p MainPID --value krab-agent')
  container_id=$(kc get pod sd-reg-1 -o jsonpath='{.status.containerStatuses[0].containerID}')
  [[ -n $container_id ]]
  container_start=$(kc exec sd-reg-1 -- awk '{ print $22 }' /proc/1/stat)
  vm 'sudo systemctl restart krab-agent'
  WAIT=120 wait_until kc get --raw "/api/v1/nodes/$NODE/proxy/healthz"
  [[ $(vm 'systemctl show -p MainPID --value krab-agent') != "$agent_pid" ]]
  [[ $(kc get pod sd-reg-1 -o jsonpath='{.status.containerStatuses[0].containerID}') == "$container_id" ]]
  [[ $(kc exec sd-reg-1 -- awk '{ print $22 }' /proc/1/stat) == "$container_start" ]]
  [[ $(kc get pod sd-crit -n kube-system -o jsonpath='{.status.phase}') == Running ]]
  shutdown_inhibitor_held || { echo "the restarted agent must reacquire the inhibitor" >&2; return 1; }
  echo 'Passed a plain krab-agent.service restart adopts the live Pods and reacquires the inhibitor'

  vm 'sudo systemctl reboot' >/dev/null 2>&1 || true

  local i status reason phase saw_reason=0 saw_terminal=0 late_applied=0
  for ((i = 0; i < 150; i++)); do
    read -r status reason <<<"$(kc get node "$NODE" \
      -o jsonpath='{.status.conditions[?(@.type=="Ready")].status} {.status.conditions[?(@.type=="Ready")].reason}' 2>/dev/null || true)"
    if [[ $status == False && $reason == NodeShutdownInProgress ]] && (( ! late_applied )); then
      saw_reason=1
      kci apply -f - >/dev/null <<YAML
apiVersion: v1
kind: Pod
metadata: {name: sd-late, namespace: kube-system}
spec:
  nodeName: $NODE
  containers:
  - name: c
    image: busybox:1.37
    command: ["sleep", "3600"]
YAML
      late_applied=1
    fi
    phase=$(kc get pod sd-reg-1 -o jsonpath='{.status.phase}' 2>/dev/null || true)
    [[ $phase == Failed ]] && saw_terminal=1
    if (( late_applied )); then
      phase=$(kc get pod sd-late -n kube-system -o jsonpath='{.status.phase}' 2>/dev/null || true)
      if [[ $phase == Running ]]; then
        echo "the Pod assigned during shutdown started before the node came back Ready" >&2
        return 1
      fi
    fi
    if (( saw_reason && saw_terminal )) && ! vm_reachable; then
      break
    fi
    sleep 1
  done
  [[ $saw_reason == 1 ]] || { echo "node Ready never reported NodeShutdownInProgress" >&2; return 1; }
  [[ $saw_terminal == 1 ]] || { echo "sd-reg-1 never reached phase Failed" >&2; return 1; }
  [[ $late_applied == 1 ]] || {
    echo "sd-late was never assigned while the node reported NodeShutdownInProgress" >&2
    return 1
  }
  reason=$(kc get pod sd-reg-1 -o jsonpath='{.status.conditions[?(@.type=="Ready")].reason}' 2>/dev/null || true)
  [[ $reason == NodeShutdown ]] || { echo "sd-reg-1 Ready reason is $reason, expected NodeShutdown" >&2; return 1; }
  echo 'Passed shutdown stops running Pods with reason NodeShutdown and keeps admission closed for a newly assigned Pod'

  wait_until vm true
  WAIT=420 wait_until node_ready
  shutdown_inhibitor_held || { echo "the agent after the reboot must hold the inhibitor" >&2; return 1; }
  kc wait --for=condition=Ready pod/sd-late -n kube-system --timeout=180s
  echo 'Passed the node returns Ready=True and admission reopens after the reboot'

  WAIT=90 wait_until shutdown_markers_ordered || {
    vm 'sudo cat /var/lib/krab-shutdown/seq.log' >&2 || true
    echo "shutdown stop order is wrong" >&2
    return 1
  }
  echo 'Passed regular Pods stopped before the critical Pod within the shared budget'

  kc delete pod sd-reg-1 sd-reg-2 --wait --timeout=120s >/dev/null
  kc delete pod sd-crit sd-late -n kube-system --wait --timeout=120s >/dev/null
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
        image: busybox:1.37
        command: ["sleep", "infinity"]
EOY
  kc rollout status deployment/bb --timeout=420s >/dev/null
  sleep "$SETTLE"
  snapshot pods
}
