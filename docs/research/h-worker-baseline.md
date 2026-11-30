# H. Базовая линия worker-части k3s

Дата: 2026-11-30. Нужна как точка отсчёта для `krab agent` (ADR 0008): сколько памяти занимает нода настоящего Kubernetes без control plane.

## Стенд и методика
- remote-work (Ubuntu 24.04, ядро 7.0, cgroup v2, Docker 29.4.1, 16 CPU, хост нагружен чужими контейнерами). Машина только стенд разработки.
- `rancher/k3s:latest` = v1.34.1+k3s1, containerd 2.1.4-k3s2.
- Server: контейнер `krab-k3s-server`, `--disable=traefik,servicelb,metrics-server,local-storage,coredns --disable-agent` (без kubelet, в замер не входит). Порт 127.0.0.1:16401.
- Agent: отдельный контейнер `krab-k3s-agent` (`--privileged`, свой cgroup namespace), `k3s agent`. Внутри него работают kubelet, kube-proxy и flannel (все три в одном процессе k3s) и встроенный containerd.
- Нагрузка: Deployment busybox:1.37 `sleep 3600` (0, 5, 20 реплик, наращивание в одном прогоне), после Ready пауза 60 с, затем замер.
- Метрики: `memory.current` и `memory.stat` cgroup контейнера агента; `RssAnon` каждого процесса из `/proc/<pid>/status` по всем cgroup внутри контейнера. Медиана из 3 независимых прогонов (агент каждый раз новый контейнер, новая нода). Скрипты: `bench/k3s-worker.sh`, `bench/k3s-worker-sample.py`, сырые данные `bench/k3s-worker-samples.jsonl`.
- RSS (VmRSS) для k3s завышен: бинарь 200 МиБ отображён в память, у `exe` VmRSS 165 МиБ при anon 40 МиБ. Поэтому сравнивать надо по `RssAnon` и `memory.current`.

## Процессы агента
| comm | что это |
|---|---|
| `k3s` | супервизор агента (запускает остальное) |
| `exe` | перезапущенный бинарь k3s: kubelet + kube-proxy + flannel + прокси к apiserver |
| `containerd` | рантайм контейнеров |
| `containerd-shim` | по одному на под |
| `pause` | sandbox пода, по одному на под |

## Результат (медиана из 3, МиБ)
| Показатель | 0 подов | 5 подов | 20 подов |
|---|---|---|---|
| memory.current контейнера | 94,4 | 158,1 | 267,5 |
| anon контейнера | 86,6 | 126,2 | 204,1 |
| file cache | 1,9 | 16,8 | 22,5 |
| slab (ядро) | 2,3 | 7,9 | 23,2 |
| RssAnon `k3s` + `exe` (kubelet, kube-proxy, flannel) | 61,3 | 66,9 | 73,2 |
| RssAnon `containerd` | 25,3 | 38,8 | 48,4 |
| **worker без shim (k3s+exe+containerd)** | **86,6** | **105,3** | **121,4** |
| RssAnon `containerd-shim` (сумма) | 0 | 20,1 | 79,4 |
| RssAnon `pause` + `sleep` (сумма) | 0 | 0,6 | 2,5 |

Разброс memory.current по трём прогонам: 93,5–96,0 / 153,7–159,7 / 261,6–267,9.

## Как сравнивать с krab agent
- Равный состав: агент krab-а = kubelet-часть + (kube-proxy позже) + клиент образов. Поэтому честная база для сравнения — строка «worker без shim» (kubelet+kube-proxy+flannel+containerd): 87 МиБ idle, 121 МиБ на 20 подах (anon), либо memory.current 94 и 268 МиБ с кешем и ядром.
- shim (4 МиБ на под) соответствует `youki run` бэкенда native (около 5,2 МиБ на контейнер, ADR 0006), поэтому в цифру агента krab они не входят, как и в бюджет ADR 0008 (idle до 10 МиБ, до 15 с 20 подами «без youki/контейнеров»).
- Бюджет krab agent 10 МиБ против 87 МиБ = около 9 раз меньше на idle.

## Что не измерено
- k3s agent на машине с 1 ГБ, ARM, kubeadm-вариант (kubelet + containerd + kube-proxy отдельными процессами).
- Нагрузка сверх 20 подов, пробы, тома, длинные прогоны.
- Первый полный прогон (до исправления классификатора `exe`, memory.current 0 подов: 112,7 / 93,9 / 100,4) в расчёт не взят и заменён вторым; аномальный 112,7 вероятно от прогрева файлового кеша.
