#!/bin/bash

check_prometheus_scrape() {
  local config="$TMP/prometheus" node_ip prom_ip cad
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

  [[ $(curl -sS --max-time 10 --cacert "$config/ca.crt" -o /dev/null -w '%{http_code}' "https://$node_ip:10250/metrics/cadvisor") == 401 ]]
  cad=$(curl -sS --max-time 10 --cacert "$config/ca.crt" -H "@$config/header" -w '\n%{http_code}' "https://$node_ip:10250/metrics/cadvisor")
  [[ "${cad##*$'\n'}" == 200 ]] || { echo "cadvisor scrape was not 200 for the metrics-only token"; exit 1; }
  check_cadvisor_series "${cad%$'\n'*}" "direct HTTPS scrape"
  echo "Passed the cAdvisor metrics scrape: node and per-container series on the live node"

  cad=$(kc --request-timeout=10s get --raw /api/v1/nodes/node-a/proxy/metrics/cadvisor)
  check_cadvisor_series "$cad" "Kubernetes API proxy"
  echo "Passed cAdvisor metrics through the Kubernetes API proxy"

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
- job_name: krab-cadvisor
  metrics_path: /metrics/cadvisor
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
  wait_until prometheus_has_cadvisor_samples "$prom_ip"
  echo "Passed Prometheus queries for cAdvisor CPU, memory and filesystem metrics"
  record_rss "after Prometheus scrape" 15360
  docker rm -fv "$PROM" >/dev/null
}

check_cadvisor_series() {
  local cad=$1 source=$2
  grep -Eq '^machine_cpu_cores [1-9][0-9]*$' <<<"$cad" || { echo "$source: missing cAdvisor machine_cpu_cores" >&2; return 1; }
  grep -Eq '^machine_memory_bytes [1-9]' <<<"$cad" || { echo "$source: missing cAdvisor machine_memory_bytes" >&2; return 1; }
  grep -Eq '^container_cpu_usage_seconds_total\{cpu="total",id="/"\} [0-9]+(\.[0-9]+)?$' <<<"$cad" || { echo "$source: missing cAdvisor node CPU series" >&2; return 1; }
  grep -Eq '^container_memory_working_set_bytes\{id="/"\} [1-9][0-9]*$' <<<"$cad" || { echo "$source: missing cAdvisor node working set series" >&2; return 1; }
  grep -Eq '^container_cpu_usage_seconds_total\{container="c",id="[^"]+",namespace="default",pod="client"\} [0-9.]+$' <<<"$cad" || { echo "$source: missing cAdvisor container CPU series" >&2; return 1; }
  grep -Eq '^container_memory_working_set_bytes\{container="c",id="[^"]+",namespace="default",pod="client"\} [1-9]' <<<"$cad" || { echo "$source: missing cAdvisor container working set series" >&2; return 1; }
  grep -Eq '^container_memory_usage_bytes\{container="c",id="[^"]+",namespace="default",pod="client"\} [1-9]' <<<"$cad" || { echo "$source: missing cAdvisor container memory usage series" >&2; return 1; }
  grep -Eq '^container_start_time_seconds\{container="c",id="[^"]+",namespace="default",pod="client"\} [1-9][0-9]*$' <<<"$cad" || { echo "$source: missing cAdvisor container start time series" >&2; return 1; }
  grep -Eq '^container_fs_usage_bytes\{id="/"\} [1-9]' <<<"$cad" || { echo "$source: missing cAdvisor node filesystem usage" >&2; return 1; }
  grep -Eq '^container_fs_limit_bytes\{id="/"\} [1-9]' <<<"$cad" || { echo "$source: missing cAdvisor node filesystem limit" >&2; return 1; }
  grep -Eq '^container_fs_inodes_total\{id="/"\} [1-9]' <<<"$cad" || { echo "$source: missing cAdvisor node filesystem inodes" >&2; return 1; }
}

prometheus_has_worker_samples() {
  local ip=$1
  curl -fsS --max-time 5 -G "http://$ip:9090/api/v1/query" --data-urlencode \
    'query=(up{job="krab-kubelet"} == 1) and on(instance) (node_cpu_usage_seconds_total > 0) and on(instance) (pod_memory_working_set_bytes{namespace="default",pod="client"} > 0) and on(instance) (container_memory_working_set_bytes{namespace="default",pod="client",container="c"} > 0)' \
    | jq -e '.status == "success" and (.data.result | length == 1)' >/dev/null
}

prometheus_has_cadvisor_samples() {
  local ip=$1
  curl -fsS --max-time 5 -G "http://$ip:9090/api/v1/query" --data-urlencode 'query=
    (up{job="krab-cadvisor"} == 1)
    and on(instance) (rate(container_cpu_usage_seconds_total{job="krab-cadvisor",id="/",cpu="total"}[1m]) > 0)
    and on(instance) (container_memory_working_set_bytes{job="krab-cadvisor",id="/"} > 0)
    and on(instance) (rate(container_cpu_usage_seconds_total{job="krab-cadvisor",namespace="default",pod="client",container="c"}[1m]) >= 0)
    and on(instance) (container_memory_working_set_bytes{job="krab-cadvisor",namespace="default",pod="client",container="c"} > 0)
    and on(instance) (container_fs_usage_bytes{job="krab-cadvisor",id="/"} >= 0)
    and on(instance) (container_fs_limit_bytes{job="krab-cadvisor",id="/"} > 0)' \
    | jq -e '.status == "success" and (.data.result | length == 1)' >/dev/null
}
