# I. Проверки sig-node на ноде krab (подмножество node conformance)

Дата: 2026-12-01. Нода `krab1` (`krab agent join`, native-рантайм) в настоящем kubeadm-кластере v1.34.0 рядом с containerd-нодой.

## Что пробовали и почему ушли от официального e2e
Образ `registry.k8s.io/conformance:v1.34.0` (`ginkgo` + `e2e.test`, 87 спеков `[sig-node].*[NodeConformance]`) удалось запустить, но он непригоден для быстрой проверки: набор упирается в 5-минутные таймауты на каждый упавший тест, `BeforeSuite` ждёт все поды kube-system (в моём kind-стенде kube-proxy на control plane перезапускается, пришлось удалять CoreDNS и kube-proxy), а общий прогон идёт десятки минут. Из частичных прогонов извлечено только следующее (все пункты ниже уже исправлены или помечены как ограничение):
- контейнер, завершившийся с кодом 0 или любым кодом сразу после старта, считался «failed to start» вместо Completed/Error (исправлено);
- под с `seccompProfile: RuntimeDefault` отвергается native-рантаймом без `--native-seccomp-profile` (так задумано, нужен профиль оператора);
- `hostPath` на `/etc/hosts` запрещён политикой (системные каталоги);
- exec по WebSocket через apiserver: `bad status` (не разобрано, kubectl exec по SPDY работает).

Вместо этого сделан быстрый набор целевых проверок по тем же областям: `bench/node-checks.sh` (34 проверки, все поды создаются сразу, на каждую проверку не более 90 секунд, общий прогон около 5 минут). Запуск: поднять кластер `KEEP=1 bench/kubeadm-mixed.sh`, затем `KC="kubectl ..." NODE=krab1 bash bench/node-checks.sh` (запуск изнутри `kubeadm-mixed.sh` через `NODE_CHECKS=1` нестабилен, использовать двухшаговый вариант).

## Результат
Первый прогон: 20 из 34 проходили. После исправлений: **31 из 34**.

| Область | Проверка | Результат |
|---|---|---|
| Завершение | exit 0: Succeeded, Completed, логи | прошло (после исправления «failed to start») |
| | exit 1: Failed, Error, код 1 | прошло |
| | OnFailure перезапускает; Always: CrashLoopBackOff, restartCount, lastState | прошло |
| Env | литералы, `$(VAR)`, fieldRef name/nodeName/label, configMapKeyRef, secretKeyRef, envFrom с prefix | прошло |
| | fieldRef `status.podIP` | **не прошло**: значение пустое (IP известен только после создания первого контейнера, env вычисляется раньше) |
| | resourceFieldRef `limits.memory` | прошло (после исправления нулевого divisor) |
| Тома | emptyDir, configMap с items и режимом 0400, secret, downwardAPI том, projected (configMap+secret), readOnly, tmpfs (`medium: Memory`), subPath файла из configMap | прошло (downwardAPI том реализован в этом шаге) |
| | subPath на emptyDir | теперь явная ошибка «not supported for emptyDir» (раньше молча монтировался весь том) |
| Init-контейнеры | порядок, общий том; падающий init при `restartPolicy: Never` даёт Failed и блокирует main | прошло |
| Пробы | exec и httpGet liveness перезапускают; httpGet и tcpSocket readiness; startupProbe держит liveness | прошло |
| Lifecycle | postStart exec; падающий postStart убивает и перезапускает контейнер; preStop exec при удалении | прошло (хуки реализованы в этом шаге; httpGet-хук работает только на IP пода, поле `host` игнорируется намеренно, как у проб) |
| Остановка | SIGTERM-обработчик успевает, SIGKILL после `terminationGracePeriodSeconds` | прошло |
| Прочее | `activeDeadlineSeconds` (Failed, DeadlineExceeded), runAsUser, readOnlyRootFilesystem, hostname, `/etc/hosts`, search в resolv.conf | прошло (deadline реализован в этом шаге) |
| | `terminationMessagePath`: содержимое в статусе | **не прошло**: не реализовано |
| | лимит памяти: OOMKilled | **не прошло**: процесс получает ENOMEM (`tail: out of memory`, код 1) вместо SIGKILL от cgroup, причина не выяснена |

## Что исправлено в этом шаге
1. Контейнер, завершившийся до возврата `start` (код 0 или pid уже был), больше не считается ошибкой запуска (native).
2. `resourceFieldRef` с divisor `"0"` (значение по умолчанию у apiserver) давал число, умноженное на миллиард.
3. downwardAPI-том (`fieldRef` metadata.*, spec.nodeName, spec.serviceAccountName) через ту же схему, что projected.
4. postStart и preStop (exec, httpGet на IP пода, tcpSocket); сбой postStart даёт событие `FailedPostStartHook` и перезапуск.
5. `activeDeadlineSeconds`: события `DeadlineExceeded`, контейнеры останавливаются, под получает Failed/DeadlineExceeded.
6. subPath на emptyDir: ошибка вместо молчаливого игнорирования.

## Не сделано
- `status.podIP` в env и `terminationMessagePath`, OOMKilled (см. таблицу).
- Официальный набор `[Conformance]`/`[NodeConformance]` целиком: нужен кластер без нестабильного kube-proxy и сокращённые таймауты (`--timeouts`), прогон занимает десятки минут.
- WebSocket exec/attach/port-forward напрямую (kubectl 1.33 ходит по SPDY и работает).
