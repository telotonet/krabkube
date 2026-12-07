# Пакет подачи в cncf/k8s-conformance — что готово и что делает только владелец

Подготовка: цикл автопилота 06.12. Актуальность правил сверена с
instructions.md/FAQ/Terms 05–06.12 (детали со ссылками — ../certification.md).

## Готово (в этом каталоге)

- `README.md` — файл подачи: полные инструкции воспроизведения (kubeadm CP + два
  воркера krab + Sonobuoy `--mode=certified-conformance`), покрывают установку без
  внешних ссылок, как требует FAQ. Язык — английский.
- `PRODUCT.yaml` — черновик: заполнены name/version/website/repo/documentation/type/
  description; поля `vendor` и `contact_email_address` помечены TBD — их берёт из
  подписанной Participation Form только владелец.
- `e2e.log` / `junit_01.xml` — не хранятся в репозитории; берутся из артефактов
  **третьего подряд зелёного полного прогона** certified-conformance на финальном
  релизном SHA: `gh run download <run-id> -n certified-conformance` →
  `bench/certified/{e2e.log,junit_01.xml,results.tar.gz}`.

## Условия, при которых пакет боевой (критерии 1/4/8 из TASKS.md)

1. Релиз v0.2.10 опубликован (T44) и `version:` в PRODUCT.yaml ему равен.
2. Три зелёных полных прогона подряд на этом релизном SHA (certified-conformance.yml,
   dispatch без focus). e2e.log/junit — из последнего.
3. Нет открытых P0–P2 и красных workflow.
4. README.md/PRODUCT.yaml перечитаны против фактического флага-состава прогона
   (bench/kubeadm-certified.sh) — сверяются автоматически при изменении стенда.

В старом образе воркера отсутствовал `journalctl`, поэтому штатный плагин
`systemd-logs` завершался со статусом failed на нодах-воркерах (артефакты
прежних прогонов). В новом образе утилита установлена, и в
диагностическом прогоне плагин завершился на всех трёх нодах. Журналы воркеров
пусты, вывод агента доступен в логах Docker. Для подачи из архива нужны
`e2e.log` и `junit_01.xml`.
[Диагностический прогон 47683312290](https://github.com/telotonet/krabkube/actions/runs/47683312290).

## Шаги, которые делает только владелец (агент не делает)

1. Подписать Participation Form (один продукт — одна форма):
   https://github.com/cncf/k8s-conformance/blob/master/participation-form/Certified_Kubernetes_Form.md
   — DocuSign или PDF на conformance@cncf.io. От имени юрлица либо как физлицо для
   community-дистрибутива (тогда `vendor:` = ваше имя, взнос не требуется).
2. Решить: имя продукта в подаче (`krab` — черновик; смена имени — только владелец),
   `vendor`, `contact_email_address`.
3. PR (после того как агент соберёт артефакты третьего зелёного прогона):
   - форк cncf/k8s-conformance; каталог `v1.37/krab/` ровно с 4 файлами:
     `README.md`, `e2e.log`, `junit_01.xml`, `PRODUCT.yaml`; лишних файлов нет;
   - ровно один (squashed) коммит;
   - заголовок PR: `Conformance results for v1.37/krab`;
   - бот (verify-conformance) проверит 15 пунктов; человек-ревьюер CNCF сверит форму
     и смержит. Молчание >3 рабочих дней — письмо на conformance@cncf.io.
4. Альтернатива до публичного анонса: private review — zip тех же 4 файлов на
   conformance@cncf.io (instructions.md «Amendment for Private Review»).
5. Результаты годны 90 дней до первого публичного использования mark; пересертификация
   минимум раз в год на новых минор-версиях.

Сборку каталога и все прогоны агент делает сам; владельцу остаётся форма, два поля в
PRODUCT.yaml и кнопки fork/PR.
