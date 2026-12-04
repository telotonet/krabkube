#!/usr/bin/env bash
set -euo pipefail

fixture=$1
test_binary=$2

install -d -m 0700 "$fixture/state/fixture-volume"
printf '%s\n' '{"Volumes":[{"VolName":"fixture-volume","VolID":"fixture-volume","VolSize":1048576,"VolAccessType":0}]}' > "$fixture/state/state.json"

"$fixture/hostpathplugin" --endpoint="unix://$fixture/driver.sock" \
    --statedir="$fixture/state" --nodeid=krab-csi-fixture > "$fixture/driver.log" 2>&1 &
driver_pid=$!
cleanup() {
    local status=$?
    kill "$driver_pid" 2>/dev/null || true
    wait "$driver_pid" 2>/dev/null || true
    if (( status != 0 )); then
        cat "$fixture/driver.log" >&2
    fi
}
trap cleanup EXIT

for ((attempt=0; attempt<100; attempt++)); do
    if [[ -S "$fixture/driver.sock" ]]; then
        break
    fi
    kill -0 "$driver_pid"
    sleep 0.1
done
test -S "$fixture/driver.sock"
KRAB_CSI_FIXTURE="$fixture" "$test_binary" --ignored --exact hostpath_shared_stage_and_two_publications

test "$(cat "$fixture/state/fixture-volume/from-writer")" = 'persistent data'
jq -e '.Volumes[0] | (.Staged | length) == 0 and (.Published | length) == 0' "$fixture/state/state.json"
