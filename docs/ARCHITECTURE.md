# Архитектура krabkube

Один статический бинарь `krab`, один процесс, tokio current_thread. Цель: k8s-совместимое API на машине с 1 ГБ RAM при RSS на порядок ниже k3s. Основания решений: docs/research/*.md и docs/adr/*.

## Компоненты

```
kubectl / k9s / Lens / Helm / Prometheus
              │ HTTPS (rustls)
        ┌─────▼──────┐
        │ api        │ discovery, OpenAPI, CRUD, watch, patch, Table, auth
        ├────────────┤
        │ registry   │ реестр ресурсов: kind → group/version, verbs, Table-конвертер
        ├────────────┤
        │ store      │ трейт Store: redb | rusqlite; ревизия, CAS, watch-лог, TTL
        ├────────────┤
        │ controllers│ ReplicaSet, Deployment, Service/Endpoints, Node lease (этап 2+)
        ├────────────┤
        │ kubelet    │ Pod ↔ контейнеры через трейт Runtime; probes, restart
        ├────────────┤
        │ runtime    │ docker (bollard) | containerd CRI | systemd (псевдо-поды)
        ├────────────┤
        │ metrics    │ cgroup v2 → metrics.k8s.io и /metrics
        └────────────┘
```

Cargo workspace (план): `krab-api`, `krab-store`, `krab-runtime`, `krab-metrics`, `krab-controllers`, `krab` (бинарь). Границы между крейтами — трейты, чтобы тестировать без Docker.

## Ключевые инварианты
- Объекты — сырой JSON; типизируются только metadata и нужные поля.
- resourceVersion глобален и монотонен, выдаётся в write-транзакции.
- Память ограничена бюджетами: окно watch в байтах, очереди подписчиков, размер LIST-страниц.
- Discovery отдаёт только реализованное.
- Этап 1 не пишет в рантайм: состояние подов выводится из Docker/systemd.

## Ключи хранилища

Один `Arc<MemStore>` на процесс; API и контроллеры пишут в него напрямую. Ключ: `{plural}/{namespace}/{name}` для namespaced и `{plural}/{name}` для cluster-scoped ресурсов, группа в ключ не входит (plural уникален среди хранимых ресурсов). Значение — сырой JSON объекта с `metadata.resourceVersion`, равным ревизии записи.

| Ресурс | Ключ |
|---|---|
| Pod | `pods/{ns}/{name}` |
| Service | `services/{ns}/{name}` |
| Endpoints | `endpoints/{ns}/{name}` |
| ConfigMap | `configmaps/{ns}/{name}` |
| Secret | `secrets/{ns}/{name}` |
| ServiceAccount | `serviceaccounts/{ns}/{name}` |
| Event | `events/{ns}/{name}` |
| Deployment | `deployments/{ns}/{name}` |
| ReplicaSet | `replicasets/{ns}/{name}` |
| Lease | `leases/{ns}/{name}` |
| Namespace | `namespaces/{name}` |
| Node | `nodes/{name}` |

Правила для писателей:
- Создание и обновление через `MemStore::put_checked`/`delete_checked` (проверка текущего значения под тем же замком) или хелперы `krab_api::objects_util::{create, update, delete}`; `new_object` заполняет uid, creationTimestamp и ownerReferences, `apply_defaults` — дефолты Pod/Deployment/Service.
- Объекты с аннотацией `krab.io/source=docker` создаёт только синхронизация с Docker; API отвечает на их изменение 403.
- Удаление владельца удаляет зависимых фоновым GC по `ownerReferences` (реагирует на любые DELETED-события стора, в том числе от контроллеров). Удаление namespace удаляет его содержимое синхронно.
- Получить общий стор: `krab_api::new_store(&cfg)` и `krab_api::run_with_store(cfg, rt, store)` либо `App::new(cfg, rt, store)` + `App::store()` + `serve(app, listener)`.

## Бюджет памяти
Цели и методика замера: ADR 0004 и bench/ (скрипт RSS: idle, наполнение, нагрузка, остановка, 5 повторов, медиана).

## Безопасность
TLS обязателен. Секреты шифруются на этапе 4. Непривилегированный запуск там, где возможно. Модель угроз: docs/SECURITY.md (ещё не написан).

## Цели по памяти и план снижения

Цели ставятся агрессивно и подтверждаются только замерами в bench/RESULTS.md. Сам демон `krab` без containerd и контейнерных процессов:

| Сценарий | Цель | Жёсткий потолок (CI падает) |
|---|---|---|
| idle, 0 объектов | 12 МБ | 24 МБ |
| этап 1, 20 подов, 1 watcher | 20 МБ | 40 МБ |
| этап 2, 100 объектов, 5 watchers, 20 подов | 30 МБ | 64 МБ |

Для сравнения: k3s server idle 757 МБ (ICPE 2023), с нагрузкой 1,4–1,6 ГБ. Контейнерный рантайм (containerd, shim) считается отдельной строкой и не входит в цифры демона.

Что режем:
- Один процесс и один поток: tokio current_thread, контроллеры и kubelet внутри процесса, без отдельного kube-proxy, CoreDNS, metrics-server и cAdvisor.
- Нет shim на под: на этапе 1 Docker, на этапе 2 общий shim containerd v2 (один процесс на хост, не на под). Собственный слой — после этапа 3.
- Объекты хранятся как сырой JSON, парсятся по требованию; нет полных деревьев типов k8s-openapi.
- Все буферы ограничены в байтах: окно watch, очереди подписчиков, LIST отдаётся без построения промежуточных деревьев.
- API-группы загружаются лениво: регистрация ресурса стоит нуля, пока группа не запрошена и в ней нет объектов.
- Аллокатор: system musl против mimalloc, выбор по RSS после нагрузки. Профиль `opt-level=s`, `lto=fat`, `panic=abort`, `strip`.
- Минимум зависимостей: нет clap, regex, chrono, reqwest, openssl; TLS через rustls+ring.
- Метрики из cgroup v2 читаются по запросу, без постоянного кэша на каждый контейнер.

Порядок снижения: baseline пустого tokio+hyper → скелет → этап 1 → профили dhat/smaps → подбор аллокатора → урезание кэшей. Каждая цифра попадает в bench/RESULTS.md с версией коммита и методикой.

## Сеть на Docker-бэкенде

Kubelet из `krab-controllers` запускает контейнеры подов через трейт `Runtime`. На Docker-бэкенде сеть устроена так:
- Одна bridge-сеть Docker `krab` с label `krab.io/managed=true`. Kubelet создаёт её при первом поде и удаляет, когда на узле не осталось управляемых контейнеров.
- Каждый контейнер пода подключается к `krab` отдельно. IP пода — IP первого контейнера. Общего network namespace (pause) нет, поэтому контейнеры одного пода не видят друг друга по `localhost`.
- Обнаружение Service — через встроенный DNS Docker: первый контейнер каждого пода, который есть в `addresses` Endpoints, получает aliases `<svc>` и `<svc>.<ns>.svc.cluster.local`. При изменении Endpoints контейнер отключается от сети и подключается заново с новым списком aliases (короткий разрыв сети, IP может смениться). DNS отвечает IP всех готовых подов, балансировка — round-robin клиента.
- В контейнерах `DnsSearch` = `<ns>.svc.cluster.local svc.cluster.local cluster.local` и `ndots:5`, поэтому работают имена `web`, `web.default` и полное.
- ClusterIP-маршрутизации нет: `spec.clusterIP` не обслуживается, перенаправления `port → targetPort` нет, клиент ходит прямо на порт контейнера. Переменные `<SVC>_SERVICE_HOST` содержат DNS-имя `<svc>.<ns>.svc.cluster.local`, а не IP. NodePort, headless-записи по именам подов, SRV, ExternalName не поддерживаются; hostPort работает через Docker port bindings.
- Полноценные Services (nftables `inet krab`, встроенный DNS) — этап 2 по ADR 0002, вместе с CNI на containerd.
