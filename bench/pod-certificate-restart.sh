certificate_dir=$(mktemp -d "$TMP/pcr.XXXXXX")
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes \
  -subj /CN=krab-fixture-ca -days 2 -addext basicConstraints=critical,CA:TRUE \
  -keyout "$certificate_dir/ca.key" -out "$certificate_dir/ca.pem" 2>/dev/null
jq -n --rawfile trust "$certificate_dir/ca.pem" '{
  apiVersion: "certificates.k8s.io/v1", kind: "ClusterTrustBundle",
  metadata: {name: "krab-fixture-root"}, spec: {trustBundle: $trust}
}' | kci create -f - >/dev/null

kci create -f - >/dev/null <<EOY
apiVersion: v1
kind: Pod
metadata: {name: pcr-restart}
spec:
  nodeSelector: {kubernetes.io/hostname: node-a}
  containers:
  - name: c
    image: $BB
    command: [sh, -ec, "touch /tmp/ready; exec sleep 3600"]
    readinessProbe:
      exec: {command: [sh, -ec, "test -s /identity/credential.pem && test -f /tmp/ready"]}
      periodSeconds: 2
      failureThreshold: 1
    volumeMounts: [{name: identity, mountPath: /identity, readOnly: true}]
  volumes:
  - name: identity
    projected:
      sources:
      - podCertificate:
          signerName: fixture.krab.invalid/pod
          keyType: ECDSAP256
          credentialBundlePath: credential.pem
      - clusterTrustBundle: {name: krab-fixture-root, path: ca.pem}
EOY

pcr_created() {
  pcr=$(kc get podcertificaterequests --field-selector spec.signerName=fixture.krab.invalid/pod -o name) || return
  [[ -n "$pcr" && "$pcr" != *$'\n'* ]]
}
wait_until pcr_created
kc get "$pcr" -o jsonpath='{.spec.stubPKCS10Request}' |
  openssl base64 -d -A > "$certificate_dir/request.der"
openssl x509 -req -inform DER -in "$certificate_dir/request.der" \
  -CA "$certificate_dir/ca.pem" -CAkey "$certificate_dir/ca.key" \
  -days 1 -set_serial 1 -out "$certificate_dir/leaf.pem"

certificate_time() {
  local value
  value=$(openssl x509 -in "$certificate_dir/leaf.pem" -noout "-$1")
  date -u -d "${value#*=} ${2:-}" +'%Y-%m-%dT%H:%M:%SZ'
}
patch=$(jq -n --rawfile chain "$certificate_dir/leaf.pem" \
  --arg start "$(certificate_time startdate)" \
  --arg refresh "$(certificate_time startdate '+ 1 hour')" \
  --arg expires "$(certificate_time enddate)" '{
  status: {
    conditions: [{
      type: "Issued", status: "True", reason: "FixtureSigned",
      message: "Signed by the restart fixture", lastTransitionTime: $start
    }],
    certificateChain: $chain, notBefore: $start, beginRefreshAt: $refresh, notAfter: $expires
  }
}')
kc patch "$pcr" --subresource=status --type=merge -p "$patch" >/dev/null
kc wait --for=condition=Ready pod/pcr-restart --timeout=120s
pcr_container=$(kc get pod pcr-restart -o jsonpath='{.status.containerStatuses[0].containerID}')
test -n "$pcr_container"
pcr_bundle_digest() { kc exec pcr-restart -- sha256sum /identity/credential.pem; }
bundle_digest=$(pcr_bundle_digest)
test -n "$bundle_digest"

agent_pid=$(docker exec "${NODE}-a" cat /data/agent-fixture.pid)
docker exec "${NODE}-a" touch /data/agent-fixture.hold
docker exec "${NODE}-a" kill -TERM "$agent_pid"
pcr_agent_stopped() { ! docker exec "${NODE}-a" kill -0 "$agent_pid" >/dev/null 2>&1; }
wait_until pcr_agent_stopped

# The signer is a one-shot step above. Neither input can be fetched on restart.
kc delete "$pcr" >/dev/null
kc delete clustertrustbundle/krab-fixture-root >/dev/null
docker exec "${NODE}-a" rm /data/agent-fixture.hold
pcr_agent_restarted() {
  local current_pid
  current_pid=$(docker exec "${NODE}-a" cat /data/agent-fixture.pid) || return
  [[ -n "$current_pid" && "$current_pid" != "$agent_pid" ]] && kubelet_healthz node-a
}
pcr_mount_failed() {
  kc get events --field-selector involvedObject.name=pcr-restart,reason=FailedMount -o json |
    jq -e 'any(.items[]; .message | contains("ClusterTrustBundle \"krab-fixture-root\" not found"))' >/dev/null
}
wait_until pcr_agent_restarted
wait_until pcr_mount_failed
kc exec pcr-restart -- rm /tmp/ready
kc wait --for=condition=Ready=false pod/pcr-restart --timeout=90s
kc exec pcr-restart -- touch /tmp/ready
kc wait --for=condition=Ready pod/pcr-restart --timeout=90s
test "$(pcr_bundle_digest)" = "$bundle_digest"
test "$(kc get pod pcr-restart -o jsonpath='{.status.containerStatuses[0].containerID} {.status.containerStatuses[0].restartCount}')" = "$pcr_container 0"
pcr=$(kc get podcertificaterequests --field-selector spec.signerName=fixture.krab.invalid/pod -o name)
test -z "$pcr"
record_rss after-pcr-restart 10240
kc delete pod pcr-restart --timeout=90s
echo 'Passed PodCertificate readoption and readiness after agent restart without a signer or trust bundle'
