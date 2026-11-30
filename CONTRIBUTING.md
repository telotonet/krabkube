# Вклад в проект

## Сборка и проверка

Локально перед отправкой изменений обязательно:

```sh
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test --all
cargo build --release --target x86_64-unknown-linux-musl
```

Статический musl-бинарь собирается на Linux (на macOS — через Docker-контейнер
`rust:alpine`, см. docs/DEV.md). «Готово» принимается только с выводом этих
команд.

## Правила кода

- В коде без пояснительных комментариев; диффы минимальные.
- Любая регрессия RSS — баг. Цифры только из замеров `bench/`, не из оценок;
  результаты замеров — в `bench/RESULTS.md`.
- Тесты и CI-конфиг без отдельного ревью не ослаблять.
- Развилки в архитектуре оформлять как ADR в `docs/adr/`; принятые ADR не
  править, а заменять новым.
- Коммиты с ID задачи Jira в начале заголовка, если задача есть.

## Проверка совместимости

```sh
tests/compat/run.sh <server-url|kubeconfig> [label]
```

45 реальных сценариев kubectl 1.33.4 (apply, ConfigMap/Secret, rollout,
scale, патчи, server-side apply, exec, logs, events, top, watch, selectors,
Service DNS, удаление). Образы сценариев: `COMPAT_IMAGE`/`COMPAT_IMAGE2`
(по умолчанию nginx:1.27-alpine и nginx:1.26-alpine). Отдельно exec и
port-forward по SPDY: `tests/e2e/exec_pf.sh`.

## Замеры RSS

```sh
bench/rss.sh /path/to/krab [pods=20] [port=16443]
```

Запускает `krab` под нагрузкой из N подов и считает RSS процесса (нужен
Linux; образ замера: `BENCH_IMAGE`, по умолчанию busybox:1.37). Цели по
памяти и прошлые цифры — в `bench/RESULTS.md`, формат отчёта — такой же.

## Уязвимости

Не заводить публичный issue. Сообщить через приватный
[GitHub Security Advisory](https://github.com/telotonet/krabkube/security/advisories/new)
(кнопка «Report a vulnerability»). Токены, ключи и конфигурации стендов к
сообщению не прикладывать.
