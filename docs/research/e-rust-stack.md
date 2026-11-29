# (д) Rust-стек для krabkube

Дата: 2026-11-30. Версии сверены через crates.io API (max_stable_version) и context7 (/kube-rs/kube 5.2.0).
Пометка: числа по RSS/размеру бинаря ниже — ориентиры из практики, НЕ измерения на krabkube.
Все они должны быть подтверждены бенчем из раздела 8 до фиксации выбора.

## 1. Актуальные версии (crates.io, 2026-11-30)

| Крейт | Версия | Обновлён |
|---|---|---|
| tokio | 1.54.1 | 2026-10-21 |
| hyper | 1.13.0 | 2026-11-23 |
| hyper-util | 0.1.21 | 2026-09-24 |
| http-body-util | 0.1.5 | 2026-08-12 |
| axum | 0.8.9 | 2026-04-14 |
| actix-web | 4.20.0 | 2026-11-17 |
| rustls | 0.23.46 | 2026-11-12 |
| tokio-rustls | 0.26.6 | 2026-09-28 |
| rcgen | 0.14.10 | 2026-08-28 |
| serde / serde_json | 1.0.229 / 1.0.154 | 2026-07 / 2026-10 |
| simd-json | 0.19.0 | 2026-10-27 |
| sonic-rs | 0.5.12 | 2026-11-19 |
| bytes | 1.12.2 | 2026-11-17 |
| k8s-openapi | 0.29.0 (features v1_33..v1_37) | 2026-10-28 |
| kube | 5.2.0 (нормальные зависимости: k8s-openapi, kube-core) | 2026-11-24 |
| mimalloc | 0.1.52 | 2026-05-22 |
| tikv-jemallocator | 0.7.0 | 2026-05-25 |
| dhat | 0.3.3 (не обновлялся с 2024-02) | 2024-02-04 |
| tracing | 0.1.44 | 2025-12-18 |

Замечание: axum 0.8.9 не обновлялся с апреля, hyper 1.x живой. rustls-pemfile 2.2.0 заброшен (2024-09),
парсинг PEM лучше делать через rustls-pki-types (PemObject) без отдельного крейта.

## 2. Источник типов: k8s-openapi / kube-rs

Ключевой факт: kube-rs — КЛИЕНТ и контроллер-рантайм. Мы пишем СЕРВЕР, поэтому kube (client/runtime/watcher/reflector)
почти не нужен. Нужны только модели типов. Из зависимостей kube 5.2.0 видно, что тип-часть — это kube-core + k8s-openapi.

- k8s-openapi: полный набор структур всех встроенных ресурсов, один feature выбирает версию API (v1_33..v1_37).
  Плюсы: точные serde-структуры, Default, Metadata trait. Минусы: очень тяжёлая компиляция (десятки секунд
  и сотни МБ RAM на сборке только крейта), заметный вклад в размер бинаря, как только структуры реально
  (де)сериализуются (мономорфизация serde для сотен типов; порядок — единицы МБ кода, не данных).
  Предположение: линковщик выкинет неиспользуемые типы, но Deserialize/Serialize impl'ы для тех,
  что попали в handlers, остаются.
- kube-core: ObjectMeta, DynamicObject, TypeMeta, ApiResource, Status, ListMeta, PartialObjectMeta, discovery-типы.
  Лёгкая по сравнению с k8s-openapi, но тянет её.
- Кубовые документы (watcher::Config): page_size по умолчанию 500, streaming_lists (K8s 1.27+) и reflector
  с PartialObjectMeta — это приёмы КЛИЕНТА; у нас те же идеи применимы на стороне сервера (см. раздел 7).
  Документация kube прямо говорит: reflector на ~2000 pod хранит сотни МБ при полных объектах.

Рекомендация (стратегия «тонкая типизация»):
1. Хранить и отдавать объекты как сырой JSON (`bytes::Bytes` / `Box<serde_json::value::RawValue>`),
   парсить только то, что нужно серверу: apiVersion, kind, metadata.{name,namespace,uid,resourceVersion,
   labels,ownerReferences,deletionTimestamp,finalizers,generation}.
2. Собственные минимальные структуры `ObjectMetaLite`, `TypeMeta`, `Status`, `ListMeta`, `WatchEvent` (~200 строк).
   Это убирает k8s-openapi из дефолтной сборки.
3. Для ресурсов, где нужна валидация/дефолты (Pod, Node, Service, Deployment-контроллер) — писать свои
   урезанные структуры только с нужными полями + `#[serde(flatten)] extra: RawValue` или патч поверх JSON
   (json-patch/merge-patch реализуются над serde_json::Value точечно).
4. k8s-openapi подключать опционально (feature `typed`, версия v1_37 или самая старая, нужная клиентам),
   использовать как dev-dependency для conformance-тестов: сериализуем наши ответы в k8s-openapi структуры и проверяем,
   что они разбираются. Это даёт совместимость без цены в рантайм-бинаре.
5. Генерация своих типов из OpenAPI только для нужных ресурсов — имеет смысл лишь если набор ресурсов
   стабилен и мал (пункты 2–3 дешевле в поддержке). Решение отложить до замера: если k8s-openapi под
   нужные 10–15 типов не даст прироста бинаря >2–3 МБ и RSS >1–2 МБ, не генерировать.
6. kube-rs НЕ тянуть в сервер. Использовать его только в тестах/интеграции как клиент-проверку совместимости.

## 3. JSON: serde_json vs simd-json vs sonic-rs

- serde_json: baseline, нулевые сюрпризы, `RawValue` для passthrough, `from_slice` на `&[u8]`
  с `#[serde(borrow)]` даёт zero-copy строк. Стабильный и самый маленький по коду.
- simd-json 0.19: быстрее на больших документах, но требует мутабельный буфер (парсит на месте), делает
  дополнительные внутренние аллокации/выравнивание, раздувает бинарь, на ARM/без AVX2 выигрыш мал.
- sonic-rs 0.5.12: быстрый, умеет lazy-значения (аналог RawValue), но 0.x и сильнее завязан на SIMD/unsafe.
- Вывод: на 1 ГБ и RSS в десятки МБ узкое место — не скорость парсинга, а количество одновременно живущих
  копий документа. Выбор: serde_json + RawValue/Bytes passthrough. SIMD-парсеры рассматривать только
  если профиль покажет CPU-bound на больших LIST/PUT. Не принимать «быстрее» как довод без замера на нашем корпусе.
- Пиковая память при десериализации в typed-структуру: ~2–5x размера JSON; в `serde_json::Value` — ещё больше
  (BTreeMap/String на каждый узел). Поэтому `Value` использовать только локально и коротко.
- YAML (kubectl может слать YAML через `kubectl apply`? Нет: kubectl конвертирует в JSON/protobuf сам).
  serde_yaml архивирован, serde_yaml_ng 0.10.0 не обновлялся с 2024-05: YAML-входов в API избегать.
- Protobuf (application/vnd.kubernetes.protobuf): kubectl и клиенты могут его запрашивать; на старте
  отвечать только JSON (kubectl по Accept падает на JSON). prost добавит код/зависимости — отдельное решение.

## 4. HTTP-сервер: hyper vs axum vs actix

- actix-web 4.20: свой рантайм-слой на actix-rt (tokio), по умолчанию воркеров = числу CPU, у каждого свой
  Arc/буферы; больше кода и зависимостей, выше idle RSS (оценка: +несколько МБ на воркер). Не подходит для цели.
- axum 0.8.9: тонкая надстройка над hyper + tower; удобный роутинг, extractors. Цена: tower, matchit,
  тип-стирание (BoxCloneService), заметный вклад в compile time и бинарь. Idle RSS почти равен hyper.
- hyper 1.13 + hyper-util 0.1.21 + http-body-util 0.1.5: минимум зависимостей, полный контроль над
  стримингом тел (`Body` потоком), своя маршрутизация (match по сегментам пути — API k8s регулярный:
  /api/v1/namespaces/{ns}/{res}/{name}, /apis/{group}/{ver}/...). Роутер на 150–300 строк.
- Вывод: рекомендую hyper напрямую, роутер вручную. axum — запасной вариант, если разработка пойдёт медленно:
  разница в RSS незначительна, разница в бинаре ~0.5–1.5 МБ (оценка). Решить после замера скелета обеих версий.
- hyper features: `http1`, `http2`, `server`. HTTP/2 нужен (kubectl/client-go предпочитают h2 и держат watch
  по нему); h2 увеличивает буферы — выставить `max_concurrent_streams`, `initial_stream_window_size`,
  `max_frame_size`, `max_send_buf_size`, `max_header_list_size` явно (по умолчанию окна 64 КБ на stream,
  а watch-соединений много).

## 5. TLS: rustls vs openssl

- openssl: динамическая зависимость от libssl (мешает статике musl; vendored собирает C-код), растёт RSS и
  бинарь, CVE-цикл системный.
- rustls 0.23.46: чистый Rust. Выбрать крипто-провайдер явно: по умолчанию aws-lc-rs (C + asm, крупнее,
  сложная кросс-сборка под musl/ARM, +1–3 МБ бинаря), альтернатива — `ring` (меньше, проще под musl)
  или rustls-rustcrypto (экспериментальный). Для krabkube: `default-features = false, features = ["ring","std","tls12"]`
  (проверить, что `tls12` нужен; если клиенты все с TLS 1.3 — отключить).
- tokio-rustls 0.26.6 как обвязка. Сертификаты: rcgen 0.14.10 (самоподписанный CA/серверный/клиентский для
  kubeconfig) — тоже с ring-бэкендом; можно вынести генерацию в отдельный subcommand/feature, чтобы не жить в рантайме.
- ALPN: h2, http/1.1. Сессионные кэши TLS ограничить (`ServerConfig::session_storage` — небольшой
  ServerSessionMemoryCache, по умолчанию 256 записей, оставить маленьким).
- Клиентские сертификаты (x509 auth kubectl): нужен `WebPkiClientVerifier`; webpki-roots не тянуть.

## 6. Рантайм tokio и аллокатор

### tokio
- `current_thread` (`Builder::new_current_thread()`): один поток, нет worker-стеков/пула (каждый поток ≈ 8 МБ
  виртуального, реально ~100–200 КБ RSS + arena аллокатора на поток), нет cross-thread синхронизации.
  Для 1 ГБ RAM и 1–2 CPU это лучший baseline по RSS. Требование: никакой блокирующей работы в рантайме;
  диск/fsync выносить на `spawn_blocking` (отдельный пул ограничить `max_blocking_threads(2..4)`) или
  отдельный поток записи.
- multi_thread с `worker_threads(2)`: если замеры latency на kubectl apply/list покажут головную блокировку.
- Рекомендация: стартовать с current_thread + один выделенный поток для storage fsync, переключатель по env для сравнения.
- Features tokio: `rt`, `net`, `time`, `sync`, `io-util`, `macros`, (`signal`, `fs` — по необходимости). Не включать `full`.

### аллокатор (оценка на основе общих свойств, подтвердить замером)
| Аллокатор | RSS на idle | Фрагментация / возврат памяти ОС | Прочее |
|---|---|---|---|
| glibc malloc (system) | средний | per-thread arenas раздувают RSS при multi_thread; `MALLOC_ARENA_MAX=1` и `malloc_trim` помогают | дефолт на gnu |
| musl malloc | низкий idle | очень медленный в многопоточке (глобальный лок), фрагментация заметная; в current_thread терпим | дефолт для статики musl |
| mimalloc 0.1.52 | низкий–средний | хорошо возвращает память (`MIMALLOC_PURGE_DELAY`, `MIMALLOC_ARENA_EAGER_COMMIT=0`), компактный | +~100–200 КБ бинаря, компилирует C |
| tikv-jemallocator 0.7.0 | средний (метаданные) | лучший контроль (`dirty_decay_ms`, `muzzy_decay_ms`, `background_thread`), профилирование heap | крупнее бинарь, сложнее под musl |

- Рекомендация: baseline = system (musl) в current_thread; кандидат №1 mimalloc с настройкой purge; кандидат №2 jemalloc с
  `dirty_decay_ms:1000,muzzy_decay_ms:0`. Выбирать по метрикам из раздела 8 (RSS после нагрузки и после её окончания,
  а не только idle). Известный компромисс: mimalloc/jemalloc выигрывают на пиках и возвращают память, musl malloc проигрывает
  по скорости; но для current_thread и малых объектов разница может быть малой.
- Не использовать несколько аллокаторов в одном процессе. Фиксировать через `#[global_allocator]` под cargo feature.

## 7. Профиль сборки и статика

```toml
[profile.release]
opt-level = "s"        # сравнить с "z" и 3 на размер и RSS; "z" иногда медленнее >10% на JSON
lto = "fat"            # (или "thin" если сборка слишком долгая)
codegen-units = 1
panic = "abort"        # меньше unwinding-таблиц; учесть: паника задачи убьёт процесс — нужен supervisor/restart
strip = "symbols"
debug = 0
overflow-checks = false
```
- Таргет: `x86_64-unknown-linux-musl` / `aarch64-unknown-linux-musl`, статика, один бинарь, образ `scratch`.
  Для TLS нужен ring-бэкенд (musl-gcc) или aws-lc-rs c musl (сложнее). Для malloc-замеров собирать и glibc-вариант.
- `-C target-cpu` не ставить generic (портативность); `-Zbuild-std` с `panic_immediate_abort` — опционально на nightly (до −20% бинаря) — вне MVP.
- Размер бинаря: цель <= 8–10 МБ без k8s-openapi (оценка; зафиксировать после скелета). Следить `cargo bloat --release --crates`
  и `cargo tree -d` (дубликаты версий), `cargo-udeps`.
- Избегать: `anyhow` не страшен, но `eyre`/`color-eyre`, `reqwest`, `clap` с derive (использовать `lexopt`/`pico-args`),
  `regex` (тянет Unicode-таблицы; если нужен — `regex-lite`), `chrono` (тянет много; хватит `time` с минимальными features
  или RFC3339 вручную), `tracing-subscriber` с `env-filter` (тянет regex) — вместо него `log` + простой логгер или `tracing-subscriber` без `env-filter`.
  `uuid` — ограничить features (`v4`, без `serde` если не нужен), `rand` — `fastrand`/`getrandom`.
- Включать в `Cargo.toml` `default-features = false` для всего: serde (`derive`, `std`), serde_json (`std`, `raw_value`), bytes, tokio, hyper.

## 8. Паттерны экономии RAM
1. Объект = `Bytes` (refcount, срез без копии): хранить сериализованный JSON один раз, раздавать клиентам/watch-подписчикам
   клонированием `Bytes`, а не повторной сериализацией. В ответах на watch отправлять `{"type":..,"object":<raw>}` склейкой байтов.
2. LIST стримить: тело ответа — поток чанков (`Body`/`Stream`), не собирать `Vec<u8>` на весь список; ограничивать
   `limit`/`continue` (пагинация как у kube, дефолт page_size 500 → у нас меньше, например 100–500). Streaming list (`sendInitialEvents`)
   — реализовать, он как раз уменьшает пик памяти клиента.
3. Watch-кэш (watch cache) ограничить: кольцевой буфер последних N событий (N=512–1024, и по суммарным байтам, не только по числу),
   хранить `Bytes` + resourceVersion; при выходе клиента за окно — 410 Gone (как в k8s), клиент делает relist.
4. Ограничить число одновременных watch и размер очереди на подписчика (bounded channel; медленного отключать, а не накапливать).
5. Лимиты: размер тела запроса (по умолчанию k8s 3 МБ), глубина JSON (`serde_json` recursion limit 128 по умолчанию — оставить),
   число соединений (семафор), размер заголовков.
6. Индексы: хранить только то, что нужно для selector/ownerRef (имя, ns, labels как `Arc<str>`/интернированные строки,
   `SmallVec`/`compact_str`), не дублировать документ в нескольких структурах.
7. Не клонировать `serde_json::Value`; для patch — парсить в Value, применять, сериализовать обратно, сразу дропать.
8. Периодически возвращать память ОС: для glibc — `malloc_trim(0)` по таймеру, для mimalloc — `mi_collect`/purge, для jemalloc — decay.
9. Стеки задач: избегать глубоких async-стеков и больших futures на стеке (`Box::pin` для крупных), `RUST_MIN_STACK` для spawn_blocking потоков.
10. Логи: уровень info, без форматирования тел объектов.

## 9. Как замерять RSS воспроизводимо

Метрики (читать из /proc, Linux; на macOS не репрезентативно — замеры только в Linux VM/контейнере, например `ssh remote-work`):
- `VmRSS`, `VmHWM` (пик), `RssAnon`, `RssFile`, `RssShmem` из `/proc/<pid>/status`;
- `Pss`, `Pss_Anon`, `Private_Dirty` из `/proc/<pid>/smaps_rollup` (PSS — честнее RSS при общих страницах);
- число потоков (`Threads:`), открытые fd.

Скрипт (идея, `scripts/rss.sh <pid> [интервал] [секунды]`):
```sh
pid=$1; i=${2:-1}; n=${3:-60}
echo "t,VmRSS_kB,VmHWM_kB,RssAnon_kB,Pss_kB,Threads"
for t in $(seq 0 $((n/i))); do
  s=/proc/$pid/status
  rss=$(awk '/^VmRSS/{print $2}' $s); hwm=$(awk '/^VmHWM/{print $2}' $s)
  anon=$(awk '/^RssAnon/{print $2}' $s); th=$(awk '/^Threads/{print $2}' $s)
  pss=$(awk '/^Pss:/{print $2}' /proc/$pid/smaps_rollup)
  echo "$((t*i)),$rss,$hwm,$anon,$pss,$th"; sleep $i
done
```
Протокол прогона (одинаковый для всех вариантов):
1. Чистый запуск в контейнере с `--memory=256m --cpus=1`, фиксированная версия бинаря, без трассировки.
2. Фазы: (a) idle 60 с после старта; (b) наполнение: создать N объектов (N=1k/10k, Pod/ConfigMap по ~2–5 КБ); (c) 20 watch-клиентов + 5 rps списков;
   (d) стоп нагрузки, ждать 120 с — смотреть, вернулась ли память (разница VmRSS(d) − VmRSS(a) = «хвост»/фрагментация).
3. Запись CSV (VmRSS, VmHWM, RssAnon, Pss) на каждой фазе; по 5 повторов, брать медиану; хранить в `bench/results/`.
4. Профилирование куч: `heaptrack` (Linux, без перекомпиляции, видит peak и аллокации по стекам), `dhat` 0.3.3 (`dhat::Alloc` как
   global_allocator, в отдельном feature `dhat-heap`; даёт total/peak bytes, но замедляет и не показывает RSS аллокатора), `valgrind --tool=massif` для сверки.
   `MALLOC_CONF=prof:true` для jemalloc; `MIMALLOC_SHOW_STATS=1` для mimalloc.
5. Сравнение бинарей: `ls -l`, `size`, `cargo bloat`; compile time — `cargo build --release --timings`, `hyperfine` для холодных/тёплых сборок.

Baseline (что взять как точки сравнения):
- Нижняя граница: пустой `tokio current_thread` + hyper hello на musl, system malloc: ожидаемо единицы МБ RSS (оценка 2–5 МБ) — то есть «пол» для цели.
- Референс по классу: k3s server (десятки–сотни МБ, полноценный Go control plane), k0s/kine; для «лёгкого API-сервера»
  — sqlite/kine-вариант k3s. Это ориентиры, не обещания: у k3s RSS idle в районе нескольких сотен МБ (оценка, проверить на своей машине).
- Внутренний baseline №1: скелет hyper + serde_json (RawValue) + rustls(ring) + in-memory map, пустой кластер — должен лежать в «десятках МБ».
  Внутренний baseline №2: те же + 10k объектов.

## 10. Итоговый список рекомендаций (крейты и версии)

| Назначение | Выбор | Версия | Примечание |
|---|---|---|---|
| Async рантайм | tokio (rt, net, time, sync, io-util, macros, signal) | 1.54.1 | current_thread по умолчанию |
| HTTP | hyper + hyper-util + http-body-util | 1.13.0 / 0.1.21 / 0.1.5 | h1+h2, свой роутер; axum 0.8.9 — запасной |
| TLS | rustls (ring, без aws-lc-rs) + tokio-rustls | 0.23.46 / 0.26.6 | + rustls-pki-types для PEM |
| Серты | rcgen | 0.14.10 | за feature/subcommand |
| JSON | serde + serde_json (raw_value) | 1.0.229 / 1.0.154 | simd-json/sonic-rs только после профиля |
| Байты | bytes | 1.12.2 | Bytes как формат объекта в памяти |
| Типы k8s | свои «lite»-структуры; k8s-openapi как опциональный/dev | 0.29.0 (v1_37) | kube-rs 5.2.0 не в сервер, только в тестах |
| Аллокатор | musl system → кандидаты mimalloc / tikv-jemallocator | 0.1.52 / 0.7.0 | решает бенч |
| Логи | tracing 0.1.44 (без env-filter) или log | — | минимум features |
| CLI | lexopt / pico-args | по crates.io на момент добавления | без clap |
| Профайлинг | dhat (dev), heaptrack, cargo-bloat | 0.3.3 | dhat давно не обновлялся |
| Сборка | musl static, opt-level s, lto fat, panic=abort, strip | — | см. раздел 7 |

Открытые вопросы к замеру: (1) opt-level s vs z vs 3 на размер/RSS/latency; (2) аллокатор после нагрузки (хвост RSS);
(3) стоимость k8s-openapi под нужные ресурсы в бинаре и времени сборки; (4) нужен ли protobuf-ответ для клиентов;
(5) axum vs чистый hyper по бинарю и RSS на скелете; (6) cost of HTTP/2 буферов при 100+ watch-соединений.
