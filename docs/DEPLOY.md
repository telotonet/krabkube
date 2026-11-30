# Деплой krab на сервер

## Требования
- Linux x86_64 или aarch64 (статический musl-бинарь, сборка — docs/DEV.md)
- cgroup v2, права root
- youki для `--runtime native`

## Установка
Скопировать на сервер бинарь `krab` (и при необходимости `youki`) и каталог `deploy/`, затем:
```
./deploy/install.sh ./krab /path/to/youki
```
Скрипт кладёт бинари в `/usr/local/bin`, создаёт `/var/lib/krab` (0700), ставит unit и делает `daemon-reload`.
Сервис он не запускает и порты не открывает. Запуск:
```
systemctl enable --now krab
```
krab слушает только `127.0.0.1:16443`.

## Доступ
Только через SSH-туннель:
```
ssh -N -L 16443:127.0.0.1:16443 root@SERVER
```
kubeconfig генерится на сервере (PKI лежит в data-dir), затем копируется к себе:
```
krab kubeconfig --server https://127.0.0.1:16443 --data-dir /var/lib/krab --out /root/krab.kubeconfig
kubectl --kubeconfig krab.kubeconfig get pods
```

## iptables FORWARD на Oracle-образах
На Oracle-образах чужие правила iptables отбывают транзит и новые соединения с `krab0`: без правки у под нет интернета, внешнего DNS и внешних hostPort (pod-to-pod, hostPort через 127.0.0.1 и port-forward работают). krab при старте пишет warning и сам чужие цепочки не трогает — правила добавляет вручную владелец:
```
iptables -I FORWARD -i krab0 -j ACCEPT
iptables -I FORWARD -o krab0 -m conntrack --ctstate RELATED,ESTABLISHED -j ACCEPT
```
Свои правила krab держит только в отдельной nft-таблице `inet krab`.

## Откат
Подмена бинаря на прежний, состояние и PKI в `/var/lib/krab` совместимы:
```
systemctl stop krab
./deploy/install.sh /path/to/krab.old
systemctl start krab
```
Полное удаление (стирает PKI, токены и состояние подов):
```
systemctl disable --now krab
rm -f /etc/systemd/system/krab.service /usr/local/bin/krab
systemctl daemon-reload
rm -rf /var/lib/krab
```
После `kill -9` или OOM netns/veth/мост убирает `ExecStopPost` (`krab net-clean`); вручную — `deploy/krab-net-clean.sh`.
