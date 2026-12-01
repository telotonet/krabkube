#!/bin/sh
set -eu

node=${1:?usage: approve-serving-csr.sh NODE_NAME}

kubectl get node "$node" >/dev/null
want_ip=$(kubectl get node "$node" -o jsonpath='{.status.addresses[?(@.type=="InternalIP")].address}')

for csr in $(kubectl get csr -o jsonpath='{range .items[?(@.spec.signerName=="kubernetes.io/kubelet-serving")]}{.metadata.name}{"\n"}{end}'); do
    user=$(kubectl get csr "$csr" -o jsonpath='{.spec.username}')
    [ "$user" = "system:node:$node" ] || continue
    approved=$(kubectl get csr "$csr" -o jsonpath='{.status.conditions[?(@.type=="Approved")].type}')
    [ -z "$approved" ] || continue
    req=$(kubectl get csr "$csr" -o jsonpath='{.spec.request}' | base64 -d)
    text=$(printf '%s' "$req" | openssl req -noout -text)
    printf '%s' "$text" | grep -q "CN *= *system:node:$node" || continue
    names=$(printf '%s' "$text" | grep -o 'DNS:[^, ]*' | cut -d: -f2 | sort -u)
    [ "$names" = "$node" ] || { echo "skip $csr: SAN names ($names) differ from the node name" >&2; continue; }
    ips=$(printf '%s' "$text" | grep -o 'IP Address:[0-9.]*' | cut -d: -f2 | sort -u)
    [ "$ips" = "$want_ip" ] || { echo "skip $csr: SAN IPs ($ips) differ from the node InternalIP ($want_ip)" >&2; continue; }
    kubectl certificate approve "$csr"
done
