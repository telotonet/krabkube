# ADR 0010: MacBook как клиент кластера, не как worker

Статус: предложено 2026-12-01 по итогам замеров, ждёт подтверждения владельца.

## Контекст
ADR 0008 предполагает агентов на oracle-1 и MacBook. Ядро агента (netns, nft, WireGuard, youki, cgroup v2) работает только в Linux, поэтому на macOS нужна Linux VM (Colima/Lima, vz). Нужно решить: ставить ли worker на Mac или оставить Mac клиентом (kubectl, k9s, Lens).

## Замеры (MacBook arm64, 16 ГиБ, macOS 15.7, Colima 0.10.3, vmType vz, Ubuntu aarch64)
| Что | Значение |
|---|---|
| Гость в простое без Docker (1 CPU, 1 ГиБ) | 186 МиБ used (из них lima-guestagent 44 МиБ), 770 МиБ available |
| То же с dockerd и containerd | 217 МиБ used (+31) |
| Хост: процесс `com.apple.Virtualization.VirtualMachine`, простой | 123-128 МиБ RSS |
| Хост: тот же процесс после сборки Rust, pull образов и теста с k3s (VM 3 ГиБ) | 1016 МиБ RSS |
| `krab agent` в этой VM (aarch64 musl, Docker-бэкенд, k3s 1.34 в контейнере, 3 прогона) | idle 4,9 МиБ, 20 подов 6,5 МиБ (HWM 6,8) |

Вывод по памяти: сам агент (5-7 МиБ) пренебрежим, стоимость определяет VM. Хост-RSS VZ-процесса растёт до объёма реально затронутой гостем памяти и не возвращается (page cache гостя, нет balloon), поэтому разумная оценка стоимости worker на Mac: настроенный объём VM (минимум 1 ГиБ), а не 300 МиБ простоя. Для сравнения: kubelet+containerd+kube-proxy на самом Mac невозможны, а worker в VM съедает больше памяти, чем весь выигрыш от `krab agent`.

## Сетевые ограничения
- Control plane ходит к ноде сам (kubelet API 10250 для logs/exec/top/port-forward, при агрегированных API ещё к pod-сети). VM Colima/Lima за NAT ноутбука: apiserver в облаке или на другой машине её не достанет, `kubectl logs/exec/top` на такой ноде не работают.
- WireGuard между облачными нодами и Mac работал бы только с keepalive от Mac и публичным endpoint у облачной ноды, при смене Wi-Fi/VPN endpoint меняется.
- Решение «агент сам открывает туннель к control plane» (аналог konnectivity/remotedialer k3s) в krab не реализовано.
- Агент на ARM проверен (сборка aarch64 musl, k3s arm64, Docker-бэкенд). Не проверены: native-рантайм на ARM (нет проверенного youki aarch64), WireGuard и nft внутри Lima-VM (в Ubuntu из образа Colima есть `ip` и `nft`, `wg` нет).

## Решение
1. Mac остаётся клиентом кластера: `kubectl`, k9s, Lens. Это дешёвый и надёжный вариант.
2. Роль worker на Mac не поддерживается по умолчанию. Для разработки допускается Lima/Colima-VM с `--runtime docker` или native, минимум 1 ГиБ и 2 CPU, с мостовой сетью (`socket_vmnet`/vzNAT с маршрутом от control plane), с пониманием, что ноутбук, засыпающий и меняющий сети, будет NotReady.
3. Вернуться к вопросу, если появится туннель от агента к control plane, который уберёт требование доступности ноды извне, и если владелец подтвердит, что нужен именно Mac.

## Последствия
Документация (docs/AGENT.md) описывает только Linux. Матрица CI остаётся Linux x86_64; arm64 в CI можно добавить на `ubuntu-24.04-arm`, это отдельная задача.
