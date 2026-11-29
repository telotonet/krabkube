# Roadmap

Порядок из задачи сохранён; ресерч его подтвердил. Критерий каждого этапа — kubectl-сценарий и измеренный RSS в bench/RESULTS.md.

## Этап 0 — основание (сейчас)
Ресерч, TEAM, ADR, микробенч хранилища (redb / rusqlite / fjall, `kill -9`, watch), baseline RSS: пустой tokio+hyper на musl, k3s на oracle-1-подобной VM.
Готово, когда: ADR 0001 принят по цифрам.

## Этап 1 — read-only фасад (MVP)
Nodes, Namespaces, Pods, Events, metrics.k8s.io поверх Docker и systemd. Discovery legacy+aggregated, OpenAPI v3-заглушка, Table, watch на кольцевом буфере, TLS и bearer, `/metrics`.
Готово, когда: `kubectl get nodes/ns/pods -A`, `describe`, `top`, `logs`, k9s работают на Mac (Docker) и на oracle-1; RSS idle ≤ 40 МБ. CI: fmt, clippy, tests, замер RSS, musl-сборка.

## Этап 2 — запись
Deployment, ReplicaSet, Pod, Service, ConfigMap, Secret, Namespace, Lease; контроллеры и reconcile; Store на redb; containerd CRI; CNI, nftables Services, hickory DNS; probes, restart; strategic merge patch, упрощённый SSA; ServiceAccount-токены.
Готово, когда: `kubectl apply` типового Deployment+Service, rollout, `exec`, `port-forward`; RSS с 20 подами ≤ 60 МБ (без containerd).

## Этап 3 — мультинода
Join-токен, mTLS, агенты-ноды, node authorizer, Lease heartbeat, scheduler (минимальный), CRD, Ingress, service/node proxy для Lens.
Готово, когда: control plane + 2 агента, pod на агенте, `top nodes`.

## Этап 4 — прод и сертификация
RBAC-энфорсмент, шифрование Secret, PV, полный SSA, Helm-чарты из каталога, HA (openraft), Sonobuoy certified-conformance, SECURITY.md.
Готово, когда: Sonobuoy проходит, ревью безопасности закрыт.

## Вне плана
Prometheus Operator (non-goal), собственный OCI-рантайм на libcontainer (spike после этапа 3), eBPF-сеть.
