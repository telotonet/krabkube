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
pod_id() { kc get pod "$pod" -o 'jsonpath={.status.containerStatuses[0].containerID}'; }
original_status=$(pod_status)
[[ $original_status == ?*' 0' ]]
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

old_pid=$(agent_pid)
vm "sudo sed -i '/^KRAB_ARGS=/s/\$/ --teardown-on-exit/' /etc/krab/agent.env && sudo systemctl restart krab-agent"
WAIT=120 wait_until agent_restarted "$old_pid"
test "$(kc exec "$pod" -- cat /tmp/upgrade-marker)" = before-upgrade
test "$(pod_status)" = "$original_status"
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
kc delete deployment bb --wait=false >/dev/null
kc delete node "$NODE" --timeout=45s >/dev/null
echo 'Passed agent uninstall and cleanup of its bridge, network namespaces and nftables tables' | tee -a "$OUT"
cat "$OUT"
