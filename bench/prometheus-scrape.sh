#!/bin/bash

check_prometheus_scrape() {
  local config="$TMP/prometheus" node_ip prom_ip
  mkdir -m 700 "$config"
  node_ip=$(kc get node node-a -o jsonpath='{.status.addresses[?(@.type=="InternalIP")].address}')
  docker cp "$SERVER:/var/lib/rancher/k3s/server/tls/server-ca.crt" "$config/ca.crt" >/dev/null
  kci apply -f - >/dev/null <<'YAML'
apiVersion: v1
kind: ServiceAccount
metadata: {name: krab-prometheus, namespace: default}
---
apiVersion: rbac.authorization.k8s.io/v1
kind: ClusterRole
metadata: {name: krab-prometheus}
rules:
- apiGroups: [""]
  resources: [nodes/metrics]
  resourceNames: [node-a]
  verbs: [get]
---
apiVersion: rbac.authorization.k8s.io/v1
kind: ClusterRoleBinding
metadata: {name: krab-prometheus}
roleRef: {apiGroup: rbac.authorization.k8s.io, kind: ClusterRole, name: krab-prometheus}
subjects: [{kind: ServiceAccount, name: krab-prometheus, namespace: default}]
YAML
  (umask 077; kc -n default create token krab-prometheus > "$config/token")
  (umask 077; printf 'Authorization: Bearer %s\n' "$(<"$config/token")" > "$config/header")
  [[ $(curl -sS --max-time 10 --cacert "$config/ca.crt" -o /dev/null -w '%{http_code}' "https://$node_ip:10250/metrics") == 401 ]]
  [[ $(curl -sS --max-time 10 --cacert "$config/ca.crt" -H "@$config/header" -o /dev/null -w '%{http_code}' "https://$node_ip:10250/stats/summary") == 403 ]]
  echo "Passed unauthenticated scrape and metrics-only RBAC checks"

  cat > "$config/prometheus.yml" <<YAML
global:
  scrape_interval: 5s
  scrape_timeout: 4s
scrape_configs:
- job_name: krab-kubelet
  scheme: https
  authorization:
    credentials_file: /fixture/token
  tls_config:
    ca_file: /fixture/ca.crt
  static_configs:
  - targets: ['$node_ip:10250']
YAML
  docker run -d --name "$PROM" --network "$NETWORK" --user "$(id -u):$(id -g)" \
    -v "$config:/fixture:ro" prom/prometheus:v3.5.0 \
    --config.file=/fixture/prometheus.yml --storage.tsdb.path=/tmp/prometheus >/dev/null
  prom_ip=$(docker inspect "$PROM" -f "{{(index .NetworkSettings.Networks \"$NETWORK\").IPAddress}}")
  wait_until prometheus_has_worker_samples "$prom_ip"
  echo "Passed Prometheus scrape of node, pod and container metrics"
  record_rss "after Prometheus scrape" 15360
  docker rm -fv "$PROM" >/dev/null
}

prometheus_has_worker_samples() {
  local ip=$1
  curl -fsS --max-time 5 -G "http://$ip:9090/api/v1/query" --data-urlencode \
    'query=(up{job="krab-kubelet"} == 1) and on(instance) (node_cpu_usage_seconds_total > 0) and on(instance) (pod_memory_working_set_bytes{namespace="default",pod="client"} > 0) and on(instance) (container_memory_working_set_bytes{namespace="default",pod="client",container="c"} > 0)' \
    | jq -e '.status == "success" and (.data.result | length == 1)' >/dev/null
}
