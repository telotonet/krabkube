# Прогресс

## Стратегия 2026-11-30
Вместо своего multi-node control plane развиваем `krab agent`: лёгкий kubelet для настоящего Kubernetes (ADR 0008, заменяет 0007). Кластер владельца: control plane на отдельной мощной машине, агенты на oracle-1 и MacBook (remote-work в кластер не входит, стенд Docker-бэкенда). Текущие результаты и открытые проверки приведены ниже. Приоритет: память, замеры на каждом этапе.


## Передача работы Codex (2026-11-30)

- Этап 4 проверен на k3s 1.34.1. Локально прошли `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings` и `cargo test --workspace` (285 passed, 1 ignored).
- На Docker-стенде с private cgroup namespace youki получал EOPNOTSUPP при записи в `cgroup.procs`. Корень cgroup ноды становился `domain threaded`, потомки — `domain invalid`. В `bench/cluster-net.sh` процесс агента теперь стартует в отдельной дочерней cgroup. После этого 3 тестовых пода стали Running, межнодовый HTTP-запрос прошёл, ClusterIP распределил 20 запросов по двум репликам (11 и 9).
- Qwen 3.8 Flash Next через OpenCode проверила скрипт стенда. Добавлены ограниченные ожидания, уникальные имена ресурсов и проверки результатов с ненулевым кодом при ошибке. Строгий прогон на свежей Linux release-сборке завершился с кодом 0. Проверены WireGuard между подами, обе реплики за ClusterIP, короткое и полное имя сервиса, headless DNS, исходящий HTTP и отказ в доступе к адресам Docker-шлюза и другой ноды.
- Доступ к `kubernetes.default`: стенд передаёт агентам `--native-allow-cidr <IP control plane>/32`, поскольку после DNAT фильтр видит частный IP конечного адреса. С этим исключением запрос без токена получил HTTP 401 от apiserver, а запрос к `/api` с токеном ServiceAccount вернул `APIVersions`. Короткое имя сервиса проверяется HTTP-клиентом (`wget http://web/hostname`). RSS агентов 6,7 и 6,3 МиБ с тремя подами суммарно. Дополнительный прогон на 1.34.1: 5,9 МиБ idle и 8,5 МиБ с 20 Ready-подами на одной ноде.
- На remote-work остался исходный стенд Claude с контейнерами `krab-node-a`, `krab-node-b`, `krab-k3s-server` и сетью `krab-k3s-net`. Новые прогоны создают свои ресурсы и убирают их по завершении. На oracle-1 nginx и finance активны, тестовых netns и nft-таблиц krab нет, `ens3.forwarding` равен 1. Состояние сервера проверялось только на чтение.

## krab agent, этап 5, п.1: TLS bootstrap (2026-12-01)
- `krab agent join --server https://HOST:PORT --token-file FILE --ca-hash sha256:HEX [--data-dir DIR] [--node-name N] ...флаги агента`: токен можно передать и через `KRAB_JOIN_TOKEN`, в аргумент командной строки не рекомендуется. Файл токена на диске живёт только на время join (0600, удаляется после выдачи сертификата), в логи токен не попадает.
- Поток как у kubeadm: ConfigMap `kube-public/cluster-info` читается по небезопасному TLS, проверяется подпись JWS (`jws-kubeconfig-<id>`, HMAC-SHA256 по секрету токена) и sha256 публичного ключа CA сверяется с `--ca-hash` (для кластеров без cluster-info, например k3s, хеш ищется среди сертификатов цепочки сервера). Дальше все запросы идут с проверкой по закреплённому CA и bearer-токеном, создаётся CSR `kubernetes.io/kube-apiserver-client-kubelet` (CN `system:node:<name>`, O `system:nodes`), ждём одобрение, сохраняем ключ и сертификат в `<data-dir>/pki`, пишем `<data-dir>/kubeconfig` (0600). Повторный запуск с действующим сертификатом пропускает join.
- Ротация: агент просыпается на 80% срока жизни сертификата, создаёт новый CSR уже с текущим клиентским сертификатом (нужен RBAC `selfnodeclient` для группы `system:nodes`), атомарно заменяет файлы и перезаписывает kubeconfig, клиент подхватывает его не позднее чем через 30 с.
- Нужный RBAC (как у kubeadm): `system:node-bootstrapper` и `...:nodeclient` для группы токена, `...:selfnodeclient` для `system:nodes`; на apiserver включён `enable-bootstrap-token-auth`.
- Проверено на k3s 1.34.1 (`JOIN=1 bench/cluster-net.sh`): две ноды без admin-kubeconfig присоединились по bootstrap-токену (CSR от `system:bootstrap:<id>`), прошли сетевые проверки. Ротация проверена на 10-минутном сертификате (`K3S_EXTRA=--kube-controller-manager-arg=cluster-signing-duration=10m`): через 8 минут второй CSR от `system:node:<name>` одобрен, ноды остались Ready, ошибок авторизации в логах нет.
- RSS node-a (native, два агента, JOIN=1): idle 5,9 МиБ, во время сетевых проверок 6,8 МиБ; node-b 6,5 МиБ.
- Не проверено: путь через `cluster-info` с JWS на настоящем kubeadm-кластере (будет в п.3), IPv6 в `--server`, просроченный сертификат до ротации (нужен повторный join с новым токеном).

## krab agent, этап 5, п.2: kubectl top (2026-12-01)
- Проверено с настоящим metrics-server v0.8.0 (образ тянется native-клиентом с registry.k8s.io) на ноде krab: `kubectl top nodes` показывает обе ноды, `kubectl top pods -A` показывает поды всех namespace. Данные идут из `/metrics/resource` kubelet API агента, никаких правок формата не потребовалось. Сценарий: `TOP=1 bench/cluster-net.sh`.
- Что пришлось исправить в агенте: (1) сервис `kubernetes` из namespace default теперь попадает в окружение подов всех namespace, а `*_SERVICE_HOST` равен ClusterIP, если сервис помечен локально как маршрутизируемый (агент метит зеркалируемые Service аннотацией `krab.io/routed-clusterip`; в `krab serve` без прокси остаётся DNS-имя). Без `KUBERNETES_SERVICE_HOST` metrics-server падал при старте. (2) Новые флаги нативной сети: `--native-trust-cidr` (источники, которым разрешено открывать соединения к подам, нужно для агрегированных API, то есть apiserver -> metrics-server) и `--native-pod-host-port` (порты хоста, доступные подам, нужно для `10250` kubelet API на своей ноде). Изоляция подов остальным не меняется.
- В кластере, где у control plane нет маршрута к pod-сети (например, k3s `--disable-agent` без kube-proxy), нужен `enable-aggregator-routing=true` на apiserver, маршрут к podCIDR каждой ноды и `--native-trust-cidr <IP apiserver>/32`. На обычном kubeadm с CNI на control plane это не нужно, но узлы krab будут недоступны для трафика извне pod-сети без `--native-trust-cidr`.
- Metrics-server читает kubelet API по IP ноды: для соседней ноды нужен `--native-allow-cidr <IP ноды>/32`, иначе фильтр изоляции режет трафик к адресам интерфейсов хоста.
- Не проверено: CPU в `top` под настоящей нагрузкой (поды busybox дали 0m), HPA поверх metrics-server.

## krab agent, этап 5, п.3: настоящий kubeadm (2026-12-01)
- `bench/kubeadm-mixed.sh`: кластер kubeadm из образов `kindest/node` (control plane, containerd-воркер `w1`, нода `krab1` с `krab agent join`), podSubnet 10.42.0.0/16, на воркере CNI `ptp`+`host-local` по его podCIDR. Нода krab присоединяется командой из `kubeadm token create --print-join-command` (токен и `--discovery-token-ca-cert-hash`), то есть через `cluster-info` с проверкой JWS и закреплённым CA. Deployment с required anti-affinity и nodeAffinity (`w1`, `krab1`) садится по одному поду на containerd-ноду и на ноду krab, оба Ready, `kubectl logs` и `kubectl exec` работают на обеих.
- Прошло на kubeadm 1.30.13 (API v1beta3), 1.33.1 и 1.34.0 (v1beta4), agent v1.34.0-krab. RSS агента на `krab1` 6,5-6,6 МиБ (VmRSS, один прогон, нода с одним подом).
- Что нужно в kubeadm-кластере: DaemonSet `kube-proxy` исключить с нод krab (nodeAffinity `krab.io/agent DoesNotExist`, агент ставит эту метку при регистрации), потому что krab сам ведёт ClusterIP через nft; ClusterRole `list/watch` для Nodes и EndpointSlices на узел (`system:node:<name>`), иначе Node authorizer даёт 403; одобрение `kubelet-serving` CSR (у kubeadm нет авто-одобрения). Клиентский CA для kubelet API у kubeadm совпадает с CA кластера, поэтому агент по умолчанию берёт его из kubeconfig (в k3s два CA, нужен `--client-ca`).
- CI: в `agent-compat.yml` добавлены job `kubeadm` (1.30.13, 1.33.1, 1.34.0) и `k3s-join-top` (режимы JOIN и TOP на k3s 1.34.1).
- Не проверено: сетевой трафик между подом на containerd-ноде и подом на ноде krab (разные CNI, ходят только через ClusterIP/DNS ноды krab, что отдельно не настроено), kubeadm 1.31 и 1.32, HA control plane.

## krab agent, этап 5, п.5-6: установка и Mac (2026-12-01)
- Установка: `deploy/krab-agent.service` (`KillMode=process`, без `net-clean` в `ExecStopPost`, `EnvironmentFile=/etc/krab/agent.env`, токен в `/etc/krab/join-token`), `deploy/install-agent.sh` (ставит krab, youki, юнит, создаёт `/etc/krab` и `/var/lib/krab-agent` с правами 0700, шаблон env 0600) и `docs/AGENT.md`: требования к машине и кластеру, присоединение oracle-1 одной командой через `krab agent join`, работа с токенами, проверка, ограничения. `krab agent join` теперь не требует токена, если в `--data-dir` уже есть действующий сертификат ноды, поэтому файл токена после первого запуска можно удалить.
- Mac и ARM (ADR 0010, предложен): агент собран для aarch64-musl и прошёл `bench/agent-k3s.sh` против k3s arm64 в Colima VM (idle 4,9, 20 подов 6,5 МиБ). Стоимость VM: гость в простое 186 МиБ, хост-процесс VZ 123-128 МиБ, после сборки и pull образов около 1 ГиБ (нет balloon). Решение: Mac остаётся клиентом, worker на Mac не поддерживается по умолчанию (нода за NAT недоступна для kubelet API и агрегированных API, нужен туннель от агента к control plane, которого нет).
- Colima возвращена в исходное состояние (остановлена, `colima.yaml` восстановлен 2 CPU / 2 ГиБ, образы, которые я тянул, удалены). Docker CLI на Mac зависает на credential helper `desktop` (Docker Desktop не установлен): внутри VM использовать `colima ssh -- sudo docker ...`.
- Не проверено: native-рантайм на ARM, `krab agent` внутри Lima-VM с WireGuard (нет `wg`).

## krab agent: исправления по ревью безопасности (2026-12-01)
- DoS kubelet API: ALPN только `http/1.1` (h2 убран), общий семафор на TokenReview/SubjectAccessReview (8 одновременных, ожидание до 5 с), клиент apiserver держит до двух keep-alive соединений и не более 4 одновременных запросов (watch идут отдельными соединениями), таймаут рукопожатия 10 с и чтения заголовков 30 с остались.
- `exec`, `attach`, `portForward`, `run` всегда требуют `create` на `nodes/proxy` (раньше по GET, то есть для WebSocket, достаточно было `get`).
- WireGuard: повтор публичного ключа или podCIDR у другого узла отбрасывается, ключ узла закрепляется при первом появлении (`<serving-dir>/wg-pins.json`, 0600), смена ключа игнорируется с предупреждением; запись удаляется только при удалении Node.
- Input-цепочка: с интерфейса WireGuard принимаются только established/related, остальное отбрасывается (поды другой ноды не достают сервисы хоста на шлюзе: 10250, sshd).
- Serving-сертификат: самоподписанный без CA и без admin-материала (раньше создавался admin.crt с `O=system:masters` в каталоге агента); без клиентского CA клиентские сертификаты не принимаются вообще (только bearer); сертификат kubelet-serving перевыпускается на 80% срока; без `HOME` каталоги агента не уходят в `/tmp`, нужен явный путь.
- Зеркала Secret/ConfigMap считаются по ссылкам подов и удаляются с последним подом, раз в 5 минут перечитываются; токен ServiceAccount при ротации пишется только по безопасному относительному пути, с режимом из `defaultMode`, и обновляется в локальном ConfigMap.
- Память: списки с `limit=500` и `continue`, `managedFields` вырезается, потолок 20000 объектов (раньше ответ больше 16 МиБ ронял список).
- Проверено на стенде после правок: `agent-k3s.sh` под `system:node` (logs, exec, port-forward, метрики, ConfigMap/Secret, токен SA, пробы), `cluster-net.sh` в режимах TOP и JOIN, `kubeadm-mixed.sh` 1.34: всё проходит. RSS в `agent-k3s.sh` с 20 подами 8,0 МиБ (HWM 8,5), раньше 6,8: пул соединений и буферы; бюджет 15 МиБ держится.
- Не сделано: лимит одновременных соединений по IP, отдельный тест на нагрузку случайными токенами.

## krab agent, этап 5, п.4: проверки sig-node (2026-12-01)
- Официальный образ conformance (`ginkgo` + `e2e.test`, 87 спеков NodeConformance) запускается, но не годится для быстрой проверки (5-минутные таймауты на каждый упавший тест, десятки минут на прогон). Вместо него `bench/node-checks.sh`: 34 целевые проверки (завершение и рестарты, env, тома, init, пробы, lifecycle-хуки, остановка, deadline) на ноде krab в kubeadm 1.34, около 5 минут. Отчёт: `docs/research/i-node-conformance.md`.
- Результат: сначала 20 из 34, после исправлений 31 из 34. Исправлено: контейнер, быстро завершившийся с любым кодом после старта, считался «failed to start» (native); `resourceFieldRef` с divisor `"0"`; downwardAPI-том; postStart/preStop хуки; `activeDeadlineSeconds`; `subPath` на emptyDir теперь ошибка вместо молчаливого игнорирования.
- Остались: `status.podIP` в env пустой, `terminationMessagePath` не реализован, лимит памяти даёт ENOMEM вместо OOMKilled (причина не выяснена).
- RSS агента на ноде под этим набором (около 24 подов за раз): 10,2 МиБ, бюджет 15 МиБ держится.
- Не проверено: полный официальный набор `[Conformance]`, WebSocket exec напрямую.

## Совместимость krab agent

- Двухнодовый сценарий с native-рантаймом прошёл на k3s 1.30.0, 1.31.0, 1.32.0, 1.33.0 и 1.34.1 на Linux x86_64. В GitHub Actions добавлена такая же матрица. В варианте 1.34.1 проверяются RSS в простое и после rollout 20 подов.
- На k3s 1.34.1 двухнодовый сценарий дополнительно прошёл с отдельными сертификатами `system:node` и привязанной к двум именам ролью `list/watch` для Nodes и EndpointSlices. Без этой роли Node authorizer возвращал 403. Запросы на список Secret по всем namespace с обоих kubeconfig получили Forbidden. Этот режим добавлен в CI для 1.34.1. Kubeadm и Node Conformance остаются открытыми.

## Сквозные проверки безопасности

- WireGuard принимает канонические подсети соседей только внутри pod-сети кластера и за пределами локальной подсети ноды. На CI ключ передаётся процессу `wg` через stdin, после этого проверка проходит этап настройки WireGuard.
- Docker сохраняет профиль демона для `RuntimeDefault`. Для native добавлен `--native-seccomp-profile` с OCI JSON оператора. На Linux обычный под без этой политики запустился, профиль с запретом всех вызовов дошёл до OCI и остановил запуск второго пода, а явный `Unconfined` получил отказ. Без настроенного профиля native отклоняет явные `RuntimeDefault` и `Localhost`. Проверка прикладного профиля с рабочей нагрузкой остаётся открытой.

## krab agent, этапы 1-2 (2026-11-30)
- Этап 1 (базовая линия): docs/research/h-worker-baseline.md, bench/k3s-worker.sh. Worker k3s (kubelet+kube-proxy+flannel+containerd, без shim) 87 МиБ anon idle, 121 МиБ на 20 подах, memory.current 94 и 268 МиБ.
- Этап 2: крейт `crates/krab-agent`, подкоманда `krab agent --kubeconfig F --node-name N [--node-ip IP] [--runtime docker|native]`. Клиент apiserver: HTTP/1.1 через rustls (mTLS или bearer из kubeconfig, свой мини-парсер YAML), watch с `allowWatchBookmarks`, релист при обрыве. Регистрация Node (capacity, conditions, nodeInfo `v1.34.0-krab`), Lease раз в 10 с, статус узла раз в 5 мин или при смене Ready. Поды со своим `spec.nodeName` зеркалируются в локальный MemStore, их запускает существующий `krab_controllers::kubelet` (пробы, рестарты, бэкенды docker/native), статусы Pod пушатся strategic-merge PATCH в `/status`, события POST, удаление пода после остановки контейнеров отправляется DELETE с grace 0 и precondition uid.
- Проверено на remote-work против k3s 1.34.1: `kubectl get pods -o wide` показывает Deployment на 2 реплики на ноде `krab-agent-bench`, оба Running; kubectl describe показывает события Pulled/Created/Started; Lease в kube-node-lease; scale до 20 и delete deployment чисто убирают контейнеры (leftover 0). RSS агента: idle 4,8 МиБ, 20 подов 6,2 (HWM 6,4), бюджет выполнен.
- Известные ограничения этапа 2: volume `kube-api-access-*` (projected SA token) вырезается из пода, токена в контейнере нет; podIP берётся из docker-сети хоста и не маршрутизируется кластером; ClusterIP/Endpoints/Service env не зеркалируются; kubelet API 10250 нет (kubectl logs/exec на ноде krab не работают); авторизация только готовым kubeconfig (admin в тесте), не проверено под system:node (Node authorizer); TLS bootstrap/CSR нет; усыновление контейнеров при рестарте агента есть только в части docker-бэкенда (adopt по меткам), для native нет.
- Следующее: этап 3 (kubelet API 10250: logs, exec, port-forward, top), затем ConfigMap/Secret/SA, local-path, WireGuard и ClusterIP.

## krab agent, этап 3 (2026-11-30)
- Kubelet API на 10250 (`--kubelet-listen ADDR|off`, `--serving-dir`, `--client-ca`): `/containerLogs`, `/exec`, `/attach`, `/portForward`, `/metrics/resource` (Prometheus, для metrics-server), `/stats/summary`, `/pods`, `/healthz`. Код: `crates/krab-agent/src/kubelet_api.rs`, обработчики logs/exec/port-forward переиспользованы из krab-api через `kubelet_bridge` (SPDY/3.1, `v4.channel.k8s.io`, параметры `input/output/error=1` нормализуются).
- Аутентификация: клиентский сертификат (CA кластера из `kube-system/extension-apiserver-authentication` либо `--client-ca`) или bearer через TokenReview; авторизация: `system:masters` сразу, иначе SubjectAccessReview по `nodes/<proxy|stats|metrics|log>` с кешем 60 с.
- Serving-сертификат: сначала самоподписанный, затем CSR `kubernetes.io/kubelet-serving` (нужен approve администратором, как у kubelet с serverTLSBootstrap), по выдаче горячая подмена и сохранение в serving-dir.
- ConfigMap/Secret (env, envFrom, тома) подтягиваются из apiserver в локальный store до запуска пода. Projected том (ServiceAccount token через TokenRequest с привязкой к поду, ca.crt, downwardAPI) превращается в локальный ConfigMap, токен обновляется на 80% срока записью файла через rename.
- Пункты ревью: повторы при 5xx/403 раз в 6 с вместо горячего цикла, перечитывание `tokenFile` на каждый запрос и kubeconfig (сертификаты) при смене mtime, экранирование имени ноды в fieldSelector.
- Проверено на remote-work против k3s 1.34.1 (`NODEAUTH=1 E2E=1 bench/agent-k3s.sh`), агент под `system:node:krab-agent-bench`: kubectl logs, exec (код выхода 3, stdin), port-forward, `get --raw .../proxy/metrics/resource` и `stats/summary`, env и тома из ConfigMap/Secret, токен в поде аутентифицируется как `system:serviceaccount:default:default`, liveness-проба перезапускает контейнер, readiness-проба держит под не Ready. Узел не может читать secrets (Forbidden), значит права Node authorizer достаточны.
- RSS агента (медиана из 3): idle 5,2 МиБ, 20 подов 6,8 (HWM 7,4); бюджет 10 и 15 выполнен. Бинарь musl 6,1 МиБ.
- k3s: apiserver по умолчанию ходит к нодам через websocket-туннель своего агента (`--egress-selector-mode=agent`), которого у krab нет. На стенде server запущен с `--egress-selector-mode=disabled`; для боевого k3s нужен либо этот режим, либо реализация протокола remotedialer в агенте (не сделано). kubeadm и другие кластеры ходят напрямую.
- Не проверено: `kubectl top` (нужен metrics-server как под в кластере; проверена только выдача метрик через apiserver proxy), kubeadm-кластер, версии apiserver кроме 1.34, `--runtime native` против k3s (oracle-1 и ~/krab-test), TLS bootstrap по bootstrap-токену (сейчас только готовый kubeconfig), podIP из docker-сети хоста не маршрутизируется кластером, Services и Endpoints не зеркалируются, обновление ConfigMap/Secret в уже запущенном поде, ротация serving-сертификата при истечении (удалить serving.crt/key для перевыпуска), перечитывание kubeconfig реализовано, но живьём не проверялось.
- native на oracle-1 против k3s на remote-work (два SSH-туннеля): нода `oracle-agent` Ready с `containerRuntimeVersion krab-native://`, Deployment 2 и 20 реплик busybox доходит до Running (поды 10.89.0.x), удаление и перезапуск агента довели оставшиеся Terminating поды до удаления, SIGTERM убирает мост krab1, nft-таблицу и процессы youki. RSS агента idle 5,1, 20 подов 6,8 (HWM 8,2). Агент пережил обрыв туннеля и восстановил watch и статусы после его возвращения. Ограничения: контейнеры не переживают перезапуск агента (native убивает их при shutdown), единичный замер.
- Следующее: усыновление контейнеров native при рестарте агента (в работе в другой сессии), local-path тома (в работе в другой сессии), WireGuard, ClusterIP, матрица версий.

## native: усыновление контейнеров при рестарте krab (2026-11-30, ADR 0009)
- Контейнер запускает `krab shim` (тот же бинарь): fork+setsid, subreaper, `youki create`+`start`, пайпы контейнера пишутся в CRI-лог с ротацией, exit code и finished_at атомарно в `<container>/exit`. krab ждёт shim через pidfd. `youki run` остался только для tty-контейнеров (внутри shim).
- Старт krab: running-контейнер с живым shim (`shim.pid`, cmdline с `shim` и id) усыновляется без пересоздания, restart_count из meta; завершившийся за время простоя получает код из `exit`; без shim и `exit` поведение прежнее (kill, 137). Сеть: netns/veth/мост/таблица подов с живыми контейнерами сохраняются, hostPort снова занимаются, сироты удаляются, сохранённые sysctl не теряются.
- kubelet: метка `krab.io/spec-hash` (FNV-1a от JSON контейнера); при усыновлении (docker и native) контейнер с другим хешем удаляется и создаётся заново, без метки (старые контейнеры) усыновляется. Docker-контейнеры с restart unless-stopped переживали рестарт krab и раньше, kubelet находил их по `krab.io/uid`.
- SIGTERM krab по-прежнему останавливает все контейнеры и чистит сеть; для живучести под systemd нужен `KillMode=process` и без `net-clean` в ExecStopPost (docs/DEV.md).

## local-path тома: PVC, PV, StorageClass (2026-11-30)
- API: `persistentvolumeclaims` (pvc), `persistentvolumes` (pv), `storageclasses.storage.k8s.io` (sc) хранятся как остальные объекты, Table для `kubectl get pvc/pv/sc`. PVC: финализатор `kubernetes.io/pvc-protection`, volumeMode Filesystem, обязательны accessModes и requests.storage; DELETE PVC с финализатором ставит deletionTimestamp (Terminating).
- Контроллер `krab_controllers::pvc` (только `krab serve`): при старте создаёт StorageClass `local-path` (default, provisioner `krab.io/local-path`, Delete, Immediate). PVC без класса получает default; для своего класса создаётся каталог `<volume-root>/pvc/<ns>_<name>_<uid>` (0700, root, без симлинков) и PV `pvc-<uid>` с claimRef, PVC становится Bound. PVC в Terminating удаляется, когда его не использует ни один активный под; PV без живого claim: Delete удаляет каталог и PV, Retain переводит PV в Released.
- kubelet: volume `persistentVolumeClaim` монтируется bind-mount только из каталога, вычисленного по ns/name/uid самого PVC (PV должен быть нашим и ссылаться на uid PVC), путь проверяется canonicalize, readOnly и subPath через общую проверку. Произвольный путь задать нельзя, hostPath из PV не используется.
- oracle-1 (`--runtime native`, MemoryMax=300M): Deployment nginx:alpine + PVC 1Gi Bound, файл в томе, kill -9 krab: nginx и shim живы, под отвечает, после старта krab тот же под, IP 10.88.0.2, RESTARTS 0, логи до/во время простоя на месте, файл в томе на месте; kill 1 в контейнере после усыновления: перезапуск, RESTARTS 1, после второго kill -9 krab RESTARTS 1 сохранён. delete pvc при живом поде: PVC остаётся, каталог на месте; delete deploy: PVC, PV и каталог удалены. SIGTERM: сеть krab0 и таблица убраны, iptables/nft как до теста.
- RSS на oracle-1 (native, без подов, 3 прогона): HEAD до изменений 5,0 МиБ, с усыновлением и local-path 5,3 МиБ (+0,25). shim на контейнер 1,5 МиБ вместо ~5,2 МиБ `youki run`.
- Не проверено: Docker-бэкенд вживую (только юнит-тест kubelet), tty-контейнер под shim, hostPort после усыновления вживую, Retain вживую, PVC в режиме `krab agent`.

## Состояние на 2026-11-30 (после handoff exec/port-forward)
- Репозиторий опубликован: https://github.com/telotonet/krabkube, CI зелёный (fmt, clippy, 182 теста, musl-сборка, RSS-гейт).
- exec и port-forward на SPDY работают с kubectl 1.33.4 (`tests/e2e/exec_pf.sh`, 10/10). Исправлены версия и флаги кадров SPDY, sync-flush маркер заголовков, приём 101 от Docker, защита exec чужих контейнеров.
- compat: krab 45/45, k3s 44/45. Security-ревью: 34 находки, все critical и high исправлены (docs/SECURITY-REVIEW.md).
- Замеры: bench/RESULTS.md (idle 4,3 МиБ, 20 подов 5,7, пик 8,0; k3s 387 МиБ anon).
- oracle-1: разведка сделана, предложен ADR 0006 (бэкенд native: свой клиент образов + youki). Доступ с Mac только мимо VPN: `sudo route -n add -host 129.221.219.102 192.168.1.1`.
- Дальше: бэкенд containerd/systemd для oracle-1 (там нет Docker), ARM, Lens/Helm, отложенные находки ревью (M2, M3, M8), RBAC, шифрование Secret, публикация на crates.io (нужен `cargo login` от владельца), ClusterIP-маршрутизация.

## Бэкенд native, этап A (2026-11-30, ADR 0006)
- `krab serve --runtime native [--youki PATH] [--native-root DIR]` (по умолчанию docker). Код: `crates/krab-runtime/src/native/` (registry, layer, oci, logfile, sys, mod).
- Образы: Registry v2, anonymous Bearer, index -> linux/amd64|arm64, OCI и Docker schema2, sha256 манифестов и блобов, кеш `<root>/blobs`, слои в `<root>/layers/<hex>`, whiteout -> overlay (char 0:0, `trusted.overlay.opaque`). Лимиты: манифест 4 МиБ, конфиг 8 МиБ, слой 2 ГиБ, распаковано 4 ГиБ и 500k записей на слой. zstd не поддержан.
- Запуск: overlayfs + `youki run` в foreground (create+start внутри youki, он же subreaper и источник exit code), stop/kill/delete/exec через youki. cgroup `/krab/<ns>_<pod>/<container>`, metrics находят его через `cgroup::native_cgroup_path`.
- ВРЕМЕННО: все контейнеры в host network namespace (сетевого ns нет). hostNetwork для подов по-прежнему запрещён политикой, но фактически поды делят сеть хоста: podIP = 127.0.0.1, порты контейнеров слушаются на хосте, hostPort игнорируется, две реплики на одном порту конфликтуют. DNS: свой `/etc/resolv.conf` (nameserver хоста + search/ndots), `/etc/hosts` со всеми алиасами Services -> 127.0.0.1. Заменено в этапе B (ниже).
- Не сделано в этапе A: seccomp-профиль (нет), resize tty в exec (youki 0.8 в foreground не принимает console socket, tty проксирует сам; TIOCGWINSZ внутри не работает), контейнеры не переживают рестарт krab (при старте krab убивает свои running-контейнеры и помечает exited 137, kubelet пересоздаёт), rootless.
- Проверено на oracle-1: busybox/nginx:alpine pull, logs (tail/since/timestamps/follow), exec с кодом выхода, stdin, `-it`, port-forward, readiness httpGet, OnFailure-рестарты, tty-контейнер, top, delete с полной уборкой. RSS krab 5,1-5,4 МиБ с 4 подами (VmHWM 6,0), каждый `youki run` держит ~5,2 МиБ.
- Интеграционный тест: `KRAB_YOUKI=/path/youki sudo -E <test-bin> --ignored youki_end_to_end` (бинарь из `cargo test -p krab-runtime --lib --no-run`), нужен root и сеть.

## Бэкенд native, этап B: сеть подов (2026-11-30)
- По умолчанию у пода свой netns `/run/netns/krab-<hash10>` (ключ `krab.io/namespace`/`krab.io/pod`, все контейнеры пода делят netns и localhost), veth `kv<hash10>` в мост `krab0` (alias `krab-managed`), подсеть 10.88.0.0/16, шлюз .1. Флаги: `--native-bridge NAME`, `--native-subnet CIDR`, `--native-hostnet` (старый режим host netns, только для отладки). Код: `crates/krab-runtime/src/native/net.rs`, вызовы `ip`/`nft`.
- IPAM: `<native-root>/net/ipam.json`, курсор без немедленного повторного выбора, участники пода, освобождение при удалении последнего контейнера пода. podIP берётся из IPAM.
- Старт: нужны root, `ip`, `nft` (иначе понятная ошибка); проверка пересечения подсети с адресами и маршрутами хоста (`ip -4 addr`, `ip -4 route show table all`); чужой интерфейс с именем моста = ошибка. Сироты после kill -9 (netns, veth, мост, таблица, sysctl) удаляются и пересоздаются для живых контейнеров с прежними IP. SIGTERM/SIGINT: krab убивает контейнеры и удаляет netns, veth, krab0, таблицу, возвращает sysctl (новый `Runtime::shutdown`, у Docker no-op).
- nftables: только `table inet krab` (атомарная пересборка `table {}; delete table; table {...}`), чужие таблицы не трогаются. Masquerade подсети наружу; hostPort DNAT в prerouting+output (`fib daddr type local` или `ip daddr hostIP`), для 127.0.0.1 `route_localnet=1` только на krab0 + masquerade 127/8 в krab0. Перед hostPort проверка `/proc/net/{tcp,udp}{,6}` и чужих hostPort: занятые порты дают ошибку CreateContainerError.
- Изоляция: input `iifname krab0` только established; forward режет 169.254.0.0/16 и 127/8 от подов, в krab0 пускает только established и DNAT. DNS подов: nameserver хоста без loopback/link-local, иначе 1.1.1.1 и 8.8.8.8; /etc/hosts: имя пода и алиасы Services на реальные podIP.
- forwarding: `krab0.forwarding=1`; для ответов на исходящий трафик нужен forwarding на входном uplink, поэтому krab включает `conf.<default-dev>.forwarding=1` только если там 0, сохраняет исходное в `net/sysctl.json`, добавляет в свой forward `iifname <uplink> drop` для чужого транзита и возвращает значение при остановке. Глобальный `ip_forward` не трогается.
- oracle-1: таблица iptables-nft `ip filter` FORWARD делает reject всего транзита (наши правила это не перекрывают), INPUT отклоняет новые соединения с krab0. Поэтому там нет выхода подов в интернет, публичного DNS и внешних hostPort, пока владелец сам не разрешит krab0 в своём файрволе; krab пишет warning при старте. Работают pod-to-pod, hostPort через 127.0.0.1, port-forward, probes.
- Тесты: юнит (IPAM, nft-скрипт, парсинг addr/route//proc/net, пересечения, hosts/resolv, foreign forward); root-тест `sudo <test-bin> --ignored --exact native::net::tests::pod_network_end_to_end` (переменные KRAB_NET_BRIDGE/SUBNET/PORT, KRAB_NET_EGRESS=1 для проверки выхода).

### Этап B, исправления после ревью
- hostPort как hostport-manager kubelet: krab держит настоящий сокет (TCP listen, UDP bind) на hostIP или 0.0.0.0, пока контейнер запущен; bind и есть проверка занятости, плюс /proc/net и чужие DNAT из `nft list ruleset` (docker с userland-proxy=false через iptables-nft). Без hostIP DNAT только на `fib daddr type local ip daddr != 127.0.0.0/8`; подмена 127.0.0.1 только при явном `hostIP: 127.0.0.1`. Контейнер, который остановлен насовсем (Never/OnFailure код 0, stop), отдаёт hostPort (правила `parked` в ipam.json), start возвращает их. netns и IP пода живут до удаления пода, как sandbox в k8s.
- Таблица `inet krab_<bridge>`, alias моста `krab:<hash native-root>`, flock `<native-root>/net/lock`: второй экземпляр с тем же root или чужой мост дают ошибку и ничего не удаляют.
- Forward: первыми `ip saddr != подсеть`, `ct state invalid`, IPv6 от подов; по умолчанию поды не ходят в 0/8, 10/8, 100.64/10, 127/8, 169.254/16, 172.16/12, 192.168/16, 224/4, 240/4 и подсети интерфейсов хоста; исключения `--native-allow-cidr CIDR` (повторяемый). DNS подов: резолвер хоста отдаётся, только если он доступен по этой политике (не loopback, не 169.254.*, не приватный без allow), иначе 1.1.1.1 и 8.8.8.8. На oracle-1 резолвер хоста 169.254.169.254, поэтому поды получают 1.1.1.1/8.8.8.8.
- sysctl uplink возвращается, только если там ещё наша 1. `krab net-clean` и пример ExecStopPost в docs/DEV.md. Запись ipam/sysctl через fsync.

### Этап B, проверка с разрешённым krab0 (oracle-1)
- Владелец добавил в iptables FORWARD `-i krab0 -j ACCEPT` и `-o krab0 -m conntrack --ctstate RELATED,ESTABLISHED -j ACCEPT` (rules.v4). С ними из пода работают DNS (1.1.1.1), HTTPS наружу, а также TCP и UDP hostPort на 10.0.0.30 с самого сервера. Изоляция RFC1918/100.64/169.254/хоста не изменилась. Вход на hostPort извне через forward их правило не пропустит (для -o krab0 разрешены только ESTABLISHED; нужен ещё `ctstate DNAT`). br_netfilter не загружен, pod-to-pod идёт мостом.
- Warning о чужом FORWARD reject больше не выводится, если перед reject в цепочке есть accept для `iifname <bridge>`.

## Handoff 2026-11-30 (сессия exec/port-forward, остановлена по просьбе владельца)

Работа не закоммичена — в репозитории всё ещё нет ни одного коммита, всё лежит в рабочем дереве. Код оставлен как есть, дальше не правился.

### Что изменено в этой сессии
- `crates/krab-api/src/spdy.rs` (новый) — сервер SPDY/3.1: фреймы SYN_STREAM/SYN_REPLY/DATA/RST/PING/GOAWAY, сжатие заголовков zlib-потоком со словарём SPDY (отправка stored-блоками, приём primed raw-inflate с разбором FDICT/DICTID), юнит-тесты на duplex.
- `crates/krab-api/src/spdy_dict.rs` (новый, сгенерирован) — словарь, побайтово равный dictionary.go из moby/spdystream: 1423 байта, adler32 `0xe3c6a7c2` (тест сверяет).
- `crates/krab-api/src/stream.rs` (новый) — обработчики exec/attach/portforward: разбор query (повторяющиеся `command`, `ports`), ответ 101 с `X-Stream-Protocol-Version` (exec/attach — `v4.channel.k8s.io`, PF — `portforward.k8s.io`), SPDY-сессия поверх `hyper::upgrade` (`TokioIo<Upgraded>`), SYN_REPLY каждый поток, помпаж stdin/stdout/stderr между docker-exec и SPDY, resize JSON → `exec_resize`, error-stream с metav1.Status (Success / Failure+NonZeroExitCode+cause=exit code), PF: пара error+data на requestid, TCP-dial на podIP:port, FIN error при успехе, текст ошибки + RST data при отказе. Attach отвечает NotImplemented в error-stream.
- `crates/krab-api/src/lib.rs` — `mod stream;`; `serve_conn` переведён на `serve_connection_with_upgrades`; в `resource()` хук: GET/POST + subresource exec/attach/portforward + Upgrade → `stream::handle` (до основного match, тело не читается).
- `crates/krab-api/src/registry.rs` — у pods subresources += exec/attach/portforward; sub_verbs: exec/portforward → create+get, attach → get.
- `Cargo.toml` (workspace) и `crates/krab-api/Cargo.toml` — добавлен flate2.

До этой сессии (тоже не закоммичено, из прошлых сессий): интеграция бинаря (serve TLS+auth, kubeconfig, токены, восстановление после kill -9), exec-обвязка в krab-runtime (`ExecOpts`/`ExecHandle`, docker `exec_stream`/`exec_resize`/`exec_exit_code`, hijack).

### Состояние сборки после последних правок
- `cargo check -p krab-api` — чисто.
- `cargo clippy --workspace --all-targets -- -D warnings` — чисто (прогон после последних правок stream.rs).
- `cargo fmt --check` — чисто (проверено при остановке).
- `cargo test -p krab-api spdy::` — 4 теста прошли (roundtrip заголовков через словарь, сверка adler32 со словарём Go, отказ чужому zlib, roundtrip кадров поверх duplex).
- `cargo test --workspace` после интеграции stream.rs — НЕ запускался (прогон прерван на остановке). Предыдущий зелёный baseline всего workspace — до начала SPDY: /tmp/cargo-test-full.out, /tmp/clippy.out.
- Ни один exec/port-forward через настоящий kubectl не проверялся.

### Не завершено по exec/port-forward
- E2E с реальным kubectl: `kubectl exec -it -- sh`, exec с stdin/stdout редиректами, `kubectl port-forward` — ни разу не запускались.
- Механика hyper upgrade проверена только чтением исходников hyper 1.13 / hyper-util 0.1.21 (101 без тела, `with_upgrades` → `pending.fulfill`, `TokioIo<Upgraded>` даёт tokio-трейты) — живьём не подтверждено.
- WebStreams exec v5 / PF v4 не реализованы; расчёт, что kubectl 1.33.4 после отказа WS упадёт на SPDY, не проверена на этом клиенте.
- Resize (JSON width/height) — поток сменён на потоговый Deserializer, не проверялся.
- Паутина закрытий (FIN/RST/GoAway) против moby spdystream местами прикрывалась по логике исходников, живых подтверждений нет.

### Точный следующий шаг
1. `cargo test --workspace` (первое — подтвердить, что интеграция stream.rs не сломала остальное).
2. Поднять Docker Desktop (или идти на Linux-стенд, podIP с Mac не диалится), собрать бинарь по docs/DEV.md, `krab serve`, создать под и вручную проверить `kubectl exec -it <pod> -- sh` и `kubectl port-forward` сначала Mac kubectl 1.30.5, затем на remote-work kubectl 1.33.4. SPDY-несостыковки триажить по референсам в /tmp/spdyref.

### Команды для 45 compat и RSS
- Compat (45 проверок): `tests/compat/run.sh <server-url|kubeconfig> [label]` (переменные COMPAT_IMAGE/COMPAT_IMAGE2, images nginx:1.27/1.26-alpine по умолчанию). Зависят от exec: exec-command, pod-env-resolved, volume-configmap.
- Сборка для стенда (musl, с remote-work): см. docs/DEV.md строка 16 (docker-контейнер rust:alpine, target-musl/release/krab).
- RSS: `bench/rss.sh /path/to/krab [pods=20] [port=16443]` (BENCH_IMAGE=busybox:1.37), 5 повторов медианой, цели ≤40 MB idle / ≤60 MB на 20 подах; цифры писать в bench/RESULTS.md.

### Состояние стендов и временных артефактов
- Mac: Docker Desktop в этой сессии не поднимался. После остановки сессии отдельно завершены оставшиеся локальный krab на порту 16443 и зависший прогон `cargo test -p krab-api spdy`. При повторном полном прогоне проверь, завершаются ли все тесты и процессы.
- remote-work: в этой сессии ничего не запускалось и не менялось.
- /tmp/spdyref — копии Go-исходников (moby/spdystream, remotecommand) для триажа SPDY + dict.rs; можно удалить, словарь уже в репозитории. /tmp/cargo-test-full.out и /tmp/clippy.out — прошлые зелёные прогоны.
- Bench/стендовых контейнеров, созданных в этой сессии, нет.

---

## Готово (этап 1, MVP)
- Cargo workspace: krab-store (MemStore: ревизия, CAS-free put/delete, watch-лог с лимитом в байтах), krab-runtime (Docker по unix-сокету, cgroup v2, host), krab-api (hyper, discovery legacy, Table, watch, selectors, metrics.k8s.io, /metrics, SelfSubjectAccessReview), krab (бинарь, current_thread).
- Проверено на remote-work: kubectl get nodes/ns/pods/events, describe node/pod, logs, top nodes/pods, get -w, api-resources, label selectors.
- k9s 0.51: стартует, проходит подключение, проверки доступа и metrics, открывает вид pods; отрисовку таблицы в автотесте не подтвердил.
- CI-файл и bench/rss.sh написаны (CI не запускался: репозитория на GitHub нет).

## Поздние вехи (сессии до handoff, не закоммичено)
- Store на redb, TLS/PKI/auth (mTLS, bearer, SA-подписанты, kubeconfig), run_all контроллеров, восстановление после kill -9; чужие Docker-контейнеры read-only.
- Замеры: бинарь 1.27 MiB, idle RSS 1.8 MiB, peak 4.3 MiB; k3s на том же хосте ~387 MiB anon.
- Открытые items: CRI containerd, CNI/nftables, hickory DNS, shared localhost/ClusterIP на Docker-бэкенде, Docker events, runtime version в node.status, allocator A/B, fjall bench, systemd-бэкенд для oracle-1 (там нет Docker), Helm/Lens не верифицированы, kubectl top не работает на k3s (44/45, metrics-server отключён), редкий flake scale_up_down_and_status.

## Не сделано в этапе 1
- Aggregated discovery v2 (kubectl откатывается на legacy).
- Docker events вместо опроса раз в 2 с.
- Lease для node (kubectl describe node пишет «Failed to get lease»).
- Версия контейнерного рантайма в node.status.
- Запуск на oracle-1 и ARM; медиана из 5 замеров; mimalloc против system.
- Микробенч хранилища redb/rusqlite/fjall (нужен для ADR 0001 до этапа 2).
- Lens и Helm не проверялись (Helm нужен этап 2).

## Бэклог этапа 2
Containerd CRI, nftables Services, hickory DNS, strategic merge patch, WebStreams exec v5 / PF v4, CNI.

## Находка
На oracle-1 нет Docker, поэтому этап 1 там нельзя показать на подах. Нужен бэкенд Runtime для systemd-юнитов или containerd. Приоритет следующей итерации.

## krab agent: три красные проверки (2026-12-01)
- `status.podIP` в env, `terminationMessagePath` (файл монтируется в контейнер, до 4 КиБ в `state.terminated.message`) и причина `OOMKilled` (docker: `State.OOMKilled`, native: `oom_kill` в `memory.events` при коде 137) исправлены.
- node-checks на kubeadm 1.34.0 с нодой krab: 33 из 34, не проходит только OOMKilled (процесс получает ENOMEM вместо SIGKILL, причина не выяснена).
- Исправлен `bench/kubeadm-mixed.sh`: `NODE_CHECKS` запускался до старта ноды krab.
- `bench/agent-k3s.sh` получил режим `SOAK=секунды` (раз в минуту RSS в `$OUT.soak`, раз в 10 минут перезапуск подов). Двухчасовой прогон запущен на remote-work, результат ещё не получен.

## krab agent: к production (2026-12-01)
- Условия узла MemoryPressure (меньше 100 МиБ доступной памяти), DiskPressure (меньше 10% свободного места), PIDPressure (больше 90% потоков) считаются по факту, allocatable по памяти меньше capacity на 100 МиБ. Control plane сам ставит taint и перестаёт планировать поды.
- Eviction при MemoryPressure (`evict.rs`): один под за 30 секунд, сначала BestEffort, потом Burstable, новейший первым; Guaranteed, kube-system и `system-*` priority не трогаются. Под получает `Failed/Evicted`. Проверено только юнит-тестами выбора, живой прогон не делался.
- GC образов native: когда на диске меньше 15% свободного, удаляются неиспользуемые образы (старые первыми, моложе 10 минут не трогаются) и осиротевшие слои, до 25% свободного. Живой прогон не делался.
- Kubelet API: не больше 16 соединений с одного IP.
- ConfigMap и Secret обновляются в запущенных подах (опрос зеркал раз в 2 минуты, перезапись файлов раз в минуту, атомарная замена файла); проверка `configMap update reaches a running pod` добавлена в node-checks.
- Установка: `deploy/install.sh` скачивает релиз krab (sha256) и закреплённый youki 0.8.0 (sha256), ставит юнит. Нужен опубликованный релиз (решение владельца).
- CI: kubeadm-матрица расширена до 1.30, 1.31, 1.32, 1.33, 1.34.
- Не проверено: eviction и GC в бою, 1.31 и 1.32 (CI покажет), HA control plane, soak (идёт на remote-work).
