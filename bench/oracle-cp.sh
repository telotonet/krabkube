#!/bin/bash
set -euo pipefail
cd "$(dirname "$0")"
NAME=${NAME:-krab-oracle-cp}
PORT=${PORT:-16410}
IMAGE=${K3S_IMAGE:-rancher/k3s:v1.34.1-k3s1}
OUT=${OUT:-$HOME/krab-oracle}
kc() { docker exec "$NAME" kubectl "$@"; }
kci() { docker exec -i "$NAME" kubectl "$@"; }
if [ "${1:-}" = down ]; then
  docker rm -f "$NAME" >/dev/null 2>&1 || true
  rm -rf "$OUT"
  exit 0
fi
docker rm -f "$NAME" >/dev/null 2>&1 || true
rm -rf "$OUT"
mkdir -p "$OUT"
chmod 700 "$OUT"
docker run -d --name "$NAME" --privileged --label krab.io/bench=1 -p 127.0.0.1:$PORT:6443 -e K3S_TOKEN="$(openssl rand -hex 16)" "$IMAGE" server --disable=traefik --disable=servicelb --disable=metrics-server --disable=local-storage --disable=coredns --disable-agent --egress-selector-mode=disabled --tls-san 127.0.0.1 --write-kubeconfig-mode=600 --kube-apiserver-arg=enable-bootstrap-token-auth=true >/dev/null
until kc get --raw /readyz >/dev/null 2>&1; do sleep 2; done
ID=$(openssl rand -hex 3)
SECRET=$(openssl rand -hex 8)
kci apply -f - >/dev/null <<EOY
apiVersion: v1
kind: Secret
type: bootstrap.kubernetes.io/token
metadata: {name: bootstrap-token-$ID, namespace: kube-system}
stringData:
  token-id: "$ID"
  token-secret: "$SECRET"
  usage-bootstrap-authentication: "true"
  usage-bootstrap-signing: "true"
  auth-extra-groups: system:bootstrappers:krab
---
apiVersion: rbac.authorization.k8s.io/v1
kind: ClusterRoleBinding
metadata: {name: krab-bootstrap-create}
roleRef: {apiGroup: rbac.authorization.k8s.io, kind: ClusterRole, name: system:node-bootstrapper}
subjects: [{apiGroup: rbac.authorization.k8s.io, kind: Group, name: "system:bootstrappers:krab"}]
---
apiVersion: rbac.authorization.k8s.io/v1
kind: ClusterRoleBinding
metadata: {name: krab-bootstrap-approve}
roleRef: {apiGroup: rbac.authorization.k8s.io, kind: ClusterRole, name: "system:certificates.k8s.io:certificatesigningrequests:nodeclient"}
subjects: [{apiGroup: rbac.authorization.k8s.io, kind: Group, name: "system:bootstrappers:krab"}]
---
apiVersion: rbac.authorization.k8s.io/v1
kind: ClusterRoleBinding
metadata: {name: krab-node-renew}
roleRef: {apiGroup: rbac.authorization.k8s.io, kind: ClusterRole, name: "system:certificates.k8s.io:certificatesigningrequests:selfnodeclient"}
subjects: [{apiGroup: rbac.authorization.k8s.io, kind: Group, name: "system:nodes"}]
EOY
kci apply -f - < ../deploy/cluster/krab-agent-rbac.yaml >/dev/null
echo "$ID.$SECRET" > "$OUT/join-token"
docker cp "$NAME:/var/lib/rancher/k3s/server/tls/server-ca.crt" "$OUT/server-ca.crt" >/dev/null
docker cp "$NAME:/var/lib/rancher/k3s/server/tls/client-ca.crt" "$OUT/client-ca.crt" >/dev/null
openssl x509 -in "$OUT/server-ca.crt" -pubkey -noout | openssl pkey -pubin -outform der | openssl dgst -sha256 | awk '{print "sha256:"$NF}' > "$OUT/ca-hash"
docker cp "$NAME:/etc/rancher/k3s/k3s.yaml" "$OUT/admin.kubeconfig" >/dev/null
chmod 600 "$OUT"/*
echo "control plane up on 127.0.0.1:$PORT, join files in $OUT"
