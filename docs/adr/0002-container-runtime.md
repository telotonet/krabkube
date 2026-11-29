# ADR 0002: контейнерный рантайм

Статус: предложено.

## Контекст
Свой слой на youki/libcontainer — 6–12 человеко-месяцев (shim, snapshotter, безопасность). Docker на Mac нужен для разработки (docs/research/d-runtime-network.md).

## Решение
Трейт `Runtime`. Этап 1: Docker через bollard (read-only фасад, плюс systemd-юниты как псевдо-поды). Этап 2: containerd через CRI (tonic) на запись. Podman опционально. Свой слой на libcontainer — отдельный spike после этапа 3.

Метрики metrics.k8s.io строим чтением cgroup v2 напрямую, без cAdvisor.

## Сеть
Этап 2: CNI bridge + host-local. Services и NodePort — свой контроллер nftables (таблица `inet krab`, транзакции). DNS — hickory-dns. Ingress с этапа 3 или 4. eBPF не используем.

## Последствия
RSS самого containerd/dockerd входит в бюджет и замеряется отдельно на oracle-1.
