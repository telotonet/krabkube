# Разработка и стенд

Имя проекта подтверждено владельцем: krabkube, бинарь `krab`.

## Сборка и проверки (Mac)
```
cargo fmt --all
cargo clippy --all-targets -- -D warnings
cargo test --all
```

## Статическая сборка и стенд (remote-work, Docker, x86_64, 16 CPU)
Исходники синхронизируются в `~/krabkube-dev` на remote-work, сборка в контейнере `rust:alpine`:
```
rsync -a --exclude target --exclude target-musl --exclude .git ./ remote-work:krabkube-dev/
ssh remote-work 'cd krabkube-dev && docker run --rm -v $PWD:/src -v krab-cargo:/usr/local/cargo/registry -w /src -e CARGO_TARGET_DIR=/src/target-musl rust:alpine sh -c "apk add --no-cache musl-dev >/dev/null && cargo build --release"'
```
Бинарь: `~/krabkube-dev/target-musl/release/krab`. Запуск: `krab serve --listen 127.0.0.1:PORT`, проверки через `kubectl --server=http://127.0.0.1:PORT`.

## Правила стенда
- На remote-work уже работают чужие контейнеры (postgres, jaeger и другие). Их нельзя останавливать, удалять и менять. krab показывает их как поды только для чтения (аннотация `krab.io/source=docker`).
- Всё, что создаёт krab и тесты, имеет label `krab.io/managed=true` и имя с префиксом `krab_`. Изменять и удалять разрешено только такие контейнеры.
- После теста убрать всё своё: контейнеры, сети `krab*`, процессы krab, временные каталоги.
- Порты брать из диапазона 16400–16499, только на 127.0.0.1.
- На oracle-1 эксперименты только в `~/krab-test` и с лимитом памяти, остальное не трогать.
- Секреты и приватные ключи не печатать и не коммитить.

## native: systemd-юнит и уборка сети
SIGTERM/SIGINT krab сам удаляет netns, veth, мост и `table inet krab_<bridge>`. После kill -9 или OOM их убирает `krab net-clean` (берёт flock на `<native-root>/net/lock`, поэтому при работающем krab откажет):
```
[Service]
ExecStart=/usr/local/bin/krab serve --runtime native --native-root /var/lib/krab/native
ExecStopPost=/usr/local/bin/krab net-clean --native-root /var/lib/krab/native --native-bridge krab0
MemoryMax=300M
```

Чтобы контейнеры переживали kill -9 и OOM krab (ADR 0009), `krab net-clean` в ExecStopPost не ставить: при старте krab сам удаляет только сетевых сирот и оставляет netns, veth и правила подов с живыми контейнерами. Каждый контейнер держит процесс `krab shim`; чтобы systemd не убивал шимы вместе с krab, нужен `KillMode=process` (SIGTERM krab по-прежнему останавливает все контейнеры):
```
[Service]
ExecStart=/usr/local/bin/krab serve --runtime native --native-root /var/lib/krab/native
KillMode=process
MemoryMax=300M
```
