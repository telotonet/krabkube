# krab agent: лёгкий worker для настоящего Kubernetes

`krab agent` заменяет на слабой машине kubelet, kube-proxy, CNI и containerd. Контейнеры запускает youki (бэкенд `native`), поды получают адреса из `Node.spec.podCIDR`, между нодами krab поды ходят через ядерный WireGuard, ClusterIP и DNS обслуживает сам агент. Control plane остаётся обычным (kubeadm, k3s, любой conformant 1.30-1.34). Решение: [ADR 0008](adr/0008-krab-agent.md).

Память (RSS процесса агента, без youki и контейнеров, замеры в [bench/RESULTS.md](../bench/RESULTS.md)): idle 5-6 МиБ, около 7 МиБ с 20 подами. Для сравнения worker-часть k3s занимает 87 МиБ в простое и 121 МиБ с 20 подами ([базовая линия](research/h-worker-baseline.md)).

## Что нужно на машине
- Linux x86_64 или arm64 с cgroup v2, root.
- `ip` (iproute2) и `nft` (nftables); для нескольких нод krab ещё `wg` (wireguard-tools) и модуль ядра `wireguard`.
- Статический `youki` (проверено на 0.8.0) и бинарь `krab` (musl).
- Сетевой доступ к apiserver (обычно 6443). Если нод krab больше одной: UDP 51820 между ними.
- Для `kubectl logs`/`exec`/`top` apiserver должен достучаться до TCP 10250 на ноде.

## Что нужно в кластере
1. `kube-controller-manager` с `--allocate-node-cidrs` и `--cluster-cidr` (kubeadm делает это при `podSubnet`, k3s по умолчанию): агент берёт podCIDR из `Node.spec`.
2. Bootstrap-токен и RBAC для присоединения (на kubeadm всё это уже есть): токен `[a-z0-9]{6}.[a-z0-9]{16}`, `enable-bootstrap-token-auth` на apiserver, группа токена привязана к `system:node-bootstrapper` и `system:certificates.k8s.io:certificatesigningrequests:nodeclient`, группа `system:nodes` привязана к `...:selfnodeclient` (для ротации).
3. ClusterRole с `list/watch` на `nodes` и `endpointslices.discovery.k8s.io` и привязка к `system:node:<имя ноды>`: без неё Node authorizer отвечает 403 на списки для WireGuard и ClusterIP.
4. `kube-proxy` исключить с нод krab: nodeAffinity `krab.io/agent DoesNotExist` в DaemonSet (агент ставит метку `krab.io/agent=true` при регистрации).
5. Админ одобряет CSR `kubernetes.io/kubelet-serving` ноды (`kubectl certificate approve csr-krab-<имя>-...`), как у kubelet с `serverTLSBootstrap`. Пока CSR не одобрен, kubelet API работает на самоподписанном сертификате и apiserver его не принимает (logs/exec/top не работают, поды запускаются).
6. Только для k3s: `--kube-apiserver-arg enable-bootstrap-token-auth=true`, и два CA: клиентский CA (`server/tls/client-ca.crt`) нужно передать агенту флагом `--client-ca`. Apiserver k3s по умолчанию ходит к нодам через туннель своего агента, которого у krab нет: нужен `--egress-selector-mode=disabled`.
7. Для агрегированных API (metrics-server, вебхуки в подах): `--native-trust-cidr <IP apiserver>/32` на агенте и маршрут от control plane к podCIDR нод, у apiserver без CNI ещё `enable-aggregator-routing=true`.

## Установка на oracle-1 и присоединение к кластеру
Пример для машины без Docker с 1 ГБ. Команды на кластере (kubeadm):
```
kubeadm token create --print-join-command
```
Из вывода нужны адрес `--server`, токен и `--discovery-token-ca-cert-hash sha256:...` (это `--ca-hash`). Без kubeadm хеш считается так:
```
openssl x509 -in ca.crt -pubkey -noout | openssl pkey -pubin -outform der | openssl dgst -sha256
```
На машине (из релиза, с проверкой sha256 и закреплённого youki 0.8.0 для x86_64):
```
sudo KRAB_VERSION=v0.1.0 sh deploy/install.sh
```
Либо вручную, если бинарники уже есть:
```
sudo sh deploy/install-agent.sh ./krab ./youki
sudoedit /etc/krab/agent.env
sudo sh -c 'umask 077; cat > /etc/krab/join-token'
sudo systemctl enable --now krab-agent
journalctl -u krab-agent -f
```
`/etc/krab/agent.env` (файл 0600, владелец root):
```
KRAB_SERVER=https://CONTROL_PLANE_HOST:6443
KRAB_CA_HASH=sha256:...
KRAB_CLUSTER_CIDR=10.244.0.0/16
KRAB_ARGS=--node-name oracle-1 --node-ip 10.0.0.30 --wireguard
```
`KRAB_ARGS` принимает любые флаги `krab agent`: `--wireguard` (если нод krab две и больше), `--native-allow-cidr <IP apiserver>/32` (доступ подов к `kubernetes.default`), `--native-trust-cidr`, `--client-ca`, `--kubelet-listen off`.

На oracle-1 мост называется `krab0`: именно ему владелец разрешил транзит в iptables FORWARD. Файрволы, nginx и finance агент не трогает. UDP 51820 для WireGuard между нодами в облачном файрволе открывает владелец.

Юнит `krab-agent.service` запускается с `KillMode=process` и без `krab net-clean` в `ExecStopPost`: перезапуск агента не убивает контейнеры, при старте он усыновляет живые и удаляет только сетевых сирот (ADR 0009). SIGTERM останавливает контейнеры и убирает сеть. После `kill -9` или OOM вручную: `krab net-clean --native-root /var/lib/krab-agent/native --native-bridge krab0`.

### Токены и сертификаты
- Bootstrap-токен в аргумент командной строки не передавать (виден в `ps`): `--token-file` (0600) или переменная `KRAB_JOIN_TOKEN`. Агент не печатает токен и удаляет свою копию после выдачи сертификата.
- После успешного присоединения `/etc/krab/join-token` можно удалить: пока клиентский сертификат действует, агент токен не читает. Токен вам понадобится снова только если сертификат просрочен, пока агент был остановлен (создайте новый токен, срок жизни kubeadm по умолчанию 24 часа).
- Клиентский сертификат `system:node:<имя>` и ключ лежат в `/var/lib/krab-agent/pki` (0600), `kubeconfig` рядом. Агент перевыпускает сертификат на 80% срока жизни по CSR от собственного сертификата, перезапуск не нужен.
- Не копируйте admin-kubeconfig на ноду: агенту хватает прав `system:node` и пунктов 3 выше.
- Токены не коммитить и не писать в unit-файл и env других пользователей: права на `/etc/krab` 0700.

## Проверка
```
kubectl get nodes -o wide                      # нода Ready, runtime krab-native://
kubectl run t --image=busybox:1.37 --overrides='{"spec":{"nodeName":"oracle-1"}}' -- sleep 3600
kubectl logs t; kubectl exec t -- echo ok
kubectl top nodes                              # нужен metrics-server
```
Память агента: `systemctl show krab-agent -p MemoryCurrent` (включает youki и контейнеры) или `grep VmRSS /proc/$(systemctl show -p MainPID --value krab-agent)/status` (только агент).

## Ограничения
- Только Linux, только IPv4. Нет Windows, IPv6, NetworkPolicy, HostPort на внешних адресах без согласования с файрволом хоста.
- Тома: emptyDir, hostPath (с `--allow-host-path`), ConfigMap, Secret, projected, local-path PVC. Нет CSI, in-tree облачных томов, NFS.
- Подам запрещены `hostNetwork`, привилегированный режим и произвольные seccomp-профили (профиль оператора задаётся `--native-seccomp-profile`).
- ConfigMap и Secret обновляются в запущенном поде примерно за 1-3 минуты (кроме `subPath` и переменных окружения, как у kubelet).
- Условия MemoryPressure (меньше 100 МиБ доступной памяти), DiskPressure (меньше 10% свободного места) и PIDPressure (больше 90% потоков) выставляются честно, control plane перестаёт ставить новые поды; вытеснения (eviction) нет, перегруз разруливает OOM-killer.
- Неиспользуемые образы native удаляются, когда на диске остаётся меньше 15% (до 25%), образы моложе 10 минут не трогаются.
- Kubelet API принимает не более 16 соединений с одного IP и 64 всего.
- Сертификат kubelet-serving агент продлевает сам на 80% срока жизни новым CSR, но каждый CSR `kubelet-serving` админ одобряет вручную (или автоодобрением на стороне кластера).
- Подробный список проверенного и не проверенного: [docs/PROGRESS.md](PROGRESS.md).
