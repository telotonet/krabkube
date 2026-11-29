#!/usr/bin/env bash
BIN=${KRAB_BIN:-$HOME/krabkube-dev/target-musl/release/krab}
D=/tmp/krab-demo
rm -rf $D && mkdir -p $D && cd $D
export KUBECONFIG=$D/kubeconfig
cleanup() {
  [ -f $D/pid ] && kill $(cat $D/pid) 2>/dev/null
  [ -f $D/pfpid ] && kill $(cat $D/pfpid) 2>/dev/null
  sleep 1
  docker ps -aq --filter label=krab.io/managed=true | xargs -r docker rm -f >/dev/null 2>&1
  docker network rm krab >/dev/null 2>&1
  rm -rf $D
}
trap cleanup EXIT
type_cmd() {
  printf '\033[1;32m$\033[0m '
  local s="$1" i
  for ((i=0; i<${#s}; i++)); do printf '%s' "${s:$i:1}"; sleep 0.025; done
  printf '\n'
}
run() { type_cmd "$1"; eval "$1"; echo; sleep ${2:-1.2}; }
clear
type_cmd "krab serve --listen 127.0.0.1:16440 &"
"$BIN" serve --listen 127.0.0.1:16440 --data-dir $D >$D/log 2>&1 &
echo $! > $D/pid
sleep 3
"$BIN" kubeconfig --server https://127.0.0.1:16440 --data-dir $D --out $D/kubeconfig >/dev/null 2>&1
echo
cat > $D/app.yaml <<YAML
apiVersion: v1
kind: Namespace
metadata: {name: demo}
---
apiVersion: apps/v1
kind: Deployment
metadata: {name: web, namespace: demo}
spec:
  replicas: 3
  selector: {matchLabels: {app: web}}
  template:
    metadata: {labels: {app: web}}
    spec:
      containers:
      - {name: nginx, image: "nginx:1.27-alpine", ports: [{containerPort: 80}]}
---
apiVersion: v1
kind: Service
metadata: {name: web, namespace: demo}
spec:
  selector: {app: web}
  ports: [{port: 80}]
YAML
run "kubectl version | grep Server"
run "kubectl get nodes"
run "kubectl apply -f app.yaml" 0.5
run "kubectl -n demo rollout status deploy/web" 
run "kubectl -n demo get pods,svc -o wide" 2
run "kubectl -n demo exec deploy/web -- nginx -v" 
(kubectl -n demo port-forward svc/web 18090:80 >/dev/null 2>&1 & echo $! > $D/pfpid)
sleep 2
run "curl -s localhost:18090 | head -4" 
run "kubectl -n demo scale deploy/web --replicas=5 && kubectl -n demo rollout status deploy/web" 
run "kubectl -n demo set image deploy/web nginx=nginx:1.26-alpine && kubectl -n demo rollout status deploy/web" 
run "kubectl -n demo top pods" 2
run "grep -E 'VmRSS|VmHWM' /proc/\$(pgrep -f 'krab serve')/status" 3
