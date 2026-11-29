# krabkube: ландшафт лёгких k8s-рантаймов (тема a)

Дата ресерча: 2026-11-30. Источники: веб-поиск и чтение страниц; PDF статей прочитаны локально.
Цель документа: понять, сколько памяти реально едят аналоги, где они экономят и что взять в krabkube.

## 1. Сводная таблица памяти

Все цифры в МБ. "Что измеряли" важно: числа несравнимы между собой без этой колонки.

| Система | RAM, МБ | Что измеряли | Источник |
|---|---|---|---|
| k3s server + workload (SQLite) | 1596 | p95 `kubectl top node`, Intel 8375C, k3s v1.26.5, включены все пакеты + Prometheus/Grafana | [k3s resource profiling](https://docs.k3s.io/reference/resource-profiling) |
| k3s server + workload (etcd) | 1606 | то же | там же |
| k3s server + 1 agent (SQLite) | 1428 | то же | там же |
| k3s server на Pi4B | 1588 | то же, aarch64 | там же |
| k3s agent (kubelet + containerd) | 275 (Pi4B 268) | то же, без control plane | там же |
| k3s, `systemctl status` | 757 | Azure VM, 2023, без нагрузки | [ICPE 2023](https://research.spec.org/icpe_proceedings/2023/proceedings/p17.pdf), табл. 4 |
| k0s, `systemctl status` | 846 | то же | ICPE 2023 |
| MicroK8s, `systemctl status` | 1103 (с системными сервисами 1520) | то же | ICPE 2023 |
| MicroShift, `systemctl status` | 1000 | то же | ICPE 2023 |
| k0s controller, 1 worker, 0 доп. подов | 510 | k0s v1.22.4, etcd, t3.xlarge, ОС отдельно ~180 | [k0s system requirements](https://docs.k0sproject.io/head/system-requirements/) |
| k0s controller, 20 workers | 660 | то же | там же |
| k0s controller, 100 workers | 1000 | то же | там же |
| MicroK8s "deployed footprint" | 540 (было 800 до 1.21) | заявление Canonical, методика не раскрыта | [Canonical blog](https://canonical.com/blog/microk8s-memory-optimisation) |
| Nomad server agent | RES 85 -> 103, через сутки до ~220, после рестарта ~100 | 1 сервер, 2 vCPU/2 GB, периодическая batch-джоба | [HashiCorp forum](https://discuss.hashicorp.com/t/tips-for-running-nomad-in-resource-constrained-environments/28973) |
| Talos vs kubeadm | -7% памяти | 1 час idle, VM 2 vCPU/4 GB, k8s 1.32/1.33, абсолюты только на графиках | [Sidero blog, июль 2025](https://www.siderolabs.com/blog/which-kubernetes-is-the-smallest) |
| K3s vs kubeadm (там же) | +15% | embedded etcd | там же |
| RKE2 vs kubeadm | +150% | | там же |
| Canonical Kubernetes vs kubeadm | +201% | | там же |

## 2. Заявленные минимумы (не измерения)

| Система | Минимум | Источник |
|---|---|---|
| k3s server | 2 CPU, 2 GB | [k3s requirements](https://docs.k3s.io/installation/requirements) |
| k3s agent | 1 CPU, 512 MB | там же |
| k0s controller / worker | 1 GB / 0.5 GB, по 1 vCPU (оговорка: приблизительно) | [k0s docs](https://docs.k0sproject.io/head/system-requirements/) |
| Talos control plane / worker | 2 GiB / 1 GiB | [Talos system requirements](https://docs.siderolabs.com/talos/latest/getting-started/system-requirements) |
| MicroShift (4.19 и апстрим) | 2 CPU, 2 GB (с ОС) | [Red Hat docs 4.19](https://docs.redhat.com/en/documentation/red_hat_build_of_microshift/4.19/html/getting_ready_to_install_microshift/microshift-install-get-ready) |
| MicroK8s | 540 МБ "advertised"; 4 GB для рабочих нагрузок (вторичный источник) | [Canonical compare](https://canonical.com/microk8s/compare) |

Вывод: ни одна полноценная k8s-дистрибуция не работает на 1 GB с запасом под нагрузку.
Реальный потолок "лёгких" в одноузловом режиме: от 0.5 до 1.5 ГБ на control plane + node.

## 3. CPU в простое

- ICPE 2023: CPU контроллера в idle 12.5% (k0s), 17.5% (MicroK8s), 19.5% (MicroShift), 20.4% (k3s) на Azure Xeon E5-2673 (по оценке авторов, на ~50% медленнее Ryzen 7 3700X). Воркеры 3.8-6.5%.
  Авторы отмечают, что CPU "постоянно занят" во всех дистрибуциях: это reconcile-циклы, watch-и, lease renew.
- k3s profiling: server 6% ядра (x86), 30% ядра (Pi4B); agent 3% / 10%. Это p95 под нагрузкой, а не idle.
- ESOCC 2025 (Yakubov, Hästbacka) сравнивает k0s/k3s/k8s/KubeEdge/OpenYurt в процентах; в idle разница между k0s и k3s мала, у k0s постоянный сетевой трафик из-за Konnectivity. Абсолютных МБ в статье нет.
  [DOI](https://link.springer.com/chapter/10.1007/978-3-031-84617-5_7)

## 4. Что делает каждый проект (и что можно украсть)

**k3s.** Единый бинарь ~65 МБ (по ICPE), всё control plane в одном процессе, kine вместо etcd для одного сервера,
встроенный балансировщик в агенте вместо отдельного прокси, на агентах только kubelet + runtime + CNI.
Вырезаны in-tree облачные провайдеры и legacy-драйверы. Честная оговорка: 1.6 ГБ в их профиле включает Prometheus/Grafana-стек
и все пакетные аддоны, это не "голый k3s".
Красть: single-process, SQLite, агент без control plane, отключаемые аддоны.

**k0s.** Один бинарь ~160 МБ, controller изолирован от workloads по умолчанию, SQLite для single-node, etcd для multi,
kine опционально. Единственный проект с публичной таблицей памяти controller от числа воркеров/подов
(см. выше): рост ~5-8 МБ на воркера и ~0.13-0.17 МБ на под в больших кластерах (грубая арифметика по их таблице, не отдельное измерение).
Красть: методику таблицы "память от числа воркеров/подов" как формат собственных бенчмарков.

**MicroK8s.** dqlite (raft поверх SQLite), с 1.21 апстримные бинари собраны в один (kubelite): минус 260 МБ (800 -> 540, заявлено).
Красть: сам факт, что слияние процессов даёт сотни МБ. Урок "от противного": 17% CPU в idle и отчёты о росте памяти dqlite.

**MicroShift.** Урезанный OpenShift: ~1 ГБ по ICPE, минимум 2 ГБ по Red Hat. Не про 1 GB. Красть нечего, кроме идеи
отказа от лишних контроллеров (оставлены только необходимые для edge).

**Nomad.** Не k8s, но Go-агент: server RES ~85-100 МБ в простом тесте. Это реалистичный ориентир для "один Go-процесс с raft и состоянием".
Рост памяти со временем из-за истории evals/allocs и GC Go: мораль для krabkube: ограничивать историю/события жёстко.

**kine.** Shim etcd v3 API поверх SQLite/MySQL/Postgres/NATS/in-memory. Реализует только вызовы, нужные kube-apiserver
(Lease, Watch, KV Put/Get/Delete/Compact/Txn, MemberList, Status). SQLite: один экземпляр, без общего файла.
Практические боли: компактация на разросшейся базе ([DEV, один случай](https://dev.to/tomaszwostal/when-your-homelab-grows-up-how-sqlite-took-down-my-k3s-control-plane-1kdp)).
Красть: список нужного подмножества etcd API как готовую спецификацию хранилища. Но krabkube пишет свой apiserver,
значит etcd-слой можно не эмулировать вовсе: хранить ресурсы и revision прямо в SQLite (идея, не проверена).
Репозиторий: [k3s-io/kine](https://github.com/k3s-io/kine).

**Podman `kube play`.** Исполняет YAML без кластера: Pod, Deployment, PersistentVolumeClaim, ConfigMap, Secret, DaemonSet (по man 4.9+),
тома только hostPath/emptyDir/PVC; через Quadlet `.kube` превращается в systemd-сервис.
[man podman-kube-play](https://docs.podman.io/en/stable/markdown/podman-kube-play.1.html), [kube.unit](https://man.archlinux.org/man/podman-kube.unit.5.en).
Красть: узкое, честное подмножество kinds и маппинг на локальные примитивы; systemd как супервизор.
Минус: это не кластер: нет API, watch, controllers.

**Kubelet standalone.** Kubelet без kubeconfig работает только со static pods; ConfigMap/Secret для них недоступны
([k8s docs](https://www.kubernetes.io/docs/tutorials/cluster-management/kubelet-standalone/)). Измеренного idle RSS kubelet не нашёл.
Единственная косвенная цифра: k3s agent 268-275 МБ целиком (kubelet + containerd + прокси), p95.

**Talos.** ОС без SSH/shell, управление по API; в тесте Sidero идёт на 7% ниже kubeadm по памяти и на 47% по диску.
Красть: API-управление вместо ssh/скриптов; для krabkube это про отсутствие лишних демонов, а не про ОС.

**Virtual Kubelet.** Sandbox CNCF с 2018 ([страница CNCF](https://www.cncf.io/projects/virtual-kubelet/)); интерфейс Provider: создать/удалить/получить pod.
Свежих данных по активности провайдеров не нашёл. Красть: узкий trait `PodProvider` (create/update/delete/status/logs), под который можно
написать как контейнерный, так и тестовый/wasm-бэкенд.

## 5. Rust вокруг k8s

| Проект | Статус | Заметки |
|---|---|---|
| [kube-rs](https://github.com/kube-rs/kube) | CNCF Sandbox, активен | клиент и controller-runtime, не сервер. Брать для тестов и CRD-типов (k8s-openapi) |
| Krustlet | репозиторий архивирован 2025-02-01 | kubelet для Wasm на Rust; негативный пример: проект не удержал поддержку (причину в источниках не искал) |
| [youki](https://www.cncf.io/projects/youki) | CNCF Sandbox (2024-10-17), активен | OCI runtime аналог runc, подключается через containerd, не kubelet |
| [rusternetes](https://calfonso.github.io/rusternetes/guide/all-in-one.html) | ранний, одиночный автор (самоописание) | apiserver + scheduler + controllers + kubelet + kube-proxy в одном процессе, SQLite по умолчанию, цель 512 МБ; но требует Docker (через bollard). Измерений нет |
| engenho (crates.io) | ранний, "не сертифицирован" | control plane с нуля, один бинарь. Независимых данных нет |

Прямой конкурент по идее: rusternetes. Нужно прочитать код и замерить самим, прежде чем строить.
Свободная ниша: нет Rust-проекта с измеренным RSS и без зависимости от Docker.

Бенчмарк OCI-рантаймов (вторичный): create-delete youki 111.5 мс против runc 224.6 мс и crun 47.3 мс (README youki);
crun (C) быстрее youki в обоих замерах. Данных по памяти youki нет, только заявление "потенциально меньше".

## 6. Выводы для krabkube

1. Бюджет: одноузловые аналоги на практике занимают 0.5-1.5 ГБ. Чтобы уложиться в 1 ГБ с полезной нагрузкой, нужен порядок ниже.
2. Где реально экономится: (a) один процесс вместо 5-7 (MicroK8s -260 МБ, заявлено), (b) SQLite вместо etcd,
   (c) без аддонов по умолчанию, (d) агент без control plane.
3. Своё хранилище на SQLite с revision и watch без слоя эмуляции etcd (то, что делает kine, но проще). Нужно подтвердить
   нагрузочным тестом: сколько watch-ей и какая компактация.
4. Рантайм контейнеров: самый тяжёлый выбор. Вариант A: говорить с внешним containerd по CRI (цена: его RSS + shim на pod, не измерено).
   Вариант B: напрямую запускать OCI через libcontainer/youki как библиотеку (меньше памяти, больше своего кода). Решить после замера.
5. Поддерживаемый API: узкое подмножество (Pod, Deployment, Service, ConfigMap, Secret, PVC, Job, CronJob, Namespace, Node, Event, Lease),
   как у Podman kube play, плюс честный список "не поддерживается". Не пытаться пройти conformance.
6. Ограничивать историю: Events, ReplicaSet-ревизии, старые Job. Урок Nomad: GC не возвращает память сразу.
7. Измерять RSS и PSS (smem), а не `free`: `systemctl status` в ICPE показывает cgroup-память, куда входит page cache.

### Цель по RSS (предложение, до замеров)

| Режим | Цель | Жёсткий потолок |
|---|---|---|
| krabkube daemon, idle, пустой кластер | 25-40 МБ | 64 МБ |
| то же, 20 подов, 100 объектов | 60 МБ | 100 МБ |
| + внешний containerd/shim (если выберем A) | + ~?? МБ (измерить) | суммарно 150 МБ |

Обоснование: Go-процесс Nomad server держится на 85-100 МБ; Rust без GC и с SQLite должен быть в разы меньше,
но это гипотеза. Первая веха: прототип apiserver+SQLite на 1000 объектов и замер RSS/PSS на 1 ГБ VM.

## 7. Что проверено, а что со слов

| Утверждение | Статус | Как проверено |
|---|---|---|
| k3s профиль 1596/1606/1428/275 МБ, методика | Проверено | прочитана страница docs.k3s.io целиком |
| k3s: 2 GB server / 512 MB agent | Проверено | docs.k3s.io/installation/requirements |
| k0s таблица памяти controller (510-3300 МБ), 1 GB / 0.5 GB | Проверено | docs.k0sproject.io, версия измерения v1.22.4 (старая) |
| ICPE 2023 табл. 4 (757/846/1103/1000) и % CPU | Проверено | PDF прочитан локально; измерено через `systemctl status` (включает кэш) |
| Talos 2/1 GiB минимум | Проверено | страница docs.siderolabs.com |
| Sidero: Talos -7%, K3s +15%, RKE2 +150%, Canonical +201% | Проверено в тексте, абсолюты не опубликованы | читал пост, графики не видел |
| MicroShift 2 GB | Проверено по поисковой выдаче Red Hat 4.19 и апстриму, страницу целиком не читал | |
| MicroK8s 800 -> 540 МБ | Со слов Canonical | методика не раскрыта |
| MicroK8s "4 GB рекомендуется" | Со слов, вторичный источник | первичного не нашёл |
| Nomad ~85-100 МБ | Одна анекдотическая точка с форума | не официальное число |
| kine: список API, ограничения SQLite | Проверено | README k3s-io/kine |
| Компактация kine вешает кластер | Анекдот одного блога | не системно |
| Podman kube play: список kinds | Проверено по выдаче man-страниц, версия 4.9+; сверить со свежей 5.x | |
| Krustlet архивирован 2025-02-01; youki CNCF 2024-10-17 | Проверено по выдаче поиска | страницы целиком не читал |
| rusternetes: SQLite, 512 МБ цель, требует Docker | Проверено по документации проекта; реальный RSS не измерен | |
| engenho | Только описание crate, не проверено | |
| youki 111.5 мс / runc 224.6 / crun 47.3 | Со слов README youki, версии устаревшие | |
| Экономия отключения Traefik ~50 МБ, ServiceLB ~20, metrics-server ~30 | Со слов блога без методики | не использовать в расчётах |
| Idle RSS kubelet, containerd, kube-apiserver по отдельности | НЕ найдено | замерить самим |
| Virtual Kubelet активность 2025 | НЕ найдено | |
| Idle-цифра k3s без аддонов на 1 GB VPS | НЕ найдена | замерить самим |

## 8. Что делать дальше (замеры, которые закроют дыры)

1. На 1 ГБ VM (в `ssh remote-work`) поднять k3s с `--disable` аддонов и снять PSS по процессам (k3s, containerd, shim) в idle и с 10 подами.
2. То же для k0s single-node и для rusternetes, если собирается.
3. Снять RSS одного kubelet со static pods и containerd отдельно: нужен для варианта A.
4. Собрать эти цифры в таблицу рядом с этой и пересмотреть цель по RSS.
