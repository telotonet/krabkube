agent_pid() { vm 'systemctl show -p MainPID --value krab-agent'; }
agent_restarted() {
  local current
  current=$(agent_pid) || return
  [[ $current =~ ^[1-9][0-9]*$ && $current != "$1" ]] &&
    kc get --raw "/api/v1/nodes/$NODE/proxy/healthz" >/dev/null
}

pod=$(kc get pods -l app=bb -o 'jsonpath={.items[0].metadata.name}')
pod_status() {
  local status
  status=$(kc get pod "$pod" -o 'jsonpath={.status.containerStatuses[0].containerID} {.status.containerStatuses[0].restartCount}') || return
  [[ $status == *://?* ]] || return 1
  printf '%s\n' "${status#*://}"
}
pod_id() { kc get pod "${1:-$pod}" -o 'jsonpath={.status.containerStatuses[0].containerID}'; }
new_pod_id() {
  local id
  id=$(pod_id uid-check) || return
  [[ $id =~ ^native://krab_uid__[a-f0-9]{64}_c$ ]] || {
    echo "Expected a UID-based ID for uid-check, got: $id" >&2
    return 1
  }
  printf '%s\n' "${id#native://}"
}
create_uid_check_pod() {
  kci create -f - >/dev/null <<EOY
apiVersion: v1
kind: Pod
metadata: {name: uid-check}
spec:
  nodeSelector: {kubernetes.io/hostname: $NODE}
  terminationGracePeriodSeconds: 1
  containers:
  - name: c
    image: $BUSYBOX_IMAGE
    command: ["sh", "-ec", "mkdir -p /tmp/www; echo uid-check | tee /tmp/www/index.html; exec httpd -f -p 8080 -h /tmp/www"]
EOY
  kc wait --for=condition=Ready pod/uid-check --timeout=120s >/dev/null
}
uid_check_connects() {
  local ip
  ip=$(kc get pod uid-check -o 'jsonpath={.status.podIP}') || return
  [[ $(kc exec "$pod" -- wget -q -T 3 -O - "http://$ip:8080/") == uid-check ]]
}
original_status=$(pod_status)
[[ $original_status == ?*' 0' ]]
if [[ $KRAB_VERSION == v0.2.10 ]]; then
  [[ $(pod_id) == native://krab_default_*_c ]]
fi
kc exec "$pod" -- sh -ec 'printf "before-upgrade\n" > /tmp/upgrade-marker'
original_config=$(vm 'sudo sha256sum /etc/krab/agent.env')
release_hash=$(vm 'sha256sum < /usr/local/bin/krab')
candidate_hash=$(sha256sum < "$KRAB")
[[ $candidate_hash != "$release_hash" ]]
printf 'Passed release install and join (%s, %s)\n' "$KRAB_VERSION" "$release_hash" | tee -a "$OUT"
printf 'Container ID under the release agent (%s)\n' "$(pod_id)" | tee -a "$OUT"

old_pid=$(agent_pid)
vm '
  set -eu
  stage=$(mktemp -d)
  trap '\''rm -rf "$stage"'\'' EXIT
  cat > "$stage/krab"
  chmod 755 "$stage/krab"
  cp /usr/local/bin/youki "$stage/youki"
  sudo sh deploy/install-agent.sh "$stage/krab" "$stage/youki"
  sudo systemctl restart krab-agent
' < "$KRAB"
WAIT=120 wait_until agent_restarted "$old_pid"
test "$(vm 'sha256sum < /usr/local/bin/krab')" = "$candidate_hash"
test "$(vm 'sudo sha256sum /etc/krab/agent.env')" = "$original_config"
test "$(kc exec "$pod" -- cat /tmp/upgrade-marker)" = before-upgrade
test "$(pod_status)" = "$original_status"
printf 'Container ID under the candidate agent (%s)\n' "$(pod_id)" | tee -a "$OUT"
printf 'Passed candidate upgrade with config and Pod preserved (%s)\n' "$candidate_hash" | tee -a "$OUT"

create_uid_check_pod
new_id=$(new_pod_id)
digest=${new_id#krab_uid__}
cgroup=/sys/fs/cgroup/krab/_uid_${digest%_c}
vm "test -d '$cgroup/c'"
kc exec uid-check -- touch /tmp/restart-marker
WAIT=60 wait_until uid_check_connects

old_pid=$(agent_pid)
vm "sudo sed -i '/^KRAB_ARGS=/s/\$/ --teardown-on-exit/' /etc/krab/agent.env && sudo systemctl restart krab-agent"
WAIT=120 wait_until agent_restarted "$old_pid"
test "$(kc exec "$pod" -- cat /tmp/upgrade-marker)" = before-upgrade
test "$(pod_status)" = "$original_status"
test "$(new_pod_id)" = "$new_id"
kc exec uid-check -- test -f /tmp/restart-marker
kc logs "$pod" >/dev/null
kc logs uid-check | grep -Fx uid-check
WAIT=60 wait_until uid_check_connects
printf 'Passed restart with both containers preserved (%s)\n' "$new_id" | tee -a "$OUT"

kc delete pod uid-check --timeout=90s >/dev/null
create_uid_check_pod
replacement_id=$(new_pod_id)
test "$replacement_id" != "$new_id"
WAIT=60 wait_until vm "test ! -e '$cgroup' && sudo test ! -e /var/lib/krab-agent/native/containers/$new_id"
WAIT=60 wait_until uid_check_connects
printf 'Passed same-name Pod recreation and old cgroup cleanup (%s)\n' "$replacement_id" | tee -a "$OUT"

WAIT=60 wait_until vm 'test -d /sys/class/net/krab0 && sudo nft list table inet krab_krab0 && sudo nft list table ip krab_svc'
printf 'nft tables before uninstall (%s)\n' "$(vm 'sudo nft list tables' | tr '\n' ' ')" | tee -a "$OUT"
netns=$(vm 'sudo ip netns list')
grep -q '^krab-' <<< "$netns"
vm 'sudo systemctl disable --now krab-agent'
vm 'test ! -e /sys/class/net/krab0 && ! systemctl is-active --quiet krab-agent'
netns=$(vm 'sudo ip netns list')
tables=$(vm 'sudo nft list tables')
if grep -q '^krab-' <<< "$netns" || grep -Eq '^table (inet (krab_krab0|krab_np)|ip6? krab_svc)$' <<< "$tables"; then
  echo 'krab network state remains after shutdown' >&2
  exit 1
fi
vm 'sudo rm -f /etc/systemd/system/krab-agent.service /usr/local/bin/krab && sudo systemctl daemon-reload'
kc delete pod uid-check --wait=false >/dev/null
kc delete deployment bb --wait=false >/dev/null
kc delete node "$NODE" --timeout=45s >/dev/null
echo 'Passed agent uninstall and cleanup of its bridge, network namespaces and nftables tables' | tee -a "$OUT"
cat "$OUT"
