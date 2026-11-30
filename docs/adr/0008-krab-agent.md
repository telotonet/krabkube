# ADR 0008: krab как лёгкий kubelet для настоящего кластера

Статус: предложено владельцем 2026-11-30, заменяет стратегию ADR 0007 (собственный multi-node control plane откладывается).

## Контекст
Свой control plane с multi-node потребует собственных RBAC, планировщика, node authorizer и шифрования, и всё это уже есть в настоящем Kubernetes. Нишу «маленькие машины на 1 ГБ» закрывает не кластер, а нода: kubelet + containerd + kube-proxy + CNI занимают сотни МБ.

## Решение
Режим `krab agent` (крейт `krab-agent` в workspace, тот же репозиторий): процесс на слабой машине притворяется worker-нодой для обычного control plane (k3s, kubeadm, любой conformant 1.30-1.34).
1. Клиент API: mTLS (kubeadm TLS bootstrap или готовый kubeconfig), watch с переподключением по resourceVersion, регистрация Node (ресурсы, labels, taints, версия), Lease, запись статусов Pod и событий.
2. Watch подов со своим `spec.nodeName`, запуск через существующие бэкенды `docker` и `native`, пробы, restartPolicy, рестарты, OOM.
3. Kubelet API (порт 10250, TLS): `logs`, `exec`, `attach`, `port-forward`, `stats/summary` и resource metrics для `kubectl top`; готовый SPDY и cgroup-код переиспользуется. Авторизация запросов apiserver через TokenReview/SubjectAccessReview.
4. Тома: ConfigMap, Secret, projected ServiceAccount token (TokenRequest), emptyDir, local-path PV.
5. Сеть: podCIDR из Node.spec, WireGuard между нодами (ядерный, не userspace), ClusterIP через свою nft-таблицу по EndpointSlices (замена kube-proxy), маленький DNS-ответчик либо использование CoreDNS кластера.
6. Усыновление работающих контейнеров при рестарте агента (по меткам), без пересоздания.
7. Совместимость: матрица версий apiserver 1.30-1.34 в CI (kind/k3s), node conformance, версии подтверждать по документации через context7.

## Не делаем
Свой control plane, собственный RBAC и etcd-замену в этом режиме. Режим `krab serve` остаётся как есть.

## Бюджет памяти
Агент idle до 10 МиБ, до 15 МиБ с 20 подами, без учёта youki/контейнеров. Любая регрессия блокирует этап. Базовая линия: worker-часть k3s (k3s agent: kubelet + kube-proxy + flannel + containerd) в docs/research/h-worker-baseline.md; сравнивать только равные по составу цифры и указывать, что входит.

## Порядок
1. Базовая линия worker-части на Linux-стенде (k3s server + k3s agent в контейнерах), RSS и memory.current.
2. Регистрация Node, Lease, запуск пода, статусы (против k3s).
3. Kubelet API: logs, exec, port-forward, top.
4. ConfigMap/Secret/ServiceAccount, пробы, local-path, усыновление.
5. WireGuard, podCIDR, ClusterIP.
6. Матрица версий и node conformance.

## Риски
Дрейф API между версиями, сеть между нодами, доверие к чужому control plane (агент обязан работать с минимальными правами Node authorizer), поддержка процесса при больших изменениях kubelet-контракта.
