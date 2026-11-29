# krabkube: минимальное подмножество Kubernetes API (тема б)

Статус: исследование, 2026-11-30. Часть выводов взята из знаний об исходниках
kubernetes/kubernetes, kine, k3s и клиентов (kubectl, client-go, Helm, Prometheus),
часть подтверждена поиском (версии, OpenAPI v3, ограничения kine). Пометка
[проверить] означает, что нужен эксперимент на реальном клиенте (трассировка
`kubectl -v=9`, `--v=8` у Prometheus).

## 1. Какую версию эмулировать

- Актуальный релиз: v1.36 (22.04.2026); поддерживаются 1.36, 1.35, 1.34.
- Рекомендация: отдавать `GET /version` = `v1.34.x` (gitVersion вида `v1.34.3+krabkube`,
  major=1, minor=34, platform linux/amd64|arm64). Причины:
  - kubectl допускает skew ±1 minor, у всех актуальных клиентов (kubectl 1.33-1.36, Helm 3.18+,
    Lens, k9s) такой сервер в зоне поддержки;
  - Helm берёт `.Capabilities.KubeVersion` из /version, чарты проверяют `kubeVersion: ">=1.25"`;
    1.34 проходит почти все;
  - всё, что нам нужно, там уже GA: aggregated discovery (GA 1.30), OpenAPI v3 (1.27),
    SSA (1.22), watch bookmarks (1.17), Lease (coordination.k8s.io/v1), EndpointSlice (v1), Job v1 с podFailurePolicy.
- Не эмулировать новее 1.34 пока нет причин: растёт число обязательных полей (DRA, PodLevelResources и т.д.).
  Неизвестные поля мы всё равно храним как есть (см. раздел 4).
- Нижняя граница по полям/группам: нельзя отдавать `v1beta1` старых групп (policy/v1beta1 PSP,
  extensions/v1beta1, networking v1beta1 Ingress): Helm 3 с ними падает, а их удалили в 1.22-1.25.

## 2. Discovery

Обязательно (все клиенты начинают с этого):

| Endpoint | Назначение | Приоритет |
|---|---|---|
| `GET /version` | gitVersion, Helm и kubectl version | 1 |
| `GET /healthz`, `/livez`, `/readyz` (+`/readyz/verbose`) | пробы, kubeconfig-проверки, Lens | 1 |
| `GET /api` | APIVersions {versions:["v1"]} | 1 |
| `GET /apis` | APIGroupList | 1 |
| `GET /api/v1`, `GET /apis/<g>/<v>` | APIResourceList (name, kind, namespaced, verbs, shortNames, categories, singularName, storageVersionHash) | 1 |
| Aggregated discovery: `/api` и `/apis` с `Accept: application/json;g=apidiscovery.k8s.io;v=v2;as=APIGroupDiscoveryList` (и v2beta1) | один запрос вместо N | 1 |
| `GET /openapi/v3`, `/openapi/v3/apis/<g>/<v>` | схемы по группам | 2 (см. п.3) |
| `GET /openapi/v2` | legacy | 2 (минимум) |
| `GET /metrics` | собственные метрики API-сервера | 3 |

Заметки:
- client-go (discovery) с 1.30 запрашивает aggregated discovery и при ответе 406/обычном
  APIGroupList откатывается на legacy. Достаточно реализовать **оба**: legacy проще (это
  таблица ресурсов), aggregated - то же содержимое в другой обёртке (`APIGroupDiscoveryList`,
  `versions[].resources[].responseKind/scope/verbs/subresources`). Генерировать оба из одного
  реестра ресурсов.
- Заголовок ответа обязан содержать `Content-Type: application/json;g=apidiscovery.k8s.io;v=v2;as=APIGroupDiscoveryList`.
- `kubectl api-resources`, `explain`, autocompletion, `get <short>` (po, svc, deploy) строятся на
  discovery. shortNames и categories (`all`) нужны: `kubectl get all` ходит по ресурсам с категорией `all`.
- `kubectl` кеширует discovery в `~/.kube/cache` по ключу хоста; ETag у discovery желателен
  (экономия трафика, не обязателен).
- Группа `apiregistration.k8s.io/v1` (APIService): metrics-server регистрируется через
  APIService `v1beta1.metrics.k8s.io`. Это самый простой способ подключить metrics.k8s.io,
  но можно встроить metrics.k8s.io прямо в krabkube (см. п.9).

## 3. OpenAPI: нужен ли kubectl

- kubectl использует OpenAPI для: (а) client-side валидации в `apply`/`create` (`--validate=true`
  по умолчанию, ходит в `/openapi/v3/...`, при ошибке получения schema выдаёт warning/ошибку),
  (б) `kubectl explain`, (в) определения типа merge-стратегии при client-side apply (strategic
  merge patch берёт `patchStrategy`/`patchMergeKey` из Go-структур, а не из OpenAPI; OpenAPI
  нужен для CRD).
- Минимум: отдавать `/openapi/v3` (индекс `{"paths":{"api/v1":{"serverRelativeURL":"/openapi/v3/api/v1?hash=..."}}}`)
  и документы по группам. Можно пустую схему `{"openapi":"3.0.0","info":{...},"paths":{},"components":{"schemas":{}}}`
  для каждой группы: тогда validate пройдёт без проверки полей (kubectl не падает, если
  схем типа не нашлось [проверить]). `kubectl explain` при этом пустой.
- Реалистичный путь: сгенерировать схемы на этапе сборки из k8s-openapi (crate `k8s-openapi`
  уже содержит типы) или из `api/openapi-spec/v3/*.json` Kubernetes и вшить сжатыми (zstd) в бинарь.
  Это ~3-5 МБ в бинаре, в RAM можно не держать (mmap/ленивая распаковка).
- Для Helm OpenAPI нужен только при `helm template --validate` / `helm install` (Helm
  использует `kubectl`-подобный client-side валидатор через discovery + openapi v2/v3). [проверить];
  практически Helm ломается при отсутствии discovery, а не OpenAPI.
- Решение: этап 1 - discovery + пустые/сжатые схемы v3; `kubectl --validate=false` как
  документированный обход. Этап 2 - реальные схемы core/apps/batch/networking. v2 - только
  заглушка (старые Lens/Helm/Prometheus-operator-генераторы).

## 4. Хранение и семантика объектов

- Хранить каждый объект как JSON-blob + индексируемые поля (kind, ns, name, uid, labels). Не
  десериализовать в типизированные структуры целиком: неизвестные поля новых версий сохраняются
  (важно для SSA и CRD). Типизированные структуры (k8s-openapi) использовать только для ресурсов,
  где нужна логика (Pod, Node, Service, Endpoints/EndpointSlice, Deployment/RS, Job).
- `metadata`: uid, resourceVersion, generation, creationTimestamp, deletionTimestamp,
  deletionGracePeriodSeconds, finalizers, ownerReferences, labels, annotations, managedFields, generateName.
- resourceVersion = глобальный монотонный счётчик (u64 как строка), как у etcd mod_revision
  (так делает kine: одна глобальная ревизия, +1 на каждую запись). Один счётчик на весь стор.
- Optimistic concurrency: PUT с resourceVersion -> 409 Conflict при несовпадении; без rv - безусловная
  запись (кроме create). Статус-объекты ошибок только `kind: Status` (reason, code, details), иначе
  kubectl печатает мусор.
- Удаление: finalizers + deletionTimestamp, propagationPolicy (Background по умолчанию, Foreground,
  Orphan), garbage collector по ownerReferences (Deployment -> RS -> Pod обязателен с этапа 2).
- Namespaces: каскадное удаление содержимого, финализатор `kubernetes`.

## 5. Watch, resourceVersion, bookmarks, chunking

| Возможность | Что делают клиенты | Приоритет |
|---|---|---|
| LIST с `resourceVersion` (пусто / "0" / точное), `resourceVersionMatch` | informer: LIST rv=0 затем WATCH с rv из списка | 1 |
| WATCH `?watch=1&resourceVersion=N` (chunked, JSON lines `{type,object}`), события ADDED/MODIFIED/DELETED | k9s, Lens, Prometheus SD, kubectl get -w, logs -f по pod | 1 |
| 410 Gone (`Status` reason Expired / ERROR event) при слишком старом rv | клиент делает relist | 1 (нужен кольцевой буфер событий, напр. 1000-5000 на тип) |
| `allowWatchBookmarks=true`, событие BOOKMARK | client-go reflector; без него работает, но relist чаще | 2 (дёшево: раз в ~1 мин слать BOOKMARK с текущим rv) |
| `timeoutSeconds`, `labelSelector`, `fieldSelector` | везде; fieldSelector: `metadata.name`, `metadata.namespace`, `spec.nodeName`, `status.phase`, `involvedObject.*` (events) | 1 |
| list chunking `limit`/`continue` | client-go reflector шлёт `limit=500`; kubectl get `--chunk-size=500` | 1 (допустимо игнорировать limit и отдавать всё без `continue`; клиенты это терпят; на 1 ГБ - вернуть позже) |
| `sendInitialEvents=true` + `resourceVersionMatch=NotOlderThan` (WatchList, streaming list, GA 1.35?) | client-go 1.34+ включает feature `WatchListClient` | 3, отключаемо: при отказе клиент откатывается на LIST+WATCH [проверить] |
| `Accept: application/vnd.kubernetes.protobuf` | client-go in-cluster и kube-state-metrics по умолчанию | 2 (JSON достаточно: клиент шлёт Accept с protobuf и json, сервер вправе отдать json; CRD и kubectl JSON) |
| Compression (gzip) | kubectl/ client-go | 3 |

- Подводный камень kine/k3s: у kine одна глобальная ревизия и watch реализован опросом лога
  изменений; мы делаем лучше, держим watch-кэш в памяти (кольцевой буфер) с fan-out через
  `tokio::sync::broadcast`.
- Watch cache обязан отдавать согласованный снимок: LIST возвращает `metadata.resourceVersion` =
  rv в момент снимка; WATCH с этим rv не теряет событий.
- Типичный объём: десятки/сотни объектов, поэтому целиком держим hot-set в памяти, с компактным JSON.

## 6. Server-side apply, field managers, patch

Что реально использует клиентская сторона:

| Клиент | Метод |
|---|---|
| `kubectl apply` (по умолчанию) | client-side apply: GET, three-way merge, затем PATCH `application/strategic-merge-patch+json` (встроенные типы) или `application/merge-patch+json` (CRD); аннотация `kubectl.kubernetes.io/last-applied-configuration` |
| `kubectl apply --server-side` | PATCH `application/apply-patch+yaml` с `fieldManager=kubectl`, `force=true/false` |
| Helm 3 | create/update через client-go; обновление - three-way strategic merge patch (с Helm 3.x; в 3.18+ есть опция `--server-side`, по умолчанию auto) |
| `kubectl scale/label/annotate/set image/rollout restart/cordon` | strategic merge patch или merge patch |
| Operators / ArgoCD / Flux | SSA с field managers |
| `kubectl edit` | PATCH (merge/strategic) |

Приоритеты:
- Этап 2 обязательно: PUT, POST, DELETE, PATCH: `application/json-patch+json`,
  `application/merge-patch+json`, `application/strategic-merge-patch+json`.
- Strategic merge patch нужен для встроенных типов: директивы `$patch: delete|replace|merge`, `$retainKeys`,
  `$setElementOrder/<list>`, `$deleteFromPrimitiveList/<list>`; patchMergeKey для списков
  (containers - name, ports - containerPort/protocol, volumes - name, env - name, volumeMounts -
  mountPath, tolerations нет ключа - replace, conditions - type, ownerReferences - uid,
  imagePullSecrets - name, hostAliases - ip). Реализовывать таблицей для каждого типа из Go-тегов
  `patchStrategy/patchMergeKey` (взять из k8s API-типов); для CRD - обычный JSON merge patch.
- SSA на этапе 2 в упрощённом виде: принимать `application/apply-patch+yaml`, хранить
  `managedFields` (manager, operation Apply|Update, apiVersion, time, fieldsType FieldsV1,
  fieldsV1) и выполнять: объединение полей, конфликт 409 (`Apply failed with N conflicts`) при чужом
  владении без `force`, удаление полей, пропавших из apply-конфигурации того же менеджера. Структурные
  типы (listType=map/set/atomic, listMapKeys) определяются схемой. Полная реализация
  structured-merge-diff в Rust сложна: выбрать (а) порт упрощённой логики для встроенных
  типов + CRD со схемой; (б) в Rust нет готовой библиотеки, ориентир - `kube-rs` не реализует SSA на стороне
  сервера, а ссылки на Go-код: `sigs.k8s.io/structured-merge-diff`.
- Минимум-деградация (этап 1.5): принять apply-patch как «merge с принудительной заменой»,
  вести `managedFields` по менеджерам только на верхнем уровне. Это ломается на конфликтах
  разных менеджеров (Helm + kubectl), но работает для одиночного пользователя.
- `kubectl apply` (client-side) не требует SSA: достаточно strategic merge patch. Для Helm SSA
  по умолчанию не нужен. Prometheus-operator и ArgoCD требуют SSA, поэтому SSA - этап 2-3.
- Dry-run: `?dryRun=All` обязателен (`kubectl diff`, `helm --dry-run=server`, `kubectl apply --dry-run=server`),
  выполняем весь путь без записи. Этап 2.
- Admission/валидация: по минимуму; defaulting для Pod/Service/Deployment (kubectl get -o yaml показывает
  defaulted поля; Helm/diff сравнивают). Обязательные defaults: Pod (restartPolicy, dnsPolicy,
  terminationGracePeriodSeconds, schedulerName, serviceAccountName, securityContext, tolerations
  not-ready/unreachable), Service (type, sessionAffinity, clusterIP, ipFamilies, protocol, targetPort),
  Deployment (strategy RollingUpdate 25%/25%, replicas=1, revisionHistoryLimit=10, progressDeadlineSeconds=600).

## 7. Table printing (`as=Table`)

- kubectl get отправляет `Accept: application/json;as=Table;v=v1;g=meta.k8s.io,application/json;as=Table;v=v1beta1;g=meta.k8s.io,application/json`.
  Если сервер вернёт обычный JSON (не Table), kubectl делает client-side печать для известных
  типов и пустой/неточный для CRD. Lens и k9s используют Table только частично (k9s - как fallback и для CRD);
  Lens идёт через обычный JSON.
- Реализация: `Table {columnDefinitions[{name,type,format,description,priority}], rows[{cells, object (PartialObjectMetadata при includeObject=Metadata), conditions}]}`.
  Параметр `includeObject=Metadata|Object|None`. `kubectl get -w` и `-o wide` (priority>0 колонки) используют тот же формат.
- Нужны табличные конвертеры для: Pod (Name, Ready, Status, Restarts, Age; wide: IP, Node, Nominated, Readiness Gates),
  Node, Namespace, Service, Endpoints, Deployment, ReplicaSet, StatefulSet, DaemonSet, Job, CronJob, ConfigMap,
  Secret, Event, PVC/PV, Ingress, ServiceAccount, Lease, CRD - с `additionalPrinterColumns` из CRD,
  fallback `Name, Created At` для всего неизвестного (так делает apiserver в DefaultTableConvertor).
- Этап 1: Pod, Node, Namespace, Service, Endpoints, Deployment, ReplicaSet, ConfigMap, Secret, Event + fallback.
  Остальное по мере добавления ресурсов.
- `kubectl describe` на сервере не реализован: клиентская логика, читает объекты и `events` по
  fieldSelector `involvedObject.name/namespace/kind/uid`. Значит events + fieldSelector по ним обязательны.
- `kubectl top` требует metrics.k8s.io (п.9).

## 8. Ресурсы: таблица

Условные обозначения verbs: g=get, l=list, w=watch, c=create, u=update, p=patch, d=delete, dc=deletecollection.
Приоритет: 1 read-only; 2 запись; 3 мультинода; 4 RBAC/Ingress/PV/conformance.

| Ресурс | Группа/версия | Обязательные verbs | Кто использует | Этап |
|---|---|---|---|---|
| namespaces (+ status, finalize) | core v1 | g l w c u p d | все | 1 |
| pods | core v1 | g l w c u p d dc | kubectl, k9s, Lens, Prometheus SD (role: pod), KSM | 1 (r) / 2 (w) |
| pods/status | v1 | g u p | kubelet-часть, controllers | 2 |
| pods/log | v1 | g (follow, tail, since, timestamps, previous, container, limitBytes) | kubectl logs, k9s, Lens | 1 |
| pods/exec | v1 | g, c (SPDY `v4.channel.k8s.io` + WebSocket `v5.channel.k8s.io`) | kubectl exec, k9s shell, Lens | 2 |
| pods/attach | v1 | g c | kubectl attach/run -i | 3 |
| pods/portforward | v1 | g c (SPDY `portforward.k8s.io`, WebSocket v2) | kubectl port-forward, k9s, Lens | 2 |
| pods/eviction | policy/v1 | c | kubectl drain | 3 |
| pods/binding | v1 | c | scheduler | 3 |
| pods/ephemeralcontainers | v1 | u p | kubectl debug | 4 |
| nodes (+ status) | v1 | g l w u p (c для регистрации kubelet) | kubectl, k9s, Lens, Prometheus SD (role: node), KSM, metrics-server | 1 |
| nodes/proxy, nodes/stats | v1 | g | Lens (stats), старый top | 3 |
| services | v1 | g l w c u p d | все, Prometheus SD (service) | 1 / 2 |
| services/status | v1 | u p | LB-контроллер | 4 |
| endpoints | v1 | g l w c u p d | Prometheus SD (endpoints; для 1.33+ предпочитает endpointslice), kube-proxy | 1 |
| endpointslices | discovery.k8s.io/v1 | g l w c u p d | Prometheus SD (endpointslice, по умолчанию с 2.21+ на выбор), kube-proxy, Lens | 1 |
| configmaps | v1 | g l w c u p d | Helm, приложения | 1 / 2 |
| secrets | v1 | g l w c u p d | Helm release storage (type helm.sh/release.v1), tokens | 1 / 2 |
| serviceaccounts (+ token) | v1 | g l c u d; `serviceaccounts/token` c (TokenRequest) | Prometheus, workloads | 2 |
| events | v1 (core) и events.k8s.io/v1 | g l w c p d, field selectors | kubectl describe, k9s, Lens | 1 |
| resourcequotas, limitranges | v1 | g l w c u d | Helm-чарты, Lens | 4 |
| persistentvolumeclaims / persistentvolumes | v1 | полный | StatefulSet, Lens | 4 (PVC read-only заглушка на 2) |
| replicationcontrollers | v1 | g l | устаревшие инструменты, kubectl describe | 4 |
| componentstatuses | v1 | g l | старый kubectl (deprecated) | пропустить |
| deployments (+ scale, status) | apps/v1 | g l w c u p d + scale g u p | kubectl, Helm, k9s, KSM | 2 (r на 1) |
| replicasets | apps/v1 | g l w c u p d | контроллер Deployment, KSM | 2 |
| statefulsets (+scale, status) | apps/v1 | полный | Helm-чарты (Prometheus, БД) | 2-3 |
| daemonsets (+status) | apps/v1 | полный | node-exporter, Helm | 3 |
| controllerrevisions | apps/v1 | g l c u d | rollout history, StatefulSet/DaemonSet | 3 |
| jobs (+status), cronjobs | batch/v1 | полный | Helm hooks (обязательно для hooks), kubectl create job | 2 |
| leases | coordination.k8s.io/v1 | g l w c u p d | leader election (Prometheus operator, KSM-HA, controllers), node heartbeat | 2 (внутр.) / 3 (node leases) |
| customresourcedefinitions | apiextensions.k8s.io/v1 | g l w c u p d + status | Helm (crds/), Prometheus Operator, cert-manager, Lens | 3-4 (см. п.10) |
| ingresses (+status), ingressclasses | networking.k8s.io/v1 | полный | Helm-чарты, Lens | 4 |
| networkpolicies | networking.k8s.io/v1 | полный | чарты | 4 (принимать, не исполнять) |
| roles, rolebindings, clusterroles, clusterrolebindings | rbac.authorization.k8s.io/v1 | полный | Helm-чарты (почти все создают), Prometheus, KSM, metrics-server | 2 (принимать и хранить) / 4 (энфорсить) |
| selfsubjectaccessreviews, selfsubjectrulesreviews, subjectaccessreviews, tokenreviews | authorization.k8s.io/v1, authentication.k8s.io/v1 | c | `kubectl auth can-i`, Lens (проверка прав), k9s (can-i при старте), metrics-server (delegated auth) | 1 (всегда allowed) / 4 |
| poddisruptionbudgets (+status) | policy/v1 | полный | чарты, drain | 3 |
| horizontalpodautoscalers (+status) | autoscaling/v2 | полный | чарты, Lens | 4 |
| storageclasses, volumeattachments, csi* | storage.k8s.io/v1 | g l w c u d | Lens, чарты | 4 |
| priorityclasses | scheduling.k8s.io/v1 | g l w c d | чарты (system-cluster-critical) | 3 |
| runtimeclasses | node.k8s.io/v1 | g l | редко | 4 |
| certificatesigningrequests | certificates.k8s.io/v1 | полный | kubelet bootstrap (3), cert-manager - нет | 3 |
| mutating/validatingwebhookconfigurations | admissionregistration.k8s.io/v1 | полный | prometheus-operator, cert-manager | 4 (хранить; вызывать вебхуки - позже) |
| validatingadmissionpolicies | admissionregistration.k8s.io/v1 | - | - | пропустить |
| apiservices | apiregistration.k8s.io/v1 | g l w c u d | metrics-server, Lens | 2-3 |
| nodes metrics, pods metrics | metrics.k8s.io/v1beta1 | g l (nodes, pods; namespaced pods) | kubectl top, k9s, Lens, HPA | 1-2 (см. п.9) |
| flowschemas, prioritylevelconfigurations | flowcontrol.apiserver.k8s.io/v1 | g l | старый kubectl/discovery-проверки | пропустить |
| resource.k8s.io (DRA) и прочие | - | - | - | пропустить |

Минимальный набор группы для этапа 1 (read-only, у kubectl/k9s/Lens открывается кластер):
core v1 (namespaces, nodes, pods, pods/log, services, endpoints, configmaps, secrets, events),
discovery.k8s.io/v1 EndpointSlice, apps/v1 (deployments, replicasets, statefulsets, daemonsets),
batch/v1 (jobs, cronjobs), metrics.k8s.io, authorization (can-i). Lens и k9s при старте
запрашивают почти всё: нужно, чтобы отсутствующие ресурсы **не были в discovery** (а не отдавали 404 на list).
Это означает: discovery отдаёт только реализованные ресурсы, остальное - честно отсутствует.

## 9. Потребители: что им нужно сверх ресурсов

**kubectl**
- get/describe: discovery, list/get, Table, events по fieldSelector. describe pod дополнительно
  читает events и (для Node) allocated resources (список pod'ов по `spec.nodeName`).
- apply: см. п.6; `-f` с namespace/CRD определяет RESTMapper по discovery.
- logs: `GET .../pods/x/log?follow=true&tailLines&sinceSeconds&timestamps&container&previous&limitBytes`,
  ответ text/plain, chunked. `-l selector` - несколько параллельных стримов.
- exec/attach/port-forward: протокол апгрейда. kubectl 1.30+ по умолчанию использует
  **WebSocket** (`v5.channel.k8s.io`) для exec и port-forward с откатом на SPDY при 4xx;
  реализовать оба: WebSocket достаточно для kubectl >= 1.31, SPDY нужен для старых kubectl,
  Lens и client-go < 1.30. Каналы: 0 stdin, 1 stdout, 2 stderr, 3 error(Status), 4 resize. Port-forward:
  на каждый порт 2 канала (data, error). Привязка: krabkube соединяет сокет с network namespace
  контейнера (nsenter / `setns`) либо к IP пода.
- top: `GET /apis/metrics.k8s.io/v1beta1/nodes|pods` (PodMetrics: containers[].usage cpu/memory,
  window, timestamp).
- auth can-i: SelfSubjectAccessReview/RulesReview; `kubectl auth whoami`: SelfSubjectReview
  (authentication.k8s.io/v1).
- wait, rollout status: watch + conditions Deployment; rollout status читает `status.observedGeneration`,
  `updatedReplicas`, `availableReplicas`.

**k9s**: client-go + discovery + metrics.k8s.io (optional, без него просто нет CPU/MEM) + watch на ресурсах
вида pods/nodes/events; использует Table для CRD и fallback; port-forward (SPDY/WS), shell (exec), logs.
Читает `/apis` целиком и проверяет доступ через SelfSubjectAccessReview - всё равно "allowed".

**Lens**: Discovery + openapi v2 (иногда) + много watch'ей сразу (по всем namespace);
`authorization.k8s.io` (проверки видимых namespace); `metrics` берёт из встроенного/установленного
Prometheus через service proxy `/api/v1/namespaces/<ns>/services/<svc>:<port>/proxy/` - **нужен service proxy**
(этап 3), иначе метрики в Lens не работают. Также `nodes/proxy`. Требует `version`, CRD-list для
CRD-вкладки. [проверить] на реальном Lens.

**Helm 3**
- Release storage: Secrets `sh.helm.release.v1.<name>.v<rev>`, type `helm.sh/release.v1`, labels
  `owner=helm, name, status, version`; данные - gzip+base64 до ~1 МБ на Secret. Нужны Secrets
  create/get/list (labelSelector)/update/delete. (Либо ConfigMaps/`HELM_DRIVER`.)
- Discovery -> RESTMapper; `.Capabilities.APIVersions` строится из discovery - чарты проверяют
  `.Capabilities.APIVersions.Has "networking.k8s.io/v1/Ingress"` / `policy/v1/PodDisruptionBudget`.
- Install: create из манифеста; Upgrade: GET + three-way patch (strategic merge); `--wait`: watch/poll на pods/deploy/jobs/pvc;
  hooks - Jobs (batch/v1) со статусом completion; tests - Pod.
- Delete: DELETE по списку из манифеста, `--wait`.
- Требования к ошибкам: Status с `reason: NotFound/AlreadyExists/Conflict/Invalid` и корректные HTTP-коды,
  `Warning:` заголовки (deprecated API) опциональны.
- Namespace создаётся клиентом (`--create-namespace`).
- Не нужны: OpenAPI (если не `--validate`), SSA (Helm 3.x по умолчанию не использует; 4 - использует,
  тогда этап 2-3 SSA обязателен).

**Prometheus**
- `kubernetes_sd_configs` roles: node, pod, service, endpoints, endpointslice, ingress. Нужны
  list+watch (с `resourceVersion`, JSON/protobuf) для соответствующих ресурсов + `namespaces`
  (при `namespaces:` selector); для `endpoints` - также pods, services; для `role: pod` - обязательно
  корректные `status.podIP`, `status.hostIP`, `spec.containers[].ports`, `status.phase`,
  `metadata.labels`/annotations; для node - `status.addresses`, `metadata.labels`.
- Scrape /metrics: Prometheus ходит **напрямую по IP пода/ноды**, а не через API. Значит поды
  должны иметь маршрутизируемые с хоста IP (CNI-мост krabkube), либо `proxy_url`/`api_server` для
  scrape через apiserver proxy (редко).
- kubelet/cAdvisor метрики: `/metrics/cadvisor`, `/metrics/resource`, `/metrics` на kubelet-порту
  10250 (https, bearer auth) или через `nodes/proxy`. krabkube должен отдавать cAdvisor-совместимые
  метрики контейнеров (container_cpu_usage_seconds_total, container_memory_working_set_bytes и др.):
  этап 2. Прометей-конфиг из kube-prometheus-stack ходит по `https://<node>:10250/metrics`. [проверить]
- Service account token, `--kubeconfig`/in-cluster: `/var/run/secrets/kubernetes.io/serviceaccount/{token,ca.crt,namespace}`,
  env `KUBERNETES_SERVICE_HOST/PORT`; сервис `kubernetes.default` (endpoints тоже) - обязателен для in-cluster.
- **kube-state-metrics**: list+watch по: namespaces, nodes, pods, services, endpoints, deployments, replicasets,
  statefulsets, daemonsets, jobs, cronjobs, configmaps, secrets (метаданные), PVC/PV, HPA, leases, ingresses,
  storageclasses, networkpolicies, poddisruptionbudgets, resourcequotas, limitranges, certificatesigningrequests,
  CRD (опц.). Включается `--resources=...` для сужения набора: **рекомендуется** ограничить, и
  недостающие ресурсы не должны блокировать старт (KSM падает при отсутствующем ресурсе в discovery? Он
  логирует и пропускает, если указано через `--resources` явно - падает [проверить]).
- **Prometheus Operator** (kube-prometheus-stack): требует CRD (Prometheus, ServiceMonitor, PodMonitor,
  PrometheusRule, Alertmanager, AlertmanagerConfig, Probe, ScrapeConfig, ThanosRuler) и StatefulSet, Secrets, ConfigMaps,
  admission webhooks. Это тяжёлый вариант: не гарантировать на 1 ГБ. Лёгкая альтернатива - голый Prometheus +
  `kubernetes_sd_configs` без оператора (рекомендуется как целевой сценарий).

**metrics-server / metrics.k8s.io**
- Вариант A (стандартный): metrics-server как pod + APIService `v1beta1.metrics.k8s.io` -> aggregation layer:
  apiserver проксирует `/apis/metrics.k8s.io/v1beta1/*` на Service. Требует: apiregistration, aggregator-proxy
  (проксирование, `X-Remote-User`), delegated authn (tokenreviews, `extension-apiserver-authentication` ConfigMap в kube-system
  с client-ca и requestheader), kubelet `/metrics/resource` на 10250 (https, TokenReview+SubjectAccessReview
  на kubelet; `--kubelet-insecure-tls` для самоподписанных). Сложно и добавляет ~30-60 МБ RSS.
- **Вариант B (рекомендуется): нативный metrics.k8s.io внутри krabkube** - отдаёт NodeMetrics
  и PodMetrics из собственного cgroup-сборщика; в discovery объявлен как обычная группа
  (metrics.k8s.io/v1beta1: nodes, pods, namespaced pods, verbs get/list). Ноль доп. RAM, `kubectl top`, k9s, Lens, HPA работают.
  APIService `v1beta1.metrics.k8s.io` можно объявлять виртуально (condition Available=True) - Lens и k9s
  это проверяют [проверить].
- Формат: `NodeMetrics{metadata, timestamp, window: "10s"|"15s", usage{cpu:"123456789n", memory:"123456Ki"}}`;
  `PodMetrics{containers[{name,usage}]}`; поддержать `labelSelector`.

## 10. CRD: нужны ли

| Сценарий | CRD нужны? | Этап |
|---|---|---|
| kubectl/k9s/Lens на ядре ресурсов | нет | - |
| Helm 3 для чартов без CRD (nginx, redis, postgres) | нет | - |
| Helm-чарты с `crds/` или шаблонами CRD (cert-manager, ingress-nginx admission - нет, istio, argo) | да (apiextensions v1 create/get/watch + Established) | 3-4 |
| Prometheus Operator, ServiceMonitor | да | 4 (на 1 ГБ - сомнительно) |
| голый Prometheus + kube-state-metrics | нет | 1-2 |
| metrics-server | нет (но APIService) | 2 |

Минимальная реализация CRD (этап 3): хранить CRD, динамически регистрировать группу/версию/ресурс в
discovery и маршрутизаторе, JSON-blob хранение без типизации, статус condition `Established` /
`NamesAccepted`, schema validation по `openAPIV3Schema` (структурная схема, `x-kubernetes-preserve-unknown-fields`,
`x-kubernetes-list-type` для SSA), subresources `status` и `scale`, `additionalPrinterColumns` (для Table), versions +
`served/storage`, webhook-конверсия не нужна (только `strategy: None`), defaulting и pruning
unknown fields (по умолчанию включён - иначе `kubectl get -o yaml` отличается от ожиданий), CEL `x-kubernetes-validations`
- пропустить. Удаление CRD - каскадно удаляет CR.

## 11. Events, Leases

- **Events**: core/v1 Event (старый формат) обязателен: kubectl describe читает именно его (`involvedObject`,
  reason, message, count, firstTimestamp, lastTimestamp, type, source). events.k8s.io/v1 - в discovery
  желателен (client-go recorder 1.19+ пишет туда), описание читается из core.
  Хранить кольцевым журналом в памяти/на диске с TTL 1 час (как apiserver `--event-ttl`) и **лимитом числа**
  (напр. 2000) - главный потенциальный потребитель RAM.
- **Leases** (coordination.k8s.io/v1): (а) leader election клиентов (controller-manager,
  prometheus-operator, KSM-sharding, metrics-server нет); (б) node heartbeat `kube-node-lease` - kubelet обновляет раз в 10 с;
  в одной ноде внутренний - пропустить запись на диск, держать в памяти; для мультиноды (этап 3) нужен
  `Lease` для NodeLifecycle (grace period 40 с). Реализовать как обычный ресурс, но с "лёгкой"
  записью (без fsync, без managedFields).

## 12. Auth

| Механизм | Что нужно | Этап |
|---|---|---|
| TLS серверный сертификат + CA в kubeconfig | самоподписанный CA, SAN: localhost, 127.0.0.1, `kubernetes`, `kubernetes.default.svc`, IP хоста | 1 |
| Client cert (kubeconfig `client-certificate-data`) - CN=user, O=groups | проверка по CA | 1 (admin cert при инициализации) |
| Bearer token (static token file, `--token-auth-file`), `kubeconfig` с `token:` | Prometheus, Lens, CI | 1 |
| ServiceAccount tokens (JWT, подписанные ключом кластера; `TokenRequest`, bound tokens projected volumes) | поды (in-cluster client), Prometheus, KSM, metrics-server | 2 |
| Legacy SA token Secrets | `kubernetes.io/service-account-token` Secrets (устарело с 1.24; Helm-чарты редко); не нужно | - |
| OIDC / exec credential plugins | клиентская сторона (exec plugin выполняет kubectl); сервер - только проверка токена | 4 |
| Anonymous | выключить; `/healthz`, `/livez`, `/readyz`, `/version` открыты для system:unauthenticated | 1 |
| Authorizer | этап 1-2: AlwaysAllow для cert admin и токенов; этап 4: RBAC (Node + RBAC authorizers) | 1 / 4 |
| Webhook token review (`tokenreviews`) | поддержка `authentication.k8s.io/v1 TokenReview` (используют metrics-server и операторы) | 2 |
| kubeconfig | генерируется при установке (`/etc/krabkube/admin.kubeconfig`, 0600), `krabkube kubeconfig` | 1 |

Заметка: RBAC-ресурсы нужны как ресурсы (хранить) уже на этапе 2, потому что Helm-чарты создают
ClusterRole/ClusterRoleBinding; энфорсмент можно отложить, но тогда честно задокументировать
«single-tenant, все аутентифицированные = cluster-admin».

## 13. Прочие поведения, о которых легко забыть

- HTTP: `Content-Type`/`Accept` для json и (опционально) yaml (`application/yaml` для kubectl -o не нужен: клиентский),
  protobuf отключить (клиент откатывается), `Warning` headers, `X-Kubernetes-Pf-*` не нужны, `Audit-Id` желателен.
- `kubectl --raw`, `/api/v1/namespaces/default/pods?limit=...` (пагинация, см. п.5).
- `kubectl get --show-managed-fields`, `-o yaml`: `managedFields` отдаются, но kubectl по умолчанию скрывает.
- `generateName` (kubectl create, Jobs, Pods из контроллеров) - серверная генерация 5-символьного суффикса.
- `?fieldValidation=Strict|Warn|Ignore` (kubectl apply по умолчанию Strict при server-side validation) - нужен
  хотя бы приём параметра и проверка неизвестных полей по схеме для встроенных типов.
- `?pretty=true`, `?export` (удалён), `?gracePeriodSeconds`, `?propagationPolicy`, preconditions в DeleteOptions (uid, rv).
- Subresource `scale` (apps deployments/statefulsets/replicasets, autoscaling/v1 Scale): `kubectl scale`,
  HPA, rollout - нужен этап 2.
- Subresource `status`: отдельный PUT/PATCH, меняет только status (и наоборот основной PUT не меняет status) - обязателен
  для корректной работы контроллеров и CRD.
- `generation` растёт только при изменении spec; `observedGeneration` пишет контроллер.
- Service proxy (`/api/v1/namespaces/{ns}/services/{name}:{port}/proxy/...`, `pods/proxy`, `nodes/proxy`): Lens
  (метрики), `kubectl proxy`, Grafana-in-cluster. Этап 3.
- `kubectl proxy`, `kubectl cp` (exec tar), `kubectl debug` (ephemeral) - cp работает поверх exec автоматически.
- `kubectl drain`: eviction + список pod'ов по node; этап 3.
- `kubectl rollout`: ControllerRevision (statefulset/daemonset), RS annotations `deployment.kubernetes.io/revision`.
- `kubectl wait --for=condition=...`: watch + conditions в status.
- `kubectl create token`: TokenRequest; `kubectl config`/`cluster-info`: services `kube-system` kube-dns, discovery.

## 14. Что реализовывать по этапам (итог)

**Этап 1 - read-only (kubectl get/describe/logs, k9s, Lens read, Prometheus SD и scrape, kubectl top)**
- /version, /healthz|livez|readyz, /api, /apis, /api/v1, /apis/*/*, aggregated discovery v2 (+v2beta1)
- /openapi/v3 (пустые/сжатые схемы) + /openapi/v2 заглушка
- list/get/watch (rv, 410, bookmarks, fieldSelector/labelSelector, Table, limit игнорируем или простая continue)
- ресурсы: namespaces, nodes, pods (+log), services, endpoints, endpointslices, configmaps, secrets, events,
  deployments, replicasets, statefulsets, daemonsets, jobs, cronjobs, metrics.k8s.io (нативно)
- authn: TLS + client cert + static bearer; SSAR/SelfSubjectRulesReview/SelfSubjectReview - AlwaysAllow
- состояние поступает из рантайма (контейнеры -> Pod status), объекты создаются статическими манифестами
  или внутренним CLI (`krabkube apply`) - REST-записи пока минимальны

**Этап 2 - запись (kubectl apply/delete/scale/exec/port-forward, Helm install/upgrade, SSA)**
- POST/PUT/PATCH/DELETE (+dc), json-patch, merge-patch, strategic-merge-patch, apply-patch (SSA упрощённо), dryRun, finalizers, GC,
  generateName, defaulting, status и scale subresources, optimistic concurrency, fieldValidation
- exec, port-forward (WebSocket v5 + SPDY), attach, ServiceAccount/TokenRequest, TokenReview
- контроллеры: Deployment/ReplicaSet, Job/CronJob, StatefulSet (минимум), Endpoints/EndpointSlice, Namespace, GC, ServiceAccount, TTL
- RBAC-ресурсы хранятся (без энфорса), Leases, APIService (виртуально для metrics)
- реальные OpenAPI-схемы, `kubectl explain`

**Этап 3 - мультинода**
- регистрация нод (join token, CSR, node leases, taint/grace/eviction), scheduler (requests/limits, nodeSelector, taints/tolerations,
  affinity по минимуму), binding, DaemonSet, PDB, eviction/drain, priorityclass
- service/pod/node proxy (Lens, Grafana), kubelet API (logs/exec через ноду), CRD (динамическая регистрация), kube-proxy-like сервис-роутинг
- cAdvisor/resource metrics per node

**Этап 4 - RBAC/Ingress/PV/conformance**
- RBAC-энфорсмент (Node + RBAC authorizers), Ingress/IngressClass (+ встроенный ingress), NetworkPolicy (хотя бы принять),
  PV/PVC/StorageClass (local-path провайдер), HPA, quotas/limitranges, admission webhooks (вызов), ValidatingAdmissionPolicy (опц.),
  ephemeral containers, OIDC
- sonobuoy `--mode=certified-conformance` (~400 тестов: exec, port-forward, CRD, SSA, watch, proxy, DNS, volumes): цель
  «lite conformance» - подмножество `[Conformance]` без требований к CNI/CSI; полная сертификация вряд ли достижима на 1 ГБ.

## 15. Риски и открытые вопросы

1. SSA на Rust: нет готовой серверной реализации structured-merge-diff; оценить порт vs упрощение (п.6).
2. Объём OpenAPI-схем в бинаре и RAM (п.3): сжатие, ленивая загрузка.
3. Event watch cache и managedFields раздувают RAM: лимиты, опциональный `managedFields` (хранить компактно FieldsV1).
4. Protobuf не нужен для kubectl/Helm/Lens, но KSM и in-cluster client-go по умолчанию просят его с fallback на JSON; проверить поведение
   при `Accept: protobuf,json` (сервер возвращает JSON с корректным Content-Type).
5. WatchList (streaming list) включён по умолчанию в новых client-go: проверить, что отказ/игнор безопасен.
6. exec/port-forward протоколы: WebSocket v5 + SPDY; SPDY в Rust придётся писать самим (нет зрелой крейты).
7. Prometheus Operator и kube-prometheus-stack, вероятно, вне бюджета 1 ГБ: зафиксировать как non-goal, цель - голый Prometheus + KSM + node-exporter.
8. Выбор между встроенным metrics.k8s.io (рекомендуется) и совместимостью с настоящим metrics-server (APIService + aggregation proxy на этапе 3).

## Источники

- Kubernetes v1.36 release blog (2026-04-22), kubernetes.io/blog/2026/04/22/kubernetes-v1-36-release/
- The Kubernetes API (v1-36 docs): OpenAPI v2/v3, aggregated discovery, v1-36.docs.kubernetes.io/docs/api/
- K3s Datastore и Known Issues (kine: глобальная ревизия +1 на запись, ограничения), docs.k3s.io/datastore, docs.k3s.io/known-issues
- Исходники (по памяти, требуют сверки): kubernetes/kubernetes (staging/src/k8s.io/apiserver, kubectl/pkg/cmd), k3s-io/kine,
  kubernetes-sigs/metrics-server, kubernetes-sigs/structured-merge-diff, prometheus/prometheus (discovery/kubernetes), helm/helm (pkg/storage/driver)
