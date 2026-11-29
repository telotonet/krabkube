#!/usr/bin/env bash
set -u
SERVER=${1:?usage: run.sh <server-url|kubeconfig-path> [label]}
LABEL=${2:-target}
NS=compat-$RANDOM
if [ -f "$SERVER" ]; then K="kubectl --kubeconfig=$SERVER"; else K="kubectl --server=$SERVER"; fi
PASS=0; FAIL=0; RESULTS=()
t() {
  local name=$1; shift
  if out=$(eval "$@" 2>&1); then PASS=$((PASS+1)); RESULTS+=("PASS $name")
  else FAIL=$((FAIL+1)); RESULTS+=("FAIL $name :: $(echo "$out" | tr '\n' ' ' | cut -c1-160)"); fi
}
wait_for() { local n=$1; shift; for _ in $(seq 1 "$n"); do eval "$@" >/dev/null 2>&1 && return 0; sleep 2; done; return 1; }
IMG=${COMPAT_IMAGE:-nginx:1.27-alpine}
IMG2=${COMPAT_IMAGE2:-nginx:1.26-alpine}
M=$(mktemp -d)
cat > $M/all.yaml <<YAML
apiVersion: v1
kind: ConfigMap
metadata: {name: cfg, namespace: $NS, labels: {app: web}}
data: {greeting: hello, index.html: "krab-compat-ok"}
---
apiVersion: v1
kind: Secret
metadata: {name: sec, namespace: $NS}
type: Opaque
stringData: {password: s3cr3t}
---
apiVersion: apps/v1
kind: Deployment
metadata: {name: web, namespace: $NS, labels: {app: web}}
spec:
  replicas: 2
  selector: {matchLabels: {app: web}}
  template:
    metadata: {labels: {app: web}}
    spec:
      containers:
      - name: nginx
        image: $IMG
        ports: [{containerPort: 80, name: http}]
        env:
        - {name: GREETING, valueFrom: {configMapKeyRef: {name: cfg, key: greeting}}}
        - {name: PASSWORD, valueFrom: {secretKeyRef: {name: sec, key: password}}}
        - {name: POD_NAME, valueFrom: {fieldRef: {fieldPath: metadata.name}}}
        readinessProbe: {httpGet: {path: /, port: 80}, periodSeconds: 2}
        volumeMounts: [{name: html, mountPath: /usr/share/nginx/html}]
      volumes: [{name: html, configMap: {name: cfg, items: [{key: index.html, path: index.html}]}}]
---
apiVersion: v1
kind: Service
metadata: {name: web, namespace: $NS}
spec:
  selector: {app: web}
  ports: [{port: 80, targetPort: http}]
YAML

t discovery-version "$K version | grep -q 'Server Version'"
t api-resources "$K api-resources | grep -q deployments"
t create-namespace "$K create ns $NS"
t get-namespace "$K get ns $NS -o jsonpath='{.status.phase}' | grep -q Active"
t apply-manifests "$K apply -f $M/all.yaml"
t apply-idempotent "$K apply -f $M/all.yaml | grep -q unchanged"
t configmap-data "[ \"\$($K -n $NS get cm cfg -o jsonpath='{.data.greeting}')\" = hello ]"
t secret-base64 "[ \"\$($K -n $NS get secret sec -o jsonpath='{.data.password}' | base64 -d)\" = s3cr3t ]"
t service-clusterip "$K -n $NS get svc web -o jsonpath='{.spec.clusterIP}' | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+\.[0-9]+$'"
t deployment-defaults "[ \"\$($K -n $NS get deploy web -o jsonpath='{.spec.strategy.type}')\" = RollingUpdate ]"
t rollout-ready "$K -n $NS rollout status deploy/web --timeout=180s"
t replicaset-created "[ \$($K -n $NS get rs -o name | wc -l) -ge 1 ]"
t two-pods-running "wait_for 30 '[ \$($K -n $NS get pods --field-selector=status.phase=Running -o name | wc -l) -eq 2 ]'"
t pod-owner-ref "$K -n $NS get pods -o jsonpath='{.items[0].metadata.ownerReferences[0].kind}' | grep -q ReplicaSet"
t pod-ip "$K -n $NS get pods -o jsonpath='{.items[0].status.podIP}' | grep -Eq '^[0-9]+\.'"
t endpoints-ready "wait_for 20 '[ \$($K -n $NS get endpoints web -o jsonpath=\"{.subsets[0].addresses[*].ip}\" | wc -w) -eq 2 ]'"
t pod-env-resolved "$K -n $NS exec deploy/web -- sh -c 'echo \$GREETING-\$PASSWORD' | grep -q hello-s3cr3t"
t volume-configmap "$K -n $NS exec deploy/web -- cat /usr/share/nginx/html/index.html | grep -q krab-compat-ok"
t logs "$K -n $NS logs deploy/web --tail=5 >/dev/null"
t exec-command "$K -n $NS exec deploy/web -- nginx -v"
t describe-deployment "$K -n $NS describe deploy web | grep -q 'NewReplicaSet'"
t describe-pod-events "$K -n $NS describe pod -l app=web | grep -q Events"
t events-exist "[ \$($K -n $NS get events -o name | wc -l) -ge 1 ]"
t top-pods "wait_for 30 '$K -n $NS top pods | grep -q web'"
t scale-up "$K -n $NS scale deploy/web --replicas=3 && wait_for 60 '[ \$($K -n $NS get deploy web -o jsonpath={.status.readyReplicas}) = 3 ]'"
t scale-down "$K -n $NS scale deploy/web --replicas=1 && wait_for 60 '[ \$($K -n $NS get pods -o name | wc -l) -eq 1 ]'"
t patch-merge "$K -n $NS patch deploy web --type=merge -p '{\"metadata\":{\"labels\":{\"tier\":\"fe\"}}}' && $K -n $NS get deploy web -o jsonpath='{.metadata.labels.tier}' | grep -q fe"
t patch-json "$K -n $NS patch deploy web --type=json -p '[{\"op\":\"replace\",\"path\":\"/spec/replicas\",\"value\":2}]'"
t patch-strategic "$K -n $NS patch deploy web -p '{\"spec\":{\"template\":{\"spec\":{\"containers\":[{\"name\":\"nginx\",\"env\":[{\"name\":\"EXTRA\",\"value\":\"1\"}]}]}}}}'"
t rolling-update "$K -n $NS set image deploy/web nginx=$IMG2 && $K -n $NS rollout status deploy/web --timeout=240s"
t rollout-history "[ \$($K -n $NS rollout history deploy/web | grep -c '^[0-9]') -ge 2 ]"
t rollout-undo "$K -n $NS rollout undo deploy/web && $K -n $NS rollout status deploy/web --timeout=240s"
t rollout-restart "$K -n $NS rollout restart deploy/web && $K -n $NS rollout status deploy/web --timeout=240s"
t server-side-apply "$K apply --server-side --force-conflicts -f $M/all.yaml"
t dry-run-server "$K -n $NS apply --dry-run=server -f $M/all.yaml"
t update-conflict "$K -n $NS get cm cfg -o json | sed 's/\"resourceVersion\": \"[0-9]*\"/\"resourceVersion\": \"1\"/' | $K replace -f - 2>&1 | grep -qi conflict"
t label-selector "[ \$($K -n $NS get pods -l app=web -o name | wc -l) -ge 1 ]"
t field-selector "$K -n $NS get pods --field-selector=status.phase=Running -o name | grep -q pod/"
t watch-stream "timeout 6 $K -n $NS get pods -w >/dev/null; [ \$? -eq 124 ]"
t jsonpath-custom-columns "$K -n $NS get pods -o custom-columns=N:.metadata.name,I:.spec.containers[0].image | grep -q nginx"
t get-all "$K -n $NS get all | grep -q deployment.apps/web"
t service-dns "$K -n $NS run dnscheck --image=busybox:1.37 --restart=Never --command -- sh -c 'nslookup web.$NS.svc.cluster.local' && wait_for 30 '$K -n $NS logs dnscheck | grep -q Address'"
t delete-pod-recreated "P=\$($K -n $NS get pods -l app=web -o name | head -1); $K -n $NS delete \$P --wait=false && wait_for 60 '[ \$($K -n $NS get pods -l app=web --field-selector=status.phase=Running -o name | wc -l) -ge 2 ]'"
t delete-deployment-cascade "$K -n $NS delete deploy web && wait_for 60 '[ \$($K -n $NS get pods -l app=web -o name | wc -l) -eq 0 ]' && [ \$($K -n $NS get rs -o name | wc -l) -eq 0 ]"
t delete-namespace "$K delete ns $NS --wait=true --timeout=120s && ! $K get ns $NS"

rm -rf $M
echo "== compat $LABEL: PASS=$PASS FAIL=$FAIL TOTAL=$((PASS+FAIL))"
printf '%s\n' "${RESULTS[@]}"
