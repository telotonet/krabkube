# ADR 0006: рантайм без Docker для машин вроде oracle-1

Статус: предложено, ждёт подтверждения владельца.

## Контекст
Разведка oracle-1 (только чтение, 2026-11-30): Ubuntu 24.04, x86_64, ядро 7.0, 2 vCPU, RAM 952 МиБ (доступно ~720), диск 44 ГиБ свободно, cgroup v2 с контроллерами cpu, memory, io, pids, user namespaces включены, sudo без пароля. Нет Docker, containerd, runc, crun, podman. Работают nginx (80/443) и systemd-сервис finance (Mini App на 127.0.0.1:8765), их нельзя трогать. Docker-бэкенд там не запустится, ставить Docker-демон (сотни МиБ) против цели проекта.

## Варианты
- containerd + CRI: зрелый, но демон ~50-100 МиБ и gRPC/protobuf в krab.
- Свой бэкенд поверх OCI-рантайма (youki или crun как внешний бинарь, ~1-4 МиБ): krab сам тянет образы, распаковывает слои, генерирует OCI bundle config.json, вызывает `youki create/start/kill/delete`. Демона нет, память платится только за работающие контейнеры.
- Свой рантайм на clone/unshare без runc: слишком много безопасности на себя.
- systemd-nspawn/юниты: без образов, неподходит для Kubernetes-образов.

## Решение
Бэкенд `native` в krab-runtime за существующим трейтом `Runtime`:
1. Образы: минимальный клиент Registry HTTP API v2 (hyper+rustls, уже в зависимостях), anonymous token, манифест linux/amd64 и arm64, слои gzip-tar в `~/.krab/images/<digest>`, проверка sha256.
2. Rootfs: overlayfs (lowerdir слои, upperdir на контейнер), монтирование от root.
3. Запуск: OCI bundle + youki (внешний бинарь, ставится явно владельцем), cgroup v2 путь `krab/<pod>/<container>` с memory.max/cpu.max из resources, этим же путём работает metrics.k8s.io.
4. Сеть, этап 1: у пода network namespace + veth в мост `krab0` с NAT через nftables, подам выдаются IP из 10.88.0.0/16, DNS и Services как в Docker-бэкенде (алиасы -> /etc/hosts). hostNetwork остаётся запрещён политикой.
5. Логи: stdout/stderr контейнера в файл с ротацией, kubectl logs читает файл. exec: `youki exec` с pty.
6. krab запускается от root как systemd-юнит с MemoryMax; доступ к API только на 127.0.0.1.

## Проверка
Только на oracle-1 в `~/krab-test` с `systemd-run -p MemoryMax=...`, порты и подсеть не пересекаются с nginx и finance. Критерий: Deployment nginx на 2 реплики, kubectl logs/exec/port-forward/top, RSS krab с подами меньше 12 МиБ, суммарное потребление свободной памяти на хосте записано в bench/RESULTS.md.

## Не решено
Нужно разрешение владельца скачать youki (static musl release) на oracle-1. Nftables против iptables на ядре 7.0 проверить при реализации. Rootless-режим оставлен на потом.
