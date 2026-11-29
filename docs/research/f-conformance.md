# Тема (е): CNCF Kubernetes Conformance для krabkube

Статус: research, без кода. Коммитов нет. Дата поиска: 2026-11-30.
Пометки: [подтв.] - есть в источнике, который открывался; [из поиска] - только выдача поиска; [оценка] - мой вывод.

## 1. Что это

- CNCF Certified Kubernetes Conformance Program: подтверждает, что реализация Kubernetes поддерживает требуемые API, чтобы нагрузки и инструменты переносились между инсталляциями. Более 90 сертифицированных продуктов. [подтв.] https://www.cncf.io/training/certification/software-conformance/
- Сертификация версионная: сертифицируется текущий релиз и два предыдущих. Реализация остаётся сертифицированной, пока новая версия сертифицируется хотя бы раз в год. [подтв.] https://github.com/cncf/k8s-conformance/blob/master/faq.md
- Тесты - подмножество e2e-тестов Kubernetes с тегом `[Conformance]` (через ginkgo). Набор определяет SIG Architecture. [подтв.] https://github.com/kubernetes/community/blob/master/contributors/devel/sig-architecture/conformance-tests.md

## 2. Sonobuoy и запуск

- Инструмент: Sonobuoy (ранее VMware Tanzu, сейчас sonobuoy.io). Certification-прогон:
  ```
  sonobuoy run --mode=certified-conformance
  sonobuoy status
  sonobuoy logs
  outfile=$(sonobuoy retrieve)
  mkdir ./results; tar xzf $outfile -C ./results
  sonobuoy delete
  ```
  Флаг `--mode=certified-conformance` обязателен для certification-прогонов (с K8s v1.16 / Sonobuoy v0.16). Без него часть disruptive-тестов может быть пропущена. Ручной аналог: `E2E_FOCUS=\[Conformance\]` без `E2E_SKIP`. [подтв.] https://github.com/cncf/k8s-conformance/blob/master/instructions.md
- Из результата нужны `plugins/e2e/results/global/e2e.log` и `junit_01.xml`.
- Известная проблема: Sonobuoy v0.53.0 и v0.53.1 гоняют не тот набор по умолчанию, нужен v0.53.2+. [подтв.] https://sonobuoy.io/docs/main/
- Sonobuoy docs (main) показывают `sonobuoy run --wait` без `certified-conformance`; команда из instructions.md - официальный путь для сертификации. [подтв.]
- Hydrophone (альтернатива, sigs.k8s.io) - [из поиска] https://github.com/kubernetes-sigs/hydrophone
- Прямой запуск `e2e.test` с focus: `--ginkgo.focus='\[Conformance\]'` (нужна переменная `KUBECONFIG`). [из поиска, gist] https://gist.github.com/aojea/097b5a8418fbbcb2b55e72a4cf6e62f7

## 3. Количество тестов

- Пользовательское "~400" в источниках НЕ подтверждено.
- `test/conformance/testdata/conformance.yaml` в master: 4149 строк, в открытой части 109 записей `testname:`. Полный подсчёт не получен. [подтв.] https://github.com/kubernetes/kubernetes/blob/master/test/conformance/testdata/conformance.yaml
- [оценка] Записи в этом файле обычно занимают ~10 строк, значит порядка 350-450 тестов. Точное число: `grep -c testname conformance.yaml` на нужной ветке (версия K8s должна совпадать с целевой).
- Gist aojea для v1.21 сообщает 5771 spec под focus `Conformance` в выводе ginkgo: это число спецификаций, а не тестов, и данные старые. Не использовать как цифру для ~400. [из поиска]

## 4. Требования к ресурсам

- Официальных минимальных требований к CPU/RAM/времени прогона в источниках не найдено. Sonobuoy docs и instructions.md их не дают; instructions.md предупреждает, что прогон может занять час и больше. [подтв.]
- Режим `--mode quick` сокращает время, но не проверяет сертификацию. [подтв.]
- Нужно: работающий кластер и admin kubeconfig (`KUBECONFIG`). Docker нужен только для `sonobuoy images`. Docker Desktop-кластеры не рекомендуются. [подтв.]
- Для Docker Hub rate limit: `dockerLibraryRegistry: mirror.gcr.io/library` в `conformance-image-config.yaml`. [подтв.]

## 5. Требования к кластеру

- Количество нод: в источниках не указано. Кластер не должен создаваться через test-infra/kubetest, достаточно endpoint и kubeconfig. [подтв.]
- API: только GA, без alpha/beta, без feature flags и deprecated API. [подтв.]
- Сеть и DNS: тесты явно не задают требований к LoadBalancer, DNS, RBAC. Документ отмечает, что pod-to-pod сеть и service DNS часто реализуются вне ядра (out-of-tree). [подтв.]
- Сетевые тесты для сервисов обычно используют внутренний кластерный DNS и pod networking, поэтому "голый" API без CNI/DNS не пройдёт. [оценка]
- RBAC: тесты работают через обычный API с правами, которые даёт kubeconfig; ручных RBAC-требований в источниках не найдено. Для GKE нужна cluster-admin роль для пользователя. [подтв.] https://sonobuoy.io/docs/main/
- Тесты не должны требовать root на нодах, доступа к системным namespace (kube-system на запись), прямого доступа к kubelet API. Доступ к kubelet API допустим только для отладки после падения. [подтв.]
- Интернет: тесты должны работать без публичного интернета, кроме pre-pull образов. [подтв.]
- Windows: не обязателен. Linux-only тесты помечены `[LinuxOnly]`. [подтв.]

## 6. Процесс сабмита (cncf/k8s-conformance)

1. Прогнать Sonobuoy в certified-conformance (раздел 2).
2. Форк репозитория `cncf/k8s-conformance`, PR в каталог `vX.Y/<product>/`.
3. Обязательные файлы: `README.md` (скрипт или описание воспроизведения), `e2e.log`, `junit_01.xml`, `PRODUCT.yaml`. [подтв.]
4. `PRODUCT.yaml`: поля `vendor`, `name`, `version`, `website_url`, `documentation_url`, `type` (distribution / hosted platform / installer), `description`, `contact_email_address`; опционально `repo_url`, `product_logo_url`. [подтв.]
5. Автопроверки бота: заголовок PR, состав файлов, структура папок, валидность PRODUCT.yaml, доступность URL, наличие и прохождение тестов в логах, один squash-коммит, без лишних файлов. При успехе ставятся метки `release-*`, `release-documents-checked`, `conformance-product-submission`. [подтв.]
6. Ревью по reviewing.md. Нет ответа 3 рабочих дня: conformance@cncf.io. [подтв.]
7. Подписанная participation form у CNCF (на продукт). Terms and Conditions по торговым маркам. [подтв.]
8. Для неанонсированных продуктов: zip на conformance@cncf.io вместо PR. [подтв.]

## 7. Лицензия и стоимость

- Участники CNCF: бесплатно. Некоммерческие и community-дистрибутивы: бесплатно. Коммерческие не-члены: годовой взнос, равный членству в CNCF/Linux Foundation. [подтв.] https://github.com/cncf/k8s-conformance/blob/master/faq.md
- Точные суммы на cncf.io не указаны. [подтв.]
- Лицензии ПО в требованиях нет. Регулируются только названия и логотипы (Certified Kubernetes brand guidelines). [подтв.]

## 8. Distribution vs Platform

- Отдельной программы "Certified Kubernetes Platform" в найденных источниках нет. Это одна программа с категориями. [из поиска] https://www.linuxfoundation.org/press/press-release/cloud-native-computing-foundation-launches-certified-kubernetes-program-32-conformant-distributions-platforms
- Категории (поле `type` в PRODUCT.yaml):
  - distribution: ПО на базе Kubernetes, которое ставит конечный пользователь в public cloud или на bare metal, с патчами к upstream. [подтв.]
  - hosted platform: Kubernetes как сервис, управляемый вендором. [подтв.]
  - installer: устанавливает чистый upstream Kubernetes. [подтв.]
- Для krabkube (self-hosted рантайм на 1 ГБ RAM) практически нужна категория distribution.

## 9. Самые трудные тесты для лёгкого рантайма (krabkube)

Инференс по правилам из раздела 5 и видам тестов (не проверено по списку conformance.yaml целиком):
- Сеть и DNS: service DNS, pod-to-pod, endpoints, hostPort, hostNetwork. Нужны CNI-подобный data plane и DNS-сервер.
- Streaming API: exec / attach / port-forward через WebSocket (`v5.channel.k8s.io`), API chunking для list. [подтв. по выборке conformance.yaml]
- Admission webhooks: тесты поднимают свой webhook-сервер в кластере. Нужна полная поддержка admission. [подтв. по выборке]
- Aggregated API, CRD (watch, defaults, pruning), ResourceQuota, Namespace, CronJob, Garbage collector (dependency cycle), priority & fairness (FlowSchema). [подтв. по выборке]
- Volumes: emptyDir в памяти, projected, downwardAPI, ServiceAccount token projection. [оценка]
- Scheduling и node-level поведение (preemption, taints, eviction). [оценка]
- Для 1 ГБ RAM главный риск - не сами тесты, а то, что полный control plane (apiserver, controller-manager, scheduler, etcd-совместимое хранилище) и тестовые поды должны уместиться. Конкретного минимума в источниках нет. [оценка]

## 10. Открытые вопросы

- Актуальное число тестов для целевой версии K8s (grep по conformance.yaml на нужной ветке).
- Требования по ресурсам Sonobuoy-прогона (замер на реальном кластере).
- Какая часть API krabkube закрывает архитектурно (вся control plane или только kubelet-подобный слой). Это определяет, подходит ли "distribution" целиком. Не проверял по коду krabkube.

## Источники

- https://github.com/cncf/k8s-conformance/blob/master/instructions.md
- https://github.com/cncf/k8s-conformance/blob/master/faq.md
- https://www.cncf.io/training/certification/software-conformance/
- https://www.cncf.io/certification/software-conformance/ (из поиска)
- https://github.com/cncf/foundation/blob/main/conformance-programs.md (из поиска)
- https://github.com/kubernetes/community/blob/master/contributors/devel/sig-architecture/conformance-tests.md
- https://github.com/kubernetes/kubernetes/blob/master/test/conformance/testdata/conformance.yaml
- https://sonobuoy.io/docs/main/
- https://github.com/kubernetes-sigs/hydrophone
- https://gist.github.com/aojea/097b5a8418fbbcb2b55e72a4cf6e62f7 (из поиска, старые данные)
- https://www.linuxfoundation.org/press/press-release/cloud-native-computing-foundation-launches-certified-kubernetes-program-32-conformant-distributions-platforms (из поиска)
