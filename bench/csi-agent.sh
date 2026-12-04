if [[ "$CSI_BENCH" == mounted ]]; then
  docker exec -d "${NODE}-a" sh -ec '
    umask 077
    dir=/data/csi-fixture
    mkdir -p "$dir/state/fixture-volume"
    printf "%s\n" "$1" > "$dir/state/state.json"
    exec hostpathplugin --endpoint="unix://$dir/driver.sock" --statedir="$dir/state" --nodeid=node-a > "$dir/driver.log" 2>&1
  ' sh '{"Volumes":[{"VolName":"fixture-volume","VolID":"fixture-volume","VolSize":1048576,"VolAccessType":0}]}'
  driver_ready() { docker exec "${NODE}-a" test -S /data/csi-fixture/driver.sock; }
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
  kc delete pod csi-rw --timeout=90s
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
  echo 'Passed kubectl CSI write, read-only publish, shared staging, and mount cleanup'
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
