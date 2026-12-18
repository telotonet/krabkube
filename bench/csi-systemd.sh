#!/bin/bash

install_csi_systemd_driver() {
  vm 'sudo install -d -m 0700 /var/lib/krab-csi-fixture/state/fixture-volume'
  vm 'sudo tee /usr/local/bin/hostpathplugin >/dev/null && sudo chmod 755 /usr/local/bin/hostpathplugin' < "$CSI_SYSTEMD_DRIVER"
  printf '%s\n' '{"Volumes":[{"VolName":"fixture-volume","VolID":"fixture-volume","VolSize":1048576,"VolAccessType":0}]}' |
    vm 'sudo tee /var/lib/krab-csi-fixture/state/state.json >/dev/null'
  vm 'sudo systemd-run --unit=krab-csi-fixture -p UMask=0077 /usr/local/bin/hostpathplugin --endpoint=unix:///var/lib/krab-csi-fixture/driver.sock --statedir=/var/lib/krab-csi-fixture/state --nodeid=worker-1gb'
  WAIT=30 wait_until vm 'sudo test -S /var/lib/krab-csi-fixture/driver.sock'
}

csi_systemd_mounts() {
  local expected=$1
  vm 'sudo cat /var/lib/krab-csi-fixture/state/state.json' |
    jq -e --argjson count "$expected" '.Volumes[0] | (.Staged | length) == $count and (.Published | length) == $count' >/dev/null || return 1
  vm "sudo bash -es -- $expected" <<'SCRIPT'
set -o pipefail
agent=$(systemctl show -p MainPID --value krab-agent)
driver=$(systemctl show -p MainPID --value krab-csi-fixture)
[[ $agent =~ ^[1-9][0-9]*$ && $driver =~ ^[1-9][0-9]*$ ]]
for pid in 1 "$agent" "$driver"; do
  awk -v expected="$1" 'index($5, "/var/lib/krab-agent/volumes/.csi/") == 1 { count++ } END { exit count != expected }' "/proc/$pid/mountinfo"
done
SCRIPT
}

run_csi_systemd() {
  local agent_pid container_id container_start
  [[ $(vm 'systemctl show -p PrivateTmp --value krab-agent') == yes ]]
  kci apply -f - >/dev/null <<YAML
apiVersion: storage.k8s.io/v1
kind: CSIDriver
metadata: {name: hostpath.csi.k8s.io}
spec:
  attachRequired: false
---
apiVersion: v1
kind: PersistentVolume
metadata: {name: csi-systemd}
spec:
  capacity: {storage: 1Mi}
  accessModes: [ReadWriteOnce]
  persistentVolumeReclaimPolicy: Retain
  storageClassName: ""
  csi: {driver: hostpath.csi.k8s.io, volumeHandle: fixture-volume}
---
apiVersion: v1
kind: PersistentVolumeClaim
metadata: {name: csi-systemd}
spec:
  accessModes: [ReadWriteOnce]
  resources: {requests: {storage: 1Mi}}
  storageClassName: ""
  volumeName: csi-systemd
---
apiVersion: v1
kind: Pod
metadata: {name: csi-systemd}
spec:
  nodeSelector: {kubernetes.io/hostname: $NODE}
  containers:
  - name: c
    image: $BUSYBOX_IMAGE
    command: [sleep, "3600"]
    volumeMounts: [{name: csi, mountPath: /data}]
  volumes:
  - name: csi
    persistentVolumeClaim: {claimName: csi-systemd}
YAML
  kc wait --for=condition=Ready pod/csi-systemd --timeout=180s
  kc exec csi-systemd -- sh -ec 'echo persists > /data/check'
  [[ $(vm 'sudo cat /var/lib/krab-csi-fixture/state/fixture-volume/check') == persists ]]
  csi_systemd_mounts 1
  echo 'Passed CSI staging and publish visibility in host, driver, worker and Pod'
  vm "$RSS_CMD"

  agent_pid=$(vm 'systemctl show -p MainPID --value krab-agent')
  container_id=$(kc get pod csi-systemd -o jsonpath='{.status.containerStatuses[0].containerID}')
  [[ -n $container_id ]]
  container_start=$(kc exec csi-systemd -- awk '{ print $22 }' /proc/1/stat)
  vm 'sudo systemctl restart krab-agent'
  WAIT=60 wait_until kc get --raw "/api/v1/nodes/$NODE/proxy/healthz"
  [[ $(vm 'systemctl show -p MainPID --value krab-agent') != "$agent_pid" ]]
  [[ $(kc get pod csi-systemd -o jsonpath='{.status.containerStatuses[0].containerID}') == "$container_id" ]]
  [[ $(kc exec csi-systemd -- awk '{ print $22 }' /proc/1/stat) == "$container_start" ]]
  [[ $(kc exec csi-systemd -- cat /data/check) == persists ]]
  csi_systemd_mounts 1
  echo 'Passed CSI Pod and mount survival across krab-agent.service restart'

  kc delete pod csi-systemd --timeout=90s
  WAIT=60 wait_until csi_systemd_mounts 0
  echo 'Passed CSI mount cleanup after the last Pod'
}
