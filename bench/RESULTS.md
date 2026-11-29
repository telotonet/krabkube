# Результаты замеров

Методика: `bench/rss.sh`, `tests/compat/krab_run.sh`. Бинарь собран статикой musl в `rust:alpine`, запуск на remote-work (Ubuntu 24.04, 16 CPU, Docker). Метрика — VmRSS и VmHWM из `/proc/<pid>/status` процесса `krab`. RSS Docker-демона, которым управляет krab, не входит. Цифра k3s наоборот включает его встроенный containerd, поэтому сравнение не равно по составу: на этапе с containerd-бэкендом krab добавит рантайм в свою цифру.

## krab 0.1 (stage 2 на Docker-бэкенде)

Три прогона `bench/rss.sh` подряд, бинарь 3,65 МиБ. Сценарий: старт, Deployment из 20 реплик busybox (создаёт и запускает krab), затем 1000 запросов LIST (JSON и Table) при открытом watch. На хосте параллельно работают 45 чужих контейнеров, krab видит их как read-only поды.

| Сценарий | RSS, МиБ | Разброс по 3 прогонам |
|---|---|---|
| idle (TLS, redb, контроллеры, 45 чужих подов) | 4,1 | 4,1–4,1 |
| +20 управляемых подов | 5,3 | 5,3–5,4 |
| пик под нагрузкой (1000 запросов и watch) | 7,5 | 7,3–7,6 |
| после нагрузки (через 10 с) | 5,5 | 5,5–5,6 |

Полный набор `tests/compat/run.sh` (45 проверок, Deployment, rollout, exec, SSA, scale, cascade-delete): `VmRSS` 5,7 МиБ, `VmHWM` 6,7 МиБ.

## k3s на том же хосте

`rancher/k3s` в Docker (`--privileged --memory=3g`, отключены traefik, servicelb, metrics-server, local-storage), single node, 90 с после Ready, один системный под:

| Показатель | Значение |
|---|---|
| memory.current контейнера | 509 МиБ |
| anon (приблизительно RSS процессов) | 387 МиБ |
| file cache | 103 МиБ |

Контейнер остановлен, образ оставлен для повторных сравнений.

## Сравнение

| | krab | k3s | во сколько раз |
|---|---|---|---|
| idle | 4,1 МиБ | 387 МиБ anon | около 94× |
| 20 подов, нагрузка | 5,3–7,5 МиБ | не измерялось | |

## Совместимость

`tests/compat/run.sh`, 45 проверок настоящим kubectl 1.33.4:

| Кластер | Пройдено |
|---|---|
| k3s 1.34.1 | 44 из 45 (top pods недоступен: metrics-server отключён) |
| krab | 45 из 45 |

`tests/e2e/exec_pf.sh`: exec (stdout, stderr, код выхода, stdin, 300 КБ вывода), logs и port-forward проходят 10 из 10.

## Что не измерено

oracle-1 (1 ГБ, нет Docker, нужен другой бэкенд), ARM, mimalloc против system, k3s на 1 ГБ, RSS Docker-демона и containerd, длительные прогоны, Lens и Helm.
