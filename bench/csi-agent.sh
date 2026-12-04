if [[ "$CSI_BENCH" == mounted ]]; then
  docker exec "${NODE}-a" sh -ec '
    umask 077
    dir=/data/csi-fixture
    mkdir -p "$dir/state/fixture-volume"
    printf "%s\n" "$1" > "$dir/state/state.json"
  ' sh '{"Volumes":[{"VolName":"fixture-volume","VolID":"fixture-volume","VolSize":1048576,"VolAccessType":0}]}'
  start_driver() {
    docker exec -d "${NODE}-a" sh -ec '
      umask 077
      mkdir -p /sys/fs/cgroup/csi-driver
      printf "%s\n" "$$" > /sys/fs/cgroup/csi-driver/cgroup.procs
      dir=/data/csi-fixture
      exec hostpathplugin --endpoint="unix://$dir/driver.sock" --statedir="$dir/state" --nodeid=node-a >> "$dir/driver.log" 2>&1
    '
  }
  driver_ready() {
    docker exec "${NODE}-a" sh -ec 'test -S /data/csi-fixture/driver.sock && pidof hostpathplugin >/dev/null'
  }
  start_driver
  wait_until driver_ready

  record_rss idle 10240
  driver_rss() {
    docker exec "${NODE}-a" sh -ec '
      pid=$(pidof hostpathplugin)
      awk -v phase="$1" '"'"'$1 == "VmRSS:" { print "CSI driver RSS", phase, $2, "KiB"; seen=1 } END { exit !seen }'"'"' "/proc/$pid/status"
    ' sh "$1"
  }
  driver_rss idle

  kci apply -f - >/dev/null <<'EOY'
apiVersion: storage.k8s.io/v1
kind: CSIDriver
metadata: {name: hostpath.csi.k8s.io}
spec:
  attachRequired: false
  volumeLifecycleModes: [Persistent]
---
apiVersion: v1
kind: PersistentVolume
metadata: {name: krab-csi-volume}
spec:
  capacity: {storage: 1Mi}
  volumeMode: Filesystem
  accessModes: [ReadWriteOnce]
  persistentVolumeReclaimPolicy: Retain
  storageClassName: ""
  csi:
    driver: hostpath.csi.k8s.io
    volumeHandle: fixture-volume
  nodeAffinity:
    required:
      nodeSelectorTerms:
      - matchExpressions:
        - key: kubernetes.io/hostname
          operator: In
          values: [node-a]
---
apiVersion: v1
kind: PersistentVolumeClaim
metadata: {name: krab-csi-claim}
spec:
  accessModes: [ReadWriteOnce]
  resources: {requests: {storage: 1Mi}}
  storageClassName: ""
  volumeName: krab-csi-volume
EOY
  kc wait --for=jsonpath='{.status.phase}'=Bound pvc/krab-csi-claim --timeout=90s
  for mode in rw ro; do
    claim_readonly=false
    [[ "$mode" == ro ]] && claim_readonly=true
    kci apply -f - >/dev/null <<EOY
apiVersion: v1
kind: Pod
metadata: {name: csi-$mode}
spec:
  nodeSelector: {kubernetes.io/hostname: node-a}
  containers:
  - name: c
    image: $BB
    command: [sleep, "3600"]
    volumeMounts: [{name: data, mountPath: /data}]
  volumes:
  - name: data
    persistentVolumeClaim: {claimName: krab-csi-claim, readOnly: $claim_readonly}
EOY
  done
  kc wait --for=condition=Ready pod/csi-rw pod/csi-ro --timeout=180s
  kc exec csi-rw -- sh -ec 'printf "persistent data\n" > /data/check'
  test "$(kc exec csi-ro -- cat /data/check)" = 'persistent data'
  output=$(kc exec csi-ro -- sh -ec '! printf x > /data/should-not-exist' 2>&1)
  [[ "$output" == *'Read-only file system'* ]]
  reader_id=$(kc get pod csi-ro -o jsonpath='{.status.containerStatuses[0].containerID}')
  driver_pid=$(docker exec "${NODE}-a" pidof hostpathplugin)
  docker exec "${NODE}-a" kill -TERM "$driver_pid"
  driver_stopped() { ! docker exec "${NODE}-a" kill -0 "$driver_pid" >/dev/null 2>&1; }
  wait_until driver_stopped
  docker exec "${NODE}-a" rm -f /data/csi-fixture/driver.sock
  start_driver
  wait_until driver_ready

  agent_pid=$(docker exec "${NODE}-a" cat /data/agent-fixture.pid)
  docker exec "${NODE}-a" touch /data/agent-fixture.hold
  docker exec "${NODE}-a" kill -TERM "$agent_pid"
  agent_stopped() { ! docker exec "${NODE}-a" kill -0 "$agent_pid" >/dev/null 2>&1; }
  wait_until agent_stopped
  kc delete pod csi-rw --force --grace-period=0 --wait=false
  docker exec "${NODE}-a" rm /data/agent-fixture.hold
  reader_after_restart() {
    local current_pid data
    current_pid=$(docker exec "${NODE}-a" cat /data/agent-fixture.pid) || return 1
    [[ -n "$current_pid" && "$current_pid" != "$agent_pid" ]] || return 1
    data=$(kc exec csi-ro -- cat /data/check) || return 1
    [[ "$data" == 'persistent data' ]]
  }
  wait_until reader_after_restart
  [[ -n "$reader_id" && "$(kc get pod csi-ro -o jsonpath='{.status.containerStatuses[0].containerID}')" == "$reader_id" ]]
  test "$(kc get pod csi-ro -o jsonpath='{.status.containerStatuses[0].restartCount}')" = 0

  orphan_clean() {
    docker exec "${NODE}-a" cat /data/csi-fixture/state/state.json |
      jq -e '.Volumes[0] | (.Staged | length) == 1 and (.Published | length) == 1' >/dev/null
  }
  wait_until orphan_clean
  test "$(kc exec csi-ro -- cat /data/check)" = 'persistent data'
  kc delete pod csi-ro --timeout=90s
  csi_clean() {
    docker exec "${NODE}-a" cat /data/csi-fixture/state/state.json |
      jq -e '.Volumes[0] | (.Staged | length) == 0 and (.Published | length) == 0' >/dev/null
  }
  wait_until csi_clean
  if docker exec "${NODE}-a" grep -q '/data/volumes/.csi/' /proc/1/mountinfo; then
    echo 'CSI mount survived deletion of its last Pod' >&2
    exit 1
  fi
  echo 'Passed kubectl CSI write, read-only publish, shared staging, driver and agent restart, and mount cleanup'
else
  record_rss idle 10240
fi

mounts=
volumes=
if [[ "$CSI_BENCH" == mounted ]]; then
  mounts='        volumeMounts: [{name: data, mountPath: /data}]'
  volumes='      volumes: [{name: data, persistentVolumeClaim: {claimName: krab-csi-claim}}]'
fi
kci apply -f - >/dev/null <<EOY
apiVersion: apps/v1
kind: Deployment
metadata: {name: rss}
spec:
  replicas: 20
  selector:
    matchLabels: {app: rss}
  template:
    metadata:
      labels: {app: rss}
    spec:
      nodeSelector: {kubernetes.io/hostname: node-a}
      containers:
      - name: c
        image: $BB
        command: [sleep, "3600"]
$mounts
$volumes
EOY
kc rollout status deployment/rss --timeout=240s
record_rss '20 pods' 15360
if [[ "$CSI_BENCH" == mounted ]]; then
  driver_rss '20 pods'
fi
