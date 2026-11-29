# (г) Контейнерный рантайм, сеть, логи/exec — исследование для krabkube

Дата: 2026-11-30. Цель: Kubernetes-совместимый рантайм на Rust в бюджете 1 ГБ RAM (Oracle ARM/x86, Linux), разработка на Mac через Docker/Lima.

Пометки достоверности: [src] — подтверждено источником из поиска; [est] — моя оценка по опыту/памяти, требует замера на целевой VM. Поиск дал мало цифр по RAM, поэтому большинство бюджетов — [est]. Первым делом нужен бенчмарк (см. раздел 8).

## 0. Контекст и ориентиры

- K3s по официальному профилированию занимает ~1.2–1.45 ГБ только на server-процесс (Kine/SQLite или etcd), память containerd учитывается внутри k3s.service [src: docs.k3s.io/reference/resource-profiling]. Это и есть причина, по которой в 1 ГБ k3s не влезает вместе с нагрузкой.
- Следствие: krabkube должен быть одним статическим бинарём (или 2–3 процесса) с суммарным RSS демона порядка 30–80 МБ [est], а остальное отдать рабочим контейнерам.
- Kubelet-контракт (CRI) определён: kubelet говорит с рантаймом по gRPC (RuntimeService + ImageService) [src: kubernetes.io CRI streaming]. Раз krabkube сам является «нодой+control plane», CRI нужен только если мы хотим использовать настоящий kubelet. Если kubelet свой — CRI можно не реализовывать, а брать containerd API напрямую.

## 1. Бэкенд рантайма: containerd (CRI/API) vs Docker socket vs Podman API

| Критерий | containerd (CRI gRPC) | containerd (нативный API) | Docker socket (Engine API) | Podman API |
|---|---|---|---|---|
| Протокол | gRPC, k8s.io/cri-api | gRPC, containerd/api | REST по unix-сокету | REST (Docker-compat + libpod), socket-activated |
| RAM демона (idle) | containerd ~30–60 МБ [est] | то же | dockerd+containerd 80–150 МБ [est] | podman system service: 0 в простое при socket-activation, ~20–40 МБ в работе [est] |
| Pod-sandbox семантика | есть (RunPodSandbox, pause) | нет, собираем сами | нет (только контейнеры, pod = эмуляция) | есть нативные pods |
| Rust-клиент | tonic + сгенерированный cri-api (proto брать из k8s.io/cri-api) | crate containerd-client (проверить актуальность) | bollard (зрелый) | bollard в docker-compat режиме либо свой REST |
| Сложность | средняя | высокая (snapshotter, leases, content store вручную) | низкая | низкая–средняя |
| Mac dev | только внутри Lima/Colima VM (containerd есть в Lima nerdctl) | то же | Docker Desktop/colima — работает «из коробки» | podman machine (VM), API-сокет пробрасывается |

Выводы:
- CRI-gRPC — самый «дешёвый по сложности» путь к настоящей модели Pod (sandbox, netns, pause, logs-path, stats ContainerStats/PodSandboxStats). Мы получаем готовые образы, снапшоты, GC образов, CNI-вызов (в containerd CRI-плагин сам зовёт CNI).
- Нативный containerd API нужен только если хотим выкинуть CRI-плагин (он занимает часть памяти и тянет Go-код CNI). Экономия невелика, сложность большая. Не для этапов 1–2.
- Docker socket — лучший вариант для **этапа 1 и dev на Mac**: bollard покрывает list/inspect/logs/stats/exec/events. Минус: нет настоящих pod-ов; приходится соглашаться на соглашение labels `io.kubernetes.pod.*` (как делал dockershim) и на лишний RAM dockerd.
- Podman API — приятен для rootless и socket activation (демон не живёт в простое), но Docker-compat API неполон по сравнению с Engine; для k8s-семантики есть `podman kube play`. Рассматривать как опциональный бэкенд за трейтом.

Рекомендация: трейт `Runtime` (list/inspect/logs/stats/exec/events; на этапе 2 — create/start/stop/remove) с тремя реализациями: `docker` (bollard, этап 1, dev на Mac), `containerd-cri` (tonic, целевой прод), `libcontainer` (эксперимент, этап 3+).

## 2. Собственный слой: youki/libcontainer + OCI pull + overlayfs

Что есть:
- libcontainer — ядро youki, предназначено для встраивания в другие проекты, но crate `youki` как таковой не библиотека [src: docs.rs/youki, README youki]. youki требует Rust edition 2024 и Linux ≥ 5.3 [src, вторичная сводка]. Версии 0.6/0.7: API libcontainer нестабилен (semver-гарантий нет) [est].
- oci-client (бывший oci-distribution) — клиент OCI Distribution spec на reqwest + oci-spec, актуальная ветка 0.1x [src: docs.rs/oci-client]. Покрывает manifest/config/blob pull с аутентификацией; multi-arch resolver есть/нужно проверить.
- ocipkg — про хранение OCI-артефактов (не образов контейнеров целиком); для runtime-образов не подходит [est].

Что придётся написать самим (то, что даёт containerd «бесплатно»):
1. Распаковка слоёв (tar + whiteouts + hardlinks, xattrs, userns uid-маппинг) в content store с проверкой digest.
2. Snapshotter: overlayfs (mount lowerdir=…,upperdir,workdir). Для rootless нужен fuse-overlayfs или kernel ≥ 5.11 с userxattr. Оверлей на ext4/xfs с d_type обязателен.
3. Генерация OCI runtime spec из Pod spec (mounts, env, securityContext, capabilities, seccomp, apparmor, resources → cgroups).
4. Shim-аналог: контейнеры должны переживать рестарт демона (reaper, exit status, console/pty, io fifo). Это самая коварная часть — containerd-shim-runc-v2 существует именно ради этого.
5. Image GC, ограничения квот диска, ephemeral-storage.
6. Безопасность: seccomp-профиль по умолчанию, masked/readonly paths, user namespaces.

Оценка: свой слой = 6–12 человеко-месяцев до паритета «достаточного для prod-нагрузок» [est]; RAM экономит ~30–50 МБ относительно containerd. Выигрыш не окупает риск на этапах 1–2.

Рекомендация: на этапе 2 использовать containerd как рантайм (apt/бинарь), а libcontainer пробовать как отдельный backend в рамках исследовательской ветки (embedded-режим «один бинарь для совсем крошечных VM»). Для pull-а образов в embedded-режиме — oci-client + собственный распаковщик.

## 3. Метрики: cgroups v2 вместо cAdvisor (metrics.k8s.io)

- cAdvisor внутри kubelet — главный прожорливый компонент (десятки–сотни МБ на нодах с множеством контейнеров) [est]. Замена тривиальна на cgroup v2 — один unified hierarchy.
- Источники (всё читается из `/sys/fs/cgroup/<path>`): `memory.current`, `memory.stat` (working set = current − inactive_file), `cpu.stat` (usage_usec → rate), `pids.current`, `io.stat`; PSI: `cpu.pressure`, `memory.pressure`.
- Поддержка: crate `cgroups-rs` (есть v2), либо читать файлы напрямую — формат тривиальный, зависимость не нужна. Рекомендую напрямую (±200 строк).
- Формат ответа `metrics.k8s.io/v1beta1` (NodeMetrics/PodMetrics) — простые JSON-объекты, обслуживаются через aggregated API либо прямо нашим API-сервером. Работает с `kubectl top` и HPA.
- Путь cgroup для пода: systemd driver `kubepods.slice/kubepods-<qos>.slice/kubepods-<qos>-pod<uid>.slice/<runtime>-<id>.scope`; для Docker `system.slice/docker-<id>.scope`. Нужен резолвер (читать из inspect/CRI info).
- Интервал сбора 10–15 с, кэш в памяти, расход < 5 МБ [est].
- Mac dev: cgroup есть только внутри Linux-VM (Lima/colima). На Mac юнит-тестировать парсеры на фикстурах; интеграционные — в Lima. Нужен Linux с cgroup v2 (в Lima Ubuntu 22.04+/Debian 12 по умолчанию v2).
- Риск: учёт `memory.current` включает page cache; для OOM/eviction нужен working set. Для эвикции kubelet-логики нужны ещё `memory.available` на ноде (из `/proc/meminfo`/root cgroup).

## 4. Сеть

### 4.1 Pod-сеть: CNI vs собственный nftables
- CNI-плагины `bridge` + `host-local` + `portmap` + `loopback` — небольшие Go-бинарники, вызываются exec-ом на каждый pod (RAM нулевой в простое, ~10–20 МБ на время вызова) [est]. Это стандартный контракт и его выполняет containerd CRI.
- Альтернатива: свой CNI-подобный код на Rust (netlink: `rtnetlink`, `nftables` через `nftnl`/`rustables` или shell `nft -f`). `netavark` (Podman, Rust) — готовый пример Rust-сетевого стека с nftables/iptables-backend; можно брать как референс либо даже как CNI-замену (проверить лицензию/API).
- Рекомендация: этап 1 — не трогаем сеть; этап 2 — CNI bridge + host-local из containernetworking/plugins (установить бинарями); этап 3 — собственный Rust-CNI (single-node bridge, nft masquerade, IPAM в sqlite/файле) с экономией в зависимостях.
- Single-node упрощение: никаких overlay/VXLAN, достаточно одного bridge `krab0`. Многонодовость — вне scope.

### 4.2 Service ClusterIP/NodePort без kube-proxy
- Вариант A: nftables-режим kube-proxy стал штатным (GA в k8s 1.33) [est — проверить в release notes], но сам kube-proxy — Go-бинарь ~30–60 МБ [est]. Не используем.
- Вариант B (рекомендую): свой контроллер в krabkube, собирающий таблицу `inet krab` с `map` (vmap) по `ip daddr . ip protocol . th dport → dnat to backend` и случайным выбором (`numgen random mod N vmap`). Один атомарный `nft -f` на изменение (транзакция). NodePort — те же правила на `fib daddr type local`. Hairpin и masquerade (`ct status dnat` → masquerade). Контроллер подписан на Endpoints/EndpointSlice через свой store, RAM ~несколько МБ.
- Вариант C: eBPF (cilium-подобный). Для 1 ГБ и Oracle-ARM слишком тяжело (aya можно, но нужны BTF/ядро, сложность выше, дебаг на Mac невозможен). Отложить.
- Реализация записи правил: либо крейт `nftables` (JSON-API `nft -j`, требует бинарь nft), либо netlink напрямую через `rustables`. Практичнее: генерировать текст и подавать в `nft -f -` (бинарь nft ~1 МБ).
- Риск: конфликты с правилами Docker/ufw/firewalld; решение — отдельная таблица и приоритеты хуков; при backend=docker на Mac вообще не используем.

### 4.3 DNS
- CoreDNS — Go, ~25–50 МБ RSS в простое [est]. Заметно для бюджета 1 ГБ.
- Встроенный на hickory-dns (бывший trust-dns): библиотека hickory-server/hickory-resolver, ответы `*.svc.cluster.local`, `*.pod`, SRV, PTR из in-memory store, forward остальных на upstream. Ожидаемо ~5–10 МБ [est]. Объём работы: ~1–2 недели на A/AAAA/SRV/PTR + search/ndots поведение + кэш. Риск: полнота совместимости (headless services, ExternalName, publishNotReadyAddresses).
- Рекомендация: этап 2 — встроенный DNS на hickory, слушает на IP bridge (Pod получает nameserver = gateway/ClusterIP kube-dns как виртуальный сервис). CoreDNS оставить как запасной режим через манифест.

### 4.4 Ingress
- Не реализовывать Ingress-контроллер «с нуля» на этапе 2. Варианты: встроенный L7-прокси на `hyper`/`pingora` (heavy), либо `Traefik`/`Caddy` как обычный pod. Pingora-образный прокси на 1 ГБ — ~15–30 МБ [est].
- Рекомендация: этап 2 — Gateway/Ingress не поддерживаем, NodePort + hostPort; этап 3 — минимальный host-based/ path-based HTTP-прокси на hyper, TLS через rustls + ACME (instant-acme).
- Mac dev: любая сеть в этом разделе тестируется только в Linux-VM (netns/nft недоступны на macOS). На Mac можно тестировать генерацию правил (golden-файлы) и DNS-сервер (UDP на localhost).

## 5. Логи, exec, port-forward (CRI streaming)

Как это работает [src: kubernetes.io/blog/2024/05/01/cri-streaming-explained]:
- kubelet вызывает RPC `Exec/Attach/PortForward`; рантайм возвращает URL своего streaming-сервера; kubelet проксирует клиента (SPDY/WebSocket) на этот URL. Logs — другое: рантайм пишет файл в `/var/log/pods/<ns>_<name>_<uid>/<container>/N.log` в формате CRI (`<ts> stdout|stderr F|P <msg>`), kubelet читает файл и стримит.
- Если свой API-сервер без kubelet — реализуем сами: эндпоинты `pods/{name}/log`, `/exec`, `/portforward`, `/attach` на нашем HTTP-сервере.

Что реализовать на Rust:
- logs: tail файла (notify/inotify + seek), поддержка `follow`, `tailLines`, `sinceTime`, `timestamps`, `previous`. Ротация — по размеру (в containerd через `ReopenContainerLog`). Сложность низкая.
- exec: протокол `v5.channel.k8s.io` (WebSocket; каналы stdin/stdout/stderr/error/resize). SPDY — устаревает, но kubectl-старые версии ещё используют его; WebSocket достаточно для kubectl ≥ 1.30 (в нашем случае клиент один — kubectl/сам CLI) [est]. Бэкенд: Docker exec API (bollard) / containerd Exec / `nsenter`.
- port-forward: WebSocket `portforward.k8s.io`/SPDY; на сервере — TCP-соединение в netns пода (через `setns` либо через IP пода на bridge, что проще). Для bridge-сети достаточно connect на pod IP:port.
- Крейты: `tokio-tungstenite`/`axum` ws, `kube` (client-side reference), `k8s-cri` / сгенерированные из proto через `tonic-build`.
- Mac dev: logs/exec/port-forward через Docker Desktop/colima работают нормально (bollard), можно дев-цикл целиком на Mac для этапа 1.

## 6. Сводная таблица по компонентам

| Компонент | RAM [est] | Сложность | Главный риск | Mac dev |
|---|---|---|---|---|
| containerd+CRI | 30–60 МБ | средняя | версия CRI, CNI-вызов | через Lima/colima |
| Docker (bollard) | 80–150 МБ dockerd | низкая | нет Pod-семантики | да, нативно |
| Podman API | 0–40 МБ | низкая | неполный API | через podman machine |
| libcontainer+oci-client | 10–30 МБ сверх | очень высокая | shim, snapshotter, безопасность | нет (Linux only) |
| cgroup v2 metrics | <5 МБ | низкая | пути cgroup, working set | только Linux |
| CNI bridge/host-local | ~0 | низкая | совместимость с Docker-iptables | только Linux |
| nft Services | 2–5 МБ | средняя | конфликт правил, hairpin | только Linux |
| hickory DNS | 5–10 МБ | средняя | полнота семантики | да (UDP localhost) |
| Ingress (свой) | 15–30 МБ | высокая | TLS/ACME, L7 фичи | да |
| logs/exec/pf | 2–5 МБ | средняя | протоколы SPDY/WS | да через Docker |

## 7. Рекомендации по этапам

Этап 1 — read-only фасад (Docker/containerd/systemd):
1. Трейт `Runtime` + реализация `docker` (bollard) и `containerd-cri` (tonic, только List/Status/Stats/ListPodSandbox). Читаем состояние, ничего не пишем.
2. Модель «Pod» собираем из Docker-labels / CRI-sandbox; systemd-юниты показываем как псевдо-Pod (unit → Pod, cgroup → контейнер).
3. Метрики из cgroup v2 → `metrics.k8s.io` (kubectl top работает сразу — самая заметная польза).
4. Логи read-only (`kubectl logs`), опционально `exec` (это уже «запись» по рискам — включать флагом).
5. Сеть/DNS/Services не трогаем. Зависимости: bollard, tonic/prost, axum, tokio.
6. Dev: целиком на Mac через colima/Docker; cgroup-часть — фикстуры + интеграция в Lima.

Этап 2 — запись:
1. Переход на containerd-cri как основной рантайм (RunPodSandbox/CreateContainer/Start/Stop, PullImage). Docker оставить как dev-бэкенд.
2. CNI bridge+host-local из стандартных плагинов, затем встроенные nft Services (таблица `inet krab`, транзакции).
3. Встроенный DNS на hickory; probes (exec/http/tcp) — своими; CrashLoop/restart policy — своим контроллером.
4. exec/attach/port-forward по WebSocket (v5), logs с follow.
5. Ingress отложить; NodePort/hostPort достаточно.
6. libcontainer — только исследовательская ветка/spike (раздел 2).

## 8. Что проверить замером до решения (открытые вопросы)

1. Реальный RSS containerd (idle и с 10–20 контейнерами) на Oracle ARM 1 ГБ; сравнить с dockerd. Все цифры RAM выше — оценки.
2. Состояние crate `containerd-client`, `libcontainer` (версия, активность, semver) — в поиске подтвердить не удалось.
3. Статус nftables-режима kube-proxy (GA/beta) — проверить release notes; нужен ли нам вообще совместимый с ним порядок цепочек.
4. Минимальная версия ядра/модулей на Oracle-образах (overlayfs, nf_tables, cgroup v2 по умолчанию; Oracle Linux с UEK — проверить).
5. Поддержка kubectl порта exec по WebSocket (v5) в версиях, которые будут у пользователей.
6. Совместимость нашего nft-таблиц с Docker (который пишет в iptables-nft) при совместной работе на одной машине.

## Источники

- K3s resource profiling: https://docs.k3s.io/reference/resource-profiling
- Kubernetes CRI streaming explained: https://kubernetes.io/blog/2024/05/01/cri-streaming-explained/
- youki / libcontainer: https://docs.rs/youki , https://github.com/youki-dev/youki
- oci-client (ex oci-distribution): https://docs.rs/oci-client
- Sidero: which Kubernetes is the smallest: https://www.siderolabs.com/blog/which-kubernetes-is-the-smallest
