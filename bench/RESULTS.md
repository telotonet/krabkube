# Результаты замеров

Методика: `bench/rss.sh`, `tests/compat/krab_run.sh`. Бинарь собран статикой musl в `rust:alpine`, запуск на remote-work (Ubuntu 24.04, 16 CPU, Docker). Метрика — VmRSS и VmHWM из `/proc/<pid>/status` процесса `krab`. RSS Docker-демона, которым управляет krab, не входит. Цифра k3s наоборот включает его встроенный containerd, поэтому сравнение не равно по составу: на этапе с containerd-бэкендом krab добавит рантайм в свою цифру.

## krab 0.1 (stage 2 на Docker-бэкенде, после исправлений по security-ревью)

До исправлений (panic=abort): idle 4,1, с 20 подами 5,3, пик 7,5 МиБ, бинарь 3,65 МиБ. Прирост +0,2…0,4 МиБ даёт panic=unwind: паника в обработчике запроса больше не роняет процесс.

Три прогона `bench/rss.sh` подряд, бинарь 4,28 МиБ (после исправлений безопасности и panic=unwind). Сценарий: старт, Deployment из 20 реплик busybox (создаёт и запускает krab), затем 1000 запросов LIST (JSON и Table) при открытом watch. На хосте параллельно работают 45 чужих контейнеров, krab видит их как read-only поды.

| Сценарий | RSS, МиБ | Разброс по 3 прогонам |
|---|---|---|
| idle (TLS, redb, контроллеры, 45 чужих подов) | 4,3 | 4,3–4,3 |
| +20 управляемых подов | 5,7 | 5,7–5,7 |
| пик под нагрузкой (1000 запросов и watch) | 8,0 | 7,8–8,0 |
| после нагрузки (через 10 с) | 5,9 | 5,9–5,9 |

Полный набор `tests/compat/run.sh` (45 проверок, Deployment, rollout, exec, SSA, scale, cascade-delete): `VmRSS` 5,7 МиБ, `VmHWM` 6,7 МиБ.

## k3s на том же хосте

`rancher/k3s` в Docker (`--privileged --memory=3g`, отключены traefik, servicelb, metrics-server, local-storage), single node, 90 с после Ready, один системный под:

| Показатель | Значение |
|---|---|
| memory.current контейнера | 509 МиБ |
| anon (приблизительно RSS процессов) | 387 МиБ |
| file cache | 103 МиБ |

Контейнер остановлен, образ оставлен для повторных сравнений.

## k3s worker (k3s agent отдельным контейнером), 2026-11-30

Методика и разбор по процессам: docs/research/h-worker-baseline.md. k3s v1.34.1, server без kubelet, agent в отдельном контейнере `krab-k3s-agent`, busybox sleep. Медиана из 3 прогонов, МиБ.

| Сценарий | memory.current | anon | worker anon (k3s+exe+containerd, без shim) | shim anon |
|---|---|---|---|---|
| 0 подов | 94,4 | 86,6 | 86,6 | 0 |
| 5 подов | 158,1 | 126,2 | 105,3 | 20,1 |
| 20 подов | 267,5 | 204,1 | 121,4 | 79,4 |

В состав «worker» входят kubelet, kube-proxy, flannel и containerd, в состав krab agent войдёт только kubelet-часть; сравнивать с krab agent нужно по строке «worker anon» с оговоркой о составе.

## krab agent против k3s (этап 2 ADR 0008), 2026-11-30

`krab agent --runtime docker` на remote-work, server k3s v1.34.1 в контейнере (без kubelet), kubeconfig admin. Метрика: VmRSS и VmHWM процесса `krab`, бинарь musl 5,6 МиБ (после правок по ревью). Не входят: Docker-демон, контейнеры подов. Медиана из 3 прогонов (`bench/agent-k3s.sh`, пауза 20 с после Ready).

| Сценарий | VmRSS, МиБ | VmHWM, МиБ |
|---|---|---|
| idle (нода зарегистрирована, подов нет) | 4,8 | 5,0–5,1 |
| 20 подов busybox Running | 6,2 | 6,3–6,4 |

Бюджет ADR 0008: idle до 10, 20 подов до 15 МиБ. Для сравнения worker-часть k3s: 87 МиБ anon idle и 121 МиБ на 20 подах без shim (docs/research/h-worker-baseline.md), то есть в 18 и 20 раз больше.

## krab agent с kubelet API (этап 3 ADR 0008), 2026-11-30

Те же условия (`bench/agent-k3s.sh`, медиана из 3), но агент работает под сертификатом `system:node:krab-agent-bench` (Node authorizer), включены kubelet API на 10250 (serving-сертификат получен по CSR), ConfigMap/Secret, projected токен ServiceAccount. Бинарь musl 6,1 МиБ.

| Сценарий | VmRSS, МиБ | VmHWM, МиБ |
|---|---|---|
| idle | 5,2 | 5,2–5,4 |
| 20 подов busybox Running | 6,8 | 7,2–7,4 |

Бюджет ADR 0008: idle до 10, 20 подов до 15 МиБ. Рост от этапа 2 (4,8 и 6,2): TLS-сервер kubelet API, TokenRequest.

## krab agent --runtime native на oracle-1 (1 ГБ, нет Docker), 2026-11-30

Агент на oracle-1 под `systemd-run` (MemoryMax=300M), каталог `~/krab-test/agent`, мост krab1 (10.89.0.0/16), youki. k3s server (без kubelet) в контейнере на remote-work, связь через два SSH-туннеля (поэтому запросы к apiserver медленные, около секунды на запрос). kubelet API выключен (`--kubelet-listen off`), один замер (не медиана).

| Сценарий | VmRSS, МиБ | VmHWM, МиБ |
|---|---|---|
| idle (нода Ready) | 5,1 | 5,1 |
| 2 пода busybox | 5,7 | 6,2 |
| 20 подов Running | 6,8 | 8,2 |

Память самих контейнеров и youki не входит. Поды получили IP 10.89.0.x, Deployment на 20 реплик дошёл до 20 Running.

## krab agent: join и kubectl top (этап 5, п.1-2), 2026-12-01

`bench/cluster-net.sh` на Linux x86_64, k3s 1.34.1, два агента native, RSS процесса агента (VmRSS, один прогон):

| Режим | idle | в сетевых проверках, node-a / node-b | после kubectl top, node-a / node-b |
|---|---|---|---|
| `JOIN=1` (bootstrap-токен, без admin-kubeconfig) | 5,9 МиБ | 6,8 / 6,5 МиБ | не измерялось |
| `TOP=1` (metrics-server v0.8.0 в кластере) | 5,9 МиБ | 6,7 / 6,3 МиБ | 7,0 / 6,4 МиБ |

Бюджет ADR 0008 (idle до 10, до 15 с 20 подами) выполнен. На ноде с metrics-server RSS агента растёт примерно на 0,3 МиБ (TLS-соединения kubelet API и /metrics/resource).

## krab agent на ARM (Colima VM, aarch64), 2026-12-01

Linux VM Colima (vz, Ubuntu aarch64, 3 CPU, 3 ГиБ) на MacBook, aarch64-musl сборка, k3s 1.34 в контейнере, Docker-бэкенд, `bench/agent-k3s.sh`, медиана из 3: idle 4,9 МиБ (VmRSS), 20 подов 6,5 МиБ (HWM 6,8). Стоимость самой VM (ADR 0010): гость в простое 186 МиБ, хост-процесс VZ 123-128 МиБ в простое и около 1 ГиБ после сборки Rust и pull образов.

## Сравнение

| | krab | k3s | во сколько раз |
|---|---|---|---|
| idle | 4,3 МиБ | 387 МиБ anon | около 90× |
| 20 подов, нагрузка | 5,7–8,0 МиБ | не измерялось | |

## Совместимость

`tests/compat/run.sh`, 45 проверок настоящим kubectl 1.33.4:

| Кластер | Пройдено |
|---|---|
| k3s 1.34.1 | 44 из 45 (top pods недоступен: metrics-server отключён) |
| krab | 45 из 45 |

`tests/e2e/exec_pf.sh`: exec (stdout, stderr, код выхода, stdin, 300 КБ вывода), logs и port-forward проходят 10 из 10.

## Что не измерено

oracle-1 (1 ГБ, нет Docker, нужен другой бэкенд), ARM, mimalloc против system, k3s на 1 ГБ, RSS Docker-демона и containerd, длительные прогоны, Lens и Helm.

## Шифрование Secret at rest, 2026-11-30

`bench/rss.sh` на remote-work (порт 16543), бинари musl: база HEAD fce1bf4 5,39 МиБ, с шифрованием 5,42 МиБ. Три прогона каждого варианта вперемешку, медиана, МиБ (разброс в скобках). `KRAB_EXTRA` передаёт `--encryption-key-file`.

| Вариант | idle | +20 подов | пик под нагрузкой | после нагрузки |
|---|---|---|---|---|
| база | 5,1 (5,1–5,2) | 6,5 (6,5–6,6) | 8,7 (8,6–8,9) | 6,7 (6,7–6,8) |
| шифрование, без ключа | 5,2 (5,2–5,2) | 6,6 (6,5–6,6) | 8,4 (8,4–8,8) | 6,7 (6,7–6,8) |
| шифрование, с ключом | 5,2 (5,2–5,2) | 6,6 (6,5–6,6) | 8,6 (8,6–8,7) | 6,7 (6,7–6,7) |

Прирост idle +0,1 МиБ при бюджете +0,3. Idle базы выше прошлых 4,3 МиБ из-за смены хоста и числа чужих контейнеров, сравнивать только внутри таблицы. В сценарии нет Secret, расход на сами шифртексты не измерялся.

## native: shim и local-path, oracle-1, 2026-11-30

Бинари musl из одного дерева: HEAD до изменений и HEAD + усыновление (ADR 0009) + local-path. `krab serve --runtime native`, свежий data-dir, без подов, VmRSS через 30 с после старта, 3 прогона поочерёдно, `systemd-run --scope -p MemoryMax=300M`.

| Сборка | VmRSS, МиБ | Разброс |
|---|---|---|
| до изменений | 5,0 | 5,00–5,02 |
| усыновление + local-path | 5,27 | 5,27–5,27 |

Прирост idle +0,25 МиБ при бюджете +0,3. На каждый запущенный не-tty контейнер вместо процесса `youki run` (~5,2 МиБ RSS) теперь живёт `krab shim`: 1,5 МиБ RSS (nginx:alpine).

## krab agent, межнодовая сеть (2026-11-30)

Один прогон `bench/cluster-net.sh` на Linux x86_64 с k3s 1.34.1, двумя агентами с native-рантаймом и тремя подами. RSS процессов агентов: 6,7 МиБ на node-a (2 пода), 6,3 МиБ на node-b (1 под). Расходы shim, приложений и ядра в этой цифре не учтены.

Дополнительный прогон с `RSS_PODS=20` на той же конфигурации показал 6072 КиБ (5,9 МиБ) в простое и 8696 КиБ (8,5 МиБ) после rollout 20 Ready-подов на node-a. Бюджеты 10 и 15 МиБ пройдены. Это один прогон RSS процесса агента.
