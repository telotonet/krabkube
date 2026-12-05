# shellcheck shell=bash
# Sourced by cluster-net.sh when REGISTRY_BENCH=1 (T48 private registries).
# Runs registry:2 with TLS and htpasswd auth on the bench network. node-a trusts the
# fixture CA through SSL_CERT_FILE. Cases: an anonymous pull is refused with a clear
# error, imagePullSecrets credentials make the same image pull, and a secret created
# after the pod started is picked up on a later retry.

setup_registry() {
  REG=${NODE}-reg
  REG_BASE=$(docker network inspect "$NETWORK" -f "{{(index .IPAM.Config 0).Subnet}}" | sed 's#/[0-9]*$##' | cut -d. -f1-3)
  REG_IP=$REG_BASE.250
  REG_PASS=$(openssl rand -hex 12)
  openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes \
    -keyout "$TMP/reg-ca.key" -out "$TMP/reg-ca.pem" -days 2 \
    -subj "/CN=krab bench registry CA" \
    -addext "basicConstraints=critical,CA:TRUE,pathlen:0" \
    -addext "keyUsage=critical,keyCertSign,cRLSign" \
    -addext "subjectKeyIdentifier=hash" >/dev/null 2>&1
  openssl req -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes \
    -keyout "$TMP/reg-tls.key" -out "$TMP/reg-csr.pem" -subj "/CN=krab-bench-registry" >/dev/null 2>&1
  openssl x509 -req -in "$TMP/reg-csr.pem" -CA "$TMP/reg-ca.pem" -CAkey "$TMP/reg-ca.key" \
    -set_serial 1 -days 2 -extfile <(printf 'subjectAltName=IP:%s\nbasicConstraints=critical,CA:FALSE\nkeyUsage=critical,digitalSignature\nextendedKeyUsage=serverAuth\nauthorityKeyIdentifier=keyid:always\n' "$REG_IP") \
    -out "$TMP/reg-tls.crt" >/dev/null 2>&1
  docker run --rm --entrypoint htpasswd "${REGISTRY_TOOLS_IMAGE:-httpd:2}" -Bbn krabuser "$REG_PASS" >"$TMP/reg-htpasswd"
  docker run -d --name "$REG" --network $NETWORK --ip "$REG_IP" --label krab.io/bench=1 \
    -v "$TMP/reg-tls.crt:/certs/tls.crt:ro" -v "$TMP/reg-tls.key:/certs/tls.key:ro" \
    -v "$TMP/reg-htpasswd:/auth/htpasswd:ro" \
    -e REGISTRY_HTTP_ADDR=0.0.0.0:5000 \
    -e REGISTRY_HTTP_TLS_CERTIFICATE=/certs/tls.crt \
    -e REGISTRY_HTTP_TLS_KEY=/certs/tls.key \
    -e REGISTRY_AUTH=htpasswd \
    -e REGISTRY_AUTH_HTPASSWD_REALM='krab bench' \
    -e REGISTRY_AUTH_HTPASSWD_PATH=/auth/htpasswd \
    "${REGISTRY_IMAGE:-registry:2}" >/dev/null
  reg_auth_only() {
    [[ "$(curl -s --max-time 3 -o /dev/null -w '%{http_code}' --cacert "$TMP/reg-ca.pem" \
      "https://$REG_IP:5000/v2/")" == 401 ]]
  }
  wait_until reg_auth_only
  sudo mkdir -p "/etc/docker/certs.d/$REG_IP:5000"
  sudo cp "$TMP/reg-ca.pem" "/etc/docker/certs.d/$REG_IP:5000/ca.crt"
  docker login -u krabuser -p "$REG_PASS" "$REG_IP:5000" >/dev/null
  docker pull "$BB" >/dev/null
  docker tag "$BB" "$REG_IP:5000/krab/busybox:t48"
  docker tag "$BB" "$REG_IP:5000/krab/busybox:t48-late"
  docker push "$REG_IP:5000/krab/busybox:t48" >/dev/null
  docker push "$REG_IP:5000/krab/busybox:t48-late" >/dev/null
  REG_DIGEST=$(docker image inspect --format '{{range .RepoDigests}}{{println .}}{{end}}' \
    "$REG_IP:5000/krab/busybox:t48" | awk -F@ -v repo="$REG_IP:5000/krab/busybox" '$1 == repo {print $2; exit}')
  [[ "$REG_DIGEST" =~ ^sha256:[0-9a-f]{64}$ ]]
  docker logout "$REG_IP:5000" >/dev/null
  echo "Bench private registry $REG_IP:5000 serves two tags behind htpasswd auth"

  REG_BEARER=${REG}-bearer
  (umask 077; printf 'krabuser:%s' "$REG_PASS" | openssl base64 -A > "$TMP/reg-basic")
  docker run -d --name "$REG_BEARER" --network "container:$REG" --label krab.io/bench=1 \
    -e "REGISTRY_IP=$REG_IP" \
    -v "$PWD/registry-bearer.py:/app/registry-bearer.py:ro" \
    -v "$TMP/reg-ca.pem:/certs/ca.pem:ro" \
    -v "$TMP/reg-tls.crt:/certs/tls.crt:ro" -v "$TMP/reg-tls.key:/certs/tls.key:ro" \
    -v "$TMP/reg-basic:/certs/basic:ro" \
    python:3.13-alpine python /app/registry-bearer.py >/dev/null
  bearer_ready() {
    [[ "$(curl -s --max-time 3 -o /dev/null -w '%{http_code}' --cacert "$TMP/reg-ca.pem" \
      "https://$REG_IP:5001/v2/")" == 401 ]]
  }
  wait_until bearer_ready
}

run_registry_cases() {
  record_rss idle 10240
  kci apply -f - >/dev/null <<EOY
apiVersion: v1
kind: Pod
metadata: {name: anon}
spec:
  nodeSelector: {kubernetes.io/hostname: node-a}
  containers:
  - name: c
    image: $REG_IP:5000/krab/busybox:t48
    command: ["sleep", "3600"]
EOY
  anon_rejected() {
    local waiting
    waiting=$(kc get pod anon -o jsonpath='{.status.containerStatuses[0].state.waiting}') || return 1
    [[ "$waiting" == *'"reason":"ErrImagePull"'* && "$waiting" == *"auth challenge"* ]]
  }
  wait_until anon_rejected
  echo "Passed anonymous pull refused with a clear ErrImagePull"
  kc delete pod anon --timeout=60s >/dev/null

  kci create secret docker-registry regcred --docker-server="$REG_IP:5000" \
    --docker-username=krabuser --docker-password="$REG_PASS" >/dev/null
  kci apply -f - >/dev/null <<EOY
apiVersion: v1
kind: Pod
metadata: {name: priv}
spec:
  nodeSelector: {kubernetes.io/hostname: node-a}
  imagePullSecrets: [{name: regcred}]
  containers:
  - name: c
    image: $REG_IP:5000/krab/busybox:t48
    command: ["sleep", "3600"]
EOY
  kc wait --for=condition=Ready pod/priv --timeout=240s
  echo "Passed imagePullSecrets pull from the private registry"

  kci apply -f - >/dev/null <<EOY
apiVersion: v1
kind: Pod
metadata: {name: late}
spec:
  nodeSelector: {kubernetes.io/hostname: node-a}
  imagePullSecrets: [{name: late-cred}]
  containers:
  - name: c
    image: $REG_IP:5000/krab/busybox:t48-late
    command: ["sleep", "3600"]
EOY
  late_rejected() {
    local waiting
    waiting=$(kc get pod late -o jsonpath='{.status.containerStatuses[0].state.waiting}') || return 1
    [[ "$waiting" == *'"reason":"ErrImagePull"'* ]]
  }
  wait_until late_rejected
  kci create secret docker-registry late-cred --docker-server="$REG_IP:5000" \
    --docker-username=krabuser --docker-password="$REG_PASS" >/dev/null
  kc wait --for=condition=Ready pod/late --timeout=240s
  echo "Passed pull after the imagePullSecrets Secret appeared later"

  kc get pods -o wide
  record_rss "2 private-registry pods" 15360

  kci create secret docker-registry bearer-cred --docker-server="$REG_IP:5001" \
    --docker-username=krabuser --docker-password="$REG_PASS" >/dev/null
  kci apply -f - >/dev/null <<EOY
apiVersion: v1
kind: Pod
metadata: {name: bearer}
spec:
  nodeSelector: {kubernetes.io/hostname: node-a}
  imagePullSecrets: [{name: bearer-cred}]
  containers:
  - name: c
    image: $REG_IP:5001/krab/busybox:t48
    imagePullPolicy: Always
    command: ["sleep", "3600"]
EOY
  kc wait --for=condition=Ready pod/bearer --timeout=240s
  echo "Passed imagePullSecrets pull with a same-origin Bearer token issuer"
  record_rss "3 private-registry pods" 15360

  kci apply -f - >/dev/null <<EOY
apiVersion: v1
kind: Pod
metadata: {name: pinned}
spec:
  nodeSelector: {kubernetes.io/hostname: node-a}
  imagePullSecrets: [{name: bearer-cred}]
  containers:
  - name: c
    image: $REG_IP:5001/krab/busybox:unused@$REG_DIGEST
    imagePullPolicy: Always
    command: ["sleep", "3600"]
EOY
  kc wait --for=condition=Ready pod/pinned --timeout=240s
  echo "Passed pull by digest with an unpublished tag in the image reference"
}
