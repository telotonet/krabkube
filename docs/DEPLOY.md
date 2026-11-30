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

## Seccomp для native

`krab serve` и `krab agent` принимают `--native-seccomp-profile /etc/krab/seccomp.json`
в режиме `--runtime native`. Укажите доверенный OCI Linux seccomp JSON с запрещающим
`defaultAction`. Krab загружает файл при старте и передаёт профиль youki для новых
контейнеров без явного профиля и для `RuntimeDefault`. При включённом профиле Pod
не может отключить фильтр через `Unconfined` или подставить файл через `Localhost`.

Перед включением или изменением политики освободите ноду и пересоздайте контейнеры.
Уже запущенный контейнер сохраняет свой фильтр при усыновлении. Профиль выбирает и
проверяет оператор. Без флага native отклоняет явный `RuntimeDefault`, а контейнеры
без этого требования запускаются без секкомп-фильтра krab.

## Шифрование Secret
Ключ создаётся один раз и хранится вне `/var/lib/krab` и его бэкапов, права 0600:
```
install -d -m 0700 /etc/krab
krab keygen --out /etc/krab/secrets.key
```
В unit добавить `--encryption-key-file /etc/krab/secrets.key` к `krab serve`. При старте открытые Secret перешифровываются, в журнал пишется только счётчик. Небезопасные права или испорченный файл ключа останавливают запуск с понятной ошибкой.

Ротация: новый ключ первой строкой файла (`krab keygen --out new --id key2`, затем `cat new old > secrets.key`), остановить сервис, `krab rekey --data-dir /var/lib/krab --encryption-key-file /etc/krab/secrets.key`, запустить. Старую строку можно удалить после rekey.

Ограничения: ключ лежит на диске рядом с процессом, KMS нет, nonce случайные 96-битные (ротировать ключ задолго до 2^32 записей Secret), обратной расшифровки нет: откат на бинарь без шифрования отдаст Secret шифртекстом. Свободные страницы `store.redb` после миграции могут ещё содержать старый открытый текст.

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
Контейнеры и сеть подов переживают перезапуск krab (`KillMode=process` в юните, поэтому `net-clean` в `ExecStopPost` не ставим). Остановка самого krab по SIGTERM убирает контейнеры; после аварии и при ручной зачистке сирот: `deploy/krab-net-clean.sh` при остановленных контейнерах.
