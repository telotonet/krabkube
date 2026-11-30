# ADR 0009: `krab shim` и усыновление контейнеров native

Статус: принято исполнителем 2026-11-30, ждёт ревью.

## Контекст
В native `youki run` был дочерним процессом krab и писал stdout/stderr в его пайпы. После kill -9 krab контейнеры теряли логи, поэтому `load()` убивал их (exit 137) и kubelet пересоздавал. Каждый `youki run` держал ~5,2 МиБ RSS на контейнер.

## Варианты
- `youki create` + `start` со stdout прямо в файл: нет CRI-формата и ротации, exit code после рестарта krab не узнать (родитель контейнера init/systemd).
- FIFO, открытый контейнером O_RDWR: логи переживают krab, но exit code всё равно теряется.
- Shim-процесс на контейнер (как containerd-shim): владеет пайпами и exit code, живёт отдельно от krab.

## Решение
`krab shim` — тот же бинарь, подкоманда до старта tokio. Shim делает fork+setsid, PR_SET_CHILD_SUBREAPER, пишет `shim.pid`, вызывает `youki create` (stdio — свои пайпы) и `youki start`, после чего youki завершается. Shim читает пайпы через poll и пишет CRI-лог с ротацией, ждёт init контейнера (waitpid как subreaper) и атомарно пишет `exit` (код и finished_at). krab ждёт shim через pidfd. При старте krab по `meta.json` + `shim.pid` (cmdline содержит `shim` и id) усыновляет живые контейнеры, по `exit` получает код завершившихся, restart_count берётся из meta. Сеть: при старте netns/veth/мост подов с живыми контейнерами сохраняются, hostPort снова занимаются, удаляются только сироты. tty-контейнеры пока идут через `youki run` внутри shim (console socket не реализован).

## Последствия
Память: вместо ~5,2 МиБ `youki run` на контейнер остаётся shim (замер в bench/RESULTS.md). SIGTERM krab по-прежнему останавливает все контейнеры и чистит сеть; переживает только аварийная остановка (kill -9, OOM). `krab net-clean` в ExecStopPost сломает сеть усыновляемых подов, его нельзя ставить, если нужна живучесть.
